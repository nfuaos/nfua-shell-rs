//! Shared contract definitions for `nfua-osd-rs`: app names, socket/config paths,
//! and the complete settings key table matching `nfua-osd`.

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::{config, ipc, paths};
use serde_json::{Map, Value};
use std::env;
use std::path::PathBuf;

pub const APP: &str = "nfua-osd";
pub const CONFIG_APP: &str = "osd";
pub const POSITIONS: &[&str] = &[
    "top-left",
    "top-center",
    "top-right",
    "bottom-left",
    "bottom-right",
];

/// Path to the daemon Unix domain socket (`$NFUA_OSD_SERVER` or `$XDG_RUNTIME_DIR/nfua-osd-<uid>.sock`).
pub fn socket_path() -> PathBuf {
    ipc::socket_path(APP, false)
}

/// Path to the settings file (`$NFUA_OSD_CONFIG` or `~/.config/nfua/osd/config.json`).
pub fn config_file() -> PathBuf {
    if let Ok(given) = env::var(paths::env_name(APP, "CONFIG")) {
        if !given.is_empty() {
            return PathBuf::from(given);
        }
    }
    paths::config_dir(CONFIG_APP)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Config).join("nfua").join(CONFIG_APP))
        .join("config.json")
}

/// Build the exact 16-key specification table matching Python `nfua-osd/wire.py`.
pub fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "enabled",
        KeySpec::bool(
            true,
            "show the panel (off: the volume keys still change the volume, nothing is shown)",
        ),
    );
    t.insert(
        "timeout",
        KeySpec::int(
            3000,
            1000,
            30000,
            "milliseconds the panel stays after the last change (it never goes while the pointer is on it)",
        ),
    );
    t.insert(
        "step",
        KeySpec::int(2, 1, 20, "volume step of the keys in percent (classic: 2)"),
    );
    t.insert(
        "show_media",
        KeySpec::bool(
            true,
            "the wider panel with the playing media's title, artist and previous / play-pause / next (MPRIS) when a player has something",
        ),
    );
    t.insert(
        "brightness_step",
        KeySpec::int(
            10,
            1,
            50,
            "brightness step of `brightness up|down` (the laptop keys) in percent",
        ),
    );
    t.insert(
        "brightness_device",
        KeySpec::text(
            "auto",
            80,
            false,
            "what the brightness keys and plain `brightness N` change: auto (the laptop panel, else nothing: only shown) or an id from --get-brightness, e.g. backlight:intel_backlight or ddc:5",
        ),
    );
    t.insert(
        "screen_off_command",
        KeySpec::text(
            "",
            300,
            true,
            "what `nfua-osd screen-off` runs instead of DPMS force off (a command line; empty: `xset dpms force off`)",
        ),
    );
    t.insert(
        "nightlight_strength",
        KeySpec::int(
            50,
            0,
            100,
            "night light strength (0 = 6500 K, 100 = 2000 K)",
        ),
    );
    t.insert(
        "nightlight_schedule",
        KeySpec::word(
            "off",
            &["off", "hours", "sunset"],
            "night light schedule: off (only on / off now), hours (from -> to) or sunset (sunset -> sunrise at nightlight_lat / nightlight_lon; empty: the hours)",
        ),
    );
    t.insert(
        "nightlight_from",
        KeySpec::text("21:00", 5, true, "night light starts (HH:MM, schedule hours)"),
    );
    t.insert(
        "nightlight_to",
        KeySpec::text("07:00", 5, true, "night light ends (HH:MM, schedule hours)"),
    );
    t.insert(
        "nightlight_lat",
        KeySpec::text(
            "",
            12,
            true,
            "latitude for sunset / sunrise (e.g. 50.45; empty: hours)",
        ),
    );
    t.insert(
        "nightlight_lon",
        KeySpec::text("", 12, true, "longitude for sunset / sunrise (e.g. 30.52)"),
    );
    t.insert(
        "nightlight_fade_ms",
        KeySpec::int(2000, 0, 600000, "night light fade in milliseconds"),
    );
    t.insert(
        "airplane_key",
        KeySpec::word(
            "auto",
            &["auto", "toggle", "show"],
            "what the airplane mode key (XF86RFKill) does: auto (only show the state when the kernel's rfkill input handler toggles the radios itself, else toggle), toggle, show",
        ),
    );
    t.insert(
        "position",
        KeySpec::word(
            "top-left",
            POSITIONS,
            "corner of the work area (classic: top-left)",
        ),
    );
    t
}

/// Typed snapshot of the OSD settings read from disk.
#[derive(Debug, Clone)]
pub struct OsdSettings {
    pub enabled: bool,
    pub timeout_ms: u64,
    pub step: i32,
    pub show_media: bool,
    pub brightness_step: i32,
    pub brightness_device: String,
    pub screen_off_command: String,
    pub nightlight_strength: i32,
    pub nightlight_schedule: String,
    pub nightlight_from: String,
    pub nightlight_to: String,
    pub nightlight_lat: Option<f64>,
    pub nightlight_lon: Option<f64>,
    pub nightlight_fade_ms: i64,
    pub airplane_key: String,
    pub position: String,
}

fn parse_coord(v: Option<&Value>, min: f64, max: f64) -> Option<f64> {
    let n = v.and_then(|val| {
        val.as_f64()
            .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    })?;
    if n.is_finite() && (min..=max).contains(&n) {
        Some(n)
    } else {
        None
    }
}

impl OsdSettings {
    pub fn load() -> Self {
        let keys = key_table();
        let mut disk = config::read(&config_file());
        for k in ["nightlight_lat", "nightlight_lon"] {
            if let Some(n) = disk.get(k).and_then(Value::as_f64) {
                disk.insert(k.to_string(), Value::String(n.to_string()));
            }
        }
        let eff = keys.effective(&disk);
        Self::from_effective(&eff)
    }

    pub fn from_effective(eff: &Map<String, Value>) -> Self {
        let enabled = eff.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let timeout_ms = eff
            .get("timeout")
            .and_then(Value::as_i64)
            .unwrap_or(3000)
            .clamp(1000, 30000) as u64;
        let step = eff
            .get("step")
            .and_then(Value::as_i64)
            .unwrap_or(2)
            .clamp(1, 20) as i32;
        let show_media = eff
            .get("show_media")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let brightness_step = eff
            .get("brightness_step")
            .and_then(Value::as_i64)
            .unwrap_or(10)
            .clamp(1, 50) as i32;
        let brightness_device = eff
            .get("brightness_device")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string();
        let screen_off_command = eff
            .get("screen_off_command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let nightlight_strength = eff
            .get("nightlight_strength")
            .and_then(Value::as_i64)
            .unwrap_or(50)
            .clamp(0, 100) as i32;
        let nightlight_schedule = eff
            .get("nightlight_schedule")
            .and_then(Value::as_str)
            .unwrap_or("off")
            .to_string();
        let nightlight_from = eff
            .get("nightlight_from")
            .and_then(Value::as_str)
            .unwrap_or("21:00")
            .to_string();
        let nightlight_to = eff
            .get("nightlight_to")
            .and_then(Value::as_str)
            .unwrap_or("07:00")
            .to_string();
        let nightlight_lat = parse_coord(eff.get("nightlight_lat"), -90.0, 90.0);
        let nightlight_lon = parse_coord(eff.get("nightlight_lon"), -180.0, 180.0);
        let nightlight_fade_ms = eff
            .get("nightlight_fade_ms")
            .and_then(Value::as_i64)
            .unwrap_or(2000)
            .clamp(0, 600000);
        let airplane_key = eff
            .get("airplane_key")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string();
        let position = eff
            .get("position")
            .and_then(Value::as_str)
            .unwrap_or("top-left")
            .to_string();
        Self {
            enabled,
            timeout_ms,
            step,
            show_media,
            brightness_step,
            brightness_device,
            screen_off_command,
            nightlight_strength,
            nightlight_schedule,
            nightlight_from,
            nightlight_to,
            nightlight_lat,
            nightlight_lon,
            nightlight_fade_ms,
            airplane_key,
            position,
        }
    }
}
