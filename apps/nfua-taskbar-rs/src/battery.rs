//! 1:1 Pure-Rust Port of Python `nfua-taskbar/battery.py` + `batteryicon.py`:
//! - Detects real laptop batteries under `$NFUA_TASKBAR_POWER_SUPPLY`,
//!   `$NFUA_TASKBAR_SYSFS/class/power_supply`, or `/sys/class/power_supply`
//!   (`type == "Battery"`, `scope != "Device"`, `present != "0"`).
//! - Returns `None` on desktop PCs (auto-hidden, zero clutter).
//! - Computes percentage, state (`charging` / `discharging` / `full` / `idle`),
//!   estimated minutes left / until full, plugged status, and unreliable-EC guard.
//! - Reads `/sys/class/backlight/*` for laptop screen brightness slider availability.
//! - Draws crisp HiDPI vector battery glyph with charging bolt & low/critical warning fill.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::shm_surface::ShmSurface;

use crate::glyphs::Rgb;

pub const LOW_PCT: u8 = 20;
pub const CRITICAL_PCT: u8 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargeState {
    Charging,
    Discharging,
    Full,
    Idle,
}

impl ChargeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Charging => "charging",
            Self::Discharging => "discharging",
            Self::Full => "full",
            Self::Idle => "idle",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatteryInfo {
    pub percent: u8,
    pub state: ChargeState,
    pub minutes: Option<u32>,
    pub plugged: bool,
    pub reliable: bool,
}

impl BatteryInfo {
    pub fn describe(&self) -> String {
        let pct = self.percent;
        match (self.state, self.minutes) {
            (ChargeState::Discharging, Some(m)) if m > 0 => {
                format!("{pct}% · {} left", format_mins(m))
            }
            (ChargeState::Discharging, _) => format!("{pct}% · on battery"),
            (ChargeState::Charging, Some(m)) if m > 0 => {
                format!("{pct}% · charging, {} until full", format_mins(m))
            }
            (ChargeState::Charging, _) => format!("{pct}% · charging"),
            (ChargeState::Full, _) => format!("{pct}% · fully charged"),
            (ChargeState::Idle, _) => format!("{pct}% · plugged in, not charging"),
        }
    }
}

fn format_mins(mins: u32) -> String {
    let h = mins / 60;
    let m = mins % 60;
    if h > 0 && m > 0 {
        format!("{h} h {m} min")
    } else if h > 0 {
        format!("{h} h")
    } else {
        format!("{m} min")
    }
}

pub fn power_supply_root() -> PathBuf {
    if let Ok(p) = env::var("NFUA_TASKBAR_POWER_SUPPLY") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let sys = env::var("NFUA_TASKBAR_SYSFS").unwrap_or_else(|_| "/sys".into());
    PathBuf::from(sys).join("class").join("power_supply")
}

pub fn backlight_root() -> PathBuf {
    let sys = env::var("NFUA_TASKBAR_SYSFS").unwrap_or_else(|_| "/sys".into());
    PathBuf::from(sys).join("class").join("backlight")
}

fn read_text(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn read_f64(path: &Path) -> Option<f64> {
    read_text(path)?.parse::<f64>().ok()
}

pub fn find_batteries_in(root: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    dirs.sort();
    dirs.into_iter()
        .filter(|d| {
            read_text(&d.join("type")).as_deref() == Some("Battery")
                && read_text(&d.join("scope")).as_deref() != Some("Device")
                && read_text(&d.join("present")).as_deref() != Some("0")
        })
        .collect()
}

fn is_unreliable_ec(d: &Path) -> bool {
    let Some(cycles) = read_f64(&d.join("cycle_count")) else {
        return false;
    };
    if cycles != 0.0 {
        return false;
    }
    for unit in ["energy", "charge"] {
        if let (Some(full), Some(design)) = (
            read_f64(&d.join(format!("{unit}_full"))),
            read_f64(&d.join(format!("{unit}_full_design"))),
        ) {
            if full > 0.0 && design > 0.0 && (full - design).abs() < 1e-6 {
                return true;
            }
        }
    }
    false
}

fn mains_online_in(root: &Path) -> Option<bool> {
    let Ok(rd) = fs::read_dir(root) else {
        return None;
    };
    let mut seen = false;
    for ent in rd.flatten() {
        let d = ent.path();
        if read_text(&d.join("type")).as_deref() == Some("Mains") {
            if let Some(v) = read_text(&d.join("online")) {
                seen = true;
                if v == "1" {
                    return Some(true);
                }
            }
        }
    }
    if seen { Some(false) } else { None }
}

pub fn read_battery_in(root: &Path) -> Option<BatteryInfo> {
    let bats = find_batteries_in(root);
    if bats.is_empty() {
        return None;
    }
    let mut now = 0.0f64;
    let mut full = 0.0f64;
    let mut rate = 0.0f64;
    let mut have_energy = true;
    let mut states = Vec::new();
    let mut any_unreliable = false;

    for d in &bats {
        if is_unreliable_ec(d) {
            any_unreliable = true;
        }
        let mut found = false;
        for (unit, rate_name) in [("energy", "power_now"), ("charge", "current_now")] {
            if let (Some(n), Some(f)) = (
                read_f64(&d.join(format!("{unit}_now"))),
                read_f64(&d.join(format!("{unit}_full"))),
            ) {
                if f > 0.0 {
                    now += n.max(0.0);
                    full += f;
                    rate += read_f64(&d.join(rate_name)).unwrap_or(0.0).abs();
                    found = true;
                    break;
                }
            }
        }
        if !found {
            have_energy = false;
        }
        states.push(
            read_text(&d.join("status"))
                .unwrap_or_default()
                .to_lowercase(),
        );
    }

    let pct_f = if have_energy && full > 0.0 {
        (100.0 * now / full).round()
    } else {
        let caps: Vec<f64> = bats
            .iter()
            .filter_map(|d| read_f64(&d.join("capacity")))
            .collect();
        if caps.is_empty() {
            return None;
        }
        (caps.iter().sum::<f64>() / caps.len() as f64).round()
    };
    let percent = pct_f.clamp(0.0, 100.0) as u8;

    let state = if states.iter().any(|s| s == "charging") {
        ChargeState::Charging
    } else if states.iter().any(|s| s == "discharging") {
        ChargeState::Discharging
    } else if states.iter().any(|s| s == "full") || percent >= 100 {
        ChargeState::Full
    } else {
        ChargeState::Idle
    };

    let plugged = match mains_online_in(root) {
        Some(true) => true,
        Some(false) if state != ChargeState::Charging => false,
        _ => state != ChargeState::Discharging,
    };

    let reliable = !any_unreliable;
    let minutes = if have_energy && rate > 0.0 {
        match state {
            ChargeState::Discharging => Some(((60.0 * now / rate).round() as u32).min(99 * 60)),
            ChargeState::Charging if reliable => {
                Some(((60.0 * (full - now).max(0.0) / rate).round() as u32).min(99 * 60))
            }
            _ => None,
        }
    } else {
        None
    };

    Some(BatteryInfo {
        percent,
        state,
        minutes,
        plugged,
        reliable,
    })
}

pub fn read_battery() -> Option<BatteryInfo> {
    read_battery_in(&power_supply_root())
}

/// Read current laptop screen brightness percentage `(0..=100)` from `/sys/class/backlight/*`,
/// or `None` if no laptop backlight interface exists.
pub fn read_backlight_percent() -> Option<u8> {
    let root = backlight_root();
    let rd = fs::read_dir(&root).ok()?;
    for ent in rd.flatten() {
        let d = ent.path();
        if let (Some(cur), Some(max)) = (
            read_f64(&d.join("brightness")),
            read_f64(&d.join("max_brightness")),
        ) {
            if max > 0.0 {
                return Some(((cur / max) * 100.0).round().clamp(0.0, 100.0) as u8);
            }
        }
    }
    None
}

/// Draw crisp pixel-aligned vector battery glyph matching `batteryicon.py`!
#[allow(clippy::too_many_arguments)]
pub fn draw_battery_glyph(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    scale: f32,
    info: &BatteryInfo,
    ink: Rgb,
    dark: bool,
) {
    let p = |l: f32| (l * scale).round().max(1.0) as i32;
    let bw = p(18.0);
    let bh = p(10.0);
    let nub_w = p(2.0);
    let nub_h = p(4.0);
    let stroke = p(1.0);
    let total_w = bw + nub_w;
    let x0 = cx - total_w / 2;
    let y0 = cy - bh / 2;

    // Outline shell + positive terminal nub
    surf.stroke_rect(x0, y0, bw, bh, stroke, ink);
    surf.fill_rect(x0 + bw, y0 + (bh - nub_h) / 2, nub_w, nub_h, ink);

    // Interior fill (10% critical red, 20% low amber, else ink)
    let pad = stroke + p(1.0);
    let inner_w = (bw - pad * 2).max(2);
    let inner_h = (bh - pad * 2).max(2);
    let fill_w = ((inner_w as f32) * (info.percent as f32 / 100.0)).round() as i32;
    let fill_col: Rgb = if !info.plugged && info.percent <= CRITICAL_PCT {
        if dark { (0xff, 0x5a, 0x4f) } else { (0xc4, 0x23, 0x1a) }
    } else if !info.plugged && info.percent <= LOW_PCT {
        if dark { (0xf7, 0xc9, 0x48) } else { (0x9a, 0x6b, 0x00) }
    } else {
        ink
    };
    if fill_w > 0 {
        surf.fill_rect(x0 + pad, y0 + pad, fill_w.min(inner_w), inner_h, fill_col);
    }

    // Crisp charging bolt indicator when charging or plugged in
    if info.state == ChargeState::Charging || info.plugged {
        let bolt_col: Rgb = if dark { (0xff, 0xd8, 0x4d) } else { (0x00, 0x67, 0xc0) };
        let bx = x0 + bw / 2;
        let by = cy;
        let t = p(1.5);
        // Upper diagonal lightning leg
        surf.fill_rect(bx, by - p(4.0), t, p(3.5), bolt_col);
        surf.fill_rect(bx - t, by - p(1.5), t * 2, t, bolt_col);
        // Lower diagonal lightning leg
        surf.fill_rect(bx - t, by, t, p(3.5), bolt_col);
    }
}
