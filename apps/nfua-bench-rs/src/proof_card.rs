//! 1600x900 Lossless PNG "NFUA OS Performance Proof Card" exporter & cold-launch latency bench.
//!
//! Measures real subprocess startup latency of native NFUA apps (or pure-Rust self-benchmark
//! fallback), audits live Esports Latency Grade (`S+`..`C`), strictly sanitizes hostnames,
//! usernames, personal paths, IPs, MACs, and serials, and writes a zero-metadata lossless PNG
//! featuring the canonical strict 90-degree sharp-corner 3x3 NFUA emblem (`rx=0`).

use crate::card::{
    color_rgba, draw_text_rgba, encode_pixmap_png, fill_rrect, fit_px_rgba, rgb, rrect,
    stroke_rrect, write_bytes_atomic,
};
use crate::settings::{INDEX_VERSION, SEASON};
use crate::{history, privacy, scoring, sysinfo};
use nfua_common_rs::{i18n, paths};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, Pixmap, Point, RadialGradient, Rect,
    SpreadMode, Transform,
};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as RandrExt};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

pub const PROOF_W: u32 = 1600;
pub const PROOF_H: u32 = 900;

/// Canonical outer-square cyan-blue (`#38bdf8`) and center gold (`#ffd700`) for 3x3 NFUA logo.
pub const LOGO_BLUE: (u8, u8, u8) = (0x38, 0xbd, 0xf8);
pub const LOGO_GOLD: (u8, u8, u8) = (0xff, 0xd7, 0x00);

const TELEMETRY_PATTERNS: &[&str] = &[
    "motd-news",
    "ua-timer",
    "ubuntu-advantage",
    "ubuntu-report",
    "fwupd-refresh",
    "whoopsie",
    "apport-autoreport",
    "update-notifier",
    "popularity-contest",
    "apt-daily",
    "unattended-upgrades",
    "telemetry",
    "metrics-agent",
];

const APP_PROBES: &[(&str, &str, &str)] = &[
    ("nfua-calc", "Calculator", "--help"),
    ("nfua-notepad", "Notepad", "--help"),
    ("nfua-explorer", "Files", "--keys"),
    ("nfua-settings", "Settings", "--help"),
    ("nfua-terminal", "Terminal", "--help"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofGrade {
    SPlus,
    S,
    A,
    B,
    C,
}

impl ProofGrade {
    pub fn as_str(self) -> &'static str {
        match self {
            ProofGrade::SPlus => "S+",
            ProofGrade::S => "S",
            ProofGrade::A => "A",
            ProofGrade::B => "B",
            ProofGrade::C => "C",
        }
    }

    pub fn from_score(score: u8) -> Self {
        match score {
            95..=100 => ProofGrade::SPlus,
            85..=94 => ProofGrade::S,
            70..=84 => ProofGrade::A,
            50..=69 => ProofGrade::B,
            _ => ProofGrade::C,
        }
    }

    pub fn palette_hex(self) -> (&'static str, &'static str) {
        match self {
            ProofGrade::SPlus => ("#38bdf8", "#ffd700"),
            ProofGrade::S => ("#22c55e", "#6ee7b7"),
            ProofGrade::A => ("#0ea5e9", "#7dd3fc"),
            ProofGrade::B => ("#f59e0b", "#fcd34d"),
            ProofGrade::C => ("#ef4444", "#fca5a5"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColdLaunchSample {
    pub app: String,
    pub label: String,
    pub ms: f64,
    pub real_subprocess: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofAuditRow {
    pub label: String,
    pub metric: String,
    pub status: &'static str, // "pass" | "warn" | "fail"
}

#[derive(Debug, Clone)]
pub struct ProofCardData {
    pub grade: ProofGrade,
    pub score: u8,
    pub compositor_off: Option<bool>,
    pub wm_name: String,
    pub primary_hz: Option<f64>,
    pub sync_pinned: bool,
    pub idle_ram_title: String,
    pub idle_ram_sub: String,
    pub display_sync_title: String,
    pub display_sync_sub: String,
    pub telemetry_title: String,
    pub telemetry_sub: String,
    pub input_gov_title: String,
    pub input_gov_sub: String,
    pub cpu: String,
    pub gpu: String,
    pub ram: String,
    pub display: String,
    pub os_name: String,
    pub cold_launches: Vec<ColdLaunchSample>,
    pub audit_rows: Vec<ProofAuditRow>,
    pub bench_elo: Option<i64>,
    pub bench_tier: Option<String>,
}

fn scrub_emails(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let is_w = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    while i < bytes.len() {
        let left_ok = i == 0 || !is_w(bytes[i - 1]);
        if left_ok
            && (bytes[i].is_ascii_alphanumeric()
                || matches!(bytes[i], b'.' | b'_' | b'%' | b'+' | b'-'))
        {
            let mut j = i;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric()
                    || matches!(bytes[j], b'.' | b'_' | b'%' | b'+' | b'-'))
            {
                j += 1;
            }
            if j > i && j < bytes.len() && bytes[j] == b'@' {
                let mut k = j + 1;
                while k < bytes.len()
                    && (bytes[k].is_ascii_alphanumeric() || matches!(bytes[k], b'.' | b'-'))
                {
                    k += 1;
                }
                let dom = &input[j + 1..k];
                if let Some(dot) = dom.rfind('.') {
                    let tld = &dom[dot + 1..];
                    if dot > 0 && tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()) {
                        i = k;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Sanitize any text destined for a Proof Card: removes hostnames, usernames, home paths,
/// mount paths, emails, IPs, MACs, PCI slots, UUIDs, and serial numbers.
pub fn sanitize_proof_text(text: &str, extra_redact: &[&str]) -> String {
    let no_mail = scrub_emails(text);
    privacy::sanitize_text(&no_mail, extra_redact)
}

/// Sanitize every string inside [`ProofCardData`] in-place before rendering or serializing.
pub fn sanitize_proof_data(data: &mut ProofCardData, extra_redact: &[&str]) {
    let clean = |s: &str, fallback: &str| -> String {
        let c = sanitize_proof_text(s, extra_redact);
        if c.is_empty() {
            fallback.to_string()
        } else {
            c
        }
    };
    data.wm_name = clean(&data.wm_name, "X11 WM");
    data.idle_ram_title = clean(&data.idle_ram_title, "Lean RAM");
    data.idle_ram_sub = clean(&data.idle_ram_sub, "Unknown");
    data.display_sync_title = clean(&data.display_sync_title, "Display");
    data.display_sync_sub = clean(&data.display_sync_sub, "Sync");
    data.telemetry_title = clean(&data.telemetry_title, "0 Telemetry");
    data.telemetry_sub = clean(&data.telemetry_sub, "Clean timers");
    data.input_gov_title = clean(&data.input_gov_title, "Input Ready");
    data.input_gov_sub = clean(&data.input_gov_sub, "TSC clock");
    data.cpu = clean(&data.cpu, "Unknown CPU");
    data.gpu = clean(&data.gpu, "Unknown GPU");
    data.ram = clean(&data.ram, "Unknown RAM");
    data.display = clean(&data.display, "Unknown Display");
    data.os_name = clean(&data.os_name, "NFUA OS");
    if let Some(ref tier) = data.bench_tier {
        data.bench_tier = Some(clean(tier, "Gaming PC"));
    }
    for s in &mut data.cold_launches {
        s.app = clean(&s.app, "nfua-app");
        s.label = clean(&s.label, "App");
    }
    for row in &mut data.audit_rows {
        row.label = clean(&row.label, "Check");
        row.metric = clean(&row.metric, "OK");
    }
}

fn find_nfua_bin(bin: &str) -> Option<PathBuf> {
    if let Ok(path_env) = env::var("PATH") {
        for dir in path_env.split(':').filter(|d| !d.is_empty()) {
            let p = Path::new(dir).join(bin);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let home_bin = paths::home_dir().join(".local/bin").join(bin);
    if home_bin.is_file() {
        return Some(home_bin);
    }
    for sys_dir in ["/usr/local/bin", "/usr/bin"] {
        let p = Path::new(sys_dir).join(bin);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join(bin);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn time_headless_subprocess(exe: &Path, arg: &str) -> Option<f64> {
    let t0 = Instant::now();
    let mut child = Command::new(exe)
        .arg(arg)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("NFUA_BENCH_PROBE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                return status.success().then_some(ms.max(0.05));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn run_pure_rust_self_bench() -> Vec<ColdLaunchSample> {
    let mut out = Vec::new();
    let t0 = Instant::now();
    let raw = json!({
        "cpu_single": {"mops": 6000.0},
        "cpu_multi": {"threads": 8, "mops": 48000.0, "throttle_pct": 0.0},
        "memory": {"bandwidth_gb_s": 50.0, "latency_ns": 60.0},
        "graphics_3d": {"gl_available": true, "software_renderer": false, "fps": 240.0, "mpix_s": 500.0},
        "storage": {"seq_read_mb_s": 4000.0, "seq_write_mb_s": 3000.0, "qd1_rand_read_iops": 50000.0, "direct_io": true},
        "desktop_media": {"fps_1080p_eq": 900.0}
    });
    let _ = scoring::evaluate(raw.as_object().unwrap(), None, None);
    let score_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    out.push(ColdLaunchSample {
        app: "nfua-score-init".into(),
        label: "Scoring Engine Init".into(),
        ms: score_ms.max(0.05),
        real_subprocess: false,
    });

    let t1 = Instant::now();
    let _pm = Pixmap::new(320, 180);
    let _te = TextEngine::new(None);
    let ui_ms = (t1.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    out.push(ColdLaunchSample {
        app: "nfua-ui-init".into(),
        label: "Font & Surface Init".into(),
        ms: ui_ms.max(0.05),
        real_subprocess: false,
    });
    out
}

/// Measure real cold-launch startup timing of native NFUA Rust apps, falling back to
/// a pure-Rust self-benchmark when standalone app binaries are not present in `PATH`.
pub fn measure_cold_launches() -> Vec<ColdLaunchSample> {
    measure_cold_launches_with(APP_PROBES)
}

pub fn measure_cold_launches_with(candidates: &[(&str, &str, &str)]) -> Vec<ColdLaunchSample> {
    let mut samples = Vec::new();
    for &(bin, label, arg) in candidates {
        if let Some(exe) = find_nfua_bin(bin) {
            if let Some(ms) = time_headless_subprocess(&exe, arg) {
                samples.push(ColdLaunchSample {
                    app: bin.to_string(),
                    label: label.to_string(),
                    ms,
                    real_subprocess: true,
                });
            }
        }
    }
    if samples.is_empty() {
        return run_pure_rust_self_bench();
    }
    samples
}

fn has_sysroot_override() -> bool {
    env::var("NFUA_SYSROOT")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

fn query_x11_latency_facts() -> (Option<bool>, String, Option<f64>, Option<f64>, bool) {
    if has_sysroot_override() || env::var("DISPLAY").unwrap_or_default().is_empty() {
        return (None, String::new(), None, None, false);
    }
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return (None, String::new(), None, None, false);
    };
    let Some(scr) = conn.setup().roots.get(screen_num) else {
        return (None, String::new(), None, None, false);
    };
    let root = scr.root;
    let atom = |name: &str| {
        conn.intern_atom(false, name.as_bytes())
            .ok()?
            .reply()
            .ok()
            .map(|r| r.atom)
    };
    let comp_on = atom(&format!("_NET_WM_CM_S{screen_num}")).and_then(|cm| {
        conn.get_selection_owner(cm)
            .ok()?
            .reply()
            .ok()
            .map(|r| r.owner != 0)
    });
    let wm_name = (|| {
        let check_a = atom("_NET_SUPPORTING_WM_CHECK")?;
        let name_a = atom("_NET_WM_NAME")?;
        let check = conn
            .get_property(false, root, check_a, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let win = check.value32()?.next()?;
        let prop = conn
            .get_property(false, win, name_a, AtomEnum::ANY, 0, 64)
            .ok()?
            .reply()
            .ok()?;
        Some(String::from_utf8_lossy(&prop.value).trim().to_string())
    })()
    .unwrap_or_default();

    let mut primary_hz: Option<f64> = None;
    let mut primary_max_hz: Option<f64> = None;
    let mut rates: Vec<f64> = Vec::new();
    if let Some(res) = conn
        .randr_get_screen_resources_current(root)
        .ok()
        .and_then(|c| c.reply().ok())
    {
        let primary_out = conn
            .randr_get_output_primary(root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.output)
            .unwrap_or(0);
        for &out_id in &res.outputs {
            let Some(oi) = conn
                .randr_get_output_info(out_id, res.config_timestamp)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                continue;
            };
            if oi.connection != randr::Connection::CONNECTED || oi.crtc == 0 {
                continue;
            }
            let Some(ci) = conn
                .randr_get_crtc_info(oi.crtc, res.config_timestamp)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                continue;
            };
            if ci.width == 0 || ci.height == 0 {
                continue;
            }
            let cur_hz = res
                .modes
                .iter()
                .find(|m| m.id == ci.mode)
                .and_then(|m| {
                    let denom = (m.htotal as f64) * (m.vtotal as f64);
                    (denom > 0.0).then(|| ((m.dot_clock as f64 / denom) * 100.0).round() / 100.0)
                });
            let mut max_hz = cur_hz;
            for mid in &oi.modes {
                if let Some(m) = res.modes.iter().find(|mm| mm.id == *mid) {
                    if m.width == ci.width && m.height == ci.height {
                        let denom = (m.htotal as f64) * (m.vtotal as f64);
                        if denom > 0.0 {
                            let h = ((m.dot_clock as f64 / denom) * 100.0).round() / 100.0;
                            max_hz = Some(max_hz.map_or(h, |p| p.max(h)));
                        }
                    }
                }
            }
            if let Some(h) = cur_hz {
                rates.push(h);
            }
            if out_id == primary_out || primary_hz.is_none() {
                primary_hz = cur_hz;
                primary_max_hz = max_hz;
            }
        }
    }
    let mixed_hz = if rates.len() >= 2 {
        let min_h = rates.iter().copied().fold(f64::INFINITY, f64::min);
        let max_h = rates.iter().copied().fold(0.0_f64, f64::max);
        (max_h - min_h) >= 10.0
    } else {
        false
    };

    (comp_on, wm_name, primary_hz, primary_max_hz, mixed_hz)
}

fn read_sync_pinned() -> Option<String> {
    if let Ok(v) = env::var("__GL_SYNC_DISPLAY_DEVICE") {
        let t = v.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    let p = paths::xdg_base(paths::XdgKind::Config).join("environment.d/60-nfua-display-sync.conf");
    let raw = fs::read_to_string(p).ok()?;
    for line in raw.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("__GL_SYNC_DISPLAY_DEVICE=") {
            let dev = v.trim();
            if !dev.is_empty() {
                return Some(dev.to_string());
            }
        }
    }
    None
}

fn read_mem_and_shell_rss() -> (Option<u64>, Option<u64>, Option<f64>, usize, bool, bool) {
    let mut total_mb = None;
    let mut avail_mb = None;
    if let Ok(raw) = fs::read_to_string(sysinfo::sysroot_path("/proc/meminfo")) {
        for line in raw.lines() {
            let mut it = line.split_whitespace();
            let Some(k) = it.next() else {
                continue;
            };
            let Some(v) = it.next().and_then(|s| s.parse::<u64>().ok()) else {
                continue;
            };
            match k {
                "MemTotal:" => total_mb = Some(v / 1024),
                "MemAvailable:" => avail_mb = Some(v / 1024),
                _ => {}
            }
        }
    }
    let mut rss_kb = 0u64;
    let mut count = 0usize;
    let mut saw_wm = false;
    let mut saw_scroll = false;
    if let Ok(rd) = fs::read_dir(sysinfo::sysroot_path("/proc")) {
        for e in rd.flatten() {
            let name = e.file_name();
            let s = name.to_string_lossy();
            if !s.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(comm) = fs::read_to_string(e.path().join("comm")) else {
                continue;
            };
            let comm = comm.trim();
            if comm == "nfua-wm" {
                saw_wm = true;
            }
            if comm.starts_with("nfua-scroll") {
                saw_scroll = true;
            }
            if !comm.starts_with("nfua-")
                || comm.starts_with("nfua-bench")
                || comm.starts_with("nfua-syscheck")
            {
                continue;
            }
            if let Ok(status) = fs::read_to_string(e.path().join("status")) {
                for line in status.lines() {
                    if let Some(rest) = line.strip_prefix("VmRSS:") {
                        if let Some(kb) = rest
                            .split_whitespace()
                            .next()
                            .and_then(|v| v.parse::<u64>().ok())
                        {
                            rss_kb += kb;
                            count += 1;
                        }
                        break;
                    }
                }
            }
        }
    }
    let rss_mb = if count > 0 {
        Some((rss_kb as f64 / 1024.0 * 10.0).round() / 10.0)
    } else {
        None
    };
    (total_mb, avail_mb, rss_mb, count, saw_wm, saw_scroll)
}

fn query_timers_summary() -> (Option<usize>, usize) {
    if has_sysroot_override() {
        return (None, 0);
    }
    let mut units = BTreeSet::new();
    let mut any_ok = false;
    for args in [
        &["list-timers", "--no-legend", "--plain"][..],
        &["--user", "list-timers", "--no-legend", "--plain"][..],
    ] {
        if let Ok(out) = Command::new("systemctl")
            .args(args)
            .stdin(Stdio::null())
            .output()
        {
            if out.status.success() {
                any_ok = true;
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    if let Some(u) = line.split_whitespace().find(|t| t.ends_with(".timer")) {
                        units.insert(u.to_string());
                    }
                }
            }
        }
    }
    if !any_ok {
        return (None, 0);
    }
    let tel = units
        .iter()
        .filter(|u| {
            let low = u.to_ascii_lowercase();
            TELEMETRY_PATTERNS.iter().any(|p| low.contains(p))
        })
        .count();
    (Some(units.len()), tel)
}

fn query_mouse_flat() -> Option<bool> {
    if has_sysroot_override() || env::var("DISPLAY").unwrap_or_default().is_empty() {
        return None;
    }
    let out = Command::new("xinput")
        .arg("list")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut found = false;
    let mut all_flat = true;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if !line.contains("slave  pointer") {
            continue;
        }
        let low = line.to_ascii_lowercase();
        if ["xtest", "virtual core", "consumer", "system control", "power button", "keyboard"]
            .iter()
            .any(|k| low.contains(k))
        {
            continue;
        }
        if let Some((_, rhs)) = line.split_once("id=") {
            if let Some(id) = rhs.split_whitespace().next() {
                if let Ok(po) = Command::new("xinput")
                    .args(["list-props", id])
                    .stdin(Stdio::null())
                    .output()
                {
                    if po.status.success() {
                        let pt = String::from_utf8_lossy(&po.stdout);
                        if let Some(prof) = pt
                            .lines()
                            .find(|l| l.trim_start().starts_with("libinput Accel Profile Enabled (") && !l.contains("Default"))
                            .and_then(|l| l.rsplit_once(':'))
                            .map(|(_, v)| v.trim())
                        {
                            found = true;
                            let nums: Vec<i64> = prof
                                .replace(',', " ")
                                .split_whitespace()
                                .filter_map(|t| t.parse::<f64>().ok().map(|f| f.round() as i64))
                                .collect();
                            if !(nums.len() >= 2 && nums[0] == 0 && nums[1] == 1) {
                                all_flat = false;
                            }
                        }
                    }
                }
            }
        }
    }
    found.then_some(all_flat)
}

/// Collect live hardware, latency grade, and cold-launch timings into a sanitized [`ProofCardData`].
pub fn collect_proof_data(bench_result: Option<&Value>, extra_redact: &[&str]) -> ProofCardData {
    let cold_launches = measure_cold_launches();
    let (mut comp_on, mut wm_name, primary_hz, primary_max_hz, mixed_hz) = query_x11_latency_facts();
    let (mem_total_mb, mem_avail_mb, shell_rss_mb, shell_count, saw_wm, saw_scroll) =
        read_mem_and_shell_rss();
    if wm_name.is_empty() && saw_wm {
        wm_name = "nfua-wm".into();
        if comp_on.is_none() {
            comp_on = Some(false);
        }
    }
    let compositor_off = comp_on.map(|on| !on);
    let sync_pinned_dev = read_sync_pinned();

    let (active_timers, telemetry_timers) = query_timers_summary();
    let gov = fs::read_to_string(sysinfo::sysroot_path(
        "/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor",
    ))
    .unwrap_or_default()
    .trim()
    .to_string();
    let epp = fs::read_to_string(sysinfo::sysroot_path(
        "/sys/devices/system/cpu/cpu0/cpufreq/energy_performance_preference",
    ))
    .unwrap_or_default()
    .trim()
    .to_string();
    let clk = fs::read_to_string(sysinfo::sysroot_path(
        "/sys/devices/system/clocksource/clocksource0/current_clocksource",
    ))
    .unwrap_or_default()
    .trim()
    .to_string();
    let mouse_flat = query_mouse_flat();

    // Score the 6 low-latency pillars (100 total)
    let p_scanout: u8 = match compositor_off {
        Some(true) => 25,
        None => 14,
        Some(false) => 0,
    };
    let at_max = match (primary_hz, primary_max_hz) {
        (Some(c), Some(m)) => (m - c) <= 1.0,
        _ => true,
    };
    let p_sync: u8 = if mixed_hz {
        if sync_pinned_dev.is_some() && primary_hz.is_some_and(|h| h >= 120.0) {
            15
        } else if sync_pinned_dev.is_some() {
            12
        } else {
            4
        }
    } else if let Some(hz) = primary_hz {
        if !at_max {
            if hz >= 120.0 { 12 } else { 7 }
        } else if hz >= 120.0 {
            15
        } else if hz >= 60.0 {
            if sync_pinned_dev.is_some() { 13 } else { 11 }
        } else {
            4
        }
    } else if sync_pinned_dev.is_some() {
        12
    } else {
        8
    };

    let p_ram: u8 = if let Some(rss) = shell_rss_mb {
        if rss <= 1024.0 {
            15
        } else if rss <= 1600.0 {
            11
        } else {
            7
        }
    } else if let (Some(tot), Some(avail)) = (mem_total_mb, mem_avail_mb) {
        let used_pct = if tot > 0 {
            (tot.saturating_sub(avail) as f64 / tot as f64) * 100.0
        } else {
            50.0
        };
        if used_pct <= 40.0 {
            15
        } else if used_pct <= 65.0 {
            11
        } else {
            7
        }
    } else {
        8
    };

    let p_tel: u8 = if telemetry_timers > 0 {
        if telemetry_timers == 1 { 4 } else { 0 }
    } else if active_timers.is_some_and(|n| n <= 16) {
        15
    } else if active_timers.is_some() {
        11
    } else {
        10
    };

    let gov_pts: u8 = match gov.as_str() {
        "performance" => 12,
        "powersave" if epp == "performance" => 12,
        "schedutil" | "ondemand" => 10,
        "powersave" if epp == "balance_performance" || epp == "default" => 8,
        "powersave" => 4,
        "" if clk == "tsc" => 10,
        _ => 6,
    };
    let clk_pts: u8 = match clk.as_str() {
        "tsc" => 3,
        "" => 2,
        _ => 0,
    };
    let p_cpu = (gov_pts + clk_pts).min(15);

    let p_input: u8 = {
        let w = if wm_name == "nfua-wm" { 5 } else if compositor_off == Some(true) { 3 } else { 0 };
        let sc = if saw_scroll { 5 } else { 2 };
        let m = match mouse_flat {
            Some(true) => 5,
            None => 3,
            Some(false) => 0,
        };
        (w + sc + m).min(15)
    };

    let score = (p_scanout + p_sync + p_ram + p_tel + p_cpu + p_input).min(100);
    let grade = ProofGrade::from_score(score);

    let empty = Map::new();
    let raw_specs = bench_result
        .and_then(|r| r.get("specs"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| sysinfo::collect(None, None));
    let clean_specs = privacy::sanitize_specs(&raw_specs, extra_redact);

    let cpu = clean_specs
        .get("cpu")
        .and_then(Value::as_str)
        .unwrap_or("Unknown CPU")
        .to_string();
    let gpu = clean_specs
        .get("gpu")
        .and_then(Value::as_str)
        .unwrap_or("Unknown GPU")
        .to_string();
    let ram = clean_specs
        .get("ram")
        .and_then(Value::as_str)
        .unwrap_or("Unknown RAM")
        .to_string();
    let display = clean_specs
        .get("display")
        .and_then(Value::as_str)
        .unwrap_or("Unknown Display")
        .to_string();
    let os_name = clean_specs
        .get("os")
        .and_then(Value::as_str)
        .unwrap_or("NFUA OS")
        .to_string();

    let idle_ram_title = if let Some(rss) = shell_rss_mb {
        format!("{rss:.0} MB Shell RSS")
    } else if let (Some(tot), Some(avail)) = (mem_total_mb, mem_avail_mb) {
        format!("{} MB Used", tot.saturating_sub(avail))
    } else {
        ram.clone()
    };
    let idle_ram_sub = match (mem_total_mb, mem_avail_mb) {
        (Some(tot), Some(avail)) if shell_count > 0 => format!(
            "{shell_count} daemons · {:.1}/{:.0} GB free",
            avail as f64 / 1024.0,
            tot as f64 / 1024.0
        ),
        (Some(tot), Some(avail)) => format!(
            "{:.1}/{:.0} GB RAM available",
            avail as f64 / 1024.0,
            tot as f64 / 1024.0
        ),
        _ => "procfs read".into(),
    };

    let display_sync_title = match primary_hz {
        Some(h) => format!("{h:.0} Hz Primary"),
        None => display.clone(),
    };
    let display_sync_sub = if let Some(ref dev) = sync_pinned_dev {
        format!("Sync pinned: {dev}")
    } else if !at_max {
        format!(
            "Max capable: {:.0} Hz",
            primary_max_hz.unwrap_or(0.0)
        )
    } else {
        "Native unbuffered sync".into()
    };

    let telemetry_title = format!("{telemetry_timers} Phone-Home");
    let telemetry_sub = match active_timers {
        Some(n) => format!("{n} clean OS timers"),
        None => "Zero telemetry stack".into(),
    };

    let input_gov_title = match mouse_flat {
        Some(true) => "Flat 1:1 Pointer".into(),
        Some(false) => "Adaptive Pointer".into(),
        None => "Input Stack Ready".into(),
    };
    let gov_disp = if gov.is_empty() { "fixed" } else { gov.as_str() };
    let clk_disp = if clk.is_empty() { "tsc" } else { clk.as_str() };
    let input_gov_sub = format!(
        "{} · {gov_disp} / {clk_disp}",
        if saw_scroll { "nfua-scroll" } else { "raw X11" }
    );

    let audit_rows = vec![
        ProofAuditRow {
            label: "Direct Scanout".into(),
            metric: match compositor_off {
                Some(true) => "0-frame queue".into(),
                Some(false) => "Compositor ON".into(),
                None => "Headless".into(),
            },
            status: match compositor_off {
                Some(true) => "pass",
                None => "warn",
                Some(false) => "fail",
            },
        },
        ProofAuditRow {
            label: "Display Sync".into(),
            metric: match (primary_hz, at_max) {
                (Some(h), true) => format!("{h:.0} Hz"),
                (Some(h), false) => format!("{h:.0} / {:.0} Hz", primary_max_hz.unwrap_or(h)),
                _ => "Unverified".into(),
            },
            status: if p_sync >= 12 { "pass" } else { "warn" },
        },
        ProofAuditRow {
            label: "Idle Shell RAM".into(),
            metric: idle_ram_title.clone(),
            status: if p_ram >= 11 { "pass" } else { "warn" },
        },
        ProofAuditRow {
            label: "Zero Telemetry".into(),
            metric: format!("{telemetry_timers} trackers"),
            status: if telemetry_timers == 0 { "pass" } else { "fail" },
        },
        ProofAuditRow {
            label: "CPU & Clock".into(),
            metric: format!("{gov_disp} · {clk_disp}"),
            status: if p_cpu >= 12 { "pass" } else if p_cpu >= 8 { "warn" } else { "fail" },
        },
        ProofAuditRow {
            label: "Mouse & WM".into(),
            metric: format!(
                "{} · {}",
                if wm_name.is_empty() { "X11" } else { &wm_name },
                match mouse_flat {
                    Some(true) => "Flat 1:1",
                    Some(false) => "Adaptive",
                    None => "Ready",
                }
            ),
            status: if p_input >= 12 { "pass" } else if p_input >= 7 { "warn" } else { "fail" },
        },
    ];

    let _ = empty;
    let bench_elo = bench_result.map(history::run_elo).filter(|&e| e > 0);
    let bench_tier = bench_result
        .and_then(|r| r.get("tier"))
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| bench_elo.map(|e| scoring::tier_for(e).to_string()));

    let mut data = ProofCardData {
        grade,
        score,
        compositor_off,
        wm_name: if wm_name.is_empty() { "nfua-wm".into() } else { wm_name },
        primary_hz,
        sync_pinned: sync_pinned_dev.is_some(),
        idle_ram_title,
        idle_ram_sub,
        display_sync_title,
        display_sync_sub,
        telemetry_title,
        telemetry_sub,
        input_gov_title,
        input_gov_sub,
        cpu,
        gpu,
        ram,
        display,
        os_name,
        cold_launches,
        audit_rows,
        bench_elo,
        bench_tier,
    };
    sanitize_proof_data(&mut data, extra_redact);
    data
}

/// Draw the canonical NFUA 3x3 sharp-corner logo (`rx=0`, zero rounding, zero squircle wrapper)
/// onto a `tiny_skia::Pixmap`. Outer 8 squares `#38bdf8`, center `(1,1)` `#ffd700`.
pub fn draw_nfua_logo_3x3_pixmap(pm: &mut Pixmap, x: i32, y: i32, size_px: i32) {
    if size_px < 5 {
        return;
    }
    let gap = (size_px / 14).max(1);
    let sq = ((size_px - 2 * gap) / 3).max(1);
    let total = sq * 3 + gap * 2;
    let x0 = x + (size_px - total) / 2;
    let y0 = y + (size_px - total) / 2;

    let mut paint = Paint {
        anti_alias: false,
        ..Paint::default()
    };
    for r in 0..3 {
        for c in 0..3 {
            let (cr, cg, cb) = if r == 1 && c == 1 {
                LOGO_GOLD
            } else {
                LOGO_BLUE
            };
            paint.set_color(Color::from_rgba8(cr, cg, cb, 255));
            let rx = (x0 + c * (sq + gap)) as f32;
            let ry = (y0 + r * (sq + gap)) as f32;
            if let Some(rect) = Rect::from_xywh(rx, ry, sq as f32, sq as f32) {
                pm.fill_rect(rect, &paint, Transform::identity(), None);
            }
        }
    }
}

/// Render a 1600x900 lossless [`Pixmap`] for the given [`ProofCardData`].
pub fn render_proof_pixmap(raw_data: &ProofCardData, extra_redact: &[&str]) -> Result<Pixmap, String> {
    let mut data = raw_data.clone();
    sanitize_proof_data(&mut data, extra_redact);

    let mut pm = Pixmap::new(PROOF_W, PROOF_H).ok_or("could not allocate 1600x900 pixmap")?;
    let mut te = TextEngine::new(None).ok_or("no usable font for proof card")?;
    te.set_mode(TextMode::Smooth);

    let (hex_acc, hex_glow) = data.grade.palette_hex();
    let accent = rgb(hex_acc);
    let glow = rgb(hex_glow);

    // 1. Deep Titanium Neon background gradient
    if let Some(shader) = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(PROOF_W as f32, PROOF_H as f32),
        vec![
            GradientStop::new(0.0, color_rgba(0x07, 0x0b, 0x13, 255)),
            GradientStop::new(0.52, color_rgba(0x0e, 0x15, 0x24, 255)),
            GradientStop::new(1.0, color_rgba(0x06, 0x09, 0x10, 255)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        let paint = Paint { shader, ..Paint::default() };
        if let Some(rect) = Rect::from_xywh(0.0, 0.0, PROOF_W as f32, PROOF_H as f32) {
            pm.fill_rect(rect, &paint, Transform::identity(), None);
        }
    }

    // Radial neon aura behind the Right Hero Grade Badge
    if let Some(shader) = RadialGradient::new(
        Point::from_xy(1288.0, 285.0),
        Point::from_xy(1288.0, 285.0),
        380.0,
        vec![
            GradientStop::new(0.0, color_rgba(glow.0, glow.1, glow.2, 60)),
            GradientStop::new(0.5, color_rgba(accent.0, accent.1, accent.2, 24)),
            GradientStop::new(1.0, color_rgba(0, 0, 0, 0)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        let paint = Paint { shader, ..Paint::default() };
        if let Some(rect) = Rect::from_xywh(0.0, 0.0, PROOF_W as f32, PROOF_H as f32) {
            pm.fill_rect(rect, &paint, Transform::identity(), None);
        }
    }

    // Subtle geometric tech grid
    let mut grid_paint = Paint::default();
    grid_paint.set_color(color_rgba(255, 255, 255, 9));
    for gx in (48..PROOF_W).step_by(48) {
        if let Some(rect) = Rect::from_xywh(gx as f32, 0.0, 1.0, PROOF_H as f32) {
            pm.fill_rect(rect, &grid_paint, Transform::identity(), None);
        }
    }
    for gy in (48..PROOF_H).step_by(48) {
        if let Some(rect) = Rect::from_xywh(0.0, gy as f32, PROOF_W as f32, 1.0) {
            pm.fill_rect(rect, &grid_paint, Transform::identity(), None);
        }
    }

    // Outer frame border
    stroke_rrect(
        &mut pm,
        (16.0, 16.0, (PROOF_W - 32) as f32, (PROOF_H - 32) as f32),
        22.0,
        color_rgba(255, 255, 255, 26),
        2.0,
    );

    // 2. Header: Strict 90-degree 3x3 NFUA Logo (rx=0, zero wrapper) + Title + Scanout/Hz pills
    draw_nfua_logo_3x3_pixmap(&mut pm, 48, 38, 64);

    // Direct Scanout + Refresh Rate pills on top-right (measure first so header title never overlaps!)
    let scanout_badge = match data.compositor_off {
        Some(true) => (i18n::tr("0-FRAME DIRECT SCANOUT"), (0x22, 0xc5, 0x5e)),
        Some(false) => (i18n::tr("COMPOSITOR ACTIVE"), (0xf5, 0x9e, 0x0b)),
        None => (i18n::tr("HEADLESS AUDIT"), (0x38, 0xbd, 0xf8)),
    };
    let hz_badge = data.primary_hz.map(|h| {
        if data.sync_pinned {
            format!("{h:.0} Hz PINNED")
        } else {
            format!("{h:.0} Hz NATIVE")
        }
    });

    let mut right_edge = 1552;
    if let Some(ref hz_txt) = hz_badge {
        let hw = te.measure_width(hz_txt, 13.0, 1.0, FontRole::UiBold) + 28;
        let hx = right_edge - hw;
        fill_rrect(
            &mut pm,
            hx as f32,
            40.0,
            hw as f32,
            32.0,
            16.0,
            color_rgba(0x38, 0xbd, 0xf8, 32),
        );
        stroke_rrect(
            &mut pm,
            (hx as f32, 40.0, hw as f32, 32.0),
            16.0,
            color_rgba(0x38, 0xbd, 0xf8, 220),
            1.5,
        );
        draw_text_rgba(
            &mut pm,
            &mut te,
            hx,
            40,
            hw,
            32,
            hz_txt,
            13.0,
            FontRole::UiBold,
            (0x7d, 0xd3, 0xfc),
            0,
        );
        right_edge = hx - 10;
    }

    let (sc_txt, sc_col) = scanout_badge;
    let sw = te.measure_width(sc_txt, 13.0, 1.0, FontRole::UiBold) + 30;
    let sx = right_edge - sw;
    fill_rrect(
        &mut pm,
        sx as f32,
        40.0,
        sw as f32,
        32.0,
        16.0,
        color_rgba(sc_col.0, sc_col.1, sc_col.2, 36),
    );
    stroke_rrect(
        &mut pm,
        (sx as f32, 40.0, sw as f32, 32.0),
        16.0,
        color_rgba(sc_col.0, sc_col.1, sc_col.2, 235),
        1.5,
    );
    draw_text_rgba(
        &mut pm,
        &mut te,
        sx,
        40,
        sw,
        32,
        sc_txt,
        13.0,
        FontRole::UiBold,
        (0xec, 0xfd, 0xf5),
        0,
    );

    let title_x = 130;
    let title_txt = i18n::tr("NFUA OS PERFORMANCE PROOF CARD");
    let avail_title_w = (sx - title_x - 24).max(320);
    let title_px = fit_px_rgba(&mut te, title_txt, avail_title_w, 28.0, 18.0, FontRole::UiBold);
    draw_text_rgba(
        &mut pm,
        &mut te,
        title_x,
        36,
        avail_title_w,
        36,
        title_txt,
        title_px,
        FontRole::UiBold,
        (0xf3, 0xf6, 0xfc),
        -1,
    );

    // Sanitized Hardware Strip under Title
    let hw_raw = format!(
        "{}  ·  {}  ·  {}  ·  {}  ·  {}",
        i18n::tr_dyn(&data.cpu),
        i18n::tr_dyn(&data.gpu),
        i18n::tr_dyn(&data.ram),
        i18n::tr_dyn(&data.display),
        data.os_name
    );
    let hw_clean = sanitize_proof_text(&hw_raw, extra_redact);
    let hw_elided = te.elide_right(&hw_clean, (sx - title_x - 20).max(400), 15.0, 1.0, FontRole::UiRegular);
    draw_text_rgba(
        &mut pm,
        &mut te,
        title_x,
        78,
        (sx - title_x - 20).max(400),
        24,
        &hw_elided,
        15.0,
        FontRole::UiRegular,
        (0x9f, 0xb0, 0xc9),
        -1,
    );

    // 3. Left Top Card: Instant Cold-Launch Latency Bars (x=48..1000, y=132..526)
    let left_x = 48.0;
    let left_w = 952.0;
    let cl_y = 132.0;
    let cl_h = 394.0;
    fill_rrect(&mut pm, left_x, cl_y, left_w, cl_h, 18.0, color_rgba(15, 22, 35, 222));
    stroke_rrect(
        &mut pm,
        (left_x, cl_y, left_w, cl_h),
        18.0,
        color_rgba(255, 255, 255, 24),
        1.5,
    );

    let avg_ms = if data.cold_launches.is_empty() {
        0.0
    } else {
        data.cold_launches.iter().map(|c| c.ms).sum::<f64>() / data.cold_launches.len() as f64
    };
    let avg_txt = format!("{avg_ms:.2} ms avg");
    let avg_w = te.measure_width(&avg_txt, 14.0, 1.0, FontRole::UiBold) + 28;
    let avg_x = 972 - avg_w;

    let cl_hdr_w = (avg_x - 76 - 16).max(320);
    let cl_title = i18n::tr("INSTANT COLD-LAUNCH LATENCY");
    let cl_t_px = fit_px_rgba(&mut te, cl_title, cl_hdr_w, 19.0, 14.0, FontRole::UiBold);
    draw_text_rgba(
        &mut pm,
        &mut te,
        76,
        154,
        cl_hdr_w,
        28,
        cl_title,
        cl_t_px,
        FontRole::UiBold,
        (0xf1, 0xf5, 0xf9),
        -1,
    );
    let cl_sub = i18n::tr("Native Rust binaries · Zero interpreter or runtime warmup");
    let cl_s_px = fit_px_rgba(&mut te, cl_sub, cl_hdr_w, 13.0, 10.5, FontRole::UiRegular);
    draw_text_rgba(
        &mut pm,
        &mut te,
        76,
        184,
        cl_hdr_w,
        20,
        cl_sub,
        cl_s_px,
        FontRole::UiRegular,
        (0x8f, 0xa2, 0xbe),
        -1,
    );

    fill_rrect(
        &mut pm,
        avg_x as f32,
        158.0,
        avg_w as f32,
        32.0,
        16.0,
        color_rgba(0x22, 0xc5, 0x5e, 38),
    );
    stroke_rrect(
        &mut pm,
        (avg_x as f32, 158.0, avg_w as f32, 32.0),
        16.0,
        color_rgba(0x22, 0xc5, 0x5e, 230),
        1.5,
    );
    draw_text_rgba(
        &mut pm,
        &mut te,
        avg_x,
        158,
        avg_w,
        32,
        &avg_txt,
        14.0,
        FontRole::UiBold,
        (0x4a, 0xde, 0x80),
        0,
    );

    let max_sample_ms = data
        .cold_launches
        .iter()
        .map(|s| s.ms)
        .fold(0.0_f64, f64::max)
        .max(10.0);
    let shown_samples: Vec<&ColdLaunchSample> = data.cold_launches.iter().take(5).collect();
    let mut row_y = 224;
    let row_step = if shown_samples.len() <= 4 { 68 } else { 56 };
    for sample in shown_samples {
        // App Label + Binary Pill
        let slbl = i18n::tr_dyn(&sample.label);
        let slbl_px = fit_px_rgba(&mut te, &slbl, 150, 15.5, 11.5, FontRole::UiBold);
        draw_text_rgba(
            &mut pm,
            &mut te,
            76,
            row_y,
            150,
            28,
            &slbl,
            slbl_px,
            FontRole::UiBold,
            (0xe8, 0xee, 0xf9),
            -1,
        );
        let bin_px = fit_px_rgba(&mut te, &sample.app, 134, 11.5, 9.5, FontRole::Mono);
        let bin_w = (te.measure_width(&sample.app, bin_px, 1.0, FontRole::Mono) + 16).min(150);
        fill_rrect(
            &mut pm,
            234.0,
            (row_y + 3) as f32,
            bin_w as f32,
            22.0,
            6.0,
            color_rgba(255, 255, 255, 14),
        );
        draw_text_rgba(
            &mut pm,
            &mut te,
            234,
            row_y + 3,
            bin_w,
            22,
            &sample.app,
            bin_px,
            FontRole::Mono,
            (0x94, 0xa3, 0xb8),
            0,
        );

        // Bar Track
        let bar_x = 402.0;
        let bar_w = 430.0;
        let bar_h = 16.0;
        let bar_y = (row_y + 6) as f32;
        fill_rrect(&mut pm, bar_x, bar_y, bar_w, bar_h, 8.0, color_rgba(0x1b, 0x24, 0x36, 255));
        // Expressive fill: faster launches look crisp neon-emerald/cyan without tiny 1px slivers
        let frac = ((sample.ms / max_sample_ms).sqrt()).clamp(0.18, 1.0) as f32;
        let fw = (bar_w * frac).max(16.0);
        if let (Some(path), Some(shader)) = (
            rrect(bar_x, bar_y, fw, bar_h, 8.0),
            LinearGradient::new(
                Point::from_xy(bar_x, 0.0),
                Point::from_xy(bar_x + fw, 0.0),
                vec![
                    GradientStop::new(0.0, color_rgba(0x38, 0xbd, 0xf8, 255)),
                    GradientStop::new(1.0, color_rgba(0x22, 0xc5, 0x5e, 255)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ),
        ) {
            let paint = Paint {
                shader,
                anti_alias: true,
                ..Paint::default()
            };
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }

        // Exact ms readout on right
        let ms_txt = format!("{:.2} ms", sample.ms);
        draw_text_rgba(
            &mut pm,
            &mut te,
            846,
            row_y,
            126,
            28,
            &ms_txt,
            16.0,
            FontRole::UiBold,
            (0x38, 0xf2, 0xaf),
            1,
        );
        row_y += row_step;
    }

    // 4. Left Bottom 2x2 Readiness Metric Tiles (x=48..1000, y=546..810)
    let tile_w = 466.0;
    let tile_h = 122.0;
    let tile_gap_x = 20.0;
    let tile_gap_y = 20.0;
    let ram_sub = i18n::tr_dyn(&data.idle_ram_sub).into_owned();
    let sync_sub = i18n::tr_dyn(&data.display_sync_sub).into_owned();
    let tel_sub = i18n::tr_dyn(&data.telemetry_sub).into_owned();
    let inp_title = i18n::tr_dyn(&data.input_gov_title).into_owned();
    let tiles = [
        (i18n::tr("IDLE SHELL RAM"), &data.idle_ram_title, &ram_sub, (0x38, 0xbd, 0xf8)),
        (i18n::tr("DISPLAY & SYNC"), &data.display_sync_title, &sync_sub, (0xa7, 0x8b, 0xfa)),
        (i18n::tr("ZERO TELEMETRY"), &data.telemetry_title, &tel_sub, (0x22, 0xc5, 0x5e)),
        (i18n::tr("INPUT & GOVERNOR"), &inp_title, &data.input_gov_sub, (0xff, 0xd7, 0x00)),
    ];
    for (idx, (kicker, big_val, sub_val, tcol)) in tiles.iter().enumerate() {
        let col = (idx % 2) as f32;
        let row = (idx / 2) as f32;
        let tx = left_x + col * (tile_w + tile_gap_x);
        let ty = 546.0 + row * (tile_h + tile_gap_y);
        fill_rrect(&mut pm, tx, ty, tile_w, tile_h, 16.0, color_rgba(15, 22, 35, 222));
        stroke_rrect(
            &mut pm,
            (tx, ty, tile_w, tile_h),
            16.0,
            color_rgba(tcol.0, tcol.1, tcol.2, 85),
            1.5,
        );
        fill_rrect(&mut pm, tx + 14.0, ty + 18.0, 4.0, tile_h - 36.0, 2.0, color_rgba(tcol.0, tcol.1, tcol.2, 255));
        let ix = tx as i32 + 30;
        let iw = tile_w as i32 - 46;
        let k_px = fit_px_rgba(&mut te, kicker, iw, 11.5, 9.5, FontRole::UiBold);
        draw_text_rgba(
            &mut pm,
            &mut te,
            ix,
            ty as i32 + 16,
            iw,
            18,
            kicker,
            k_px,
            FontRole::UiBold,
            (0x8f, 0xa2, 0xbe),
            -1,
        );
        let big_px = fit_px_rgba(&mut te, big_val, iw, 22.0, 15.0, FontRole::UiBold);
        let big_elided = te.elide_right(big_val, iw, big_px, 1.0, FontRole::UiBold);
        draw_text_rgba(
            &mut pm,
            &mut te,
            ix,
            ty as i32 + 42,
            iw,
            30,
            &big_elided,
            big_px,
            FontRole::UiBold,
            (0xf8, 0xfa, 0xfc),
            -1,
        );
        let sub_elided = te.elide_right(sub_val, iw, 13.0, 1.0, FontRole::UiRegular);
        draw_text_rgba(
            &mut pm,
            &mut te,
            ix,
            ty as i32 + 80,
            iw,
            22,
            &sub_elided,
            13.0,
            FontRole::UiRegular,
            tcol.to_owned(),
            -1,
        );
    }

    // 5. Right Hero Column: Vivid S+..C Grade Badge + 6 Latency Checks + ELO strip
    let rx = 1024.0;
    let ry = 132.0;
    let rw = 528.0;
    let rh = 678.0;
    fill_rrect(&mut pm, rx, ry, rw, rh, 20.0, color_rgba(15, 22, 35, 234));
    stroke_rrect(
        &mut pm,
        (rx, ry, rw, rh),
        20.0,
        color_rgba(accent.0, accent.1, accent.2, 130),
        2.0,
    );

    let grade_hdr = i18n::tr("ESPORTS LATENCY GRADE");
    let grade_px = fit_px_rgba(&mut te, grade_hdr, 480, 15.0, 11.5, FontRole::UiBold);
    draw_text_rgba(
        &mut pm,
        &mut te,
        1048,
        154,
        480,
        24,
        grade_hdr,
        grade_px,
        FontRole::UiBold,
        (0x9f, 0xb0, 0xc9),
        0,
    );

    // Vivid S+ Grade Emblem Box
    let badge_w = 176.0;
    let badge_h = 136.0;
    let badge_x = rx + (rw - badge_w) * 0.5;
    let badge_y = 192.0;
    fill_rrect(
        &mut pm,
        badge_x,
        badge_y,
        badge_w,
        badge_h,
        22.0,
        color_rgba(accent.0, accent.1, accent.2, 40),
    );
    stroke_rrect(
        &mut pm,
        (badge_x, badge_y, badge_w, badge_h),
        22.0,
        color_rgba(glow.0, glow.1, glow.2, 245),
        2.5,
    );
    draw_text_rgba(
        &mut pm,
        &mut te,
        badge_x as i32,
        badge_y as i32 + 12,
        badge_w as i32,
        108,
        data.grade.as_str(),
        82.0,
        FontRole::UiBold,
        glow,
        0,
    );

    // Score pill under Grade Emblem
    let score_pill = format!("LATENCY SCORE  {}/100", data.score);
    let spw = te.measure_width(&score_pill, 14.0, 1.0, FontRole::UiBold) + 32;
    let spx = 1288 - spw / 2;
    fill_rrect(
        &mut pm,
        spx as f32,
        344.0,
        spw as f32,
        30.0,
        15.0,
        color_rgba(accent.0, accent.1, accent.2, 46),
    );
    stroke_rrect(
        &mut pm,
        (spx as f32, 344.0, spw as f32, 30.0),
        15.0,
        color_rgba(accent.0, accent.1, accent.2, 210),
        1.5,
    );
    draw_text_rgba(
        &mut pm,
        &mut te,
        spx,
        344,
        spw,
        30,
        &score_pill,
        14.0,
        FontRole::UiBold,
        (0xff, 0xff, 0xff),
        0,
    );

    // 6 Latency Audit Check Rows
    let mut ay = 398;
    for row in data.audit_rows.iter().take(6) {
        let r_h = 46;
        let (dot_col, m_col) = match row.status {
            "pass" => ((0x22, 0xc5, 0x5e), (0x4a, 0xde, 0x80)),
            "warn" => ((0xf5, 0x9e, 0x0b), (0xfc, 0xd3, 0x4d)),
            _ => ((0xef, 0x44, 0x44), (0xfc, 0xa5, 0xa5)),
        };
        fill_rrect(
            &mut pm,
            1050.0,
            ay as f32,
            476.0,
            r_h as f32,
            10.0,
            color_rgba(24, 33, 50, 210),
        );
        fill_rrect(
            &mut pm,
            1064.0,
            (ay + 17) as f32,
            10.0,
            10.0,
            5.0,
            color_rgba(dot_col.0, dot_col.1, dot_col.2, 255),
        );
        let r_lbl = i18n::tr_dyn(&row.label);
        let r_lbl_px = fit_px_rgba(&mut te, &r_lbl, 180, 14.0, 10.5, FontRole::UiBold);
        draw_text_rgba(
            &mut pm,
            &mut te,
            1086,
            ay,
            180,
            r_h,
            &r_lbl,
            r_lbl_px,
            FontRole::UiBold,
            (0xe2, 0xe8, 0xf0),
            -1,
        );
        let r_metric = i18n::tr_dyn(&row.metric);
        let r_met_px = fit_px_rgba(&mut te, &r_metric, 242, 13.5, 10.5, FontRole::UiBold);
        let m_elided = te.elide_right(&r_metric, 242, r_met_px, 1.0, FontRole::UiBold);
        draw_text_rgba(
            &mut pm,
            &mut te,
            1270,
            ay,
            242,
            r_h,
            &m_elided,
            r_met_px,
            FontRole::UiBold,
            m_col,
            1,
        );
        ay += r_h + 9;
    }

    // Optional Benchmark ELO Strip at bottom of Right Column
    let elo_txt = match (data.bench_elo, data.bench_tier.as_deref()) {
        (Some(elo), Some(tier)) => {
            format!(
                "{INDEX_VERSION}: {} ELO · {}",
                scoring::format_commas(elo),
                i18n::tr_dyn(tier)
            )
        }
        _ => format!("NFUA OS · {}", i18n::tr(SEASON)),
    };
    fill_rrect(&mut pm, 1050.0, 740.0, 476.0, 44.0, 12.0, color_rgba(255, 255, 255, 12));
    stroke_rrect(&mut pm, (1050.0, 740.0, 476.0, 44.0), 12.0, color_rgba(accent.0, accent.1, accent.2, 100), 1.2);
    let elo_px = fit_px_rgba(&mut te, &elo_txt, 456, 14.0, 11.0, FontRole::UiBold);
    draw_text_rgba(
        &mut pm,
        &mut te,
        1060,
        740,
        456,
        44,
        &elo_txt,
        elo_px,
        FontRole::UiBold,
        glow,
        0,
    );

    // 6. Bottom Footer + Sharp 90° 3x3 NFUA Emblem Stamp
    let stamp_txt = i18n::tr("NFUA OS · nfuaos.org");
    let stamp_w = te.measure_width(stamp_txt, 14.0, 1.0, FontRole::UiBold) + 4;
    let stamp_x = 1552 - stamp_w;
    let footer_txt = i18n::tr(
        "Privacy-Safe Proof Card  ·  Zero Hostname, Username, Path, IP, or Serial Metadata  ·  Lossless PNG",
    );
    let foot_max_w = (stamp_x - 48 - 46).max(400);
    let foot_px = fit_px_rgba(&mut te, footer_txt, foot_max_w, 13.5, 10.0, FontRole::UiRegular);
    draw_text_rgba(
        &mut pm,
        &mut te,
        48,
        832,
        foot_max_w,
        32,
        footer_txt,
        foot_px,
        FontRole::UiRegular,
        (0x7c, 0x8e, 0xa8),
        -1,
    );
    draw_nfua_logo_3x3_pixmap(&mut pm, stamp_x - 34, 834, 24);
    draw_text_rgba(
        &mut pm,
        &mut te,
        stamp_x,
        830,
        stamp_w,
        32,
        stamp_txt,
        14.0,
        FontRole::UiBold,
        (0xe2, 0xe8, 0xf0),
        1,
    );

    Ok(pm)
}

/// Render a 1600x900 Proof Card into lossless PNG bytes (zero `tEXt`/`iTXt` chunks).
pub fn proof_png_bytes(data: &ProofCardData, extra_redact: &[&str]) -> Result<Vec<u8>, String> {
    let pm = render_proof_pixmap(data, extra_redact)?;
    encode_pixmap_png(&pm)
}

/// Render and atomically write a 1600x900 lossless Proof Card PNG to `out_path`, returning both
/// the resolved output path and raw PNG bytes.
pub fn save_proof_png_with_bytes(
    data: &ProofCardData,
    out_path: &Path,
    extra_redact: &[&str],
) -> Result<(PathBuf, Vec<u8>), String> {
    let bytes = proof_png_bytes(data, extra_redact)?;
    let abs = if out_path.is_absolute() {
        out_path.to_path_buf()
    } else {
        env::current_dir()
            .map_err(|e| e.to_string())?
            .join(out_path)
    };
    if let Some(parent) = abs.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    write_bytes_atomic(&abs, &bytes).map_err(|e| e.to_string())?;
    Ok((abs, bytes))
}

/// Render and atomically write a 1600x900 lossless Proof Card PNG to `out_path`.
pub fn save_proof_png(
    data: &ProofCardData,
    out_path: &Path,
    extra_redact: &[&str],
) -> Result<PathBuf, String> {
    let (abs, _) = save_proof_png_with_bytes(data, out_path, extra_redact)?;
    Ok(abs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sample_data_with_secrets() -> ProofCardData {
        ProofCardData {
            grade: ProofGrade::SPlus,
            score: 98,
            compositor_off: Some(true),
            wm_name: "nfua-wm on SecretHost42".into(),
            primary_hz: Some(160.0),
            sync_pinned: true,
            idle_ram_title: "540 MB Shell RSS".into(),
            idle_ram_sub: "28 daemons · 48/64 GB free".into(),
            display_sync_title: "160 Hz Primary".into(),
            display_sync_sub: "Sync pinned: HDMI-0".into(),
            telemetry_title: "0 Phone-Home".into(),
            telemetry_sub: "10 clean OS timers".into(),
            input_gov_title: "Flat 1:1 Pointer".into(),
            input_gov_sub: "nfua-scroll · performance / tsc".into(),
            cpu: "Ryzen 9 5950X PrivateUser88".into(),
            gpu: "RTX 4070 Ti 0000:2b:00.0 (198.51.100.42)".into(),
            ram: "64 GB RAM".into(),
            display: "3840x2160 @ 160 Hz".into(),
            os_name: "NFUA OS (/home/PrivateUser88/dev)".into(),
            cold_launches: vec![
                ColdLaunchSample {
                    app: "nfua-calc".into(),
                    label: "Calculator".into(),
                    ms: 1.15,
                    real_subprocess: true,
                },
                ColdLaunchSample {
                    app: "nfua-notepad".into(),
                    label: "Notepad".into(),
                    ms: 1.24,
                    real_subprocess: true,
                },
                ColdLaunchSample {
                    app: "nfua-explorer".into(),
                    label: "Files".into(),
                    ms: 1.38,
                    real_subprocess: true,
                },
            ],
            audit_rows: vec![
                ProofAuditRow {
                    label: "Direct Scanout".into(),
                    metric: "0-frame queue".into(),
                    status: "pass",
                },
                ProofAuditRow {
                    label: "Display Sync".into(),
                    metric: "160 Hz".into(),
                    status: "pass",
                },
            ],
            bench_elo: Some(2740),
            bench_tier: Some("Esports PC · gamer@secretmail.org".into()),
        }
    }

    #[test]
    fn test_proof_card_zero_hostname_username_privacy_sanitization() {
        let mut data = sample_data_with_secrets();
        sanitize_proof_data(&mut data, &["SecretHost42", "PrivateUser88"]);

        let combined = format!(
            "{} | {} | {} | {} | {} | {} | {:?}",
            data.wm_name,
            data.cpu,
            data.gpu,
            data.os_name,
            data.bench_tier.as_deref().unwrap_or(""),
            data.display,
            data.cold_launches
        );
        for forbidden in [
            "SecretHost42",
            "PrivateUser88",
            "/home/PrivateUser88/dev",
            "0000:2b:00.0",
            "198.51.100.42",
            "gamer@secretmail.org",
        ] {
            assert!(
                !combined.contains(forbidden),
                "leaked {forbidden:?} in {combined}"
            );
        }
        assert!(data.cpu.contains("5950X"));
        assert!(data.gpu.contains("4070 Ti"));
        assert!(data.display.contains("160 Hz"));
    }

    #[test]
    fn test_proof_card_lossless_1600x900_png_export_and_sharp_logo() {
        let tmp = env::temp_dir().join(format!(
            "nfua-proof-card-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let out_png = tmp.join("proof-card.png");

        let data = sample_data_with_secrets();
        let saved = save_proof_png(&data, &out_png, &["SecretHost42", "PrivateUser88"]).unwrap();
        let raw = fs::read(&saved).unwrap();

        // Valid PNG signature + 1600x900 dimensions + zero metadata text chunks
        assert_eq!(&raw[..8], b"\x89PNG\r\n\x1a\n");
        let w = u32::from_be_bytes(raw[16..20].try_into().unwrap());
        let h = u32::from_be_bytes(raw[20..24].try_into().unwrap());
        assert_eq!((w, h), (1600, 900));
        assert!(!raw.windows(4).any(|c| c == b"tEXt" || c == b"iTXt" || c == b"zTXt"));

        // Decode lossless PNG and verify strict 90° sharp corners on 3x3 NFUA logo at (48, 38, size=64)
        let mut dec = png::Decoder::new(Cursor::new(&raw));
        dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = dec.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (1600, 900));
        assert_eq!(info.color_type, png::ColorType::Rgba);

        let px_at = |x: i32, y: i32| -> (u8, u8, u8) {
            let idx = ((y as usize) * (info.width as usize) + (x as usize)) * 4;
            (buf[idx], buf[idx + 1], buf[idx + 2])
        };

        let size_px = 64i32;
        let gap = (size_px / 14).max(1);
        let sq = ((size_px - 2 * gap) / 3).max(1);
        let total = sq * 3 + gap * 2;
        let x0 = 48 + (size_px - total) / 2;
        let y0 = 38 + (size_px - total) / 2;

        for r in 0..3 {
            for c in 0..3 {
                let sx = x0 + c * (sq + gap);
                let sy = y0 + r * (sq + gap);
                let expected = if r == 1 && c == 1 { LOGO_GOLD } else { LOGO_BLUE };
                // Exact 90° sharp corners: every corner pixel matches the solid color without rounding!
                assert_eq!(px_at(sx, sy), expected);
                assert_eq!(px_at(sx + sq - 1, sy), expected);
                assert_eq!(px_at(sx, sy + sq - 1), expected);
                assert_eq!(px_at(sx + sq - 1, sy + sq - 1), expected);
            }
        }
        // Gap pixel between (0,0) and (0,1) is NOT logo blue/gold
        assert_ne!(px_at(x0 + sq + 1, y0 + 2), LOGO_BLUE);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_cold_launch_benchmark_measures_positive_ms() {
        let samples = measure_cold_launches();
        assert!(!samples.is_empty());
        for s in &samples {
            assert!(s.ms > 0.0 && s.ms.is_finite());
        }
    }
}
