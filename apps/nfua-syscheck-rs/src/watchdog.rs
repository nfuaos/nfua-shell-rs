//! Opt-in background watchdog, systemd user timer helper, and fast `<= 0.25s` `--preflight --json` check.

use crate::processes::ActionResult;
use crate::{gpu_display, processes, safety, settings, storage_mem, sysroot};
use serde::Serialize;
use serde_json::{json, Map};
use std::collections::HashSet;
use std::env;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};
use x11rb::rust_connection::RustConnection;

pub const TIMER_UNIT: &str = "nfua-syscheck.timer";
#[allow(dead_code)]
pub const SERVICE_UNIT: &str = "nfua-syscheck.service";

fn which_exists(bin: &str) -> bool {
    let path_env = env::var("PATH").unwrap_or_default();
    for dir in path_env.split(':') {
        if !dir.is_empty() && Path::new(dir).join(bin).is_file() {
            return true;
        }
    }
    false
}

#[allow(dead_code)]
pub fn service_unit_text(exec_cmd: &str) -> String {
    format!(
        "[Unit]\n\
         Description=NFUA OS System Check Background Watchdog (opt-in)\n\n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart={exec_cmd}\n"
    )
}

#[allow(dead_code)]
pub fn timer_unit_text(hours: i64) -> String {
    let h = if hours >= 3 { 3 } else { 2 };
    format!(
        "[Unit]\n\
         Description=NFUA OS System Check Periodic Watchdog (disabled by default)\n\n\
         [Timer]\n\
         OnBootSec=20min\n\
         OnUnitActiveSec={h}h\n\
         RandomizedDelaySec=10min\n\
         Persistent=true\n\n\
         [Install]\n\
         WantedBy=timers.target\n"
    )
}

fn read_cardinal_list(conn: &RustConnection, win: u32, atom: u32) -> Vec<u32> {
    let Ok(cookie) = conn.get_property(false, win, atom, AtomEnum::ANY, 0, 8192) else {
        return Vec::new();
    };
    let Ok(rep) = cookie.reply() else {
        return Vec::new();
    };
    if rep.format != 32 {
        return Vec::new();
    }
    rep.value32().map(|it| it.collect()).unwrap_or_default()
}

/// True when an active X11 window has `_NET_WM_STATE_FULLSCREEN` or a non-helper game process is running.
pub fn fullscreen_game_active() -> bool {
    if !env::var("DISPLAY").unwrap_or_default().is_empty() && !sysroot::is_mocked() {
        if let Ok((conn, screen_num)) = RustConnection::connect(None) {
            let root = conn.setup().roots[screen_num].root;
            if let (Some(cl), Some(st), Some(fs)) = (
                conn.intern_atom(false, b"_NET_CLIENT_LIST")
                    .ok()
                    .and_then(|c| c.reply().ok()),
                conn.intern_atom(false, b"_NET_WM_STATE")
                    .ok()
                    .and_then(|c| c.reply().ok()),
                conn.intern_atom(false, b"_NET_WM_STATE_FULLSCREEN")
                    .ok()
                    .and_then(|c| c.reply().ok()),
            ) {
                for wid in read_cardinal_list(&conn, root, cl.atom) {
                    if read_cardinal_list(&conn, wid, st.atom).contains(&fs.atom) {
                        return true;
                    }
                }
            }
        }
    }
    for name in sysroot::listdir("/proc") {
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let comm = sysroot::read_text(&format!("/proc/{name}/comm"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if processes::is_wine_helper(&comm) {
            continue;
        }
        let Some(raw) = sysroot::read_bytes(&format!("/proc/{name}/environ")) else {
            continue;
        };
        for item in raw.split(|&b| b == 0) {
            if let Some(val) = item.strip_prefix(b"SteamGameId=") {
                if !val.is_empty() && val != b"0" {
                    return true;
                }
            }
            if item == b"NFUA_GAMEMODE_GAME=1" {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone, Serialize)]
pub struct TimerStatus {
    pub enabled: bool,
    pub active: bool,
}

pub fn timer_status() -> TimerStatus {
    if sysroot::is_mocked() || !which_exists("systemctl") {
        return TimerStatus {
            enabled: false,
            active: false,
        };
    }
    let enabled = Command::new("systemctl")
        .args(["--user", "is-enabled", TIMER_UNIT])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "enabled")
        .unwrap_or(false);
    let active = Command::new("systemctl")
        .args(["--user", "is-active", TIMER_UNIT])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "active")
        .unwrap_or(false);
    TimerStatus { enabled, active }
}

pub fn set_timer_enabled(enabled: bool, hours: i64) -> ActionResult {
    if let Some(why) = safety::gate(false) {
        return ActionResult {
            ok: false,
            refused: true,
            message: why,
        };
    }
    let mut changes = Map::new();
    changes.insert("watchdog_enabled".into(), json!(enabled));
    changes.insert("watchdog_hours".into(), json!(if hours >= 3 { 3 } else { 2 }));
    if let Err(e) = settings::save(&changes) {
        return ActionResult {
            ok: false,
            refused: true,
            message: e,
        };
    }
    if !which_exists("systemctl") {
        return ActionResult {
            ok: false,
            refused: false,
            message: "systemctl not found.".into(),
        };
    }
    let act = if enabled { "enable" } else { "disable" };
    match Command::new("systemctl")
        .args(["--user", act, "--now", TIMER_UNIT])
        .output()
    {
        Ok(o) if o.status.success() => ActionResult {
            ok: true,
            refused: false,
            message: format!(
                "Background System Check timer {}.",
                if enabled { "enabled" } else { "disabled" }
            ),
        },
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            ActionResult {
                ok: false,
                refused: false,
                message: if err.is_empty() {
                    "Failed to update timer.".into()
                } else {
                    err
                },
            }
        }
        Err(e) => ActionResult {
            ok: false,
            refused: false,
            message: format!("Failed to update timer: {e}"),
        },
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WatchdogResult {
    pub skipped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub found: usize,
    pub closed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

pub fn run_watchdog(dry_run: bool, fullscreen_override: Option<bool>) -> WatchdogResult {
    let cfg = settings::load();
    let fs = fullscreen_override.unwrap_or_else(fullscreen_game_active);
    if fs {
        return WatchdogResult {
            skipped: true,
            reason: Some("Fullscreen game active".into()),
            found: 0,
            closed: 0,
            mode: None,
            message: None,
        };
    }

    let idle_min = cfg
        .get("idle_minutes")
        .and_then(|v| v.as_i64())
        .unwrap_or(30);
    let mode = cfg
        .get("watchdog_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("notify")
        .to_string();

    let scan_res = processes::scan_with(None, None, Some(idle_min), None, None, 200);
    let mut candidates = scan_res.stuck_gpu;
    candidates.extend(scan_res.orphans);

    if candidates.is_empty() {
        return WatchdogResult {
            skipped: false,
            reason: None,
            found: 0,
            closed: 0,
            mode: Some(mode),
            message: None,
        };
    }

    let mut closed = 0usize;
    if mode == "autoclose" && !dry_run && safety::gate(false).is_none() {
        for item in &candidates {
            if processes::close_cleanly(item.pid, None, None).ok {
                closed += 1;
            }
        }
        return WatchdogResult {
            skipped: false,
            reason: None,
            found: candidates.len(),
            closed,
            mode: Some(mode),
            message: None,
        };
    }

    let names: Vec<&str> = candidates.iter().take(3).map(|c| c.name.as_str()).collect();
    let msg = format!(
        "{} idle hidden GPU/game process(es) detected: {}",
        candidates.len(),
        names.join(", ")
    );
    if !dry_run && !sysroot::is_mocked() && which_exists("notify-send") {
        crate::i18n::reload();
        let app_arg = format!("--app-name={}", crate::i18n::tr("System Check"));
        let summary = crate::i18n::tr("System Check advisory");
        let body = crate::i18n::watchdog_advisory_tr(candidates.len(), &names);
        let _ = Command::new("notify-send")
            .args([
                &app_arg,
                "--icon=nfua-syscheck",
                summary,
                &body,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    if safety::can_write_config(&settings::history_path()) {
        let mut rec = Map::new();
        rec.insert(
            "action".into(),
            json!(if mode == "notify" { "notify" } else { "dry_run" }),
        );
        rec.insert("found".into(), json!(candidates.len()));
        let apps: Vec<&str> = candidates.iter().take(10).map(|c| c.name.as_str()).collect();
        rec.insert("apps".into(), json!(apps));
        settings::append_history(rec);
    }

    WatchdogResult {
        skipped: false,
        reason: None,
        found: candidates.len(),
        closed,
        mode: Some(mode),
        message: Some(msg),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PreflightItem {
    pub id: String,
    pub severity: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreflightResult {
    pub ok: bool,
    pub elapsed_ms: f64,
    pub critical: Vec<PreflightItem>,
    pub advisories: Vec<PreflightItem>,
    pub summary: String,
}

/// Fast `<= 0.25s` preflight check for `nfua-syscheck --preflight --json` (used by Game Mode `Win+G`).
pub fn preflight() -> PreflightResult {
    let t0 = Instant::now();
    let mut critical = Vec::new();
    let mut advisories = Vec::new();

    // 1. Disk / and /boot/efi critical space check (<1 ms)
    for (mp, min_mb, label) in [
        ("/", 500u64, "Root filesystem (/)"),
        ("/boot/efi", 20u64, "EFI partition (/boot/efi)"),
    ] {
        if let Some(ds) = storage_mem::disk_space(mp) {
            if ds.free_mb < min_mb || ds.used_pct >= 96.0 {
                let suffix = mp.trim_matches('/').replace('/', "_");
                let id = format!(
                    "disk_low_{}",
                    if suffix.is_empty() { "root" } else { &suffix }
                );
                critical.push(PreflightItem {
                    id,
                    severity: "critical".into(),
                    title: format!("{label} critically low ({} MB free)", ds.free_mb),
                });
            }
        }
    }

    // 2. Wake-free DRM VRAM RAS / mock kernel Xid check (<2 ms)
    for card in sysroot::listdir("/sys/class/drm") {
        if !card.starts_with("card") || card.contains('-') {
            continue;
        }
        let rt = gpu_display::card_runtime_status(&card);
        if gpu_display::is_asleep_power_state(rt.as_deref()) {
            continue;
        }
        if let Some(ue) = sysroot::read_text(&format!("/sys/class/drm/{card}/device/ras/ue_count"))
        {
            if let Ok(v) = ue.parse::<u64>() {
                if v > 0 {
                    critical.push(PreflightItem {
                        id: format!("vram_ras_{card}"),
                        severity: "critical".into(),
                        title: format!("{card} reported {ue} uncorrectable VRAM error(s)"),
                    });
                }
            }
        }
    }
    if let Some(mock_klog) = sysroot::read_text("/var/log/kern_errors.log") {
        if mock_klog.to_ascii_lowercase().contains("xid") {
            critical.push(PreflightItem {
                id: "gpu_xid".into(),
                severity: "critical".into(),
                title: "Active GPU Xid error logged".into(),
            });
        }
    }

    // 3. Fast Dummy Output audio check (bounded to <= 80 ms)
    if let Some(mock_sink) = sysroot::read_text("/run/user/1000/syscheck_audio_sink") {
        let low = mock_sink.to_ascii_lowercase();
        if low.contains("auto_null") || low.contains("dummy") {
            advisories.push(PreflightItem {
                id: "audio_dummy".into(),
                severity: "warning".into(),
                title: "Audio output is Dummy Output (auto_null)".into(),
            });
        }
    } else if !sysroot::is_mocked() && which_exists("pactl") {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let out = Command::new("pactl")
                .arg("get-default-sink")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
            let _ = tx.send(out);
        });
        if let Ok(Some(sink)) = rx.recv_timeout(Duration::from_millis(80)) {
            let low = sink.to_ascii_lowercase();
            if low.contains("auto_null") || low.contains("dummy") {
                advisories.push(PreflightItem {
                    id: "audio_dummy".into(),
                    severity: "warning".into(),
                    title: "Audio output is Dummy Output (auto_null)".into(),
                });
            }
        }
    }

    // 4. Fast check for orphaned Wine/Proton helpers (0 ms sleep, no X11/D-Bus calls)
    if t0.elapsed() < Duration::from_millis(160) {
        let empty = HashSet::new();
        let proc_res = processes::scan_with(Some(&empty), Some(&empty), None, None, Some(false), 0);
        let n_orph = proc_res.orphans.len();
        if n_orph > 0 {
            advisories.push(PreflightItem {
                id: "wine_orphans".into(),
                severity: "warning".into(),
                title: format!("{n_orph} orphaned Wine/Proton helper(s) idle in background"),
            });
        }
    }

    let elapsed_ms = ((t0.elapsed().as_secs_f64() * 1000.0) * 100.0).round() / 100.0;
    let titles: Vec<&str> = critical
        .iter()
        .chain(advisories.iter())
        .take(3)
        .map(|it| it.title.as_str())
        .collect();
    let summary = if titles.is_empty() {
        "All preflight checks OK".into()
    } else {
        titles.join("; ")
    };

    PreflightResult {
        ok: critical.is_empty(),
        elapsed_ms,
        critical,
        advisories,
        summary,
    }
}
