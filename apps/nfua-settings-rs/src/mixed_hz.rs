//! Multi-monitor mixed-refresh-rate GPU sync pinning & mixed-DPI secondary scale planner.
//!
//! Pure domain logic + isolated `config_dir: &Path` persistence + read-only X11 RandR
//! sync target reporting. Never touches real `$HOME` or `:0` during unit tests / automation.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map};
use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::xproto::Window;
use x11rb::rust_connection::RustConnection;

use crate::adv_display::{self, DisplayOutput};
use crate::backends;
use crate::display_layout::{self, Monitor, Rect};

/// Minimum spread between fastest and slowest active monitors (Hz) to trigger sync pinning.
pub const MIXED_HZ_THRESHOLD: f64 = 10.0;
/// Treat rates within this tolerance (e.g. 59.94 vs 60.00 Hz) as tied for primary tie-break.
const HZ_TIE_SLACK: f64 = 0.25;
/// Systemd user environment.d drop-in file name.
pub const DROPIN_FILENAME: &str = "60-nfua-display-sync.conf";
/// Settings preference file under `<config_dir>/nfua/settings/`.
pub const SYNC_PREFS_FILE: &str = "display-sync.json";

/// One connected display output with geometry & refresh rate.
#[derive(Debug, Clone, PartialEq)]
pub struct RandrOutput {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: f64,
    pub is_primary: bool,
    pub x: i32,
    pub y: i32,
    pub rotation: String,
}

impl RandrOutput {
    pub fn new(
        name: impl Into<String>,
        width: u32,
        height: u32,
        refresh_hz: f64,
        is_primary: bool,
    ) -> Self {
        Self {
            name: name.into(),
            width,
            height,
            refresh_hz,
            is_primary,
            x: 0,
            y: 0,
            rotation: "normal".into(),
        }
    }

    pub fn with_pos(mut self, x: i32, y: i32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub fn with_rotation(mut self, rotation: impl Into<String>) -> Self {
        self.rotation = rotation.into();
        self
    }

    pub fn is_active(&self) -> bool {
        !self.name.trim().is_empty()
            && self.width > 0
            && self.height > 0
            && nfua_common_rs::display_hz::sane_hz(self.refresh_hz)
    }

    fn pixel_area(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// Convert [`DisplayOutput`] entries (only currently active modes) into [`RandrOutput`].
pub fn from_display_outputs(outputs: &[DisplayOutput]) -> Vec<RandrOutput> {
    outputs
        .iter()
        .filter_map(|o| {
            let cur = o.current.as_ref()?;
            Some(RandrOutput {
                name: o.output.clone(),
                width: cur.w,
                height: cur.h,
                refresh_hz: cur.rate,
                is_primary: o.primary,
                x: o.x,
                y: o.y,
                rotation: if o.rotation.is_empty() {
                    "normal".into()
                } else {
                    o.rotation.clone()
                },
            })
        })
        .collect()
}

/// Summary of active monitors, mixed-Hz spread, fastest output, and badge string.
#[derive(Debug, Clone, PartialEq)]
pub struct MixedHzPlan {
    pub active_outputs: Vec<RandrOutput>,
    pub fastest_output: Option<RandrOutput>,
    pub min_hz: f64,
    pub max_hz: f64,
    pub is_mixed_hz: bool,
    pub rates_summary: String,
    pub badge_text: Option<String>,
}

/// Format a refresh rate cleanly (`160 Hz`, `60 Hz`, `59.94 Hz`).
pub fn format_hz_label(hz: f64) -> String {
    if !hz.is_finite() || hz <= 0.0 {
        return "—".into();
    }
    let rounded = hz.round();
    if (hz - rounded).abs() < 0.05 {
        format!("{rounded:.0} Hz")
    } else {
        let s = format!("{hz:.2}");
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        format!("{trimmed} Hz")
    }
}

/// Pick the fastest active display output, tie-breaking on `is_primary == true`.
pub fn fastest_active_output(outputs: &[RandrOutput]) -> Option<&RandrOutput> {
    let mut best: Option<&RandrOutput> = None;
    for cand in outputs.iter().filter(|o| o.is_active()) {
        best = Some(match best {
            None => cand,
            Some(cur) => {
                let diff = cand.refresh_hz - cur.refresh_hz;
                if diff > HZ_TIE_SLACK {
                    cand
                } else if diff.abs() <= HZ_TIE_SLACK {
                    if cand.is_primary != cur.is_primary {
                        if cand.is_primary { cand } else { cur }
                    } else if cand.refresh_hz > cur.refresh_hz + 0.01
                        || ((cand.refresh_hz - cur.refresh_hz).abs() <= 0.01
                            && cand.pixel_area() > cur.pixel_area())
                    {
                        cand
                    } else {
                        cur
                    }
                } else {
                    cur
                }
            }
        });
    }
    best
}

/// Analyze connected RandR outputs for mixed refresh rates (`max_hz - min_hz >= 10.0`).
pub fn plan_mixed_hz(outputs: &[RandrOutput]) -> MixedHzPlan {
    let active_outputs: Vec<RandrOutput> =
        outputs.iter().filter(|o| o.is_active()).cloned().collect();
    let fastest_output = fastest_active_output(&active_outputs).cloned();
    if active_outputs.is_empty() {
        return MixedHzPlan {
            active_outputs,
            fastest_output: None,
            min_hz: 0.0,
            max_hz: 0.0,
            is_mixed_hz: false,
            rates_summary: String::new(),
            badge_text: None,
        };
    }

    let min_hz = active_outputs
        .iter()
        .map(|o| o.refresh_hz)
        .fold(f64::INFINITY, f64::min);
    let max_hz = active_outputs
        .iter()
        .map(|o| o.refresh_hz)
        .fold(0.0_f64, f64::max);
    let is_mixed_hz = active_outputs.len() >= 2 && (max_hz - min_hz) >= MIXED_HZ_THRESHOLD;

    let mut sorted_hz: Vec<f64> = active_outputs.iter().map(|o| o.refresh_hz).collect();
    sorted_hz.sort_by(|a, b| b.total_cmp(a));
    let rates_summary = sorted_hz
        .iter()
        .map(|&hz| format_hz_label(hz))
        .collect::<Vec<_>>()
        .join(" + ");

    let badge_text = if is_mixed_hz {
        fastest_output.as_ref().map(|fast| {
            format!(
                "Mixed refresh rates detected: {rates_summary} — Sync pinned to {} ({})",
                fast.name,
                format_hz_label(fast.refresh_hz)
            )
        })
    } else {
        None
    };

    MixedHzPlan {
        active_outputs,
        fastest_output,
        min_hz,
        max_hz,
        is_mixed_hz,
        rates_summary,
        badge_text,
    }
}

/// Default config root (`$XDG_CONFIG_HOME` or `~/.config`).
pub fn default_config_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
}

/// Path to `<config_dir>/environment.d/60-nfua-display-sync.conf`.
pub fn dropin_path(config_dir: &Path) -> PathBuf {
    config_dir.join("environment.d").join(DROPIN_FILENAME)
}

/// Path to `<config_dir>/nfua/settings/display-sync.json`.
pub fn sync_prefs_path(config_dir: &Path) -> PathBuf {
    config_dir.join("nfua").join("settings").join(SYNC_PREFS_FILE)
}

fn is_safe_temp_path(path: &Path) -> bool {
    path.starts_with("/tmp") || path.starts_with(env::temp_dir())
}

/// True when `target` points outside temp space while running inside a test/agent sandbox.
pub fn is_live_write_blocked(target: &Path) -> bool {
    !is_safe_temp_path(target)
        && (cfg!(test) || backends::is_sandboxed() || paths::in_test() || paths::in_automation())
}

/// Parsed fields from `60-nfua-display-sync.conf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSyncDropin {
    pub sync_display_device: Option<String>,
    pub sync_to_vblank: Option<bool>,
}

/// Format the systemd `environment.d` drop-in file body for `fastest_output`.
pub fn format_sync_dropin(fastest_output: &str) -> Result<String, String> {
    let clean = fastest_output.trim();
    if clean.is_empty()
        || clean.chars().any(|c| c.is_whitespace() || c == '=' || c.is_control())
    {
        return Err(format!("invalid display output name: {fastest_output:?}"));
    }
    Ok(format!(
        "# Managed by NFUA OS Display Settings (mixed-refresh-rate GPU sync pin)\n\
         __GL_SYNC_DISPLAY_DEVICE={clean}\n"
    ))
}

/// Read & parse `<config_dir>/environment.d/60-nfua-display-sync.conf` if present.
pub fn read_sync_dropin(config_dir: &Path) -> Option<ParsedSyncDropin> {
    let raw = fs::read_to_string(dropin_path(config_dir)).ok()?;
    let mut device = None;
    let mut vblank = None;
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(v) = t.strip_prefix("__GL_SYNC_DISPLAY_DEVICE=") {
            let val = v.trim();
            if !val.is_empty() {
                device = Some(val.to_string());
            }
        } else if let Some(v) = t.strip_prefix("__GL_SYNC_TO_VBLANK=") {
            let val = v.trim();
            vblank = match val {
                "1" | "true" | "yes" => Some(true),
                "0" | "false" | "no" => Some(false),
                _ => vblank,
            };
        }
    }
    Some(ParsedSyncDropin {
        sync_display_device: device,
        sync_to_vblank: vblank,
    })
}

/// Outcome of persisting or clearing `60-nfua-display-sync.conf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncPersistOutcome {
    Written { path: PathBuf, device: String, changed: bool },
    Removed { path: PathBuf },
    NotNeeded,
    DryRun(String),
}

/// Generate & atomically persist `<config_dir>/environment.d/60-nfua-display-sync.conf`
/// when `pin_enabled && mixed_hz`, or remove any stale drop-in otherwise.
///
/// Strictly refuses writes outside temp dirs during tests / agent / automation sessions.
pub fn persist_sync_dropin_at(
    config_dir: &Path,
    outputs: &[RandrOutput],
    pin_enabled: bool,
) -> Result<SyncPersistOutcome, String> {
    let path = dropin_path(config_dir);
    if is_live_write_blocked(&path) {
        let plan = plan_mixed_hz(outputs);
        let msg = if pin_enabled && plan.is_mixed_hz {
            let dev = plan
                .fastest_output
                .as_ref()
                .map_or("unknown", |o| o.name.as_str());
            format!(
                "Dry-run: would write __GL_SYNC_DISPLAY_DEVICE={dev} to {}",
                path.display()
            )
        } else {
            format!("Dry-run: would keep {} cleared", path.display())
        };
        return Ok(SyncPersistOutcome::DryRun(msg));
    }

    let plan = plan_mixed_hz(outputs);
    if pin_enabled && plan.is_mixed_hz {
        if let Some(fast) = plan.fastest_output {
            let body = format_sync_dropin(&fast.name)?;
            if fs::read_to_string(&path).is_ok_and(|cur| cur == body) {
                return Ok(SyncPersistOutcome::Written {
                    path,
                    device: fast.name,
                    changed: false,
                });
            }
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
            }
            let tmp = path.with_extension("conf.tmp");
            fs::write(&tmp, &body)
                .map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
            fs::rename(&tmp, &path)
                .map_err(|e| format!("could not save {}: {e}", path.display()))?;
            return Ok(SyncPersistOutcome::Written {
                path,
                device: fast.name,
                changed: true,
            });
        }
    }

    if path.exists() {
        fs::remove_file(&path)
            .map_err(|e| format!("could not remove {}: {e}", path.display()))?;
        Ok(SyncPersistOutcome::Removed { path })
    } else {
        Ok(SyncPersistOutcome::NotNeeded)
    }
}

/// Read whether `"Pin GPU sync to fastest display"` is enabled (default `true`).
pub fn read_pin_fastest_enabled(config_dir: &Path) -> bool {
    let p = sync_prefs_path(config_dir);
    config::read(&p)
        .get("pin_fastest_sync")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Persist the `"Pin GPU sync to fastest display"` toggle preference safely.
pub fn write_pin_fastest_enabled(config_dir: &Path, enabled: bool) -> Result<String, String> {
    let p = sync_prefs_path(config_dir);
    if is_live_write_blocked(&p) {
        return Ok(format!(
            "Dry-run: would set pin_fastest_sync={enabled} in {}",
            p.display()
        ));
    }
    let mut changes = Map::new();
    changes.insert("pin_fastest_sync".into(), json!(enabled));
    config::merge_write(&p, &changes, &[], true).map_err(|e| e.to_string())?;
    Ok(if enabled {
        "Fastest-display GPU sync pinning enabled.".into()
    } else {
        "Fastest-display GPU sync pinning disabled.".into()
    })
}

/// Commands to synchronize or clear mixed-Hz GPU sync env in the active session.
pub fn sync_env_commands(device: Option<&str>) -> Vec<(&'static str, Vec<String>)> {
    match device {
        Some(dev) if !dev.is_empty() => vec![(
            "dbus-update-activation-environment",
            vec!["--systemd".into(), format!("__GL_SYNC_DISPLAY_DEVICE={dev}")],
        )],
        _ => vec![
            (
                "dbus-update-activation-environment",
                vec![
                    "--systemd".into(),
                    "__GL_SYNC_DISPLAY_DEVICE=".into(),
                    "__GL_SYNC_TO_VBLANK=".into(),
                ],
            ),
            (
                "systemctl",
                vec![
                    "--user".into(),
                    "unset-environment".into(),
                    "__GL_SYNC_DISPLAY_DEVICE".into(),
                    "__GL_SYNC_TO_VBLANK".into(),
                ],
            ),
        ],
    }
}

/// Best-effort propagation of sync env vars to the D-Bus / systemd user activation environment.
pub fn propagate_sync_env(config_dir: &Path, device: Option<&str>) {
    if is_live_write_blocked(config_dir) {
        return;
    }
    for (prog, args) in sync_env_commands(device) {
        backends::run_detached_owned(prog.into(), args);
    }
}

// ---------------------------------------------------------------------------
// X11 RandR active sync target reporting
// ---------------------------------------------------------------------------

/// Live sync target diagnostic summary.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveSyncStatus {
    pub active_device: Option<String>,
    pub source: &'static str,
    pub sync_to_vblank: Option<bool>,
    pub fastest_output: Option<String>,
    pub fastest_hz: Option<f64>,
    pub matches_fastest: bool,
    pub summary: String,
}

/// Query active connected RandR outputs via an existing X11 connection.
pub fn probe_randr_outputs(conn: &RustConnection, root: Window) -> Vec<RandrOutput> {
    let Ok(res) = randr::get_screen_resources_current(conn, root)
        .ok()
        .and_then(|c| c.reply().ok())
        .ok_or(())
    else {
        return Vec::new();
    };
    let primary_oid = randr::get_output_primary(conn, root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output)
        .unwrap_or(0);

    // Exact rate as xrandr shows it (DoubleScan / Interlace aware). An unknown rate stays 0 so
    // `is_active` leaves the output out instead of guessing 60 Hz.
    let mut mode_info = std::collections::HashMap::new();
    for m in &res.modes {
        let hz = nfua_common_rs::display_hz::mode_refresh_hz(m).unwrap_or(0.0);
        mode_info.insert(m.id, (u32::from(m.width), u32::from(m.height), hz));
    }

    let mut out = Vec::new();
    for &oid in &res.outputs {
        let Ok(info) = randr::get_output_info(conn, oid, res.config_timestamp)
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            continue;
        };
        if info.connection != randr::Connection::CONNECTED || info.crtc == 0 {
            continue;
        }
        let Ok(crtc) = randr::get_crtc_info(conn, info.crtc, res.config_timestamp)
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            continue;
        };
        if crtc.width == 0 || crtc.height == 0 {
            continue;
        }
        let rotation = if crtc.rotation.contains(randr::Rotation::ROTATE90) {
            "left"
        } else if crtc.rotation.contains(randr::Rotation::ROTATE180) {
            "inverted"
        } else if crtc.rotation.contains(randr::Rotation::ROTATE270) {
            "right"
        } else {
            "normal"
        };
        let portrait = matches!(rotation, "left" | "right");
        let (mode_w, mode_h, hz) = mode_info.get(&crtc.mode).copied().unwrap_or_else(|| {
            if portrait {
                (u32::from(crtc.height), u32::from(crtc.width), 0.0)
            } else {
                (u32::from(crtc.width), u32::from(crtc.height), 0.0)
            }
        });
        let name = String::from_utf8_lossy(&info.name).into_owned();
        out.push(RandrOutput {
            name,
            width: mode_w,
            height: mode_h,
            refresh_hz: hz,
            is_primary: oid == primary_oid,
            x: i32::from(crtc.x),
            y: i32::from(crtc.y),
            rotation: rotation.into(),
        });
    }
    out
}

/// Pure sync-target reporter comparing active RandR outputs against env + `60-nfua-display-sync.conf`.
pub fn report_sync_target(
    outputs: &[RandrOutput],
    config_dir: &Path,
    env_device: Option<&str>,
    env_vblank: Option<&str>,
) -> ActiveSyncStatus {
    let plan = plan_mixed_hz(outputs);
    let dropin = read_sync_dropin(config_dir);

    let env_dev = env_device.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let (active_device, source) = if let Some(dev) = env_dev {
        (Some(dev), "env")
    } else if let Some(dev) = dropin.as_ref().and_then(|d| d.sync_display_device.clone()) {
        (Some(dev), "drop-in")
    } else {
        (None, "default")
    };

    let env_vb = env_vblank.and_then(|v| match v.trim() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    });
    let sync_to_vblank = env_vb.or_else(|| dropin.and_then(|d| d.sync_to_vblank));

    let fastest_output = plan.fastest_output.as_ref().map(|o| o.name.clone());
    let fastest_hz = plan.fastest_output.as_ref().map(|o| o.refresh_hz);

    let matches_fastest = match (&active_device, &fastest_output) {
        (Some(act), Some(fast)) => act == fast,
        (None, _) => !plan.is_mixed_hz,
        _ => false,
    };

    let summary = match (&active_device, source) {
        (Some(dev), "env") => {
            if let Some(out) = plan.active_outputs.iter().find(|o| &o.name == dev) {
                format!("{dev} ({}) via active __GL_SYNC_DISPLAY_DEVICE", format_hz_label(out.refresh_hz))
            } else {
                format!("{dev} via active __GL_SYNC_DISPLAY_DEVICE")
            }
        }
        (Some(dev), "drop-in") => {
            if let Some(out) = plan.active_outputs.iter().find(|o| &o.name == dev) {
                format!("{dev} ({}) via {DROPIN_FILENAME} (applies on launch / next login)", format_hz_label(out.refresh_hz))
            } else {
                format!("{dev} via {DROPIN_FILENAME}")
            }
        }
        _ => {
            if plan.is_mixed_hz {
                let fast = fastest_output.as_deref().unwrap_or("primary");
                format!("Unpinned (driver default; recommend {fast})")
            } else if let Some(fast) = plan.fastest_output.as_ref() {
                format!("{} ({}, driver default)", fast.name, format_hz_label(fast.refresh_hz))
            } else {
                "Default (no active outputs)".into()
            }
        }
    };

    ActiveSyncStatus {
        active_device,
        source,
        sync_to_vblank,
        fastest_output,
        fastest_hz,
        matches_fastest,
        summary,
    }
}

/// Report the active sync target using an open X11 connection (`conn`, `root`).
pub fn report_x11_sync_target(
    conn: &RustConnection,
    root: Window,
    config_dir: &Path,
) -> ActiveSyncStatus {
    let outputs = probe_randr_outputs(conn, root);
    let env_dev = env::var("__GL_SYNC_DISPLAY_DEVICE").ok();
    let env_vb = env::var("__GL_SYNC_TO_VBLANK").ok();
    report_sync_target(&outputs, config_dir, env_dev.as_deref(), env_vb.as_deref())
}

/// Connect to an explicit X11 `display` (never default `:0` in tests) and report active sync target.
pub fn query_x11_sync_target(
    display: Option<&str>,
    config_dir: &Path,
) -> Result<ActiveSyncStatus, String> {
    if display.is_none() && (cfg!(test) || paths::in_test()) {
        return Err("Refused default X11 connection in test environment".into());
    }
    let (conn, screen_num) = RustConnection::connect(display)
        .map_err(|e| format!("X11 connection failed: {e}"))?;
    let root = conn.setup().roots[screen_num].root;
    Ok(report_x11_sync_target(&conn, root, config_dir))
}

// ---------------------------------------------------------------------------
// Mixed-DPI Secondary Scale Planner
// ---------------------------------------------------------------------------

/// Planned scaling and placement for one secondary monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct SecondaryScaleEntry {
    pub output: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: f64,
    pub desired_scale: f64,
    pub scale_factor: f64,
    pub xrandr_scale: String,
    pub fb_width: i32,
    pub fb_height: i32,
    pub pos_x: i32,
    pub pos_y: i32,
    pub needs_scale: bool,
}

/// Complete multi-monitor visual DPI matching plan.
#[derive(Debug, Clone, PartialEq)]
pub struct MixedDpiScalePlan {
    pub primary_output: String,
    pub primary_width: u32,
    pub primary_height: u32,
    pub primary_scale: f64,
    pub global_scale: f64,
    pub mismatched_resolutions: bool,
    pub needs_secondary_scaling: bool,
    pub secondaries: Vec<SecondaryScaleEntry>,
    pub monitors: Vec<Monitor>,
    pub xrandr_args: Vec<String>,
    pub secondary_xrandr_args: Vec<String>,
    pub summary: String,
}

fn factor_str(v: f64) -> String {
    let s = format!("{v:.9}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Effective primary scale for visual-DPI matching (`session_scale`, or `2.0` if primary is 4K at default `1.0`).
pub fn effective_primary_scale(outputs: &[RandrOutput], session_scale: f64) -> f64 {
    let pri = outputs
        .iter()
        .filter(|o| o.is_active())
        .find(|o| o.is_primary)
        .or_else(|| outputs.iter().find(|o| o.is_active()));
    if session_scale > 1.01 {
        display_layout::snap_scale(session_scale)
    } else if pri.is_some_and(|p| p.height >= 2000 || p.width >= 3200) {
        2.0
    } else {
        display_layout::snap_scale(session_scale)
    }
}

/// Compute exact `xrandr` scale geometry + non-overlapping `--pos` placement so secondary
/// monitors match the primary monitor's visual DPI.
///
/// Returns `None` if fewer than 2 active outputs exist.
/// When both monitors have identical resolutions (e.g. dual 4K `3840x2160`), `mismatched_resolutions`
/// and `needs_secondary_scaling` are `false` and no `--scale` is needed.
pub fn plan_mixed_dpi(outputs: &[RandrOutput], primary_scale: f64) -> Option<MixedDpiScalePlan> {
    let active: Vec<&RandrOutput> = outputs.iter().filter(|o| o.is_active()).collect();
    if active.len() < 2 {
        return None;
    }

    let pri_idx = active.iter().position(|o| o.is_primary).unwrap_or(0);
    let pri = active[pri_idx];
    let pri_scale = display_layout::snap_scale(primary_scale);

    // Order primary first, then secondaries in display order.
    let mut ordered: Vec<(&RandrOutput, f64)> = Vec::with_capacity(active.len());
    ordered.push((pri, pri_scale));

    let mut mismatched_resolutions = false;
    for (idx, sec) in active.iter().enumerate() {
        if idx == pri_idx {
            continue;
        }
        let same_res = sec.width == pri.width && sec.height == pri.height;
        if !same_res {
            mismatched_resolutions = true;
        }
        let desired_scale = if same_res {
            pri_scale
        } else {
            let h_ratio = f64::from(sec.height) / f64::from(pri.height.max(1));
            // Never upscale primary when matching a secondary monitor's scale.
            display_layout::snap_scale(pri_scale * h_ratio).min(pri_scale)
        };
        ordered.push((sec, desired_scale));
    }

    let upright_dims = |o: &RandrOutput| -> (u32, u32) {
        if matches!(o.rotation.as_str(), "left" | "right") {
            (o.height, o.width)
        } else {
            (o.width, o.height)
        }
    };

    // Build initial non-overlapping rectangles before invoking `display_layout::plan`.
    let (pri_uw, pri_uh) = upright_dims(pri);
    let mut cursor_x = pri.x + pri_uw as i32;
    let pri_rect = Rect {
        x: pri.x,
        y: pri.y,
        w: pri_uw as i32,
        h: pri_uh as i32,
    };
    let mut raw_monitors: Vec<Monitor> = Vec::with_capacity(ordered.len());
    let mut placed_rects: Vec<Rect> = Vec::with_capacity(ordered.len());

    for (i, (o, scale)) in ordered.iter().enumerate() {
        let (uw, uh) = upright_dims(o);
        let mut rect = Rect {
            x: o.x,
            y: o.y,
            w: uw as i32,
            h: uh as i32,
        };
        if i > 0 && (rect == pri_rect || placed_rects.iter().any(|r| r.overlaps(rect))) {
            rect.x = cursor_x;
            rect.y = pri.y;
        }
        cursor_x = cursor_x.max(rect.right());
        placed_rects.push(rect);
        let rot = if matches!(o.rotation.as_str(), "normal" | "left" | "right" | "inverted") {
            o.rotation.clone()
        } else {
            "normal".into()
        };
        raw_monitors.push(Monitor {
            output: o.name.clone(),
            w: o.width,
            h: o.height,
            rate: o.refresh_hz,
            rotation: rot,
            primary: i == 0,
            scale: *scale,
            rect,
        });
    }

    let planned = display_layout::plan(&raw_monitors).ok()?;
    let global_scale = display_layout::global_scale_of(&planned);
    let xrandr_args = display_layout::xrandr_args(&planned, &raw_monitors);

    let mut secondaries = Vec::new();
    let mut secondary_xrandr_args = Vec::new();
    let mut needs_secondary_scaling = false;

    for m in planned.iter().skip(1) {
        let (uw, uh) = if matches!(m.rotation.as_str(), "left" | "right") {
            (m.h, m.w)
        } else {
            (m.w, m.h)
        };
        let factor_x = f64::from(m.rect.w) / f64::from(uw.max(1));
        let needs_scale = m.scaled() && (factor_x - 1.0).abs() > 0.001;
        if needs_scale {
            needs_secondary_scaling = true;
        }
        let fx_s = factor_str(factor_x);
        let fy_s = factor_str(f64::from(m.rect.h) / f64::from(uh.max(1)));
        let xrandr_scale = format!("{fx_s}x{fy_s}");

        secondary_xrandr_args.extend([
            "--output".into(),
            m.output.clone(),
            "--mode".into(),
            format!("{}x{}", m.w, m.h),
            "--rate".into(),
            format!("{:.2}", m.rate),
        ]);
        if m.rotation != "normal" {
            secondary_xrandr_args.extend(["--rotate".into(), m.rotation.clone()]);
        }
        if needs_scale {
            secondary_xrandr_args.extend(["--scale".into(), xrandr_scale.clone()]);
        }
        secondary_xrandr_args.extend([
            "--pos".into(),
            format!("{}x{}", m.rect.x, m.rect.y),
        ]);
        if needs_scale {
            secondary_xrandr_args.extend([
                "--panning".into(),
                format!("{}x{}+{}+{}", m.rect.w, m.rect.h, m.rect.x, m.rect.y),
            ]);
        }

        secondaries.push(SecondaryScaleEntry {
            output: m.output.clone(),
            width: m.w,
            height: m.h,
            refresh_hz: m.rate,
            desired_scale: m.scale,
            scale_factor: factor_x,
            xrandr_scale,
            fb_width: m.rect.w,
            fb_height: m.rect.h,
            pos_x: m.rect.x,
            pos_y: m.rect.y,
            needs_scale,
        });
    }

    let summary = if !mismatched_resolutions {
        format!(
            "All active displays share {}×{} — native 1×1 scale (no --scale needed).",
            pri.width, pri.height
        )
    } else if let Some(sec) = secondaries.first() {
        if sec.needs_scale {
            format!(
                "Secondary {} ({}×{}) → xrandr --scale {} --pos {}x{} (matches {}×{} @ {:.0}%)",
                sec.output,
                sec.width,
                sec.height,
                sec.xrandr_scale,
                sec.pos_x,
                sec.pos_y,
                pri.width,
                pri.height,
                pri_scale * 100.0
            )
        } else {
            format!(
                "Secondary {} ({}×{}) sits at {}x{} with native 1×1 scale.",
                sec.output, sec.width, sec.height, sec.pos_x, sec.pos_y
            )
        }
    } else {
        String::new()
    };

    Some(MixedDpiScalePlan {
        primary_output: pri.name.clone(),
        primary_width: pri.width,
        primary_height: pri.height,
        primary_scale: pri_scale,
        global_scale,
        mismatched_resolutions,
        needs_secondary_scaling,
        secondaries,
        monitors: planned,
        xrandr_args,
        secondary_xrandr_args,
        summary,
    })
}

/// Format an `adv_display::DisplayOutput` slice's sync status for UI rendering.
pub fn describe_display_sync_line(outputs: &[RandrOutput], config_dir: &Path) -> ActiveSyncStatus {
    let env_dev = env::var("__GL_SYNC_DISPLAY_DEVICE").ok();
    let env_vb = env::var("__GL_SYNC_TO_VBLANK").ok();
    report_sync_target(outputs, config_dir, env_dev.as_deref(), env_vb.as_deref())
}

/// Format a succinct rate-diff label for `adv_display::format_rate` interoperability.
pub fn single_monitor_summary(o: &RandrOutput) -> String {
    format!(
        "Single active display ({} · {}×{} @ {}) — no mixed-Hz lock.",
        o.name,
        o.width,
        o.height,
        adv_display::format_rate(o.refresh_hz)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn unknown_or_corrupt_rates_never_count_as_active() {
        assert!(RandrOutput::new("DP-0", 1920, 1080, 4000.0, false).is_active());
        assert!(RandrOutput::new("DP-0", 1920, 1080, 100_000.0, false).is_active());
        for hz in [0.0, -1.0, f64::NAN, f64::INFINITY, 100_001.0] {
            assert!(!RandrOutput::new("DP-0", 1920, 1080, hz, false).is_active(), "{hz}");
        }
    }

    fn make_temp_config_dir(tag: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "nfua-mixed-hz-test-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp config dir");
        dir
    }

    #[test]
    fn mixed_hz_selects_fastest_output_and_tiebreaks_on_primary() {
        // 4K 160 Hz primary + 4K 60 Hz secondary -> pins 160 Hz output
        let outs = vec![
            RandrOutput::new("DP-0", 3840, 2160, 60.0, false),
            RandrOutput::new("HDMI-0", 3840, 2160, 160.0, true),
        ];
        let plan = plan_mixed_hz(&outs);
        assert!(plan.is_mixed_hz);
        assert_eq!(plan.fastest_output.as_ref().unwrap().name, "HDMI-0");
        assert_eq!(
            plan.badge_text.as_deref(),
            Some("Mixed refresh rates detected: 160 Hz + 60 Hz — Sync pinned to HDMI-0 (160 Hz)")
        );

        // Even when primary is 60 Hz, fastest active output (144 Hz secondary) wins!
        let rev = vec![
            RandrOutput::new("HDMI-0", 1920, 1080, 60.0, true),
            RandrOutput::new("DP-0", 2560, 1440, 144.0, false),
        ];
        let rev_plan = plan_mixed_hz(&rev);
        assert!(rev_plan.is_mixed_hz);
        assert_eq!(rev_plan.fastest_output.as_ref().unwrap().name, "DP-0");

        // Equal rates tie-break cleanly on primary (even 59.94 vs 60.00 Hz)
        let tied = vec![
            RandrOutput::new("DP-0", 3840, 2160, 60.0, false),
            RandrOutput::new("HDMI-0", 3840, 2160, 59.94, true),
        ];
        let tied_plan = plan_mixed_hz(&tied);
        assert!(!tied_plan.is_mixed_hz, "2x ~60 Hz -> no mixed-Hz mismatch");
        assert_eq!(tied_plan.fastest_output.as_ref().unwrap().name, "HDMI-0");
        assert!(tied_plan.badge_text.is_none());

        // Single display -> no mismatch
        let single = vec![RandrOutput::new("HDMI-0", 3840, 2160, 160.0, true)];
        let single_plan = plan_mixed_hz(&single);
        assert!(!single_plan.is_mixed_hz);
        assert!(single_plan.badge_text.is_none());

        // Threshold boundary: 9.9 Hz is not mixed, 10.0 Hz is mixed
        let sub = vec![
            RandrOutput::new("HDMI-0", 1920, 1080, 69.9, true),
            RandrOutput::new("DP-0", 1920, 1080, 60.0, false),
        ];
        assert!(!plan_mixed_hz(&sub).is_mixed_hz);
        let at_thresh = vec![
            RandrOutput::new("HDMI-0", 1920, 1080, 70.0, true),
            RandrOutput::new("DP-0", 1920, 1080, 60.0, false),
        ];
        assert!(plan_mixed_hz(&at_thresh).is_mixed_hz);
    }

    #[test]
    fn env_dropin_roundtrip_writes_and_clears_in_temp_dir() {
        let cfg = make_temp_config_dir("dropin");
        let mixed = vec![
            RandrOutput::new("HDMI-0", 3840, 2160, 160.0, true),
            RandrOutput::new("DP-0", 1920, 1080, 60.0, false),
        ];

        // Default preference is ON
        assert!(read_pin_fastest_enabled(&cfg));

        // Persist mixed-Hz drop-in
        let res = persist_sync_dropin_at(&cfg, &mixed, true).unwrap();
        let drop_path = dropin_path(&cfg);
        assert_eq!(
            res,
            SyncPersistOutcome::Written {
                path: drop_path.clone(),
                device: "HDMI-0".into(),
                changed: true,
            }
        );
        let raw = fs::read_to_string(&drop_path).unwrap();
        assert!(raw.contains("__GL_SYNC_DISPLAY_DEVICE=HDMI-0"));
        assert!(!raw.contains("__GL_SYNC_TO_VBLANK=1"), "must not force __GL_SYNC_TO_VBLANK=1 globally");

        // Cleanup commands must include `systemctl --user unset-environment`
        let clr = sync_env_commands(None);
        assert!(clr.iter().any(|(p, a)| *p == "systemctl" && a.windows(2).any(|w| w == ["--user", "unset-environment"])));
        let set = sync_env_commands(Some("HDMI-0"));
        assert!(!set.iter().any(|(_, a)| a.iter().any(|s| s.contains("__GL_SYNC_TO_VBLANK"))));

        // Second identical persist is a no-op (`changed == false`)
        let res2 = persist_sync_dropin_at(&cfg, &mixed, true).unwrap();
        assert_eq!(
            res2,
            SyncPersistOutcome::Written {
                path: drop_path.clone(),
                device: "HDMI-0".into(),
                changed: false,
            }
        );

        // Round-trip reader + sync target reporter
        let parsed = read_sync_dropin(&cfg).unwrap();
        assert_eq!(parsed.sync_display_device.as_deref(), Some("HDMI-0"));
        assert_eq!(parsed.sync_to_vblank, None);

        let status_dropin = report_sync_target(&mixed, &cfg, None, None);
        assert_eq!(status_dropin.active_device.as_deref(), Some("HDMI-0"));
        assert_eq!(status_dropin.source, "drop-in");
        assert_eq!(status_dropin.sync_to_vblank, None);
        assert!(status_dropin.matches_fastest);

        let status_env = report_sync_target(&mixed, &cfg, Some("DP-0"), Some("1"));
        assert_eq!(status_env.active_device.as_deref(), Some("DP-0"));
        assert_eq!(status_env.source, "env");
        assert!(!status_env.matches_fastest);

        // Toggling OFF removes the drop-in cleanly and persists preference
        write_pin_fastest_enabled(&cfg, false).unwrap();
        assert!(!read_pin_fastest_enabled(&cfg));
        let removed = persist_sync_dropin_at(&cfg, &mixed, false).unwrap();
        assert_eq!(removed, SyncPersistOutcome::Removed { path: drop_path.clone() });
        assert!(!drop_path.exists());

        // Matching Hz monitors also clear any stale drop-in even when toggle is ON
        let same_hz = vec![
            RandrOutput::new("HDMI-0", 3840, 2160, 60.0, true),
            RandrOutput::new("DP-0", 3840, 2160, 60.0, false),
        ];
        persist_sync_dropin_at(&cfg, &mixed, true).unwrap();
        assert!(drop_path.exists());
        assert_eq!(
            persist_sync_dropin_at(&cfg, &same_hz, true).unwrap(),
            SyncPersistOutcome::Removed { path: drop_path.clone() }
        );
        assert!(!drop_path.exists());

        let _ = fs::remove_dir_all(&cfg);
    }

    #[test]
    fn mixed_dpi_secondary_scale_math_4k_plus_1080p_and_dual_4k() {
        // 4K 3840x2160 (200%) + 1080p 1920x1080 -> secondary `--scale 2x2`, non-overlapping `--pos 3840x0`
        let mixed = vec![
            RandrOutput::new("HDMI-0", 3840, 2160, 160.0, true).with_pos(0, 0),
            RandrOutput::new("DP-0", 1920, 1080, 60.0, false).with_pos(3840, 0),
        ];
        let plan = plan_mixed_dpi(&mixed, 2.0).expect("2 monitors");
        assert!(plan.mismatched_resolutions);
        assert!(plan.needs_secondary_scaling);
        assert_eq!(plan.global_scale, 2.0);
        assert_eq!(plan.secondaries.len(), 1);
        let sec = &plan.secondaries[0];
        assert_eq!(sec.output, "DP-0");
        assert_eq!(sec.desired_scale, 1.0);
        assert_eq!(sec.xrandr_scale, "2x2");
        assert_eq!((sec.fb_width, sec.fb_height), (3840, 2160));
        assert_eq!((sec.pos_x, sec.pos_y), (3840, 0));
        assert!(sec.needs_scale);
        let sec_cmd = plan.secondary_xrandr_args.join(" ");
        assert!(sec_cmd.contains("--output DP-0"), "{sec_cmd}");
        assert!(sec_cmd.contains("--scale 2x2"), "{sec_cmd}");
        assert!(sec_cmd.contains("--pos 3840x0"), "{sec_cmd}");

        // Even when inputs overlap at (0, 0), placement stays non-overlapping
        let unplaced = vec![
            RandrOutput::new("HDMI-0", 3840, 2160, 160.0, true),
            RandrOutput::new("DP-0", 1920, 1080, 60.0, false),
        ];
        let unplaced_plan = plan_mixed_dpi(&unplaced, 2.0).unwrap();
        assert!(!unplaced_plan.monitors[0].rect.overlaps(unplaced_plan.monitors[1].rect));
        assert_eq!(unplaced_plan.secondaries[0].pos_x, 3840);
        assert_eq!(unplaced_plan.secondaries[0].xrandr_scale, "2x2");

        // Dual 4K 3840x2160 -> NO --scale needed!
        let dual_4k = vec![
            RandrOutput::new("HDMI-0", 3840, 2160, 160.0, true).with_pos(0, 0),
            RandrOutput::new("DP-0", 3840, 2160, 60.0, false).with_pos(3840, 0),
        ];
        let dual_plan = plan_mixed_dpi(&dual_4k, 2.0).unwrap();
        assert!(!dual_plan.mismatched_resolutions);
        assert!(!dual_plan.needs_secondary_scaling);
        assert_eq!(dual_plan.secondaries[0].xrandr_scale, "1x1");
        assert!(!dual_plan.secondaries[0].needs_scale);
        assert!(!dual_plan.secondary_xrandr_args.join(" ").contains("--scale"));
        assert!(!dual_plan.monitors[0].rect.overlaps(dual_plan.monitors[1].rect));

        // Single monitor returns None
        assert!(plan_mixed_dpi(&mixed[..1], 2.0).is_none());

        // Never upscale a 1080p @ 100% primary when a 4K secondary is attached!
        let fhd_pri_4k_sec = vec![
            RandrOutput::new("eDP-1", 1920, 1080, 60.0, true).with_pos(0, 0),
            RandrOutput::new("HDMI-1", 3840, 2160, 60.0, false).with_pos(1920, 0),
        ];
        let no_up = plan_mixed_dpi(&fhd_pri_4k_sec, 1.0).unwrap();
        assert_eq!(no_up.global_scale, 1.0);
        assert!(!no_up.monitors[0].scaled(), "primary must never be upscaled");

        // Preserve portrait rotation (`--rotate left`) and correct rotated panning dims!
        let rot = vec![
            RandrOutput::new("HDMI-0", 3840, 2160, 160.0, true).with_pos(0, 0),
            RandrOutput::new("DP-0", 1920, 1080, 60.0, false).with_pos(3840, 0).with_rotation("left"),
        ];
        let rot_plan = plan_mixed_dpi(&rot, 2.0).unwrap();
        assert_eq!(rot_plan.monitors[1].rotation, "left");
        assert_eq!((rot_plan.secondaries[0].fb_width, rot_plan.secondaries[0].fb_height), (2160, 3840));
        let rot_cmd = rot_plan.secondary_xrandr_args.join(" ");
        assert!(rot_cmd.contains("--rotate left"), "{rot_cmd}");
        assert!(rot_cmd.contains("--scale 2x2"), "{rot_cmd}");
        assert!(rot_cmd.contains("--panning 2160x3840+3840+0"), "{rot_cmd}");
    }

    #[test]
    fn refuses_real_home_and_default_display_in_tests() {
        let non_tmp = Path::new("/var/empty/nonexistent/.config");
        assert!(is_live_write_blocked(non_tmp));
        let mixed = vec![
            RandrOutput::new("HDMI-0", 3840, 2160, 160.0, true),
            RandrOutput::new("DP-0", 1920, 1080, 60.0, false),
        ];
        assert!(matches!(
            persist_sync_dropin_at(non_tmp, &mixed, true).unwrap(),
            SyncPersistOutcome::DryRun(_)
        ));
        assert!(query_x11_sync_target(None, non_tmp).is_err());
    }
}
