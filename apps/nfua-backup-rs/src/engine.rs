//! Plain-folder versioned backup engine using `rsync --link-dest` mirroring `nfua_backup.engine`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nfua_common_rs::paths;
use serde_json::{json, Map, Value};

static PLAN_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// A destination path for planning that does not exist (and is never created).
fn absent_plan_root() -> PathBuf {
    let parent = paths::runtime_dir().join("backup");
    loop {
        let seq = PLAN_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let cand = parent.join(format!(
            "plan-{}-{}-{seq}",
            std::process::id(),
            (now_unix() * 1000.0) as u64
        ));
        if fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
    }
}

use crate::conditions::which;
use crate::drives;
use crate::fmt_util::{format_stamp, is_version_name, now_unix, parse_stamp, LocalTm};
use crate::safety;
use crate::settings::{self, BackupSettings, BackupSource, FOLDER, VERSION};

/// rsync exit codes that still produce a usable version. Only `0` means every file was
/// copied; `23` (some files could not be transferred) and `24` (files vanished while copying)
/// give a partial version.
pub const OK_CODES: &[i32] = &[0, 23, 24];

pub fn rsync_bin() -> Option<PathBuf> {
    if let Some(v) = env::var_os("NFUA_BACKUP_RSYNC").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    which("rsync")
}

/// True when this rsync has `--fsync` (asked once per binary through `rsync --help`).
pub fn rsync_supports_fsync(bin: &Path) -> bool {
    static CACHE: Mutex<Option<HashMap<PathBuf, bool>>> = Mutex::new(None);
    if let Ok(guard) = CACHE.lock() {
        if let Some(v) = guard.as_ref().and_then(|m| m.get(bin)) {
            return *v;
        }
    }
    let found = Command::new(bin)
        .arg("--help")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.trim_start().starts_with("--fsync"))
        })
        .unwrap_or(false);
    if let Ok(mut guard) = CACHE.lock() {
        guard
            .get_or_insert_with(HashMap::new)
            .insert(bin.to_path_buf(), found);
    }
    found
}

/// True when a folder version finished with every file copied. Versions written before this
/// flag existed count as complete only when their status is `ok`.
pub fn is_complete(manifest: &Map<String, Value>) -> bool {
    match manifest.get("complete").and_then(Value::as_bool) {
        Some(c) => c,
        None => manifest.get("status").and_then(Value::as_str) == Some("ok"),
    }
}

fn open_for_sync(path: &Path, dir: bool) -> io::Result<fs::File> {
    let mut flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    if dir {
        flags |= libc::O_DIRECTORY;
    }
    OpenOptions::new().read(true).custom_flags(flags).open(path)
}

fn fsync_file(f: &fs::File) -> io::Result<()> {
    match f.sync_all() {
        // Some file systems cannot sync directories; their data is covered by `syncfs`.
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::EROFS)) => Ok(()),
        other => other,
    }
}

/// `fsync` one directory (its entries reach the disk).
pub fn sync_dir(path: &Path) -> io::Result<()> {
    fsync_file(&open_for_sync(path, true)?)
}

fn syncfs_at(path: &Path) -> io::Result<()> {
    let f = open_for_sync(path, true)?;
    if unsafe { libc::syncfs(f.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Flush a finished version to the drive: the whole file system first, then every directory
/// (and every file too when rsync could not `--fsync` them itself).
fn flush_tree(root: &Path, files_too: bool) -> io::Result<()> {
    syncfs_at(root)?;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            // Folders copied without read permission were flushed by `syncfs` above.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => continue,
            Err(e) => return Err(e),
        };
        for entry in rd {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push(entry.path());
            } else if files_too && ft.is_file() {
                match open_for_sync(&entry.path(), false) {
                    Ok(f) => fsync_file(&f)?,
                    // Unreadable copies (mode 000) were flushed by `syncfs` above.
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
                    Err(e) => return Err(e),
                }
            }
        }
        match open_for_sync(&dir, true) {
            Ok(f) => fsync_file(&f)?,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn rsync_version() -> Option<String> {
    let b = rsync_bin()?;
    let out = Command::new(b).arg("--version").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let idx = text.find("version ")?;
    let rest = &text[idx + 8..];
    let ver = rest.split_whitespace().next()?;
    Some(ver.to_string())
}

pub fn hostname() -> String {
    if let Ok(h) = env::var("NFUA_BACKUP_HOST") {
        if !h.is_empty() {
            return h;
        }
    }
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if rc == 0 {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let s = String::from_utf8_lossy(&buf[..len]).trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    "computer".to_string()
}

pub fn set_name() -> String {
    let user = env::var("USER")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            settings::home()
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
        })
        .unwrap_or_else(|| "user".to_string());
    let host = hostname();
    let raw = format!("{user}-{host}");
    let mut out = String::with_capacity(raw.len());
    let mut prev_us = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
            prev_us = false;
        } else if !prev_us {
            out.push('_');
            prev_us = true;
        }
    }
    out
}

pub fn set_dir(target: &Path) -> PathBuf {
    target.join(FOLDER).join(set_name())
}

#[derive(Debug, Clone)]
pub struct SnapshotEntry {
    pub name: String,
    pub path: PathBuf,
    pub time: Option<f64>,
    pub manifest: Map<String, Value>,
}

pub fn read_manifest(snap: &Path) -> Map<String, Value> {
    let mp = snap.join("manifest.json");
    let Ok(mut f) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&mp)
    else {
        return Map::new();
    };
    if !f.metadata().is_ok_and(|m| m.is_file() && m.len() <= 8 * 1024 * 1024) {
        return Map::new();
    }
    let mut bytes = Vec::new();
    if f.read_to_end(&mut bytes).is_err() {
        return Map::new();
    }
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Complete snapshots in `sdir`, newest first.
pub fn snapshots(sdir: &Path) -> Vec<SnapshotEntry> {
    let Ok(rd) = fs::read_dir(sdir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let p = entry.path();
        if is_version_name(&name) && p.is_dir() {
            let manifest = read_manifest(&p);
            out.push(SnapshotEntry {
                time: parse_stamp(&name),
                name,
                path: p,
                manifest,
            });
        }
    }
    out.sort_by(|a, b| b.name.cmp(&a.name));
    out
}

/// Find a snapshot by exact name, `"latest"`/`"newest"`, or date/time prefix.
pub fn find(sdir: &Path, name: &str) -> Option<SnapshotEntry> {
    let snaps = snapshots(sdir);
    if snaps.is_empty() {
        return None;
    }
    if matches!(name, "" | "latest" | "newest") {
        return snaps.into_iter().next();
    }
    if let Some(exact) = snaps.iter().find(|s| s.name == name) {
        return Some(exact.clone());
    }
    let norm = name.replace(' ', "_").replace(':', "");
    snaps.into_iter().find(|s| s.name.starts_with(&norm))
}

/// Retention for a backup set: the keep rules count complete versions only, so partial ones
/// can never push a complete version out. The newest complete version is always kept. Partial
/// versions newer than it are kept too (they hold the latest copies that could be read);
/// partial versions older than it are dropped, because a later complete version replaces them.
/// With no complete version at all, nothing is deleted.
pub fn retention_plan(
    snaps: &[SnapshotEntry],
    keep_last: i64,
    keep_daily: i64,
    keep_weekly: i64,
    keep_monthly: i64,
    now_opt: Option<f64>,
) -> (Vec<String>, Vec<String>) {
    let (complete, partial): (Vec<SnapshotEntry>, Vec<SnapshotEntry>) = snaps
        .iter()
        .cloned()
        .partition(|s| is_complete(&s.manifest));
    let Some(newest_complete) = complete.iter().map(|s| s.name.clone()).max() else {
        let mut all: Vec<String> = snaps.iter().map(|s| s.name.clone()).collect();
        all.sort_by(|a, b| b.cmp(a));
        return (all, Vec::new());
    };
    let (mut keep, mut del) = prune_plan(
        &complete,
        keep_last,
        keep_daily,
        keep_weekly,
        keep_monthly,
        now_opt,
    );
    for p in partial {
        if p.name > newest_complete {
            keep.push(p.name);
        } else {
            del.push(p.name);
        }
    }
    keep.sort_by(|a, b| b.cmp(a));
    del.sort_by(|a, b| b.cmp(a));
    (keep, del)
}

/// Compute `(keep_names, delete_names)` according to keep rules; newest version is always kept.
pub fn prune_plan(
    snaps: &[SnapshotEntry],
    keep_last: i64,
    keep_daily: i64,
    keep_weekly: i64,
    keep_monthly: i64,
    now_opt: Option<f64>,
) -> (Vec<String>, Vec<String>) {
    let now = now_opt.unwrap_or_else(now_unix);
    let mut sorted = snaps.to_vec();
    sorted.sort_by(|a, b| b.name.cmp(&a.name));
    let mut kept: HashSet<String> = HashSet::new();
    let last_n = keep_last.max(1) as usize;
    for s in sorted.iter().take(last_n) {
        kept.insert(s.name.clone());
    }
    type RuleSpec = (i64, f64, fn(LocalTm) -> String);
    let rules: [RuleSpec; 3] = [
        (keep_daily, 1.0, |tm| {
            format!("{:04}-{:02}-{:02}", tm.year, tm.month, tm.day)
        }),
        (keep_weekly, 7.0, |tm| {
            let (y, w) = tm.iso_week();
            format!("{y}-{w:02}")
        }),
        (keep_monthly, 31.0, |tm| {
            format!("{:04}-{:02}", tm.year, tm.month)
        }),
    ];
    for (n, days, period) in rules {
        if n <= 0 {
            continue;
        }
        let mut seen: HashSet<String> = HashSet::new();
        let cutoff = now - (n as f64) * days * 86_400.0;
        for s in &sorted {
            let t = s.time.unwrap_or(0.0);
            if t < cutoff {
                break;
            }
            let k = period(LocalTm::from_unix(t.floor() as i64));
            if seen.insert(k) {
                kept.insert(s.name.clone());
            }
        }
    }
    let keep_names = sorted
        .iter()
        .filter(|s| kept.contains(&s.name))
        .map(|s| s.name.clone())
        .collect();
    let del_names = sorted
        .iter()
        .filter(|s| !kept.contains(&s.name))
        .map(|s| s.name.clone())
        .collect();
    (keep_names, del_names)
}

/// Remove a directory tree, relaxing read-only permissions on directories if needed.
pub fn rmtree(path: &Path) -> io::Result<()> {
    if !path.exists() && fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    if fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    chmod_writable_recursive(path);
    fs::remove_dir_all(path)
}

fn chmod_writable_recursive(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
        if let Ok(rd) = fs::read_dir(path) {
            for e in rd.flatten() {
                chmod_writable_recursive(&e.path());
            }
        }
    }
}

/// Delete one complete version (renamed first to `.deleting-<name>`).
pub fn delete(sdir: &Path, name: &str) -> Result<(), String> {
    safety::require()?;
    if !is_version_name(name) {
        return Err(format!("not a version name: {name:?}"));
    }
    let src = sdir.join(name);
    if !src.is_dir() || !src.join("manifest.json").is_file() {
        return Err(format!("no such version: {name}"));
    }
    safety::check_write(&src)?;
    let gone = sdir.join(format!(".deleting-{name}"));
    fs::rename(&src, &gone).map_err(|e| e.to_string())?;
    rmtree(&gone).map_err(|e| e.to_string())
}

/// Remove leftover `.partial-*` and `.deleting-*` directories.
pub fn sweep(sdir: &Path) -> Result<(), String> {
    let Ok(rd) = fs::read_dir(sdir) else {
        return Ok(());
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(".partial-") || name.starts_with(".deleting-") {
            let p = entry.path();
            safety::check_write(&p)?;
            let _ = rmtree(&p);
        }
    }
    Ok(())
}

/// Build rsync exclude lines (standard + user + self-backup dir + sub-mounts under home).
pub fn exclude_lines(s: &BackupSettings, target: &Path, srcs: &[BackupSource]) -> Vec<String> {
    let h = settings::home();
    let mut lines = settings::excludes(s);
    let t = safety::realpath_lenient(target);
    let t_s = t.to_string_lossy();
    for src in srcs {
        let base = if src.kind == "home" {
            if src.path.is_empty() {
                h.clone()
            } else {
                h.join(&src.path)
            }
        } else {
            PathBuf::from(&src.path)
        };
        let base_real = safety::realpath_lenient(&base);
        let base_s = base_real.to_string_lossy();
        let prefix = format!("{}/", base_s.trim_end_matches('/'));
        if t_s == base_s || t_s.starts_with(&prefix) {
            let rel = if src.kind == "home" {
                t.strip_prefix(&h)
                    .map(|r| r.to_string_lossy().to_string())
                    .unwrap_or_else(|_| t_s.trim_start_matches('/').to_string())
            } else {
                t_s.trim_start_matches('/').to_string()
            };
            lines.push(format!("/{}/", rel.trim_matches('/')));
        }
    }
    if srcs.iter().any(|x| x.kind == "home" && x.path.is_empty()) {
        let h_prefix = format!("{}/", h.to_string_lossy().trim_end_matches('/'));
        for m in drives::mounts() {
            if m.mount.starts_with(&h_prefix) {
                if let Ok(rel) = Path::new(&m.mount).strip_prefix(&h) {
                    lines.push(format!("/{}/", rel.to_string_lossy()));
                }
            }
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    lines.into_iter().filter(|l| seen.insert(l.clone())).collect()
}

/// Group sources into `("home", [...])` and `("root", [...])` rsync relative specs.
pub fn groups(srcs: &[BackupSource]) -> Vec<(&'static str, Vec<String>)> {
    let h = settings::home().to_string_lossy().to_string();
    let mut home_srcs = Vec::new();
    let mut root_srcs = Vec::new();
    for s in srcs {
        if s.kind == "home" {
            if s.path.is_empty() {
                home_srcs.push(format!("{h}/./"));
            } else {
                home_srcs.push(format!("{h}/./{}", s.path));
            }
        } else {
            root_srcs.push(format!("/./{}", s.path.trim_start_matches('/')));
        }
    }
    let mut out = Vec::new();
    if !home_srcs.is_empty() {
        out.push(("home", home_srcs));
    }
    if !root_srcs.is_empty() {
        out.push(("root", root_srcs));
    }
    out
}

pub fn base_args(linked: bool) -> Vec<&'static str> {
    if linked {
        vec!["-a", "--relative", "--no-inc-recursive"]
    } else {
        vec![
            "-rt",
            "--modify-window=2",
            "--relative",
            "--no-inc-recursive",
            "--safe-links",
        ]
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct RsyncStats {
    pub files: u64,
    pub files_new: u64,
    pub bytes: u64,
    pub bytes_new: u64,
}

fn parse_stat_num(text: &str, label: &str) -> u64 {
    let prefix = format!("{label}:");
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(&prefix) {
            let tok = rest.split_whitespace().next().unwrap_or("");
            let clean: String = tok
                .split('.')
                .next()
                .unwrap_or("")
                .chars()
                .filter(|c| c.is_ascii_digit())
                .collect();
            if let Ok(v) = clean.parse::<u64>() {
                return v;
            }
        }
    }
    0
}

pub fn parse_stats(text: &str) -> RsyncStats {
    RsyncStats {
        files: parse_stat_num(text, "Number of files"),
        files_new: parse_stat_num(text, "Number of regular files transferred"),
        bytes: parse_stat_num(text, "Total file size"),
        bytes_new: parse_stat_num(text, "Total transferred file size"),
    }
}

/// Parse one `--info=progress2` line: `123,456  42%  12.34MB/s  0:00:05` -> `(percent, rate, eta)`.
fn parse_progress2(line: &str) -> Option<(u32, String, String)> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    if !parts[0].bytes().all(|b| b.is_ascii_digit() || b == b',') {
        return None;
    }
    let pct_s = parts[1].strip_suffix('%')?;
    let pct: u32 = pct_s.parse().ok()?;
    let eta = parts[3];
    if eta.split(':').count() != 3 {
        return None;
    }
    Some((pct, parts[2].to_string(), eta.to_string()))
}

/// Dry run of rsync to count files and bytes; writes nothing at all.
pub fn plan(s: &BackupSettings, target: &Path, latest: Option<&Path>) -> Map<String, Value> {
    let src_all = settings::sources(s, None);
    let src = settings::present_sources(&src_all, None);
    let missing: Vec<BackupSource> = src_all
        .iter()
        .filter(|x| !src.contains(x))
        .cloned()
        .collect();
    let ex = exclude_lines(s, target, &src);
    let mut out = Map::new();
    out.insert(
        "sources".into(),
        json!(src
            .iter()
            .map(|x| json!({"kind": x.kind, "path": x.path}))
            .collect::<Vec<_>>()),
    );
    out.insert(
        "missing".into(),
        json!(missing
            .iter()
            .map(|x| json!({"kind": x.kind, "path": x.path}))
            .collect::<Vec<_>>()),
    );
    out.insert("excludes".into(), json!(ex));
    out.insert("files".into(), json!(0u64));
    out.insert("bytes".into(), json!(0u64));
    out.insert("files_new".into(), json!(0u64));
    out.insert("bytes_new".into(), json!(0u64));
    out.insert("groups".into(), json!({}));

    let Some(b) = rsync_bin() else {
        out.insert("error".into(), json!("rsync is not installed"));
        return out;
    };
    if src.is_empty() {
        out.insert(
            "error".into(),
            json!("nothing to back up: none of the chosen folders exists"),
        );
        return out;
    }

    // Write-free: `rsync --dry-run` never creates its destination, so the plan points at a
    // folder that does not exist, and the exclude list goes in on standard input. Planning
    // therefore works the same in read-only mode and leaves nothing behind.
    let absent_root = absent_plan_root();

    let mut total_files = 0u64;
    let mut total_bytes = 0u64;
    let mut total_files_new = 0u64;
    let mut total_bytes_new = 0u64;
    let mut group_map = Map::new();
    let ex_text = format!("{}\n", ex.join("\n"));

    for (g, srcs) in groups(&src) {
        let dest = absent_root.join(g);
        let mut cmd = Command::new(&b);
        cmd.args(base_args(true))
            .arg("--dry-run")
            .arg("--stats")
            .arg("--exclude-from=-");
        if let Some(lat) = latest {
            let lg = lat.join(g);
            if lg.is_dir() {
                cmd.arg(format!("--link-dest={}", lg.display()));
            }
        }
        cmd.args(&srcs)
            .arg(format!("{}/", dest.display()))
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let Ok(mut child) = cmd.spawn() else {
            continue;
        };
        let feeder = child.stdin.take().map(|mut stdin| {
            let data = ex_text.clone();
            std::thread::spawn(move || {
                let _ = stdin.write_all(data.as_bytes());
            })
        });
        let res = child.wait_with_output();
        if let Some(h) = feeder {
            let _ = h.join();
        }
        if let Ok(r) = res {
            let stdout = String::from_utf8_lossy(&r.stdout);
            let st = parse_stats(&stdout);
            let rc = r.status.code().unwrap_or(-1);
            group_map.insert(
                g.to_string(),
                json!({
                    "files": st.files,
                    "files_new": st.files_new,
                    "bytes": st.bytes,
                    "bytes_new": st.bytes_new,
                    "rc": rc,
                }),
            );
            total_files += st.files;
            total_bytes += st.bytes;
            total_files_new += st.files_new;
            total_bytes_new += st.bytes_new;
        }
    }
    if latest.is_none() {
        total_bytes_new = total_bytes;
    }
    out.insert("files".into(), json!(total_files));
    out.insert("bytes".into(), json!(total_bytes));
    out.insert("files_new".into(), json!(total_files_new));
    out.insert("bytes_new".into(), json!(total_bytes_new));
    out.insert("groups".into(), Value::Object(group_map));
    out
}

fn chmod_private(path: &Path, mode: u32) {
    if let Ok(f) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        unsafe {
            libc::fchmod(f.as_raw_fd(), mode as libc::mode_t);
        }
    }
}

fn write_private_synced(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?;
    if !f.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination is not a regular file",
        ));
    }
    f.write_all(content)?;
    f.flush()?;
    f.sync_all()?;
    unsafe {
        libc::fchmod(f.as_raw_fd(), 0o600);
    }
    Ok(())
}

/// Handle to cancel an active backup child process group.
#[derive(Clone, Default)]
pub struct CancelHandle {
    pgid: Arc<AtomicI32>,
}

impl CancelHandle {
    pub fn set_pid(&self, pid: u32) {
        self.pgid.store(pid as i32, Ordering::SeqCst);
    }
    pub fn clear(&self) {
        self.pgid.store(0, Ordering::SeqCst);
    }
    pub fn send_sigterm(&self) {
        let pid = self.pgid.load(Ordering::SeqCst);
        if pid > 0 {
            unsafe {
                libc::killpg(pid, libc::SIGTERM);
            }
        }
    }
}

/// Run a complete plain-folder rsync backup, returning the manifest JSON map.
pub fn run_backup(
    s: &BackupSettings,
    target: &Path,
    estimate: Option<&Map<String, Value>>,
    cancel_handle: &CancelHandle,
    progress: &mut dyn FnMut(Map<String, Value>),
    stop: &dyn Fn() -> bool,
) -> Result<Map<String, Value>, String> {
    safety::require()?;
    let b = rsync_bin().ok_or_else(|| "rsync is not installed".to_string())?;
    let sdir = set_dir(target);
    safety::check_write(&sdir)?;
    fs::create_dir_all(&sdir).map_err(|e| e.to_string())?;
    if fs::symlink_metadata(&sdir)
        .map(|m| m.file_type().is_symlink() || !m.is_dir())
        .unwrap_or(true)
    {
        return Err(format!("backup folder is not a real directory: {}", sdir.display()));
    }
    chmod_private(&sdir, 0o700);
    // Mark `NFUA Backup` root and this backup set with `.noindex` so search indexers skip backups.
    let backup_root = target.join(FOLDER);
    if backup_root.is_dir() && safety::check_write(&backup_root.join(".noindex")).is_ok() {
        let _ = write_private_synced(&backup_root.join(".noindex"), b"");
    }
    let _ = write_private_synced(&sdir.join(".noindex"), b"");
    sweep(&sdir)?;

    let linked = drives::links_work(&sdir);
    let snaps = snapshots(&sdir);
    let latest = if linked {
        snaps.first().map(|sn| sn.path.clone())
    } else {
        None
    };

    let src = settings::present_sources(&settings::sources(s, None), None);
    if src.is_empty() {
        return Err("Nothing to back up: none of the chosen folders exists.".to_string());
    }

    let mut started = now_unix();
    let mut name = format_stamp(Some(started));
    while sdir.join(&name).exists() {
        started += 1.0;
        name = format_stamp(Some(started));
    }

    let part = sdir.join(format!(".partial-{name}"));
    safety::check_write(&part)?;
    fs::create_dir_all(&part).map_err(|e| e.to_string())?;
    chmod_private(&part, 0o700);
    // Mark each snapshot root with `.noindex` so search indexers never index restored/backup snapshots.
    let _ = write_private_synced(&part.join(".noindex"), b"");

    let exf = part.join(".excludes");
    let ex = exclude_lines(s, target, &src);
    if let Err(e) = write_private_synced(&exf, format!("{}\n", ex.join("\n")).as_bytes()) {
        let _ = rmtree(&part);
        return Err(e.to_string());
    }

    let gs = groups(&src);
    let est_groups = estimate
        .and_then(|e| e.get("groups"))
        .and_then(Value::as_object);
    let mut group_bytes: HashMap<&str, u64> = HashMap::new();
    let mut total_est: u64 = 0;
    for (g, _) in &gs {
        let b_est = est_groups
            .and_then(|m| m.get(*g))
            .and_then(|v| v.get("bytes"))
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1);
        group_bytes.insert(*g, b_est);
        total_est += b_est;
    }
    let total_est = total_est.max(1) as f64;

    let mut lead: Vec<String> = Vec::new();
    if let Some(nice) = which("nice") {
        lead.push(nice.to_string_lossy().to_string());
        lead.push("-n".into());
        lead.push("10".into());
    }
    if let Some(ionice) = which("ionice") {
        lead.push(ionice.to_string_lossy().to_string());
        lead.push("-c2".into());
        lead.push("-n7".into());
    }

    // rsync flushes every file it writes; without `--fsync` the files are flushed one by one
    // after the copy instead (see `flush_tree`).
    let rsync_fsyncs = rsync_supports_fsync(&b);

    let mut done_pct = 0.0f64;
    let mut stats = RsyncStats::default();
    let mut errors: Vec<String> = Vec::new();
    let mut rc_all = 0i32;

    let copy_res: Result<(), String> = (|| {
        for (g, srcs) in &gs {
            let dest = part.join(g);
            fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
            chmod_private(&dest, 0o700);

            let mut full_argv: Vec<String> = lead.clone();
            full_argv.push(b.to_string_lossy().to_string());
            for a in base_args(linked) {
                full_argv.push(a.to_string());
            }
            full_argv.push("--info=progress2".into());
            full_argv.push("--stats".into());
            if rsync_fsyncs {
                full_argv.push("--fsync".into());
            }
            full_argv.push(format!("--exclude-from={}", exf.display()));
            if let Some(ref lat) = latest {
                let lg = lat.join(g);
                if lg.is_dir() {
                    full_argv.push(format!("--link-dest={}", lg.display()));
                }
            }
            for sp in srcs {
                full_argv.push(sp.clone());
            }
            full_argv.push(format!("{}/", dest.display()));

            let weight = 100.0 * (*group_bytes.get(g).unwrap_or(&1) as f64) / total_est;
            let (rc, st, errs) = run_rsync_child(
                &full_argv,
                g,
                weight,
                done_pct,
                cancel_handle,
                progress,
                stop,
            )?;
            done_pct += weight;
            if stop() {
                return Err("cancelled".to_string());
            }
            if !OK_CODES.contains(&rc) {
                let last_err = errs
                    .last()
                    .map(String::as_str)
                    .unwrap_or("no message");
                return Err(format!("rsync stopped with code {rc}: {last_err}"));
            }
            rc_all = rc_all.max(rc);
            for e in errs {
                if errors.len() < 200 {
                    errors.push(e);
                }
            }
            stats.files += st.files;
            stats.files_new += st.files_new;
            stats.bytes += st.bytes;
            stats.bytes_new += st.bytes_new;
        }
        Ok(())
    })();

    if let Err(err) = copy_res {
        let _ = rmtree(&part);
        return Err(err);
    }

    let _ = fs::remove_file(&exf);
    // Complete only when rsync copied every file (exit 0, nothing reported). A partial
    // version (exit 23/24 or any error line) is kept but never counts for retention.
    let complete = rc_all == 0 && errors.is_empty();
    let status_str = if complete { "ok" } else { "warnings" };

    // Everything must be on the drive before the version is published or anything is pruned.
    if let Err(e) = flush_tree(&part, !rsync_fsyncs) {
        let _ = rmtree(&part);
        return Err(format!("could not write the backup to the drive: {e}"));
    }
    let mut man = Map::new();
    man.insert("format".into(), json!(1));
    man.insert("program".into(), json!("nfua-backup"));
    man.insert("version".into(), json!(VERSION));
    man.insert("name".into(), json!(name));
    man.insert("started".into(), json!(started));
    man.insert("finished".into(), json!(now_unix()));
    man.insert("home".into(), json!(settings::home().to_string_lossy()));
    man.insert(
        "user".into(),
        json!(env::var("USER").unwrap_or_default()),
    );
    man.insert("computer".into(), json!(hostname()));
    man.insert(
        "sources".into(),
        json!(src
            .iter()
            .map(|x| json!({"kind": x.kind, "path": x.path}))
            .collect::<Vec<_>>()),
    );
    man.insert("excludes".into(), json!(ex));
    man.insert("mode".into(), json!(if linked { "linked" } else { "full" }));
    man.insert(
        "based_on".into(),
        match latest.as_ref().and_then(|p| p.file_name()) {
            Some(n) => json!(n.to_string_lossy()),
            None => Value::Null,
        },
    );
    man.insert("status".into(), json!(status_str));
    man.insert("complete".into(), json!(complete));
    let warn_slice: Vec<String> = errors.iter().take(50).cloned().collect();
    man.insert("warnings".into(), json!(warn_slice));
    man.insert("warning_count".into(), json!(errors.len()));
    man.insert("rsync".into(), json!(rsync_version()));
    man.insert("files".into(), json!(stats.files));
    man.insert("files_new".into(), json!(stats.files_new));
    man.insert("bytes".into(), json!(stats.bytes));
    man.insert("bytes_new".into(), json!(stats.bytes_new));

    let man_json = serde_json::to_string_pretty(&Value::Object(man.clone()))
        .map_err(|e| e.to_string())?;
    if let Err(e) = write_private_synced(&part.join("manifest.json"), man_json.as_bytes()) {
        let _ = rmtree(&part);
        return Err(e.to_string());
    }

    if let Err(e) = sync_dir(&part) {
        let _ = rmtree(&part);
        return Err(format!("could not write the backup to the drive: {e}"));
    }

    let final_dir = sdir.join(&name);
    if let Err(e) = fs::rename(&part, &final_dir) {
        let _ = rmtree(&part);
        return Err(e.to_string());
    }
    // The new name must be on the drive before older versions are removed.
    if let Err(e) = sync_dir(&sdir) {
        return Err(format!("could not write the backup to the drive: {e}"));
    }

    if let Ok(sjson) = serde_json::to_string_pretty(&Value::Object(s.to_map())) {
        let _ = write_private_synced(&sdir.join("settings.json"), sjson.as_bytes());
    }

    let mut pruned = Vec::new();
    if complete {
        let (_, gone) = retention_plan(
            &snapshots(&sdir),
            s.keep_last,
            s.keep_daily,
            s.keep_weekly,
            s.keep_monthly,
            None,
        );
        for gname in gone {
            if delete(&sdir, &gname).is_ok() {
                pruned.push(gname);
            }
        }
    } else {
        // Never prune after a partial run: old versions may hold files this run missed.
        man.insert("prune_skipped".into(), json!(true));
    }
    man.insert("pruned".into(), json!(pruned));
    Ok(man)
}

fn spawn_session_child(argv: &[String]) -> io::Result<Child> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("LC_ALL", "C");
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()
}

fn run_rsync_child(
    argv: &[String],
    phase: &str,
    weight: f64,
    done_before: f64,
    cancel_handle: &CancelHandle,
    progress: &mut dyn FnMut(Map<String, Value>),
    stop: &dyn Fn() -> bool,
) -> Result<(i32, RsyncStats, Vec<String>), String> {
    let mut child = spawn_session_child(argv).map_err(|e| e.to_string())?;
    cancel_handle.set_pid(child.id());

    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stderr = child.stderr.take().ok_or("no stderr")?;
    let out_fd = stdout.as_raw_fd();
    let err_fd = stderr.as_raw_fd();
    let mut out_open = true;
    let mut err_open = true;
    let mut out_buf: Vec<u8> = Vec::new();
    let mut err_buf: Vec<u8> = Vec::new();
    let mut stats_lines: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut last_report = Instant::now().checked_sub(Duration::from_secs(1)).unwrap_or_else(Instant::now);

    let mut chunk = [0u8; 65536];
    while out_open || err_open {
        if stop() {
            cancel_handle.send_sigterm();
        }
        let mut fds = [
            libc::pollfd {
                fd: if out_open { out_fd } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if err_open { err_fd } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 500) };
        if rc <= 0 {
            continue;
        }
        if out_open && (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            match stdout.read(&mut chunk) {
                Ok(0) | Err(_) => out_open = false,
                Ok(n) => {
                    out_buf.extend_from_slice(&chunk[..n]);
                    let mut start = 0;
                    for i in 0..out_buf.len() {
                        if out_buf[i] == b'\r' || out_buf[i] == b'\n' {
                            let line = String::from_utf8_lossy(&out_buf[start..i]).to_string();
                            start = i + 1;
                            if let Some((pct, rate, eta)) = parse_progress2(&line) {
                                let now = Instant::now();
                                if now.duration_since(last_report) >= Duration::from_millis(500) {
                                    last_report = now;
                                    let p = (done_before + weight * (pct as f64) / 100.0).min(99.0);
                                    let mut pm = Map::new();
                                    pm.insert("phase".into(), json!(phase));
                                    pm.insert("percent".into(), json!(p));
                                    pm.insert("rate".into(), json!(rate));
                                    pm.insert("eta".into(), json!(eta));
                                    progress(pm);
                                }
                            } else if !line.trim().is_empty() {
                                stats_lines.push(line);
                            }
                        }
                    }
                    if start > 0 {
                        out_buf.drain(..start);
                    }
                }
            }
        }
        if err_open && (fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            match stderr.read(&mut chunk) {
                Ok(0) | Err(_) => err_open = false,
                Ok(n) => {
                    err_buf.extend_from_slice(&chunk[..n]);
                    let mut start = 0;
                    for i in 0..err_buf.len() {
                        if err_buf[i] == b'\n' {
                            let line = String::from_utf8_lossy(&err_buf[start..i])
                                .trim()
                                .to_string();
                            start = i + 1;
                            if !line.is_empty() && errors.len() < 200 {
                                errors.push(line);
                            }
                        }
                    }
                    if start > 0 {
                        err_buf.drain(..start);
                    }
                }
            }
        }
    }
    if !out_buf.is_empty() {
        let tail = String::from_utf8_lossy(&out_buf).trim().to_string();
        if !tail.is_empty() {
            stats_lines.push(tail);
        }
    }
    if !err_buf.is_empty() {
        let tail = String::from_utf8_lossy(&err_buf).trim().to_string();
        if !tail.is_empty() && errors.len() < 200 {
            errors.push(tail);
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    cancel_handle.clear();
    let code = status.code().unwrap_or(1);
    Ok((code, parse_stats(&stats_lines.join("\n")), errors))
}

/// Walk a snapshot folder to compute `(own_bytes, total_bytes)` (files with `nlink == 1` vs all).
pub fn snapshot_size(path: &Path) -> (u64, u64) {
    let mut own = 0u64;
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.is_dir() && !meta.file_type().is_symlink() {
                stack.push(p);
            } else if !meta.is_dir() {
                let sz = meta.len();
                total += sz;
                if meta.nlink() == 1 {
                    own += sz;
                }
            }
        }
    }
    (own, total)
}

#[cfg(test)]
mod retention_tests {
    use super::*;

    fn snap(name: &str, manifest: Value) -> SnapshotEntry {
        SnapshotEntry {
            name: name.to_string(),
            path: PathBuf::new(),
            time: parse_stamp(name),
            manifest: manifest.as_object().cloned().unwrap_or_default(),
        }
    }

    fn done(name: &str) -> SnapshotEntry {
        snap(name, json!({"status": "ok", "complete": true}))
    }

    fn partial(name: &str) -> SnapshotEntry {
        snap(name, json!({"status": "warnings", "complete": false}))
    }

    #[test]
    fn completeness_flag_and_older_manifests() {
        assert!(is_complete(&done("2026-11-01_100000").manifest));
        assert!(!is_complete(&partial("2026-11-01_100000").manifest));
        // Written before the flag existed: status decides.
        assert!(is_complete(&snap("2026-11-01_100000", json!({"status": "ok"})).manifest));
        assert!(!is_complete(
            &snap("2026-11-01_100000", json!({"status": "warnings"})).manifest
        ));
        // No readable manifest: never counted as complete.
        assert!(!is_complete(&Map::new()));
    }

    #[test]
    fn partial_versions_never_push_out_the_newest_complete_one() {
        let snaps = vec![
            partial("2026-11-28_120000"),
            partial("2026-11-28_110000"),
            partial("2026-11-28_100000"),
            done("2026-11-27_100000"),
            done("2026-11-26_100000"),
        ];
        let now = parse_stamp("2026-11-28_120000");
        let (keep, del) = retention_plan(&snaps, 1, 0, 0, 0, now);
        assert!(keep.contains(&"2026-11-27_100000".to_string()), "{keep:?}");
        // Partial versions newer than the newest complete one stay.
        for p in ["2026-11-28_120000", "2026-11-28_110000", "2026-11-28_100000"] {
            assert!(keep.contains(&p.to_string()), "{p} must stay: {keep:?}");
        }
        assert_eq!(del, vec!["2026-11-26_100000".to_string()]);
    }

    #[test]
    fn keep_rules_count_complete_versions_only() {
        let snaps = vec![
            partial("2026-11-28_120000"),
            done("2026-11-28_110000"),
            partial("2026-11-28_100000"),
            done("2026-11-27_100000"),
            done("2026-11-26_100000"),
            partial("2026-11-25_100000"),
        ];
        let (keep, del) = retention_plan(&snaps, 2, 0, 0, 0, parse_stamp("2026-11-28_120000"));
        assert_eq!(
            keep,
            vec![
                "2026-11-28_120000".to_string(),
                "2026-11-28_110000".to_string(),
                "2026-11-27_100000".to_string(),
            ]
        );
        assert_eq!(
            del,
            vec![
                "2026-11-28_100000".to_string(),
                "2026-11-26_100000".to_string(),
                "2026-11-25_100000".to_string(),
            ]
        );
    }

    #[test]
    fn nothing_is_deleted_without_a_complete_version() {
        let snaps = vec![
            partial("2026-11-28_120000"),
            partial("2026-11-27_120000"),
            snap("2026-11-26_120000", json!({})),
        ];
        let (keep, del) = retention_plan(&snaps, 1, 0, 0, 0, None);
        assert_eq!(keep.len(), 3);
        assert!(del.is_empty());
    }

    #[test]
    fn flush_tree_syncs_files_and_directories() {
        let root = env::temp_dir().join(format!("nfua-backup-flush-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("home/a/b")).unwrap();
        fs::write(root.join("home/a/b/f"), b"data").unwrap();
        fs::write(root.join("home/a/locked"), b"x").unwrap();
        fs::set_permissions(root.join("home/a/locked"), fs::Permissions::from_mode(0o000)).unwrap();
        fs::create_dir_all(root.join("home/closed/inner")).unwrap();
        fs::set_permissions(root.join("home/closed"), fs::Permissions::from_mode(0o000)).unwrap();
        flush_tree(&root, true).expect("flush with files");
        flush_tree(&root, false).expect("flush directories only");
        sync_dir(&root).expect("sync dir");
        fs::set_permissions(root.join("home/a/locked"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(root.join("home/closed"), fs::Permissions::from_mode(0o700)).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fsync_probe_reads_rsync_help() {
        if let Some(b) = rsync_bin() {
            // Probing twice answers from the cache the second time.
            assert_eq!(rsync_supports_fsync(&b), rsync_supports_fsync(&b));
        }
        assert!(!rsync_supports_fsync(Path::new("/nonexistent/rsync-standin")));
    }
}
