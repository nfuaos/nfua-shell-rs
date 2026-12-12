//! Pure, testable Esports Latency Grade (`S+`..`C`) scoring engine and live system probe.
//!
//! Audits six low-latency pillars without modifying any system state:
//! 1. Uncomposited Direct Scanout (`0-frame` compositor queue)
//! 2. Fastest Display Sync Pinning (`__GL_SYNC_DISPLAY_DEVICE` / `60-nfua-display-sync.conf` + Hz)
//! 3. Idle RAM Footprint (`/proc/meminfo` + desktop shell RSS)
//! 4. Zero Telemetry / Phone-Home Timers (active background timer audit)
//! 5. CPU Governor & Timer Readiness (`scaling_governor`, EPP, clocksource)
//! 6. High-Rate Mouse & Input Readiness (`nfua-scroll`, `nfua-wm`, X11 flat 1:1 accel)

use crate::{checkup, gpu_display, sysroot};
use nfua_common_rs::paths::{self, XdgKind};
use serde::Serialize;
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

pub const SYNC_DROPIN_NAME: &str = "60-nfua-display-sync.conf";
pub const MIXED_HZ_THRESHOLD: f64 = 10.0;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Grade {
    #[serde(rename = "S+")]
    SPlus,
    S,
    A,
    B,
    C,
}

impl Grade {
    pub fn as_str(self) -> &'static str {
        match self {
            Grade::SPlus => "S+",
            Grade::S => "S",
            Grade::A => "A",
            Grade::B => "B",
            Grade::C => "C",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Grade::SPlus => "Esports Ultra-Low Latency",
            Grade::S => "Competitive Low Latency",
            Grade::A => "Gaming Ready",
            Grade::B => "Standard Desktop",
            Grade::C => "High-Latency Stack",
        }
    }

    pub fn from_score(score: u8) -> Self {
        match score {
            95..=100 => Grade::SPlus,
            85..=94 => Grade::S,
            70..=84 => Grade::A,
            50..=69 => Grade::B,
            _ => Grade::C,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckState {
    Pass,
    Warn,
    Fail,
}

impl CheckState {
    pub fn pill(self) -> &'static str {
        match self {
            CheckState::Pass => "PASS",
            CheckState::Warn => "WARN",
            CheckState::Fail => "FAIL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LatencyCheck {
    pub id: &'static str,
    pub title: &'static str,
    pub state: CheckState,
    pub points: u8,
    pub max_points: u8,
    pub metric: String,
    pub detail: String,
    pub advice: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EsportsGradeReport {
    pub grade: Grade,
    pub score: u8,
    pub headline: String,
    pub compositor_queue_frames: u8,
    pub primary_hz: Option<u32>,
    pub shell_rss_mb: Option<u32>,
    pub active_timers: usize,
    pub telemetry_timers: usize,
    pub governor: String,
    pub checks: Vec<LatencyCheck>,
}

/// Pure inputs consumed by [`evaluate`]. Allows deterministic unit tests for every tier.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EsportsInputs {
    pub compositor_on: Option<bool>,
    pub wm_name: Option<String>,
    pub primary_output: Option<String>,
    pub primary_hz: Option<f64>,
    pub primary_max_hz: Option<f64>,
    pub is_mixed_hz: bool,
    pub fastest_output: Option<String>,
    pub fastest_hz: Option<f64>,
    pub sync_env_device: Option<String>,
    pub sync_conf_device: Option<String>,
    pub mem_total_mb: Option<u64>,
    pub mem_avail_mb: Option<u64>,
    pub shell_rss_mb: Option<f64>,
    pub shell_proc_count: usize,
    pub active_timers: Option<usize>,
    pub telemetry_timers: Vec<String>,
    pub governor: Option<String>,
    pub epp: Option<String>,
    pub scaling_driver: Option<String>,
    pub clocksource: Option<String>,
    pub scroll_daemon_active: Option<bool>,
    pub scroll_factor: Option<u32>,
    /// `(device_name, flat_accel_profile, accel_speed)`
    pub pointer_devices: Vec<(String, bool, f64)>,
}

fn check_direct_scanout(input: &EsportsInputs) -> (LatencyCheck, u8) {
    let max_points = 25;
    let wm_tag = input
        .wm_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("X11 WM");

    match input.compositor_on {
        Some(false) => (
            LatencyCheck {
                id: "direct_scanout",
                title: "Uncomposited Direct Scanout",
                state: CheckState::Pass,
                points: max_points,
                max_points,
                metric: format!("0-frame queue · {wm_tag}"),
                detail: format!(
                    "Compositor is OFF ({wm_tag}) — frames bypass compositor queuing for direct scanout."
                ),
                advice: String::new(),
            },
            0,
        ),
        None if input.wm_name.as_deref() == Some("nfua-wm") => (
            LatencyCheck {
                id: "direct_scanout",
                title: "Uncomposited Direct Scanout",
                state: CheckState::Pass,
                points: max_points,
                max_points,
                metric: "0-frame queue · nfua-wm".into(),
                detail: "nfua-wm runs strictly uncomposited with 0-frame scanout latency.".into(),
                advice: String::new(),
            },
            0,
        ),
        None => (
            LatencyCheck {
                id: "direct_scanout",
                title: "Uncomposited Direct Scanout",
                state: CheckState::Warn,
                points: 14,
                max_points,
                metric: "Unverified (no X11)".into(),
                detail: "No X11 display connection available to verify _NET_WM_CM selection.".into(),
                advice: "Run inside your desktop session to confirm 0-frame uncomposited scanout."
                    .into(),
            },
            0,
        ),
        Some(true) => (
            LatencyCheck {
                id: "direct_scanout",
                title: "Uncomposited Direct Scanout",
                state: CheckState::Fail,
                points: 0,
                max_points,
                metric: format!("Compositor ON · >=1-frame queue ({wm_tag})"),
                detail: "An X11 compositor is active, adding frame buffering delay before scanout."
                    .into(),
                advice: "Disable desktop compositing (F12) or switch to nfua-wm for 0-frame scanout."
                    .into(),
            },
            1,
        ),
    }
}

fn check_display_sync(input: &EsportsInputs) -> LatencyCheck {
    let max_points = 15;
    let pinned_dev = input
        .sync_env_device
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| input.sync_conf_device.as_deref().filter(|s| !s.is_empty()));
    let pin_src = if input.sync_env_device.as_deref().is_some_and(|s| !s.is_empty()) {
        "__GL_SYNC_DISPLAY_DEVICE"
    } else {
        SYNC_DROPIN_NAME
    };

    let hz = input.primary_hz.or(input.fastest_hz);
    let at_max = match (input.primary_hz, input.primary_max_hz) {
        (Some(cur), Some(mx)) => (mx - cur) <= 1.0,
        _ => true,
    };

    if input.is_mixed_hz {
        let fast_name = input.fastest_output.as_deref().unwrap_or("");
        let matches_fastest = pinned_dev.is_some_and(|p| fast_name.is_empty() || p == fast_name);
        if matches_fastest && at_max && hz.is_some_and(|h| h >= 120.0) {
            let dev = pinned_dev.unwrap_or("primary");
            let hz_val = hz.unwrap_or(0.0);
            return LatencyCheck {
                id: "display_sync",
                title: "Fastest Display Sync Pinning",
                state: CheckState::Pass,
                points: 15,
                max_points,
                metric: format!("{dev} @ {hz_val:.0} Hz pinned"),
                detail: format!(
                    "Mixed-Hz sync pinned via {pin_src} to fastest output {dev} ({hz_val:.0} Hz)."
                ),
                advice: String::new(),
            };
        }
        if matches_fastest && at_max {
            let dev = pinned_dev.unwrap_or("primary");
            return LatencyCheck {
                id: "display_sync",
                title: "Fastest Display Sync Pinning",
                state: CheckState::Pass,
                points: 12,
                max_points,
                metric: format!("{dev} pinned ({:.0} Hz)", hz.unwrap_or(60.0)),
                detail: format!("Mixed-Hz sync pinned via {pin_src} to {dev}."),
                advice: "Upgrade primary output to 120+ Hz for optimal frame intervals.".into(),
            };
        }
        let target = if fast_name.is_empty() {
            "fastest display"
        } else {
            fast_name
        };
        return LatencyCheck {
            id: "display_sync",
            title: "Fastest Display Sync Pinning",
            state: CheckState::Warn,
            points: 4,
            max_points,
            metric: "Mixed-Hz unpinned".into(),
            detail: format!(
                "Mixed monitor refresh rates active without __GL_SYNC_DISPLAY_DEVICE={target}."
            ),
            advice: format!(
                "Enable Display Sync Pinning in Settings to generate ~/.config/environment.d/{SYNC_DROPIN_NAME}."
            ),
        };
    }

    if let Some(cur_hz) = hz {
        if !at_max {
            let mx = input.primary_max_hz.unwrap_or(cur_hz);
            let pts = if cur_hz >= 120.0 { 12 } else { 7 };
            return LatencyCheck {
                id: "display_sync",
                title: "Fastest Display Sync Pinning",
                state: CheckState::Warn,
                points: pts,
                max_points,
                metric: format!("{cur_hz:.0} Hz (max {mx:.0} Hz)"),
                detail: format!(
                    "Primary display runs at {cur_hz:.0} Hz below its {mx:.0} Hz capability."
                ),
                advice: format!("Raise primary monitor refresh rate to {mx:.0} Hz in Display Settings."),
            };
        }
        if cur_hz >= 120.0 {
            let pin_tag = pinned_dev
                .map(|d| format!("{d} · {pin_src} · "))
                .unwrap_or_default();
            return LatencyCheck {
                id: "display_sync",
                title: "Fastest Display Sync Pinning",
                state: CheckState::Pass,
                points: 15,
                max_points,
                metric: format!("{pin_tag}{cur_hz:.0} Hz native sync"),
                detail: format!(
                    "Primary output locked at peak {cur_hz:.0} Hz with zero mixed-Hz sync contention."
                ),
                advice: String::new(),
            };
        }
        if cur_hz >= 60.0 {
            let pts = if pinned_dev.is_some() { 13 } else { 11 };
            return LatencyCheck {
                id: "display_sync",
                title: "Fastest Display Sync Pinning",
                state: if pinned_dev.is_some() {
                    CheckState::Pass
                } else {
                    CheckState::Warn
                },
                points: pts,
                max_points,
                metric: format!("{cur_hz:.0} Hz sync"),
                detail: format!("Display running at {cur_hz:.0} Hz (16.7 ms scanout interval)."),
                advice: "120+ Hz display cuts scanout frame latency in half.".into(),
            };
        }
        return LatencyCheck {
            id: "display_sync",
            title: "Fastest Display Sync Pinning",
            state: CheckState::Fail,
            points: 4,
            max_points,
            metric: format!("{cur_hz:.0} Hz low refresh"),
            detail: format!("Primary refresh rate is {cur_hz:.0} Hz (<60 Hz)."),
            advice: "Select the highest supported refresh mode in Display Settings.".into(),
        };
    }

    if let Some(dev) = pinned_dev {
        return LatencyCheck {
            id: "display_sync",
            title: "Fastest Display Sync Pinning",
            state: CheckState::Pass,
            points: 12,
            max_points,
            metric: format!("{dev} pinned ({pin_src})"),
            detail: format!("{pin_src} pins GPU sync to {dev}; RandR rate unqueried."),
            advice: String::new(),
        };
    }

    LatencyCheck {
        id: "display_sync",
        title: "Fastest Display Sync Pinning",
        state: CheckState::Warn,
        points: 8,
        max_points,
        metric: "Headless / unverified".into(),
        detail: "No RandR output or 60-nfua-display-sync.conf drop-in detected.".into(),
        advice: "Check Display Settings in an active X11 session.".into(),
    }
}

fn check_idle_ram(input: &EsportsInputs) -> LatencyCheck {
    let max_points = 15;
    let avail_pct = match (input.mem_total_mb, input.mem_avail_mb) {
        (Some(tot), Some(avail)) if tot > 0 => Some((avail as f64 / tot as f64) * 100.0),
        _ => None,
    };
    let mem_tail = match (input.mem_total_mb, input.mem_avail_mb) {
        (Some(tot), Some(avail)) if tot > 0 => format!(
            " · {:.1}/{:.0} GB free",
            avail as f64 / 1024.0,
            tot as f64 / 1024.0
        ),
        _ => String::new(),
    };

    if let Some(rss_mb) = input.shell_rss_mb {
        let low_headroom = avail_pct.is_some_and(|p| p < 20.0)
            || input.mem_avail_mb.is_some_and(|a| a < 1024);
        if rss_mb <= 1024.0 && !low_headroom {
            return LatencyCheck {
                id: "idle_ram",
                title: "Idle RAM Footprint",
                state: CheckState::Pass,
                points: 15,
                max_points,
                metric: format!("{rss_mb:.0} MB shell RSS{mem_tail}"),
                detail: format!(
                    "Ultra-lean NFUA shell ({} processes totaling {rss_mb:.0} MB RSS){mem_tail}.",
                    input.shell_proc_count.max(1)
                ),
                advice: String::new(),
            };
        }
        if rss_mb <= 1600.0 && !low_headroom {
            return LatencyCheck {
                id: "idle_ram",
                title: "Idle RAM Footprint",
                state: CheckState::Pass,
                points: 11,
                max_points,
                metric: format!("{rss_mb:.0} MB shell RSS{mem_tail}"),
                detail: format!(
                    "Desktop shell uses {rss_mb:.0} MB RSS across {} processes{mem_tail}.",
                    input.shell_proc_count.max(1)
                ),
                advice: String::new(),
            };
        }
        let pts = if rss_mb <= 2400.0 && !low_headroom {
            7
        } else {
            3
        };
        let state = if pts >= 7 {
            CheckState::Warn
        } else {
            CheckState::Fail
        };
        return LatencyCheck {
            id: "idle_ram",
            title: "Idle RAM Footprint",
            state,
            points: pts,
            max_points,
            metric: format!("{rss_mb:.0} MB shell RSS{mem_tail}"),
            detail: format!("Elevated memory footprint ({rss_mb:.0} MB shell RSS{mem_tail})."),
            advice: "Close background apps or heavy services before competitive play.".into(),
        };
    }

    if let (Some(tot), Some(avail)) = (input.mem_total_mb, input.mem_avail_mb) {
        if tot > 0 {
            let used = tot.saturating_sub(avail);
            let used_pct = (used as f64 / tot as f64) * 100.0;
            if used_pct <= 40.0 || used <= 2048 {
                return LatencyCheck {
                    id: "idle_ram",
                    title: "Idle RAM Footprint",
                    state: CheckState::Pass,
                    points: 15,
                    max_points,
                    metric: format!("{used} MB used ({used_pct:.0}%)"),
                    detail: format!("{avail} MB available of {tot} MB total RAM."),
                    advice: String::new(),
                };
            }
            if used_pct <= 65.0 {
                return LatencyCheck {
                    id: "idle_ram",
                    title: "Idle RAM Footprint",
                    state: CheckState::Pass,
                    points: 11,
                    max_points,
                    metric: format!("{used} MB used ({used_pct:.0}%)"),
                    detail: format!("{avail} MB available of {tot} MB total RAM."),
                    advice: String::new(),
                };
            }
            if used_pct <= 82.0 {
                return LatencyCheck {
                    id: "idle_ram",
                    title: "Idle RAM Footprint",
                    state: CheckState::Warn,
                    points: 7,
                    max_points,
                    metric: format!("{used} MB used ({used_pct:.0}%)"),
                    detail: format!("High RAM occupancy ({used_pct:.0}% used, {avail} MB free)."),
                    advice: "Free memory headroom to avoid page-reclaim stalls.".into(),
                };
            }
            return LatencyCheck {
                id: "idle_ram",
                title: "Idle RAM Footprint",
                state: CheckState::Fail,
                points: 3,
                max_points,
                metric: format!("{used} MB used ({used_pct:.0}%)"),
                detail: format!("Low free memory ({avail} MB free of {tot} MB)."),
                advice: "Close memory-heavy background apps immediately.".into(),
            };
        }
    }

    LatencyCheck {
        id: "idle_ram",
        title: "Idle RAM Footprint",
        state: CheckState::Warn,
        points: 5,
        max_points,
        metric: "Meminfo unavailable".into(),
        detail: "Could not read /proc/meminfo.".into(),
        advice: "Verify /proc is mounted.".into(),
    }
}

fn check_zero_telemetry(input: &EsportsInputs) -> LatencyCheck {
    let max_points = 15;
    if !input.telemetry_timers.is_empty() {
        let n = input.telemetry_timers.len();
        let pts = if n == 1 { 4 } else { 0 };
        let list = input
            .telemetry_timers
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        return LatencyCheck {
            id: "zero_telemetry",
            title: "Zero Telemetry / Phone-Home",
            state: CheckState::Fail,
            points: pts,
            max_points,
            metric: format!("{n} telemetry timer(s): {list}"),
            detail: format!("Phone-home / auto-update timer(s) active: {list}."),
            advice: format!("Disable background phone-home timers ({list})."),
        };
    }

    match input.active_timers {
        Some(n) if n <= 16 => LatencyCheck {
            id: "zero_telemetry",
            title: "Zero Telemetry / Phone-Home",
            state: CheckState::Pass,
            points: 15,
            max_points,
            metric: format!("0 telemetry · {n} background timers"),
            detail: format!("0 telemetry/phone-home units; {n} clean maintenance timers."),
            advice: String::new(),
        },
        Some(n) if n <= 24 => LatencyCheck {
            id: "zero_telemetry",
            title: "Zero Telemetry / Phone-Home",
            state: CheckState::Warn,
            points: 11,
            max_points,
            metric: format!("0 telemetry · {n} timers"),
            detail: format!("No telemetry timers active, though {n} background timers are scheduled."),
            advice: "Disable non-essential periodic timers to minimize background wakeups.".into(),
        },
        Some(n) => LatencyCheck {
            id: "zero_telemetry",
            title: "Zero Telemetry / Phone-Home",
            state: CheckState::Warn,
            points: 7,
            max_points,
            metric: format!("0 telemetry · {n} timers (heavy)"),
            detail: format!("{n} active background timers may cause periodic scheduler jitter."),
            advice: "Audit active systemd timers and disable unused scheduled tasks.".into(),
        },
        None => LatencyCheck {
            id: "zero_telemetry",
            title: "Zero Telemetry / Phone-Home",
            state: CheckState::Warn,
            points: 10,
            max_points,
            metric: "Timers unverified".into(),
            detail: "Systemd timer state could not be queried in this environment.".into(),
            advice: "Run in a systemd session to audit active background timers.".into(),
        },
    }
}

fn check_cpu_governor(input: &EsportsInputs) -> LatencyCheck {
    let max_points = 15;
    let gov = input.governor.as_deref().unwrap_or("").trim();
    let epp = input.epp.as_deref().unwrap_or("").trim();
    let drv = input.scaling_driver.as_deref().unwrap_or("").trim();
    let clk = input.clocksource.as_deref().unwrap_or("").trim();

    let clk_pts: u8 = match clk {
        "tsc" => 3,
        "" => 2,
        _ => 0,
    };

    let (gov_pts, gov_label, note, tip) = match gov {
        "performance" => (
            12u8,
            "performance".to_string(),
            "CPU pinned to performance governor (zero frequency ramp delay).".to_string(),
            String::new(),
        ),
        "powersave" if epp == "performance" => (
            12u8,
            "powersave (EPP: performance)".to_string(),
            "Hardware P-state driver runs at EPP=performance.".to_string(),
            String::new(),
        ),
        "schedutil" | "ondemand" => (
            10u8,
            gov.to_string(),
            format!("CPU uses {gov} dynamic scaling."),
            "Switch scaling_governor to performance for tournament consistency.".into(),
        ),
        "powersave"
            if (drv.starts_with("amd-pstate") || drv.starts_with("intel_pstate"))
                && (epp == "balance_performance" || epp == "default" || epp.is_empty()) =>
        {
            (
                8u8,
                if epp.is_empty() {
                    format!("powersave ({drv})")
                } else {
                    format!("powersave (EPP: {epp})")
                },
                format!("Active {drv} powersave with EPP={epp}; slight frequency ramp latency."),
                "Set scaling_governor=performance or EPP=performance for lowest latency.".into(),
            )
        }
        "powersave" => (
            4u8,
            if epp.is_empty() {
                "powersave".into()
            } else {
                format!("powersave (EPP: {epp})")
            },
            "CPU governor is throttling clocks in powersave mode.".into(),
            "Switch /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor to performance.".into(),
        ),
        "" if clk == "tsc" => (
            10u8,
            "fixed / no cpufreq".into(),
            "No cpufreq scaling sysfs (fixed BIOS clock) with monotonic TSC clocksource.".into(),
            String::new(),
        ),
        "" => (
            5u8,
            "unavailable".into(),
            "CPU frequency governor sysfs unavailable.".into(),
            "Verify cpufreq kernel driver or fixed BIOS frequency.".into(),
        ),
        other => (
            6u8,
            other.to_string(),
            format!("Non-standard CPU governor: {other}."),
            "Use performance governor for predictable frame times.".into(),
        ),
    };

    let points = (gov_pts + clk_pts).min(max_points);
    let state = if points >= 12 {
        CheckState::Pass
    } else if points >= 8 {
        CheckState::Warn
    } else {
        CheckState::Fail
    };
    let clk_label = if clk.is_empty() { "unknown" } else { clk };
    let mut full_tip = tip;
    if !clk.is_empty() && clk != "tsc" {
        if !full_tip.is_empty() {
            full_tip.push(' ');
        }
        full_tip.push_str(&format!(
            "Clocksource is {clk} (prefer tsc for lowest syscall/timer overhead)."
        ));
    }

    LatencyCheck {
        id: "cpu_governor",
        title: "CPU Governor & Timer Readiness",
        state,
        points,
        max_points,
        metric: format!("{gov_label} · clock: {clk_label}"),
        detail: note,
        advice: full_tip,
    }
}

fn check_input_readiness(input: &EsportsInputs) -> LatencyCheck {
    let max_points = 15;
    let wm_is_nfua = input.wm_name.as_deref() == Some("nfua-wm");
    let wm_pts: u8 = if wm_is_nfua {
        5
    } else if input.compositor_on == Some(false) {
        3
    } else {
        0
    };

    let scroll_pts: u8 = match input.scroll_daemon_active {
        Some(true) => 5,
        None => 2,
        Some(false) => 0,
    };

    let (mouse_pts, mouse_tag, mouse_tip) = if input.pointer_devices.is_empty() {
        (
            3u8,
            "pointer unqueried".to_string(),
            "Connect an X11 mouse to verify 1:1 flat acceleration.".to_string(),
        )
    } else {
        let all_flat = input.pointer_devices.iter().all(|(_, flat, _)| *flat);
        let all_zero_speed = input
            .pointer_devices
            .iter()
            .all(|(_, _, spd)| spd.abs() < 0.005);
        if all_flat && all_zero_speed {
            (5u8, "Flat 1:1 (0.00)".to_string(), String::new())
        } else if all_flat {
            (
                3u8,
                "Flat (non-zero speed)".to_string(),
                "Set mouse pointer speed to 0.00 for true 1:1 raw tracking.".into(),
            )
        } else {
            (
                0u8,
                "Adaptive accel ON".to_string(),
                "Switch libinput pointer profile to Flat (0, 1) and speed 0.00.".into(),
            )
        }
    };

    let points = (wm_pts + scroll_pts + mouse_pts).min(max_points);
    let state = if points >= 12 {
        CheckState::Pass
    } else if points >= 7 {
        CheckState::Warn
    } else {
        CheckState::Fail
    };

    let wm_lbl = if wm_is_nfua {
        "nfua-wm"
    } else {
        input.wm_name.as_deref().unwrap_or("WM unknown")
    };
    let scroll_lbl = match (input.scroll_daemon_active, input.scroll_factor) {
        (Some(true), Some(f)) => format!("nfua-scroll ({f}x)"),
        (Some(true), None) => "nfua-scroll".to_string(),
        (Some(false), _) => "nfua-scroll off".to_string(),
        (None, _) => "nfua-scroll n/a".to_string(),
    };

    let mut tips = Vec::new();
    if !wm_is_nfua {
        tips.push("Run nfua-wm for 0-frame hardware cursor sprite latency.".to_string());
    }
    if input.scroll_daemon_active == Some(false) {
        tips.push("Start nfua-scroll-watch for deterministic wheel notches.".to_string());
    }
    if !mouse_tip.is_empty() {
        tips.push(mouse_tip);
    }

    LatencyCheck {
        id: "input_readiness",
        title: "High-Rate Mouse & Input Readiness",
        state,
        points,
        max_points,
        metric: format!("{wm_lbl} · {scroll_lbl} · {mouse_tag}"),
        detail: format!(
            "WM: {wm_lbl} · Scroll helper: {scroll_lbl} · Pointer curve: {mouse_tag}."
        ),
        advice: tips.join(" "),
    }
}

/// Pure deterministic Esports Latency Grade evaluator (`S+`..`C`, `0..=100`).
pub fn evaluate(input: &EsportsInputs) -> EsportsGradeReport {
    let (c_scanout, queue_frames) = check_direct_scanout(input);
    let c_sync = check_display_sync(input);
    let c_ram = check_idle_ram(input);
    let c_telemetry = check_zero_telemetry(input);
    let c_cpu = check_cpu_governor(input);
    let c_input = check_input_readiness(input);

    let checks = vec![c_scanout, c_sync, c_ram, c_telemetry, c_cpu, c_input];
    let total_pts: u16 = checks.iter().map(|c| u16::from(c.points)).sum();
    let score = total_pts.min(100) as u8;
    let grade = Grade::from_score(score);

    let headline = format!(
        "Grade {} ({}/100) — {} · {}-frame compositor queue",
        grade.as_str(),
        score,
        grade.title(),
        queue_frames
    );

    let primary_hz = input
        .primary_hz
        .or(input.fastest_hz)
        .filter(|h| h.is_finite() && *h > 0.0)
        .map(|h| h.round() as u32);
    let shell_rss_mb = input
        .shell_rss_mb
        .filter(|m| m.is_finite() && *m >= 0.0)
        .map(|m| m.round() as u32);
    let governor = input
        .governor
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into());

    EsportsGradeReport {
        grade,
        score,
        headline,
        compositor_queue_frames: queue_frames,
        primary_hz,
        shell_rss_mb,
        active_timers: input.active_timers.unwrap_or(0),
        telemetry_timers: input.telemetry_timers.len(),
        governor,
        checks,
    }
}

/// Parse `__GL_SYNC_DISPLAY_DEVICE=<OUT>` from `60-nfua-display-sync.conf` contents.
pub fn parse_sync_dropin_device(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(val) = t.strip_prefix("__GL_SYNC_DISPLAY_DEVICE=") {
            let clean = val.trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    None
}

fn read_sync_conf_device() -> Option<String> {
    if sysroot::is_mocked() {
        for cand in [
            "/etc/xdg/environment.d/60-nfua-display-sync.conf",
            "/home/user/.config/environment.d/60-nfua-display-sync.conf",
        ] {
            if let Some(raw) = sysroot::read_text(cand) {
                if let Some(dev) = parse_sync_dropin_device(&raw) {
                    return Some(dev);
                }
            }
        }
        if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
            let p = PathBuf::from(xdg).join("environment.d").join(SYNC_DROPIN_NAME);
            if p.starts_with(sysroot::root()) || p.starts_with(env::temp_dir()) {
                if let Ok(raw) = fs::read_to_string(&p) {
                    if let Some(dev) = parse_sync_dropin_device(&raw) {
                        return Some(dev);
                    }
                }
            }
        }
        return None;
    }
    let p = paths::xdg_base(XdgKind::Config)
        .join("environment.d")
        .join(SYNC_DROPIN_NAME);
    let raw = fs::read_to_string(p).ok()?;
    parse_sync_dropin_device(&raw)
}

fn query_x11_wm_compositor() -> (Option<bool>, Option<String>) {
    if sysroot::is_mocked() {
        let comp = sysroot::read_text("/etc/nfua/compositor").and_then(|s| match s.as_str() {
            "on" | "1" | "true" => Some(true),
            "off" | "0" | "false" => Some(false),
            _ => None,
        });
        let wm = sysroot::read_text("/etc/nfua/wm_name").filter(|s| !s.is_empty());
        return (comp, wm);
    }
    if env::var("DISPLAY").unwrap_or_default().is_empty() {
        return (None, None);
    }
    let Ok((conn, screen)) = RustConnection::connect(None) else {
        return (None, None);
    };
    let Some(scr) = conn.setup().roots.get(screen) else {
        return (None, None);
    };
    let root = scr.root;
    let atom = |name: &str| {
        conn.intern_atom(false, name.as_bytes())
            .ok()?
            .reply()
            .ok()
            .map(|r| r.atom)
    };
    let composited = atom(&format!("_NET_WM_CM_S{screen}")).and_then(|cm| {
        conn.get_selection_owner(cm)
            .ok()?
            .reply()
            .ok()
            .map(|r| r.owner != 0)
    });
    let wm_name = (|| {
        let check_atom = atom("_NET_SUPPORTING_WM_CHECK")?;
        let name_atom = atom("_NET_WM_NAME")?;
        let check = conn
            .get_property(false, root, check_atom, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let win = check.value32()?.next()?;
        let prop = conn
            .get_property(false, win, name_atom, AtomEnum::ANY, 0, 64)
            .ok()?
            .reply()
            .ok()?;
        let s = String::from_utf8_lossy(&prop.value).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    })();
    (composited, wm_name)
}

fn read_meminfo_and_shell_rss() -> (Option<u64>, Option<u64>, Option<f64>, usize, bool, bool) {
    let mut mem_total_mb = None;
    let mut mem_avail_mb = None;
    if let Some(raw) = sysroot::read_text("/proc/meminfo") {
        let mut mem_free_kb = None;
        let mut buffers_kb = 0u64;
        let mut cached_kb = 0u64;
        for line in raw.lines() {
            let mut it = line.split_whitespace();
            let Some(k) = it.next() else {
                continue;
            };
            let Some(v) = it.next().and_then(|s| s.parse::<u64>().ok()) else {
                continue;
            };
            match k {
                "MemTotal:" => mem_total_mb = Some(v / 1024),
                "MemAvailable:" => mem_avail_mb = Some(v / 1024),
                "MemFree:" => mem_free_kb = Some(v),
                "Buffers:" => buffers_kb = v,
                "Cached:" => cached_kb = v,
                _ => {}
            }
        }
        if mem_avail_mb.is_none() {
            if let Some(free) = mem_free_kb {
                mem_avail_mb = Some((free + buffers_kb + cached_kb) / 1024);
            }
        }
    }

    let mut rss_kb = 0u64;
    let mut proc_count = 0usize;
    let mut saw_wm = false;
    let mut saw_scroll = false;

    for entry in sysroot::listdir("/proc") {
        if !entry.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let comm = sysroot::read_text(&format!("/proc/{entry}/comm")).unwrap_or_default();
        if comm == "nfua-wm" {
            saw_wm = true;
        }
        if comm.starts_with("nfua-scroll") {
            saw_scroll = true;
        }
        if !comm.starts_with("nfua-")
            || comm.starts_with("nfua-syscheck")
            || comm.starts_with("nfua-bench")
        {
            continue;
        }
        if let Some(status) = sysroot::read_text(&format!("/proc/{entry}/status")) {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    if let Some(kb) = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        rss_kb += kb;
                        proc_count += 1;
                    }
                    break;
                }
            }
        }
    }

    let shell_rss_mb = if proc_count > 0 {
        Some((rss_kb as f64 / 1024.0 * 10.0).round() / 10.0)
    } else {
        None
    };

    (
        mem_total_mb,
        mem_avail_mb,
        shell_rss_mb,
        proc_count,
        saw_wm,
        saw_scroll,
    )
}

pub fn is_telemetry_timer(unit_name: &str) -> bool {
    let low = unit_name.to_ascii_lowercase();
    TELEMETRY_PATTERNS.iter().any(|pat| low.contains(pat))
}

fn parse_timer_units(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(unit) = t
            .split_whitespace()
            .find(|tok| tok.ends_with(".timer"))
        {
            out.push(unit.to_string());
        }
    }
    out
}

fn query_timers() -> (Option<usize>, Vec<String>) {
    if sysroot::is_mocked() {
        let mut units = BTreeSet::new();
        let mut found_dir = false;
        for dir in [
            "/etc/systemd/system/timers.target.wants",
            "/lib/systemd/system/timers.target.wants",
            "/home/user/.config/systemd/user/timers.target.wants",
        ] {
            if sysroot::is_dir(dir) {
                found_dir = true;
                for name in sysroot::listdir(dir) {
                    if name.ends_with(".timer") {
                        let mask = sysroot::readlink(&format!("/etc/systemd/system/{name}"));
                        if mask != "/dev/null" {
                            units.insert(name);
                        }
                    }
                }
            }
        }
        if !found_dir {
            return (None, Vec::new());
        }
        let telemetry = units
            .iter()
            .filter(|u| is_telemetry_timer(u))
            .cloned()
            .collect();
        return (Some(units.len()), telemetry);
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
                let txt = String::from_utf8_lossy(&out.stdout);
                for u in parse_timer_units(&txt) {
                    units.insert(u);
                }
            }
        }
    }
    if !any_ok {
        return (None, Vec::new());
    }
    let telemetry = units
        .iter()
        .filter(|u| is_telemetry_timer(u))
        .cloned()
        .collect();
    (Some(units.len()), telemetry)
}

fn query_scroll_daemon(saw_scroll_proc: bool) -> (Option<bool>, Option<u32>) {
    if sysroot::is_mocked() {
        if let Some(raw) = sysroot::read_text("/etc/nfua/scroll-status.json") {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                let en = v
                    .get("settings")
                    .and_then(|s| s.get("enabled"))
                    .and_then(|b| b.as_bool())
                    .unwrap_or(true);
                let fac = v
                    .get("factor")
                    .and_then(|f| f.as_u64())
                    .map(|f| f as u32);
                return (Some(en), fac);
            }
        }
        return (Some(saw_scroll_proc), None);
    }

    if let Ok(out) = Command::new("nfua-scroll")
        .arg("--status")
        .stdin(Stdio::null())
        .output()
    {
        if out.status.success() {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                let enabled = v
                    .get("settings")
                    .and_then(|s| s.get("enabled"))
                    .and_then(|b| b.as_bool())
                    .unwrap_or(true);
                let factor = v
                    .get("factor")
                    .and_then(|f| f.as_u64())
                    .map(|f| f as u32);
                return (Some(enabled), factor);
            }
        }
    }
    (Some(saw_scroll_proc), None)
}

fn query_xinput_pointers() -> Vec<(String, bool, f64)> {
    if sysroot::is_mocked() || env::var("DISPLAY").unwrap_or_default().is_empty() {
        return Vec::new();
    }
    let Ok(list_out) = Command::new("xinput")
        .arg("list")
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !list_out.status.success() {
        return Vec::new();
    }
    let list_txt = String::from_utf8_lossy(&list_out.stdout);
    let mut devs = Vec::new();
    for (id, name) in checkup::parse_xinput_pointers(&list_txt) {
        if let Ok(po) = Command::new("xinput")
            .args(["list-props", &id.to_string()])
            .stdin(Stdio::null())
            .output()
        {
            if po.status.success() {
                let ptxt = String::from_utf8_lossy(&po.stdout);
                if let Some((flat, speed)) = checkup::parse_accel_props(&ptxt) {
                    if !devs.iter().any(|(n, _, _): &(String, bool, f64)| *n == name) {
                        devs.push((name, flat, speed));
                    }
                }
            }
        }
    }
    devs
}

fn which_exists(bin: &str) -> bool {
    let path = env::var("PATH").unwrap_or_default();
    path.split(':')
        .filter(|d| !d.is_empty())
        .any(|d| Path::new(d).join(bin).is_file())
}

/// Live Esports Latency Grade audit over current host (honoring `$NFUA_SYSROOT` / `$NFUA_SYSCHECK_ROOT`).
pub fn audit_live() -> EsportsGradeReport {
    let (mut comp_on, mut wm_name) = query_x11_wm_compositor();
    let (mem_total_mb, mem_avail_mb, shell_rss_mb, shell_proc_count, saw_wm, saw_scroll) =
        read_meminfo_and_shell_rss();
    if wm_name.is_none() && saw_wm {
        wm_name = Some("nfua-wm".into());
        if comp_on.is_none() {
            comp_on = Some(false);
        }
    }
    if comp_on.is_none()
        && !sysroot::is_mocked()
        && wm_name.as_deref() != Some("nfua-wm")
        && which_exists("xfconf-query")
    {
        if let Ok(o) = Command::new("xfconf-query")
            .args(["-c", "xfwm4", "-p", "/general/use_compositing"])
            .stdin(Stdio::null())
            .output()
        {
            if o.status.success() {
                comp_on = Some(
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .eq_ignore_ascii_case("true"),
                );
            }
        }
    }

    let links = gpu_display::display_links();
    let active_disps: Vec<&gpu_display::DisplayInfo> = links
        .displays
        .values()
        .filter(|d| d.width > 0 && d.height > 0 && d.refresh.is_some())
        .collect();
    let primary_disp = active_disps
        .iter()
        .copied()
        .find(|d| d.primary)
        .or_else(|| active_disps.first().copied());
    let fastest_disp = active_disps.iter().copied().max_by(|a, b| {
        a.refresh
            .unwrap_or(0.0)
            .total_cmp(&b.refresh.unwrap_or(0.0))
            .then_with(|| a.primary.cmp(&b.primary))
    });
    let min_hz = active_disps
        .iter()
        .filter_map(|d| d.refresh)
        .fold(f64::INFINITY, f64::min);
    let max_hz = active_disps
        .iter()
        .filter_map(|d| d.refresh)
        .fold(0.0_f64, f64::max);
    let is_mixed_hz =
        active_disps.len() >= 2 && min_hz.is_finite() && (max_hz - min_hz) >= MIXED_HZ_THRESHOLD;

    let sync_env_device = env::var("__GL_SYNC_DISPLAY_DEVICE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let sync_conf_device = read_sync_conf_device();

    let (active_timers, telemetry_timers) = query_timers();
    let governor = sysroot::read_text("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
        .filter(|s| !s.is_empty());
    let epp =
        sysroot::read_text("/sys/devices/system/cpu/cpu0/cpufreq/energy_performance_preference")
            .filter(|s| !s.is_empty());
    let scaling_driver =
        sysroot::read_text("/sys/devices/system/cpu/cpu0/cpufreq/scaling_driver")
            .filter(|s| !s.is_empty());
    let clocksource =
        sysroot::read_text("/sys/devices/system/clocksource/clocksource0/current_clocksource")
            .filter(|s| !s.is_empty());

    let (scroll_daemon_active, scroll_factor) = query_scroll_daemon(saw_scroll);
    let pointer_devices = query_xinput_pointers();

    let inputs = EsportsInputs {
        compositor_on: comp_on,
        wm_name,
        primary_output: primary_disp.map(|d| d.name.clone()),
        primary_hz: primary_disp.and_then(|d| d.refresh),
        primary_max_hz: primary_disp.and_then(|d| d.max_refresh),
        is_mixed_hz,
        fastest_output: fastest_disp.map(|d| d.name.clone()),
        fastest_hz: fastest_disp.and_then(|d| d.refresh),
        sync_env_device,
        sync_conf_device,
        mem_total_mb,
        mem_avail_mb,
        shell_rss_mb,
        shell_proc_count,
        active_timers,
        telemetry_timers,
        governor,
        epp,
        scaling_driver,
        clocksource,
        scroll_daemon_active,
        scroll_factor,
        pointer_devices,
    };

    evaluate(&inputs)
}

pub fn text_lines(r: &EsportsGradeReport) -> Vec<String> {
    let mut out = vec![
        "Esports Latency Grade".to_string(),
        r.headline.clone(),
        String::new(),
    ];
    for chk in &r.checks {
        out.push(format!(
            "[{:<4}] {:<34} {:>2}/{:<2}  {}",
            chk.state.pill(),
            chk.title,
            chk.points,
            chk.max_points,
            chk.metric
        ));
        if !chk.advice.is_empty() {
            out.push(format!("       Tip: {}", chk.advice));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    fn ideal_inputs() -> EsportsInputs {
        EsportsInputs {
            compositor_on: Some(false),
            wm_name: Some("nfua-wm".into()),
            primary_output: Some("HDMI-0".into()),
            primary_hz: Some(160.0),
            primary_max_hz: Some(160.0),
            is_mixed_hz: false,
            fastest_output: Some("HDMI-0".into()),
            fastest_hz: Some(160.0),
            sync_env_device: Some("HDMI-0".into()),
            sync_conf_device: Some("HDMI-0".into()),
            mem_total_mb: Some(65536),
            mem_avail_mb: Some(48000),
            shell_rss_mb: Some(580.0),
            shell_proc_count: 28,
            active_timers: Some(10),
            telemetry_timers: Vec::new(),
            governor: Some("performance".into()),
            epp: Some("performance".into()),
            scaling_driver: Some("amd-pstate-epp".into()),
            clocksource: Some("tsc".into()),
            scroll_daemon_active: Some(true),
            scroll_factor: Some(3),
            pointer_devices: vec![("Gaming Mouse".into(), true, 0.0)],
        }
    }

    #[test]
    fn test_esports_grade_tiers_s_plus_down_to_c() {
        // S+ (100/100)
        let r_sp = evaluate(&ideal_inputs());
        assert_eq!(r_sp.grade, Grade::SPlus);
        assert_eq!(r_sp.score, 100);
        assert_eq!(r_sp.compositor_queue_frames, 0);
        assert_eq!(r_sp.checks.len(), 6);
        assert!(r_sp.checks.iter().all(|c| c.state == CheckState::Pass));

        // S (85..=94): 60 Hz display + EPP balance_performance (still uncomposited)
        let mut s_in = ideal_inputs();
        s_in.primary_hz = Some(60.0);
        s_in.primary_max_hz = Some(60.0);
        s_in.fastest_hz = Some(60.0);
        s_in.sync_env_device = None;
        s_in.sync_conf_device = None;
        s_in.governor = Some("powersave".into());
        s_in.epp = Some("balance_performance".into());
        let r_s = evaluate(&s_in);
        assert_eq!(r_s.grade, Grade::S, "score={}", r_s.score);
        assert!((85..=94).contains(&r_s.score));

        // A (70..=84): Compositor ON (75) with otherwise tuned stack
        let mut a_in = ideal_inputs();
        a_in.compositor_on = Some(true);
        let r_a = evaluate(&a_in);
        assert_eq!(r_a.grade, Grade::A, "score={}", r_a.score);
        assert!((70..=84).contains(&r_a.score));
        assert_eq!(r_a.compositor_queue_frames, 1);

        // B (50..=69): Compositor ON + mixed Hz unpinned + powersave EPP
        let mut b_in = a_in;
        b_in.is_mixed_hz = true;
        b_in.sync_env_device = None;
        b_in.sync_conf_device = None;
        b_in.governor = Some("powersave".into());
        b_in.epp = Some("balance_performance".into());
        let r_b = evaluate(&b_in);
        assert_eq!(r_b.grade, Grade::B, "score={}", r_b.score);
        assert!((50..=69).contains(&r_b.score));

        // C (< 50): Compositor ON + mixed Hz unpinned + telemetry + legacy powersave + adaptive mouse
        let c_in = EsportsInputs {
            compositor_on: Some(true),
            wm_name: Some("generic-wm".into()),
            primary_output: Some("HDMI-0".into()),
            primary_hz: Some(60.0),
            primary_max_hz: Some(144.0),
            is_mixed_hz: true,
            fastest_output: Some("DP-1".into()),
            fastest_hz: Some(144.0),
            sync_env_device: None,
            sync_conf_device: None,
            mem_total_mb: Some(16384),
            mem_avail_mb: Some(2048),
            shell_rss_mb: Some(2400.0),
            shell_proc_count: 18,
            active_timers: Some(26),
            telemetry_timers: vec!["motd-news.timer".into(), "ua-timer.timer".into()],
            governor: Some("powersave".into()),
            epp: Some("power".into()),
            scaling_driver: Some("acpi-cpufreq".into()),
            clocksource: Some("hpet".into()),
            scroll_daemon_active: Some(false),
            scroll_factor: None,
            pointer_devices: vec![("Mouse".into(), false, 0.35)],
        };
        let r_c = evaluate(&c_in);
        assert_eq!(r_c.grade, Grade::C, "score={}", r_c.score);
        assert!(r_c.score < 50);
    }

    #[test]
    fn test_sync_dropin_and_timer_parsers() {
        let raw = "# Managed by NFUA OS\n__GL_SYNC_DISPLAY_DEVICE=DP-2\n__GL_SYNC_TO_VBLANK=1\n";
        assert_eq!(parse_sync_dropin_device(raw).as_deref(), Some("DP-2"));
        assert_eq!(parse_sync_dropin_device("# empty\n"), None);

        let timers = "\
Sun 2026-12-06 03:10:00 EET  41min Sun 2026-11-29 03:10:00 EET - xfs_scrub_all.timer xfs_scrub_all.service
- - - - fstrim.timer fstrim.service
Mon 2026-12-07 00:00:00 EET 22h - - motd-news.timer motd-news.service\n";
        let units = parse_timer_units(timers);
        assert_eq!(
            units,
            vec!["xfs_scrub_all.timer", "fstrim.timer", "motd-news.timer"]
        );
        assert!(!is_telemetry_timer("fstrim.timer"));
        assert!(is_telemetry_timer("motd-news.timer"));
        assert!(is_telemetry_timer("ua-timer.timer"));
    }

    #[test]
    fn test_audit_live_with_mocked_sysroot() {
        let _g = crate::tests_env_lock();
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root: PathBuf = env::temp_dir().join(format!(
            "nfua-esports-sr-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let write = |rel: &str, data: &str| {
            let p = root.join(rel.trim_start_matches('/'));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, data).unwrap();
        };

        write("/etc/nfua/compositor", "off\n");
        write("/etc/nfua/wm_name", "nfua-wm\n");
        write(
            "/etc/xdg/environment.d/60-nfua-display-sync.conf",
            "__GL_SYNC_DISPLAY_DEVICE=HDMI-0\n__GL_SYNC_TO_VBLANK=1\n",
        );
        write(
            "/proc/meminfo",
            "MemTotal:       65536000 kB\nMemAvailable:   49152000 kB\n",
        );
        write("/proc/101/comm", "nfua-wm\n");
        write("/proc/101/status", "Name:\tnfua-wm\nVmRSS:\t   12288 kB\n");
        write("/proc/102/comm", "nfua-scroll-wat\n");
        write(
            "/proc/102/status",
            "Name:\tnfua-scroll-wat\nVmRSS:\t    4096 kB\n",
        );
        write(
            "/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor",
            "performance\n",
        );
        write(
            "/sys/devices/system/clocksource/clocksource0/current_clocksource",
            "tsc\n",
        );
        write(
            "/etc/nfua/scroll-status.json",
            "{\"factor\": 3, \"settings\": {\"enabled\": true}}\n",
        );
        let tdir = root.join("etc/systemd/system/timers.target.wants");
        fs::create_dir_all(&tdir).unwrap();
        symlink("/lib/systemd/system/fstrim.timer", tdir.join("fstrim.timer")).unwrap();

        let old_sr = env::var("NFUA_SYSROOT").ok();
        let old_sc = env::var("NFUA_SYSCHECK_ROOT").ok();
        env::set_var("NFUA_SYSROOT", &root);
        env::remove_var("NFUA_SYSCHECK_ROOT");

        let report = audit_live();

        match old_sr {
            Some(v) => env::set_var("NFUA_SYSROOT", v),
            None => env::remove_var("NFUA_SYSROOT"),
        }
        match old_sc {
            Some(v) => env::set_var("NFUA_SYSCHECK_ROOT", v),
            None => env::remove_var("NFUA_SYSCHECK_ROOT"),
        }
        let _ = fs::remove_dir_all(&root);

        assert!(
            matches!(report.grade, Grade::SPlus | Grade::S),
            "{:?}",
            report
        );
        assert_eq!(report.compositor_queue_frames, 0);
        assert_eq!(report.telemetry_timers, 0);
        assert_eq!(report.active_timers, 1);
        assert_eq!(report.governor, "performance");
        assert!(report.shell_rss_mb.unwrap_or(9999) <= 20);
        assert!(text_lines(&report).iter().any(|l| l.contains("Esports Latency Grade")));
    }
}
