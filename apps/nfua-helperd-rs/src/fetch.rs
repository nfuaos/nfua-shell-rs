//! Parallel package downloads ahead of the real package manager run.
//!
//! APT keeps one connection per mirror host, so an update from one archive is a single stream. This
//! starts several stock `apt-get download` workers per host instead (apt's own `http`/`https` methods,
//! its proxy and auth settings and its `_apt` sandbox; nothing here speaks to the network). Trust is
//! never weakened:
//!
//! 1. The manifest comes from `apt-get --print-uris -o Acquire::ForceHash=SHA256` for exactly the
//!    words of the real run: URI, file, size and SHA-256 from the signed index. MD5-only lines and
//!    non-HTTP sources are left to apt. SHA-512 is added from `apt-cache show` when the index has it.
//! 2. The manifest must equal the simulated plan, or nothing is fetched here.
//! 3. Every file is first **copied** out of the worker folder (which `_apt` can write) into a folder
//!    only root can enter, through a descriptor opened with `O_NOFOLLOW` (regular file, one link,
//!    exact size). Only that root-owned copy is checked (SHA-256, SHA-512, `dpkg-deb` fields), its
//!    owner and mode are set through the same descriptor, and that very inode is renamed into
//!    `/var/cache/apt/archives` under apt's own archives lock (device and inode checked after the
//!    rename). Nothing `_apt` does after the copy can change what is published.
//! 4. Archives that were in the cache already are checked the same way against the index before the
//!    real run may use `--no-download`; one that does not match is deleted and fetched by apt.
//! 5. The real run then gets `--no-download` only when every file is there and verified. Anything
//!    doubtful is simply left to apt.

use crate::dirfd::Dir;
use crate::error::{HelperError, Kind, Result};
use crate::packages::{self as pk, Change, Plan};
use crate::runner::{Io, Runner, Tool};
use crate::{hash, safety, store, Config};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const ARCHIVES: &str = "/var/cache/apt/archives";
pub const STAGE: &str = "/var/cache/nfua-install/fetch";
/// Operations whose packages come from the network.
pub const OPS: &[&str] = &["install", "update", "update-all", "full-upgrade", "change", "reinstall"];
const MAX_WORKERS: usize = 8;

/// One file to fetch.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub uri: String,
    pub host: String,
    pub file: String,
    pub size: u64,
    pub sha256: String,
    pub sha512: Option<String>,
    pub name: String,
    pub version: String,
    pub arch: String,
}

#[derive(Debug, Clone, Default)]
pub struct Manifest {
    pub items: Vec<Item>,
    /// Lines apt keeps for itself (MD5-only, non-HTTP sources), with URI passwords and queries hidden.
    pub left_to_apt: Vec<String>,
    /// Plan files already in apt's cache: checked against the index before `--no-download` is used
    /// (`uri` and `host` are empty).
    pub cached: Vec<Item>,
    /// Cached plan files the index could not vouch for (no stanza or no SHA-256): `--no-download` is
    /// never used with them.
    pub unverifiable: Vec<String>,
}

impl Manifest {
    /// Files whose index entry has no SHA-512 (checked by size and SHA-256 only).
    pub fn without_sha512(&self) -> Vec<String> {
        self.items.iter().chain(&self.cached).filter(|i| i.sha512.is_none()).map(|i| i.file.clone()).collect()
    }
}

/// A download line or URI as it may be shown: `user:password@` and `?query` / `#fragment` are hidden.
pub fn redact(text: &str) -> String {
    let mut out = String::new();
    for (n, word) in text.split(' ').enumerate() {
        if n > 0 {
            out.push(' ');
        }
        let Some(at) = word.find("://") else {
            out.push_str(word);
            continue;
        };
        let (scheme, rest) = word.split_at(at + 3);
        let end = rest.find(['/', '\'', ' ']).unwrap_or(rest.len());
        let (auth, tail) = rest.split_at(end);
        let host = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
        let cut = tail.find(['?', '#']);
        let quote = tail.ends_with('\'');
        let tail = match cut {
            Some(c) => format!("{}{}", &tail[..c], if quote { "'" } else { "" }),
            None => tail.to_string(),
        };
        out.push_str(scheme);
        if host.len() != auth.len() {
            out.push_str("***@");
        }
        out.push_str(host);
        out.push_str(&tail);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub workers: usize,
    pub per_host: usize,
    pub limit_kbps: u64,
    /// A worker whose bytes do not move for this long is stopped (its files are left to apt).
    pub stall: Duration,
    pub tick: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self { workers: 4, per_host: 4, limit_kbps: 0, stall: Duration::from_secs(120), tick: Duration::from_millis(100) }
    }
}

impl Settings {
    /// From the auto-update settings and the request (`{"parallel": bool, "workers": n}`). `None` = do
    /// not fetch in parallel (switched off, or a game runs with `download_game_mode = "pause"`).
    pub fn from(auto: &Value, request: Option<&Value>, game: bool) -> Option<Self> {
        let off = auto["parallel_downloads"] == false || request.is_some_and(|r| r["parallel"] == false);
        if off {
            return None;
        }
        let n = |k: &str, def: usize| auto[k].as_u64().filter(|n| (1..=8).contains(n)).map_or(def, |n| n as usize);
        let mut s = Self { workers: n("download_workers", 4), per_host: n("download_per_host", 4), ..Self::default() };
        if let Some(w) = request.and_then(|r| r["workers"].as_u64()).filter(|n| (1..=8).contains(n)) {
            s.workers = w as usize;
        }
        s.limit_kbps = auto["download_limit_kbps"].as_u64().filter(|n| *n <= 10_000_000).unwrap_or(0);
        if game {
            match auto["download_game_mode"].as_str().unwrap_or("single") {
                "pause" => return None,
                "full" => {}
                _ => s.workers = 1,
            }
        }
        s.workers = s.workers.clamp(1, MAX_WORKERS);
        s.per_host = s.per_host.clamp(1, MAX_WORKERS);
        Some(s)
    }
}

fn is_hex(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `'<uri>' <file> <size> SHA256:<hex>`, strictly. `Ok(None)` = a line apt keeps for itself; `Err` =
/// a line that is not understood (then nothing is fetched here at all).
pub fn parse_line(line: &str) -> std::result::Result<Option<Item>, String> {
    let bad = || format!("a download line could not be read: {}", redact(line).chars().take(120).collect::<String>());
    let rest = line.strip_prefix('\'').ok_or_else(bad)?;
    let (uri, rest) = rest.split_once("' ").ok_or_else(bad)?;
    let f: Vec<&str> = rest.split(' ').collect();
    let [file, size, hash] = f[..] else { return Err(bad()) };
    let size: u64 = size.parse().map_err(|_| bad())?;
    if uri.contains(char::is_whitespace) || uri.contains('\'') {
        return Err(bad());
    }
    let scheme = uri.split_once("://").map(|x| x.0).unwrap_or("");
    let Some(sha256) = hash.strip_prefix("SHA256:") else {
        // MD5Sum:, SHA1: or nothing: never trusted here.
        return Ok(None);
    };
    if !matches!(scheme, "http" | "https") {
        return Ok(None);
    }
    if !is_hex(sha256, 64) || file.contains('/') || size > pk::MAX_DEB || size == 0 {
        return Err(bad());
    }
    let (name, version) = pk::cache_name(file).ok_or_else(bad)?;
    let arch = file.strip_suffix(".deb").and_then(|f| f.rsplit('_').next()).unwrap_or("").to_string();
    let host = uri.split_once("://").map(|x| x.1).unwrap_or("").split(['/', ':', '@']).next().unwrap_or("").to_ascii_lowercase();
    if host.is_empty() {
        return Err(bad());
    }
    Ok(Some(Item { uri: uri.into(), host, file: file.into(), size, sha256: sha256.into(), sha512: None, name, version, arch }))
}

/// The whole `--print-uris` output.
pub fn parse_print_uris(text: &str) -> std::result::Result<Manifest, String> {
    let mut m = Manifest::default();
    for l in text.lines().filter(|l| !l.trim().is_empty()) {
        match parse_line(l)? {
            Some(i) => m.items.push(i),
            None => m.left_to_apt.push(redact(l).chars().take(200).collect()),
        }
    }
    Ok(m)
}

/// `Package`, `Version`, `Architecture`, `Filename`, `Size`, `SHA256`, `SHA512` of each
/// `apt-cache show` stanza.
fn stanzas(text: &str) -> Vec<BTreeMap<String, String>> {
    text.split("\n\n")
        .map(|b| {
            b.lines()
                .filter_map(|l| l.split_once(": "))
                .filter(|(k, _)| matches!(*k, "Package" | "Version" | "Architecture" | "Filename" | "Size" | "SHA256" | "SHA512"))
                .map(|(k, v)| (k.to_string(), v.trim().to_string()))
                .collect()
        })
        .collect()
}

/// The cached file of a plan item, if it is already there (apt does not print those).
fn cached_name(item: &pk::Item) -> String {
    format!("{}_{}_{}.deb", pk::base(&item.name), item.version.replace(':', "%3a"), arch_of(item))
}

fn arch_of(item: &pk::Item) -> &str {
    if item.arch.is_empty() { "all" } else { &item.arch }
}

/// `name:arch=version`, the exact words for apt.
fn spec(i: &Item) -> String {
    format!("{}:{}={}", i.name, i.arch, i.version)
}

/// Build the manifest for a change and check it against the plan: every printed file must be a plan
/// file with the same package, architecture and version; every plan file not printed must be in the
/// cache already (then it is checked against the index too) or be one of the lines apt keeps.
pub fn manifest(cfg: &Config, runner: &Arc<dyn Runner>, c: &Change, plan: &Plan) -> std::result::Result<Manifest, String> {
    let words = pk::print_uris_command(c).map_err(|e| e.message)?;
    let w: Vec<&str> = words.iter().map(String::as_str).collect();
    let o = runner.run_io(Tool::AptGet, &w, Io { env: pk::APT_ENV, ..Io::default() })?;
    if !o.ok {
        return Err(format!("apt-get --print-uris: {}", redact(&o.why())));
    }
    let mut m = parse_print_uris(&o.stdout)?;
    if m.items.is_empty() {
        // Nothing for the network here: apt does what it always did.
        return Ok(Manifest::default());
    }
    // The manifest is the plan: every file of it, nothing else (the sources did not change in between).
    let plan_items: Vec<&pk::Item> = plan.install.iter().chain(&plan.upgrade).chain(&plan.downgrade).chain(&plan.reinstall).collect();
    let key = |i: &pk::Item| (pk::base(&i.name).to_string(), arch_of(i).to_string(), i.version.clone());
    let want: BTreeSet<(String, String, String)> = plan_items.iter().map(|i| key(i)).collect();
    let printed: BTreeSet<(String, String, String)> =
        m.items.iter().map(|i| (i.name.clone(), i.arch.clone(), i.version.clone())).collect();
    let kept = m.left_to_apt.len();
    if printed.iter().any(|p| !want.contains(p)) || printed.len() != m.items.len() {
        return Err("the download list differs from the plan".into());
    }
    let archives = cfg.path(ARCHIVES);
    let mut missing = 0;
    for i in plan_items.iter().filter(|i| !printed.contains(&key(i))) {
        let file = cached_name(i);
        if fs::symlink_metadata(archives.join(&file)).is_ok_and(|md| md.is_file()) {
            let (name, _, version) = key(i);
            let arch = arch_of(i).to_string();
            m.cached.push(Item { uri: String::new(), host: String::new(), file, size: 0, sha256: String::new(), sha512: None, name, version, arch });
        } else {
            missing += 1;
        }
    }
    if missing > kept {
        return Err("the download list differs from the plan".into());
    }
    // Size, SHA-256 and SHA-512 from the same signed index, matched by package, version and
    // architecture; for printed files the size and the pool file name must agree as well.
    let mut all: Vec<&mut Item> = m.items.iter_mut().chain(m.cached.iter_mut()).collect();
    let names: Vec<String> = all.iter().map(|i| spec(i)).collect();
    for part in names.chunks(200) {
        let mut a = vec!["show", "--no-all-versions"];
        a.extend(part.iter().map(String::as_str));
        let Ok(o) = runner.run_io(Tool::AptCache, &a, Io { env: pk::APT_ENV, ..Io::default() }) else { continue };
        for st in stanzas(&o.stdout) {
            let get = |k: &str| st.get(k).map(String::as_str);
            let (Some(name), Some(version), Some(arch), Some(size)) = (get("Package"), get("Version"), get("Architecture"), get("Size")) else {
                continue;
            };
            let Ok(size) = size.parse::<u64>() else { continue };
            let Some(item) = all.iter_mut().find(|i| i.name == name && i.version == version && i.arch == arch) else { continue };
            let sha256 = get("SHA256").filter(|h| is_hex(h, 64));
            if item.uri.is_empty() {
                // A cached file: the index is the only source of its size and digests.
                if let Some(h) = sha256 {
                    item.size = size;
                    item.sha256 = h.to_string();
                }
            } else {
                let file_ok = get("Filename").is_some_and(|f| item.uri.ends_with(&format!("/{f}")));
                if !file_ok || size != item.size || sha256.is_some_and(|h| h != item.sha256) {
                    return Err(format!("the package index disagrees with itself about {}", item.file));
                }
            }
            item.sha512 = get("SHA512").filter(|h| is_hex(h, 128)).map(str::to_string);
        }
    }
    let (good, bad): (Vec<Item>, Vec<Item>) = std::mem::take(&mut m.cached).into_iter().partition(|i| !i.sha256.is_empty() && i.size > 0);
    m.cached = good;
    m.unverifiable = bad.into_iter().map(|i| i.file).collect();
    Ok(m)
}

/// Workers per host, largest files first, each file to the least-loaded worker of its host (LPT).
pub fn shard(items: &[Item], s: &Settings) -> Vec<Vec<usize>> {
    let mut hosts: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, it) in items.iter().enumerate() {
        hosts.entry(&it.host).or_default().push(i);
    }
    let mut counts: Vec<(&str, usize)> = hosts.iter().map(|(h, v)| (*h, v.len().min(s.per_host).max(1))).collect();
    // Never more workers in all than the cap (every host keeps one); take from the host with the most.
    while counts.iter().map(|c| c.1).sum::<usize>() > s.workers.max(1) {
        let Some(c) = counts.iter_mut().filter(|c| c.1 > 1).max_by_key(|c| c.1) else { break };
        c.1 -= 1;
    }
    let mut out = Vec::new();
    for (host, n) in counts {
        let mut list = hosts[host].clone();
        list.sort_by_key(|i| std::cmp::Reverse(items[*i].size));
        let mut ws: Vec<(u64, Vec<usize>)> = vec![(0, Vec::new()); n];
        for i in list {
            let w = ws.iter_mut().min_by_key(|w| w.0).expect("at least one worker");
            w.0 += items[i].size;
            w.1.push(i);
        }
        out.extend(ws.into_iter().map(|w| w.1).filter(|w| !w.is_empty()));
    }
    out
}

/// What the parallel download did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    /// Every file of the manifest is in the cache, verified: the real run may use `--no-download`.
    pub complete: bool,
    pub verified: Vec<String>,
    pub rejected: Vec<String>,
    pub left_to_apt: Vec<String>,
    pub bytes: u64,
    pub seconds: f64,
    pub workers: usize,
    pub cancelled: bool,
    /// Files that were in apt's cache already and match the index.
    pub cached_ok: Vec<String>,
    /// Files checked by size and SHA-256 only, because the index has no SHA-512 for them.
    pub sha512_missing: Vec<String>,
}

impl Report {
    pub fn json(&self) -> Value {
        let rate = if self.seconds > 0.0 { (self.bytes as f64 / self.seconds) as u64 } else { 0 };
        json!({
            "complete": self.complete, "verified": self.verified.len(), "rejected": self.rejected,
            "left_to_apt": self.left_to_apt, "bytes": self.bytes, "seconds": (self.seconds * 10.0).round() / 10.0,
            "avg_rate": rate, "workers": self.workers, "cancelled": self.cancelled, "cached_ok": self.cached_ok.len(),
            "sha512_missing": self.sha512_missing,
        })
    }
}

/// The stage folder; removed on every path.
struct Stage {
    parent: PathBuf,
    name: String,
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Ok(d) = Dir::open(&self.parent) {
            d.remove_tree(OsStr::new(&self.name));
        }
    }
}

/// Bytes of the regular files below a folder (two levels: apt uses `partial/`).
fn bytes_below(dir: &Path) -> u64 {
    let mut n = 0;
    for e in safety::list(dir) {
        let Ok(m) = fs::symlink_metadata(&e) else { continue };
        if m.is_file() {
            n += m.len();
        } else if m.is_dir() {
            n += safety::list(&e).iter().filter_map(|p| fs::symlink_metadata(p).ok()).filter(|m| m.is_file()).map(|m| m.len()).sum::<u64>();
        }
    }
    n
}

/// Size, SHA-256 and SHA-512 of an open file, read from its start.
fn digests_ok(f: &fs::File, it: &Item) -> std::result::Result<(), String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut r = f;
    r.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let (n, sha256, sha512) = hash::sizes_and_hashes(r.take(it.size + 1)).map_err(|e| e.to_string())?;
    if n != it.size {
        return Err(format!("{n} bytes, the signed index says {}", it.size));
    }
    if sha256 != it.sha256 || it.sha512.as_ref().is_some_and(|h| *h != sha512) {
        return Err("checksum does not match the signed index".into());
    }
    Ok(())
}

/// Entry `name` of `dir` opened without following a link: a regular file with one link and the
/// expected size, or `Err`.
fn open_plain(dir: &Dir, name: &OsStr, size: u64) -> std::result::Result<fs::File, String> {
    let f = dir.open_file(name, libc::O_RDONLY).map_err(|e| match e.raw_os_error() {
        Some(libc::ENOENT) => "it was not downloaded".to_string(),
        _ => "not a plain file".to_string(),
    })?;
    let st = crate::dirfd::fstat(&f).map_err(|e| e.to_string())?;
    if crate::dirfd::kind(&st) != libc::S_IFREG || st.st_nlink != 1 {
        return Err("not a plain file".into());
    }
    if st.st_size as u64 != size {
        return Err(format!("{} bytes, the signed index says {size}", st.st_size));
    }
    Ok(f)
}

/// Copy one fetched file from the worker folder (`_apt` can write there) into root's private folder
/// and check **the copy**: size, SHA-256, SHA-512, `dpkg-deb` fields. On success the copy belongs to
/// root, has mode 0644 (both set through its descriptor) and is returned open; on `Err` it is gone.
fn stage_and_verify(
    runner: &Arc<dyn Runner>,
    worker: &Dir,
    private: &Dir,
    private_path: &Path,
    it: &Item,
    as_root: bool,
) -> std::result::Result<fs::File, String> {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    let name = OsStr::new(&it.file);
    let src = open_plain(worker, name, it.size)?;
    let mut copy = private.create_new(name, 0o600).map_err(|e| format!("no private copy: {e}"))?;
    let checked = (|| {
        use std::io::Read;
        let n = std::io::copy(&mut (&src).take(it.size + 1), &mut copy).map_err(|e| e.to_string())?;
        drop(src);
        if n != it.size {
            return Err(format!("{n} bytes, the signed index says {}", it.size));
        }
        copy.flush().map_err(|e| e.to_string())?;
        digests_ok(&copy, it)?;
        let path = private_path.join(&it.file);
        let o = runner.run(Tool::DpkgDeb, &["-f", &path.to_string_lossy(), "Package", "Version", "Architecture"]).map_err(|e| e.to_string())?;
        let get = |k: &str| o.stdout.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(": ")).map(str::trim);
        let arch_ok = get("Architecture").is_some_and(|a| a == it.arch);
        if !o.ok || get("Package") != Some(it.name.as_str()) || get("Version") != Some(it.version.as_str()) || !arch_ok {
            return Err("the package inside is not the one the index names".into());
        }
        let fd = copy.as_raw_fd();
        // SAFETY: `fd` is the open private copy for both calls; nothing is looked up by name.
        if as_root && unsafe { libc::fchown(fd, 0, 0) } != 0 {
            return Err(format!("owner: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: as above.
        if unsafe { libc::fchmod(fd, 0o644) } != 0 {
            return Err(format!("mode: {}", std::io::Error::last_os_error()));
        }
        copy.sync_all().map_err(|e| e.to_string())?;
        Ok(())
    })();
    match checked {
        Ok(()) => Ok(copy),
        Err(why) => {
            let _ = private.unlink(name);
            Err(why)
        }
    }
}

/// Check one fetched file (kept for the unit tests of the plain-file rules).
#[cfg(test)]
fn verify(runner: &Arc<dyn Runner>, path: &Path, it: &Item) -> std::result::Result<(), String> {
    let worker = Dir::open(path.parent().unwrap_or(Path::new("/"))).map_err(|e| e.to_string())?;
    let priv_path = path.parent().unwrap_or(Path::new("/")).join(".verify-test");
    let _ = fs::remove_dir_all(&priv_path);
    fs::create_dir(&priv_path).map_err(|e| e.to_string())?;
    let private = Dir::open(&priv_path).map_err(|e| e.to_string())?;
    let out = stage_and_verify(runner, &worker, &private, &priv_path, it, false).map(drop);
    let _ = fs::remove_dir_all(&priv_path);
    out
}

/// `_apt`'s user id, read with the thread-safe `getpwnam_r`.
pub(crate) fn apt_user() -> Option<u32> {
    let name = std::ffi::CString::new("_apt").ok()?;
    let mut buf = vec![0 as libc::c_char; 4096];
    // SAFETY: all-zero is a valid `passwd` (null pointers, zero ids) before the call fills it.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call; `buf` outlives every use of `pw`'s strings, and
    // only the plain `pw_uid` is read afterwards.
    let rc = unsafe { libc::getpwnam_r(name.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) };
    (rc == 0 && !out.is_null()).then_some(pw.pw_uid)
}

trait NoFollow {
    fn custom_flags_nofollow(&mut self) -> &mut Self;
}

impl NoFollow for fs::OpenOptions {
    fn custom_flags_nofollow(&mut self) -> &mut Self {
        use std::os::unix::fs::OpenOptionsExt;
        self.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
    }
}

/// apt's archives lock (`/var/cache/apt/archives/lock`), the same fcntl lock apt takes.
struct ArchivesLock(#[allow(dead_code, reason = "holds the lock until it is closed")] fs::File);

fn archives_lock(cfg: &Config) -> Result<ArchivesLock> {
    use std::os::fd::AsRawFd;
    let dir = cfg.path(ARCHIVES);
    store::ensure_dir(&dir, 0o755).map_err(|e| HelperError::failed(e.to_string()))?;
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags_nofollow()
        .open(dir.join("lock"))
        .map_err(|e| HelperError::failed(e.to_string()))?;
    // SAFETY: an all-zero `flock` is a valid value of this plain C struct.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    fl.l_whence = libc::SEEK_SET as libc::c_short;
    // SAFETY: a valid descriptor and lock description for the call.
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_OFD_SETLK, &mut fl) } != 0 {
        return Err(HelperError::new(Kind::Busy, "another package manager is running"));
    }
    Ok(ArchivesLock(f))
}

/// What the fetch tells its caller while it runs.
pub struct Hooks<'a> {
    /// `Transfer` JSON, at most ten a second and only on change.
    pub transfer: &'a (dyn Fn(&str) + Sync),
    pub output: &'a (dyn Fn(&str) + Sync),
    pub cancelled: &'a (dyn Fn() -> bool + Sync),
}

/// Fetch, verify and move. `Err` only when apt's archives lock is busy (the real run would fail too).
pub fn prefetch(cfg: &Config, runner: &Arc<dyn Runner>, token: &str, m: &Manifest, s: &Settings, h: &Hooks<'_>) -> Result<Report> {
    let began = Instant::now();
    let mut report = Report { left_to_apt: m.left_to_apt.clone(), sha512_missing: m.without_sha512(), ..Report::default() };
    if m.items.is_empty() {
        report.complete = m.left_to_apt.is_empty();
        return Ok(report);
    }
    // The stage: root's, on the same filesystem as the cache (an atomic rename).
    let parent = cfg.path(STAGE);
    store::ensure_dir(&parent, 0o755).map_err(|e| HelperError::failed(e.to_string()))?;
    let name: String = token.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(64).collect();
    let name = format!("{name}-{}", std::process::id());
    let stage = Stage { parent: parent.clone(), name: name.clone() };
    let root = parent.join(&name);
    if let Ok(d) = Dir::open(&parent) {
        d.remove_tree(OsStr::new(&name));
    }
    fs::create_dir(&root).map_err(|e| HelperError::failed(e.to_string()))?;
    let shards = shard(&m.items, s);
    report.workers = shards.len();
    // SAFETY: `geteuid` has no preconditions.
    let is_root = unsafe { libc::geteuid() } == 0;
    let apt_uid = if is_root { apt_user() } else { None };
    let dirs: Vec<PathBuf> = (0..shards.len()).map(|k| root.join(format!("w{k}"))).collect();
    for d in &dirs {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(d).map_err(|e| HelperError::failed(e.to_string()))?;
        if let Some(uid) = apt_uid {
            let _ = std::os::unix::fs::chown(d, Some(uid), Some(0));
        }
    }
    let stop: Vec<AtomicBool> = (0..shards.len()).map(|_| AtomicBool::new(false)).collect();
    let ended: Vec<AtomicBool> = (0..shards.len()).map(|_| AtomicBool::new(false)).collect();
    let total: u64 = m.items.iter().map(|i| i.size).sum();
    let limit = if s.limit_kbps > 0 { Some(format!("{}k", (s.limit_kbps / shards.len() as u64).max(1))) } else { None };
    let last_sent = Mutex::new(String::new());
    let peak = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for (k, list) in shards.iter().enumerate() {
            let (dir, stop, ended, limit) = (&dirs[k], &stop[k], &ended[k], &limit);
            let runner = runner.clone();
            scope.spawn(move || {
                let what: Vec<String> = list.iter().map(|i| format!("{}:{}={}", m.items[*i].name, m.items[*i].arch, m.items[*i].version)).collect();
                let mut a: Vec<String> = ["download", "-o", "Acquire::Retries=3"].map(String::from).to_vec();
                if let Some(l) = limit {
                    a.extend(["-o".into(), format!("Acquire::http::Dl-Limit={l}"), "-o".into(), format!("Acquire::https::Dl-Limit={l}")]);
                }
                a.extend(what);
                let words: Vec<&str> = a.iter().map(String::as_str).collect();
                let mut watch = |_: Option<&str>| stop.load(Ordering::Relaxed);
                let io = Io { env: pk::APT_ENV, dir: Some(dir), watch: Some(&mut watch), download_job: true, ..Io::default() };
                // A worker that fails leaves its files missing or partial: they are left to apt.
                let _ = runner.run_io(Tool::AptGet, &words, io);
                ended.store(true, Ordering::Release);
            });
        }
        // The progress loop: real bytes on disk, a 1 s rate window, a stall watchdog, cancel.
        let mut window: Vec<(Instant, u64)> = Vec::new();
        let mut last_move: Vec<(u64, Instant)> = vec![(0, Instant::now()); shards.len()];
        loop {
            let all_done = ended.iter().all(|e| e.load(Ordering::Acquire));
            let per: Vec<u64> = dirs.iter().map(|d| bytes_below(d)).collect();
            let done: u64 = per.iter().sum::<u64>().min(total);
            let done = done.max(peak.load(Ordering::Relaxed));
            peak.store(done, Ordering::Relaxed);
            let now = Instant::now();
            window.push((now, done));
            window.retain(|(t, _)| now.duration_since(*t) <= Duration::from_secs(1));
            let rate = match (window.first(), window.last()) {
                (Some(a), Some(b)) if b.0 > a.0 => ((b.1 - a.1) as f64 / b.0.duration_since(a.0).as_secs_f64()) as u64,
                _ => 0,
            };
            for (k, bytes) in per.iter().enumerate() {
                if *bytes != last_move[k].0 {
                    last_move[k] = (*bytes, now);
                } else if !ended[k].load(Ordering::Acquire) && now.duration_since(last_move[k].1) >= s.stall {
                    stop[k].store(true, Ordering::Relaxed);
                }
            }
            if (h.cancelled)() {
                stop.iter().for_each(|x| x.store(true, Ordering::Relaxed));
            }
            let files_done = m.items.iter().enumerate().filter(|(i, it)| {
                let k = shards.iter().position(|w| w.contains(i)).unwrap_or(0);
                fs::metadata(dirs[k].join(&it.file)).is_ok_and(|md| md.len() == it.size)
            }).count();
            let eta = (total - done).checked_div(rate);
            let active: Vec<Value> = m
                .items
                .iter()
                .enumerate()
                .filter_map(|(i, it)| {
                    let k = shards.iter().position(|w| w.contains(&i))?;
                    let have = fs::metadata(dirs[k].join(&it.file)).map(|md| md.len()).or_else(|_| fs::metadata(dirs[k].join("partial").join(&it.file)).map(|md| md.len())).ok()?;
                    (have < it.size).then(|| json!({"file": it.file, "done": have, "total": it.size}))
                })
                .take(8)
                .collect();
            let t = json!({
                "done": done, "total": total, "rate": rate, "eta": eta, "files_done": files_done, "files_total": m.items.len(),
                "workers": shards.len(), "active": active, "rejected": 0, "left_to_apt": m.left_to_apt.len(),
            })
            .to_string();
            {
                let mut last = last_sent.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if *last != t {
                    (h.transfer)(&t);
                    *last = t;
                }
            }
            if all_done {
                break;
            }
            std::thread::sleep(s.tick);
        }
    });
    report.cancelled = (h.cancelled)();
    if report.cancelled {
        return Ok(report);
    }
    // Copy each file into root's private folder and verify the copy, at most two at once.
    let private_path = root.join("verified");
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&private_path).map_err(|e| HelperError::failed(e.to_string()))?;
    }
    let private = Dir::open(&private_path).map_err(|e| HelperError::failed(e.to_string()))?;
    let workers: Vec<std::io::Result<Dir>> = dirs.iter().map(|d| Dir::open(d)).collect();
    let checks: Vec<(usize, usize)> = shards.iter().enumerate().flat_map(|(k, l)| l.iter().map(move |i| (k, *i))).collect();
    let results: Vec<(usize, usize, std::result::Result<fs::File, String>)> = checks
        .chunks(2)
        .flat_map(|pair| {
            std::thread::scope(|scope| {
                let hs: Vec<_> = pair
                    .iter()
                    .map(|(k, i)| {
                        let (it, runner, private, private_path) = (&m.items[*i], runner.clone(), &private, &private_path);
                        let worker = &workers[*k];
                        let (k, i) = (*k, *i);
                        scope.spawn(move || {
                            let r = match worker {
                                Ok(w) => stage_and_verify(&runner, w, private, private_path, it, is_root),
                                Err(e) => Err(e.to_string()),
                            };
                            (k, i, r)
                        })
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().unwrap_or((0, 0, Err("the check stopped".into())))).collect::<Vec<_>>()
            })
        })
        .collect();
    let mut good: Vec<(usize, fs::File)> = Vec::new();
    for (k, i, r) in results {
        let it = &m.items[i];
        match r {
            Ok(f) => good.push((i, f)),
            Err(why) => {
                let name = OsStr::new(&it.file);
                if let Ok(Ok(true)) = workers[k].as_ref().map(|w| w.exists(name)) {
                    if let Ok(w) = &workers[k] {
                        let _ = w.unlink(name);
                    }
                    (h.output)(&format!("rejected {}: {why}", it.file));
                    report.rejected.push(it.file.clone());
                }
                report.left_to_apt.push(it.file.clone());
            }
        }
    }
    let mut cached_bad = false;
    if !good.is_empty() || !m.cached.is_empty() {
        let _lock = archives_lock(cfg)?;
        let cache = Dir::open_below(&cfg.root, ARCHIVES).map_err(|e| HelperError::failed(e.to_string()))?;
        for (i, file) in good {
            let it = &m.items[i];
            let name = OsStr::new(&it.file);
            // The very inode that was checked: renamed (never replacing anything) and found again.
            let published = private.rename_new(name, &cache, name).and_then(|()| {
                let (a, b) = (crate::dirfd::fstat(&file)?, cache.stat_at(name)?);
                if (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino) { Ok(()) } else { Err(std::io::Error::other("a different file")) }
            });
            match published {
                Ok(()) => {
                    report.bytes += it.size;
                    report.verified.push(it.file.clone());
                }
                // Already there (another run) or another filesystem: apt checks and fetches it itself.
                Err(_) => report.left_to_apt.push(it.file.clone()),
            }
        }
        // Files that were in the cache already: the same checks, or they go (apt fetches them).
        for it in &m.cached {
            let name = OsStr::new(&it.file);
            match open_plain(&cache, name, it.size).and_then(|f| digests_ok(&f, it)) {
                Ok(()) => report.cached_ok.push(it.file.clone()),
                Err(why) => {
                    cached_bad = true;
                    if cache.stat_at(name).is_ok_and(|st| crate::dirfd::kind(&st) == libc::S_IFREG) && cache.unlink(name).is_ok() {
                        (h.output)(&format!("rejected the cached {}: {why}", it.file));
                        report.rejected.push(it.file.clone());
                    }
                    report.left_to_apt.push(it.file.clone());
                }
            }
        }
    }
    report.left_to_apt.extend(m.unverifiable.iter().cloned());
    drop(stage);
    report.seconds = began.elapsed().as_secs_f64();
    report.complete = report.left_to_apt.is_empty()
        && !cached_bad
        && m.unverifiable.is_empty()
        && report.verified.len() == m.items.len()
        && report.cached_ok.len() == m.cached.len();
    if !report.complete && !report.verified.is_empty() {
        let n = m.items.len() + m.left_to_apt.len();
        (h.output)(&format!(
            "Parallel download finished {} of {n} files; apt fetches the other {}.",
            report.verified.len(),
            n - report.verified.len()
        ));
    }
    Ok(report)
}

#[cfg(test)]
mod tests;
