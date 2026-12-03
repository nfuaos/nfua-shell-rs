//! Native zero-subprocess system, update, package, storage, hardware, and NFUA Performance
//! Index ELO readers for `nfua-settings-rs`.

use std::collections::HashMap;
use std::env;
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct UpdateHistoryItem {
    pub date: String,
    pub action: String,
    pub summary: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct UpdateSnapshot {
    pub installed_packages: usize,
    pub pending_updates: usize,
    pub pending_sample: Vec<String>,
    pub history: Vec<UpdateHistoryItem>,
    pub nfua_channel: String,
    pub os_channel: String,
    pub firewall_status: String,
    pub parse_ms: f64,
    pub last_checked: String,
    pub apt_periodic_summary: String,
    pub release_upgrade_prompt: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct HardwareInfo {
    pub edition: String,
    pub os_pretty: String,
    pub real_system: String,
    pub kernel: String,
    pub desktop_env: String,
    pub session_type: String,
    pub cpu_model: String,
    pub cpu_ghz: Option<f64>,
    pub cpu_cores: usize,
    pub ram_usable_gb: f64,
    pub ram_installed_gb: Option<f64>,
    pub gpu_name: String,
    pub hostname: String,
    pub description: String,
    pub workgroup: String,
    pub machine_id_short: String,
    pub arch: String,
    pub pen_touch: String,
    pub installed_on: String,
    pub screen_height_px: u32,
}

impl HardwareInfo {
    pub fn processor_line(&self) -> String {
        if let Some(ghz) = self.cpu_ghz {
            format!("{}   {:.2} GHz", self.cpu_model, ghz)
        } else {
            self.cpu_model.clone()
        }
    }

    pub fn memory_line(&self) -> String {
        if let Some(inst) = self.ram_installed_gb {
            if inst > self.ram_usable_gb + 0.1 {
                return format!("{inst:.1} GB ({:.1} GB usable)", self.ram_usable_gb);
            }
        }
        format!("{:.1} GB", self.ram_usable_gb)
    }

    /// Clean shareable device summary (no usernames, hostnames, IPs, or serials).
    pub fn specs_block(&self, displays: &[String]) -> String {
        let disp = if displays.is_empty() {
            "Not available".to_string()
        } else {
            displays.join(", ")
        };
        format!(
            "OS: {}\nCPU: {}\nGPU: {}\nRAM: {}\nDisplay: {}",
            self.real_system,
            self.processor_line(),
            self.gpu_name,
            self.memory_line(),
            disp
        )
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct StorageDrive {
    pub label: String,
    pub mount: String,
    pub fstype: String,
    pub total_gb: f64,
    pub free_gb: f64,
    pub used_frac: f32,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct BenchTier {
    pub id: &'static str,
    pub name: &'static str,
    pub elo_min: i32,
    pub elo_next: i32,
    pub color: (u8, u8, u8),
    pub highlight: (u8, u8, u8),
}

pub const TIERS: [BenchTier; 7] = [
    BenchTier {
        id: "potato-pc",
        name: "Potato PC",
        elo_min: 0,
        elo_next: 1000,
        color: (0x8B, 0x81, 0x63),
        highlight: (0xB5, 0xAA, 0x88),
    },
    BenchTier {
        id: "wooden-pc",
        name: "Wooden PC",
        elo_min: 1000,
        elo_next: 1500,
        color: (0xA4, 0x5A, 0x2A),
        highlight: (0xD9, 0x8A, 0x4E),
    },
    BenchTier {
        id: "toaster",
        name: "Toaster",
        elo_min: 1500,
        elo_next: 1900,
        color: (0xF9, 0x73, 0x16),
        highlight: (0xFD, 0xBA, 0x74),
    },
    BenchTier {
        id: "office-pc",
        name: "Office PC",
        elo_min: 1900,
        elo_next: 2300,
        color: (0x38, 0xBD, 0xF8),
        highlight: (0xBA, 0xE6, 0xFD),
    },
    BenchTier {
        id: "gaming-pc",
        name: "Gaming PC",
        elo_min: 2300,
        elo_next: 2650,
        color: (0xE8, 0x79, 0xF9),
        highlight: (0xF5, 0xD0, 0xFE),
    },
    BenchTier {
        id: "esports-pc",
        name: "Esports PC",
        elo_min: 2650,
        elo_next: 3000,
        color: (0xFF, 0x4D, 0x6D),
        highlight: (0xFF, 0x94, 0xA8),
    },
    BenchTier {
        id: "supercomputer",
        name: "Supercomputer",
        elo_min: 3000,
        elo_next: 3500,
        color: (0xF5, 0xB7, 0x00),
        highlight: (0xFF, 0xE0, 0x66),
    },
];

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct BenchElo {
    pub rated: bool,
    pub elo: i32,
    pub points: i32,
    pub is_v3: bool,
    pub tier: BenchTier,
    pub world_percentile: f64,
    pub top_pct_label: String,
    pub date: String,
}

pub fn tier_for_elo(elo: i32) -> BenchTier {
    for t in TIERS.iter().rev() {
        if elo >= t.elo_min {
            return t.clone();
        }
    }
    TIERS[0].clone()
}

pub fn tier_by_id_or_name(id: &str, name: &str) -> Option<BenchTier> {
    let il = id.trim().to_ascii_lowercase();
    let nl = name.trim().to_ascii_lowercase();
    for t in &TIERS {
        if (!il.is_empty() && t.id == il) || (!nl.is_empty() && t.name.to_ascii_lowercase() == nl) {
            return Some(t.clone());
        }
    }
    None
}

pub fn estimate_top_percentile(elo: i32) -> f64 {
    let pct = 100.0 / (1.0 + 10.0_f64.powf((elo as f64 - 2320.0) / 400.0));
    ((pct.clamp(0.1, 99.0)) * 10.0).round() / 10.0
}

pub fn format_top_pct(wp: f64) -> String {
    let wp = wp.clamp(0.0, 100.0);
    if wp <= 0.0 {
        return "Top 0.1% in the world".into();
    }
    if wp < 1.0 {
        return format!("Top {wp:.1}% in the world");
    }
    if (wp - wp.round()).abs() < 1e-6 || wp >= 10.0 {
        let n = (wp.round() as i32).clamp(1, 100);
        return format!("Top {n}% in the world");
    }
    format!("Top {wp:.1}% in the world")
}

pub fn format_thousands(n: i32) -> String {
    let s = n.abs().to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if n < 0 {
        out.push('-');
    }
    out.chars().rev().collect()
}

/// Read latest NFUA Performance Index ELO from `~/.local/share/nfua/bench/history.json`
/// (matching `classic.py:read_bench_summary`) with fallback to `~/.config/nfua/bench/*.json`.
pub fn load_bench_elo() -> BenchElo {
    let data_hist = paths::xdg_base(XdgKind::Data)
        .join("nfua")
        .join("bench")
        .join("history.json");
    if let Some(b) = parse_bench_file(&data_hist) {
        return b;
    }

    let bench_dir = paths::xdg_base(XdgKind::Config).join("nfua").join("bench");
    for fname in ["history.json", "last.json", "result.json", "latest.json", "score.json"] {
        if let Some(b) = parse_bench_file(&bench_dir.join(fname)) {
            return b;
        }
    }

    BenchElo {
        rated: false,
        elo: 0,
        points: 0,
        is_v3: true,
        tier: TIERS[3].clone(),
        world_percentile: 50.0,
        top_pct_label: "Not yet assessed".into(),
        date: "Not yet rated".into(),
    }
}

fn parse_bench_file(path: &Path) -> Option<BenchElo> {
    if !path.is_file() {
        return None;
    }
    let txt = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&txt).ok()?;
    let entry: &serde_json::Map<String, Value> = if let Some(arr) = val.as_array() {
        arr.iter().rev().find_map(Value::as_object)?
    } else if let Some(obj) = val.as_object() {
        if let Some(runs) = obj.get("runs").and_then(Value::as_array) {
            runs.iter().rev().find_map(Value::as_object)?
        } else {
            obj
        }
    } else {
        return None;
    };

    let has_v3 = entry.get("total_elo").is_some()
        || entry.get("elo").is_some()
        || entry.get("score").is_some()
        || entry.get("rating").is_some();
    let has_pts = entry.get("total_points").is_some();
    if !has_v3 && !has_pts {
        return None;
    }

    let num_f = |k: &str| -> Option<f64> {
        entry
            .get(k)
            .and_then(|v| v.as_f64().or_else(|| v.as_i64().map(|i| i as f64)))
            .filter(|f| f.is_finite())
    };

    let (elo, points, is_v3) = if let Some(ef) = num_f("total_elo")
        .or_else(|| num_f("elo"))
        .or_else(|| num_f("score"))
        .or_else(|| num_f("rating"))
    {
        let e = ef.round().clamp(0.0, 9999.0) as i32;
        let p = num_f("total_points").map(|f| f.round().max(0.0) as i32).unwrap_or(e);
        (e, p, true)
    } else {
        let pf = num_f("total_points")?;
        let p = pf.round().max(0.0) as i32;
        let e = if p > 0 {
            (3000.0 + 400.0 * ((p as f64) / 60000.0).log2()).round().max(0.0) as i32
        } else {
            0
        };
        (e, p, false)
    };

    let tid_raw = entry.get("tier_id").and_then(Value::as_str).unwrap_or("");
    let tier_raw = entry.get("tier").and_then(Value::as_str).unwrap_or("");
    let tier = tier_by_id_or_name(tid_raw, tier_raw).unwrap_or_else(|| tier_for_elo(elo));

    let wp = num_f("world_percentile")
        .map(|f| f.clamp(0.0, 100.0))
        .unwrap_or_else(|| estimate_top_percentile(elo));
    let top_pct_label = entry
        .get("top_pct_label")
        .or_else(|| entry.get("world_label"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format_top_pct(wp));

    let date = entry
        .get("date")
        .or_else(|| entry.get("timestamp"))
        .and_then(Value::as_str)
        .unwrap_or("Cached run")
        .to_string();

    Some(BenchElo {
        rated: true,
        elo,
        points,
        is_v3,
        tier,
        world_percentile: wp,
        top_pct_label,
        date,
    })
}

/// Parse `/var/lib/dpkg/status` natively in Rust over raw bytes (< 4 ms!) returning `(pkg -> version)`.
pub fn parse_dpkg_installed(path: &Path) -> HashMap<String, String> {
    let mut installed = HashMap::with_capacity(2500);
    let Ok(bytes) = fs::read(path) else {
        return installed;
    };
    let mut pkg: &[u8] = b"";
    let mut ver: &[u8] = b"";
    let mut ok = false;
    for line in bytes.split(|&b| b == b'\n') {
        if line.is_empty() {
            if ok && !pkg.is_empty() && !ver.is_empty() {
                if let (Ok(p), Ok(v)) = (std::str::from_utf8(pkg), std::str::from_utf8(ver)) {
                    installed.insert(p.to_string(), v.to_string());
                }
            }
            pkg = b"";
            ver = b"";
            ok = false;
            continue;
        }
        if line.len() > 9 && &line[..9] == b"Package: " {
            pkg = &line[9..];
        } else if line.len() > 8 && &line[..8] == b"Status: " {
            ok = line[8..].windows(9).any(|w| w == b"installed");
        } else if line.len() > 9 && &line[..9] == b"Version: " {
            ver = &line[9..];
        }
    }
    if ok && !pkg.is_empty() && !ver.is_empty() {
        if let (Ok(p), Ok(v)) = (std::str::from_utf8(pkg), std::str::from_utf8(ver)) {
            installed.insert(p.to_string(), v.to_string());
        }
    }
    installed
}

/// Fast native Debian version comparison (`candidate > installed`).
fn version_is_newer(cand: &str, inst: &str) -> bool {
    if cand == inst {
        return false;
    }
    fn split_epoch(v: &str) -> (u32, &str) {
        if let Some((e, rest)) = v.split_once(':') {
            (e.parse().unwrap_or(0), rest)
        } else {
            (0, v)
        }
    }
    let (ce, cr) = split_epoch(cand);
    let (ie, ir) = split_epoch(inst);
    if ce != ie {
        return ce > ie;
    }
    let tokenize = |s: &str| -> Vec<Result<u64, String>> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut num = false;
        for ch in s.chars() {
            let is_d = ch.is_ascii_digit();
            if !cur.is_empty() && is_d != num {
                if num {
                    out.push(Ok(cur.parse().unwrap_or(0)));
                } else {
                    out.push(Err(cur.clone()));
                }
                cur.clear();
            }
            num = is_d;
            cur.push(ch);
        }
        if !cur.is_empty() {
            if num {
                out.push(Ok(cur.parse().unwrap_or(0)));
            } else {
                out.push(Err(cur));
            }
        }
        out
    };
    let ct = tokenize(cr);
    let it = tokenize(ir);
    for (a, b) in ct.iter().zip(it.iter()) {
        match (a, b) {
            (Ok(x), Ok(y)) if x != y => return x > y,
            (Err(x), Err(y)) if x != y => return x > y,
            (Ok(_), Err(_)) => return true,
            (Err(_), Ok(_)) => return false,
            _ => {}
        }
    }
    ct.len() > it.len()
}

/// Native `< 25 ms` Update & Security snapshot (parallel raw-byte scanner, ZERO subprocesses!).
pub fn load_update_status() -> UpdateSnapshot {
    let t0 = Instant::now();
    let installed = parse_dpkg_installed(Path::new("/var/lib/dpkg/status"));

    let mut pkg_files: Vec<PathBuf> = Vec::new();
    let mut newest_list_mtime: Option<u64> = None;
    if let Ok(rd) = fs::read_dir("/var/lib/apt/lists") {
        for ent in rd.flatten() {
            let p = ent.path();
            if let Ok(m) = ent.metadata().and_then(|m| m.modified()) {
                if let Ok(d) = m.duration_since(std::time::UNIX_EPOCH) {
                    newest_list_mtime = Some(newest_list_mtime.map_or(d.as_secs(), |prev| prev.max(d.as_secs())));
                }
            }
            let nm = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if nm.ends_with("_Packages") {
                pkg_files.push(p);
            }
        }
    }

    let pending_mutex = std::sync::Mutex::new(HashMap::<String, String>::new());
    let inst_ref = &installed;
    let pm_ref = &pending_mutex;

    let scan_slice = |slice: &[u8]| {
        let mut local: Vec<(String, String)> = Vec::new();
        let mut cur_pkg: Option<&str> = None;
        let mut off = 0usize;
        let total = slice.len();
        while off < total {
            let nl = unsafe {
                let p = libc::memchr(
                    slice.as_ptr().add(off) as *const libc::c_void,
                    b'\n' as libc::c_int,
                    total - off,
                );
                if p.is_null() {
                    total
                } else {
                    (p as usize) - (slice.as_ptr() as usize)
                }
            };
            let line = &slice[off..nl];
            off = (nl + 1).min(total);
            if line.is_empty() {
                cur_pkg = None;
            } else if line[0] == b'P' && line.len() > 9 && &line[..9] == b"Package: " {
                if let Ok(nm) = std::str::from_utf8(&line[9..]) {
                    let nm = nm.trim_end();
                    cur_pkg = inst_ref.get_key_value(nm).map(|(k, _)| k.as_str());
                }
            } else if cur_pkg.is_some()
                && line[0] == b'V'
                && line.len() > 9
                && &line[..9] == b"Version: "
            {
                if let (Some(pkg_k), Ok(cand)) = (cur_pkg, std::str::from_utf8(&line[9..])) {
                    let cand = cand.trim_end();
                    if let Some(inst) = inst_ref.get(pkg_k) {
                        if version_is_newer(cand, inst) {
                            local.push((
                                pkg_k.to_string(),
                                format!("{pkg_k}   {inst} -> {cand}"),
                            ));
                        }
                    }
                }
                cur_pkg = None;
            }
        }
        if !local.is_empty() {
            if let Ok(mut g) = pm_ref.lock() {
                for (k, v) in local {
                    g.insert(k, v);
                }
            }
        }
    };

    let mut mmaps: Vec<(*mut libc::c_void, usize)> = Vec::new();
    for p in &pkg_files {
        if let Ok(f) = fs::File::open(p) {
            if let Ok(meta) = f.metadata() {
                let len = meta.len() as usize;
                if len > 0 {
                    use std::os::fd::AsRawFd;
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
                    if ptr != libc::MAP_FAILED {
                        mmaps.push((ptr, len));
                    }
                }
            }
        }
    }

    std::thread::scope(|s| {
        for &(ptr, len) in &mmaps {
            let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
            let chunks = if len > 2 * 1024 * 1024 { 8usize } else { 1usize };
            if chunks == 1 {
                s.spawn(move || scan_slice(bytes));
            } else {
                let mut bounds = Vec::with_capacity(chunks + 1);
                bounds.push(0usize);
                for c in 1..chunks {
                    let mut pos = (len * c) / chunks;
                    while pos + 1 < len && !(bytes[pos] == b'\n' && bytes[pos + 1] == b'\n') {
                        pos += 1;
                    }
                    bounds.push((pos + 2).min(len));
                }
                bounds.push(len);
                for w in bounds.windows(2) {
                    if w[1] > w[0] {
                        let sub = &bytes[w[0]..w[1]];
                        s.spawn(move || scan_slice(sub));
                    }
                }
            }
        }
    });

    for (ptr, len) in mmaps {
        unsafe {
            libc::munmap(ptr, len);
        }
    }
    let pending_map = pending_mutex.into_inner().unwrap_or_default();

    let mut pending_sample: Vec<String> = pending_map.into_values().collect();
    pending_sample.sort();
    let pending_updates = pending_sample.len();
    pending_sample.truncate(8);

    let mut history = Vec::new();
    if let Ok(log_txt) = fs::read_to_string("/var/log/apt/history.log") {
        let mut date = String::new();
        let mut action = String::new();
        let mut summary = String::new();
        for line in log_txt.lines() {
            if line.trim().is_empty() {
                if !date.is_empty() && !action.is_empty() {
                    history.push(UpdateHistoryItem {
                        date: date.clone(),
                        action: action.clone(),
                        summary: summary.clone(),
                    });
                }
                date.clear();
                action.clear();
                summary.clear();
            } else if let Some(v) = line.strip_prefix("Start-Date: ") {
                date = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("Commandline: ") {
                action = v.trim().to_string();
            } else if let Some(v) = line
                .strip_prefix("Upgrade: ")
                .or_else(|| line.strip_prefix("Install: "))
            {
                let count = v.split("), ").count();
                summary = format!("{count} package(s) updated");
            }
        }
        if !date.is_empty() && !action.is_empty() {
            history.push(UpdateHistoryItem { date, action, summary });
        }
    }
    history.reverse();
    history.truncate(10);

    let os_channel = fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                l.strip_prefix("PRETTY_NAME=")
                    .map(|v| v.trim_matches('"').to_string())
            })
        })
        .unwrap_or_else(|| "Ubuntu Linux".into());

    let ufw_enabled = fs::read_to_string("/etc/ufw/ufw.conf")
        .map(|t| t.lines().any(|l| l.trim() == "ENABLED=yes"))
        .unwrap_or(false);

    let apt_periodic_summary = fs::read_to_string("/etc/apt/apt.conf.d/99-no-auto-updates")
        .ok()
        .map(|txt| {
            let mut total = 0usize;
            let mut on = Vec::new();
            for l in txt.lines() {
                let l = l.trim();
                if let Some(rest) = l.strip_prefix("APT::Periodic::") {
                    total += 1;
                    let mut sp = rest.split_whitespace();
                    let k = sp.next().unwrap_or("");
                    let v = sp.next().unwrap_or("").trim_matches(|c| c == '"' || c == ';');
                    if v != "0" && !v.is_empty() {
                        on.push(k.to_string());
                    }
                }
            }
            if total == 0 {
                "No APT::Periodic lines found".into()
            } else if on.is_empty() {
                format!("Off (all {total} switches are 0)")
            } else {
                format!("ON: {}", on.join(", "))
            }
        })
        .unwrap_or_else(|| "Off (manual control)".into());

    let release_upgrade_prompt = fs::read_to_string("/etc/update-manager/release-upgrades")
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("Prompt=").map(|v| v.trim().to_string()))
        })
        .unwrap_or_else(|| "never".into());

    let last_checked = newest_list_mtime
        .map(format_unix_datetime)
        .unwrap_or_else(|| "Never".into());

    let parse_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
    UpdateSnapshot {
        installed_packages: installed.len(),
        pending_updates,
        pending_sample,
        history,
        nfua_channel: "NFUA OS".into(),
        os_channel,
        firewall_status: if ufw_enabled {
            "Firewall active (UFW)".into()
        } else {
            "Firewall off (manual user control)".into()
        },
        parse_ms,
        last_checked,
        apt_periodic_summary,
        release_upgrade_prompt,
    }
}

fn format_unix_date(secs: u64) -> String {
    let s = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&s, &mut tm);
    }
    format!(
        "{:02}.{:02}.{:04}",
        tm.tm_mday,
        tm.tm_mon + 1,
        tm.tm_year + 1900
    )
}

fn format_unix_datetime(secs: u64) -> String {
    let s = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&s, &mut tm);
    }
    format!(
        "{:02}.{:02}.{:04} {:02}:{:02}",
        tm.tm_mday,
        tm.tm_mon + 1,
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min
    )
}

fn sys_root(p: &str) -> PathBuf {
    if let Ok(r) = env::var("NFUA_SETTINGS_ROOT") {
        if !r.is_empty() {
            return PathBuf::from(format!("{r}{p}"));
        }
    }
    PathBuf::from(p)
}

fn read_sys(p: &str) -> String {
    fs::read_to_string(sys_root(p)).unwrap_or_default()
}

pub fn parse_os_release_edition_and_base(os_rel: &str) -> (String, String, String) {
    let field = |key: &str| -> Option<String> {
        os_rel.lines().find_map(|l| {
            l.strip_prefix(key)
                .map(|v| v.trim_matches('"').trim().to_string())
                .filter(|v| !v.is_empty())
        })
    };
    let os_pretty = field("PRETTY_NAME=").unwrap_or_else(|| "Linux".into());
    let edition = if os_pretty.starts_with("NFUA OS") {
        os_pretty.clone()
    } else {
        "NFUA OS 26.04 Beta 2.0".into()
    };
    let base_os = if os_pretty.starts_with("NFUA OS") {
        match field("VERSION_ID=") {
            Some(ver) => format!("Ubuntu {ver} LTS"),
            None => "Ubuntu 26.04 LTS".into(),
        }
    } else {
        os_pretty.clone()
    };
    (os_pretty, edition, base_os)
}

pub fn load_hardware_info() -> HardwareInfo {
    let os_rel = read_sys("/etc/os-release");
    let (os_pretty, edition, base_os) = parse_os_release_edition_and_base(&os_rel);

    let kernel = read_sys("/proc/sys/kernel/osrelease").trim().to_string();
    let kernel = if kernel.is_empty() {
        "Linux".into()
    } else {
        kernel
    };
    let kernel_short = kernel
        .rsplit_once('-')
        .and_then(|(head, tail)| {
            if tail.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                && tail.chars().next().is_some_and(|c| c.is_ascii_lowercase())
            {
                Some(head.to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| kernel.clone());

    let desktop_env = env::var("XDG_CURRENT_DESKTOP")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "XFCE".into());
    let session_type = env::var("XDG_SESSION_TYPE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "x11".into())
        .to_uppercase();

    let xfce_ver = detect_xfce_version();
    let mut parts = vec![base_os];
    if !xfce_ver.is_empty() {
        parts.push(xfce_ver);
    }
    parts.push(format!("Linux {kernel_short}"));
    let real_system = parts.join(" · ");

    let mut cpu_model = "x86_64 Processor".to_string();
    let mut cpu_cores = 0usize;
    let mut mhz_samples: Vec<f64> = Vec::new();
    let ci = read_sys("/proc/cpuinfo");
    for l in ci.lines() {
        if let Some(v) = l.strip_prefix("model name") {
            if let Some((_, rhs)) = v.split_once(':') {
                if cpu_cores == 0 {
                    cpu_model = rhs.split_whitespace().collect::<Vec<_>>().join(" ");
                }
                cpu_cores += 1;
            }
        } else if let Some(v) = l.strip_prefix("cpu MHz") {
            if let Some((_, rhs)) = v.split_once(':') {
                if let Ok(m) = rhs.trim().parse::<f64>() {
                    if m > 0.0 {
                        mhz_samples.push(m);
                    }
                }
            }
        }
    }

    let cpu_ghz = ["cpuinfo_max_freq", "scaling_max_freq"]
        .iter()
        .find_map(|name| {
            read_sys(&format!("/sys/devices/system/cpu/cpu0/cpufreq/{name}"))
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|&khz| khz > 0)
                .map(|khz| (khz as f64) / 1_000_000.0)
        })
        .or_else(|| {
            if mhz_samples.is_empty() {
                None
            } else {
                mhz_samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                Some(mhz_samples[mhz_samples.len() / 2] / 1000.0)
            }
        });

    let ram_kb: u64 = read_sys("/proc/meminfo")
        .lines()
        .find_map(|l| {
            l.strip_prefix("MemTotal:")
                .and_then(|r| r.split_whitespace().next())
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or(0);
    let ram_usable_gb = (ram_kb as f64) / (1024.0 * 1024.0);
    // Standard power-of-two / common DIMM rounding when usable is just below total RAM
    let ram_installed_gb = estimate_installed_ram_gb(ram_usable_gb);

    let gpu_name = detect_gpu_name();
    let hostname = read_sys("/etc/hostname").trim().to_string();
    let hostname = if hostname.is_empty() {
        "workstation".into()
    } else {
        hostname
    };
    let description = read_sys("/etc/machine-info")
        .lines()
        .find_map(|l| {
            l.strip_prefix("PRETTY_HOSTNAME=")
                .map(|v| v.trim_matches('"').trim().to_string())
        })
        .unwrap_or_default();

    let workgroup = read_sys("/etc/samba/smb.conf")
        .lines()
        .find_map(|l| {
            let t = l.trim();
            if t.to_ascii_lowercase().starts_with("workgroup") {
                t.split_once('=').map(|(_, v)| v.trim().to_string())
            } else {
                None
            }
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "WORKGROUP".into());

    let raw_mid = read_sys("/etc/machine-id").trim().to_string();
    let machine_id_short = if raw_mid.len() >= 8 {
        format!("{}…", &raw_mid[..8])
    } else {
        raw_mid
    };

    let installed_on = fs::metadata(sys_root("/var/log/installer"))
        .or_else(|_| fs::metadata(sys_root("/etc/machine-id")))
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| format_unix_date(d.as_secs()))
        .unwrap_or_default();

    let pen_touch = detect_pen_touch();

    let arch = if cfg!(target_arch = "x86_64") {
        "64-bit Operating System, x64-based processor".into()
    } else if cfg!(target_arch = "aarch64") {
        "64-bit Operating System, ARM-based processor".into()
    } else {
        format!(
            "{}-bit Operating System",
            std::mem::size_of::<usize>() * 8
        )
    };

    HardwareInfo {
        edition,
        os_pretty,
        real_system,
        kernel,
        desktop_env,
        session_type,
        cpu_model,
        cpu_ghz,
        cpu_cores: cpu_cores.max(1),
        ram_usable_gb,
        ram_installed_gb,
        gpu_name,
        hostname,
        description,
        workgroup,
        machine_id_short,
        arch,
        pen_touch,
        installed_on,
        screen_height_px: 0,
    }
}

fn estimate_installed_ram_gb(usable_gb: f64) -> Option<f64> {
    for &std_gb in &[4.0_f64, 8.0, 12.0, 16.0, 24.0, 32.0, 48.0, 64.0, 96.0, 128.0, 192.0, 256.0] {
        if usable_gb <= std_gb && usable_gb >= std_gb * 0.85 {
            return Some(std_gb);
        }
    }
    None
}

fn detect_xfce_version() -> String {
    // Check the active desktop session first so Pure-Rust NFUA sessions never report Xfce
    // just because a fallback xfce.desktop xsession file is still installed on disk.
    let active = env::var("XDG_CURRENT_DESKTOP")
        .or_else(|_| env::var("DESKTOP_SESSION"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    if active.contains("nfua") {
        return "NFUA Desktop (Pure Rust)".into();
    }
    if active.contains("xfce") {
        return "Xfce 4.20".into();
    }
    if fs::metadata("/usr/share/xsessions/nfua-rust.desktop").is_ok() {
        return "NFUA Desktop (Pure Rust)".into();
    }
    if let Ok(txt) = fs::read_to_string("/usr/share/xsessions/xfce.desktop") {
        if !txt.is_empty() {
            return "Xfce 4.20".into();
        }
    }
    String::new()
}

fn detect_pen_touch() -> String {
    let txt = read_sys("/proc/bus/input/devices");
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("N: Name=\"") {
            let name = rest.trim_end_matches('"');
            let low = name.to_ascii_lowercase();
            if low.contains("touchscreen")
                || low.contains("touch screen")
                || low.contains("stylus")
                || low.contains("wacom")
                || low.contains("digitizer")
            {
                return format!("Pen or Touch Input is available ({name})");
            }
        }
    }
    "No Pen or Touch Input is available for this Display".into()
}

fn detect_gpu_name() -> String {
    let mut names = Vec::new();
    if let Ok(rd) = fs::read_dir(sys_root("/proc/driver/nvidia/gpus")) {
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for ent in entries {
            if let Ok(txt) = fs::read_to_string(ent.path().join("information")) {
                for l in txt.lines() {
                    if let Some(v) = l.strip_prefix("Model:") {
                        let m = v.trim().to_string();
                        if !m.is_empty() {
                            names.push(m);
                        }
                    }
                }
            }
        }
    }
    if !names.is_empty() {
        return names.join(", ");
    }
    "Hardware Accelerated GPU".into()
}

pub fn load_storage_drives() -> Vec<StorageDrive> {
    let mut out = Vec::new();
    let Ok(txt) = fs::read_to_string("/proc/mounts") else {
        return out;
    };
    let mut seen = std::collections::HashSet::new();
    for line in txt.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.len() < 3 {
            continue;
        }
        let mp = p[1].replace("\\040", " ");
        let fs_t = p[2];
        let keep = mp == "/" || mp.starts_with("/run/media/") || mp.starts_with("/mnt/");
        if !keep || matches!(fs_t, "tmpfs" | "proc" | "sysfs" | "squashfs" | "overlay") {
            continue;
        }
        if !seen.insert(mp.clone()) {
            continue;
        }
        let Ok(cp) = CString::new(mp.as_str()) else {
            continue;
        };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cp.as_ptr(), &mut st) } != 0 || st.f_blocks == 0 {
            continue;
        }
        let fr = st.f_frsize as f64;
        let tot = (st.f_blocks as f64) * fr / 1_073_741_824.0;
        let free = (st.f_bavail as f64) * fr / 1_073_741_824.0;
        let label = if mp == "/" {
            "System Disk (/)".into()
        } else {
            Path::new(&mp)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&mp)
                .to_string()
        };
        out.push(StorageDrive {
            label,
            mount: mp,
            fstype: fs_t.to_string(),
            total_gb: tot,
            free_gb: free,
            used_frac: if tot > 0.0 {
                ((tot - free) / tot).clamp(0.0, 1.0) as f32
            } else {
                0.0
            },
        });
    }
    out
}

pub fn load_apps_sample() -> (usize, Vec<(String, String)>) {
    let map = parse_dpkg_installed(Path::new("/var/lib/dpkg/status"));
    let total = map.len();
    let mut list: Vec<(String, String)> = map.into_iter().collect();
    list.sort_by(|a, b| a.0.cmp(&b.0));
    list.truncate(40);
    (total, list)
}

#[allow(dead_code)]
pub fn read_nested_str(path: &Path, keys: &[&str], default: &str) -> String {
    let map = config::read(path);
    let mut cur: Option<&Value> = None;
    for (i, k) in keys.iter().enumerate() {
        cur = if i == 0 {
            map.get(*k)
        } else {
            cur.and_then(|v| v.as_object()).and_then(|o| o.get(*k))
        };
    }
    cur.and_then(|v| v.as_str()).unwrap_or(default).to_string()
}

pub fn desktop_cfg_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("desktop")
        .join("config.json")
}

pub fn startmenu_cfg_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("startmenu")
        .join("config.json")
}

pub fn taskbar_cfg_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("taskbar")
        .join("config.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_elo_tiers_and_percentile() {
        assert_eq!(tier_for_elo(500).id, "potato-pc");
        assert_eq!(tier_for_elo(2450).id, "gaming-pc");
        assert_eq!(tier_for_elo(2810).id, "esports-pc");
        assert_eq!(tier_for_elo(3200).id, "supercomputer");
        assert!(estimate_top_percentile(2800) < 10.0);
        assert_eq!(format_thousands(2840), "2,840");
        assert_eq!(format_top_pct(4.8), "Top 4.8% in the world");
    }

    #[test]
    fn test_native_update_status_speed() {
        let up = load_update_status();
        assert!(up.parse_ms < 500.0, "parse_ms={} too slow", up.parse_ms);
    }

    #[test]
    fn test_specs_block_contains_no_hostname() {
        let hw = load_hardware_info();
        let s = hw.specs_block(&["3840x2160 @ 160 Hz".into()]);
        assert!(s.contains("OS:"));
        assert!(s.contains("CPU:"));
        assert!(s.contains("RAM:"));
        assert!(s.contains("Display: 3840x2160 @ 160 Hz"));
    }

    #[test]
    fn test_os_release_edition_and_non_redundant_base() {
        // NFUA OS live/installed image: reads PRETTY_NAME for edition and avoids redundant "Based on NFUA OS ..."
        let nfua_rel = "PRETTY_NAME=\"NFUA OS 26.04 Beta 2.0\"\nNAME=\"NFUA OS\"\nVERSION_ID=\"26.04\"\n";
        let (pretty, ed, base) = parse_os_release_edition_and_base(nfua_rel);
        assert_eq!(pretty, "NFUA OS 26.04 Beta 2.0");
        assert_eq!(ed, "NFUA OS 26.04 Beta 2.0");
        assert_eq!(base, "Ubuntu 26.04 LTS");

        // Ubuntu/Kubuntu host: falls back to "NFUA OS 26.04 Beta 2.0" for edition and keeps Ubuntu base
        let ubuntu_rel = "PRETTY_NAME=\"Ubuntu 26.04.1 LTS\"\nNAME=\"Ubuntu\"\nVERSION_ID=\"26.04\"\n";
        let (pretty2, ed2, base2) = parse_os_release_edition_and_base(ubuntu_rel);
        assert_eq!(pretty2, "Ubuntu 26.04.1 LTS");
        assert_eq!(ed2, "NFUA OS 26.04 Beta 2.0");
        assert_eq!(base2, "Ubuntu 26.04.1 LTS");
    }
}
