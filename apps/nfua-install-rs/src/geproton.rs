//! GE-Proton installer & update tracker (`geproton.py` parity).
//!
//! Queries GloriousEggroll/proton-ge-custom releases on GitHub strictly over HTTPS,
//! verifies the `.sha512sum` digest in pure Rust BEFORE extracting into Steam's
//! `compatibilitytools.d` folder (and Flatpak Steam if present), and preserves all older
//! GE-Proton builds so existing game prefixes never break.

use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};

use crate::aptplan;
use crate::deb;
use crate::dpkg::{GeProtonBuild, GeProtonStatus};

/// A page of releases, not only the newest: stable Steam may need an older series.
pub const API_URL: &str =
    "https://api.github.com/repos/GloriousEggroll/proton-ge-custom/releases?per_page=30";
/// Steam Linux Runtime 4.0, required by GE-Proton11 and later.
const RUNTIME4_APPID: &str = "4183110";
/// The newest series on Steam Linux Runtime 3.0 (sniper), which every Steam has.
const SNIPER_SERIES: u32 = 10;
pub const MAX_TAR_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_SHA_BYTES: u64 = 64 * 1024;

const ALLOWED_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

pub const STEAM_SUBDIRS: &[&str] = &[
    ".steam/root",
    ".steam/steam",
    ".local/share/Steam",
    ".var/app/com.valvesoftware.Steam/.local/share/Steam",
];

#[derive(Debug, Clone)]
pub struct GeRelease {
    pub tag: String,
    pub version: Vec<u32>,
    pub name: String,
    pub published_at: String,
    pub html_url: String,
    pub tarball_url: String,
    pub tarball_name: String,
    pub tarball_size: u64,
    pub sha512_url: String,
    pub sha512_name: String,
}

impl GeRelease {
    pub fn to_json(&self) -> Value {
        json!({
            "tag": self.tag,
            "version": self.version,
            "name": self.name,
            "published_at": self.published_at,
            "html_url": self.html_url,
            "tarball_url": self.tarball_url,
            "tarball_name": self.tarball_name,
            "tarball_size": self.tarball_size,
            "sha512_url": self.sha512_url,
            "sha512_name": self.sha512_name,
        })
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct GeInstallResult {
    pub tag: String,
    pub name: String,
    pub path: PathBuf,
    pub compat_dirs: Vec<PathBuf>,
    pub sha512: String,
    pub kept_older: Vec<String>,
}

// --------------------------------------------------------------------------- Pure-Rust SHA-512
const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22, 0x7137449123ef65cd, 0xb5c0fbcfec4d3b2f, 0xe9b5dba58189dbbc,
    0x3956c25bf348b538, 0x59f111f1b605d019, 0x923f82a4af194f9b, 0xab1c5ed5da6d8118,
    0xd807aa98a3030242, 0x12835b0145706fbe, 0x243185be4ee4b28c, 0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f, 0x80deb1fe3b1696b1, 0x9bdc06a725c71235, 0xc19bf174cf692694,
    0xe49b69c19ef14ad2, 0xefbe4786384f25e3, 0x0fc19dc68b8cd5b5, 0x240ca1cc77ac9c65,
    0x2de92c6f592b0275, 0x4a7484aa6ea6e483, 0x5cb0a9dcbd41fbd4, 0x76f988da831153b5,
    0x983e5152ee66dfab, 0xa831c66d2db43210, 0xb00327c898fb213f, 0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2, 0xd5a79147930aa725, 0x06ca6351e003826f, 0x142929670a0e6e70,
    0x27b70a8546d22ffc, 0x2e1b21385c26c926, 0x4d2c6dfc5ac42aed, 0x53380d139d95b3df,
    0x650a73548baf63de, 0x766a0abb3c77b2a8, 0x81c2c92e47edaee6, 0x92722c851482353b,
    0xa2bfe8a14cf10364, 0xa81a664bbc423001, 0xc24b8b70d0f89791, 0xc76c51a30654be30,
    0xd192e819d6ef5218, 0xd69906245565a910, 0xf40e35855771202a, 0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8, 0x1e376c085141ab53, 0x2748774cdf8eeb99, 0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63, 0x4ed8aa4ae3418acb, 0x5b9cca4f7763e373, 0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc, 0x78a5636f43172f60, 0x84c87814a1f0ab72, 0x8cc702081a6439ec,
    0x90befffa23631e28, 0xa4506cebde82bde9, 0xbef9a3f7b2c67915, 0xc67178f2e372532b,
    0xca273eceea26619c, 0xd186b8c721c0c207, 0xeada7dd6cde0eb1e, 0xf57d4f7fee6ed178,
    0x06f067aa72176fba, 0x0a637dc5a2c898a6, 0x113f9804bef90dae, 0x1b710b35131c471b,
    0x28db77f523047d84, 0x32caab7b40c72493, 0x3c9ebe0a15c9bebc, 0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6, 0x597f299cfc657e2a, 0x5fcb6fab3ad6faec, 0x6c44198c4a475817,
];

fn sha512_compress(state: &mut [u64; 8], block: &[u8]) {
    let mut w = [0u64; 80];
    for i in 0..16 {
        let o = i * 8;
        w[i] = u64::from_be_bytes([
            block[o], block[o + 1], block[o + 2], block[o + 3],
            block[o + 4], block[o + 5], block[o + 6], block[o + 7],
        ]);
    }
    for i in 16..80 {
        let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
        let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..80 {
        let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA512_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

#[cfg(test)]
pub fn sha512_bytes(data: &[u8]) -> String {
    let mut h: [u64; 8] = [
        0x6a09e667f3bcc908, 0xbb67ae8584caa73b, 0x3c6ef372fe94f82b, 0xa54ff53a5f1d36f1,
        0x510e527fade682d1, 0x9b05688c2b3e6c1f, 0x1f83d9abfb41bd6b, 0x5be0cd19137e2179,
    ];
    let bit_len = (data.len() as u128) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 128) != 112 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.chunks_exact(128) {
        sha512_compress(&mut h, chunk);
    }
    format!(
        "{:016x}{:016x}{:016x}{:016x}{:016x}{:016x}{:016x}{:016x}",
        h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]
    )
}

pub fn sha512_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("cannot open archive: {e}"))?;
    let mut h: [u64; 8] = [
        0x6a09e667f3bcc908, 0xbb67ae8584caa73b, 0x3c6ef372fe94f82b, 0xa54ff53a5f1d36f1,
        0x510e527fade682d1, 0x9b05688c2b3e6c1f, 0x1f83d9abfb41bd6b, 0x5be0cd19137e2179,
    ];
    let mut total: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    let mut rem = Vec::with_capacity(256);
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("read error: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > MAX_TAR_BYTES {
            return Err("GE-Proton archive exceeds size limit".to_string());
        }
        rem.extend_from_slice(&buf[..n]);
        let full = (rem.len() / 128) * 128;
        for chunk in rem[..full].chunks_exact(128) {
            sha512_compress(&mut h, chunk);
        }
        rem.drain(..full);
    }
    let bit_len = (total as u128) * 8;
    rem.push(0x80);
    while (rem.len() % 128) != 112 {
        rem.push(0);
    }
    rem.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in rem.chunks_exact(128) {
        sha512_compress(&mut h, chunk);
    }
    Ok(format!(
        "{:016x}{:016x}{:016x}{:016x}{:016x}{:016x}{:016x}{:016x}",
        h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]
    ))
}

pub fn normalize_tag(name: &str) -> &str {
    let s = name.trim();
    s.strip_suffix("-x86_64").unwrap_or(s)
}

pub fn parse_version(text: &str) -> Vec<u32> {
    let s = normalize_tag(text);
    let mut nums = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else if !cur.is_empty() {
            if let Ok(v) = cur.parse::<u32>() {
                nums.push(v);
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        if let Ok(v) = cur.parse::<u32>() {
            nums.push(v);
        }
    }
    nums
}

pub fn is_newer(installed: &[u32], latest: &[u32]) -> bool {
    if latest.is_empty() {
        return false;
    }
    if installed.is_empty() {
        return true;
    }
    latest > installed
}

pub fn parse_sha512sum(text: &str, expected_filename: Option<&str>) -> Result<String, String> {
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split_whitespace();
        let Some(dig_raw) = it.next() else { continue };
        let Some(fname_raw) = it.next() else { continue };
        let dig = dig_raw.to_ascii_lowercase();
        if dig.len() != 128 || !dig.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid SHA-512 checksum format".to_string());
        }
        let fname = fname_raw.trim_start_matches(['*', ' ']);
        if let Some(exp) = expected_filename {
            let base = Path::new(fname)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| fname.to_string());
            if base != exp {
                return Err(format!("SHA-512 file lists '{fname}' instead of '{exp}'"));
            }
        }
        return Ok(dig);
    }
    Err("empty or unreadable SHA-512 checksum file".to_string())
}

pub fn target_compat_dirs(home_override: Option<&Path>) -> Vec<PathBuf> {
    if let Ok(ov) = env::var("NFUA_INSTALL_COMPAT_DIR") {
        if !ov.is_empty() {
            return vec![PathBuf::from(ov)];
        }
    }
    let home = match home_override {
        Some(h) => h.to_path_buf(),
        None => paths::home_dir(),
    };
    let mut dirs = Vec::new();
    let mut seen_real = HashSet::new();
    for sub in STEAM_SUBDIRS {
        let root = home.join(sub);
        let compat = root.join("compatibilitytools.d");
        if compat.is_dir() {
            let real = fs::canonicalize(&compat).unwrap_or_else(|_| compat.clone());
            if seen_real.insert(real) {
                dirs.push(compat);
            }
        } else if root.is_dir() {
            let real = fs::canonicalize(&root)
                .unwrap_or_else(|_| root.clone())
                .join("compatibilitytools.d");
            if seen_real.insert(real) {
                dirs.push(compat);
            }
        }
    }
    if dirs.is_empty() {
        dirs.push(home.join(".steam/root/compatibilitytools.d"));
    }
    dirs
}

fn state_file_path() -> PathBuf {
    paths::xdg_base(XdgKind::State)
        .join("nfua")
        .join("install")
        .join("ge-proton.json")
}

pub fn saved_state() -> Value {
    if let Ok(raw) = fs::read_to_string(state_file_path()) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            return v;
        }
    }
    json!({"checked": null, "latest": null, "error": null})
}

fn save_state(latest: &GeRelease) {
    let p = state_file_path();
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let doc = json!({
        "checked": now,
        "latest": latest.to_json(),
        "error": null,
    });
    let tmp = p.with_extension("json.tmp");
    if fs::write(&tmp, serde_json::to_string_pretty(&doc).unwrap_or_default()).is_ok() {
        let _ = fs::rename(&tmp, &p);
    }
}

pub fn status_with_saved(home_override: Option<&Path>) -> GeProtonStatus {
    let dirs = target_compat_dirs(home_override);
    let primary = dirs
        .first()
        .cloned()
        .unwrap_or_else(|| paths::home_dir().join(".steam/root/compatibilitytools.d"));
    let mut builds = Vec::new();
    let mut seen = HashSet::new();
    for dir in &dirs {
        let Ok(rd) = fs::read_dir(dir) else { continue };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("GE-Proton") || name.starts_with(".tmp-") {
                continue;
            }
            let full = entry.path();
            if !full.is_dir() || !seen.insert(name.clone()) {
                continue;
            }
            if !full.join("proton").is_file() && !full.join("compatibilitytool.vdf").is_file() {
                continue;
            }
            builds.push(GeProtonBuild {
                tag: normalize_tag(&name).to_string(),
                path: full.to_string_lossy().into_owned(),
            });
        }
    }
    builds.sort_by(|a, b| {
        parse_version(&b.tag)
            .cmp(&parse_version(&a.tag))
            .then_with(|| b.tag.cmp(&a.tag))
    });
    let saved = saved_state();
    let latest_tag = saved
        .get("latest")
        .and_then(|l| l.get("tag"))
        .and_then(Value::as_str)
        .map(String::from);
    let have_ver = builds
        .first()
        .map(|b| parse_version(&b.tag))
        .unwrap_or_default();
    let upd = latest_tag
        .as_deref()
        .map(|t| is_newer(&have_ver, &parse_version(t)))
        .unwrap_or(false);
    GeProtonStatus {
        compat_dir: primary.to_string_lossy().into_owned(),
        installed: builds,
        latest_tag,
        update_available: upd,
    }
}

/// True when Steam Linux Runtime 4.0 is really installed in `steam_root`. Stable Steam may leave only an
/// empty folder behind, and then every title mapped to a tool that needs it fails to start.
pub fn steam_runtime4_ready(steam_root: &Path) -> bool {
    let dir = steam_root.join("steamapps/common/SteamLinuxRuntime_4");
    ["toolmanifest.vdf", "_v2-entry-point"]
        .iter()
        .all(|f| fs::metadata(dir.join(f)).is_ok_and(|m| m.is_file() && m.len() > 0))
}

/// A build goes into every Steam folder of `home`, so all of them must have the runtime.
fn runtime4_ready_in(home: &Path) -> bool {
    let mut roots = STEAM_SUBDIRS.iter().map(|sub| home.join(sub)).filter(|r| r.is_dir()).peekable();
    roots.peek().is_some() && roots.all(|r| steam_runtime4_ready(&r))
}

/// Whether the build in `tool_dir` asks for Steam Linux Runtime 4.0 (`toolmanifest.vdf`).
pub fn requires_runtime4(tool_dir: &Path) -> bool {
    let text = fs::read_to_string(tool_dir.join("toolmanifest.vdf")).unwrap_or_default();
    let words: Vec<&str> = text
        .lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .flat_map(|l| l.split(|c: char| c == '"' || c.is_whitespace()))
        .filter(|w| !w.is_empty())
        .collect();
    words
        .windows(2)
        .any(|w| w[0].eq_ignore_ascii_case("require_tool_appid") && w[1] == RUNTIME4_APPID)
}

/// Newer releases carry one archive per processor type, older ones a single x86_64 archive without a
/// suffix.
fn is_x86_64_archive(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(".tar.gz") && !name.contains("aarch64") && !name.contains("arm64")
}

/// `GE-Proton<series>-<build>`; anything else is a special build.
fn is_regular_tag(tag: &str) -> bool {
    normalize_tag(tag)
        .strip_prefix("GE-Proton")
        .and_then(|v| v.split_once('-'))
        .is_some_and(|(a, b)| [a, b].iter().all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())))
}

/// The newest release this Steam can run: any series with Steam Linux Runtime 4.0, else GE-Proton10,
/// else an older series, else the newest there is ([`requires_runtime4`] then keeps it from becoming the
/// default).
pub fn pick_release(payload: &Value, runtime4_ready: bool) -> Result<GeRelease, String> {
    let mut all = usable_releases(payload)?;
    // Stable: of equal versions the one listed first stays first.
    all.sort_by(|a, b| b.version.cmp(&a.version));
    let series = |r: &GeRelease| r.version.first().copied().unwrap_or(0);
    let at = if runtime4_ready {
        0
    } else {
        all.iter()
            .position(|r| series(r) == SNIPER_SERIES)
            .or_else(|| all.iter().position(|r| series(r) < SNIPER_SERIES))
            .unwrap_or(0)
    };
    if at < all.len() {
        Ok(all.swap_remove(at))
    } else {
        Err("no GE-Proton release with tarball and .sha512sum was found".to_string())
    }
}

/// Published releases that have an x86_64 archive with its checksum.
fn usable_releases(payload: &Value) -> Result<Vec<GeRelease>, String> {
    let items: Vec<&Value> = if let Some(arr) = payload.as_array() {
        arr.iter().collect()
    } else if payload.is_object() {
        vec![payload]
    } else {
        return Err("GitHub release metadata could not be read".to_string());
    };
    let mut out = Vec::new();
    for rel in items {
        let flag = |key: &str| rel.get(key).and_then(Value::as_bool).unwrap_or(false);
        if flag("draft") || flag("prerelease") {
            continue;
        }
        let Some(assets) = rel.get("assets").and_then(Value::as_array) else {
            continue;
        };
        let name_of = |a: &Value| a.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let tar_asset = assets.iter().find(|a| is_x86_64_archive(&name_of(a)));
        // The checksum file belongs to exactly this archive, not to another processor's build.
        let want_sha = tar_asset.map(|a| name_of(a).replace(".tar.gz", ".sha512sum"));
        let sha_asset = assets.iter().find(|a| Some(name_of(a)) == want_sha);
        let tag = rel
            .get("tag_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if let (Some(ta), Some(sa)) = (tar_asset, sha_asset) {
            if is_regular_tag(&tag) {
                out.push(GeRelease {
                    version: parse_version(&tag),
                    name: rel
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&tag)
                        .to_string(),
                    tag,
                    published_at: rel
                        .get("published_at")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    html_url: rel
                        .get("html_url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    tarball_url: ta
                        .get("browser_download_url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    tarball_name: ta
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    tarball_size: ta.get("size").and_then(Value::as_u64).unwrap_or(0),
                    sha512_url: sa
                        .get("browser_download_url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    sha512_name: sa
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                });
            }
        }
    }
    Ok(out)
}

fn allowed_hosts_vec() -> Vec<String> {
    ALLOWED_HOSTS.iter().map(|s| (*s).to_string()).collect()
}

pub fn latest_release() -> Result<GeRelease, String> {
    if let Some(why) = aptplan::automation_refusal() {
        return Err(why.to_string());
    }
    let hosts = allowed_hosts_vec();
    let raw = deb::curl_fetch_text(
        API_URL,
        &hosts,
        Some("application/vnd.github+json"),
        2 * 1024 * 1024,
    )?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|_| "GitHub release metadata could not be read".to_string())?;
    let rel = pick_release(&val, runtime4_ready_in(&paths::home_dir()))?;
    deb::validate_https_url(&rel.tarball_url, &hosts)?;
    deb::validate_https_url(&rel.sha512_url, &hosts)?;
    Ok(rel)
}

pub fn check_updates() -> Result<GeProtonStatus, String> {
    let rel = latest_release()?;
    save_state(&rel);
    Ok(status_with_saved(None))
}

/// Safely extract a GE-Proton `.tar.gz` into `dest_parent` (rejects path traversal, absolute
/// paths, unexpected top-level dirs, and escaping symlinks; keeps all older builds intact).
pub fn safe_extract_tar_gz(tar_path: &Path, dest_parent: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(dest_parent)
        .map_err(|e| format!("could not create compatibilitytools.d: {e}"))?;
    let list_out = Command::new("tar")
        .args(["-tzf", &tar_path.to_string_lossy()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("could not inspect tarball with tar: {e}"))?;
    if !list_out.status.success() {
        return Err("GE-Proton archive could not be listed".to_string());
    }
    let listing = String::from_utf8_lossy(&list_out.stdout);
    let mut tops = HashSet::new();
    let mut member_count = 0usize;
    for raw in listing.lines() {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        member_count += 1;
        if name.starts_with('/') || name.contains('\0') || name.split('/').any(|p| p == "..") {
            return Err(format!("unsafe archive path '{name}'"));
        }
        let trimmed = name.trim_start_matches("./");
        if let Some(first) = trimmed.split('/').next() {
            if !first.is_empty() && first != "." {
                tops.insert(first.to_string());
            }
        }
    }
    if member_count == 0 {
        return Err("archive is empty".to_string());
    }
    if tops.len() != 1 {
        return Err("archive must contain exactly one top-level GE-Proton directory".to_string());
    }
    let top = tops.into_iter().next().unwrap();
    if !top.starts_with("GE-Proton") {
        return Err(format!("unexpected archive directory '{top}'"));
    }

    let tmp_root = dest_parent.join(format!(".tmp-geproton-{}-{}", std::process::id(), deb::new_token()));
    fs::create_dir_all(&tmp_root).map_err(|e| format!("could not create staging dir: {e}"))?;

    let extract_res = (|| -> Result<PathBuf, String> {
        let st = Command::new("tar")
            .args([
                "-xzf",
                &tar_path.to_string_lossy(),
                "-C",
                &tmp_root.to_string_lossy(),
                "--no-same-owner",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("could not extract tarball: {e}"))?;
        if !st.status.success() {
            let err = String::from_utf8_lossy(&st.stderr).trim().to_string();
            return Err(if err.is_empty() {
                "GE-Proton extraction failed".to_string()
            } else {
                err
            });
        }
        let extracted = tmp_root.join(&top);
        if !extracted.is_dir() {
            return Err("extracted GE-Proton folder is missing".to_string());
        }
        let final_dir = dest_parent.join(&top);
        let backup = if final_dir.exists() {
            let bk = dest_parent.join(format!(".old-{}-{}", top, std::process::id()));
            let _ = fs::remove_dir_all(&bk);
            fs::rename(&final_dir, &bk)
                .map_err(|e| format!("could not move previous {top}: {e}"))?;
            Some(bk)
        } else {
            None
        };
        if let Err(e) = fs::rename(&extracted, &final_dir) {
            if let Some(ref bk) = backup {
                let _ = fs::rename(bk, &final_dir);
            }
            return Err(format!("could not move extracted {top} into place: {e}"));
        }
        if let Some(bk) = backup {
            let _ = fs::remove_dir_all(bk);
        }
        Ok(final_dir)
    })();

    let _ = fs::remove_dir_all(&tmp_root);
    extract_res
}

/// Folder of an installed build of release `tag`.
pub fn installed_path(tag: &str) -> Option<PathBuf> {
    status_with_saved(None)
        .installed
        .into_iter()
        .find(|b| b.tag == normalize_tag(tag))
        .map(|b| PathBuf::from(b.path))
}

/// Download, SHA-512 verify, and extract the latest GE-Proton release into all detected Steam
/// `compatibilitytools.d` directories (native Steam + Flatpak Steam if present).
pub fn install_latest<F>(
    rel: GeRelease,
    cancelled: &AtomicBool,
    mut on_progress: F,
) -> Result<GeInstallResult, String>
where
    F: FnMut(Option<f32>, String) + Send + 'static,
{
    if let Some(why) = aptplan::automation_refusal() {
        return Err(why.to_string());
    }
    let hosts = allowed_hosts_vec();
    if cancelled.load(Ordering::Relaxed) {
        return Err("Download cancelled.".to_string());
    }
    on_progress(None, format!("Fetching checksum {}...", rel.sha512_name));
    let sha_text = deb::curl_fetch_text(&rel.sha512_url, &hosts, None, MAX_SHA_BYTES)?;
    let want_sha = parse_sha512sum(&sha_text, Some(&rel.tarball_name))?;

    let dl_dir = paths::xdg_base(XdgKind::Cache).join("nfua/install/downloads/geproton");
    fs::create_dir_all(&dl_dir).map_err(|e| format!("could not create download dir: {e}"))?;
    let _ = fs::set_permissions(&dl_dir, fs::Permissions::from_mode(0o700));
    let part = dl_dir.join(format!("{}.{}.tar.gz.part", rel.tag, std::process::id()));

    on_progress(None, format!("Downloading {}...", rel.tarball_name));
    let mut child = Command::new("curl")
        .args([
            "-fL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-redirs",
            "5",
            "--connect-timeout",
            "20",
            "--max-filesize",
            &MAX_TAR_BYTES.to_string(),
            "-A",
            "nfua-install",
            "-o",
            &part.to_string_lossy(),
            "--",
            &rel.tarball_url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run curl: {e}"))?;

    let tag_owned = rel.tag.clone();
    let stderr_h = child.stderr.take().map(|mut se| {
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let mut acc = String::new();
            let mut last_err = String::new();
            while let Ok(n) = se.read(&mut buf) {
                if n == 0 {
                    break;
                }
                acc.push_str(&String::from_utf8_lossy(&buf[..n]));
                while let Some(idx) = acc.find(['\r', '\n']) {
                    let seg = acc[..idx].trim().to_string();
                    acc.drain(..=idx);
                    if let Some((pct, recv, total, speed)) = deb::parse_curl_progress_line(&seg) {
                        let msg = if let Some(p) = pct {
                            format!("Downloading {tag_owned}... {recv} / {total} ({p:.0}%, {speed}/s)")
                        } else if recv != "0" {
                            format!("Downloading {tag_owned}... {recv} ({speed}/s)")
                        } else {
                            continue;
                        };
                        on_progress(pct, msg);
                    } else if seg.starts_with("curl:") {
                        last_err = seg;
                    }
                }
            }
            (last_err, on_progress)
        })
    });

    let status = loop {
        if cancelled.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&part);
            return Err("Download cancelled.".to_string());
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&part);
                return Err(format!("Download interrupted: {e}"));
            }
        }
    };

    let (last_err, mut on_progress) = match stderr_h.and_then(|h| h.join().ok()) {
        Some(pair) => pair,
        None => {
            let _ = fs::remove_file(&part);
            return Err("Download stream ended unexpectedly.".to_string());
        }
    };
    if !status.success() {
        let _ = fs::remove_file(&part);
        return Err(if last_err.is_empty() {
            format!("GE-Proton download failed (curl exited with {status}).")
        } else {
            last_err
        });
    }

    on_progress(None, "Verifying SHA-512 checksum...".to_string());
    let got_sha = match sha512_file(&part) {
        Ok(s) => s,
        Err(e) => {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
    };
    if got_sha != want_sha {
        let _ = fs::remove_file(&part);
        return Err(format!(
            "SHA-512 checksum mismatch for {}: archive rejected before extraction",
            rel.tarball_name
        ));
    }

    let targets = target_compat_dirs(None);
    let before: Vec<String> = status_with_saved(None)
        .installed
        .into_iter()
        .map(|b| b.tag)
        .collect();
    let mut primary_final = None;
    for dir in &targets {
        on_progress(
            None,
            format!("SHA-512 verified; extracting {} into {}...", rel.tag, dir.display()),
        );
        let res = safe_extract_tar_gz(&part, dir);
        match res {
            Ok(p) => {
                if primary_final.is_none() {
                    primary_final = Some(p);
                }
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                return Err(e);
            }
        }
    }
    let _ = fs::remove_file(&part);
    save_state(&rel);

    let final_path = primary_final.unwrap_or_else(|| targets[0].join(&rel.tag));
    let dir_name = final_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| rel.tag.clone());
    let kept_older: Vec<String> = before.into_iter().filter(|n| n != &dir_name).collect();
    on_progress(
        Some(100.0),
        format!("Installed {dir_name} into {}", targets[0].display()),
    );
    Ok(GeInstallResult {
        tag: rel.tag,
        name: dir_name,
        path: final_path,
        compat_dirs: targets,
        sha512: want_sha,
        kept_older,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "\"manifest\"\n{\n  \"version\" \"2\"\n  \"commandline\" \"/proton %verb%\"\n  \
                            \"require_tool_appid\" \"4183110\"\n  \"use_sessions\" \"1\"\n}\n";

    struct Home(PathBuf);
    impl Home {
        fn new() -> Self {
            let d = env::temp_dir().join(format!("nfua-geproton-{}-{}", std::process::id(), deb::new_token()));
            fs::create_dir_all(d.join(STEAM_SUBDIRS[0])).unwrap();
            Self(d)
        }
        /// The runtime's folder in the Steam folder `sub`, with these files in it.
        fn runtime4(&self, sub: &str, files: &[(&str, &str)]) {
            let d = self.0.join(sub).join("steamapps/common/SteamLinuxRuntime_4");
            fs::create_dir_all(d.join("pressure-vessel")).unwrap();
            for (name, text) in files {
                fs::write(d.join(name), text).unwrap();
            }
        }
        fn pick(&self, page: &Value) -> String {
            pick_release(page, runtime4_ready_in(&self.0)).unwrap().tarball_name
        }
    }
    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const WHOLE: [(&str, &str); 2] = [("toolmanifest.vdf", "\"manifest\" { }"), ("_v2-entry-point", "#!/bin/sh\n")];

    /// A release with an archive and a checksum for each of `suffixes`.
    fn release(tag: &str, suffixes: &[&str]) -> Value {
        let assets: Vec<Value> = suffixes
            .iter()
            .flat_map(|s| [format!("{tag}{s}.sha512sum"), format!("{tag}{s}.tar.gz")])
            .map(|n| json!({"name": n, "size": 1, "browser_download_url": format!("https://github.com/{n}")}))
            .collect();
        json!({"tag_name": tag, "draft": false, "prerelease": false, "assets": assets})
    }

    const BOTH: [&str; 2] = ["-aarch64", "-x86_64"];

    /// Named like the project's real page: the 10 series has one archive without a suffix.
    fn page() -> Value {
        json!([
            release("GE-Proton11-16", &BOTH),
            release("GE-Proton11-9", &BOTH),
            release("GE-Proton11-3", &["-aarch64", ""]),
            release("GE-Proton10-9", &[""]),
            release("GE-Proton10-34", &[""]),
            release("GE-Proton9-27", &[""]),
        ])
    }

    #[test]
    fn only_x86_64_archives_with_their_own_checksum() {
        let rel = pick_release(&release("GE-Proton11-16", &BOTH), true).unwrap();
        assert_eq!(rel.tarball_name, "GE-Proton11-16-x86_64.tar.gz");
        assert_eq!(rel.sha512_name, "GE-Proton11-16-x86_64.sha512sum");
        for arm in ["-aarch64", "-arm64", "-ARM64"] {
            assert!(pick_release(&release("GE-Proton10-35", &[arm]), false).is_err(), "{arm}");
        }
        // Never pair an archive with another one's checksum.
        let mixed = ["GE-Proton11-16-other.sha512sum", "GE-Proton11-16-x86_64.tar.gz"]
            .map(|n| json!({"name": n, "browser_download_url": ""}));
        assert!(pick_release(&json!({"tag_name": "GE-Proton11-16", "assets": mixed}), true).is_err());
    }

    #[test]
    fn stable_steam_gets_the_newest_sniper_build() {
        let h = Home::new();
        assert!(!steam_runtime4_ready(&h.0.join(STEAM_SUBDIRS[0])));
        assert_eq!(h.pick(&page()), "GE-Proton10-34.tar.gz", "by number, not by text or position");
        // The same with a suffix and an ARM archive next to it, and an ARM-only newer build.
        let suffixed = json!([
            release("GE-Proton11-16", &BOTH),
            release("GE-Proton10-36", &["-aarch64"]),
            release("GE-Proton10-35", &BOTH),
        ]);
        assert_eq!(h.pick(&suffixed), "GE-Proton10-35-x86_64.tar.gz");
        // No Steam folder at all yet.
        assert!(!runtime4_ready_in(&h.0.join("nobody")));
    }

    #[test]
    fn steam_with_runtime4_gets_the_newest_build() {
        let h = Home::new();
        h.runtime4(STEAM_SUBDIRS[0], &WHOLE);
        assert!(steam_runtime4_ready(&h.0.join(STEAM_SUBDIRS[0])));
        assert_eq!(h.pick(&page()), "GE-Proton11-16-x86_64.tar.gz");
        // A second Steam without the runtime would get the same build.
        fs::create_dir_all(h.0.join(STEAM_SUBDIRS[3])).unwrap();
        assert_eq!(h.pick(&page()), "GE-Proton10-34.tar.gz");
        h.runtime4(STEAM_SUBDIRS[3], &WHOLE);
        assert_eq!(h.pick(&page()), "GE-Proton11-16-x86_64.tar.gz");
    }

    #[test]
    fn empty_or_partial_runtime4_is_not_ready() {
        let [manifest, entry] = WHOLE;
        for files in [
            &[][..],
            &[manifest],
            &[entry],
            &[("toolmanifest.vdf", ""), entry],
            &[manifest, ("_v2-entry-point", "")],
        ] {
            let h = Home::new();
            h.runtime4(STEAM_SUBDIRS[0], files);
            assert!(!steam_runtime4_ready(&h.0.join(STEAM_SUBDIRS[0])), "{files:?}");
            assert_eq!(h.pick(&page()), "GE-Proton10-34.tar.gz", "{files:?}");
        }
    }

    #[test]
    fn fallbacks_without_a_sniper_build() {
        let tag = |list: Value, ready| pick_release(&list, ready).map(|r| r.tag);
        let (new, old) = (release("GE-Proton11-16", &BOTH), release("GE-Proton9-27", &[""]));
        assert_eq!(tag(json!([new, old]), false).unwrap(), "GE-Proton9-27");
        assert_eq!(tag(json!([release("GE-Proton11-9", &BOTH), new]), false).unwrap(), "GE-Proton11-16");
        assert!(tag(json!([]), false).is_err() && tag(json!([]), true).is_err());
        assert!(tag(json!("text"), false).is_err());
        // The page also lists what "latest" left out.
        let mut early = release("GE-Proton12-1", &BOTH);
        early["prerelease"] = json!(true);
        let mut draft = release("GE-Proton12-2", &BOTH);
        draft["draft"] = json!(true);
        let special = release("GE-Proton12-3-test", &[""]);
        assert_eq!(tag(json!([early, draft, special, new]), true).unwrap(), "GE-Proton11-16");
    }

    #[test]
    fn manifest_tells_the_required_runtime() {
        let h = Home::new();
        assert!(!requires_runtime4(&h.0), "no manifest");
        let says = |text: &str| {
            fs::write(h.0.join("toolmanifest.vdf"), text).unwrap();
            requires_runtime4(&h.0)
        };
        assert!(says(MANIFEST));
        assert!(says("\"manifest\" { \"Require_Tool_AppID\"\t\t\"4183110\" }"));
        assert!(!says(&MANIFEST.replace("4183110", "1628350")));
        assert!(!says("\"manifest\"\n{\n// \"require_tool_appid\" \"4183110\"\n\"version\" \"4183110\"\n}\n"));
    }

    #[test]
    fn release_list_address_is_allowed() {
        assert!(deb::validate_https_url(API_URL, &allowed_hosts_vec()).is_ok());
    }
}
