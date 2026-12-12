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

use nfua_common_rs::{i18n, paths};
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
                if i18n::active_locale() == "en" {
                    format!("{pct}% · {} left", format_mins(m))
                } else {
                    format!("{pct}% · {} ({})", i18n::tr("on battery"), format_mins(m))
                }
            }
            (ChargeState::Discharging, _) => format!("{pct}% · {}", i18n::tr("on battery")),
            (ChargeState::Charging, Some(m)) if m > 0 => {
                if i18n::active_locale() == "en" {
                    format!("{pct}% · charging, {} until full", format_mins(m))
                } else {
                    format!("{pct}% · {} ({})", i18n::tr("Charging"), format_mins(m))
                }
            }
            (ChargeState::Charging, _) => {
                let lbl = if i18n::active_locale() == "en" {
                    "charging"
                } else {
                    i18n::tr("Charging")
                };
                format!("{pct}% · {lbl}")
            }
            (ChargeState::Full, _) => format!("{pct}% · {}", i18n::tr("fully charged")),
            (ChargeState::Idle, _) => {
                format!("{pct}% · {}", i18n::tr("plugged in, not charging"))
            }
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

#[allow(dead_code)]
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

const MAX_ETA_MINUTES: u32 = 24 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatUnit {
    EnergyUwh,
    ChargeUah,
}

fn read_battery_sample(d: &Path) -> Option<(f64, f64, f64, BatUnit)> {
    if let (Some(n), Some(f)) = (read_f64(&d.join("energy_now")), read_f64(&d.join("energy_full"))) {
        if f > 0.0 {
            let r = read_f64(&d.join("power_now")).unwrap_or(0.0).abs();
            return Some((n.max(0.0), f, r, BatUnit::EnergyUwh));
        }
    }
    if let (Some(n), Some(f)) = (read_f64(&d.join("charge_now")), read_f64(&d.join("charge_full"))) {
        if f > 0.0 {
            let current = read_f64(&d.join("current_now")).unwrap_or(0.0).abs();
            let voltage_uv = read_f64(&d.join("voltage_now"))
                .filter(|&v| v > 0.0)
                .or_else(|| read_f64(&d.join("voltage_min_design")).filter(|&v| v > 0.0))
                .or_else(|| read_f64(&d.join("voltage_max_design")).filter(|&v| v > 0.0));
            if let Some(v) = voltage_uv {
                // Convert µAh / µA * µV -> µWh / µW so mixed energy_* + charge_* laptops sum uniformly.
                let k = v / 1_000_000.0;
                return Some((n.max(0.0) * k, f * k, current * k, BatUnit::EnergyUwh));
            }
            return Some((n.max(0.0), f, current, BatUnit::ChargeUah));
        }
    }
    None
}

fn read_battery_from_dirs(bats: &[PathBuf], mains_online: Option<bool>) -> Option<BatteryInfo> {
    if bats.is_empty() {
        return None;
    }
    let mut now = 0.0f64;
    let mut full = 0.0f64;
    let mut rate = 0.0f64;
    let mut unit_kind: Option<BatUnit> = None;
    let mut have_energy = true;
    let mut states = Vec::new();
    let mut any_unreliable = false;

    for d in bats {
        if is_unreliable_ec(d) {
            any_unreliable = true;
        }
        if let Some((n, f, r, u)) = read_battery_sample(d) {
            match unit_kind {
                None => unit_kind = Some(u),
                Some(prev) if prev != u => have_energy = false,
                _ => {}
            }
            now += n;
            full += f;
            rate += r;
        } else {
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

    let plugged = match mains_online {
        Some(true) => true,
        Some(false) if state != ChargeState::Charging => false,
        _ => state != ChargeState::Discharging,
    };

    let reliable = !any_unreliable;
    let minutes = if have_energy && rate > 0.0 {
        match state {
            ChargeState::Discharging => {
                let mins = (60.0 * now / rate).round() as u32;
                (mins <= MAX_ETA_MINUTES).then_some(mins)
            }
            ChargeState::Charging if reliable => {
                let mins = (60.0 * (full - now).max(0.0) / rate).round() as u32;
                (mins <= 99 * 60).then_some(mins)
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

#[allow(dead_code)]
pub fn read_battery_in(root: &Path) -> Option<BatteryInfo> {
    let Ok(rd) = fs::read_dir(root) else {
        return None;
    };
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    dirs.sort();

    let mut bats = Vec::new();
    let mut mains_online: Option<bool> = None;
    for d in dirs {
        match read_text(&d.join("type")).as_deref() {
            Some("Battery") => {
                if read_text(&d.join("scope")).as_deref() != Some("Device")
                    && read_text(&d.join("present")).as_deref() != Some("0")
                {
                    bats.push(d);
                }
            }
            Some("Mains")
                if mains_online != Some(true) => {
                    if let Some(v) = read_text(&d.join("online")) {
                        if v == "1" {
                            mains_online = Some(true);
                        } else if mains_online.is_none() {
                            mains_online = Some(false);
                        }
                    }
                }
            _ => {}
        }
    }
    read_battery_from_dirs(&bats, mains_online)
}

#[allow(dead_code)]
pub fn read_battery() -> Option<BatteryInfo> {
    read_battery_in(&power_supply_root())
}

/// Single-pass scan of a `power_supply` directory returning both the system laptop
/// battery summary and connected wireless peripheral batteries without reading
/// `/sys/class/power_supply` multiple times.
pub fn read_power_supply_snapshot_in(root: &Path) -> (Option<BatteryInfo>, Vec<DeviceBattery>) {
    let Ok(rd) = fs::read_dir(root) else {
        return (None, Vec::new());
    };
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    dirs.sort();

    let mut bats = Vec::new();
    let mut mains_online: Option<bool> = None;
    let mut devices = Vec::new();
    let mut seen_dev: HashSet<String> = HashSet::new();

    for d in dirs {
        if read_text(&d.join("scope")).as_deref() == Some("Device") {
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
            if seen_dev.insert(key) {
                devices.push(DeviceBattery {
                    name,
                    percent,
                    status,
                });
            }
            continue;
        }
        match read_text(&d.join("type")).as_deref() {
            Some("Battery") => {
                if read_text(&d.join("present")).as_deref() != Some("0") {
                    bats.push(d);
                }
            }
            Some("Mains")
                if mains_online != Some(true) => {
                    if let Some(v) = read_text(&d.join("online")) {
                        if v == "1" {
                            mains_online = Some(true);
                        } else if mains_online.is_none() {
                            mains_online = Some(false);
                        }
                    }
                }
            _ => {}
        }
    }
    devices.sort_by_key(|a| a.name.to_ascii_lowercase());
    (read_battery_from_dirs(&bats, mains_online), devices)
}

pub fn read_power_supply_snapshot() -> (Option<BatteryInfo>, Vec<DeviceBattery>) {
    read_power_supply_snapshot_in(&power_supply_root())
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
            format!("{}: {}% ({})", self.name, self.percent, i18n::tr("Charging"))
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
        i18n::tr("Bluetooth Device").to_string()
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
#[allow(dead_code)]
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
    out.sort_by_key(|a| a.name.to_ascii_lowercase());
    out
}

/// Fast, zero-blocking read of connected peripheral batteries from `/sys/class/power_supply`.
#[allow(dead_code)]
pub fn read_device_batteries() -> Vec<DeviceBattery> {
    read_device_batteries_in(&power_supply_root())
}

/// Fast sysfs check: true only when at least one Bluetooth HCI controller exists under `dir`
/// (e.g. `/sys/class/bluetooth/hci0`). Avoids spawning D-Bus threads or triggering systemd
/// auto-activation of `bluetooth.service` on machines with no Bluetooth hardware.
pub fn has_bluetooth_adapter_in(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    rd.flatten().next().is_some()
}

pub fn has_bluetooth_adapter() -> bool {
    has_bluetooth_adapter_in(Path::new("/sys/class/bluetooth"))
}

fn shared_system_bus() -> Option<&'static zbus::blocking::Connection> {
    static BUS: std::sync::OnceLock<Option<zbus::blocking::Connection>> =
        std::sync::OnceLock::new();
    BUS.get_or_init(|| zbus::blocking::Connection::system().ok())
        .as_ref()
}

/// Optional BlueZ `org.bluez.Battery1` fallback reader (for BT headsets that report battery
/// over HFP/GATT to BlueZ without exposing a kernel `power_supply` node). Intended to be
/// called off the UI thread; strictly returns empty in tests/automation or when no BT
/// adapter / running `org.bluez` daemon exists (never triggers D-Bus auto-activation).
pub fn read_bluez_device_batteries() -> Vec<DeviceBattery> {
    if cfg!(test) || paths::in_test() || paths::in_automation() || !has_bluetooth_adapter() {
        return Vec::new();
    }
    let Some(conn) = shared_system_bus() else {
        return Vec::new();
    };
    // Guard against D-Bus auto-activation of `bluetooth.service`: only query BlueZ when
    // `org.bluez` is already owned on the system bus.
    let owned = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &("org.bluez",),
        )
        .ok()
        .and_then(|r| r.body().deserialize::<bool>().ok())
        .unwrap_or(false);
    if !owned {
        return Vec::new();
    }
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
            .unwrap_or_else(|| i18n::tr("Bluetooth Device"))
            .to_string();
        out.push(DeviceBattery {
            name,
            percent: pct.min(100),
            status: String::new(),
        });
    }
    out.sort_by_key(|a| a.name.to_ascii_lowercase());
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
    out.sort_by_key(|a| a.name.to_ascii_lowercase());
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

/// Logical outline of the charging bolt in the 18 x 10 battery shell space: a single
/// connected classic Z-bolt (flat top, mid crossbar, sharp bottom tip).
pub(crate) const BOLT_OUTLINE: [(f32, f32); 7] = [
    (9.7, 1.7),  // top-left
    (12.2, 1.7), // top-right
    (10.3, 4.4), // inner right notch
    (12.1, 4.4), // right point of the crossbar
    (7.0, 8.3),  // bottom tip
    (8.4, 5.5),  // inner left notch
    (6.3, 5.5),  // left point of the crossbar
];

/// Blend `col` over the BGRA pixel at `(x, y)` with coverage `a` in `0.0..=1.0`.
fn blend_px(buf: &mut [u8], bw: i32, x: i32, y: i32, col: Rgb, a: f32) {
    let a = a.min(1.0);
    let off = ((y as usize) * (bw as usize) + x as usize) * 4;
    let mix = |dst: u8, src: u8| (src as f32 * a + dst as f32 * (1.0 - a)).round() as u8;
    buf[off] = mix(buf[off], col.2);
    buf[off + 1] = mix(buf[off + 1], col.1);
    buf[off + 2] = mix(buf[off + 2], col.0);
    buf[off + 3] = 255;
}

/// Distance from `p` to the segment `a`-`b`.
fn seg_dist(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (vx, vy) = (b.0 - a.0, b.1 - a.1);
    let len2 = vx * vx + vy * vy;
    let t = if len2 > 0.0 {
        (((px - a.0) * vx + (py - a.1) * vy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (dx, dy) = (px - a.0 - vx * t, py - a.1 - vy * t);
    (dx * dx + dy * dy).sqrt()
}

/// Signed distance to a simple polygon (negative inside).
fn polygon_sdf(px: f32, py: f32, pts: &[(f32, f32)]) -> f32 {
    let mut d = f32::MAX;
    let mut inside = false;
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        d = d.min(seg_dist(px, py, a, b));
        if (a.1 > py) != (b.1 > py) && px < a.0 + (b.0 - a.0) * (py - a.1) / (b.1 - a.1) {
            inside = !inside;
        }
    }
    if inside {
        -d
    } else {
        d
    }
}

/// Paint the charging bolt (analytic 1 px anti-aliasing) plus its halo ring, clipped to
/// `clip = (x0, y0, x1, y1)` (exclusive right / bottom).
#[allow(clippy::too_many_arguments)]
fn draw_charging_bolt(
    surf: &mut ShmSurface,
    x0: i32,
    y0: i32,
    bw: i32,
    bh: i32,
    scale: f32,
    clip: (i32, i32, i32, i32),
    col: Rgb,
    halo: Rgb,
) {
    let sx = bw as f32 / 18.0;
    let sy = bh as f32 / 10.0;
    let pts: Vec<(f32, f32)> = BOLT_OUTLINE
        .iter()
        .map(|&(lx, ly)| (x0 as f32 + lx * sx, y0 as f32 + ly * sy))
        .collect();
    let halo_w = (0.9 * scale).max(1.0);
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let (cx0, cy0) = (clip.0.max(0), clip.1.max(0));
    let (cx1, cy1) = (clip.2.min(sw), clip.3.min(sh));
    let buf = surf.pixels_mut();
    for y in cy0..cy1 {
        for x in cx0..cx1 {
            let d = polygon_sdf(x as f32 + 0.5, y as f32 + 0.5, &pts);
            let ha = (halo_w + 0.5 - d).clamp(0.0, 1.0);
            if ha <= 0.0 {
                continue;
            }
            blend_px(buf, sw, x, y, halo, ha);
            let fa = (0.5 - d).clamp(0.0, 1.0);
            if fa > 0.0 {
                blend_px(buf, sw, x, y, col, fa);
            }
        }
    }
}

/// Draw crisp pixel-aligned vector battery glyph with 6 unmistakable visual states:
/// - **Discharging (normal >20%)**: clean `ink` shell + `ink` fill.
/// - **Discharging (low 11–20%)**: amber shell & fill.
/// - **Discharging (critical ≤10%)**: red shell & fill + bold `!` warning mark.
/// - **Charging**: emerald-green fill + smooth anti-aliased Z-bolt with a dark halo, kept
///   inside the shell so the frame stays unbroken.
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
        // Smooth anti-aliased Z-bolt inside the shell, with a subtle dark halo. Both are
        // clipped to the shell interior so the frame stays unbroken at every scale.
        let bolt_col: Rgb = if dark { (0xff, 0xe1, 0x4d) } else { (0xf5, 0x9e, 0x0b) };
        let bolt_halo: Rgb = if dark { (0x14, 0x14, 0x14) } else { (0x3d, 0x26, 0x00) };
        let interior = (x0 + stroke, y0 + stroke, x0 + bw - stroke, y0 + bh - stroke);
        draw_charging_bolt(surf, x0, y0, bw, bh, scale, interior, bolt_col, bolt_halo);
    } else if is_plugged_idle || (is_full && info.plugged) {
        // Crisp classic two-prong AC power plug on the left edge (NO lightning bolt!):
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

    /// The charging bolt is one connected, anti-aliased shape kept inside an unbroken frame
    /// at 100%, 125%, 150% and 200% (no detached dots, no frame cut-outs).
    #[test]
    fn charging_bolt_is_connected_smooth_and_keeps_frame_intact() {
        for dark in [true, false] {
            let ink: Rgb = if dark { (0xff, 0xff, 0xff) } else { (0x1a, 0x1a, 0x1a) };
            let bg: Rgb = if dark { (0x14, 0x14, 0x14) } else { (0xf3, 0xf3, 0xf3) };
            let bolt: Rgb = if dark { (0xff, 0xe1, 0x4d) } else { (0xf5, 0x9e, 0x0b) };
            for scale in [1.0f32, 1.25, 1.5, 2.0] {
                let (w, h) = (96i32, 64i32);
                let mut s = ShmSurface::new_offscreen(w as u32, h as u32);
                s.clear(bg);
                let info = BatteryInfo { percent: 80, state: ChargeState::Charging, minutes: None, plugged: true, reliable: true };
                draw_battery_glyph(&mut s, w / 2, h / 2, scale, &info, ink, dark);

                let p = |l: f32| (l * scale).round().max(1.0) as i32;
                let (bw, bh, stroke) = (p(18.0), p(10.0), p(1.0));
                let x0 = w / 2 - (bw + p(2.0)) / 2;
                let y0 = h / 2 - bh / 2;
                let px = s.pixels();
                let rgb = |x: i32, y: i32| {
                    let o = ((y * w + x) * 4) as usize;
                    (px[o + 2], px[o + 1], px[o])
                };
                // Frame stays a solid, unbroken ink outline.
                for x in x0..x0 + bw {
                    for t in 0..stroke {
                        assert_eq!(rgb(x, y0 + t), ink, "dark={dark} scale {scale}: top frame broken at x={x}");
                        assert_eq!(rgb(x, y0 + bh - 1 - t), ink, "dark={dark} scale {scale}: bottom frame broken at x={x}");
                    }
                }
                for y in y0..y0 + bh {
                    assert_eq!(rgb(x0, y), ink, "dark={dark} scale {scale}: left frame broken");
                    assert_eq!(rgb(x0 + bw - 1, y), ink, "dark={dark} scale {scale}: right frame broken");
                }
                // Bolt pixels: (near-)solid bolt colour.
                let near = |c: (u8, u8, u8)| {
                    let d = |a: u8, b: u8| (a as i32 - b as i32).pow(2);
                    d(c.0, bolt.0) + d(c.1, bolt.1) + d(c.2, bolt.2) < 48 * 48
                };
                let mut mask = vec![false; (w * h) as usize];
                let (mut count, mut partial) = (0, 0);
                for y in 0..h {
                    for x in 0..w {
                        let c = rgb(x, y);
                        if near(c) {
                            assert!(
                                x > x0 && x < x0 + bw - 1 && y > y0 && y < y0 + bh - 1,
                                "dark={dark} scale {scale}: bolt pixel outside the shell at ({x},{y})"
                            );
                            mask[(y * w + x) as usize] = true;
                            count += 1;
                        } else if c != bg && c != ink && x > x0 + stroke && x < x0 + bw - stroke {
                            partial += 1;
                        }
                    }
                }
                assert!(count as f32 >= 8.0 * scale * scale, "dark={dark} scale {scale}: bolt too small ({count})");
                assert!(partial > 0, "dark={dark} scale {scale}: anti-aliased edge pixels expected");
                // Exactly one 8-connected component: no detached dots.
                let mut seen = vec![false; mask.len()];
                let mut comps = 0;
                for i in 0..mask.len() {
                    if !mask[i] || seen[i] {
                        continue;
                    }
                    comps += 1;
                    let mut stack = vec![i];
                    seen[i] = true;
                    while let Some(j) = stack.pop() {
                        let (jx, jy) = ((j as i32) % w, (j as i32) / w);
                        for dy in -1..=1 {
                            for dx in -1..=1 {
                                let (nx, ny) = (jx + dx, jy + dy);
                                if nx < 0 || ny < 0 || nx >= w || ny >= h {
                                    continue;
                                }
                                let k = (ny * w + nx) as usize;
                                if mask[k] && !seen[k] {
                                    seen[k] = true;
                                    stack.push(k);
                                }
                            }
                        }
                    }
                }
                assert_eq!(comps, 1, "dark={dark} scale {scale}: bolt must be one connected shape");
            }
        }
    }

    #[test]
    fn device_battery_parser_reads_peripherals_and_ignores_system_supplies() {
        let _lg = crate::tests::LocaleTestGuard::acquire("en");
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
        assert!(main_bat.plugged);

        // Single-pass snapshot must match individual readers identically.
        let (snap_bat, snap_devs) = read_power_supply_snapshot_in(&root);
        assert_eq!(snap_bat, Some(main_bat));
        assert_eq!(snap_devs, devs);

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

    #[test]
    fn has_bluetooth_adapter_checks_sysfs_entries() {
        let root = std::env::temp_dir().join(format!(
            "nfua-tb-bt-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        // Missing dir -> false
        assert!(!has_bluetooth_adapter_in(&root));
        // Empty dir -> false
        fs::create_dir_all(&root).unwrap();
        assert!(!has_bluetooth_adapter_in(&root));
        // Present adapter (e.g. hci0) -> true
        fs::create_dir_all(root.join("hci0")).unwrap();
        assert!(has_bluetooth_adapter_in(&root));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mixed_energy_and_charge_batteries_normalize_and_suppress_24h_eta_spikes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "nfua-mix-bat-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);

        // BAT0 reports uWh (energy_full = 24 Wh, energy_now = 12 Wh = 50%).
        let b0 = root.join("BAT0");
        fs::create_dir_all(&b0).unwrap();
        fs::write(b0.join("type"), "Battery\n").unwrap();
        fs::write(b0.join("energy_full"), "24000000\n").unwrap();
        fs::write(b0.join("energy_now"), "12000000\n").unwrap();
        fs::write(b0.join("power_now"), "6000000\n").unwrap(); // 6 W
        fs::write(b0.join("capacity"), "50\n").unwrap();
        fs::write(b0.join("status"), "Discharging\n").unwrap();

        // BAT1 reports uAh at 12V -> 24 Wh full, 24 Wh now (100%), combined 36/48 Wh = 75%!
        // Total discharging power: 6 W + (0.5 A * 12 V = 6 W) = 12 W -> 36 Wh / 12 W = 3h = 180 min!
        let b1 = root.join("BAT1");
        fs::create_dir_all(&b1).unwrap();
        fs::write(b1.join("type"), "Battery\n").unwrap();
        fs::write(b1.join("charge_full"), "2000000\n").unwrap();
        fs::write(b1.join("charge_now"), "2000000\n").unwrap();
        fs::write(b1.join("current_now"), "500000\n").unwrap();
        fs::write(b1.join("voltage_now"), "12000000\n").unwrap();
        fs::write(b1.join("capacity"), "100\n").unwrap();
        fs::write(b1.join("status"), "Idle\n").unwrap();

        let info = read_battery_in(&root).expect("mixed batteries");
        assert_eq!(info.percent, 75, "must weight 24Wh+24Wh uniformly, not mix uWh+uAh");
        assert_eq!(info.state, ChargeState::Discharging);
        assert_eq!(info.minutes, Some(180));

        // Wild >24h discharging ETA spike (tiny power_now) is suppressed cleanly.
        fs::write(b0.join("power_now"), "100000\n").unwrap(); // 0.1 W
        fs::write(b1.join("current_now"), "10000\n").unwrap(); // 0.12 W
        let spiked = read_battery_in(&root).expect("spiked ETA battery");
        assert_eq!(spiked.minutes, None, ">24h discharging ETA must be suppressed");

        // Mixed units without voltage on BAT1 fall back to capacity average rather than mixing units.
        fs::remove_file(b1.join("voltage_now")).unwrap();
        let fallback = read_battery_in(&root).expect("capacity fallback");
        assert_eq!(fallback.percent, 75);
        assert_eq!(fallback.minutes, None);

        let _ = fs::remove_dir_all(&root);
    }
}
