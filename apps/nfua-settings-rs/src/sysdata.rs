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
    /// Where `pending_updates` came from (`UPDATE_SOURCE_APT` on a live system).
    pub update_source: String,
    pub history: Vec<UpdateHistoryItem>,
    pub nfua_channel: String,
    pub os_channel: String,
    pub firewall_status: String,
    pub parse_ms: f64,
    /// Time of the pure-Rust dpkg/list scan alone (the APT simulation is extra, ~0.1–1.5 s).
    pub scan_ms: f64,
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
    } else {
        let obj = val.as_object()?;
        if let Some(runs) = obj.get("runs").and_then(Value::as_array) {
            runs.iter().rev().find_map(Value::as_object)?
        } else {
            obj
        }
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

/// dpkg `Status:` line (`want flag status`): `true` only for a fully installed package.
fn dpkg_status_installed(status: &[u8]) -> bool {
    status.split(|&b| b == b' ').filter(|w| !w.is_empty()).nth(2) == Some(b"installed".as_slice())
}

/// dpkg `Status:` line: the user (or `apt-mark hold`) pinned this package.
fn dpkg_status_held(status: &[u8]) -> bool {
    status.split(|&b| b == b' ').find(|w| !w.is_empty()) == Some(b"hold".as_slice())
}

/// Parse `/var/lib/dpkg/status` natively in Rust over raw bytes (< 4 ms!) returning `(pkg -> version)`.
pub fn parse_dpkg_installed(path: &Path) -> HashMap<String, String> {
    parse_dpkg_status(path)
        .into_iter()
        .map(|p| (p.name, p.version))
        .collect()
}

/// One installed package from `/var/lib/dpkg/status` (multi-arch packages appear once per arch).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPkg {
    pub name: String,
    pub arch: String,
    pub version: String,
    pub held: bool,
}

/// Every fully installed package (`Status: … installed`, not `half-installed`/`config-files`).
pub fn parse_dpkg_status(path: &Path) -> Vec<InstalledPkg> {
    let mut out = Vec::with_capacity(3000);
    let Ok(bytes) = fs::read(path) else {
        return out;
    };
    let (mut pkg, mut ver, mut arch): (&[u8], &[u8], &[u8]) = (b"", b"", b"");
    let (mut ok, mut held) = (false, false);
    let mut flush = |pkg: &[u8], ver: &[u8], arch: &[u8], ok: bool, held: bool| {
        if ok && !pkg.is_empty() && !ver.is_empty() {
            if let (Ok(p), Ok(v), Ok(a)) = (
                std::str::from_utf8(pkg),
                std::str::from_utf8(ver),
                std::str::from_utf8(arch),
            ) {
                out.push(InstalledPkg {
                    name: p.trim().to_string(),
                    arch: a.trim().to_string(),
                    version: v.trim().to_string(),
                    held,
                });
            }
        }
    };
    for line in bytes.split(|&b| b == b'\n') {
        if line.is_empty() {
            flush(pkg, ver, arch, ok, held);
            (pkg, ver, arch, ok, held) = (b"", b"", b"", false, false);
        } else if let Some(v) = line.strip_prefix(b"Package: ") {
            pkg = v;
        } else if let Some(v) = line.strip_prefix(b"Status: ") {
            ok = dpkg_status_installed(v);
            held = dpkg_status_held(v);
        } else if let Some(v) = line.strip_prefix(b"Version: ") {
            ver = v;
        } else if let Some(v) = line.strip_prefix(b"Architecture: ") {
            arch = v;
        }
    }
    flush(pkg, ver, arch, ok, held);
    out
}

/// dpkg's character order: `~` before everything (even the end), letters before non-letters.
fn dpkg_char_order(c: Option<u8>) -> i32 {
    match c {
        None => 0,
        Some(b'~') => -1,
        Some(c) if c.is_ascii_digit() => 0,
        Some(c) if c.is_ascii_alphabetic() => c as i32,
        Some(c) => c as i32 + 256,
    }
}

/// dpkg's `verrevcmp` for one part (upstream version or Debian revision).
fn dpkg_cmp_part(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() || j < b.len() {
        while (i < a.len() && !a[i].is_ascii_digit()) || (j < b.len() && !b[j].is_ascii_digit()) {
            let ac = dpkg_char_order(a.get(i).copied().filter(|c| !c.is_ascii_digit()));
            let bc = dpkg_char_order(b.get(j).copied().filter(|c| !c.is_ascii_digit()));
            if ac != bc {
                return ac.cmp(&bc);
            }
            if i < a.len() && !a[i].is_ascii_digit() {
                i += 1;
            }
            if j < b.len() && !b[j].is_ascii_digit() {
                j += 1;
            }
        }
        while i < a.len() && a[i] == b'0' {
            i += 1;
        }
        while j < b.len() && b[j] == b'0' {
            j += 1;
        }
        let si = i;
        while i < a.len() && a[i].is_ascii_digit() {
            i += 1;
        }
        let sj = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        let (na, nb) = (&a[si..i], &b[sj..j]);
        match na.len().cmp(&nb.len()).then_with(|| na.cmp(nb)) {
            Ordering::Equal => {}
            o => return o,
        }
    }
    Ordering::Equal
}

/// Debian version ordering exactly like `dpkg --compare-versions` (`epoch:upstream-revision`,
/// `~` sorts before the end so `26.04~beta3.6 < 26.04`).
pub fn dpkg_compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    fn split(v: &str) -> (u64, &str, &str) {
        let v = v.trim();
        let (epoch, rest) = match v.split_once(':') {
            Some((e, r)) if !e.is_empty() && e.bytes().all(|c| c.is_ascii_digit()) => {
                (e.parse().unwrap_or(0), r)
            }
            _ => (0, v),
        };
        match rest.rsplit_once('-') {
            Some((up, rev)) => (epoch, up, rev),
            None => (epoch, rest, ""),
        }
    }
    let (ea, ua, ra) = split(a);
    let (eb, ub, rb) = split(b);
    ea.cmp(&eb)
        .then_with(|| dpkg_cmp_part(ua.as_bytes(), ub.as_bytes()))
        .then_with(|| dpkg_cmp_part(ra.as_bytes(), rb.as_bytes()))
}

/// `candidate > installed` in dpkg order.
fn version_is_newer(cand: &str, inst: &str) -> bool {
    dpkg_compare_versions(cand, inst) == std::cmp::Ordering::Greater
}

/// One update that is really waiting (what `Install now` would bring in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUpdate {
    /// `name` or `name:arch` exactly as APT prints it (foreign arches carry the suffix).
    pub name: String,
    /// Installed version; `None` for a NEW package the upgrades need (e.g. a new kernel).
    pub from: Option<String>,
    pub to: String,
}

impl PendingUpdate {
    fn sample_line(&self) -> String {
        match &self.from {
            Some(f) => format!("{}   {} -> {}", self.name, f, self.to),
            None => format!("{}   (new) {}", self.name, self.to),
        }
    }
}

/// The exact read-only simulation of App Installer's `update-all` (`apt-get upgrade
/// --with-new-pkgs`, see `nfua-install-rs/src/aptplan.rs::build_command`). APT itself applies
/// phased updates, pins, holds, kept-back packages, multi-arch and its own version ordering, so
/// this count is the number `Install now` really installs. `Debug::NoLocking` keeps it lock-free.
pub const APT_UPGRADE_SIM_ARGV: &[&str] = &[
    "apt-get",
    "-s",
    "-o",
    "Debug::NoLocking=true",
    "upgrade",
    "--with-new-pkgs",
];

/// Read-only `full-upgrade` simulation used ONLY when `upgrade --with-new-pkgs` keeps back
/// NVIDIA kernel/driver modules and every removal is strictly an allowlisted superseded
/// versioned NVIDIA module/firmware package (mirroring `nfua-install-rs/src/aptplan.rs`).
pub const APT_FULL_UPGRADE_SIM_ARGV: &[&str] = &[
    "apt-get",
    "-s",
    "-o",
    "Debug::NoLocking=true",
    "full-upgrade",
];

/// Strip an optional `:arch` suffix from a Debian package name.
fn strip_arch(name: &str) -> &str {
    name.split(':').next().unwrap_or(name)
}

/// True when `s` contains a `-`-delimited version token starting with an ASCII digit and
/// containing a dot followed by a digit (e.g. `7.0.0` or `595.99.02`).
fn has_dotted_version_segment(s: &str) -> bool {
    s.split('-').any(|tok| {
        let b = tok.as_bytes();
        if b.is_empty() || !b[0].is_ascii_digit() {
            return false;
        }
        b.windows(2).any(|w| w[0] == b'.' && w[1].is_ascii_digit())
    })
}

/// Mirrors `nfua-install-rs::aptplan::is_nvidia_driver_or_module_pkg`.
pub fn is_nvidia_driver_or_module_pkg(name: &str) -> bool {
    let base = strip_arch(name);
    base.starts_with("linux-modules-nvidia-")
        || base.starts_with("linux-objects-nvidia-")
        || base.starts_with("linux-signatures-nvidia-")
        || base.starts_with("nvidia-driver-")
        || base.starts_with("nvidia-kernel-")
        || base.starts_with("nvidia-dkms-")
        || base.starts_with("nvidia-firmware-")
}

/// Mirrors `nfua-install-rs::aptplan::is_safe_nvidia_replacement_removal`: strictly allowlist
/// ONLY superseded versioned NVIDIA kernel module / objects / signatures / firmware packages.
pub fn is_safe_nvidia_replacement_removal(name: &str) -> bool {
    let base = strip_arch(name);
    let rest = base
        .strip_prefix("linux-modules-nvidia-")
        .or_else(|| base.strip_prefix("linux-objects-nvidia-"))
        .or_else(|| base.strip_prefix("linux-signatures-nvidia-"))
        .or_else(|| base.strip_prefix("nvidia-firmware-"));
    let Some(rest) = rest else {
        return false;
    };
    has_dotted_version_segment(rest)
}

#[derive(Debug, Clone, Default)]
struct AptSimDetails {
    updates: Vec<PendingUpdate>,
    removed: Vec<String>,
    kept_back: Vec<String>,
    downgraded: Vec<String>,
    held_changed: Vec<String>,
    essential_removed: Vec<String>,
}

/// Parse one `Inst pkg [old] (new origin [arch]) [ordering…]` line.
fn parse_apt_inst_line(line: &str) -> Option<PendingUpdate> {
    let rest = line.strip_prefix("Inst ")?;
    let (name, rest) = rest.split_once(' ')?;
    let (from, rest) = match rest.strip_prefix('[') {
        Some(r) => {
            let (old, r) = r.split_once("] ")?;
            (Some(old.to_string()), r)
        }
        None => (None, rest),
    };
    let inner = rest.strip_prefix('(')?;
    let inner = &inner[..inner.find(')')?];
    let to = inner.split_whitespace().next()?.to_string();
    Some(PendingUpdate { name: name.to_string(), from, to })
}

fn parse_apt_remv_name(line: &str) -> Option<String> {
    let rest = line
        .strip_prefix("Remv ")
        .or_else(|| line.strip_prefix("Purg "))?;
    rest.split_whitespace().next().map(String::from)
}

fn parse_apt_sim_details(text: &str, rc: i32) -> Option<AptSimDetails> {
    if rc != 0 {
        return None;
    }
    let mut details = AptSimDetails::default();
    let mut summary = false;
    let mut cur_sect: Option<&str> = None;

    for raw in text.lines() {
        let line = raw.trim_end();
        if line.starts_with("E: ") {
            return None;
        }
        if let Some(sk) = cur_sect {
            if raw.starts_with("  ") && !raw.starts_with("   ") {
                for tok in line.split_whitespace() {
                    if tok.starts_with('(') {
                        continue;
                    }
                    let clean = tok.trim_end_matches('*').to_string();
                    if clean.is_empty() {
                        continue;
                    }
                    match sk {
                        "kept_back" => details.kept_back.push(clean),
                        "removed" => details.removed.push(clean),
                        "downgraded" => details.downgraded.push(clean),
                        "held_changed" => details.held_changed.push(clean),
                        "essential_removed" => details.essential_removed.push(clean),
                        _ => {}
                    }
                }
                continue;
            }
            cur_sect = None;
        }
        if (line.starts_with("The following") && line.ends_with(':')) || line.ends_with("packages:") {
            if line.contains("have been kept back") {
                cur_sect = Some("kept_back");
            } else if line.contains("will be REMOVED") {
                cur_sect = Some("removed");
            } else if line.contains("will be DOWNGRADED") {
                cur_sect = Some("downgraded");
            } else if line.contains("held packages will be changed") {
                cur_sect = Some("held_changed");
            } else if line.contains("essential packages will be removed") {
                cur_sect = Some("essential_removed");
            }
            continue;
        }
        if line.ends_with("not upgraded.") && line.contains(" upgraded, ") {
            summary = true;
        }
        if let Some(u) = parse_apt_inst_line(line) {
            if u.from.as_deref() != Some(u.to.as_str()) {
                details.updates.push(u);
            }
        } else if let Some(rm) = parse_apt_remv_name(line) {
            details.removed.push(rm);
        }
    }
    if !summary {
        return None;
    }
    for list in [
        &mut details.removed,
        &mut details.kept_back,
        &mut details.downgraded,
        &mut details.held_changed,
        &mut details.essential_removed,
    ] {
        list.sort();
        list.dedup();
    }
    Some(details)
}

/// Parse `apt-get -s upgrade --with-new-pkgs` output. `None` when APT failed (non-zero exit,
/// `E:` lines, or no summary line), so the caller can fall back instead of showing a wrong 0.
/// Upgrades and the NEW packages they pull in are counted (same as App Installer's badge);
/// reinstalls (`[v] (v …)`) are not updates and are skipped.
#[allow(dead_code)]
pub fn parse_apt_upgrade_sim(text: &str, rc: i32) -> Option<Vec<PendingUpdate>> {
    parse_apt_sim_details(text, rc).map(|d| d.updates)
}

fn can_safely_promote_nvidia_full_upgrade(upgrade: &AptSimDetails, full: &AptSimDetails) -> bool {
    if !upgrade
        .kept_back
        .iter()
        .any(|p| is_nvidia_driver_or_module_pkg(p))
    {
        return false;
    }
    if !full.downgraded.is_empty()
        || !full.held_changed.is_empty()
        || !full.essential_removed.is_empty()
    {
        return false;
    }
    if full
        .removed
        .iter()
        .any(|r| !is_safe_nvidia_replacement_removal(r))
    {
        return false;
    }
    let incoming: std::collections::HashSet<&str> = full
        .updates
        .iter()
        .map(|u| strip_arch(&u.name))
        .collect();
    let removes_lrm = full.removed.iter().any(|r| {
        let b = strip_arch(r);
        b.starts_with("linux-modules-nvidia-")
            || b.starts_with("linux-objects-nvidia-")
            || b.starts_with("linux-signatures-nvidia-")
    });
    if removes_lrm && !incoming.iter().any(|b| b.starts_with("linux-modules-nvidia-")) {
        return false;
    }
    let removes_fw = full
        .removed
        .iter()
        .any(|r| strip_arch(r).starts_with("nvidia-firmware-"));
    if removes_fw && !incoming.iter().any(|b| is_nvidia_driver_or_module_pkg(b)) {
        return false;
    }
    let unblocks_nvidia = upgrade
        .kept_back
        .iter()
        .filter(|p| is_nvidia_driver_or_module_pkg(p))
        .any(|p| incoming.contains(strip_arch(p)));
    unblocks_nvidia && full.updates.len() > upgrade.updates.len()
}

/// Resolve pending updates from `upgrade --with-new-pkgs`, safely promoting to `full-upgrade`
/// ONLY when NVIDIA kernel/driver packages are held back and every removal in `full-upgrade` is
/// a strictly allowlisted superseded versioned NVIDIA module/firmware package (1:1 parity with
/// `nfua-install-rs::aptplan::resolve_update_all_plan`).
/// Returns `(pending_updates, promoted_to_full_upgrade)`.
pub fn resolve_apt_pending_updates<FFull>(
    upgrade_text: &str,
    upgrade_rc: i32,
    run_full_upgrade: FFull,
) -> Option<(Vec<PendingUpdate>, bool)>
where
    FFull: FnOnce() -> Option<(String, i32)>,
{
    let upgrade = parse_apt_sim_details(upgrade_text, upgrade_rc)?;
    if upgrade
        .kept_back
        .iter()
        .any(|p| is_nvidia_driver_or_module_pkg(p))
    {
        if let Some((full_text, full_rc)) = run_full_upgrade() {
            if let Some(full) = parse_apt_sim_details(&full_text, full_rc) {
                if can_safely_promote_nvidia_full_upgrade(&upgrade, &full) {
                    return Some((full.updates, true));
                }
            }
        }
    }
    Some((upgrade.updates, false))
}

fn run_apt_sim(argv: &[&str], timeout: std::time::Duration) -> Option<(String, i32)> {
    use std::process::{Command, Stdio};
    let child = Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("LC_ALL", "C.UTF-8")
        .env("LANG", "C.UTF-8")
        .env("LANGUAGE", "C")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .spawn()
        .ok()?;
    let pid = child.id() as libc::pid_t;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push('\n');
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            Some((text, out.status.code().unwrap_or(1)))
        }
        Ok(Err(_)) => None,
        Err(_) => {
            // Our own child, by pid (never by name).
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            None
        }
    }
}

/// Run the read-only APT simulation (no root, no lock, killed after `timeout`).
fn pending_from_apt(timeout: std::time::Duration) -> Option<(Vec<PendingUpdate>, bool)> {
    let t0 = Instant::now();
    let (text, rc) = run_apt_sim(APT_UPGRADE_SIM_ARGV, timeout)?;
    resolve_apt_pending_updates(&text, rc, || {
        let rem = timeout.saturating_sub(t0.elapsed());
        if rem.is_zero() {
            return None;
        }
        run_apt_sim(APT_FULL_UPGRADE_SIM_ARGV, rem)
    })
}

/// `Packages` lists APT never picks a candidate from by default (NotAutomatic suites).
fn list_is_opt_in(file_name: &str) -> bool {
    file_name.contains("-backports_") || file_name.contains("-proposed_")
}

/// Pure-Rust fallback (synthetic roots, or no `apt-get`): installed packages vs. the newest
/// candidate in `<root>/var/lib/apt/lists/*_Packages`, honouring what APT honours:
/// held packages, `Phased-Update-Percentage` (< 100 = deferred), architecture (`name:arch`),
/// opt-in suites (backports / proposed) and real dpkg version ordering (`~`, epochs).
/// Returns `(installed count, pending updates sorted by name, newest list mtime)`.
pub fn pending_from_lists(root: &Path) -> (usize, Vec<PendingUpdate>, Option<u64>) {
    let installed = parse_dpkg_status(&root.join("var/lib/dpkg/status"));
    let native = installed
        .iter()
        .find(|p| p.name == "dpkg")
        .map(|p| p.arch.clone())
        .unwrap_or_else(|| "amd64".to_string());
    // key: "name\0arch" -> (version, held)
    let mut inst: HashMap<String, (&str, bool)> = HashMap::with_capacity(installed.len());
    for p in &installed {
        inst.insert(format!("{}\0{}", p.name, p.arch), (p.version.as_str(), p.held));
    }

    let mut pkg_files: Vec<PathBuf> = Vec::new();
    let mut newest_list_mtime: Option<u64> = None;
    if let Ok(rd) = fs::read_dir(root.join("var/lib/apt/lists")) {
        for ent in rd.flatten() {
            let p = ent.path();
            if let Ok(m) = ent.metadata().and_then(|m| m.modified()) {
                if let Ok(d) = m.duration_since(std::time::UNIX_EPOCH) {
                    newest_list_mtime = Some(newest_list_mtime.map_or(d.as_secs(), |prev| prev.max(d.as_secs())));
                }
            }
            let nm = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if nm.ends_with("_Packages") && !list_is_opt_in(nm) {
                pkg_files.push(p);
            }
        }
    }

    // Newest eligible candidate per installed key, merged from all scanner threads.
    let best = std::sync::Mutex::new(HashMap::<String, String>::new());
    let inst_ref = &inst;
    let best_ref = &best;
    let scan_slice = |slice: &[u8]| {
        let mut local: HashMap<String, String> = HashMap::new();
        let (mut pkg, mut ver, mut arch): (&[u8], &[u8], &[u8]) = (b"", b"", b"");
        let mut phased = false;
        let mut flush = |pkg: &[u8], ver: &[u8], arch: &[u8], phased: bool| {
            if pkg.is_empty() || ver.is_empty() || phased {
                return;
            }
            let (Ok(p), Ok(v), Ok(a)) = (
                std::str::from_utf8(pkg),
                std::str::from_utf8(ver),
                std::str::from_utf8(arch),
            ) else {
                return;
            };
            let key = format!("{}\0{}", p.trim(), a.trim());
            let Some(&(iv, held)) = inst_ref.get(&key) else { return };
            let v = v.trim();
            if held || !version_is_newer(v, iv) {
                return;
            }
            match local.get(&key) {
                Some(prev) if !version_is_newer(v, prev) => {}
                _ => {
                    local.insert(key, v.to_string());
                }
            }
        };
        for line in slice.split(|&b| b == b'\n') {
            if line.is_empty() {
                flush(pkg, ver, arch, phased);
                (pkg, ver, arch, phased) = (b"", b"", b"", false);
            } else if let Some(v) = line.strip_prefix(b"Package: ") {
                pkg = v;
            } else if let Some(v) = line.strip_prefix(b"Version: ") {
                ver = v;
            } else if let Some(v) = line.strip_prefix(b"Architecture: ") {
                arch = v;
            } else if let Some(v) = line.strip_prefix(b"Phased-Update-Percentage: ") {
                // APT defers these for most machines; never promise them as "waiting".
                phased = std::str::from_utf8(v)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .is_some_and(|pct| pct < 100);
            }
        }
        flush(pkg, ver, arch, phased);
        if !local.is_empty() {
            if let Ok(mut g) = best_ref.lock() {
                for (k, v) in local {
                    match g.get(&k) {
                        Some(prev) if !version_is_newer(&v, prev) => {}
                        _ => {
                            g.insert(k, v);
                        }
                    }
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

    let mut pending: Vec<PendingUpdate> = best
        .into_inner()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(key, to)| {
            let (name, arch) = key.split_once('\0')?;
            let from = inst.get(&key)?.0.to_string();
            // APT prints foreign-arch packages as `name:arch`.
            let name = if arch == native || arch == "all" {
                name.to_string()
            } else {
                format!("{name}:{arch}")
            };
            Some(PendingUpdate { name, from: Some(from), to })
        })
        .collect();
    pending.sort_by(|a, b| a.name.cmp(&b.name));
    (installed.len(), pending, newest_list_mtime)
}

/// Where the "updates waiting" number came from.
pub const UPDATE_SOURCE_APT: &str = "apt-get -s upgrade --with-new-pkgs";
pub const UPDATE_SOURCE_APT_FULL: &str = "apt-get -s full-upgrade (NVIDIA kernel-safe)";
pub const UPDATE_SOURCE_LISTS: &str = "package lists (fallback)";

/// Update & Security snapshot of the live system. The count comes from APT's own simulation
/// of `Install now` (the same as App Installer's Updates page), so the two can never disagree
/// and phased / held / kept-back / pinned packages are never shown as "ghost" updates.
pub fn load_update_status() -> UpdateSnapshot {
    load_update_status_at(Path::new("/"), true)
}

/// `root` = filesystem root to read (tests use synthetic roots); `use_apt` = ask APT itself
/// (only meaningful for the live root `/`).
pub fn load_update_status_at(root: &Path, use_apt: bool) -> UpdateSnapshot {
    let t0 = Instant::now();
    let (installed_packages, fallback, newest_list_mtime) = pending_from_lists(root);
    let scan_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
    let apt = if use_apt && root == Path::new("/") {
        pending_from_apt(std::time::Duration::from_secs(30))
    } else {
        None
    };
    let (pending, update_source) = match apt {
        Some((p, true)) => (p, UPDATE_SOURCE_APT_FULL),
        Some((p, false)) => (p, UPDATE_SOURCE_APT),
        None => (fallback, UPDATE_SOURCE_LISTS),
    };
    let mut pending_sample: Vec<String> = pending.iter().map(PendingUpdate::sample_line).collect();
    pending_sample.sort();
    let pending_updates = pending_sample.len();
    pending_sample.truncate(8);

    let mut history = Vec::new();
    if let Ok(log_txt) = fs::read_to_string(root.join("var/log/apt/history.log")) {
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

    let os_channel = fs::read_to_string(root.join("etc/os-release"))
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                l.strip_prefix("PRETTY_NAME=")
                    .map(|v| v.trim_matches('"').to_string())
            })
        })
        .unwrap_or_else(|| "Ubuntu Linux".into());

    let firewall_status = probe_firewall_status(root);

    let apt_periodic_summary = fs::read_to_string(root.join("etc/apt/apt.conf.d/99-no-auto-updates"))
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

    let release_upgrade_prompt = fs::read_to_string(root.join("etc/update-manager/release-upgrades"))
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
        installed_packages,
        pending_updates,
        pending_sample,
        update_source: update_source.to_string(),
        history,
        nfua_channel: "NFUA OS".into(),
        os_channel,
        firewall_status,
        parse_ms,
        scan_ms,
        last_checked,
        apt_periodic_summary,
        release_upgrade_prompt,
    }
}

fn parse_firewall1_status_active(gdbus_out: &str) -> Option<bool> {
    let trimmed = gdbus_out.trim();
    let (inner, quote_char) = if let Some(s) = trimmed.strip_prefix("('").and_then(|s| s.strip_suffix("',)")) {
        (s, Some('\''))
    } else if let Some(s) = trimmed.strip_prefix("(\"").and_then(|s| s.strip_suffix("\",)")) {
        (s, Some('"'))
    } else {
        (trimmed, None)
    };
    let json_text = if let Some(q) = quote_char {
        let mut unescaped = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some(next) if next == q || next == '\\' => unescaped.push(next),
                    Some(other) => {
                        unescaped.push('\\');
                        unescaped.push(other);
                    }
                    None => unescaped.push('\\'),
                }
            } else {
                unescaped.push(c);
            }
        }
        unescaped
    } else {
        inner.to_string()
    };
    let v: Value = serde_json::from_str(&json_text).ok()?;
    let st = v.get("status").and_then(Value::as_str)?;
    if st.eq_ignore_ascii_case("active") {
        Some(true)
    } else if st.eq_ignore_ascii_case("inactive") {
        Some(false)
    } else {
        None
    }
}

fn read_nfua_firewall_config_enabled(root: &Path) -> Option<bool> {
    let text = fs::read_to_string(root.join("etc/nfua-firewall/config.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get("enabled").and_then(Value::as_bool)
}

fn read_ufw_conf_enabled(root: &Path) -> Option<bool> {
    let text = fs::read_to_string(root.join("etc/ufw/ufw.conf")).ok()?;
    Some(text.lines().any(|l| l.trim() == "ENABLED=yes"))
}

fn resolve_firewall_status(
    root: &Path,
    live_firewall1: Option<bool>,
    service_active: Option<bool>,
) -> String {
    if let Some(active) = live_firewall1 {
        return if active {
            "Firewall active (nftables)".into()
        } else {
            "Firewall off (manual user control)".into()
        };
    }
    if let Some(nfua_enabled) = read_nfua_firewall_config_enabled(root) {
        if !nfua_enabled {
            return "Firewall off (manual user control)".into();
        }
        return match service_active {
            Some(true) => "Firewall active (nftables)".into(),
            Some(false) => "Firewall inactive (nftables configured, service not running)".into(),
            None => "Firewall status unverified (nftables configured)".into(),
        };
    }
    if !read_ufw_conf_enabled(root).unwrap_or(false) {
        return "Firewall off (manual user control)".into();
    }
    match service_active {
        Some(true) => "Firewall active (UFW)".into(),
        Some(false) => "Firewall inactive (UFW configured, service not running)".into(),
        None => "Firewall status unverified (UFW configured)".into(),
    }
}

fn probe_systemd_active(unit: &str) -> Option<bool> {
    let bin = if Path::new("/usr/bin/systemctl").is_file() {
        "/usr/bin/systemctl"
    } else {
        "systemctl"
    };
    let out = std::process::Command::new(bin)
        .args(["is-active", unit])
        .env("LC_ALL", "C.UTF-8")
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s == "active" {
        Some(true)
    } else if !s.is_empty() {
        Some(false)
    } else {
        None
    }
}

fn probe_firewall_status(root: &Path) -> String {
    let live_host = !cfg!(test) && root == Path::new("/");
    let mut live_fw1 = None;
    let mut svc_active = None;
    if live_host {
        let gdbus_bin = if Path::new("/usr/bin/gdbus").is_file() {
            "/usr/bin/gdbus"
        } else {
            "gdbus"
        };
        if let Ok(out) = std::process::Command::new(gdbus_bin)
            .args([
                "call",
                "--system",
                "--timeout",
                "2",
                "--dest",
                "io.github.nfuaos.Firewall1",
                "--object-path",
                "/io/github/nfuaos/Firewall1",
                "--method",
                "io.github.nfuaos.Firewall1.GetState",
            ])
            .env("LC_ALL", "C.UTF-8")
            .output()
        {
            if out.status.success() {
                live_fw1 = parse_firewall1_status_active(&String::from_utf8_lossy(&out.stdout));
            }
        }
        if live_fw1.is_none() {
            if read_nfua_firewall_config_enabled(root).is_some() {
                svc_active = probe_systemd_active("nfua-firewall.service");
            } else {
                match probe_systemd_active("nfua-firewall.service") {
                    Some(true) => svc_active = Some(true),
                    _ => svc_active = probe_systemd_active("ufw.service"),
                }
            }
        }
    }
    resolve_firewall_status(root, live_fw1, svc_active)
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
        "NFUA OS 26.04 Beta 3.4".into()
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
    [4.0_f64, 8.0, 12.0, 16.0, 24.0, 32.0, 48.0, 64.0, 96.0, 128.0, 192.0, 256.0]
        .iter()
        .find(|&&std_gb| usable_gb <= std_gb && usable_gb >= std_gb * 0.85)
        .copied()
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
        // The pure list scanner on the real root (no apt-get subprocess) stays fast.
        let t0 = Instant::now();
        let _ = pending_from_lists(Path::new("/"));
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(ms < 500.0, "fallback scan {ms:.1} ms too slow");
    }

    /// The same real APT 3 output App Installer's tests parse (one fixture, two parsers).
    const APT_SIM_UPGRADE_FIXTURE: &str =
        include_str!("../../nfua-install-rs/testdata/apt_sim_upgrade.txt");

    #[test]
    fn apt_sim_counts_exactly_what_apt_installs() {
        let p = parse_apt_upgrade_sim(APT_SIM_UPGRADE_FIXTURE, 0).expect("valid simulation");
        let names: Vec<&str> = p.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "eject",
                "fdisk",
                "libblkid1",
                "libblkid1:i386",
                "linux-image-7.0.0-44-generic",
                "linux-image-generic",
                "linux-headers-7.0.0-44"
            ]
        );
        // = "5 upgraded, 2 newly installed" = App Installer's updates_waiting() for this text.
        assert_eq!(p.len(), 7);
        assert_eq!(p[2].from.as_deref(), Some("2.41.3-3ubuntu2.2"));
        assert_eq!(p[2].to, "2.41.3-3ubuntu2.4");
        assert_eq!(p[4].from, None);
        assert_eq!(p[4].to, "7.0.0-44.44");
        assert_eq!(p[4].sample_line(), "linux-image-7.0.0-44-generic   (new) 7.0.0-44.44");
        // Phased / kept-back names from the fixture never show up.
        for ghost in ["libdrm2", "libdrm2:i386", "libgbm1", "libnvidia-gl-595", "linux-modules-nvidia-595-open-generic"] {
            assert!(!names.contains(&ghost), "{ghost} is not installable now");
        }
    }

    #[test]
    fn apt_sim_zero_updates_with_only_phased_and_held() {
        let out = "Reading package lists...\nBuilding dependency tree...\nReading state information...\n\
                   Calculating upgrade...\nThe following packages have been kept back:\n  heldpkg\n\
                   The following upgrades have been deferred due to phasing:\n  libdrm2 libgbm1 mesa-libgallium\n\
                   0 upgraded, 0 newly installed, 0 to remove and 4 not upgraded.\n";
        assert_eq!(parse_apt_upgrade_sim(out, 0), Some(vec![]));
    }

    #[test]
    fn apt_sim_failures_fall_back_instead_of_reporting_zero() {
        assert_eq!(parse_apt_upgrade_sim("E: Could not open lock file\n", 100), None);
        assert_eq!(parse_apt_upgrade_sim("E: The package cache file is corrupted\n", 0), None);
        assert_eq!(parse_apt_upgrade_sim("Reading package lists...\n", 0), None, "no summary line");
        // A reinstall line (same version) is not an update.
        let re = "Inst foo [1.0] (1.0 Ubuntu:26.04/resolute [amd64])\n0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.\n";
        assert_eq!(parse_apt_upgrade_sim(re, 0), Some(vec![]));
    }

    #[test]
    fn dpkg_version_order_matches_dpkg() {
        use std::cmp::Ordering::*;
        let c = dpkg_compare_versions;
        assert_eq!(c("26.04~beta3.6", "26.04"), Less, "tilde sorts before the end");
        assert_eq!(c("26.04", "26.04~beta3.6"), Greater);
        assert_eq!(c("1.0~rc1", "1.0~rc2"), Less);
        assert_eq!(c("1:1.0", "2.0"), Greater, "epoch wins");
        assert_eq!(c("2.0", "1:1.0"), Less);
        assert_eq!(c("1.0-1", "1.0-1ubuntu1"), Less);
        assert_eq!(c("1.0-1ubuntu1.1", "1.0-1ubuntu1"), Greater);
        assert_eq!(c("1.0a", "1.0+"), Less, "letters before non-letters");
        assert_eq!(c("001.02", "1.2"), Equal);
        assert_eq!(c("2.41.3-3ubuntu2.4", "2.41.3-3ubuntu2.2"), Greater);
        assert_eq!(c("7.0.0-44.44", "7.0.0-43.43"), Greater);
        assert!(!version_is_newer("3.6~beta1", "3.6"));
        assert!(version_is_newer("3.6", "3.6~beta1"));
    }

    /// A throw-away synthetic root (`var/lib/dpkg/status` + `var/lib/apt/lists/*_Packages`).
    fn synthetic_root(tag: &str, status: &str, lists: &[(&str, &str)]) -> PathBuf {
        let root = env::temp_dir().join(format!("nfua-settings-ghost-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("var/lib/dpkg")).unwrap();
        fs::create_dir_all(root.join("var/lib/apt/lists")).unwrap();
        fs::write(root.join("var/lib/dpkg/status"), status).unwrap();
        for (name, body) in lists {
            fs::write(root.join("var/lib/apt/lists").join(name), body).unwrap();
        }
        root
    }

    const STATUS: &str = "\
Package: dpkg\nStatus: install ok installed\nArchitecture: amd64\nVersion: 1.22.0\n\n\
Package: realup\nStatus: install ok installed\nArchitecture: amd64\nVersion: 1.0-1\n\n\
Package: heldpkg\nStatus: hold ok installed\nArchitecture: amd64\nVersion: 1.0\n\n\
Package: phasedpkg\nStatus: install ok installed\nArchitecture: amd64\nVersion: 2.0\n\n\
Package: nfua-release\nStatus: install ok installed\nArchitecture: all\nVersion: 26.04\n\n\
Package: libmulti\nStatus: install ok installed\nArchitecture: amd64\nVersion: 3.0\n\n\
Package: libmulti\nStatus: install ok installed\nArchitecture: i386\nVersion: 3.0\n\n\
Package: amd64only\nStatus: install ok installed\nArchitecture: amd64\nVersion: 1.0\n\n\
Package: bpkg\nStatus: install ok installed\nArchitecture: amd64\nVersion: 1.0\n\n\
Package: gone\nStatus: deinstall ok config-files\nArchitecture: amd64\nVersion: 1.0\n\n\
Package: halfway\nStatus: install reinstreq half-installed\nArchitecture: amd64\nVersion: 1.0\n\n\
Package: epochpkg\nStatus: install ok installed\nArchitecture: amd64\nVersion: 1:1.0\n";

    const UPDATES_AMD64: &str = "\
Package: realup\nArchitecture: amd64\nVersion: 1.0-2\n\n\
Package: heldpkg\nArchitecture: amd64\nVersion: 9.0\n\n\
Package: phasedpkg\nArchitecture: amd64\nVersion: 2.1\nPhased-Update-Percentage: 10\n\n\
Package: nfua-release\nArchitecture: all\nVersion: 26.04~beta3.6\n\n\
Package: libmulti\nArchitecture: amd64\nVersion: 3.0\n\n\
Package: gone\nArchitecture: amd64\nVersion: 2.0\n\n\
Package: halfway\nArchitecture: amd64\nVersion: 2.0\n\n\
Package: epochpkg\nArchitecture: amd64\nVersion: 5.0\n";

    const UPDATES_I386: &str = "\
Package: libmulti\nArchitecture: i386\nVersion: 3.1\n\n\
Package: amd64only\nArchitecture: i386\nVersion: 9.0\n";

    const BACKPORTS: &str = "Package: bpkg\nArchitecture: amd64\nVersion: 2.0\n";

    #[test]
    fn fallback_parser_has_no_ghosts() {
        let root = synthetic_root(
            "fallback",
            STATUS,
            &[
                ("x_dists_resolute-updates_main_binary-amd64_Packages", UPDATES_AMD64),
                ("x_dists_resolute-updates_main_binary-i386_Packages", UPDATES_I386),
                ("x_dists_resolute-backports_main_binary-amd64_Packages", BACKPORTS),
            ],
        );
        let (installed, pending, mtime) = pending_from_lists(&root);
        let names: Vec<&str> = pending.iter().map(|u| u.name.as_str()).collect();
        // Only the real update and the foreign-arch multi-arch update remain:
        // held, phased, `~` pre-release, same version, config-files, half-installed,
        // wrong arch, backports and an epoch-lower version are all excluded.
        assert_eq!(names, ["libmulti:i386", "realup"], "{pending:?}");
        assert_eq!(pending[1].from.as_deref(), Some("1.0-1"));
        assert_eq!(pending[1].to, "1.0-2");
        assert_eq!(installed, 10, "config-files / half-installed are not installed");
        assert!(mtime.is_some());

        let snap = load_update_status_at(&root, true); // use_apt ignored off the live root
        assert_eq!(snap.update_source, UPDATE_SOURCE_LISTS);
        assert_eq!(snap.pending_updates, 2);
        assert_eq!(snap.pending_sample, ["libmulti:i386   3.0 -> 3.1", "realup   1.0-1 -> 1.0-2"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fallback_picks_newest_candidate_and_full_phase_counts() {
        let root = synthetic_root(
            "newest",
            "Package: dpkg\nStatus: install ok installed\nArchitecture: amd64\nVersion: 1\n\n\
             Package: a\nStatus: install ok installed\nArchitecture: amd64\nVersion: 1.0\n\n\
             Package: b\nStatus: install ok installed\nArchitecture: amd64\nVersion: 1.0\n",
            &[
                ("r_main_binary-amd64_Packages", "Package: a\nArchitecture: amd64\nVersion: 1.1\n\n"),
                ("s_main_binary-amd64_Packages", "Package: a\nArchitecture: amd64\nVersion: 1.2\nPhased-Update-Percentage: 30\n\n\
                  Package: a\nArchitecture: amd64\nVersion: 1.0.5\n\n\
                  Package: b\nArchitecture: amd64\nVersion: 1.5\nPhased-Update-Percentage: 100\n"),
            ],
        );
        let (_, pending, _) = pending_from_lists(&root);
        assert_eq!(
            pending,
            vec![
                PendingUpdate { name: "a".into(), from: Some("1.0".into()), to: "1.1".into() },
                PendingUpdate { name: "b".into(), from: Some("1.0".into()), to: "1.5".into() },
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_root_is_up_to_date() {
        let root = synthetic_root("empty", "", &[]);
        let snap = load_update_status_at(&root, false);
        assert_eq!(snap.pending_updates, 0);
        assert_eq!(snap.installed_packages, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dpkg_status_held_and_installed_words() {
        assert!(dpkg_status_installed(b"install ok installed"));
        assert!(dpkg_status_installed(b"hold ok installed"));
        assert!(!dpkg_status_installed(b"install reinstreq half-installed"));
        assert!(!dpkg_status_installed(b"deinstall ok config-files"));
        assert!(dpkg_status_held(b"hold ok installed"));
        assert!(!dpkg_status_held(b"install ok installed"));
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
        let nfua_rel = "PRETTY_NAME=\"NFUA OS 26.04 Beta 3.2\"\nNAME=\"NFUA OS\"\nVERSION_ID=\"26.04\"\n";
        let (pretty, ed, base) = parse_os_release_edition_and_base(nfua_rel);
        assert_eq!(pretty, "NFUA OS 26.04 Beta 3.2");
        assert_eq!(ed, "NFUA OS 26.04 Beta 3.2");
        assert_eq!(base, "Ubuntu 26.04 LTS");

        // Ubuntu/Kubuntu host: falls back to "NFUA OS 26.04 Beta 3.4" for edition and keeps Ubuntu base
        let ubuntu_rel = "PRETTY_NAME=\"Ubuntu 26.04.1 LTS\"\nNAME=\"Ubuntu\"\nVERSION_ID=\"26.04\"\n";
        let (pretty2, ed2, base2) = parse_os_release_edition_and_base(ubuntu_rel);
        assert_eq!(pretty2, "Ubuntu 26.04.1 LTS");
        assert_eq!(ed2, "NFUA OS 26.04 Beta 3.4");
        assert_eq!(base2, "Ubuntu 26.04.1 LTS");
    }

    #[test]
    fn firewall_status_requires_live_verification_not_config_alone() {
        let root = synthetic_root("fw-live", "", &[]);
        fs::create_dir_all(root.join("etc/ufw")).unwrap();
        fs::write(root.join("etc/ufw/ufw.conf"), "ENABLED=yes\n").unwrap();
        // Live Firewall1 overrides config when firewall is actually inactive.
        assert_eq!(
            resolve_firewall_status(&root, Some(false), None),
            "Firewall off (manual user control)"
        );
        assert_eq!(
            resolve_firewall_status(&root, Some(true), None),
            "Firewall active (nftables)"
        );
        // Without Firewall1, ufw.conf ENABLED=yes alone is NOT reported as active.
        assert_ne!(
            resolve_firewall_status(&root, None, Some(false)),
            "Firewall active (UFW)"
        );
        assert_ne!(
            resolve_firewall_status(&root, None, None),
            "Firewall active (UFW)"
        );
        assert_eq!(
            resolve_firewall_status(&root, None, Some(true)),
            "Firewall active (UFW)"
        );
        // Native /etc/nfua-firewall/config.json takes precedence over /etc/ufw/ufw.conf.
        fs::create_dir_all(root.join("etc/nfua-firewall")).unwrap();
        fs::write(
            root.join("etc/nfua-firewall/config.json"),
            r#"{"enabled": false, "loglevel": "low"}"#,
        )
        .unwrap();
        assert_eq!(
            resolve_firewall_status(&root, None, Some(true)),
            "Firewall off (manual user control)"
        );
        fs::write(
            root.join("etc/nfua-firewall/config.json"),
            r#"{"enabled": true, "loglevel": "low"}"#,
        )
        .unwrap();
        assert_eq!(
            resolve_firewall_status(&root, None, Some(true)),
            "Firewall active (nftables)"
        );
        assert_eq!(
            resolve_firewall_status(&root, None, Some(false)),
            "Firewall inactive (nftables configured, service not running)"
        );
        assert_eq!(
            resolve_firewall_status(&root, None, None),
            "Firewall status unverified (nftables configured)"
        );
        assert_eq!(
            parse_firewall1_status_active("('{\"enabled\":true,\"status\":\"inactive\"}',)"),
            Some(false)
        );
        assert_eq!(
            parse_firewall1_status_active("('{\"enabled\":true,\"status\":\"active\"}',)"),
            Some(true)
        );
        assert_eq!(
            parse_firewall1_status_active(
                r#"('{"builtin":[{"raw":"iif \\"lo\\" accept"}],"status":"active"}',)"#
            ),
            Some(true)
        );
        assert_eq!(
            parse_firewall1_status_active(r#"{"builtin":[{"raw":"iif \"lo\" accept"}],"status":"active"}"#),
            Some(true)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nvidia_kernel_upgrade_safely_promotes_and_matches_full_count() {
        let upgrade_out = "\
Reading package lists...
Building dependency tree...
Reading state information...
Calculating upgrade...
The following NEW packages will be installed:
  linux-image-7.0.0-48-generic linux-modules-7.0.0-48-generic
The following packages have been kept back:
  libnvidia-gl-595 libnvidia-gl-595:i386 linux-modules-nvidia-595-open-generic
  nvidia-driver-595-open nvidia-kernel-common-595
The following packages will be upgraded:
  linux-image-generic
1 upgraded, 2 newly installed, 0 to remove and 5 not upgraded.
Inst linux-modules-7.0.0-48-generic (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64])
Inst linux-image-7.0.0-48-generic (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64])
Inst linux-image-generic [7.0.0-43.43] (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64]) []
";
        let full_out = "\
Reading package lists...
Building dependency tree...
Reading state information...
Calculating upgrade...
The following packages will be REMOVED:
  linux-modules-nvidia-595-open-7.0.0-43-generic
The following NEW packages will be installed:
  linux-image-7.0.0-48-generic linux-modules-7.0.0-48-generic
  linux-modules-nvidia-595-open-7.0.0-48-generic nvidia-firmware-595-595.112.07
The following packages will be upgraded:
  libnvidia-gl-595 libnvidia-gl-595:i386 linux-image-generic
  linux-modules-nvidia-595-open-generic nvidia-driver-595-open nvidia-kernel-common-595
6 upgraded, 4 newly installed, 1 to remove and 0 not upgraded.
Remv linux-modules-nvidia-595-open-7.0.0-43-generic [7.0.0-43.43]
Inst linux-modules-7.0.0-48-generic (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64])
Inst linux-image-7.0.0-48-generic (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64])
Inst linux-image-generic [7.0.0-43.43] (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64]) []
Inst nvidia-firmware-595-595.112.07 (595.112.07-0ubuntu0.26.04.1 Ubuntu:26.04/resolute-updates [amd64])
Inst linux-modules-nvidia-595-open-7.0.0-48-generic (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64])
Inst linux-modules-nvidia-595-open-generic [7.0.0-43.43] (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64]) []
Inst nvidia-kernel-common-595 [595.99.02-0ubuntu0.26.04.1] (595.112.07-0ubuntu0.26.04.1 Ubuntu:26.04/resolute-updates [amd64])
Inst libnvidia-gl-595 [595.99.02-0ubuntu0.26.04.1] (595.112.07-0ubuntu0.26.04.1 Ubuntu:26.04/resolute-updates [amd64])
Inst libnvidia-gl-595:i386 [595.99.02-0ubuntu0.26.04.1] (595.112.07-0ubuntu0.26.04.1 Ubuntu:26.04/resolute-updates [i386])
Inst nvidia-driver-595-open [595.99.02-0ubuntu0.26.04.1] (595.112.07-0ubuntu0.26.04.1 Ubuntu:26.04/resolute-updates [amd64])
";
        let (pending, promoted) = resolve_apt_pending_updates(upgrade_out, 0, || {
            Some((full_out.to_string(), 0))
        })
        .expect("resolved");
        assert!(promoted, "safe NVIDIA kernel module replacement must promote");
        assert_eq!(pending.len(), 10, "6 upgraded + 4 new including NVIDIA driver+modules");
        assert!(pending
            .iter()
            .any(|u| u.name == "linux-modules-nvidia-595-open-7.0.0-48-generic"));
        assert!(pending
            .iter()
            .any(|u| u.name == "nvidia-driver-595-open"));
    }

    #[test]
    fn unsafe_full_upgrade_removing_desktop_or_user_app_is_strictly_blocked() {
        let upgrade_out = "\
The following NEW packages will be installed:
  linux-image-7.0.0-48-generic
The following packages have been kept back:
  linux-modules-nvidia-595-open-generic nvidia-driver-595-open
The following packages will be upgraded:
  linux-image-generic
1 upgraded, 1 newly installed, 0 to remove and 2 not upgraded.
Inst linux-image-7.0.0-48-generic (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64])
Inst linux-image-generic [7.0.0-43.43] (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64])
";
        for bad_pkg in ["xfwm4", "firefox", "nfua-desktop", "linux-modules-nvidia-595-open-generic"] {
            let full_out = format!(
                "\
The following packages will be REMOVED:
  linux-modules-nvidia-595-open-7.0.0-43-generic {bad_pkg}
The following NEW packages will be installed:
  linux-image-7.0.0-48-generic linux-modules-nvidia-595-open-7.0.0-48-generic
The following packages will be upgraded:
  linux-image-generic linux-modules-nvidia-595-open-generic nvidia-driver-595-open
3 upgraded, 2 newly installed, 2 to remove and 0 not upgraded.
Remv linux-modules-nvidia-595-open-7.0.0-43-generic [7.0.0-43.43]
Remv {bad_pkg} [1.0]
Inst linux-image-7.0.0-48-generic (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64])
Inst linux-image-generic [7.0.0-43.43] (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64])
Inst linux-modules-nvidia-595-open-7.0.0-48-generic (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64])
Inst linux-modules-nvidia-595-open-generic [7.0.0-43.43] (7.0.0-48.48 Ubuntu:26.04/resolute-updates [amd64])
Inst nvidia-driver-595-open [595.99.02] (595.112.07 Ubuntu:26.04/resolute-updates [amd64])
"
            );
            let (pending, promoted) = resolve_apt_pending_updates(upgrade_out, 0, || {
                Some((full_out.clone(), 0))
            })
            .expect("safe fallback");
            assert!(!promoted, "removing {bad_pkg} MUST block auto-promotion");
            assert_eq!(pending.len(), 2, "must stay at safe upgrade --with-new-pkgs count");
        }
    }

    #[test]
    fn normal_upgrade_without_held_nvidia_never_probes_full_upgrade() {
        let normal_out = "\
The following packages will be upgraded:
  eject fdisk
2 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst eject [2.41.3-3ubuntu2.2] (2.41.3-3ubuntu2.4 Ubuntu:26.04/resolute-updates [amd64])
Inst fdisk [2.41.3-3ubuntu2.2] (2.41.3-3ubuntu2.4 Ubuntu:26.04/resolute-updates [amd64])
";
        let mut probed = false;
        let (pending, promoted) = resolve_apt_pending_updates(normal_out, 0, || {
            probed = true;
            None
        })
        .expect("valid");
        assert!(!probed, "normal upgrades must never run full-upgrade probe");
        assert!(!promoted);
        assert_eq!(pending.len(), 2);
    }
}
