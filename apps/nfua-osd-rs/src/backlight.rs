//! Screen brightness device discovery & control mirroring `nfua-osd/backlight.py`:
//! - Internal laptop panels via `/sys/class/backlight` (or `$NFUA_OSD_SYSFS`)
//!   with 5% readability floor, written through logind `SetBrightness` (`zbus`)
//!   with sysfs fallback.
//! - External monitors via DDC/CI (`ddcutil` / `$NFUA_OSD_DDCUTIL`), no floor.

use serde_json::{json, Value};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use zbus::blocking::Connection;

pub const MIN_PERCENT: i32 = 5;
const LOGIND_DEST: &str = "org.freedesktop.login1";

#[derive(Debug, Clone)]
pub struct BrightnessDevice {
    pub id: String,
    pub name: String,
    pub kind: String,       // "internal" | "external"
    pub dev_type: String,   // "firmware" | "platform" | "raw" | "ddc"
    pub level: i32,
    pub raw: i64,
    pub max: Option<i64>,
    pub min: Option<i32>,
    pub bus: Option<i32>,
    pub path: Option<PathBuf>,
}

impl BrightnessDevice {
    pub fn to_public_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), json!(self.id));
        obj.insert("name".into(), json!(self.name));
        obj.insert("kind".into(), json!(self.kind));
        obj.insert("type".into(), json!(self.dev_type));
        obj.insert("level".into(), json!(self.level));
        obj.insert("raw".into(), json!(self.raw));
        obj.insert("max".into(), json!(self.max));
        if let Some(m) = self.min {
            obj.insert("min".into(), json!(m));
        }
        if let Some(b) = self.bus {
            obj.insert("bus".into(), json!(b));
        }
        Value::Object(obj)
    }
}

fn sysfs_root() -> PathBuf {
    env::var("NFUA_OSD_SYSFS")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/sys"))
}

fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn read_i64(path: &Path) -> Option<i64> {
    read_trim(path)?.parse::<i64>().ok()
}

pub fn to_percent(raw: i64, max: i64) -> i32 {
    if max <= 0 {
        return 0;
    }
    (((raw as f64) * 100.0 / (max as f64)).round() as i32).clamp(0, 100)
}

/// Lowest raw brightness allowed for an internal laptop panel (5% of max, rounded up, >= 1).
pub fn floor_raw(max: i64) -> i64 {
    if max <= 0 {
        return 0;
    }
    ((max * i64::from(MIN_PERCENT) + 99) / 100).max(1)
}

pub fn to_raw(pct: i32, max: i64) -> i64 {
    let clamped = pct.clamp(0, 100);
    let raw = ((f64::from(clamped) * (max as f64)) / 100.0).round() as i64;
    raw.max(floor_raw(max)).min(max)
}

/// Step an internal panel cleanly by at least 1 raw hardware step even on coarse
/// (e.g. 10-level) panels where small percentage increments would round back to `cur_raw`.
pub fn step_raw_and_percent(cur_raw: i64, max: i64, step_pct: i32, up: bool) -> (i64, i32) {
    if max <= 0 {
        return (0, MIN_PERCENT);
    }
    let fl = floor_raw(max);
    let cur = cur_raw.clamp(0, max);
    let cur_pct = to_percent(cur, max);
    let step = step_pct.max(1);
    let target_pct = if up {
        (cur_pct + step).min(100)
    } else {
        (cur_pct - step).max(MIN_PERCENT)
    };
    let mut raw = to_raw(target_pct, max);
    if up && cur < max && raw <= cur {
        raw = (cur + 1).min(max);
    } else if !up && cur > fl && raw >= cur {
        raw = (cur - 1).max(fl);
    }
    (raw, to_percent(raw, max).max(MIN_PERCENT))
}

fn type_rank(t: &str) -> u8 {
    match t {
        "firmware" => 0,
        "platform" => 1,
        _ => 2,
    }
}

/// Enumerate internal backlight panels from `/sys/class/backlight`, best type first.
pub fn panels() -> Vec<BrightnessDevice> {
    let base = sysfs_root().join("class").join("backlight");
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();

    let mut out = Vec::new();
    for name in names {
        let d = sysfs_root().join("class").join("backlight").join(&name);
        let Some(mx) = read_i64(&d.join("max_brightness")).filter(|&v| v > 0) else {
            continue;
        };
        let bl_power = read_i64(&d.join("bl_power")).unwrap_or(0);
        let actual = read_i64(&d.join("actual_brightness"));
        let bright = read_i64(&d.join("brightness"));
        // When DPMS is off (`bl_power != 0`) or the hardware reports `actual_brightness == 0`
        // while `brightness > 0`, trust `brightness` so waking/stepping never resets 100% -> 10%.
        let raw_opt = if bl_power != 0 || matches!((actual, bright), (Some(0), Some(b)) if b > 0) {
            bright.or(actual)
        } else {
            actual.or(bright)
        };
        let Some(raw) = raw_opt else {
            continue;
        };
        let dev_type = match read_trim(&d.join("type")).as_deref() {
            Some("firmware") => "firmware",
            Some("platform") => "platform",
            _ => "raw",
        }
        .to_string();
        out.push(BrightnessDevice {
            id: format!("backlight:{name}"),
            name,
            kind: "internal".into(),
            dev_type,
            level: to_percent(raw, mx),
            raw,
            max: Some(mx),
            min: Some(MIN_PERCENT),
            bus: None,
            path: Some(d),
        });
    }
    out.sort_by(|a, b| type_rank(&a.dev_type).cmp(&type_rank(&b.dev_type)).then(a.name.cmp(&b.name)));
    out
}

fn logind_set_subsystem(subsystem: &str, name: &str, raw: i64) -> Result<(), String> {
    let conn = if let Ok(addr) = env::var("NFUA_OSD_LOGIND_BUS") {
        if !addr.is_empty() {
            zbus::blocking::connection::Builder::address(addr.as_str())
                .map_err(|e| e.to_string())?
                .build()
                .map_err(|e| e.to_string())?
        } else {
            Connection::system().map_err(|e| e.to_string())?
        }
    } else {
        Connection::system().map_err(|e| e.to_string())?
    };

    let session_path = if let Ok(sid) = env::var("XDG_SESSION_ID") {
        if !sid.is_empty() {
            conn.call_method(
                Some(LOGIND_DEST),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "GetSession",
                &(sid.as_str(),),
            )
            .ok()
            .and_then(|m| m.body().deserialize::<zbus::zvariant::OwnedObjectPath>().ok())
            .map(|p| p.to_string())
            .unwrap_or_else(|| "/org/freedesktop/login1/session/auto".into())
        } else {
            "/org/freedesktop/login1/session/auto".into()
        }
    } else {
        "/org/freedesktop/login1/session/auto".into()
    };

    conn.call_method(
        Some(LOGIND_DEST),
        session_path.as_str(),
        Some("org.freedesktop.login1.Session"),
        "SetBrightness",
        &(subsystem, name, raw.max(0) as u32),
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn set_sysfs_or_logind(dev: &BrightnessDevice, subsystem: &str, raw: i64) -> (bool, String) {
    match logind_set_subsystem(subsystem, &dev.name, raw) {
        Ok(()) => (true, "logind".into()),
        Err(err) => {
            if let Some(ref p) = dev.path {
                if fs::write(p.join("brightness"), format!("{raw}\n")).is_ok() {
                    return (true, "sysfs".into());
                }
            }
            (
                false,
                format!("logind refused ({err}) and {} is not writable", dev.name),
            )
        }
    }
}

fn set_panel(dev: &BrightnessDevice, pct: i32) -> (bool, String) {
    let mx = dev.max.unwrap_or(100);
    let raw = to_raw(pct, mx);
    set_sysfs_or_logind(dev, "backlight", raw)
}

pub fn set_raw_level(dev: &BrightnessDevice, raw: i64) -> (bool, String) {
    if dev.kind == "kbd" {
        let mx = dev.max.unwrap_or(1).max(1);
        return set_sysfs_or_logind(dev, "leds", raw.clamp(0, mx));
    }
    if dev.kind == "internal" {
        let mx = dev.max.unwrap_or(100).max(1);
        let clamped = raw.max(floor_raw(mx)).min(mx);
        return set_sysfs_or_logind(dev, "backlight", clamped);
    }
    set_level(dev, to_percent(raw, dev.max.unwrap_or(100)))
}

/// Enumerate keyboard backlight LEDs (`/sys/class/leds/*::kbd_backlight`).
pub fn kbd_backlights() -> Vec<BrightnessDevice> {
    let base = sysfs_root().join("class").join("leds");
    let Ok(entries) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with("::kbd_backlight") || n == "kbd_backlight")
        .collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let d = base.join(&name);
        let Some(mx) = read_i64(&d.join("max_brightness")).filter(|&v| v > 0) else {
            continue;
        };
        let Some(raw) = read_i64(&d.join("brightness")) else {
            continue;
        };
        out.push(BrightnessDevice {
            id: format!("kbd:{name}"),
            name,
            kind: "kbd".into(),
            dev_type: "leds".into(),
            level: to_percent(raw, mx),
            raw: raw.clamp(0, mx),
            max: Some(mx),
            min: Some(0),
            bus: None,
            path: Some(d),
        });
    }
    out
}

pub fn step_kbd_raw_and_percent(cur_raw: i64, max: i64, up: bool) -> (i64, i32) {
    if max <= 0 {
        return (0, 0);
    }
    let cur = cur_raw.clamp(0, max);
    let step = if max <= 4 {
        1
    } else {
        ((max * 20 + 99) / 100).max(1)
    };
    let next = if up {
        (cur + step).min(max)
    } else {
        (cur - step).max(0)
    };
    (next, to_percent(next, max))
}

fn run_ddcutil(args: &[&str]) -> Option<String> {
    let exe = env::var("NFUA_OSD_DDCUTIL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ddcutil".into());
    let out = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

pub fn ddc_buses() -> Vec<i32> {
    let known = env::var("XDG_RUNTIME_DIR")
        .ok()
        .and_then(|r| read_i64(&PathBuf::from(r).join("brightness-toggle.bus")))
        .map(|n| n as i32);
    let out = run_ddcutil(&["detect", "--brief"]).unwrap_or_default();
    let mut buses = Vec::new();
    for line in out.lines() {
        if let Some((_, tail)) = line.split_once("/dev/i2c-") {
            if let Some(tok) = tail.split_whitespace().next() {
                if let Ok(n) = tok.parse::<i32>() {
                    if !buses.contains(&n) {
                        buses.push(n);
                    }
                }
            }
        }
    }
    if let Some(k) = known {
        if let Some(pos) = buses.iter().position(|&b| b == k) {
            buses.remove(pos);
            buses.insert(0, k);
        }
    }
    buses
}

pub fn ddc_vcp(bus: i32) -> Option<(i64, Option<i64>)> {
    let bus_s = bus.to_string();
    let out = run_ddcutil(&[
        "--bus",
        &bus_s,
        "--skip-ddc-checks",
        "--brief",
        "--terse",
        "getvcp",
        "10",
    ])?;
    for line in out.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.len() >= 5 && p[0] == "VCP" {
            if let Ok(cur) = p[3].parse::<i64>() {
                let mx = p[4].parse::<i64>().ok().filter(|&v| v > 0);
                return Some((cur, mx));
            }
        }
    }
    None
}

pub fn ddc_percent(cur: i64, max: Option<i64>) -> i32 {
    match max {
        Some(m) if m > 0 && m != 100 => to_percent(cur, m),
        _ => (cur as i32).clamp(0, 100),
    }
}

pub fn ddc_raw(pct: i32, max: Option<i64>) -> i64 {
    let p = pct.clamp(0, 100);
    match max {
        Some(m) if m > 0 && m != 100 => ((f64::from(p) * (m as f64)) / 100.0).round() as i64,
        _ => i64::from(p),
    }
}

fn ddc_set(bus: i32, pct: i32, max: Option<i64>) -> (bool, String) {
    let mx = max.or_else(|| ddc_vcp(bus).and_then(|(_, m)| m));
    let bus_s = bus.to_string();
    let raw_s = ddc_raw(pct, mx).to_string();
    let ok = run_ddcutil(&[
        "--bus",
        &bus_s,
        "--skip-ddc-checks",
        "--noverify",
        "setvcp",
        "10",
        &raw_s,
    ])
    .is_some();
    if ok {
        (true, "ddc/ci".into())
    } else {
        (false, format!("ddcutil failed on bus {bus}"))
    }
}

pub fn monitors() -> Vec<BrightnessDevice> {
    let mut out = Vec::new();
    for bus in ddc_buses() {
        if let Some((cur, mx)) = ddc_vcp(bus) {
            out.push(BrightnessDevice {
                id: format!("ddc:{bus}"),
                name: format!("i2c-{bus}"),
                kind: "external".into(),
                dev_type: "ddc".into(),
                level: ddc_percent(cur, mx),
                raw: cur,
                max: mx,
                min: None,
                bus: Some(bus),
                path: None,
            });
        }
    }
    out
}

pub fn devices(include_ddc: bool) -> Vec<BrightnessDevice> {
    let mut list = panels();
    if include_ddc {
        list.extend(monitors());
    }
    list
}

pub fn choose<'a>(devs: &'a [BrightnessDevice], preferred: &str) -> Option<&'a BrightnessDevice> {
    if preferred != "auto" {
        if let Some(d) = devs.iter().find(|d| d.id == preferred) {
            return Some(d);
        }
    }
    devs.iter().find(|d| d.kind == "internal")
}

pub fn find(dev_id: &str) -> Option<BrightnessDevice> {
    if dev_id.starts_with("backlight:") {
        return panels().into_iter().find(|p| p.id == dev_id);
    }
    if dev_id.starts_with("kbd:") {
        return kbd_backlights().into_iter().find(|k| k.id == dev_id);
    }
    if let Some(rest) = dev_id.strip_prefix("ddc:") {
        let bus: i32 = rest.parse().ok()?;
        let (cur, mx) = ddc_vcp(bus)?;
        return Some(BrightnessDevice {
            id: dev_id.to_string(),
            name: format!("i2c-{bus}"),
            kind: "external".into(),
            dev_type: "ddc".into(),
            level: ddc_percent(cur, mx),
            raw: cur,
            max: mx,
            min: None,
            bus: Some(bus),
            path: None,
        });
    }
    None
}

pub fn set_level(dev: &BrightnessDevice, pct: i32) -> (bool, String) {
    if dev.kind == "kbd" {
        let mx = dev.max.unwrap_or(1).max(1);
        let raw = ((f64::from(pct.clamp(0, 100)) * (mx as f64)) / 100.0).round() as i64;
        return set_raw_level(dev, raw);
    }
    if dev.kind == "internal" {
        set_panel(dev, pct)
    } else {
        ddc_set(dev.bus.unwrap_or(0), pct, dev.max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_backlight_floor_and_ddc_scaling() {
        assert_eq!(floor_raw(96000), 4800);
        assert_eq!(floor_raw(4882), 245);
        assert_eq!(floor_raw(10), 1);
        assert_eq!(to_raw(0, 96000), 4800);
        assert_eq!(to_raw(50, 96000), 48000);
        assert_eq!(to_raw(100, 96000), 96000);

        assert_eq!(ddc_raw(35, Some(255)), 89);
        assert_eq!(ddc_raw(0, Some(100)), 0);
        assert_eq!(ddc_percent(89, Some(255)), 35);

        // 10-level panel rounding: stepping 5% never gets stuck on same raw value
        assert_eq!(step_raw_and_percent(4, 10, 5, true), (5, 50));
        assert_eq!(step_raw_and_percent(5, 10, 5, false), (4, 40));
        assert_eq!(step_raw_and_percent(2, 10, 4, true), (3, 30));

        // Keyboard backlight stepping on discrete 0..3 LEDs
        assert_eq!(step_kbd_raw_and_percent(0, 3, true), (1, 33));
        assert_eq!(step_kbd_raw_and_percent(1, 3, true), (2, 67));
        assert_eq!(step_kbd_raw_and_percent(1, 3, false), (0, 0));
    }

    #[test]
    fn test_dpms_off_reads_brightness_and_kbd_backlight_enumeration() {
        let _g = crate::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = env::var_os("NFUA_OSD_SYSFS");
        let dir = env::temp_dir().join(format!("nfua-osd-bl-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bl = dir.join("class/backlight/intel_backlight");
        fs::create_dir_all(&bl).unwrap();
        fs::write(bl.join("max_brightness"), "1000\n").unwrap();
        fs::write(bl.join("brightness"), "1000\n").unwrap();
        fs::write(bl.join("actual_brightness"), "0\n").unwrap();
        fs::write(bl.join("bl_power"), "4\n").unwrap();
        fs::write(bl.join("type"), "raw\n").unwrap();

        let led = dir.join("class/leds/tpacpi::kbd_backlight");
        fs::create_dir_all(&led).unwrap();
        fs::write(led.join("max_brightness"), "2\n").unwrap();
        fs::write(led.join("brightness"), "1\n").unwrap();

        env::set_var("NFUA_OSD_SYSFS", &dir);
        let p = panels();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].level, 100, "DPMS off must read brightness instead of actual_brightness=0");
        assert_eq!(p[0].raw, 1000);

        let kbds = kbd_backlights();
        assert_eq!(kbds.len(), 1);
        assert_eq!(kbds[0].id, "kbd:tpacpi::kbd_backlight");
        assert_eq!(kbds[0].raw, 1);
        assert_eq!(kbds[0].max, Some(2));

        match prev {
            Some(v) => env::set_var("NFUA_OSD_SYSFS", v),
            None => env::remove_var("NFUA_OSD_SYSFS"),
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
