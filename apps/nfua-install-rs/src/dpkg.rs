//! Fast pure-Rust system package & local state readers (zero subprocesses on cold open!).
//!
//! Uses zero-copy `libc::mmap` to parse `/var/lib/dpkg/status` (~1-2 ms) and reads
//! `/var/lib/apt/lists/*_Packages` directly for candidate metadata, download sizes,
//! and instant package search. Supports `$NFUA_INSTALL_ROOT` fixture prefixes in tests.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths::{self, XdgKind};
use serde_json::Value;

/// Installed package record from `/var/lib/dpkg/status`.
#[derive(Debug, Clone)]
pub struct InstalledPkg {
    pub name: String,
    pub version: String,
    pub arch: String,
    pub held: bool,
    pub installed_size: u64,
    pub summary: String,
    pub description: String,
    pub section: String,
    pub homepage: String,
    pub essential: bool,
}

/// Candidate package record from `/var/lib/apt/lists/*_Packages` (or dpkg fallback).
#[derive(Debug, Clone)]
pub struct PackageInfo {
    pub name: String,
    pub version: String,
    pub summary: String,
    pub description: String,
    pub section: String,
    pub homepage: String,
    pub size: u64,
    pub installed_size: u64,
    pub maintainer: String,
    pub architecture: String,
    pub snap_wrapper: bool,
    pub installed: Option<String>,
    pub held: bool,
    pub essential: bool,
    pub priority: String,
}

/// Flatpak installed application entry.
#[derive(Debug, Clone)]
pub struct FlatpakApp {
    pub id: String,
    pub name: String,
    pub version: String,
    pub scope: String,
}

/// AppImage installed entry.
#[derive(Debug, Clone)]
pub struct AppImageEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub file: String,
    pub update: Option<String>,
    pub icon: Option<String>,
    pub present: bool,
}

/// History entry from `~/.local/state/nfua/install/history.jsonl`.
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub t: f64,
    pub op: String,
    pub packages: Vec<String>,
    pub ok: bool,
    pub rc: Option<i32>,
    pub cancelled: bool,
}

/// GE-Proton build entry from `compatibilitytools.d`.
#[derive(Debug, Clone)]
pub struct GeProtonBuild {
    pub tag: String,
    pub path: String,
}

/// Local read-only GE-Proton status.
#[derive(Debug, Clone)]
pub struct GeProtonStatus {
    pub compat_dir: String,
    pub installed: Vec<GeProtonBuild>,
    pub latest_tag: Option<String>,
    pub update_available: bool,
}

/// Returns the optional fixture root prefix (`$NFUA_INSTALL_ROOT`) when allowed.
pub fn root_prefix() -> String {
    if let Ok(r) = env::var("NFUA_INSTALL_ROOT") {
        let trimmed = r.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    String::new()
}

pub fn root_path(abs: &str) -> PathBuf {
    let pref = root_prefix();
    if pref.is_empty() {
        PathBuf::from(abs)
    } else {
        PathBuf::from(format!("{pref}{abs}"))
    }
}

/// Zero-copy `libc::mmap` parser for `/var/lib/dpkg/status`.
/// Extracts all installed (and half-configured/unpacked/triggers-*) packages in ~1-2 ms.
pub fn scan_dpkg_status(path: &Path) -> HashMap<String, InstalledPkg> {
    let mut map = HashMap::with_capacity(3200);
    let Ok(f) = File::open(path) else { return map };
    let Ok(meta) = f.metadata() else { return map };
    let len = meta.len() as usize;
    if len == 0 {
        return map;
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            f.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return map;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };

    let mut i = 0usize;
    let mut name: Option<&str> = None;
    let mut version: Option<&str> = None;
    let mut arch: Option<&str> = None;
    let mut status_ok = false;
    let mut held = false;
    let mut installed_size: u64 = 0;
    let mut section: &str = "";
    let mut homepage: &str = "";
    let mut essential = false;
    let mut summary: &str = "";
    let mut desc_lines: Vec<String> = Vec::new();
    let mut in_desc = false;

    let flush = |map: &mut HashMap<String, InstalledPkg>,
                 name: &mut Option<&str>,
                 version: &mut Option<&str>,
                 arch: &mut Option<&str>,
                 status_ok: &mut bool,
                 held: &mut bool,
                 installed_size: &mut u64,
                 section: &mut &str,
                 homepage: &mut &str,
                 essential: &mut bool,
                 summary: &mut &str,
                 desc_lines: &mut Vec<String>,
                 in_desc: &mut bool| {
        if *status_ok {
            if let Some(pkg) = *name {
                let a = arch.unwrap_or("amd64");
                let rec = InstalledPkg {
                    name: pkg.to_string(),
                    version: version.unwrap_or("").to_string(),
                    arch: a.to_string(),
                    held: *held,
                    installed_size: *installed_size * 1024,
                    summary: (*summary).to_string(),
                    description: desc_lines.join("\n"),
                    section: (*section).to_string(),
                    homepage: (*homepage).to_string(),
                    essential: *essential,
                };
                let arch_key = format!("{pkg}:{a}");
                map.insert(arch_key, rec.clone());
                let prefer = match map.get(pkg) {
                    None => true,
                    Some(prev) => {
                        matches!(a, "amd64" | "all" | "arm64")
                            || !matches!(prev.arch.as_str(), "amd64" | "all" | "arm64")
                    }
                };
                if prefer {
                    map.insert(pkg.to_string(), rec);
                }
            }
        }
        *name = None;
        *version = None;
        *arch = None;
        *status_ok = false;
        *held = false;
        *installed_size = 0;
        *section = "";
        *homepage = "";
        *essential = false;
        *summary = "";
        desc_lines.clear();
        *in_desc = false;
    };

    while i < bytes.len() {
        let end = unsafe {
            let p = libc::memchr(
                bytes[i..].as_ptr() as *const libc::c_void,
                b'\n' as i32,
                bytes.len() - i,
            );
            if p.is_null() {
                bytes.len()
            } else {
                i + (p as usize - bytes[i..].as_ptr() as usize)
            }
        };
        let mut line = &bytes[i..end];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() {
            flush(
                &mut map,
                &mut name,
                &mut version,
                &mut arch,
                &mut status_ok,
                &mut held,
                &mut installed_size,
                &mut section,
                &mut homepage,
                &mut essential,
                &mut summary,
                &mut desc_lines,
                &mut in_desc,
            );
        } else if line[0] == b' ' || line[0] == b'\t' {
            if in_desc {
                if let Ok(s) = std::str::from_utf8(&line[1..]) {
                    let tr = s.trim();
                    desc_lines.push(if tr == "." { String::new() } else { tr.to_string() });
                }
            }
        } else {
            in_desc = false;
            if let Some(rest) = line.strip_prefix(b"Package: ") {
                name = std::str::from_utf8(rest).ok().map(str::trim);
            } else if let Some(rest) = line.strip_prefix(b"Status: ") {
                if let Ok(s) = std::str::from_utf8(rest) {
                    let mut parts = s.split_whitespace();
                    let want = parts.next().unwrap_or("");
                    let _flag = parts.next().unwrap_or("");
                    let st = parts.next().unwrap_or("");
                    held = want == "hold";
                    status_ok = matches!(
                        st,
                        "installed" | "half-configured" | "unpacked" | "triggers-awaited" | "triggers-pending"
                    );
                }
            } else if let Some(rest) = line.strip_prefix(b"Version: ") {
                version = std::str::from_utf8(rest).ok().map(str::trim);
            } else if let Some(rest) = line.strip_prefix(b"Architecture: ") {
                arch = std::str::from_utf8(rest).ok().map(str::trim);
            } else if let Some(rest) = line.strip_prefix(b"Installed-Size: ") {
                if let Ok(s) = std::str::from_utf8(rest) {
                    installed_size = s.trim().parse().unwrap_or(0);
                }
            } else if let Some(rest) = line.strip_prefix(b"Section: ") {
                section = std::str::from_utf8(rest).ok().map(str::trim).unwrap_or("");
            } else if let Some(rest) = line.strip_prefix(b"Homepage: ") {
                homepage = std::str::from_utf8(rest).ok().map(str::trim).unwrap_or("");
            } else if let Some(rest) = line.strip_prefix(b"Essential: ") {
                essential = rest.eq_ignore_ascii_case(b"yes");
            } else if let Some(rest) = line.strip_prefix(b"Description: ") {
                summary = std::str::from_utf8(rest).ok().map(str::trim).unwrap_or("");
                in_desc = true;
            }
        }
        i = end + 1;
    }
    flush(
        &mut map,
        &mut name,
        &mut version,
        &mut arch,
        &mut status_ok,
        &mut held,
        &mut installed_size,
        &mut section,
        &mut homepage,
        &mut essential,
        &mut summary,
        &mut desc_lines,
        &mut in_desc,
    );

    unsafe {
        libc::munmap(ptr, len);
    }
    map
}

pub fn installed_packages() -> HashMap<String, InstalledPkg> {
    scan_dpkg_status(&root_path("/var/lib/dpkg/status"))
}

pub fn held_packages(inst: &HashMap<String, InstalledPkg>) -> Vec<String> {
    let mut out: Vec<String> = inst
        .iter()
        .filter(|(k, v)| !k.contains(':') && v.held)
        .map(|(k, _)| k.clone())
        .collect();
    out.sort();
    out
}

/// True when `/var/lib/apt/lists` is missing or contains no `*_Packages*` index files.
pub fn apt_lists_empty() -> bool {
    apt_lists_empty_in(&root_path("/var/lib/apt/lists"))
}

pub fn apt_lists_empty_in(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else { return true };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if matches!(s.as_ref(), "lock" | "partial" | "auxfiles") || s.starts_with('.') {
            continue;
        }
        if s.contains("_Packages") {
            if let Ok(ft) = entry.file_type() {
                if ft.is_file() {
                    return false;
                }
            }
        }
    }
    true
}

/// Epoch seconds of the newest package list file in `/var/lib/apt/lists`.
pub fn apt_last_checked() -> Option<u64> {
    let dir = root_path("/var/lib/apt/lists");
    let Ok(rd) = fs::read_dir(dir) else { return None };
    let mut best: Option<u64> = None;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if matches!(s.as_ref(), "lock" | "partial" | "auxfiles") || s.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        if let Ok(mt) = meta.modified() {
            if let Ok(dur) = mt.duration_since(UNIX_EPOCH) {
                let secs = dur.as_secs();
                best = Some(best.map_or(secs, |b| b.max(secs)));
            }
        }
    }
    best
}

/// Fast pure-Rust lookup of specific package names directly from `/var/lib/apt/lists/*_Packages`
/// using `libc::mmap` (avoids spawning `apt-cache show`!). Falls back to installed dpkg metadata.
pub fn lookup_apt_packages(
    wanted: &HashSet<String>,
    inst: &HashMap<String, InstalledPkg>,
) -> HashMap<String, PackageInfo> {
    let mut out = HashMap::new();
    let lists_dir = root_path("/var/lib/apt/lists");
    if let Ok(rd) = fs::read_dir(&lists_dir) {
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let s = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                s.ends_with("_Packages") && p.is_file()
            })
            .collect();
        files.sort();
        for fpath in files {
            if out.len() >= wanted.len() {
                break;
            }
            scan_packages_file_for(&fpath, wanted, inst, &mut out);
        }
    }
    // Fill any remaining installed packages directly from dpkg status
    for name in wanted {
        if !out.contains_key(name) {
            if let Some(ip) = inst.get(name) {
                out.insert(
                    name.clone(),
                    PackageInfo {
                        name: ip.name.clone(),
                        version: ip.version.clone(),
                        summary: ip.summary.clone(),
                        description: ip.description.clone(),
                        section: ip.section.clone(),
                        homepage: ip.homepage.clone(),
                        size: 0,
                        installed_size: ip.installed_size,
                        maintainer: String::new(),
                        architecture: ip.arch.clone(),
                        snap_wrapper: false,
                        installed: Some(ip.version.clone()),
                        held: ip.held,
                        essential: ip.essential,
                        priority: String::new(),
                    },
                );
            }
        }
    }
    out
}

fn scan_packages_file_for(
    path: &Path,
    wanted: &HashSet<String>,
    inst: &HashMap<String, InstalledPkg>,
    out: &mut HashMap<String, PackageInfo>,
) {
    let Ok(f) = File::open(path) else { return };
    let Ok(meta) = f.metadata() else { return };
    let len = meta.len() as usize;
    if len == 0 {
        return;
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            f.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };

    let mut i = 0usize;
    let mut cur_pkg: Option<String> = None;
    let mut match_cur = false;
    let mut version = String::new();
    let mut summary = String::new();
    let mut desc_lines: Vec<String> = Vec::new();
    let mut section = String::new();
    let mut homepage = String::new();
    let mut maintainer = String::new();
    let mut arch = String::new();
    let mut priority = String::new();
    let mut size: u64 = 0;
    let mut inst_size: u64 = 0;
    let mut essential = false;
    let mut snap_wrapper = false;
    let mut in_desc = false;

    let flush = |out: &mut HashMap<String, PackageInfo>,
                 cur_pkg: &mut Option<String>,
                 match_cur: &mut bool,
                 version: &mut String,
                 summary: &mut String,
                 desc_lines: &mut Vec<String>,
                 section: &mut String,
                 homepage: &mut String,
                 maintainer: &mut String,
                 arch: &mut String,
                 priority: &mut String,
                 size: &mut u64,
                 inst_size: &mut u64,
                 essential: &mut bool,
                 snap_wrapper: &mut bool,
                 in_desc: &mut bool| {
        if *match_cur {
            if let Some(pkg) = cur_pkg.take() {
                if !out.contains_key(&pkg) {
                    let ip = inst.get(&pkg);
                    out.insert(
                        pkg.clone(),
                        PackageInfo {
                            name: pkg,
                            version: std::mem::take(version),
                            summary: std::mem::take(summary),
                            description: desc_lines.join("\n"),
                            section: std::mem::take(section),
                            homepage: std::mem::take(homepage),
                            size: *size,
                            installed_size: *inst_size * 1024,
                            maintainer: std::mem::take(maintainer),
                            architecture: std::mem::take(arch),
                            snap_wrapper: *snap_wrapper,
                            installed: ip.map(|x| x.version.clone()),
                            held: ip.is_some_and(|x| x.held),
                            essential: *essential,
                            priority: std::mem::take(priority),
                        },
                    );
                }
            }
        }
        *cur_pkg = None;
        *match_cur = false;
        version.clear();
        summary.clear();
        desc_lines.clear();
        section.clear();
        homepage.clear();
        maintainer.clear();
        arch.clear();
        priority.clear();
        *size = 0;
        *inst_size = 0;
        *essential = false;
        *snap_wrapper = false;
        *in_desc = false;
    };

    while i < bytes.len() {
        let end = unsafe {
            let p = libc::memchr(
                bytes[i..].as_ptr() as *const libc::c_void,
                b'\n' as i32,
                bytes.len() - i,
            );
            if p.is_null() {
                bytes.len()
            } else {
                i + (p as usize - bytes[i..].as_ptr() as usize)
            }
        };
        let mut line = &bytes[i..end];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() {
            flush(
                out, &mut cur_pkg, &mut match_cur, &mut version, &mut summary, &mut desc_lines,
                &mut section, &mut homepage, &mut maintainer, &mut arch, &mut priority,
                &mut size, &mut inst_size, &mut essential, &mut snap_wrapper, &mut in_desc,
            );
        } else if let Some(rest) = line.strip_prefix(b"Package: ") {
            if let Ok(s) = std::str::from_utf8(rest) {
                let name = s.trim();
                if wanted.contains(name) && !out.contains_key(name) {
                    cur_pkg = Some(name.to_string());
                    match_cur = true;
                } else {
                    match_cur = false;
                }
            }
            in_desc = false;
        } else if match_cur {
            if line[0] == b' ' || line[0] == b'\t' {
                if in_desc {
                    if let Ok(s) = std::str::from_utf8(&line[1..]) {
                        let tr = s.trim();
                        desc_lines.push(if tr == "." { String::new() } else { tr.to_string() });
                    }
                }
            } else {
                in_desc = false;
                if let Some(rest) = line.strip_prefix(b"Version: ") {
                    if let Ok(s) = std::str::from_utf8(rest) { version = s.trim().to_string(); }
                } else if let Some(rest) = line.strip_prefix(b"Architecture: ") {
                    if let Ok(s) = std::str::from_utf8(rest) { arch = s.trim().to_string(); }
                } else if let Some(rest) = line.strip_prefix(b"Section: ") {
                    if let Ok(s) = std::str::from_utf8(rest) { section = s.trim().to_string(); }
                } else if let Some(rest) = line.strip_prefix(b"Homepage: ") {
                    if let Ok(s) = std::str::from_utf8(rest) { homepage = s.trim().to_string(); }
                } else if let Some(rest) = line.strip_prefix(b"Maintainer: ") {
                    if let Ok(s) = std::str::from_utf8(rest) { maintainer = s.trim().to_string(); }
                } else if let Some(rest) = line.strip_prefix(b"Priority: ") {
                    if let Ok(s) = std::str::from_utf8(rest) { priority = s.trim().to_string(); }
                } else if let Some(rest) = line.strip_prefix(b"Size: ") {
                    if let Ok(s) = std::str::from_utf8(rest) { size = s.trim().parse().unwrap_or(0); }
                } else if let Some(rest) = line.strip_prefix(b"Installed-Size: ") {
                    if let Ok(s) = std::str::from_utf8(rest) { inst_size = s.trim().parse().unwrap_or(0); }
                } else if let Some(rest) = line.strip_prefix(b"Essential: ") {
                    essential = rest.eq_ignore_ascii_case(b"yes");
                } else if let Some(rest) = line.strip_prefix(b"Depends: ").or_else(|| line.strip_prefix(b"Pre-Depends: ")) {
                    if let Ok(s) = std::str::from_utf8(rest) {
                        for dep in s.split(',') {
                            if dep.split_whitespace().next() == Some("snapd") {
                                snap_wrapper = true;
                            }
                        }
                    }
                } else if let Some(rest) = line.strip_prefix(b"Description: ").or_else(|| line.strip_prefix(b"Description-en: ")) {
                    if let Ok(s) = std::str::from_utf8(rest) {
                        summary = s.trim().to_string();
                        in_desc = true;
                    }
                }
            }
        }
        i = end + 1;
    }
    flush(
        out, &mut cur_pkg, &mut match_cur, &mut version, &mut summary, &mut desc_lines,
        &mut section, &mut homepage, &mut maintainer, &mut arch, &mut priority,
        &mut size, &mut inst_size, &mut essential, &mut snap_wrapper, &mut in_desc,
    );

    unsafe {
        libc::munmap(ptr, len);
    }
}

/// Fast pure-Rust search across `/var/lib/apt/lists/*_Packages` + installed packages.
/// Ranks exact name, prefix, all words in name, then description match.
pub fn search_apt_packages(
    query: &str,
    inst: &HashMap<String, InstalledPkg>,
    limit: usize,
) -> Vec<(String, String, Option<String>)> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let words: Vec<&str> = q.split_whitespace().take(6).collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut ranked: Vec<(u8, usize, String, String, Option<String>)> = Vec::new();

    let mut consider = |name: &str, summary: &str| {
        if !seen.insert(name.to_string()) {
            return;
        }
        let nlow = name.to_ascii_lowercase();
        let slow = summary.to_ascii_lowercase();
        if !words.iter().all(|w| nlow.contains(w) || slow.contains(w)) {
            return;
        }
        let rank = if nlow == q {
            0
        } else if nlow.starts_with(&q) {
            1
        } else if words.iter().all(|w| nlow.contains(w)) {
            2
        } else {
            3
        };
        let iv = inst.get(name).map(|x| x.version.clone());
        ranked.push((rank, name.len(), name.to_string(), summary.to_string(), iv));
    };

    // Scan APT lists first
    let lists_dir = root_path("/var/lib/apt/lists");
    if let Ok(rd) = fs::read_dir(&lists_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            let fname = entry.file_name();
            let fs_str = fname.to_string_lossy();
            if !fs_str.ends_with("_Packages") || !p.is_file() {
                continue;
            }
            let Ok(f) = File::open(&p) else { continue };
            let Ok(meta) = f.metadata() else { continue };
            let len = meta.len() as usize;
            if len == 0 {
                continue;
            }
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_PRIVATE,
                    f.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                continue;
            }
            let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
            let mut i = 0usize;
            let mut pkg: Option<&str> = None;
            let mut summ: &str = "";
            while i < bytes.len() {
                let end = unsafe {
                    let pp = libc::memchr(
                        bytes[i..].as_ptr() as *const libc::c_void,
                        b'\n' as i32,
                        bytes.len() - i,
                    );
                    if pp.is_null() {
                        bytes.len()
                    } else {
                        i + (pp as usize - bytes[i..].as_ptr() as usize)
                    }
                };
                let mut line = &bytes[i..end];
                if line.ends_with(b"\r") {
                    line = &line[..line.len() - 1];
                }
                if line.is_empty() {
                    if let Some(name) = pkg.take() {
                        consider(name, summ);
                    }
                    summ = "";
                } else if let Some(rest) = line.strip_prefix(b"Package: ") {
                    pkg = std::str::from_utf8(rest).ok().map(str::trim);
                } else if let Some(rest) = line.strip_prefix(b"Description: ").or_else(|| line.strip_prefix(b"Description-en: ")) {
                    summ = std::str::from_utf8(rest).ok().map(str::trim).unwrap_or("");
                }
                i = end + 1;
            }
            if let Some(name) = pkg.take() {
                consider(name, summ);
            }
            unsafe {
                libc::munmap(ptr, len);
            }
        }
    }

    // Also include installed packages (in case lists are empty in a test fixture)
    for (k, v) in inst {
        if !k.contains(':') {
            consider(&v.name, &v.summary);
        }
    }

    ranked.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    ranked
        .into_iter()
        .take(limit)
        .map(|(_, _, n, s, iv)| (n, s, iv))
        .collect()
}

/// Detect enabled Ubuntu/distro archive components (`main`, `universe`, `multiverse`, `restricted`).
pub fn archive_components() -> HashSet<String> {
    let mut comps = HashSet::new();
    let dir = root_path("/etc/apt/sources.list.d");
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            let s = p.to_string_lossy();
            if s.ends_with(".sources") {
                if let Ok(raw) = fs::read_to_string(&p) {
                    for para in raw.split("\n\n") {
                        let mut enabled = true;
                        let mut has_deb = false;
                        let mut is_archive = false;
                        let mut pcomps: Vec<String> = Vec::new();
                        for ln in para.lines() {
                            let tr = ln.trim();
                            if tr.starts_with('#') || tr.is_empty() {
                                continue;
                            }
                            if let Some((k, v)) = tr.split_once(':') {
                                let k = k.trim();
                                let v = v.trim();
                                match k {
                                    "Enabled" => {
                                        if v.eq_ignore_ascii_case("no") {
                                            enabled = false;
                                        }
                                    }
                                    "Types" => {
                                        if v.split_whitespace().any(|t| t == "deb") {
                                            has_deb = true;
                                        }
                                    }
                                    "URIs" => {
                                        if v.contains("ubuntu.com") || v.contains("debian.org") {
                                            is_archive = true;
                                        }
                                    }
                                    "Signed-By" => {
                                        if v.contains("ubuntu-archive-keyring") {
                                            is_archive = true;
                                        }
                                    }
                                    "Components" => {
                                        pcomps.extend(v.split_whitespace().map(String::from));
                                    }
                                    _ => {}
                                }
                            }
                        }
                        if enabled && has_deb && is_archive {
                            for c in pcomps {
                                comps.insert(c);
                            }
                        }
                    }
                }
            } else if s.ends_with(".list") {
                if let Ok(raw) = fs::read_to_string(&p) {
                    parse_sources_list_lines(&raw, &mut comps);
                }
            }
        }
    }
    if let Ok(raw) = fs::read_to_string(root_path("/etc/apt/sources.list")) {
        parse_sources_list_lines(&raw, &mut comps);
    }
    comps
}

fn parse_sources_list_lines(raw: &str, comps: &mut HashSet<String>) {
    for ln in raw.lines() {
        let code = ln.split('#').next().unwrap_or("").trim();
        let parts: Vec<&str> = code.split_whitespace().collect();
        if parts.len() >= 4 && parts[0] == "deb" {
            let non_opt: Vec<&str> = parts[1..]
                .iter()
                .copied()
                .filter(|p| !p.starts_with('['))
                .collect();
            if non_opt.len() >= 3 && (non_opt[0].contains("ubuntu.com") || non_opt[0].contains("debian.org")) {
                for c in &non_opt[2..] {
                    comps.insert((*c).to_string());
                }
            }
        }
    }
}

/// Fast zero-subprocess Flatpak status & installed app scan.
pub fn scan_flatpak_state() -> (bool, bool, Vec<FlatpakApp>) {
    let available = Path::new("/usr/bin/flatpak").is_file() || Path::new("/bin/flatpak").is_file();
    if !available {
        return (false, false, Vec::new());
    }
    let home = paths::home_dir();
    let xdg_data = paths::xdg_base(XdgKind::Data);
    let user_cfg = xdg_data.join("flatpak/repo/config");
    let sys_cfg = root_path("/var/lib/flatpak/repo/config");
    let has_flathub = [user_cfg, sys_cfg].iter().any(|p| {
        fs::read_to_string(p)
            .map(|t| t.contains("[remote \"flathub\"]"))
            .unwrap_or(false)
    });

    let mut apps = Vec::new();
    let mut seen = HashSet::new();
    let scopes = [
        ("user", xdg_data.join("flatpak/app")),
        ("user", home.join(".local/share/flatpak/app")),
        ("system", root_path("/var/lib/flatpak/app")),
    ];
    for (scope, root) in scopes {
        let Ok(rd) = fs::read_dir(&root) else { continue };
        for entry in rd.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            if id.starts_with('.') || !seen.insert(id.clone()) {
                continue;
            }
            if !entry.path().is_dir() {
                continue;
            }
            let name = id.rsplit('.').next().unwrap_or(&id).to_string();
            apps.push(FlatpakApp {
                id,
                name,
                version: String::new(),
                scope: scope.to_string(),
            });
        }
    }
    apps.sort_by_key(|a| a.name.to_lowercase());
    (available, has_flathub, apps)
}

/// Read installed AppImages tracked by App Installer.
pub fn read_appimages() -> Vec<AppImageEntry> {
    crate::appimage::list(None)
}

pub fn appimages_folder() -> PathBuf {
    paths::home_dir().join("Applications")
}

/// Read `~/.local/state/nfua/install/history.jsonl` (newest last).
pub fn read_history() -> Vec<HistoryEntry> {
    let p = paths::xdg_base(XdgKind::State)
        .join("nfua")
        .join("install")
        .join("history.jsonl");
    let Ok(raw) = fs::read_to_string(&p) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let packages = v
            .get("packages")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        out.push(HistoryEntry {
            t: v.get("t").and_then(Value::as_f64).unwrap_or(0.0),
            op: v.get("op").and_then(Value::as_str).unwrap_or("").to_string(),
            packages,
            ok: v.get("ok").and_then(Value::as_bool).unwrap_or(false),
            rc: v.get("rc").and_then(Value::as_i64).map(|x| x as i32),
            cancelled: v.get("cancelled").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    out
}

/// Append a job entry to `~/.local/state/nfua/install/history.jsonl`.
pub fn append_history(op: &str, packages: &[String], ok: bool, rc: Option<i32>, cancelled: bool) {
    let p = paths::xdg_base(XdgKind::State)
        .join("nfua")
        .join("install")
        .join("history.jsonl");
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let line = serde_json::json!({
        "t": now,
        "op": op,
        "packages": packages,
        "ok": ok,
        "rc": rc,
        "cancelled": cancelled,
    });
    if let Ok(mut existing) = fs::read_to_string(&p) {
        existing.push_str(&line.to_string());
        existing.push('\n');
        let _ = fs::write(&p, existing);
    } else {
        let _ = fs::write(&p, format!("{line}\n"));
    }
}

/// Local-only GE-Proton compatibilitytools.d scanner (zero network!).
pub fn geproton_status() -> GeProtonStatus {
    crate::geproton::status_with_saved(None)
}

/// Format byte sizes cleanly (`12.4 MB`, `512 KB`, etc.).
pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Format Unix epoch timestamp into `YYYY-MM-DD HH:MM` (UTC/local via `libc::localtime_r`).
pub fn format_datetime(epoch_secs: u64) -> String {
    if epoch_secs == 0 {
        return "never".to_string();
    }
    let t = epoch_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}
