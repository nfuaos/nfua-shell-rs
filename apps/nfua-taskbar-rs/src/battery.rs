//! 1:1 Pure-Rust Port of Python `nfua-taskbar/battery.py` + `batteryicon.py`:
//! - Detects real laptop batteries under `$NFUA_TASKBAR_POWER_SUPPLY`,
//!   `$NFUA_TASKBAR_SYSFS/class/power_supply`, or `/sys/class/power_supply`
//!   (`type == "Battery"`, `scope != "Device"`, `present != "0"`).
//! - Returns `None` on desktop PCs (auto-hidden, zero clutter).
//! - Computes percentage, state (`charging` / `discharging` / `full` / `idle`),
//!   estimated minutes left / until full, plugged status, and unreliable-EC guard.
//! - Reads `/sys/class/backlight/*` for laptop screen brightness slider availability.
//! - Draws crisp HiDPI vector battery glyph with charging bolt & low/critical warning fill.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::paths;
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

// ---------------------------------------------------------------------------
// Connected Bluetooth / HID Peripheral Batteries (`scope == "Device"`)
// ---------------------------------------------------------------------------

/// Battery reading for a connected wireless peripheral (controller, headset, mouse, keyboard).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceBattery {
    pub name: String,
    pub percent: u8,
    pub status: String,
}

impl DeviceBattery {
    /// Compact display string, e.g. `"DualSense Wireless Controller: 85%"`.
    pub fn display_line(&self) -> String {
        if self.status.eq_ignore_ascii_case("charging") {
            format!("{}: {}% (Charging)", self.name, self.percent)
        } else {
            format!("{}: {}%", self.name, self.percent)
        }
    }
}

fn parse_uevent_value(path: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let prefix = format!("{key}=");
    for line in text.lines() {
        if let Some(val) = line.strip_prefix(&prefix) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn friendly_peripheral_name(dir: &Path) -> String {
    if let Some(model) = read_text(&dir.join("model_name")).filter(|s| !s.is_empty()) {
        return model;
    }
    if let Some(name) = read_text(&dir.join("device/name")).filter(|s| !s.is_empty()) {
        return name;
    }
    let uevent = dir.join("uevent");
    if let Some(model) = parse_uevent_value(&uevent, "POWER_SUPPLY_MODEL_NAME") {
        return model;
    }
    let manuf = read_text(&dir.join("manufacturer")).unwrap_or_default();
    let raw = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Device".to_string());
    let low = raw.to_ascii_lowercase();
    let fallback = if low.starts_with("ps-controller-battery") {
        "PlayStation Controller".to_string()
    } else if low.starts_with("sony_controller_battery") {
        "Wireless Controller".to_string()
    } else if low.starts_with("hidpp_battery") {
        "Wireless Peripheral".to_string()
    } else if low.starts_with("wacom_battery") {
        "Pen Tablet".to_string()
    } else if low.starts_with("hid-") && low.ends_with("-battery") {
        "Bluetooth Device".to_string()
    } else {
        raw.replace('_', " ")
    };
    if !manuf.is_empty() && !fallback.to_ascii_lowercase().starts_with(&manuf.to_ascii_lowercase()) {
        format!("{manuf} {fallback}")
    } else {
        fallback
    }
}

/// Pure, zero-blocking parser for connected peripheral batteries under a sysfs
/// `power_supply` directory (only `scope == "Device"` entries; strictly ignores main
/// laptop batteries `BAT0`/`BAT1` and `Mains`/`AC` adapters).
pub fn read_device_batteries_in(root: &Path) -> Vec<DeviceBattery> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    dirs.sort();

    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for d in dirs {
        if read_text(&d.join("scope")).as_deref() != Some("Device") {
            continue;
        }
        if read_text(&d.join("present")).as_deref() == Some("0") {
            continue;
        }
        let Some(cap) = read_f64(&d.join("capacity")) else {
            continue;
        };
        let percent = cap.round().clamp(0.0, 100.0) as u8;
        let name = friendly_peripheral_name(&d);
        let status = read_text(&d.join("status")).unwrap_or_default();
        let key = name.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(DeviceBattery {
                name,
                percent,
                status,
            });
        }
    }
    out.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    out
}

/// Fast, zero-blocking read of connected peripheral batteries from `/sys/class/power_supply`.
pub fn read_device_batteries() -> Vec<DeviceBattery> {
    read_device_batteries_in(&power_supply_root())
}

/// Optional BlueZ `org.bluez.Battery1` fallback reader (for BT headsets that report battery
/// over HFP/GATT to BlueZ without exposing a kernel `power_supply` node). Intended to be
/// called off the UI thread; strictly returns empty in tests/automation.
pub fn read_bluez_device_batteries() -> Vec<DeviceBattery> {
    if cfg!(test) || paths::in_test() || paths::in_automation() {
        return Vec::new();
    }
    let Ok(conn) = zbus::blocking::Connection::system() else {
        return Vec::new();
    };
    let Ok(rep) = conn.call_method(
        Some("org.bluez"),
        "/",
        Some("org.freedesktop.DBus.ObjectManager"),
        "GetManagedObjects",
        &(),
    ) else {
        return Vec::new();
    };
    type ObjMap = std::collections::HashMap<
        zbus::zvariant::OwnedObjectPath,
        std::collections::HashMap<String, std::collections::HashMap<String, zbus::zvariant::OwnedValue>>,
    >;
    let Ok(objs) = rep.body().deserialize::<ObjMap>() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ifaces in objs.values() {
        let Some(dev) = ifaces.get("org.bluez.Device1") else {
            continue;
        };
        let connected = dev
            .get("Connected")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        if !connected {
            continue;
        }
        let Some(bat) = ifaces.get("org.bluez.Battery1") else {
            continue;
        };
        let Some(pct) = bat.get("Percentage").and_then(|v| u8::try_from(v).ok()) else {
            continue;
        };
        let name = dev
            .get("Alias")
            .and_then(|v| <&str>::try_from(v).ok())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                dev.get("Name")
                    .and_then(|v| <&str>::try_from(v).ok())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("Bluetooth Device")
            .to_string();
        out.push(DeviceBattery {
            name,
            percent: pct.min(100),
            status: String::new(),
        });
    }
    out.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    out
}

/// Merge sysfs and BlueZ peripheral battery readings without duplicating the same device.
pub fn merge_device_batteries(
    sysfs: Vec<DeviceBattery>,
    bluez: Vec<DeviceBattery>,
) -> Vec<DeviceBattery> {
    let mut out = sysfs;
    let mut seen: HashSet<String> = out.iter().map(|d| d.name.to_ascii_lowercase()).collect();
    for b in bluez {
        if seen.insert(b.name.to_ascii_lowercase()) {
            out.push(b);
        }
    }
    out.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    out
}

/// Append connected peripheral battery lines to a tray tooltip when any devices are present.
pub fn format_tooltip_with_devices(base: &str, devices: &[DeviceBattery]) -> String {
    if devices.is_empty() {
        return base.to_string();
    }
    let mut lines = Vec::with_capacity(devices.len() + 1);
    if !base.is_empty() {
        lines.push(base.to_string());
    }
    for d in devices {
        lines.push(d.display_line());
    }
    lines.join("\n")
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

/// Paint a 1-logical-px cutout halo around a slice of `(x, y, w, h)` rects (in logical coords
/// relative to `(ox, oy)`), then paint the foreground rects on top so overlays remain razor-sharp
/// over both empty and 100%-filled battery bars at 100% and 200% DPI.
fn draw_halod_rects(
    surf: &mut ShmSurface,
    ox: i32,
    oy: i32,
    scale: f32,
    rects: &[(f32, f32, f32, f32)],
    fg: Rgb,
    halo: Rgb,
) {
    let sc = |v: f32| (v * scale).round() as i32;
    let sz = |v: f32| (v * scale).round().max(1.0) as i32;
    let hpad = (1.0 * scale).round().max(1.0) as i32;
    for &(rx, ry, rw, rh) in rects {
        surf.fill_rect(
            ox + sc(rx) - hpad,
            oy + sc(ry) - hpad,
            sz(rw) + hpad * 2,
            sz(rh) + hpad * 2,
            halo,
        );
    }
    for &(rx, ry, rw, rh) in rects {
        surf.fill_rect(ox + sc(rx), oy + sc(ry), sz(rw), sz(rh), fg);
    }
}

/// Draw crisp pixel-aligned vector battery glyph with 6 unmistakable visual states:
/// - **Discharging (normal >20%)**: clean `ink` shell + `ink` fill.
/// - **Discharging (low 11–20%)**: amber shell & fill.
/// - **Discharging (critical ≤10%)**: red shell & fill + bold `!` warning mark.
/// - **Charging**: emerald-green fill + crisp diagonal lightning bolt with contrast halo.
/// - **Plugged in, not charging (`Idle` + `plugged`, e.g. charge limit)**: sky-blue fill + crisp
///   two-prong AC plug icon on the left with contrast halo (NO lightning bolt!).
/// - **Full (`Full` + `plugged`)**: 100% emerald-green fill + crisp AC plug icon (distinct from
///   actively charging's bolt!).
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

    let is_critical = !info.plugged && info.percent <= CRITICAL_PCT;
    let is_low = !info.plugged && !is_critical && info.percent <= LOW_PCT;
    let is_charging = info.state == ChargeState::Charging;
    let is_full = info.state == ChargeState::Full;
    let is_plugged_idle = info.plugged && info.state == ChargeState::Idle;

    let red: Rgb = if dark { (0xff, 0x55, 0x4a) } else { (0xc4, 0x23, 0x1a) };
    let amber: Rgb = if dark { (0xf7, 0xc3, 0x31) } else { (0xb4, 0x53, 0x09) };
    let green: Rgb = if dark { (0x34, 0xd0, 0x58) } else { (0x10, 0x7c, 0x10) };
    let cyan: Rgb = if dark { (0x4c, 0xc2, 0xff) } else { (0x00, 0x67, 0xc0) };
    let halo: Rgb = if dark { (0x14, 0x14, 0x14) } else { (0xf3, 0xf3, 0xf3) };

    let shell_col: Rgb = if is_critical {
        red
    } else if is_low {
        amber
    } else {
        ink
    };

    // Outline shell + positive terminal nub
    surf.stroke_rect(x0, y0, bw, bh, stroke, shell_col);
    surf.fill_rect(x0 + bw, y0 + (bh - nub_h) / 2, nub_w, nub_h, shell_col);

    // Interior fill
    let pad = stroke + p(1.0);
    let inner_w = (bw - pad * 2).max(2);
    let inner_h = (bh - pad * 2).max(2);
    let fill_w = ((inner_w as f32) * (info.percent.min(100) as f32 / 100.0)).round() as i32;
    let fill_col: Rgb = if is_critical {
        red
    } else if is_low {
        amber
    } else if is_charging || is_full {
        green
    } else if is_plugged_idle {
        cyan
    } else {
        ink
    };
    if fill_w > 0 {
        surf.fill_rect(x0 + pad, y0 + pad, fill_w.min(inner_w), inner_h, fill_col);
    }

    if is_charging {
        // Crisp slanted lightning bolt centered on the battery, with contrast halo cutout
        let bolt_col: Rgb = if dark { (0xff, 0xe1, 0x4d) } else { (0xd9, 0x77, 0x06) };
        let bolt: &[(f32, f32, f32, f32)] = &[
            (9.0, -1.0, 2.0, 2.0),  // top-right entry
            (8.0, 1.0, 2.0, 2.0),   // upper diagonal
            (7.0, 3.0, 5.0, 2.0),   // bold center crossbar
            (9.0, 5.0, 2.0, 2.0),   // lower diagonal
            (8.0, 7.0, 2.0, 2.0),   // bottom-left tip
            (7.0, 9.0, 2.0, 2.0),   // lower point
        ];
        draw_halod_rects(surf, x0, y0, scale, bolt, bolt_col, halo);
    } else if is_plugged_idle || (is_full && info.plugged) {
        // Crisp Windows-style two-prong AC power plug on the left edge (NO lightning bolt!):
        // unmistakably distinguishes "plugged in / holding (not charging)" and "full on AC"
        // from actively charging!
        let plug_col: Rgb = if is_plugged_idle {
            if dark { (0xd8, 0xf2, 0xff) } else { (0x00, 0x4e, 0x98) }
        } else {
            ink
        };
        let plug: &[(f32, f32, f32, f32)] = &[
            (-1.0, -1.0, 1.5, 3.0), // left prong
            (2.5, -1.0, 1.5, 3.0),  // right prong
            (-2.0, 2.0, 7.0, 3.5),  // plug body
            (-0.5, 5.5, 4.0, 1.5),  // plug collar
            (0.75, 7.0, 1.5, 4.0),  // power cord stem
        ];
        draw_halod_rects(surf, x0, y0, scale, plug, plug_col, halo);
    } else if is_critical {
        // Bold `!` warning mark inside the right empty area when battery <= 10%
        let bang: &[(f32, f32, f32, f32)] = &[
            (10.0, 2.0, 2.0, 3.5),
            (10.0, 6.5, 2.0, 1.5),
        ];
        draw_halod_rects(surf, x0, y0, scale, bang, red, halo);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_state(state: ChargeState, percent: u8, plugged: bool, scale: f32) -> Vec<u8> {
        let mut s = ShmSurface::new_offscreen(64, 40);
        s.clear((0x14, 0x14, 0x14));
        let info = BatteryInfo {
            percent,
            state,
            minutes: None,
            plugged,
            reliable: true,
        };
        draw_battery_glyph(&mut s, 32, 20, scale, &info, (0xff, 0xff, 0xff), true);
        s.pixels().to_vec()
    }

    #[test]
    fn battery_states_have_distinct_pixel_signatures() {
        for scale in [1.0f32, 2.0] {
            let discharging = render_state(ChargeState::Discharging, 80, false, scale);
            let charging = render_state(ChargeState::Charging, 80, true, scale);
            let plugged_idle = render_state(ChargeState::Idle, 80, true, scale);
            let full_plugged = render_state(ChargeState::Full, 100, true, scale);
            let low = render_state(ChargeState::Discharging, 18, false, scale);
            let critical = render_state(ChargeState::Discharging, 7, false, scale);

            let all = [
                ("discharging", &discharging),
                ("charging", &charging),
                ("plugged_idle", &plugged_idle),
                ("full_plugged", &full_plugged),
                ("low", &low),
                ("critical", &critical),
            ];
            for i in 0..all.len() {
                for j in (i + 1)..all.len() {
                    assert_ne!(
                        all[i].1, all[j].1,
                        "scale {scale}: {} and {} must render distinctly",
                        all[i].0, all[j].0
                    );
                }
            }
        }
        if let Ok(out_path) = env::var("NFUA_BATTERY_PREVIEW_PNG") {
            let mut sheet = ShmSurface::new_offscreen(480, 140);
            sheet.fill_rect(0, 0, 480, 70, (0x14, 0x14, 0x14));
            sheet.fill_rect(0, 70, 480, 70, (0xf3, 0xf3, 0xf3));
            let states = [
                (ChargeState::Discharging, 80, false),
                (ChargeState::Charging, 80, true),
                (ChargeState::Idle, 80, true),
                (ChargeState::Full, 100, true),
                (ChargeState::Discharging, 18, false),
                (ChargeState::Discharging, 7, false),
            ];
            for (idx, (st, pct, pl)) in states.iter().enumerate() {
                let cx = 40 + (idx as i32) * 78;
                let info = BatteryInfo { percent: *pct, state: *st, minutes: None, plugged: *pl, reliable: true };
                draw_battery_glyph(&mut sheet, cx, 35, 2.0, &info, (0xff, 0xff, 0xff), true);
                draw_battery_glyph(&mut sheet, cx, 105, 2.0, &info, (0x1a, 0x1a, 0x1a), false);
            }
            sheet.save_png(Path::new(&out_path)).expect("save preview png");
        }
    }

    #[test]
    fn device_battery_parser_reads_peripherals_and_ignores_system_supplies() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "nfua-dev-bat-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // Main laptop battery BAT0 (scope = System) -> MUST be ignored!
        let bat0 = root.join("BAT0");
        fs::create_dir_all(&bat0).unwrap();
        fs::write(bat0.join("type"), "Battery\n").unwrap();
        fs::write(bat0.join("scope"), "System\n").unwrap();
        fs::write(bat0.join("capacity"), "72\n").unwrap();
        fs::write(bat0.join("status"), "Discharging\n").unwrap();

        // AC mains supply -> MUST be ignored!
        let ac = root.join("AC");
        fs::create_dir_all(&ac).unwrap();
        fs::write(ac.join("type"), "Mains\n").unwrap();
        fs::write(ac.join("online"), "1\n").unwrap();

        // DualSense Wireless Controller (scope = Device) -> included!
        let ds = root.join("ps-controller-battery-aa:bb:cc:dd:ee:ff");
        fs::create_dir_all(ds.join("device")).unwrap();
        fs::write(ds.join("type"), "Battery\n").unwrap();
        fs::write(ds.join("scope"), "Device\n").unwrap();
        fs::write(ds.join("capacity"), "85\n").unwrap();
        fs::write(ds.join("status"), "Discharging\n").unwrap();
        fs::write(ds.join("device/name"), "DualSense Wireless Controller\n").unwrap();

        // Wireless mouse via hidpp (scope = Device, model_name present, Charging) -> included!
        let mouse = root.join("hidpp_battery_0");
        fs::create_dir_all(&mouse).unwrap();
        fs::write(mouse.join("type"), "Battery\n").unwrap();
        fs::write(mouse.join("scope"), "Device\n").unwrap();
        fs::write(mouse.join("capacity"), "42\n").unwrap();
        fs::write(mouse.join("status"), "Charging\n").unwrap();
        fs::write(mouse.join("model_name"), "MX Master 3S\n").unwrap();

        // Disconnected / not-present peripheral -> MUST be ignored!
        let absent = root.join("hidpp_battery_1");
        fs::create_dir_all(&absent).unwrap();
        fs::write(absent.join("scope"), "Device\n").unwrap();
        fs::write(absent.join("present"), "0\n").unwrap();
        fs::write(absent.join("capacity"), "10\n").unwrap();

        let devs = read_device_batteries_in(&root);
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].name, "DualSense Wireless Controller");
        assert_eq!(devs[0].percent, 85);
        assert_eq!(devs[0].display_line(), "DualSense Wireless Controller: 85%");
        assert_eq!(devs[1].name, "MX Master 3S");
        assert_eq!(devs[1].percent, 42);
        assert_eq!(devs[1].display_line(), "MX Master 3S: 42% (Charging)");

        // Main laptop battery reader still sees only BAT0, ignoring the Device supplies.
        let main_bat = read_battery_in(&root).expect("BAT0 present");
        assert_eq!(main_bat.percent, 72);

        // Merge with BlueZ headset without duplicating existing devices
        let merged = merge_device_batteries(
            devs,
            vec![
                DeviceBattery {
                    name: "MX Master 3S".into(),
                    percent: 40,
                    status: String::new(),
                },
                DeviceBattery {
                    name: "WH-1000XM5".into(),
                    percent: 90,
                    status: String::new(),
                },
            ],
        );
        assert_eq!(merged.len(), 3);
        let tip = format_tooltip_with_devices("Speakers: 65%", &merged);
        assert!(tip.contains("Speakers: 65%"));
        assert!(tip.contains("DualSense Wireless Controller: 85%"));
        assert!(tip.contains("WH-1000XM5: 90%"));

        let _ = fs::remove_dir_all(&root);
    }
}
