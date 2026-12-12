//! 1:1 backend model for `nfua-presets-rs`:
//! - Presets store (`~/.config/nfua/presets/settings.json`) & state (`~/.local/state/nfua/presets/state.json`)
//! - Agent-session / automation dry-run safety gate & test-harness path/command fence
//! - Key-value file updater (`environment.d`, `MangoHud.conf`, Proton `user_settings.py`)
//! - Levers & Engine (plan, snapshot, apply, restore, recover, `--sync-fps`, `--game-env`, session ref-count)
//! - Start button logo patterns & program rules (`~/.config/nfua/taskbar/logo-patterns.json`, contract v1)

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};

use crate::l10n;

pub const APP: &str = "nfua-presets";
pub const ID: &str = "presets";
pub const DISPLAY_NAME: &str = "Performance Presets";
pub const VERSION: &str = "0.1.0";

pub const GPU_BUS_NAME: &str = "io.github.nfuaos.Gpu1";
pub const GPU_OBJ_PATH: &str = "/io/github/nfuaos/Gpu1";

pub const MIN_PRESETS: usize = 2;
pub const MAX_PRESETS: usize = 6;
pub const ICONS: &[&str] = &[
    "presets.maxfps",
    "presets.smooth",
    "presets.normal",
    "presets.custom",
];
pub const PLACES: &[&str] = &["max-fps", "smooth", "normal"];
pub const COLOUR_KEYS: &[(&str, &str)] = &[
    ("colour_max_fps", "max-fps"),
    ("colour_smooth", "smooth"),
    ("colour_normal", "normal"),
];
pub const SETTINGS_ORDER: &[&str] = &[
    "compositor",
    "gamemode_cpu",
    "gamemode",
    "fps_cap",
    "vsync",
    "gpu_watts",
    "power_plan",
];
pub const ENVD_NAME: &str = "proton-fps-limit.conf";
pub const GL_NVIDIA: &str = "__GL_SYNC_TO_VBLANK";
pub const GL_MESA: &str = "vblank_mode";
pub const ENVD_RETIRE: &[&str] = &[
    "DXVK_FRAME_RATE",
    "VKD3D_FRAME_RATE",
    "DXVK_CONFIG",
    "__GL_SYNC_TO_VBLANK",
    "vblank_mode",
];
pub const KV_HEADER: &str =
    "# lines marked by Performance Presets (nfua-presets) are changed by its presets";

pub const WHEN_NOW: &str = "now";
pub const WHEN_GAMES: &str = "games started from now on";
pub const WHEN_LIVE_MH: &str = "now, in games running with MangoHud that read its config file";
pub const WHEN_GM_ON: &str = "the next time Game Mode turns on";
pub const NOT_YET: &str = "not available yet";
pub const NOT_GPU: &str = "not on this GPU";

pub const REFUSED_GAME: &str = "a game is running: the compositor stays off while it runs";
pub const REFUSED_RESTORE_GAME: &str =
    "a game is running: settings cannot be reverted while a game is still running";

pub const AGENT_GATE: &str = "started from an automation session (agent-session variables): \
    Performance Presets only lists and plans here (--list --json, --apply NAME --plan); \
    the user applies presets";

pub fn display_name() -> &'static str {
    i18n::tr(DISPLAY_NAME)
}

pub fn icon_title(slot: &str) -> &'static str {
    match slot {
        "presets.maxfps" => i18n::tr("Speed"),
        "presets.smooth" => i18n::tr("Gauge"),
        "presets.normal" => i18n::tr("Back"),
        "presets.beauty" => i18n::tr("Sparkle"),
        _ => i18n::tr("Flash"),
    }
}

pub fn setting_title(key: &str) -> &'static str {
    match key {
        "compositor" => i18n::tr("Compositor"),
        "gamemode" => i18n::tr("Game Mode"),
        "gamemode_cpu" => i18n::tr("Game Mode CPUs"),
        "fps_cap" => i18n::tr("Frame cap"),
        "vsync" => i18n::tr("V-Sync"),
        "gpu_watts" => i18n::tr("GPU power limit"),
        "power_plan" => i18n::tr("Power plan"),
        _ => i18n::tr("Setting"),
    }
}

pub fn plan_title(plan: &str) -> &str {
    match plan {
        "balanced" => i18n::tr("Balanced"),
        "power-saver" => i18n::tr("Power saver"),
        "performance" => i18n::tr("High performance"),
        "max-performance" => i18n::tr("Maximum performance"),
        other => other,
    }
}

pub fn cpu_title(mode: &str) -> &str {
    match mode {
        "auto" => i18n::tr("automatic split"),
        "manual" => i18n::tr("your CPU map"),
        "off" => i18n::tr("no split"),
        other => other,
    }
}

pub fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn config_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_PRESETS_CONFIG") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    paths::app_dir(XdgKind::Config, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(ID))
        .join("settings.json")
}

pub fn state_path() -> PathBuf {
    paths::app_dir(XdgKind::State, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::State).join("nfua").join(ID))
        .join("state.json")
}

pub fn logo_patterns_path() -> PathBuf {
    paths::app_dir(XdgKind::Config, "taskbar")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("taskbar"))
        .join("logo-patterns.json")
}

// ---------------------------------------------------------------------------
// Fence & Automation Gate
// ---------------------------------------------------------------------------

pub fn in_automation_env(env_map: &HashMap<String, String>) -> bool {
    if env_map
        .get("NFUA_AUTOMATION")
        .is_some_and(|v| !v.is_empty() && v != "0")
    {
        return true;
    }
    env_map
        .iter()
        .any(|(k, v)| nfua_common_rs::agent_gate::is_agent_env_pair(k.as_bytes(), v.as_bytes()))
}

pub fn in_automation() -> bool {
    paths::in_automation() || nfua_common_rs::agent_gate::current_env_is_agent()
}

pub fn gate(env_map: Option<&HashMap<String, String>>) -> Option<&'static str> {
    let blocked = match env_map {
        Some(m) => in_automation_env(m),
        None => in_automation(),
    };
    if blocked {
        Some(AGENT_GATE)
    } else {
        None
    }
}

pub fn in_harness(env_map: Option<&HashMap<String, String>>) -> bool {
    match env_map {
        Some(m) => {
            m.get("NFUA_HARNESS").is_some_and(|v| !v.is_empty())
                || m.get("NFUA_COMMON_HIDDEN").is_some_and(|v| !v.is_empty())
        }
        None => {
            env::var("NFUA_HARNESS").is_ok_and(|v| !v.is_empty())
                || env::var("NFUA_COMMON_HIDDEN").is_ok_and(|v| !v.is_empty())
        }
    }
}

fn fence_root(env_map: Option<&HashMap<String, String>>) -> Option<PathBuf> {
    let raw = match env_map {
        Some(m) => m.get("NFUA_PRESETS_FENCE").cloned(),
        None => env::var("NFUA_PRESETS_FENCE").ok(),
    }?;
    if raw.is_empty() {
        return None;
    }
    Some(fs::canonicalize(&raw).unwrap_or_else(|_| PathBuf::from(raw)))
}

fn path_inside(path: &Path, top: &Path) -> bool {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| {
        // Resolve nearest existing ancestor
        let mut cur = path.to_path_buf();
        let mut tail = Vec::new();
        while !cur.exists() {
            if let Some(name) = cur.file_name() {
                tail.push(name.to_os_string());
            } else {
                break;
            }
            if !cur.pop() {
                break;
            }
        }
        let mut base = fs::canonicalize(&cur).unwrap_or(cur);
        for part in tail.into_iter().rev() {
            base.push(part);
        }
        base
    });
    resolved == top || resolved.starts_with(top)
}

pub fn check_path(path: &Path, env_map: Option<&HashMap<String, String>>) -> Result<(), String> {
    if !in_harness(env_map) {
        return Ok(());
    }
    let Some(top) = fence_root(env_map) else {
        return Err(format!(
            "test harness without NFUA_PRESETS_FENCE: nothing is written ({})",
            path.display()
        ));
    };
    if !path_inside(path, &top) {
        return Err(format!("outside the test fence: {}", path.display()));
    }
    Ok(())
}

pub fn check_command(path: &Path, env_map: Option<&HashMap<String, String>>) -> Result<(), String> {
    if !in_harness(env_map) {
        return Ok(());
    }
    let Some(top) = fence_root(env_map) else {
        return Err(format!(
            "test harness: {} is not a stand-in inside the fence",
            path.display()
        ));
    };
    if !path_inside(path, &top) {
        return Err(format!(
            "test harness: {} is not a stand-in inside the fence",
            path.display()
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Colour & Glow helpers
// ---------------------------------------------------------------------------

pub fn is_valid_hex(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 7 && b[0] == b'#' && b[1..].iter().all(|c| c.is_ascii_hexdigit())
}

pub fn normalize_hex(s: &str) -> Option<String> {
    let t = s.trim();
    if is_valid_hex(t) {
        Some(t.to_ascii_lowercase())
    } else {
        None
    }
}

pub fn parse_rgb(hex: &str) -> (u8, u8, u8) {
    let h = hex.trim_start_matches('#');
    if h.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&h[0..2], 16),
            u8::from_str_radix(&h[2..4], 16),
            u8::from_str_radix(&h[4..6], 16),
        ) {
            return (r, g, b);
        }
    }
    (56, 189, 248)
}

/// Exact Python `store.glow_colour`: RGB -> HLS, lift lightness to `max(0.68, l + (1 - l) * 0.25)`, HLS -> RGB.
pub fn glow_colour(preset: &Preset) -> Option<String> {
    if preset.restore {
        return None;
    }
    let hex = normalize_hex(&preset.colour)?;
    let (r8, g8, b8) = parse_rgb(&hex);
    let (r, g, b) = (r8 as f64 / 255.0, g8 as f64 / 255.0, b8 as f64 / 255.0);
    let maxc = r.max(g).max(b);
    let minc = r.min(g).min(b);
    let l = (minc + maxc) / 2.0;
    let (h, s) = if (maxc - minc).abs() < 1e-12 {
        (0.0, 0.0)
    } else {
        let d = maxc - minc;
        let s = if l <= 0.5 {
            d / (maxc + minc)
        } else {
            d / (2.0 - maxc - minc)
        };
        let rc = (maxc - r) / d;
        let gc = (maxc - g) / d;
        let bc = (maxc - b) / d;
        let mut h = if (r - maxc).abs() < 1e-12 {
            bc - gc
        } else if (g - maxc).abs() < 1e-12 {
            2.0 + rc - bc
        } else {
            4.0 + gc - rc
        };
        h = (h / 6.0).rem_euclid(1.0);
        (h, s)
    };
    let nl = (l + (1.0 - l) * 0.25).clamp(0.68, 1.0);
    let (nr, ng, nb) = if s.abs() < 1e-12 {
        (nl, nl, nl)
    } else {
        let m2 = if nl <= 0.5 {
            nl * (1.0 + s)
        } else {
            nl + s - (nl * s)
        };
        let m1 = 2.0 * nl - m2;
        let v = |mut hue: f64| -> f64 {
            hue = hue.rem_euclid(1.0);
            if hue < 1.0 / 6.0 {
                m1 + (m2 - m1) * hue * 6.0
            } else if hue < 0.5 {
                m2
            } else if hue < 2.0 / 3.0 {
                m1 + (m2 - m1) * (2.0 / 3.0 - hue) * 6.0
            } else {
                m1
            }
        };
        (v(h + 1.0 / 3.0), v(h), v(h - 1.0 / 3.0))
    };
    Some(format!(
        "#{:02x}{:02x}{:02x}",
        (nr * 255.0).round().clamp(0.0, 255.0) as u8,
        (ng * 255.0).round().clamp(0.0, 255.0) as u8,
        (nb * 255.0).round().clamp(0.0, 255.0) as u8
    ))
}

// ---------------------------------------------------------------------------
// Preset Data Structures & Store
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FpsCap {
    Auto,
    Fixed(u32), // 0 = no cap, 1..=FPS_CAP_MAX
}

impl FpsCap {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Auto => json!("auto"),
            Self::Fixed(n) => json!(*n),
        }
    }

    pub fn from_json(v: &Value) -> Result<Option<Self>, String> {
        if v.is_null() {
            return Ok(None);
        }
        if v.as_str() == Some("auto") {
            return Ok(Some(Self::Auto));
        }
        if let Some(n) = v.as_i64() {
            if (0..=i64::from(FPS_CAP_MAX)).contains(&n) {
                return Ok(Some(Self::Fixed(n as u32)));
            }
        }
        Err(format!("fps_cap: 0 (no cap), 1 to {FPS_CAP_MAX}, \"auto\" or null"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PresetSettings {
    pub compositor: Option<bool>,
    pub gamemode_cpu: Option<String>, // "auto" | "manual" | "off"
    pub gamemode: Option<bool>,
    pub fps_cap: Option<FpsCap>,
    pub vsync: Option<bool>,
    pub gpu_watts: Option<u32>,     // 30..=1000
    pub power_plan: Option<String>, // "balanced" | "power-saver" | "performance"
}

impl PresetSettings {
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("compositor".into(), self.compositor.map(Value::Bool).unwrap_or(Value::Null));
        m.insert(
            "gamemode_cpu".into(),
            self.gamemode_cpu.clone().map(Value::String).unwrap_or(Value::Null),
        );
        m.insert("gamemode".into(), self.gamemode.map(Value::Bool).unwrap_or(Value::Null));
        m.insert(
            "fps_cap".into(),
            self.fps_cap.as_ref().map(|f| f.to_json()).unwrap_or(Value::Null),
        );
        m.insert("vsync".into(), self.vsync.map(Value::Bool).unwrap_or(Value::Null));
        m.insert(
            "gpu_watts".into(),
            self.gpu_watts.map(|w| json!(w)).unwrap_or(Value::Null),
        );
        m.insert(
            "power_plan".into(),
            self.power_plan.clone().map(Value::String).unwrap_or(Value::Null),
        );
        Value::Object(m)
    }

    pub fn from_json(v: &Value) -> Result<Self, String> {
        let Some(obj) = v.as_object() else {
            return Ok(Self::default());
        };
        let mut st = Self::default();
        for (k, val) in obj {
            if k == "window_effects" {
                continue; // dropped in Beta 1
            }
            if val.is_null() {
                continue;
            }
            match k.as_str() {
                "compositor" => {
                    st.compositor = Some(val.as_bool().ok_or("compositor: true, false or null")?);
                }
                "gamemode" => {
                    st.gamemode = Some(val.as_bool().ok_or("gamemode: true, false or null")?);
                }
                "vsync" => {
                    st.vsync = Some(val.as_bool().ok_or("vsync: true, false or null")?);
                }
                "gamemode_cpu" => {
                    let s = val
                        .as_str()
                        .ok_or("gamemode_cpu: auto, manual, off or null")?;
                    if matches!(s, "auto" | "manual" | "off") {
                        st.gamemode_cpu = Some(s.to_string());
                    } else {
                        return Err("gamemode_cpu: auto, manual, off or null".into());
                    }
                }
                "fps_cap" => {
                    st.fps_cap = FpsCap::from_json(val)?;
                }
                "gpu_watts" => {
                    let n = val.as_i64().ok_or("gpu_watts: 30 to 1000 or null")?;
                    if (30..=1000).contains(&n) {
                        st.gpu_watts = Some(n as u32);
                    } else {
                        return Err("gpu_watts: 30 to 1000 or null".into());
                    }
                }
                "power_plan" => {
                    let s = val.as_str().ok_or("power_plan: a plan name or null")?;
                    let ok = !s.is_empty()
                        && s.len() <= 32
                        && s.as_bytes()[0].is_ascii_lowercase()
                        && s.bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
                    if ok {
                        st.power_plan = Some(s.to_string());
                    } else {
                        return Err("power_plan: a plan name or null".into());
                    }
                }
                other => return Err(format!("unknown setting {other}")),
            }
        }
        Ok(st)
    }

    pub fn active_pairs(&self) -> Vec<(&'static str, Value)> {
        let mut out = Vec::new();
        if let Some(v) = self.compositor {
            out.push(("compositor", json!(v)));
        }
        if let Some(ref v) = self.gamemode_cpu {
            out.push(("gamemode_cpu", json!(v)));
        }
        if let Some(v) = self.gamemode {
            out.push(("gamemode", json!(v)));
        }
        if let Some(ref v) = self.fps_cap {
            out.push(("fps_cap", v.to_json()));
        }
        if let Some(v) = self.vsync {
            out.push(("vsync", json!(v)));
        }
        if let Some(v) = self.gpu_watts {
            out.push(("gpu_watts", json!(v)));
        }
        if let Some(ref v) = self.power_plan {
            out.push(("power_plan", json!(v)));
        }
        out
    }

    pub fn get_value(&self, key: &str) -> Option<Value> {
        match key {
            "compositor" => self.compositor.map(Value::Bool),
            "gamemode_cpu" => self.gamemode_cpu.clone().map(Value::String),
            "gamemode" => self.gamemode.map(Value::Bool),
            "fps_cap" => self.fps_cap.as_ref().map(|f| f.to_json()),
            "vsync" => self.vsync.map(Value::Bool),
            "gpu_watts" => self.gpu_watts.map(|w| json!(w)),
            "power_plan" => self.power_plan.clone().map(Value::String),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preset {
    pub id: String,
    pub name: String,
    pub colour: String,
    pub icon: String,
    pub icon_file: Option<String>,
    pub show_text: bool,
    pub restore: bool,
    pub settings: PresetSettings,
}

impl Preset {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "colour": self.colour,
            "icon": self.icon,
            "icon_file": self.icon_file,
            "show_text": self.show_text,
            "restore": self.restore,
            "settings": self.settings.to_json(),
        })
    }
}

pub fn default_presets() -> Vec<Preset> {
    vec![
        Preset {
            id: "max-fps".into(),
            name: "Max FPS".into(),
            colour: "#ff374b".into(),
            icon: "presets.maxfps".into(),
            icon_file: None,
            show_text: true,
            restore: false,
            settings: PresetSettings {
                compositor: Some(false),
                gamemode_cpu: None,
                gamemode: None,
                fps_cap: Some(FpsCap::Fixed(0)),
                vsync: Some(false),
                gpu_watts: None,
                power_plan: Some("max-performance".into()),
            },
        },
        Preset {
            id: "smooth".into(),
            name: "Max smoothness".into(),
            colour: "#a855f7".into(),
            icon: "presets.smooth".into(),
            icon_file: None,
            show_text: true,
            restore: false,
            settings: PresetSettings {
                compositor: Some(false),
                gamemode_cpu: None,
                gamemode: None,
                fps_cap: Some(FpsCap::Auto),
                vsync: Some(true),
                gpu_watts: None,
                power_plan: None,
            },
        },
        Preset {
            id: "normal".into(),
            name: "Normal".into(),
            colour: "#ffffff".into(),
            icon: "presets.normal".into(),
            icon_file: None,
            show_text: true,
            restore: true,
            settings: PresetSettings::default(),
        },
    ]
}

fn slugify(name: &str, fallback: &str) -> String {
    let mut s = String::new();
    let mut dash = false;
    for ch in name.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            s.push(c);
            dash = false;
        } else if !s.is_empty() && !dash {
            s.push('-');
            dash = true;
        }
    }
    let trimmed = s.trim_matches('-').to_string();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed
    }
}

fn between_presets_err() -> String {
    l10n::fill(
        "between {min} and {max} presets",
        &[("min", &MIN_PRESETS.to_string()), ("max", &MAX_PRESETS.to_string())],
    )
}

pub fn check_presets(items: &[Preset]) -> Result<Vec<Preset>, String> {
    if items.len() < MIN_PRESETS || items.len() > MAX_PRESETS {
        return Err(between_presets_err());
    }
    let mut out = Vec::with_capacity(items.len());
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for (i, p) in items.iter().enumerate() {
        let name = p.name.trim().to_string();
        if name.is_empty() || name.chars().count() > 32 {
            return Err(l10n::fill("preset {n}: a name of 1 to 32 characters", &[("n", &(i + 1).to_string())]));
        }
        let low = name.to_lowercase();
        if !names.insert(low) {
            return Err(l10n::fill("two presets are called {name}", &[("name", &name)]));
        }
        let mut pid = if p.id.trim().is_empty() {
            slugify(&name, &format!("p{i}"))
        } else {
            p.id.trim().to_string()
        };
        if ids.contains(&pid) {
            let base = pid.clone();
            let mut n = i + 1;
            while ids.contains(&pid) {
                pid = format!("{base}-{n}");
                n += 1;
            }
        }
        ids.insert(pid.clone());
        let colour = normalize_hex(&p.colour).unwrap_or_else(|| "#6b6b6b".into());
        let icon = if ICONS.contains(&p.icon.as_str()) {
            p.icon.clone()
        } else {
            "presets.custom".into()
        };
        let icon_file = match &p.icon_file {
            Some(f) => {
                let t = f.trim();
                if t.is_empty() {
                    None
                } else if t.len() > 4096 || t.contains('\0') {
                    return Err(l10n::fill("preset {name}: icon_file must be a path or null", &[("name", &name)]));
                } else {
                    Some(t.to_string())
                }
            }
            None => None,
        };
        out.push(Preset {
            id: pid,
            name,
            colour,
            icon,
            icon_file,
            show_text: p.show_text,
            restore: p.restore,
            settings: p.settings.clone(),
        });
    }
    Ok(out)
}

/// Largest picture file the wheel will try to decode as a preset icon.
pub const ICON_FILE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// A preset picture is only decoded when it is a regular file of sane size, so a config
/// pointing at a FIFO, a device or a huge file can never hang or bloat the wheel.
pub fn icon_file_loadable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0 && m.len() <= ICON_FILE_MAX_BYTES)
}

fn parse_presets_json(arr: &[Value]) -> Result<Vec<Preset>, String> {
    if arr.len() < MIN_PRESETS || arr.len() > MAX_PRESETS {
        return Err(between_presets_err());
    }
    let mut raw = Vec::with_capacity(arr.len());
    for (i, v) in arr.iter().enumerate() {
        let Some(obj) = v.as_object() else {
            return Err(l10n::fill("preset {n} is not an object", &[("n", &(i + 1).to_string())]));
        };
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let colour = obj
            .get("colour")
            .and_then(Value::as_str)
            .unwrap_or("#6b6b6b")
            .to_string();
        let icon = obj
            .get("icon")
            .and_then(Value::as_str)
            .unwrap_or("presets.custom")
            .to_string();
        let icon_file = obj
            .get("icon_file")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let show_text = obj
            .get("show_text")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let restore = obj.get("restore").and_then(Value::as_bool).unwrap_or(false);
        let settings = PresetSettings::from_json(obj.get("settings").unwrap_or(&Value::Null))
            .map_err(|e| format!("preset {name}: {e}"))?;
        raw.push(Preset {
            id,
            name,
            colour,
            icon,
            icon_file,
            show_text,
            restore,
            settings,
        });
    }
    check_presets(&raw)
}

pub fn filter_visible(items: Vec<Preset>) -> Vec<Preset> {
    let kept: Vec<Preset> = items.into_iter().filter(|p| p.id != "beauty").collect();
    if kept.len() >= MIN_PRESETS {
        kept
    } else {
        default_presets()
    }
}

/// Marker written by the retired scheduler-coupling migration, which switched Game Mode on for
/// untouched built-in Max FPS / Max smoothness presets.
pub const LEGACY_GAMEMODE_MARKER: &str = "gamemode_sched_coupled";

/// Undo the retired Game Mode coupling: a built-in Max FPS / Max smoothness preset that still
/// equals its default except for `gamemode: true` (and the file carries the old marker) gets its
/// pure FPS + V-Sync defaults back. Presets the user changed in any other way are left alone.
pub fn migrate_legacy_gamemode(data: &Map<String, Value>, items: &mut [Preset]) -> bool {
    if data.get(LEGACY_GAMEMODE_MARKER).and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let defs = default_presets();
    let mut changed = false;
    for p in items.iter_mut() {
        if p.restore || !(p.id == "max-fps" || p.id == "smooth") || p.settings.gamemode != Some(true) {
            continue;
        }
        let Some(d) = defs.iter().find(|x| x.id == p.id) else { continue };
        let mut untouched = p.settings.clone();
        untouched.gamemode = d.settings.gamemode;
        if untouched == d.settings {
            p.settings.gamemode = d.settings.gamemode;
            changed = true;
        }
    }
    changed
}

pub fn load_presets() -> (Vec<Preset>, Option<String>) {
    let data = config::read(&config_path());
    let mut err: Option<String> = None;
    let mut out = if let Some(arr) = data.get("presets").and_then(Value::as_array) {
        match parse_presets_json(arr) {
            Ok(v) => filter_visible(v),
            Err(e) => {
                err = Some(e);
                default_presets()
            }
        }
    } else {
        default_presets()
    };

    if err.is_none() {
        migrate_legacy_gamemode(&data, &mut out);
    }

    // Apply colour_* overrides
    for &(key, pid) in COLOUR_KEYS {
        if let Some(c) = data
            .get(key)
            .and_then(Value::as_str)
            .and_then(normalize_hex)
        {
            if let Some(p) = out.iter_mut().find(|x| x.id == pid) {
                p.colour = c;
            }
        }
    }
    (out, err)
}

pub fn wheel_order(items: &[Preset]) -> Vec<Preset> {
    let ids: Vec<&str> = items.iter().map(|p| p.id.as_str()).collect();
    let mut sorted_ids = ids.clone();
    sorted_ids.sort_unstable();
    let mut places_sorted: Vec<&str> = PLACES.to_vec();
    places_sorted.sort_unstable();
    if items.len() == PLACES.len() && sorted_ids == places_sorted {
        let mut out = items.to_vec();
        out.sort_by_key(|p| PLACES.iter().position(|&id| id == p.id).unwrap_or(99));
        return out;
    }
    items.to_vec()
}

pub fn save_presets(items: &[Preset]) -> Result<Vec<Preset>, String> {
    if in_automation() && !in_harness(None) {
        return Err(AGENT_GATE.into());
    }
    let clean = check_presets(items)?;
    let p = config_path();
    check_path(&p, None)?;
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let mut data = Map::new();
    data.insert(
        "presets".into(),
        Value::Array(clean.iter().map(Preset::to_json).collect()),
    );
    for pr in &clean {
        for &(k, pid) in COLOUR_KEYS {
            if pr.id == pid {
                data.insert(k.into(), Value::String(pr.colour.clone()));
            }
        }
    }
    config::merge_write(&p, &data, &[LEGACY_GAMEMODE_MARKER], true).map_err(|e| e.to_string())?;
    Ok(clean)
}

pub fn find_preset<'a>(items: &'a [Preset], name: &str) -> Option<&'a Preset> {
    let n = name.trim().to_lowercase();
    for (i, p) in items.iter().enumerate() {
        if n == p.id.to_lowercase()
            || n == p.name.to_lowercase()
            || n == (i + 1).to_string()
        {
            return Some(p);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// State file & Session tracking
// ---------------------------------------------------------------------------

/// Read `state.json` for display only. A damaged file reads as empty here; the writers
/// (`apply_preset`, sessions, `--recover`) use [`read_state_checked`], which sets it aside.
pub fn read_state() -> Map<String, Value> {
    config::read(&state_path())
}

/// Path a damaged `state.json` is moved to so its snapshot can still be inspected by hand.
pub fn broken_state_path() -> PathBuf {
    state_path().with_file_name("state.json.broken")
}

/// Read `state.json` for a writer. A missing file is an empty state. A file that does not parse
/// is renamed to `state.json.broken` (never overwritten silently, since it may hold the only
/// record of the user's original settings) and the caller must refuse to apply anything.
pub fn read_state_checked() -> Result<Map<String, Value>, String> {
    let p = state_path();
    match fs::read_to_string(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) if e.kind() != std::io::ErrorKind::InvalidData => {
            return Err(format!("{}: {e}", p.display()));
        }
        _ => {}
    }
    match config::read_checked(&p) {
        Ok(m) => Ok(m),
        Err(_) => {
            let broken = broken_state_path();
            let file = match fs::rename(&p, &broken) {
                Ok(()) => broken.display().to_string(),
                Err(_) => p.display().to_string(),
            };
            Err(l10n::fill(
                "the presets state file was damaged and was set aside as {file}: nothing was changed",
                &[("file", &file)],
            ))
        }
    }
}

pub fn write_state(mut st: Map<String, Value>, env_map: Option<&HashMap<String, String>>) -> Result<Map<String, Value>, String> {
    let p = state_path();
    check_path(&p, env_map)?;
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    st.insert("written_at".into(), json!(now_unix_f64()));
    st.entry("active_colour".to_string()).or_insert(Value::Null);
    config::atomic_write_json(&p, &st).map_err(|e| e.to_string())?;
    Ok(st)
}

/// How long a writer waits for another writer's `state.json.lock` before giving up.
pub const STATE_LOCK_TIMEOUT: Duration = Duration::from_secs(15);

pub fn state_lock_path() -> PathBuf {
    state_path().with_file_name("state.json.lock")
}

/// Exclusive advisory `flock` on `state.json.lock`, held for one read-modify-write of
/// `state.json` (apply, session acquire/release, recover). Released on drop.
#[derive(Debug)]
pub struct StateLock {
    file: fs::File,
}

impl Drop for StateLock {
    fn drop(&mut self) {
        // SAFETY: `file` owns a valid open descriptor until this struct is dropped.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn open_lock_file(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

/// Take an exclusive `flock` on `path`, polling until `timeout` runs out (never waits forever).
pub fn flock_with_timeout(path: &Path, timeout: Duration) -> Result<fs::File, String> {
    let f = open_lock_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let deadline = Instant::now() + timeout;
    loop {
        // SAFETY: valid open descriptor; non-blocking exclusive advisory lock.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(f);
        }
        let err = std::io::Error::last_os_error();
        let code = err.raw_os_error();
        if code != Some(libc::EWOULDBLOCK) && code != Some(libc::EINTR) {
            return Err(format!("{}: {err}", path.display()));
        }
        if Instant::now() >= deadline {
            return Err(
                l10n::t("a lock on the presets state file is held by another process: try again").into_owned(),
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn lock_state(env_map: Option<&HashMap<String, String>>, timeout: Duration) -> Result<StateLock, String> {
    let p = state_lock_path();
    check_path(&p, env_map)?;
    flock_with_timeout(&p, timeout).map(|file| StateLock { file })
}

/// True while some process holds `state.json.lock` (an apply, session change or recover is
/// running). Never blocks and never creates the lock file.
pub fn state_lock_busy() -> bool {
    let Ok(f) = fs::OpenOptions::new().read(true).open(state_lock_path()) else {
        return false;
    };
    // SAFETY: valid open descriptor; non-blocking probe, released right away on success.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        // SAFETY: same descriptor, releasing the probe lock.
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        false
    } else {
        true
    }
}

fn pid_alive(pid: i64, proc_root: &str) -> bool {
    if pid <= 0 {
        return false;
    }
    Path::new(proc_root).join(pid.to_string()).is_dir()
}

/// Field 22 of `<proc_root>/<pid>/stat` (start time in clock ticks since boot). With the PID's
/// start time a recycled PID is never mistaken for the game that registered the session.
pub fn proc_start_time(pid: i64, proc_root: &str) -> Option<u64> {
    if pid <= 0 || proc_root.is_empty() {
        return None;
    }
    let raw = fs::read_to_string(Path::new(proc_root).join(pid.to_string()).join("stat")).ok()?;
    // `comm` may contain spaces and parentheses: fields restart after the LAST ')'.
    let rest = &raw[raw.rfind(')')? + 1..];
    // After ')' come fields 3.. so field 22 is index 19.
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// The kernel's per-boot random id (`<proc_root>/sys/kernel/random/boot_id`).
pub fn current_boot_id(proc_root: &str) -> Option<String> {
    if proc_root.is_empty() {
        return None;
    }
    let raw = fs::read_to_string(Path::new(proc_root).join("sys/kernel/random/boot_id")).ok()?;
    let id = raw.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// A recorded game session is alive only when its PID exists AND (when recorded) the boot id and
/// the PID's start time still match, so a reboot or a recycled PID never keeps a stale session.
pub fn session_alive(rec: &Value, proc_root: &str) -> bool {
    let pid = rec.get("pid").and_then(Value::as_i64).unwrap_or(0);
    if pid <= 0 {
        return false;
    }
    if proc_root.is_empty() {
        return true;
    }
    if !pid_alive(pid, proc_root) {
        return false;
    }
    if let Some(want) = rec.get("boot_id").and_then(Value::as_str) {
        if current_boot_id(proc_root).is_some_and(|now| now != want) {
            return false;
        }
    }
    if let Some(want) = rec.get("start_time").and_then(Value::as_u64) {
        if proc_start_time(pid, proc_root).is_some_and(|now| now != want) {
            return false;
        }
    }
    true
}

pub fn prune_dead_sessions(st: &Map<String, Value>, proc_root: &str) -> (Map<String, Value>, bool) {
    let mut sessions = st
        .get("active_sessions")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if sessions.is_empty() {
        return (sessions, false);
    }
    let before = sessions.len();
    sessions.retain(|_, rec| session_alive(rec, proc_root));
    let changed = sessions.len() != before;
    (sessions, changed)
}

pub fn acquire_session(
    session_id: &str,
    pid: i64,
    preset_id: Option<&str>,
    proc_root: &str,
) -> Result<Map<String, Value>, String> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return Err("session_id required".into());
    }
    if pid <= 0 {
        return Err("positive pid required".into());
    }
    let _lock = lock_state(None, STATE_LOCK_TIMEOUT)?;
    let mut st = read_state_checked()?;
    let (mut sessions, _) = prune_dead_sessions(&st, proc_root);
    if proc_root.is_empty() || pid_alive(pid, proc_root) {
        sessions.insert(
            sid.to_string(),
            json!({
                "pid": pid,
                "preset": preset_id,
                "at": now_unix_f64(),
                "start_time": proc_start_time(pid, proc_root),
                "boot_id": current_boot_id(proc_root),
            }),
        );
    }
    st.insert("active_sessions".into(), Value::Object(sessions.clone()));
    write_state(st, None)?;
    Ok(sessions)
}

pub fn release_session(session_id: &str, proc_root: &str) -> Result<Map<String, Value>, String> {
    let sid = session_id.trim();
    let _lock = lock_state(None, STATE_LOCK_TIMEOUT)?;
    let mut st = read_state_checked()?;
    let (mut sessions, _) = prune_dead_sessions(&st, proc_root);
    sessions.remove(sid);
    st.insert("active_sessions".into(), Value::Object(sessions.clone()));
    write_state(st, None)?;
    Ok(sessions)
}

// ---------------------------------------------------------------------------
// kvfile: atomic KEY=VALUE (env / MangoHud) and Proton user_settings.py
// ---------------------------------------------------------------------------

pub fn merge_dxvk(value: Option<&str>, ours: &[(&str, &str)]) -> String {
    let mut items: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for part in value.unwrap_or("").split(';') {
        let part = part.trim();
        let Some((k_raw, v_raw)) = part.split_once('=') else {
            continue;
        };
        let k = k_raw.trim().to_string();
        let mut v = v_raw.trim().to_string();
        if let Some(&(_, nv)) = ours.iter().find(|&&(ok, _)| ok == k) {
            v = nv.to_string();
            seen.insert(k.clone());
        }
        items.push((k, v));
    }
    for &(k, v) in ours {
        if !seen.contains(k) {
            items.push((k.to_string(), v.to_string()));
        }
    }
    items
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(";")
}

fn unquote(v: &str) -> &str {
    let b = v.as_bytes();
    if b.len() >= 2 && b[0] == b[b.len() - 1] && (b[0] == b'"' || b[0] == b'\'') {
        &v[1..v.len() - 1]
    } else {
        v
    }
}

fn parse_env_line(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') || trimmed.is_empty() {
        return None;
    }
    let (k_raw, v_raw) = trimmed.split_once('=')?;
    let k = k_raw.trim();
    if k.is_empty() {
        return None;
    }
    let first = k.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    if !k
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.')
    {
        return None;
    }
    Some((k, unquote(v_raw.trim())))
}

fn is_py_open(line: &str) -> bool {
    let t = line.trim_start();
    if let Some(rest) = t.strip_prefix("user_settings") {
        let r = rest.trim_start();
        if let Some(r2) = r.strip_prefix('=') {
            return r2.trim_start().starts_with('{');
        }
    }
    false
}

fn parse_py_item(line: &str) -> Option<(String, String, String, Option<String>)> {
    let indent_len = line.len() - line.trim_start().len();
    let indent = line[..indent_len].to_string();
    let rest = &line[indent_len..];
    let q1 = rest.as_bytes().first().copied()?;
    if q1 != b'"' && q1 != b'\'' {
        return None;
    }
    let after_q1 = &rest[1..];
    let k_end = after_q1.find(q1 as char)?;
    let key = after_q1[..k_end].to_string();
    let after_k = after_q1[k_end + 1..].trim_start();
    let after_colon = after_k.strip_prefix(':')?.trim_start();
    let q2 = after_colon.as_bytes().first().copied()?;
    if q2 != b'"' && q2 != b'\'' {
        return None;
    }
    let after_q2 = &after_colon[1..];
    let v_end = after_q2.find(q2 as char)?;
    let val = after_q2[..v_end].to_string();
    let tail = after_q2[v_end + 1..].trim_start();
    let tail = tail.strip_prefix(',').unwrap_or(tail).trim_start();
    let comment = if tail.starts_with('#') {
        Some(tail.to_string())
    } else if tail.is_empty() {
        None
    } else {
        return None;
    };
    Some((indent, key, val, comment))
}

pub fn kv_read(path: &Path, form: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return out;
    };
    if form == "env" {
        for line in text.lines() {
            if let Some((k, v)) = parse_env_line(line) {
                out.insert(k.to_string(), v.to_string());
            }
        }
        return out;
    }
    let mut inside = false;
    for line in text.lines() {
        if !inside {
            inside = is_py_open(line);
            continue;
        }
        if line.trim_start().starts_with('}') {
            break;
        }
        if let Some((_ind, k, v, _c)) = parse_py_item(line) {
            out.insert(k, v);
        }
    }
    out
}

/// Follow a symlink chain (also a dangling one) to the final path a write should land on.
fn resolve_symlink_target(path: &Path) -> Result<PathBuf, String> {
    let mut cur = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                let t = fs::read_link(&cur).map_err(|e| format!("{}: {e}", cur.display()))?;
                cur = if t.is_absolute() {
                    t
                } else {
                    cur.parent().unwrap_or_else(|| Path::new("/")).join(t)
                };
            }
            _ => return Ok(cur),
        }
    }
    Err(format!("{}: too many levels of symbolic links", path.display()))
}

fn kv_write_atomic(
    path: &Path,
    text: &str,
    env_map: Option<&HashMap<String, String>>,
) -> Result<(), String> {
    check_path(path, env_map)?;
    // A symlinked config (dotfiles repo, shared profile) stays a symlink: write to the file it
    // points at, with the temp file in the TARGET's folder so the rename stays atomic.
    let resolved;
    let path = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            resolved = resolve_symlink_target(path)?;
            check_path(&resolved, env_map)?;
            resolved.as_path()
        }
        _ => path,
    };
    let dir = path.parent().ok_or("invalid path")?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let old_mode = fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o7777);
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{fname}.nfua-presets-{}", std::process::id()));
    {
        let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    if let Some(m) = old_mode {
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(m));
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

fn env_quote(v: &str) -> String {
    if v.contains(' ') || v.contains(';') {
        format!("\"{v}\"")
    } else {
        v.to_string()
    }
}

pub fn kv_update(
    path: &Path,
    form: &str,
    changes: &BTreeMap<String, Option<String>>,
    env_map: Option<&HashMap<String, String>>,
) -> Result<bool, String> {
    if changes.is_empty() {
        return Ok(false);
    }
    let orig = match fs::read_to_string(path) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        // Unreadable or not UTF-8: never replace the user's file with a fresh one.
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let t = match orig {
        Some(s) => s,
        None => {
            if form != "env" {
                return Err(format!("file not found: {}", path.display()));
            }
            if changes.values().all(|v| v.is_none()) {
                return Ok(false);
            }
            format!("{KV_HEADER}\n")
        }
    };
    let mut lines: Vec<&str> = t.split('\n').collect();
    let trailing = lines.last().copied() == Some("");
    if trailing {
        lines.pop();
    }
    let mut todo = changes.clone();
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + todo.len());
    if form == "env" {
        for line in &lines {
            if let Some((k, _)) = parse_env_line(line) {
                if changes.contains_key(k) {
                    if let Some(Some(v)) = todo.remove(k) {
                        out.push(format!("{k}={}", env_quote(&v)));
                    }
                    continue;
                }
            }
            out.push((*line).to_string());
        }
        for (k, v) in todo {
            if let Some(val) = v {
                out.push(format!("{k}={}", env_quote(&val)));
            }
        }
    } else {
        let mut inside = false;
        let mut done = false;
        let mut indent = "    ".to_string();
        for line in &lines {
            if done {
                out.push((*line).to_string());
                continue;
            }
            if !inside {
                inside = is_py_open(line);
                out.push((*line).to_string());
                continue;
            }
            if line.trim_start().starts_with('}') {
                for (k, v) in std::mem::take(&mut todo) {
                    if let Some(val) = v {
                        out.push(format!("{indent}\"{k}\": \"{}\",", val.replace('"', "")));
                    }
                }
                done = true;
                out.push((*line).to_string());
                continue;
            }
            if let Some((ind, k, _v, comment)) = parse_py_item(line) {
                if !ind.is_empty() {
                    indent = ind.clone();
                }
                if changes.contains_key(&k) {
                    if let Some(Some(val)) = todo.remove(&k) {
                        let tail = comment.map(|c| format!("  {c}")).unwrap_or_default();
                        out.push(format!(
                            "{ind}\"{k}\": \"{}\",{tail}",
                            val.replace('"', "")
                        ));
                    }
                    continue;
                }
            }
            out.push((*line).to_string());
        }
        if !done {
            return Err(format!("{}: no user_settings = {{ ... }} block", path.display()));
        }
    }
    let mut new_text = out.join("\n");
    if trailing || form == "env" {
        new_text.push('\n');
    }
    if new_text == t {
        return Ok(false);
    }
    kv_write_atomic(path, &new_text, env_map)?;
    Ok(true)
}

pub fn kv_only_header_left(path: &Path) -> bool {
    let Ok(t) = fs::read_to_string(path) else {
        return false;
    };
    t.contains(KV_HEADER)
        && t.lines()
            .all(|l| l.trim().is_empty() || l.trim_start().starts_with('#'))
}

// ---------------------------------------------------------------------------
// Context & Levers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct GpuLimits {
    pub current: Option<u32>,
    pub min: Option<u32>,
    pub max: Option<u32>,
    pub default: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct GpuInfo {
    pub limits: GpuLimits,
}

#[derive(Debug, Clone)]
pub struct Ctx {
    pub env: HashMap<String, String>,
    pub home: PathBuf,
    pub config_home: PathBuf,
    refresh_cache: Option<Option<u32>>,
    vrr_cache: Option<bool>,
    has_nvidia_cache: Option<bool>,
    gpu_info_cache: Option<Option<GpuInfo>>,
}

impl Default for Ctx {
    fn default() -> Self {
        Self::new()
    }
}

impl Ctx {
    pub fn new() -> Self {
        let env_map: HashMap<String, String> = env::vars().collect();
        Self::from_env(env_map)
    }

    pub fn from_env(env_map: HashMap<String, String>) -> Self {
        let home = env_map
            .get("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(paths::home_dir);
        let config_home = env_map
            .get("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        Self {
            env: env_map,
            home,
            config_home,
            refresh_cache: None,
            vrr_cache: None,
            has_nvidia_cache: None,
            gpu_info_cache: None,
        }
    }

    pub fn forget_gpu(&mut self) {
        self.gpu_info_cache = None;
    }

    fn drm_root(&self) -> PathBuf {
        let root = self
            .env
            .get("NFUA_GPU_ROOT")
            .or_else(|| self.env.get("NFUA_SYSROOT"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        root.join("sys/class/drm")
    }

    fn card_is_active_nvidia(card_path: &Path) -> bool {
        let dev = card_path.join("device");
        let is_nv = fs::read_link(dev.join("driver"))
            .ok()
            .and_then(|t| t.file_name().map(|s| s.to_string_lossy().into_owned()))
            .is_some_and(|n| n == "nvidia");
        if !is_nv {
            return false;
        }
        let status = fs::read_to_string(dev.join("power/runtime_status"))
            .unwrap_or_default()
            .trim()
            .to_string();
        !matches!(status.as_str(), "suspended" | "suspending")
    }

    pub fn has_nvidia_read(&self) -> bool {
        if let Some(v) = self.has_nvidia_cache {
            return v;
        }
        let drm = self.drm_root();
        if let Ok(rd) = fs::read_dir(drm) {
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().to_string();
                if !name.starts_with("card") || name.contains('-') {
                    continue;
                }
                if Self::card_is_active_nvidia(&ent.path()) {
                    return true;
                }
            }
        }
        false
    }

    pub fn envd_file(&self) -> PathBuf {
        self.config_home.join("environment.d").join(ENVD_NAME)
    }

    pub fn mangohud_file(&self) -> PathBuf {
        self.config_home.join("MangoHud").join("MangoHud.conf")
    }

    /// NFUA HUD's config file: `NFUA_HUD_CONFIG` when set (same override the HUD itself reads),
    /// else `$XDG_CONFIG_HOME/nfua/hud/config.conf`.
    pub fn nfuahud_file(&self) -> PathBuf {
        if let Some(p) = self.env.get("NFUA_HUD_CONFIG").map(|v| v.trim()).filter(|v| !v.is_empty()) {
            return PathBuf::from(p);
        }
        self.config_home.join("nfua").join("hud").join("config.conf")
    }

    pub fn proton_files(&self) -> Vec<PathBuf> {
        let roots = [
            ".steam/root",
            ".steam/steam",
            ".local/share/Steam",
            ".var/app/com.valvesoftware.Steam/data/Steam",
        ];
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for r in roots {
            let dir = self.home.join(r).join("compatibilitytools.d");
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
            entries.sort();
            for sub in entries {
                let p = sub.join("user_settings.py");
                if !p.is_file() {
                    continue;
                }
                let real = fs::canonicalize(&p).unwrap_or(p);
                if !seen.insert(real.clone()) {
                    continue;
                }
                if let Ok(txt) = fs::read_to_string(&real) {
                    if txt.lines().any(is_py_open) {
                        out.push(real);
                    }
                }
            }
        }
        out
    }

    pub fn file_targets(&self) -> Vec<(PathBuf, &'static str, &'static str)> {
        let mut t = vec![(self.envd_file(), "env", "envd")];
        for p in self.proton_files() {
            t.push((p, "py", "proton"));
        }
        t.push((self.nfuahud_file(), "env", "nfuahud"));
        t.push((self.mangohud_file(), "env", "mangohud"));
        t
    }

    /// `nfua-wm` manages this screen. Never asked in a test harness, which brings its own stand-ins.
    fn nfua_wm(&self) -> bool {
        !in_harness(Some(&self.env)) && nfua_common_rs::session::nfua_wm_active()
    }

    pub fn which(&self, bin: &str) -> Option<PathBuf> {
        let path_env = self
            .env
            .get("PATH")
            .map(String::as_str)
            .unwrap_or("/usr/bin:/bin");
        for dir in path_env.split(':') {
            if dir.is_empty() {
                continue;
            }
            let cand = Path::new(dir).join(bin);
            if cand.is_file() {
                if let Ok(md) = fs::metadata(&cand) {
                    if md.permissions().mode() & 0o111 != 0 {
                        if in_harness(Some(&self.env)) && check_command(&cand, Some(&self.env)).is_err() {
                            return None;
                        }
                        return Some(cand);
                    }
                }
            }
        }
        None
    }

    /// Run a helper with the default [`RUN_TIMEOUT`].
    pub fn run(&self, argv: &[String]) -> Result<(i32, String, String), String> {
        self.run_timeout(argv, RUN_TIMEOUT)
    }

    /// Run a helper, killing it (and its process group) if it is still running after `timeout`.
    pub fn run_timeout(&self, argv: &[String], timeout: Duration) -> Result<(i32, String, String), String> {
        if argv.is_empty() {
            return Err("empty command".into());
        }
        check_command(Path::new(&argv[0]), Some(&self.env))?;
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear();
        for (k, v) in &self.env {
            if k == "NFUA_AUTOMATION" || nfua_common_rs::agent_gate::is_agent_env_key(k.as_bytes()) {
                continue;
            }
            cmd.env(k, v);
        }
        match output_with_timeout(&mut cmd, timeout) {
            Ok(out) => Ok((
                out.status.code().unwrap_or(1),
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                Ok((124, String::new(), format!("{}: {e}", argv[0])))
            }
            Err(e) => Ok((127, String::new(), e.to_string())),
        }
    }

    pub fn run_json(&self, argv: &[String]) -> Option<Value> {
        let (rc, out, _) = self.run(argv).ok()?;
        if rc != 0 {
            return None;
        }
        serde_json::from_str(&out).ok()
    }

    pub fn refresh(&mut self) -> Option<u32> {
        if let Some(c) = self.refresh_cache {
            return c;
        }
        let mut val: Option<u32> = None;
        if let Some(given) = self.env.get("NFUA_PRESETS_REFRESH") {
            if let Ok(f) = given.trim().parse::<f64>() {
                if f > 0.0 {
                    val = Some(f.round() as u32);
                }
            }
        } else if self.env.get("DISPLAY").is_some_and(|d| !d.is_empty()) {
            let mut cmd = Command::new("xrandr");
            cmd.arg("--current")
                .env("DISPLAY", self.env.get("DISPLAY").cloned().unwrap_or_default())
                .stdin(Stdio::null());
            if let Ok(out) = output_with_timeout(&mut cmd, QUERY_TIMEOUT) {
                let txt = String::from_utf8_lossy(&out.stdout);
                let mut primary: Option<f64> = None;
                let mut in_connected = false;
                let mut is_primary = false;
                for line in txt.lines() {
                    if !line.starts_with(' ') && !line.starts_with('\t') {
                        in_connected = line.contains(" connected");
                        is_primary = line.contains(" primary ");
                    } else if in_connected {
                        for tok in line.split_whitespace() {
                            if let Some(num) = tok.strip_suffix('*').or_else(|| tok.strip_suffix("*+")) {
                                if let Ok(hz) = num.parse::<f64>() {
                                    if is_primary || primary.is_none() {
                                        primary = Some(hz);
                                    }
                                }
                            }
                        }
                    }
                }
                val = primary.map(|f| f.round() as u32);
            }
        }
        self.refresh_cache = Some(val);
        val
    }

    /// Drop the cached refresh rate so the next [`Ctx::refresh`] reads the display again (the
    /// user may have switched modes since the wheel daemon started).
    pub fn forget_refresh(&mut self) {
        self.refresh_cache = None;
    }

    pub fn has_nvidia(&mut self) -> bool {
        if let Some(v) = self.has_nvidia_cache {
            return v;
        }
        let found = self.has_nvidia_read();
        self.has_nvidia_cache = Some(found);
        found
    }

    pub fn vrr_active(&mut self) -> bool {
        if let Some(v) = self.vrr_cache {
            return v;
        }
        if let Some(given) = self.env.get("NFUA_PRESETS_VRR") {
            let low = given.trim().to_ascii_lowercase();
            let v = matches!(low.as_str(), "1" | "true" | "on" | "yes");
            self.vrr_cache = Some(v);
            return v;
        }
        // Safe read-only default on fixed-refresh systems (e.g. VRR off)
        self.vrr_cache = Some(false);
        false
    }

    pub fn gl_sync_keys(&mut self) -> Vec<&'static str> {
        if self.has_nvidia() {
            vec![GL_NVIDIA]
        } else {
            vec![GL_MESA]
        }
    }
}

/// `FpsCap::Auto` = the display refresh rate minus 3 (e.g. 141 FPS on 144 Hz, 157 FPS on
/// 160 Hz, 57 FPS on 60 Hz) so frame pacing stays safely below the monitor ceiling and avoids
/// V-Sync backpressure queues. Returns `None` when the refresh rate is unknown.
/// Highest FPS cap: the shared display sanity bound (1000 Hz+ panels included).
pub const FPS_CAP_MAX: u32 = nfua_common_rs::display_hz::MAX_SANE_HZ as u32;

/// Lowest refresh rate the Auto cap trusts. Below it (a bogus or half-read mode), "refresh − 3"
/// would cap games to a slideshow, so the rate counts as unknown and the cap is left as is.
pub const AUTO_CAP_MIN_HZ: u32 = 24;

pub fn auto_cap_for_hz(hz: Option<u32>, _vrr: bool) -> Option<u32> {
    let h = hz?;
    if h < AUTO_CAP_MIN_HZ {
        return None;
    }
    Some(h.saturating_sub(3).min(FPS_CAP_MAX))
}

/// Default deadline for helper commands (status queries, OSD, taskbar).
pub const RUN_TIMEOUT: Duration = Duration::from_secs(10);
/// Deadline for quick read-only queries (`xrandr --current`).
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
/// Deadline for commands that change a setting and may show a password prompt.
pub const SET_TIMEOUT: Duration = Duration::from_secs(120);
/// Deadline for NFUA HUD's config lock.
pub const HUD_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// `Command::output` with a deadline. The child runs in its own process group; on timeout the
/// whole group is killed (by PID, never by name) and reaped, so no helper can hang the wheel.
pub fn output_with_timeout(cmd: &mut Command, timeout: Duration) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = cmd.spawn()?;
    let pid = child.id() as libc::pid_t;
    let mut so = child.stdout.take();
    let mut se = child.stderr.take();
    let t_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(ref mut r) = so {
            let _ = r.read_to_end(&mut b);
        }
        b
    });
    let t_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(ref mut r) = se {
            let _ = r.read_to_end(&mut b);
        }
        b
    });
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            // SAFETY: kill the child's own process group (pgid == child pid via process_group(0)).
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            let _ = child.kill();
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if !timed_out {
        // Grandchildren that kept our pipes open would block the readers: end the group now.
        // SAFETY: same process group as above; ESRCH when it is already gone is harmless.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let stdout = t_out.join().unwrap_or_default();
    let stderr = t_err.join().unwrap_or_default();
    if timed_out {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("no answer within {} s", timeout.as_secs()),
        ));
    }
    Ok(std::process::Output { status, stdout, stderr })
}

pub fn cap_value(cap: &FpsCap, ctx: &mut Ctx) -> Option<u32> {
    match cap {
        FpsCap::Auto => {
            let vrr = ctx.vrr_active();
            let hz = ctx.refresh();
            auto_cap_for_hz(hz, vrr)
        }
        FpsCap::Fixed(n) => Some(*n),
    }
}

pub fn short_when(texts: &[String]) -> String {
    let mut out = Vec::new();
    for w in texts {
        let mapped = match w.as_str() {
            WHEN_NOW => {
                if i18n::current_locale() == "en" {
                    "now"
                } else {
                    i18n::tr("Now")
                }
            }
            WHEN_GM_ON => i18n::tr("when Game Mode turns on"),
            "games started from now on (Proton)" => i18n::tr("Proton games: next start"),
            WHEN_LIVE_MH => i18n::tr("MangoHud: live"),
            "games started from now on (MangoHud)" => i18n::tr("MangoHud: next start"),
            "games started from now on (launch wrapper)" => i18n::tr("OpenGL games: per-game wrapper"),
            _ => w.as_str(),
        };
        out.push(mapped.to_string());
    }
    out.join(" · ")
}

/// Crisp display subtitle used inside the radial wheel pill badge.
pub fn wheel_subtitle(preset: &Preset, hz: Option<u32>, vrr: bool) -> String {
    if preset.restore {
        return i18n::tr("Restore Settings").into();
    }
    let mut bits: Vec<String> = Vec::new();
    if let Some(ref cap) = preset.settings.fps_cap {
        match cap {
            FpsCap::Auto => match auto_cap_for_hz(hz, vrr) {
                Some(0) => bits.push(i18n::tr("Uncapped").into()),
                Some(n) => bits.push(format!("{n} {}", i18n::tr("FPS"))),
                None => bits.push(i18n::tr("Hz - 3 Cap").into()),
            },
            FpsCap::Fixed(0) => bits.push(i18n::tr("Uncapped").into()),
            FpsCap::Fixed(n) => bits.push(format!("{n} {}", i18n::tr("FPS"))),
        }
    }
    if let Some(vs) = preset.settings.vsync {
        bits.push(if vs { i18n::tr("V-Sync On") } else { i18n::tr("V-Sync Off") }.into());
    }
    if preset.settings.compositor == Some(true) {
        bits.insert(0, i18n::tr("Compositor On").into());
    }
    if bits.is_empty() {
        if let Some(gm) = preset.settings.gamemode {
            bits.push(if gm { i18n::tr("Game Mode On") } else { i18n::tr("Game Mode Off") }.into());
        }
    }
    if bits.is_empty() {
        i18n::tr("No Changes").into()
    } else {
        bits.join(" · ")
    }
}

/// Exact Python `wheel.short(preset, hz, vrr)`.
pub fn short_summary(preset: &Preset, hz: Option<u32>, vrr: bool) -> String {
    if preset.restore {
        return i18n::tr("Restore Settings").into();
    }
    let mut bits: Vec<String> = Vec::new();
    if let Some(ref cap) = preset.settings.fps_cap {
        match cap {
            FpsCap::Auto => match auto_cap_for_hz(hz, vrr) {
                Some(0) => bits.push(i18n::tr("No cap").into()),
                Some(n) => bits.push(format!("{n} {}", i18n::tr("FPS"))),
                None => bits.push(i18n::tr("Hz - 3 cap").into()),
            },
            FpsCap::Fixed(0) => bits.push(i18n::tr("No cap").into()),
            FpsCap::Fixed(n) => bits.push(format!("{n} {}", i18n::tr("FPS"))),
        }
    }
    if let Some(vs) = preset.settings.vsync {
        bits.push(if vs { i18n::tr("V-Sync on") } else { i18n::tr("V-Sync off") }.into());
    }
    if preset.settings.compositor == Some(true) {
        bits.insert(0, i18n::tr("compositor on").into());
    }
    if bits.is_empty() {
        if let Some(gm) = preset.settings.gamemode {
            bits.push(if gm { i18n::tr("Game Mode on") } else { i18n::tr("Game Mode off") }.into());
        }
    }
    if bits.is_empty() {
        i18n::tr("no changes").into()
    } else {
        bits.join(" · ")
    }
}

pub fn describe_value(setting: &str, value: &Value, ctx: &mut Ctx) -> String {
    if value.is_null() {
        return i18n::tr("left as is").into();
    }
    match setting {
        "gamemode" | "compositor" | "vsync" => {
            if value.as_bool() == Some(true) {
                if i18n::current_locale() == "en" { "on" } else { i18n::tr("On") }.into()
            } else {
                if i18n::current_locale() == "en" { "off" } else { i18n::tr("Off") }.into()
            }
        }
        "gamemode_cpu" => cpu_title(value.as_str().unwrap_or("")).to_string(),
        "fps_cap" => {
            if value.as_str() == Some("auto") {
                match cap_value(&FpsCap::Auto, ctx) {
                    Some(0) => i18n::tr("no cap").into(),
                    Some(n) => {
                        if i18n::current_locale() == "en" {
                            format!("{n} FPS (refresh rate - 3)")
                        } else {
                            format!("{n} {} ({} − 3)", i18n::tr("FPS"), i18n::tr("Refresh rate"))
                        }
                    }
                    None => i18n::tr("Hz - 3 cap (refresh rate not known)").into(),
                }
            } else {
                let n = value.as_i64().unwrap_or(0);
                if n == 0 {
                    i18n::tr("no cap").into()
                } else {
                    format!("{n} {}", i18n::tr("FPS"))
                }
            }
        }
        "gpu_watts" => format!("{} W", value.as_i64().unwrap_or(0)),
        "power_plan" => plan_title(value.as_str().unwrap_or("")).to_string(),
        _ => value.to_string(),
    }
}

pub fn gamemode_status(ctx: &Ctx) -> Option<Value> {
    let cmd = ctx.which("nfua-gamemode")?;
    let v = ctx.run_json(&[cmd.to_string_lossy().to_string(), "--status".into()])?;
    if v.is_object() {
        Some(v)
    } else {
        None
    }
}

pub fn power_info(ctx: &Ctx) -> Option<Value> {
    let cmd = ctx.which("nfua-power")?;
    let v = ctx.run_json(&[cmd.to_string_lossy().to_string(), "--plan".into()])?;
    if v.is_object() {
        Some(v)
    } else {
        None
    }
}

/// Said where a preset wants to switch the compositor under `nfua-wm`.
const NO_COMPOSITOR: &str = "this window manager always draws without a compositor";
/// Said where a preset wants to turn a compositor on: presets only ever switch it off.
pub const NO_COMPOSITOR_ON: &str = "presets only switch the compositor off, never on";

/// Said where the window manager is not `nfua-wm`: presets have no compositor switch there.
pub const NO_COMPOSITOR_CONTROL: &str = "no compositor control for this window manager";

/// `nfua-wm` never composites. Any other window manager: unknown (presets do not drive it).
pub fn compositor_now(ctx: &Ctx) -> Option<bool> {
    ctx.nfua_wm().then_some(false)
}

pub fn game_running(ctx: &Ctx, state: &Map<String, Value>) -> bool {
    if let Some(gs) = gamemode_status(ctx) {
        if gs.get("game_running").and_then(Value::as_bool) == Some(true)
            || gs
                .get("game_pids")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        {
            return true;
        }
    }
    let proc_root = ctx
        .env
        .get("NFUA_PRESETS_PROC")
        .map(String::as_str)
        .unwrap_or("/proc");
    if let Some(sessions) = state.get("active_sessions").and_then(Value::as_object) {
        for s in sessions.values() {
            if session_alive(s, proc_root) {
                return true;
            }
        }
    }
    false
}

fn gpu_conn(ctx: &Ctx) -> Option<zbus::blocking::Connection> {
    if let Some(addr) = ctx.env.get("NFUA_PRESETS_GPU_BUS").filter(|s| !s.is_empty()) {
        return zbus::blocking::connection::Builder::address(addr.as_str())
            .ok()?
            .build()
            .ok();
    }
    if in_harness(Some(&ctx.env)) {
        // Tests never touch the real system bus unless NFUA_PRESETS_GPU_BUS is explicitly set.
        return None;
    }
    zbus::blocking::Connection::system().ok()
}

fn parse_gpu_watts_field(val: Option<&Value>) -> Option<u32> {
    let v = val?;
    if let Some(u) = v.as_u64() {
        return u32::try_from(u).ok();
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f >= 0.0 {
            return Some(f.round() as u32);
        }
    }
    None
}

pub fn parse_gpu_info_json(txt: &str) -> Option<GpuInfo> {
    let raw: Value = serde_json::from_str(txt).ok()?;
    let lim = raw.get("limits").and_then(Value::as_object);
    let limits = GpuLimits {
        current: lim.and_then(|m| parse_gpu_watts_field(m.get("current"))),
        min: lim.and_then(|m| parse_gpu_watts_field(m.get("min"))),
        max: lim.and_then(|m| parse_gpu_watts_field(m.get("max"))),
        default: lim.and_then(|m| parse_gpu_watts_field(m.get("default"))),
    };
    Some(GpuInfo { limits })
}

fn fetch_gpu_info(ctx: &Ctx) -> Option<GpuInfo> {
    if !ctx.has_nvidia_read() {
        return None;
    }
    let conn = gpu_conn(ctx)?;
    let dbus = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .ok()?;
    let activatable: Vec<String> = dbus.call("ListActivatableNames", &()).unwrap_or_default();
    let owned: bool = dbus.call("NameHasOwner", &(GPU_BUS_NAME,)).unwrap_or(false);
    if !owned && !activatable.iter().any(|n| n == GPU_BUS_NAME) {
        return None;
    }
    let proxy = zbus::blocking::Proxy::new(&conn, GPU_BUS_NAME, GPU_OBJ_PATH, GPU_BUS_NAME).ok()?;
    let reply: String = proxy.call("GetInfo", &()).ok()?;
    parse_gpu_info_json(&reply)
}

pub fn gpu_info(ctx: &mut Ctx) -> Option<GpuInfo> {
    if let Some(ref cached) = ctx.gpu_info_cache {
        return cached.clone();
    }
    let info = if !ctx.has_nvidia() {
        None
    } else {
        fetch_gpu_info(ctx)
    };
    ctx.gpu_info_cache = Some(info.clone());
    info
}

pub fn gpu_info_read(ctx: &Ctx) -> Option<GpuInfo> {
    if let Some(ref cached) = ctx.gpu_info_cache {
        return cached.clone();
    }
    if !ctx.has_nvidia_read() {
        return None;
    }
    fetch_gpu_info(ctx)
}

pub fn gpu_now(ctx: &Ctx) -> Option<u32> {
    gpu_info_read(ctx).and_then(|info| info.limits.current)
}

pub fn gpu_set(ctx: &mut Ctx, watts: u32) -> (bool, String) {
    if let Some(why) = gate(Some(&ctx.env)) {
        return (false, format!("{}: {why}", i18n::tr("GPU power limit")));
    }
    if !ctx.has_nvidia() {
        return (false, format!("{}: {}", i18n::tr("GPU power limit"), i18n::tr(NOT_GPU)));
    }
    let Some(info) = gpu_info(ctx) else {
        return (false, format!("{}: {}", i18n::tr("GPU power limit"), i18n::tr(NOT_YET)));
    };
    if let (Some(lo), Some(hi)) = (info.limits.min, info.limits.max) {
        if watts < lo || watts > hi {
            return (
                false,
                if i18n::current_locale() == "en" {
                    format!("GPU power limit: outside the card's range {lo} to {hi} W")
                } else {
                    format!("{}: {} {lo}–{hi} W", i18n::tr("GPU power limit"), i18n::tr("Range"))
                },
            );
        }
    }
    let Some(conn) = gpu_conn(ctx) else {
        return (false, format!("{}: {}", i18n::tr("GPU power limit"), i18n::tr(NOT_YET)));
    };
    let proxy = match zbus::blocking::Proxy::new(&conn, GPU_BUS_NAME, GPU_OBJ_PATH, GPU_BUS_NAME) {
        Ok(p) => p,
        Err(e) => return (false, format!("{}: {e}", i18n::tr("GPU power limit"))),
    };
    let res = proxy.call_with_flags::<_, _, String>(
        "SetPowerLimit",
        zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
        &(watts,),
    );
    match res {
        Ok(reply_opt) => {
            ctx.forget_gpu();
            let reply_str = reply_opt.unwrap_or_default();
            if let Ok(v) = serde_json::from_str::<Value>(&reply_str) {
                let applied = v
                    .get("applied")
                    .and_then(|x| x.as_u64().or_else(|| x.as_f64().map(|f| f.round() as u64)))
                    .unwrap_or(watts as u64);
                let prev = v
                    .get("previous")
                    .and_then(|x| x.as_u64().or_else(|| x.as_f64().map(|f| f.round() as u64)));
                let detail = match prev {
                    Some(p) => format!("{} {applied} W (was {p} W)", i18n::tr("GPU power limit")),
                    None => format!("{} {applied} W", i18n::tr("GPU power limit")),
                };
                (true, detail)
            } else {
                (true, format!("{} {watts} W", i18n::tr("GPU power limit")))
            }
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("Dismissed") {
                (false, i18n::tr("GPU power limit: the password prompt was closed").into())
            } else {
                let tail = msg.rsplit(':').next().unwrap_or(&msg).trim();
                let short: String = tail.chars().take(200).collect();
                (false, format!("{}: {short}", i18n::tr("GPU power limit")))
            }
        }
    }
}

pub fn lever_now(setting: &str, ctx: &Ctx) -> Value {
    match setting {
        "gamemode" => gamemode_status(ctx)
            .and_then(|s| s.get("on").and_then(Value::as_bool))
            .map(Value::Bool)
            .unwrap_or(Value::Null),
        "power_plan" => power_info(ctx)
            .and_then(|s| s.get("active").cloned())
            .unwrap_or(Value::Null),
        "compositor" => compositor_now(ctx).map(Value::Bool).unwrap_or(Value::Null),
        "gpu_watts" => gpu_now(ctx).map(|w| json!(w)).unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

#[derive(Debug, Clone)]
pub struct PlanStep {
    pub setting: Option<String>,
    pub title: String,
    pub text: String,
    pub when: Vec<String>,
    pub available: bool,
    pub notes: Vec<String>,
}

impl PlanStep {
    pub fn to_json(&self) -> Value {
        json!({
            "setting": self.setting,
            "title": self.title,
            "text": self.text,
            "when": self.when,
            "available": self.available,
            "notes": self.notes,
        })
    }
}

pub fn plan_setting(setting: &str, value: &Value, ctx: &mut Ctx) -> PlanStep {
    let mut step = PlanStep {
        setting: Some(setting.to_string()),
        title: setting_title(setting).to_string(),
        text: describe_value(setting, value, ctx),
        when: Vec::new(),
        available: true,
        notes: Vec::new(),
    };
    match setting {
        "compositor" if ctx.nfua_wm() => {
            step.available = false;
            step.notes.push(i18n::tr(NO_COMPOSITOR).into());
        }
        "compositor" if value.as_bool() == Some(true) => {
            step.available = false;
            step.notes.push(i18n::tr(NO_COMPOSITOR_ON).into());
        }
        "compositor" => {
            step.available = false;
            step.notes.push(l10n::t(NO_COMPOSITOR_CONTROL).into_owned());
        }
        "gamemode" => {
            if ctx.which("nfua-gamemode").is_none() {
                step.available = false;
                step.notes.push(i18n::tr("Game Mode is not installed").into());
            } else {
                step.when.push(WHEN_NOW.into());
            }
        }
        "gamemode_cpu" => {
            if ctx.which("nfua-gamemode").is_none() {
                step.available = false;
                step.notes.push(i18n::tr("Game Mode is not installed").into());
            } else {
                step.when.push(WHEN_GM_ON.into());
            }
        }
        "fps_cap" | "vsync" => {
            if setting == "fps_cap" {
                let cap = FpsCap::from_json(value).ok().flatten();
                if let Some(c) = cap {
                    if cap_value(&c, ctx).is_none() {
                        step.available = false;
                        step.notes
                            .push(i18n::tr("the refresh rate is not known: left as is").into());
                        return step;
                    }
                }
            }
            let targets = ctx.file_targets();
            let has_nfuahud = nfuahud_is_active(ctx);
            let has_proton = targets.iter().any(|(_, _, k)| *k == "proton");
            if has_nfuahud {
                step.when.push(WHEN_NOW.into());
            } else {
                if has_proton {
                    step.when.push(format!("{WHEN_GAMES} (Proton)"));
                } else {
                    step.notes
                        .push(i18n::tr("no Proton user_settings.py found: Proton games keep their cap").into());
                }
                if setting == "fps_cap" {
                    step.when.push(WHEN_LIVE_MH.into());
                } else {
                    step.when.push(format!("{WHEN_GAMES} (MangoHud)"));
                    step.when.push(format!("{WHEN_GAMES} (launch wrapper)"));
                }
            }
        }
        "gpu_watts" => {
            if !ctx.has_nvidia() {
                step.available = false;
                step.notes.push(if i18n::current_locale() == "en" {
                    format!("{NOT_GPU} (the power limit needs an NVIDIA card on NVIDIA's driver)")
                } else {
                    i18n::tr(NOT_GPU).into()
                });
            } else if let Some(info) = gpu_info(ctx) {
                let want = value.as_u64().map(|v| v as u32).unwrap_or(0);
                if let (Some(lo), Some(hi)) = (info.limits.min, info.limits.max) {
                    if want < lo || want > hi {
                        step.available = false;
                        step.notes.push(if i18n::current_locale() == "en" {
                            format!("outside the card's range {lo} to {hi} W")
                        } else {
                            format!("{}: {lo}–{hi} W", i18n::tr("Range"))
                        });
                    } else {
                        step.when.push(format!(
                            "{WHEN_NOW} (asks for the password; also kept for the next start)"
                        ));
                    }
                } else {
                    step.when.push(format!(
                        "{WHEN_NOW} (asks for the password; also kept for the next start)"
                    ));
                }
            } else {
                step.available = false;
                step.notes.push(if i18n::current_locale() == "en" {
                    format!("{NOT_YET} (the Settings app's GPU helper is not installed)")
                } else {
                    i18n::tr(NOT_YET).into()
                });
            }
        }
        "power_plan" => {
            let info = power_info(ctx);
            if let Some(st) = info {
                let offered: Vec<&str> = st
                    .get("offered")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let want = value.as_str().unwrap_or("");
                if !offered.contains(&want) {
                    step.available = false;
                    step.notes.push(i18n::tr("not offered on this PC").into());
                } else {
                    step.when.push(WHEN_NOW.into());
                }
            } else {
                step.available = false;
                step.notes.push(i18n::tr("Power Options is not installed").into());
            }
        }
        _ => {}
    }
    step
}

/// Restoring while a game is running is only refused when it would re-enable a desktop compositor
/// on a composited WM; on uncomposited `nfua-wm` (or when no compositor is being restored), live
/// restore of FPS cap / V-Sync / Game Mode works immediately mid-game.
/// True when the state records a non-restore preset as active whose settings included the frame
/// cap or V-Sync: only then may Normal (with no snapshot left) reset NFUA HUD's cap.
pub fn preset_left_hud_cap(state: &Map<String, Value>, presets: &[Preset]) -> bool {
    let Some(active) = state.get("active").and_then(Value::as_str) else {
        return false;
    };
    if presets.iter().any(|p| p.restore && p.id == active) {
        return false;
    }
    state
        .get("active_settings")
        .and_then(Value::as_object)
        .is_some_and(|o| o.contains_key("fps_cap") || o.contains_key("vsync"))
}

fn restore_refused_for_game(ctx: &Ctx, state: &Map<String, Value>) -> bool {
    if ctx.nfua_wm() {
        return false;
    }
    let would_enable_comp = state
        .get("snapshot")
        .and_then(|s| s.get("commands"))
        .and_then(|c| c.get("compositor"))
        .and_then(Value::as_bool)
        == Some(true);
    would_enable_comp && game_running(ctx, state)
}

pub fn plan_preset(preset: &Preset, ctx: &mut Ctx, state: &Map<String, Value>) -> Value {
    let mut steps = Vec::new();
    let mut refused: Option<String> = None;
    let snap = state.get("snapshot").and_then(Value::as_object);
    if preset.restore {
        if snap.is_some() && restore_refused_for_game(ctx, state) {
            refused = Some(i18n::tr(REFUSED_RESTORE_GAME).into());
        }
        if let Some(sn) = snap {
            if let Some(files) = sn.get("files").and_then(Value::as_object) {
                if !files.is_empty() {
                    let mut fnames: Vec<&str> = files.keys().map(String::as_str).collect();
                    fnames.sort_unstable();
                    steps.push(json!({
                        "setting": "files",
                        "title": i18n::tr("Frame cap / V-Sync files"),
                        "text": i18n::tr("back to the saved values"),
                        "files": fnames,
                        "when": [WHEN_GAMES],
                        "available": true,
                        "notes": []
                    }));
                }
            }
            if let Some(cmds) = sn.get("commands").and_then(Value::as_object) {
                for &k in SETTINGS_ORDER {
                    if let Some(old) = cmds.get(k) {
                        let mut p = plan_setting(k, old, ctx);
                        p.text = format!("back to {}", describe_value(k, old, ctx));
                        steps.push(p.to_json());
                    }
                }
            }
        } else {
            steps.push(json!({
                "setting": Value::Null,
                "title": i18n::tr("Nothing to put back"),
                "text": i18n::tr("no preset has changed anything yet"),
                "when": [],
                "available": true,
                "notes": []
            }));
        }
    } else {
        if preset.settings.compositor == Some(true) && game_running(ctx, state) {
            refused = Some(i18n::tr(REFUSED_GAME).into());
        }
        for (k, v) in preset.settings.active_pairs() {
            steps.push(plan_setting(k, &v, ctx).to_json());
        }
    }
    let mut out = json!({
        "preset": preset.name,
        "id": preset.id,
        "restore": preset.restore,
        "gate": gate(Some(&ctx.env)),
        "steps": steps,
    });
    if let Some(r) = refused {
        out["refused"] = json!(r);
    }
    out
}

/// Single authoritative frame limiter (avoids dual-limiter beat stutter).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameLimiter {
    NfuaHud,
    MangoHud,
    Proton,
}

/// True when native NFUA HUD is installed (`nfua-hud-ctl` on PATH) or configured.
pub fn nfuahud_is_active(ctx: &Ctx) -> bool {
    ctx.which("nfua-hud-ctl").is_some() || ctx.nfuahud_file().is_file()
}

/// True when MangoHud is the single authoritative frame limiter (avoiding dual-limiter beat
/// stutter from running both MangoHud `fps_limit` and `DXVK_FRAME_RATE`/`VKD3D_FRAME_RATE`
/// simultaneously). Prefers MangoHud when installed or when no Proton `user_settings.py` exists.
pub fn mangohud_is_authoritative(ctx: &Ctx, targets: &[(PathBuf, &str, &str)]) -> bool {
    let has_proton = targets.iter().any(|(p, _, k)| *k == "proton" && p.is_file());
    ctx.which("mangohud").is_some() || !has_proton
}

/// Choose the single authoritative frame limiter: native NFUA HUD first, else MangoHud, else Proton.
pub fn authoritative_limiter(ctx: &Ctx, targets: &[(PathBuf, &str, &str)]) -> FrameLimiter {
    if nfuahud_is_active(ctx) {
        FrameLimiter::NfuaHud
    } else if mangohud_is_authoritative(ctx, targets) {
        FrameLimiter::MangoHud
    } else {
        FrameLimiter::Proton
    }
}

/// Acquire NFUA HUD's advisory config lock (`.config.conf.lock`) when updating `nfuahud` so
/// concurrent writes from `nfua-hud-settings` / `nfua-hud-ctl` never race.
fn update_target_file(
    path: &Path,
    form: &str,
    kind: &str,
    keys: &BTreeMap<String, Option<String>>,
    env_map: Option<&HashMap<String, String>>,
) -> Result<bool, String> {
    if kind == "nfuahud" {
        check_path(path, env_map)?;
        if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
            // Same sibling lock NFUA HUD uses: `<dir>/.<file name>.lock`.
            let lock_path = dir.join(format!(".{}.lock", name.to_string_lossy()));
            check_path(&lock_path, env_map)?;
            let lock_file = flock_with_timeout(&lock_path, HUD_LOCK_TIMEOUT)?;
            let res = kv_update(path, form, keys, env_map);
            // SAFETY: release the advisory flock before dropping the descriptor.
            unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN) };
            return res;
        }
    }
    kv_update(path, form, keys, env_map)
}

/// Best-effort live reload notification to running NFUA HUD instances after `config.conf` changes.
fn notify_nfuahud_reload(ctx: &Ctx) {
    if let Some(cmd) = ctx.which("nfua-hud-ctl") {
        let argv = vec![cmd.to_string_lossy().to_string(), "reload".into()];
        let _ = ctx.run(&argv);
    }
}

/// Compute target file key updates for `nfuahud`, `mangohud`, `proton`, and `envd` enforcing a
/// single authoritative frame limiter (`NfuaHud`, `MangoHud`, or `Proton`).
pub fn file_keys_for_target(
    setting: &str,
    value: &Value,
    kind: &str,
    current: &BTreeMap<String, String>,
    limiter: FrameLimiter,
) -> BTreeMap<String, Option<String>> {
    let mut out = BTreeMap::new();
    if setting == "fps_cap" {
        let n_i64 = value.as_i64().unwrap_or(0);
        let n = n_i64.to_string();
        if kind == "nfuahud" {
            let eff = if limiter == FrameLimiter::NfuaHud || n_i64 == 0 {
                // nfua-hud clamps non-zero limits to 24..=1000; 0 disables the cap.
                if n_i64 == 0 { "0".into() } else { n_i64.clamp(24, 1000).to_string() }
            } else {
                "0".into()
            };
            out.insert("fps_limit".into(), Some(eff));
        } else if kind == "mangohud" {
            let eff = if limiter == FrameLimiter::MangoHud || n_i64 == 0 { n } else { "0".into() };
            out.insert("fps_limit".into(), Some(eff));
        } else if kind == "envd" {
            for &k in ENVD_RETIRE {
                if current.contains_key(k) {
                    out.insert(k.into(), None);
                }
            }
        } else {
            let eff = if limiter == FrameLimiter::Proton || n_i64 == 0 { n } else { "0".into() };
            out.insert("DXVK_FRAME_RATE".into(), Some(eff.clone()));
            out.insert("VKD3D_FRAME_RATE".into(), Some(eff));
        }
    } else if setting == "vsync" {
        let on_bool = value.as_bool() == Some(true);
        let on = if on_bool { "1" } else { "0" };
        if kind == "nfuahud" {
            out.insert("vsync".into(), Some(if on_bool { "on" } else { "off" }.into()));
        } else if kind == "mangohud" {
            out.insert("vsync".into(), Some(if on_bool { "3" } else { "1" }.into()));
            out.insert("gl_vsync".into(), Some(on.into()));
        } else if kind == "envd" {
            for &k in ENVD_RETIRE {
                if current.contains_key(k) {
                    out.insert(k.into(), None);
                }
            }
        } else {
            let merged = merge_dxvk(
                current.get("DXVK_CONFIG").map(String::as_str),
                &[("dxgi.syncInterval", on), ("d3d9.presentInterval", on)],
            );
            out.insert("DXVK_CONFIG".into(), Some(merged));
        }
    }
    out
}

pub fn game_env(ctx: &mut Ctx, state: &Map<String, Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    // "Use HDR": only inside the HDR game session, where gamescope drives the display; on the X11
    // desktop this adds nothing (and the file is not even read unless the session says so).
    if nfua_common_rs::hdr::in_session() {
        let cfg = nfua_common_rs::hdr::HdrConfig::load();
        for (k, v) in nfua_common_rs::hdr::game_env(&cfg, true) {
            out.insert(k.to_string(), v.to_string());
        }
    }
    let Some(vs) = state
        .get("active_settings")
        .and_then(Value::as_object)
        .and_then(|o| o.get("vsync"))
        .and_then(Value::as_bool)
    else {
        return out;
    };
    for k in ctx.gl_sync_keys() {
        let v = if k == GL_NVIDIA {
            if vs { "1" } else { "0" }
        } else if vs {
            "3"
        } else {
            "0"
        };
        out.insert(k.to_string(), v.to_string());
    }
    out
}

pub fn sync_fps_to_hz(hz_arg: Option<&str>, ctx: &mut Ctx, plan_only: bool, force: bool) -> Value {
    let hz_val = if let Some(s) = hz_arg {
        match s.trim().parse::<f64>() {
            Ok(f) if f > 0.0 => Some(f.round() as u32),
            _ => {
                return json!({"ok": false, "synced": false, "reason": format!("invalid refresh rate {s:?}")});
            }
        }
    } else {
        ctx.refresh()
    };
    let Some(hz) = hz_val else {
        return json!({"ok": false, "synced": false, "reason": "display refresh rate is not known"});
    };
    let cfg = config::read(&config_path());
    let st = read_state();
    let auto_on = cfg.get("auto_fps_sync").and_then(Value::as_bool) == Some(true);
    let preset_auto = st
        .get("active_settings")
        .and_then(Value::as_object)
        .and_then(|o| o.get("fps_cap"))
        .and_then(Value::as_str)
        == Some("auto");
    if !(auto_on || preset_auto || force) {
        return json!({"ok": true, "synced": false, "skipped": true, "reason": "auto FPS sync is disabled", "hz": hz});
    }
    let vrr = ctx.vrr_active();
    let cap = auto_cap_for_hz(Some(hz), vrr).unwrap_or(0);
    let targets: Vec<(PathBuf, &str, &str)> = ctx
        .file_targets()
        .into_iter()
        .filter(|(p, form, kind)| (*form != "py" || p.is_file()) && (*kind != "envd" || p.is_file()))
        .collect();
    let gate_why = gate(Some(&ctx.env));
    if plan_only {
        return json!({
            "ok": true, "plan": true, "synced": false, "hz": hz, "vrr": vrr, "fps_cap": cap,
            "auto_fps_sync": auto_on, "preset_auto": preset_auto, "gate": gate_why,
            "targets": targets.iter().map(|(p, _, _)| p.to_string_lossy().to_string()).collect::<Vec<_>>(),
        });
    }
    if let Some(why) = gate_why {
        return json!({"ok": false, "synced": false, "hz": hz, "vrr": vrr, "fps_cap": cap, "refused": why});
    }
    let limiter = authoritative_limiter(ctx, &targets);
    let mut changed = Vec::new();
    let mut touched_hud = false;
    for (p, form, kind) in targets {
        if kind == "nfuahud" && limiter != FrameLimiter::NfuaHud {
            continue;
        }
        if limiter != FrameLimiter::MangoHud && kind == "mangohud" && !p.is_file() {
            continue;
        }
        let cur = kv_read(&p, form);
        let keys = file_keys_for_target("fps_cap", &json!(cap), kind, &cur, limiter);
        if !keys.is_empty() && update_target_file(&p, form, kind, &keys, Some(&ctx.env)).unwrap_or(false) {
            if kind == "nfuahud" {
                touched_hud = true;
            }
            changed.push(p.to_string_lossy().to_string());
        }
    }
    if touched_hud {
        notify_nfuahud_reload(ctx);
    }
    json!({"ok": true, "synced": true, "hz": hz, "vrr": vrr, "fps_cap": cap, "files": changed})
}

fn set_command(setting: &str, value: &Value, ctx: &mut Ctx) -> (bool, String) {
    match setting {
        "compositor" if ctx.nfua_wm() => (value.as_bool() != Some(true), i18n::tr(NO_COMPOSITOR).into()),
        "compositor" => (false, l10n::t(NO_COMPOSITOR_CONTROL).into_owned()),
        "gamemode" => {
            let on = value.as_bool().unwrap_or(false);
            let Some(cmd) = ctx.which("nfua-gamemode") else {
                return (false, i18n::tr("Game Mode is not installed").into());
            };
            let argv = vec![
                cmd.to_string_lossy().to_string(),
                if on { "--on" } else { "--off" }.into(),
            ];
            match ctx.run_timeout(&argv, SET_TIMEOUT) {
                Ok((rc, out, err)) => (
                    rc == 0,
                    if !err.trim().is_empty() {
                        err.trim().to_string()
                    } else if !out.trim().is_empty() {
                        out.trim().to_string()
                    } else {
                        if on { i18n::tr("Game Mode on") } else { i18n::tr("Game Mode off") }.into()
                    },
                ),
                Err(e) => (false, e),
            }
        }
        "gamemode_cpu" => {
            let mode = value.as_str().unwrap_or("auto");
            let Some(cmd) = ctx.which("nfua-gamemode") else {
                return (false, i18n::tr("Game Mode is not installed").into());
            };
            let argv = vec![
                cmd.to_string_lossy().to_string(),
                "--set".into(),
                format!("cpu_mode={mode}"),
            ];
            match ctx.run_timeout(&argv, SET_TIMEOUT) {
                Ok((rc, out, err)) => (
                    rc == 0,
                    if rc == 0 {
                        format!("{}: {}", i18n::tr("Game Mode CPUs"), cpu_title(mode))
                    } else {
                        format!("{}{}", err.trim(), out.trim())
                    },
                ),
                Err(e) => (false, e),
            }
        }
        "power_plan" => {
            let name = value.as_str().unwrap_or("balanced");
            let Some(cmd) = ctx.which("nfua-power") else {
                return (false, i18n::tr("Power Options is not installed").into());
            };
            let argv = vec![
                cmd.to_string_lossy().to_string(),
                "--plan".into(),
                name.into(),
            ];
            match ctx.run_timeout(&argv, SET_TIMEOUT) {
                Ok((rc, out, err)) => (
                    rc == 0,
                    if !err.trim().is_empty() {
                        err.trim().to_string()
                    } else if !out.trim().is_empty() {
                        out.trim().to_string()
                    } else {
                        plan_title(name).to_string()
                    },
                ),
                Err(e) => (false, e),
            }
        }
        "gpu_watts" => {
            let Some(w) = value.as_u64().and_then(|v| u32::try_from(v).ok()) else {
                return (false, format!("gpu_watts: {}", i18n::tr("Invalid value")));
            };
            gpu_set(ctx, w)
        }
        _ => (false, format!("{setting}: {}", i18n::tr("not available"))),
    }
}

pub fn apply_preset(preset: &Preset, ctx: &mut Ctx, presets: &[Preset], force: bool) -> Value {
    let at = now_unix_f64();
    if let Some(why) = gate(Some(&ctx.env)) {
        return json!({
            "preset": preset.name, "id": preset.id, "restore": preset.restore,
            "at": at, "steps": [], "ok": false, "refused": why
        });
    }
    // One writer at a time: two quick wheel picks must never record already-changed values
    // as the user's originals.
    let _lock = match lock_state(Some(&ctx.env), STATE_LOCK_TIMEOUT) {
        Ok(l) => l,
        Err(e) => {
            return json!({
                "preset": preset.name, "id": preset.id, "restore": preset.restore,
                "at": at, "steps": [], "ok": false, "refused": e
            });
        }
    };
    apply_preset_locked(preset, ctx, presets, force, at)
}

/// [`apply_preset`] body; the caller holds [`StateLock`].
fn apply_preset_locked(preset: &Preset, ctx: &mut Ctx, presets: &[Preset], force: bool, at: f64) -> Value {
    let mut state = match read_state_checked() {
        Ok(st) => st,
        Err(e) => {
            return json!({
                "preset": preset.name, "id": preset.id, "restore": preset.restore,
                "at": at, "steps": [], "ok": false, "refused": e
            });
        }
    };
    if preset.restore && !force && state.get("snapshot").is_some_and(|v| !v.is_null()) && restore_refused_for_game(ctx, &state) {
        return json!({
            "preset": preset.name, "id": preset.id, "restore": preset.restore,
            "at": at, "steps": [], "ok": false, "refused": i18n::tr(REFUSED_RESTORE_GAME)
        });
    }
    if !preset.restore && preset.settings.compositor == Some(true) && !force && game_running(ctx, &state) {
        return json!({
            "preset": preset.name, "id": preset.id, "restore": preset.restore,
            "at": at, "steps": [], "ok": false, "refused": i18n::tr(REFUSED_GAME)
        });
    }
    if preset.restore {
        if let Err(e) = write_state(state.clone(), Some(&ctx.env)) {
            return json!({
                "preset": preset.name, "id": preset.id, "restore": preset.restore,
                "at": at, "steps": [], "ok": false, "refused": e
            });
        }
    }

    let before = state.get("active").and_then(Value::as_str).map(String::from);
    let mut steps: Vec<Value> = Vec::new();
    let mut all_ok = true;

    if preset.restore {
        if let Some(mut snap) = state.get("snapshot").and_then(Value::as_object).cloned() {
            let mut files_map = snap
                .get("files")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if !files_map.is_empty() {
                let mut errors = Vec::new();
                let mut changed = 0usize;
                let mut touched_hud = false;
                let paths_list: Vec<String> = files_map.keys().cloned().collect();
                for path_str in paths_list {
                    let rec = files_map.get(&path_str).and_then(Value::as_object).cloned();
                    let Some(rec) = rec else { continue };
                    let form = rec.get("form").and_then(Value::as_str).unwrap_or("env");
                    let kind = rec.get("kind").and_then(Value::as_str).unwrap_or("envd");
                    let existed = rec.get("existed").and_then(Value::as_bool).unwrap_or(false);
                    let p = Path::new(&path_str);
                    if (form == "py" || !existed) && !p.is_file() {
                        files_map.remove(&path_str);
                        continue;
                    }
                    let mut keys = BTreeMap::new();
                    if let Some(kobj) = rec.get("keys").and_then(Value::as_object) {
                        for (k, v) in kobj {
                            if kind == "envd" && ENVD_RETIRE.contains(&k.as_str()) {
                                keys.insert(k.clone(), None);
                            } else {
                                keys.insert(k.clone(), v.as_str().map(String::from));
                            }
                        }
                    }
                    match update_target_file(p, form, kind, &keys, Some(&ctx.env)) {
                        Ok(did) => {
                            if did {
                                changed += 1;
                                if kind == "nfuahud" {
                                    touched_hud = true;
                                }
                            }
                            if !existed && kv_only_header_left(p) {
                                let _ = fs::remove_file(p);
                            }
                            files_map.remove(&path_str);
                        }
                        Err(e) => errors.push(e),
                    }
                }
                if touched_hud {
                    notify_nfuahud_reload(ctx);
                }
                let ok = errors.is_empty();
                if !ok {
                    all_ok = false;
                }
                steps.push(json!({
                    "setting": "files",
                    "title": i18n::tr("Frame cap / V-Sync"),
                    "text": if i18n::current_locale() == "en" { "put back" } else { i18n::tr("back to the saved values") },
                    "when": [WHEN_GAMES],
                    "ok": ok,
                    "detail": if errors.is_empty() { format!("{changed} file(s) put back") } else { errors.join("; ") }
                }));
            }
            let mut cmds_map = snap
                .get("commands")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for &k in SETTINGS_ORDER {
                if let Some(old) = cmds_map.get(k).cloned() {
                    let desc = describe_value(k, &old, ctx);
                    let (ok, detail) = if lever_now(k, ctx) == old {
                        (true, format!("already {desc}"))
                    } else {
                        set_command(k, &old, ctx)
                    };
                    if ok {
                        cmds_map.remove(k);
                    } else {
                        all_ok = false;
                    }
                    let step_text = if i18n::current_locale() == "en" {
                        format!("back to {desc}")
                    } else {
                        desc
                    };
                    steps.push(json!({
                        "setting": k, "title": setting_title(k), "text": step_text,
                        "when": [WHEN_NOW], "ok": ok, "detail": detail
                    }));
                }
            }
            if files_map.is_empty() && cmds_map.is_empty() {
                state.insert("snapshot".into(), Value::Null);
            } else {
                snap.insert("files".into(), Value::Object(files_map));
                snap.insert("commands".into(), Value::Object(cmds_map));
                state.insert("snapshot".into(), Value::Object(snap));
            }
        } else {
            // No saved snapshot: only when the state says a non-Normal preset set the frame cap or
            // V-Sync (its snapshot was lost) is a leftover NFUA HUD cap cleared. Otherwise the
            // cap in the HUD file is the user's own and stays untouched.
            let mut cleared_hud = false;
            if preset_left_hud_cap(&state, presets) && nfuahud_is_active(ctx) {
                let hud_path = ctx.nfuahud_file();
                if hud_path.is_file() {
                    let cur = kv_read(&hud_path, "env");
                    let set_by_preset = state.get("active_settings").and_then(Value::as_object);
                    let had_cap = set_by_preset.is_some_and(|o| o.contains_key("fps_cap"));
                    let had_vs = set_by_preset.is_some_and(|o| o.contains_key("vsync"));
                    let mut keys = BTreeMap::new();
                    if had_cap && cur.get("fps_limit").map(String::as_str).unwrap_or("0") != "0" {
                        keys.insert("fps_limit".into(), Some("0".into()));
                    }
                    if had_vs && cur.get("vsync").map(String::as_str).unwrap_or("auto") != "auto" {
                        keys.insert("vsync".into(), Some("auto".into()));
                    }
                    if !keys.is_empty()
                        && update_target_file(&hud_path, "env", "nfuahud", &keys, Some(&ctx.env)).unwrap_or(false)
                    {
                        notify_nfuahud_reload(ctx);
                        cleared_hud = true;
                    }
                }
            }
            if cleared_hud {
                steps.push(json!({
                    "setting": "files",
                    "title": i18n::tr("Frame cap / V-Sync"),
                    "text": if i18n::current_locale() == "en" { "reset to default" } else { i18n::tr("back to the saved values") },
                    "ok": true,
                    "detail": "NFUA HUD reset to unlimited / auto",
                    "when": [WHEN_NOW]
                }));
            } else {
                steps.push(json!({
                    "setting": Value::Null,
                    "title": i18n::tr("Nothing to put back"),
                    "ok": Value::Null,
                    "detail": i18n::tr("no preset has changed anything yet"),
                    "when": []
                }));
            }
        }
    } else {
        let mut snap = state
            .get("snapshot")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("taken_at".into(), json!(at));
                m.insert("files".into(), json!({}));
                m.insert("commands".into(), json!({}));
                m
            });

        let pairs = preset.settings.active_pairs();
        let targets = ctx.file_targets();
        let limiter = authoritative_limiter(ctx, &targets);

        // Phase 1: plan all levers and capture the full restore snapshot BEFORE mutating any
        // file or running any system command, then persist it to state.json immediately so a
        // crash or interruption mid-apply can always restore cleanly.
        /// `(file, form, kind, key -> new value or removal)` of one planned config file edit.
        type FileOp = (PathBuf, &'static str, &'static str, BTreeMap<String, Option<String>>);
        struct PlannedLever {
            key: &'static str,
            val: Value,
            plan: PlanStep,
            file_ops: Vec<FileOp>,
        }
        let mut planned: Vec<PlannedLever> = Vec::with_capacity(pairs.len());
        let mut files_snap = snap
            .get("files")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut cmds_snap = snap
            .get("commands")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        for (k, v) in &pairs {
            let mut p = plan_setting(k, v, ctx);
            let mut file_ops = Vec::new();
            if p.available {
                if *k == "fps_cap" || *k == "vsync" {
                    let val_for_file = if *k == "fps_cap" {
                        let cap = FpsCap::from_json(v).ok().flatten().unwrap_or(FpsCap::Fixed(0));
                        json!(cap_value(&cap, ctx).unwrap_or(0))
                    } else {
                        v.clone()
                    };
                    for &(ref path, form, kind) in &targets {
                        if form == "py" && !path.is_file() {
                            continue;
                        }
                        if kind == "nfuahud" && limiter != FrameLimiter::NfuaHud {
                            continue;
                        }
                        if limiter != FrameLimiter::MangoHud && kind == "mangohud" && !path.is_file() {
                            continue;
                        }
                        let cur = kv_read(path, form);
                        let keys = file_keys_for_target(k, &val_for_file, kind, &cur, limiter);
                        if keys.is_empty() {
                            continue;
                        }
                        let p_str = path.to_string_lossy().to_string();
                        let entry = files_snap.entry(p_str).or_insert_with(|| {
                            json!({"form": form, "kind": kind, "existed": path.is_file(), "keys": {}})
                        });
                        if let Some(kobj) = entry.get_mut("keys").and_then(Value::as_object_mut) {
                            for key_name in keys.keys() {
                                if !kobj.contains_key(key_name) {
                                    kobj.insert(
                                        key_name.clone(),
                                        cur.get(key_name)
                                            .map(|s| Value::String(s.clone()))
                                            .unwrap_or(Value::Null),
                                    );
                                }
                            }
                        }
                        file_ops.push((path.clone(), form, kind, keys));
                    }
                } else if !cmds_snap.contains_key(*k) {
                    let old = lever_now(k, ctx);
                    if old.is_null() {
                        // Without the current value Normal could never put it back: skip.
                        p.available = false;
                        p.notes.push(
                            l10n::t("skipped: the current value could not be read, so it could not be put back")
                                .into_owned(),
                        );
                    } else {
                        cmds_snap.insert((*k).to_string(), old);
                    }
                }
            }
            planned.push(PlannedLever {
                key: k,
                val: v.clone(),
                plan: p,
                file_ops,
            });
        }
        snap.insert("files".into(), Value::Object(files_snap));
        snap.insert("commands".into(), Value::Object(cmds_snap));
        state.insert("snapshot".into(), Value::Object(snap));
        if let Err(e) = write_state(state.clone(), Some(&ctx.env)) {
            return json!({
                "preset": preset.name, "id": preset.id, "restore": preset.restore,
                "at": at, "steps": [], "ok": false, "refused": e
            });
        }

        // Phase 2: apply all planned levers now that the restore snapshot is durable on disk.
        let mut touched_hud = false;
        for item in planned {
            let k = item.key;
            let p = item.plan;
            if !p.available {
                steps.push(json!({
                    "setting": k, "title": p.title, "text": p.text, "ok": Value::Null,
                    "detail": if p.notes.is_empty() { i18n::tr("not available").into() } else { p.notes.join("; ") },
                    "when": []
                }));
                continue;
            }
            if k == "fps_cap" || k == "vsync" {
                let mut changed_files = Vec::new();
                let mut err_str: Option<String> = None;
                for (path, form, kind, keys) in item.file_ops {
                    match update_target_file(&path, form, kind, &keys, Some(&ctx.env)) {
                        Ok(true) => {
                            if kind == "nfuahud" {
                                touched_hud = true;
                            }
                            changed_files.push(path.to_string_lossy().to_string());
                        }
                        Ok(false) => {}
                        Err(e) => {
                            err_str = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = err_str {
                    all_ok = false;
                    steps.push(json!({
                        "setting": k, "title": p.title, "text": p.text, "when": p.when,
                        "ok": false, "detail": e
                    }));
                } else {
                    steps.push(json!({
                        "setting": k, "title": p.title, "text": p.text, "when": p.when,
                        "ok": true, "detail": format!("{} file(s) changed", changed_files.len()),
                        "files": changed_files
                    }));
                }
            } else {
                let (ok, detail) = set_command(k, &item.val, ctx);
                if !ok {
                    all_ok = false;
                }
                steps.push(json!({
                    "setting": k, "title": p.title, "text": p.text, "when": p.when,
                    "ok": ok, "detail": detail
                }));
            }
        }
        if touched_hud {
            notify_nfuahud_reload(ctx);
        }
    }

    // Notify taskbar --logo-state (best effort)
    let mut logo_calls = Vec::new();
    let restore_ids: HashSet<&str> = presets
        .iter()
        .filter(|p| p.restore)
        .map(|p| p.id.as_str())
        .collect();
    if let Some(ref b) = before {
        if b != &preset.id && !restore_ids.contains(b.as_str()) {
            logo_calls.push((b.clone(), "off"));
        }
    }
    if !preset.restore {
        logo_calls.push((preset.id.clone(), "on"));
    }
    let mut logo_res = Vec::new();
    if !logo_calls.is_empty() {
        let tb = ctx.which("nfua-taskbar");
        for (pid, word) in logo_calls {
            let st_name = format!("preset-{pid}");
            if let Some(ref cmd) = tb {
                let argv = vec![
                    cmd.to_string_lossy().to_string(),
                    "--logo-state".into(),
                    st_name.clone(),
                    word.into(),
                ];
                let (ok, detail) = match ctx.run(&argv) {
                    Ok((rc, out, err)) => (rc == 0, format!("{}{}", err.trim(), out.trim())),
                    Err(e) => (false, e),
                };
                logo_res.push(json!({"state": st_name, "word": word, "ok": ok, "detail": detail}));
            } else {
                logo_res.push(json!({"state": st_name, "word": word, "ok": false, "detail": i18n::tr("the taskbar is not installed")}));
            }
        }
    }

    let res = json!({
        "preset": preset.name,
        "id": preset.id,
        "restore": preset.restore,
        "at": at,
        "steps": steps,
        "ok": all_ok,
        "logo": logo_res,
    });
    state.insert("active".into(), json!(preset.id));
    state.insert("active_name".into(), json!(preset.name));
    state.insert(
        "active_colour".into(),
        glow_colour(preset).map(Value::String).unwrap_or(Value::Null),
    );
    state.insert("applied_at".into(), json!(at));
    state.insert("last".into(), res.clone());
    if preset.restore {
        state.insert("active_settings".into(), Value::Null);
    } else {
        let mut amap = Map::new();
        for (k, v) in preset.settings.active_pairs() {
            amap.insert(k.to_string(), v);
        }
        state.insert("active_settings".into(), Value::Object(amap));
    }
    let _ = write_state(state, Some(&ctx.env));
    res
}

pub fn recover(ctx: &mut Ctx, presets: &[Preset]) -> Value {
    if let Some(why) = gate(Some(&ctx.env)) {
        return json!({"ok": false, "recovered": false, "refused": why});
    }
    let _lock = match lock_state(Some(&ctx.env), STATE_LOCK_TIMEOUT) {
        Ok(l) => l,
        Err(e) => return json!({"ok": false, "recovered": false, "refused": e}),
    };
    let mut state = match read_state_checked() {
        Ok(st) => st,
        Err(e) => return json!({"ok": false, "recovered": false, "refused": e}),
    };
    let proc_root = ctx
        .env
        .get("NFUA_PRESETS_PROC")
        .cloned()
        .unwrap_or_else(|| "/proc".into());
    // Dead sessions (crash, reboot, recycled PID) are always dropped, snapshot or not, so the
    // daemon stops its 5 s session check once no game is left.
    let (sessions, pruned) = prune_dead_sessions(&state, &proc_root);
    if pruned {
        state.insert("active_sessions".into(), Value::Object(sessions));
        let _ = write_state(state.clone(), Some(&ctx.env));
    }
    if state.get("snapshot").is_none_or(|v| v.is_null()) {
        return json!({"ok": true, "recovered": false, "pruned": pruned, "reason": i18n::tr("no pending snapshot")});
    }
    if game_running(ctx, &state) {
        return json!({"ok": true, "recovered": false, "pruned": pruned, "reason": i18n::tr("game still running")});
    }
    let Some(norm) = presets.iter().find(|p| p.restore) else {
        return json!({"ok": false, "recovered": false, "reason": i18n::tr("no restore preset")});
    };
    let mut res = apply_preset_locked(norm, ctx, presets, false, now_unix_f64());
    let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(false);
    res["recovered"] = json!(ok);
    res["pruned"] = json!(pruned);
    res
}

// ---------------------------------------------------------------------------
// Start button Logo Patterns & Program Rules (contract v1)
// ---------------------------------------------------------------------------

pub const LOGO_VERSION: u32 = 1;
pub const EFFECTS_KEY: &str = "start.logo_effects";
pub const PRIVACY_KEY: &str = "start.logo_privacy";
pub const LOW_CONTRAST_KEY: &str = "start.logo_low_contrast";
pub const LOW_CONTRASTS: &[&str] = &["outline", "shade", "as-is"];
pub const ANIMS: &[&str] = &["none", "pulse", "breathe"];
pub const OFFS: &[&str] = &["hidden", "dark"];
pub const BYS: &[&str] = &["process", "exe", "wm_class"];
pub const WHENS: &[&str] = &["running", "front"];
pub const QUICK_COLOURS: &[(&str, &str)] = &[
    ("Red", "#e81123"),
    ("Orange", "#ff7a00"),
    ("Yellow", "#fce100"),
    ("Green", "#16c60c"),
    ("Teal", "#008080"),
    ("Blue", "#0078d7"),
    ("Violet", "#a855f7"),
];
pub const CURATED_NEON_SWATCHES: &[(&str, &str)] = &[
    ("Crimson Red", "#ff374b"),
    ("Electric Violet", "#a855f7"),
    ("Cyber Cyan", "#00e5ff"),
    ("Emerald Frost", "#10b981"),
    ("Pure Frost", "#ffffff"),
    ("Sky Blue", "#38bdf8"),
    ("Solar Amber", "#ff7a00"),
    ("Gold Spark", "#f59e0b"),
    ("Neon Rose", "#ec4899"),
];
pub const NO_RULES: &[&str] = &[
    "builtin:mic",
    "builtin:camera",
    "builtin:clock",
    "builtin:clock-ringing",
];
pub const LAYER_ORDER: &[&str] = &[
    "Off switch: a plain logo, nothing on it (optionally still the microphone / camera signals)",
    "Time is up (Clock)",
    "Camera in use",
    "Microphone in use",
    "Program rules (this list, top first)",
    "Game Mode",
    "Preset glow",
    "Clock timer",
    "Base logo",
];

pub fn start_button_size(style: &str, bar: &str) -> (u32, u32, u32) {
    match (style, bar) {
        ("modern", "small") => (12, 28, 30),
        ("modern", "normal") => (20, 44, 48),
        ("modern", "large") => (24, 54, 60),
        (_, "small") => (12, 38, 30),
        (_, "large") => (20, 60, 48),
        _ => (16, 50, 40),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlowSpec {
    pub colour: String, // "#rrggbb" or "accent"
    pub strength: u32,  // 0..=100
    pub size: u32,      // 40..=100
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogoPattern {
    pub id: String,
    pub name: String,
    pub squares: [String; 9], // "#rrggbb" | "ink" | "accent" | "off" | "base"
    pub off: String,          // "hidden" | "dark"
    pub glow: Option<GlowSpec>,
    pub anim: String,         // "none" | "pulse" | "breathe"
    pub period_ms: u32,       // 600..=10000
    pub builtin: bool,
}

impl LogoPattern {
    pub fn to_json(&self) -> Value {
        let glow_v = match &self.glow {
            Some(g) => json!({
                "colour": g.colour,
                "strength": g.strength,
                "size": g.size,
            }),
            None => Value::Null,
        };
        json!({
            "name": self.name,
            "squares": self.squares.to_vec(),
            "off": self.off,
            "glow": glow_v,
            "anim": self.anim,
            "period_ms": self.period_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramRule {
    pub by: String,      // "process" | "exe" | "wm_class"
    pub value: String,
    pub when: String,    // "running" | "front"
    pub pattern: String, // pattern id or "builtin:..."
    pub enabled: bool,
}

impl ProgramRule {
    pub fn to_json(&self) -> Value {
        json!({
            "program": {"by": self.by, "value": self.value},
            "when": self.when,
            "pattern": self.pattern,
            "enabled": self.enabled,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogoPatternsData {
    pub builtins: Vec<LogoPattern>,
    pub patterns: Vec<LogoPattern>, // user-defined custom patterns
    pub rules: Vec<ProgramRule>,
}

pub fn builtin_patterns() -> Vec<LogoPattern> {
    let base9 = || std::array::from_fn(|_| "base".to_string());
    let mut game_sq = base9();
    for (i, v) in [
        "off", "#16c60c", "off", "#16c60c", "off", "#16c60c", "off", "#16c60c", "off",
    ]
    .iter()
    .enumerate()
    {
        game_sq[i] = (*v).to_string();
    }
    let mut mic_sq = base9();
    mic_sq[4] = "#e81123".to_string();
    let mut cam_sq = base9();
    cam_sq[3] = "#008080".to_string();
    cam_sq[5] = "#008080".to_string();
    vec![
        LogoPattern {
            id: "builtin:base".into(),
            name: "Plain logo".into(),
            squares: base9(),
            off: "hidden".into(),
            glow: None,
            anim: "none".into(),
            period_ms: 2400,
            builtin: true,
        },
        LogoPattern {
            id: "builtin:preset-max-fps".into(),
            name: "Preset glow: Max FPS".into(),
            squares: base9(),
            off: "hidden".into(),
            glow: Some(GlowSpec {
                colour: "#ff6978".into(),
                strength: 60,
                size: 70,
            }),
            anim: "none".into(),
            period_ms: 2400,
            builtin: true,
        },
        LogoPattern {
            id: "builtin:game".into(),
            name: "Game Mode".into(),
            squares: game_sq,
            off: "dark".into(),
            glow: None,
            anim: "none".into(),
            period_ms: 2400,
            builtin: true,
        },
        LogoPattern {
            id: "builtin:mic".into(),
            name: "Microphone in use".into(),
            squares: mic_sq,
            off: "hidden".into(),
            glow: None,
            anim: "none".into(),
            period_ms: 2400,
            builtin: true,
        },
        LogoPattern {
            id: "builtin:camera".into(),
            name: "Camera in use".into(),
            squares: cam_sq,
            off: "hidden".into(),
            glow: None,
            anim: "none".into(),
            period_ms: 2400,
            builtin: true,
        },
    ]
}

fn is_valid_square(s: &str) -> bool {
    matches!(s, "ink" | "accent" | "off" | "base") || is_valid_hex(s)
}

pub fn load_logo_patterns() -> (LogoPatternsData, Option<String>) {
    let (dark_bar, accent) = crate::configurator::current_bar_polarity_and_accent();
    load_logo_patterns_from(&logo_patterns_path(), dark_bar, accent)
}

pub fn load_logo_patterns_from(
    p: &Path,
    dark_bar: bool,
    accent: (u8, u8, u8),
) -> (LogoPatternsData, Option<String>) {
    let builtins = builtin_patterns();
    let Ok(txt) = fs::read_to_string(p) else {
        return (
            LogoPatternsData {
                builtins,
                patterns: Vec::new(),
                rules: Vec::new(),
            },
            None,
        );
    };
    let parsed: Value = match serde_json::from_str(&txt) {
        Ok(v) => v,
        Err(e) => {
            return (
                LogoPatternsData {
                    builtins,
                    patterns: Vec::new(),
                    rules: Vec::new(),
                },
                Some(format!("logo-patterns.json cannot be read ({e}): starting empty")),
            );
        }
    };
    let Some(obj) = parsed.as_object() else {
        return (
            LogoPatternsData {
                builtins,
                patterns: Vec::new(),
                rules: Vec::new(),
            },
            Some("logo-patterns.json is not valid: starting empty".into()),
        );
    };
    let mut custom = Vec::new();
    if let Some(pats) = obj.get("patterns").and_then(Value::as_object) {
        for (pid, pv) in pats {
            if pid.starts_with("builtin:") {
                continue;
            }
            let Some(po) = pv.as_object() else { continue };
            let name = po
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let Some(sq_arr) = po.get("squares").and_then(Value::as_array) else {
                continue;
            };
            if name.is_empty() || sq_arr.len() != 9 {
                continue;
            }
            let mut squares: [String; 9] = std::array::from_fn(|_| "base".to_string());
            let mut sq_ok = true;
            for (idx, sv) in sq_arr.iter().enumerate() {
                if let Some(s) = sv.as_str() {
                    if is_valid_square(s) {
                        squares[idx] = if s.starts_with('#') {
                            s.to_ascii_lowercase()
                        } else {
                            s.to_string()
                        };
                    } else {
                        sq_ok = false;
                    }
                } else {
                    sq_ok = false;
                }
            }
            if !sq_ok {
                continue;
            }
            let off = po
                .get("off")
                .and_then(Value::as_str)
                .filter(|s| OFFS.contains(s))
                .unwrap_or("hidden")
                .to_string();
            let glow = po.get("glow").and_then(Value::as_object).and_then(|go| {
                let col = go.get("colour").and_then(Value::as_str)?;
                let col_clean = if col == "accent" {
                    "accent".to_string()
                } else {
                    normalize_hex(col)?
                };
                let strength = go.get("strength").and_then(Value::as_u64).unwrap_or(60).min(100) as u32;
                let size = go.get("size").and_then(Value::as_u64).unwrap_or(100).clamp(40, 100) as u32;
                Some(GlowSpec {
                    colour: col_clean,
                    strength,
                    size,
                })
            });
            let anim = po
                .get("anim")
                .and_then(Value::as_str)
                .filter(|s| ANIMS.contains(s))
                .unwrap_or("none")
                .to_string();
            let period_ms = po
                .get("period_ms")
                .and_then(Value::as_u64)
                .unwrap_or(2400)
                .clamp(600, 10000) as u32;
            let mut pat = LogoPattern {
                id: pid.clone(),
                name,
                squares,
                off,
                glow,
                anim,
                period_ms,
                builtin: false,
            };
            crate::configurator::sanitize_logo_tricolor_inversion(&mut pat, dark_bar, accent);
            custom.push(pat);
        }
    }
    let mut rules = Vec::new();
    if let Some(rarr) = obj.get("rules").and_then(Value::as_array) {
        for rv in rarr.iter().take(64) {
            let Some(ro) = rv.as_object() else { continue };
            let Some(po) = ro.get("program").and_then(Value::as_object) else {
                continue;
            };
            let by = po
                .get("by")
                .and_then(Value::as_str)
                .filter(|s| BYS.contains(s))
                .unwrap_or("process")
                .to_string();
            let value = po
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if value.is_empty() {
                continue;
            }
            let when = ro
                .get("when")
                .and_then(Value::as_str)
                .filter(|s| WHENS.contains(s))
                .unwrap_or("running")
                .to_string();
            let pattern = ro
                .get("pattern")
                .and_then(Value::as_str)
                .unwrap_or("builtin:base")
                .to_string();
            let enabled = ro.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            rules.push(ProgramRule {
                by,
                value,
                when,
                pattern,
                enabled,
            });
        }
    }
    (
        LogoPatternsData {
            builtins,
            patterns: custom,
            rules,
        },
        None,
    )
}

pub fn save_logo_patterns(data: &LogoPatternsData) -> Result<(), String> {
    if in_automation() && !in_harness(None) {
        return Err(AGENT_GATE.into());
    }
    let p = logo_patterns_path();
    check_path(&p, None)?;
    let (dark_bar, accent) = crate::configurator::current_bar_polarity_and_accent();
    save_logo_patterns_to(data, &p, dark_bar, accent)
}

pub fn save_logo_patterns_to(
    data: &LogoPatternsData,
    p: &Path,
    dark_bar: bool,
    accent: (u8, u8, u8),
) -> Result<(), String> {
    let mut pats_map = Map::new();
    for pat in &data.patterns {
        let name = pat.name.trim();
        if name.is_empty() || name.chars().count() > 60 {
            return Err(format!("pattern {}: a name of 1 to 60 characters", pat.id));
        }
        let mut safe_pat = pat.clone();
        crate::configurator::sanitize_logo_tricolor_inversion(&mut safe_pat, dark_bar, accent);
        pats_map.insert(safe_pat.id.clone(), safe_pat.to_json());
    }
    let mut rules_arr = Vec::with_capacity(data.rules.len());
    for (i, r) in data.rules.iter().enumerate() {
        if r.value.trim().is_empty() {
            return Err(format!("rule {}: program value cannot be empty", i + 1));
        }
        rules_arr.push(r.to_json());
    }
    let mut obj = Map::new();
    obj.insert("version".into(), json!(LOGO_VERSION));
    obj.insert("patterns".into(), Value::Object(pats_map));
    obj.insert("rules".into(), Value::Array(rules_arr));
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    config::atomic_write_json(p, &obj).map_err(|e| e.to_string())
}

pub fn new_pattern_id(data: &LogoPatternsData, name: &str) -> String {
    let base = slugify(name, "pattern");
    let base: String = base.chars().take(32).collect();
    let exists = |id: &str| {
        data.patterns.iter().any(|p| p.id == id) || data.builtins.iter().any(|p| p.id == id)
    };
    if !exists(&base) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let cand = format!("{base}-{n}");
        if !exists(&cand) {
            return cand;
        }
        n += 1;
    }
}

pub fn running_programs() -> Vec<String> {
    let mut names = HashSet::new();
    let uid = unsafe { libc::getuid() };
    if let Ok(rd) = fs::read_dir("/proc") {
        for ent in rd.flatten() {
            let fname = ent.file_name().to_string_lossy().to_string();
            if !fname.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let p = ent.path();
            if let Ok(md) = fs::metadata(&p) {
                use std::os::unix::fs::MetadataExt;
                if md.uid() != uid {
                    continue;
                }
            }
            if fs::read(p.join("cmdline")).map(|v| v.is_empty()).unwrap_or(true) {
                continue;
            }
            if let Ok(comm) = fs::read_to_string(p.join("comm")) {
                let c = comm.trim();
                if !c.is_empty() {
                    names.insert(c.to_string());
                }
            }
        }
    }
    let mut out: Vec<String> = names.into_iter().collect();
    out.sort_by_key(|a| a.to_ascii_lowercase());
    out
}

pub fn taskbar_get_bool(ctx: &Ctx, key: &str, default: bool) -> bool {
    let Some(cmd) = ctx.which("nfua-taskbar") else {
        return default;
    };
    ctx.run_json(&[
        cmd.to_string_lossy().to_string(),
        "--get".into(),
        key.into(),
    ])
    .and_then(|v| v.as_bool())
    .unwrap_or(default)
}

pub fn taskbar_get_str(ctx: &Ctx, key: &str, default: &str) -> String {
    let Some(cmd) = ctx.which("nfua-taskbar") else {
        return default.to_string();
    };
    ctx.run_json(&[
        cmd.to_string_lossy().to_string(),
        "--get".into(),
        key.into(),
    ])
    .and_then(|v| v.as_str().map(String::from))
    .unwrap_or_else(|| default.to_string())
}

pub fn taskbar_set_setting(ctx: &Ctx, key: &str, value: &Value) -> (bool, String) {
    let Some(cmd) = ctx.which("nfua-taskbar") else {
        return (false, i18n::tr("the taskbar is not installed").into());
    };
    let argv = vec![
        cmd.to_string_lossy().to_string(),
        "--set".into(),
        format!("{key}={value}"),
    ];
    match ctx.run(&argv) {
        Ok((rc, out, err)) => (rc == 0, format!("{}{}", err.trim(), out.trim())),
        Err(e) => (false, e),
    }
}

// WCAG contrast helpers for Start button low-contrast tile handling
fn srgb_lum(rgb: (u8, u8, u8)) -> f64 {
    let ch = |v: u8| {
        let f = v as f64 / 255.0;
        if f <= 0.03928 {
            f / 12.92
        } else {
            ((f + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(rgb.0) + 0.7152 * ch(rgb.1) + 0.0722 * ch(rgb.2)
}

fn contrast_ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let la = srgb_lum(a);
    let lb = srgb_lum(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

pub fn worst_bar_contrast(rgb: (u8, u8, u8), light: bool) -> f64 {
    let bgs: &[(u8, u8, u8)] = if light {
        &[(0xcc, 0xcc, 0xcc), (0xe0, 0xe0, 0xe0), (0xb2, 0xb2, 0xb2)]
    } else {
        &[(0x10, 0x10, 0x10), (0x26, 0x26, 0x26), (0x1c, 0x1c, 0x1c)]
    };
    bgs.iter()
        .map(|&bg| contrast_ratio(rgb, bg))
        .fold(f64::INFINITY, f64::min)
}

pub fn shade_for_bar(mut rgb: (u8, u8, u8), light: bool) -> (u8, u8, u8) {
    for _ in 0..40 {
        if worst_bar_contrast(rgb, light) >= 1.8 {
            return rgb;
        }
        if light {
            rgb = (
                (rgb.0 as f64 * 0.93) as u8,
                (rgb.1 as f64 * 0.93) as u8,
                (rgb.2 as f64 * 0.93) as u8,
            );
        } else {
            rgb = (
                (rgb.0 as f64 + (255.0 - rgb.0 as f64) * 0.12 + 1.0).min(255.0) as u8,
                (rgb.1 as f64 + (255.0 - rgb.1 as f64) * 0.12 + 1.0).min(255.0) as u8,
                (rgb.2 as f64 + (255.0 - rgb.2 as f64) * 0.12 + 1.0).min(255.0) as u8,
            );
        }
    }
    rgb
}

fn is_valid_pattern_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && !id.starts_with("builtin:")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Validate a `logo-patterns.json` document against contract v1.
/// Returns `Ok((pattern_count, rule_count))` or `Err(list_of_problems)`.
pub fn validate_logo_patterns_value(val: &Value) -> Result<(usize, usize), Vec<String>> {
    let mut errs = Vec::new();
    let Some(obj) = val.as_object() else {
        return Err(vec!["not an object".into()]);
    };
    if let Some(v) = obj.get("version") {
        if v.as_u64() != Some(LOGO_VERSION as u64) {
            errs.push(format!("version {v} (expected {LOGO_VERSION})"));
        }
    }
    let builtins: HashSet<String> = builtin_patterns().into_iter().map(|p| p.id).collect();
    let mut valid_ids = HashSet::new();
    let mut pat_count = 0usize;
    if let Some(pv) = obj.get("patterns") {
        if let Some(pmap) = pv.as_object() {
            for (pid, pval) in pmap {
                if !is_valid_pattern_id(pid) {
                    errs.push(format!(
                        "pattern id {pid:?}: 1-40 letters, digits, - _ . (builtin: is reserved)"
                    ));
                    continue;
                }
                let Some(po) = pval.as_object() else {
                    errs.push(format!("pattern {pid}: not an object"));
                    continue;
                };
                let name = po
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let mut ok = true;
                if name.is_empty() || name.chars().count() > 60 {
                    errs.push(format!("pattern {pid}: a name of 1 to 60 characters"));
                    ok = false;
                }
                match po.get("squares").and_then(Value::as_array) {
                    Some(sq) if sq.len() == 9 => {
                        for (idx, sv) in sq.iter().enumerate() {
                            if !sv.as_str().is_some_and(is_valid_square) {
                                errs.push(format!(
                                    "pattern {pid}: square {} must be #rrggbb, ink, accent, off or base",
                                    idx + 1
                                ));
                                ok = false;
                            }
                        }
                    }
                    _ => {
                        errs.push(format!("pattern {pid}: exactly 9 squares required"));
                        ok = false;
                    }
                }
                if let Some(off) = po.get("off") {
                    if !off.as_str().is_some_and(|s| OFFS.contains(&s)) {
                        errs.push(format!("pattern {pid}: off must be hidden or dark"));
                        ok = false;
                    }
                }
                if let Some(gv) = po.get("glow") {
                    if !gv.is_null() {
                        if let Some(go) = gv.as_object() {
                            let col_ok = go
                                .get("colour")
                                .and_then(Value::as_str)
                                .is_some_and(|c| c == "accent" || is_valid_hex(c));
                            if !col_ok {
                                errs.push(format!("pattern {pid}: glow colour #rrggbb or accent"));
                                ok = false;
                            }
                            if let Some(st) = go.get("strength") {
                                if !st.as_u64().is_some_and(|n| n <= 100) {
                                    errs.push(format!("pattern {pid}: glow strength 0..100"));
                                    ok = false;
                                }
                            }
                            if let Some(sz) = go.get("size") {
                                if !sz.as_u64().is_some_and(|n| (40..=100).contains(&n)) {
                                    errs.push(format!("pattern {pid}: glow size 40..100"));
                                    ok = false;
                                }
                            }
                        } else {
                            errs.push(format!("pattern {pid}: glow is an object or null"));
                            ok = false;
                        }
                    }
                }
                if let Some(av) = po.get("anim") {
                    if !av.as_str().is_some_and(|s| ANIMS.contains(&s)) {
                        errs.push(format!("pattern {pid}: anim must be none, pulse or breathe"));
                        ok = false;
                    }
                }
                if let Some(per) = po.get("period_ms") {
                    if !per.as_u64().is_some_and(|n| (600..=10000).contains(&n)) {
                        errs.push(format!("pattern {pid}: period_ms must be 600..10000"));
                        ok = false;
                    }
                }
                if ok {
                    valid_ids.insert(pid.clone());
                    pat_count += 1;
                }
            }
        } else {
            errs.push("patterns must be an object".into());
        }
    }
    let mut rule_count = 0usize;
    if let Some(rv) = obj.get("rules") {
        if let Some(rarr) = rv.as_array() {
            if rarr.len() > 64 {
                errs.push("rules: at most 64 rules allowed".into());
            }
            for (i, item) in rarr.iter().enumerate() {
                let Some(ro) = item.as_object() else {
                    errs.push(format!("rule {}: not an object", i + 1));
                    continue;
                };
                let prog_ok = ro.get("program").and_then(Value::as_object).is_some_and(|po| {
                    let by_ok = po.get("by").and_then(Value::as_str).is_some_and(|b| BYS.contains(&b));
                    let val_ok = po
                        .get("value")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .is_some_and(|v| !v.is_empty() && v.len() <= 256);
                    by_ok && val_ok
                });
                if !prog_ok {
                    errs.push(format!(
                        "rule {}: program requires by (process/exe/wm_class) and non-empty value",
                        i + 1
                    ));
                }
                if let Some(w) = ro.get("when") {
                    if !w.as_str().is_some_and(|s| WHENS.contains(&s)) {
                        errs.push(format!("rule {}: when must be running or front", i + 1));
                    }
                }
                let pat_id = ro.get("pattern").and_then(Value::as_str).unwrap_or("");
                if !valid_ids.contains(pat_id) && !builtins.contains(pat_id) {
                    errs.push(format!("rule {}: unknown pattern {pat_id:?}", i + 1));
                }
                if let Some(en) = ro.get("enabled") {
                    if !en.is_boolean() {
                        errs.push(format!("rule {}: enabled must be true or false", i + 1));
                    }
                }
                rule_count += 1;
            }
        } else {
            errs.push("rules must be an array".into());
        }
    }
    if errs.is_empty() {
        Ok((pat_count, rule_count))
    } else {
        Err(errs)
    }
}

/// Load a single pattern JSON file (or built-in id like `builtin:game`) for `--logo-render`.
pub fn load_single_logo_pattern(spec: &str) -> Result<LogoPattern, String> {
    if let Some(b) = builtin_patterns().into_iter().find(|p| p.id == spec) {
        return Ok(b);
    }
    let txt = fs::read_to_string(spec).map_err(|e| format!("{spec}: {e}"))?;
    let val: Value = serde_json::from_str(&txt).map_err(|e| format!("{spec}: invalid JSON: {e}"))?;
    let po = val
        .as_object()
        .ok_or_else(|| format!("{spec}: pattern must be a JSON object"))?;
    let name = po
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Pattern")
        .trim()
        .to_string();
    let sq_arr = po
        .get("squares")
        .and_then(Value::as_array)
        .filter(|a| a.len() == 9)
        .ok_or_else(|| format!("{spec}: squares must have 9 entries"))?;
    let mut squares: [String; 9] = std::array::from_fn(|_| "base".to_string());
    for (idx, sv) in sq_arr.iter().enumerate() {
        let s = sv
            .as_str()
            .filter(|s| is_valid_square(s))
            .ok_or_else(|| format!("{spec}: invalid square at index {idx}"))?;
        squares[idx] = if s.starts_with('#') {
            s.to_ascii_lowercase()
        } else {
            s.to_string()
        };
    }
    let off = po
        .get("off")
        .and_then(Value::as_str)
        .filter(|s| OFFS.contains(s))
        .unwrap_or("hidden")
        .to_string();
    let glow = po.get("glow").and_then(Value::as_object).and_then(|go| {
        let col = go.get("colour").and_then(Value::as_str)?;
        let col_clean = if col == "accent" {
            "accent".to_string()
        } else {
            normalize_hex(col)?
        };
        let strength = go.get("strength").and_then(Value::as_u64).unwrap_or(60).min(100) as u32;
        let size = go.get("size").and_then(Value::as_u64).unwrap_or(100).clamp(40, 100) as u32;
        Some(GlowSpec {
            colour: col_clean,
            strength,
            size,
        })
    });
    let anim = po
        .get("anim")
        .and_then(Value::as_str)
        .filter(|s| ANIMS.contains(s))
        .unwrap_or("none")
        .to_string();
    let period_ms = po
        .get("period_ms")
        .and_then(Value::as_u64)
        .unwrap_or(2400)
        .clamp(600, 10000) as u32;
    let mut pat = LogoPattern {
        id: po
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("custom")
            .to_string(),
        name,
        squares,
        off,
        glow,
        anim,
        period_ms,
        builtin: false,
    };
    let (dark_bar, accent) = crate::configurator::current_bar_polarity_and_accent();
    crate::configurator::sanitize_logo_tricolor_inversion(&mut pat, dark_bar, accent);
    Ok(pat)
}

/// One OSD line saying what `apply_preset` really did, e.g.
/// `Frame cap 157 FPS (refresh rate - 3) · V-Sync on · Compositor off`.
/// Failed steps are named with a `failed:` mark, skipped ones with `skipped:`,
/// so a click never looks like it worked when a lever did not move.
pub fn apply_summary(res: &Value) -> String {
    if let Some(why) = res.get("refused").and_then(Value::as_str) {
        return if i18n::current_locale() == "en" {
            format!("Not applied: {why}")
        } else {
            format!("{}: {why}", i18n::tr("Failed"))
        };
    }
    let mut done = Vec::new();
    let mut failed = Vec::new();
    let mut skipped = Vec::new();
    for st in res.get("steps").and_then(Value::as_array).into_iter().flatten() {
        let title = st.get("title").and_then(Value::as_str).unwrap_or("");
        let text = st.get("text").and_then(Value::as_str).unwrap_or("");
        let line = if text.is_empty() { title.to_string() } else { format!("{title} {text}") };
        match st.get("ok").and_then(Value::as_bool) {
            Some(true) => done.push(line),
            Some(false) => failed.push(line),
            None => skipped.push(line),
        }
    }
    let mut parts = Vec::new();
    if !done.is_empty() {
        parts.push(done.join(" · "));
    }
    if !failed.is_empty() {
        let prefix = if i18n::current_locale() == "en" {
            "failed".to_string()
        } else {
            i18n::tr("Failed").to_lowercase()
        };
        parts.push(format!("{prefix}: {}", failed.join(", ")));
    }
    if !skipped.is_empty() {
        let prefix = if i18n::current_locale() == "en" {
            "skipped".to_string()
        } else {
            i18n::tr("Skipped").to_lowercase()
        };
        parts.push(format!("{prefix}: {}", skipped.join(", ")));
    }
    if parts.is_empty() {
        i18n::tr("Applied (no changes)").into()
    } else {
        parts.join(" · ")
    }
}

/// Show short on-screen confirmation via `nfua-osd` or `notify-send` (best effort, never in harness).
pub fn show_feedback(ctx: &Ctx, title: &str, line: &str) -> &'static str {
    if in_harness(Some(&ctx.env)) {
        return "none";
    }
    if let Some(osd) = ctx.which("nfua-osd") {
        let argv = vec![
            osd.to_string_lossy().to_string(),
            "text".into(),
            title.into(),
            "--sub".into(),
            line.into(),
            "--icon".into(),
            APP.into(),
        ];
        if let Ok((0, _, _)) = ctx.run(&argv) {
            return "osd";
        }
    }
    if let Some(ns) = ctx.which("notify-send") {
        let argv = vec![
            ns.to_string_lossy().to_string(),
            "-a".into(),
            display_name().into(),
            "-i".into(),
            APP.into(),
            "-t".into(),
            "3000".into(),
            "-h".into(),
            format!("string:x-canonical-private-synchronous:{APP}"),
            title.into(),
            line.into(),
        ];
        if let Ok((0, _, _)) = ctx.run(&argv) {
            return "notification";
        }
    }
    "none"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chaos_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-presets-chaos-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).expect("temp dir");
        d
    }

    #[test]
    fn test_kv_update_never_clobbers_non_utf8_file() {
        let dir = chaos_dir("kv");
        let p = dir.join("MangoHud.conf");
        let junk = b"fps_limit=60\n\xff\xfe user line\n".to_vec();
        fs::write(&p, &junk).expect("write");
        let mut ch = BTreeMap::new();
        ch.insert("fps_limit".to_string(), Some("120".to_string()));
        assert!(kv_update(&p, "env", &ch, None).is_err(), "unreadable file must be refused");
        assert_eq!(fs::read(&p).expect("read"), junk, "user file left untouched");
        assert!(kv_read(&p, "env").is_empty());
        assert!(kv_read(&dir.join("missing.conf"), "env").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_env_line_edge_cases() {
        assert_eq!(parse_env_line("=x"), None);
        assert_eq!(parse_env_line("   "), None);
        assert_eq!(parse_env_line("# A=1"), None);
        assert_eq!(parse_env_line("1A=1"), None);
        assert_eq!(parse_env_line("A B=1"), None);
        assert_eq!(parse_env_line("Ж=1"), None);
        assert_eq!(parse_env_line("A=\""), Some(("A", "\"")));
        assert_eq!(parse_env_line(" fps_limit = '60' "), Some(("fps_limit", "60")));
    }

    #[test]
    fn test_check_presets_dedups_colliding_ids() {
        let mut items = default_presets();
        items[0].id = "a".into();
        items[1].id = "a".into();
        items[2].id = "a-2".into();
        let ok = check_presets(&items).expect("valid");
        let ids: HashSet<&str> = ok.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids.len(), ok.len(), "ids stay unique: {ok:?}");
    }

    #[test]
    fn test_parse_presets_json_rejects_malformed() {
        assert!(parse_presets_json(&[]).is_err());
        let not_obj = vec![json!(1), json!("x"), json!(null)];
        assert!(parse_presets_json(&not_obj).is_err());
        let too_many: Vec<Value> = (0..64).map(|i| json!({"name": format!("p{i}")})).collect();
        assert!(parse_presets_json(&too_many).is_err());
        let long_name = vec![
            json!({"name": "x".repeat(33)}),
            json!({"name": "b"}),
            json!({"name": "c", "restore": true}),
        ];
        assert!(parse_presets_json(&long_name).is_err());
        let bad_icon_file = vec![
            json!({"name": "a", "icon_file": "x\0y"}),
            json!({"name": "b"}),
            json!({"name": "c"}),
        ];
        assert!(parse_presets_json(&bad_icon_file).is_err());
        // Wrong types fall back to defaults instead of panicking.
        let odd_types = vec![
            json!({"name": "a", "colour": 5, "icon": [], "show_text": "yes", "restore": 1}),
            json!({"name": "b", "id": {}}),
            json!({"name": "c"}),
        ];
        let ok = parse_presets_json(&odd_types).expect("wrong field types fall back");
        assert_eq!(ok[0].colour, "#6b6b6b");
        assert_eq!(ok[0].icon, "presets.custom");
    }

    #[test]
    fn test_icon_file_loadable_refuses_odd_files() {
        let dir = chaos_dir("icon");
        let png = dir.join("pic.png");
        fs::write(&png, b"not really a png").expect("write");
        let empty = dir.join("empty.png");
        fs::write(&empty, b"").expect("write");
        assert!(icon_file_loadable(&png));
        assert!(!icon_file_loadable(&empty));
        assert!(!icon_file_loadable(&dir), "directory");
        assert!(!icon_file_loadable(&dir.join("missing.png")));
        assert!(!icon_file_loadable(Path::new("/dev/zero")), "device never decoded");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_validate_logo_patterns_value_garbage() {
        assert!(validate_logo_patterns_value(&json!(null)).is_err());
        assert!(validate_logo_patterns_value(&json!([1, 2])).is_err());
        assert!(validate_logo_patterns_value(&json!({"version": "x"})).is_err());
        let r = validate_logo_patterns_value(&json!({"patterns": [{"id": "../x", "squares": "no"}]}));
        assert!(r.is_err());
    }

    #[test]
    fn test_glow_colour_matches_python() {
        let defs = default_presets();
        assert_eq!(glow_colour(&defs[0]).as_deref(), Some("#ff6978"));
        assert_eq!(glow_colour(&defs[1]).as_deref(), Some("#be80f9"));
        assert_eq!(glow_colour(&defs[2]), None);
    }

    #[test]
    fn test_merge_dxvk_preserves_order_and_updates() {
        let merged = merge_dxvk(
            Some("dxgi.maxFrameRate=120;dxgi.syncInterval=1"),
            &[("dxgi.syncInterval", "0"), ("d3d9.presentInterval", "0")],
        );
        assert_eq!(
            merged,
            "dxgi.maxFrameRate=120;dxgi.syncInterval=0;d3d9.presentInterval=0"
        );
    }

    #[test]
    fn test_short_summary_vrr_off_and_on() {
        let _g = crate::test_locale_guard("en");
        let defs = default_presets();
        assert_eq!(defs[0].settings.power_plan.as_deref(), Some("max-performance"));
        assert_eq!(defs[0].settings.gamemode, None);
        assert_eq!(defs[1].settings.gamemode, None);
        assert_eq!(short_summary(&defs[0], Some(160), false), "No cap · V-Sync off");
        // Always Hz - 3 regardless of VRR state.
        assert_eq!(short_summary(&defs[1], Some(160), false), "157 FPS · V-Sync on");
        assert_eq!(short_summary(&defs[1], Some(144), false), "141 FPS · V-Sync on");
        assert_eq!(short_summary(&defs[1], Some(60), false), "57 FPS · V-Sync on");
        assert_eq!(wheel_subtitle(&defs[1], Some(160), false), "157 FPS · V-Sync On");
        assert_eq!(wheel_subtitle(&defs[1], Some(144), false), "141 FPS · V-Sync On");
        assert_eq!(short_summary(&defs[1], Some(160), true), "157 FPS · V-Sync on");
        assert_eq!(short_summary(&defs[1], Some(144), true), "141 FPS · V-Sync on");
        assert_eq!(short_summary(&defs[1], None, true), "Hz - 3 cap · V-Sync on");
        assert_eq!(short_summary(&defs[2], Some(160), false), "Restore Settings");
    }

    #[test]
    fn test_auto_cap_uses_hz_minus_3_and_single_authoritative_limiter() {
        let _g = crate::test_locale_guard("en");
        // Always Hz - 3 clamped [1, FPS_CAP_MAX], None if refresh unknown (VRR on or off).
        assert_eq!(auto_cap_for_hz(Some(160), false), Some(157));
        assert_eq!(auto_cap_for_hz(Some(144), false), Some(141));
        assert_eq!(auto_cap_for_hz(Some(60), false), Some(57));
        assert_eq!(auto_cap_for_hz(Some(0), false), None);
        assert_eq!(auto_cap_for_hz(None, false), None);
        assert_eq!(auto_cap_for_hz(Some(160), true), Some(157));
        assert_eq!(auto_cap_for_hz(Some(60), true), Some(57));
        assert_eq!(auto_cap_for_hz(Some(2), true), None);
        assert_eq!(auto_cap_for_hz(Some(4), false), None);
        assert_eq!(auto_cap_for_hz(Some(23), false), None);
        assert_eq!(auto_cap_for_hz(Some(24), false), Some(21));
        assert_eq!(auto_cap_for_hz(Some(5000), true), Some(4997));
        assert_eq!(auto_cap_for_hz(Some(1000), false), Some(997));
        assert_eq!(auto_cap_for_hz(Some(250_000), false), Some(FPS_CAP_MAX));
        assert_eq!(auto_cap_for_hz(Some(0), true), None);
        assert_eq!(auto_cap_for_hz(None, true), None);

        // VRR OFF context: cap_value still returns Hz - 3 (157 FPS on 160 Hz).
        let mut env_off = HashMap::new();
        env_off.insert("NFUA_HARNESS".into(), "1".into());
        env_off.insert("NFUA_PRESETS_REFRESH".into(), "160".into());
        env_off.insert("NFUA_PRESETS_VRR".into(), "0".into());
        let mut ctx_off = Ctx::from_env(env_off);
        assert_eq!(cap_value(&FpsCap::Auto, &mut ctx_off), Some(157));
        assert_eq!(
            describe_value("fps_cap", &json!("auto"), &mut ctx_off),
            "157 FPS (refresh rate - 3)"
        );
        assert!(plan_setting("fps_cap", &json!("auto"), &mut ctx_off).available);

        // VRR ON context: cap_value returns Some(157).
        let mut env_on = HashMap::new();
        env_on.insert("NFUA_HARNESS".into(), "1".into());
        env_on.insert("NFUA_PRESETS_REFRESH".into(), "160".into());
        env_on.insert("NFUA_PRESETS_VRR".into(), "1".into());
        let mut ctx = Ctx::from_env(env_on);
        assert_eq!(cap_value(&FpsCap::Auto, &mut ctx), Some(157));
        assert_eq!(
            describe_value("fps_cap", &json!("auto"), &mut ctx),
            "157 FPS (refresh rate - 3)"
        );
        let step = plan_setting("fps_cap", &json!("auto"), &mut ctx);
        assert!(step.available);

        // A preset can switch the compositor off, never on.
        let on = plan_setting("compositor", &json!(true), &mut ctx);
        assert!(!on.available && on.notes == [NO_COMPOSITOR_ON], "{:?}", on.notes);
        assert!(!plan_setting("compositor", &json!(false), &mut ctx).notes.iter().any(|n| n == NO_COMPOSITOR_ON));

        // Single authoritative limiter: NFUA HUD active -> MangoHud & Proton disarmed to 0.
        let nh = file_keys_for_target("fps_cap", &json!(141), "nfuahud", &BTreeMap::new(), FrameLimiter::NfuaHud);
        let mh_off = file_keys_for_target("fps_cap", &json!(141), "mangohud", &BTreeMap::new(), FrameLimiter::NfuaHud);
        let pr_off = file_keys_for_target("fps_cap", &json!(141), "proton", &BTreeMap::new(), FrameLimiter::NfuaHud);
        assert_eq!(nh.get("fps_limit"), Some(&Some("141".to_string())));
        assert_eq!(mh_off.get("fps_limit"), Some(&Some("0".to_string())));
        assert_eq!(pr_off.get("DXVK_FRAME_RATE"), Some(&Some("0".to_string())));
        assert_eq!(pr_off.get("VKD3D_FRAME_RATE"), Some(&Some("0".to_string())));
        let nh_vs_on = file_keys_for_target("vsync", &json!(true), "nfuahud", &BTreeMap::new(), FrameLimiter::NfuaHud);
        let nh_vs_off = file_keys_for_target("vsync", &json!(false), "nfuahud", &BTreeMap::new(), FrameLimiter::NfuaHud);
        assert_eq!(nh_vs_on.get("vsync"), Some(&Some("on".to_string())));
        assert_eq!(nh_vs_off.get("vsync"), Some(&Some("off".to_string())));

        // Fallback: MangoHud active -> Proton gets 0 (no dual-limiter beat stutter).
        let mh = file_keys_for_target("fps_cap", &json!(157), "mangohud", &BTreeMap::new(), FrameLimiter::MangoHud);
        let pr = file_keys_for_target("fps_cap", &json!(157), "proton", &BTreeMap::new(), FrameLimiter::MangoHud);
        assert_eq!(mh.get("fps_limit"), Some(&Some("157".to_string())));
        assert_eq!(pr.get("DXVK_FRAME_RATE"), Some(&Some("0".to_string())));
        assert_eq!(pr.get("VKD3D_FRAME_RATE"), Some(&Some("0".to_string())));
        // Proton authoritative -> MangoHud gets 0, Proton gets 157.
        let mh2 = file_keys_for_target("fps_cap", &json!(157), "mangohud", &BTreeMap::new(), FrameLimiter::Proton);
        let pr2 = file_keys_for_target("fps_cap", &json!(157), "proton", &BTreeMap::new(), FrameLimiter::Proton);
        assert_eq!(mh2.get("fps_limit"), Some(&Some("0".to_string())));
        assert_eq!(pr2.get("DXVK_FRAME_RATE"), Some(&Some("157".to_string())));
        assert_eq!(pr2.get("VKD3D_FRAME_RATE"), Some(&Some("157".to_string())));

        let mut env_unknown = HashMap::new();
        env_unknown.insert("NFUA_HARNESS".into(), "1".into());
        env_unknown.insert("NFUA_PRESETS_REFRESH".into(), "0".into());
        env_unknown.insert("NFUA_PRESETS_VRR".into(), "1".into());
        let mut ctx2 = Ctx::from_env(env_unknown);
        assert_eq!(cap_value(&FpsCap::Auto, &mut ctx2), None);
        assert_eq!(
            describe_value("fps_cap", &json!("auto"), &mut ctx2),
            "Hz - 3 cap (refresh rate not known)"
        );
    }

    #[test]
    fn test_apply_and_restore_syncs_nfuahud_config_and_reloads() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _g = crate::test_locale_guard("en");
        let dir = chaos_dir("nfuahud-sync");
        let bin_dir = dir.join("bin");
        let cfg_home = dir.join("cfg");
        let state_home = dir.join("state");
        let home_dir = dir.join("home");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(cfg_home.join("nfua/hud")).unwrap();
        fs::create_dir_all(&state_home).unwrap();
        fs::create_dir_all(&home_dir).unwrap();

        let hud_conf = cfg_home.join("nfua/hud/config.conf");
        fs::write(
            &hud_conf,
            "# NFUA HUD config\npreset=minimalist\nfps_limit=0\nhud_visible=1\nvsync=off\n",
        )
        .unwrap();

        let reload_log = dir.join("reload.log");
        let fake_ctl = bin_dir.join("nfua-hud-ctl");
        fs::write(
            &fake_ctl,
            format!("#!/bin/sh\necho \"$@\" >> \"{}\"\n", reload_log.display()),
        )
        .unwrap();
        fs::set_permissions(&fake_ctl, fs::Permissions::from_mode(0o755)).unwrap();

        let mut env_map = HashMap::new();
        env_map.insert("NFUA_HARNESS".into(), "1".into());
        env_map.insert("NFUA_PRESETS_FENCE".into(), dir.to_string_lossy().to_string());
        env_map.insert("HOME".into(), home_dir.to_string_lossy().to_string());
        env_map.insert("XDG_CONFIG_HOME".into(), cfg_home.to_string_lossy().to_string());
        env_map.insert("XDG_STATE_HOME".into(), state_home.to_string_lossy().to_string());
        env_map.insert("PATH".into(), bin_dir.to_string_lossy().to_string());
        env_map.insert("NFUA_PRESETS_REFRESH".into(), "144".into());
        env_map.insert("NFUA_PRESETS_VRR".into(), "0".into());

        // Set thread/process env for read_state/write_state paths inside fence.
        let prev_state = std::env::var("XDG_STATE_HOME").ok();
        let prev_cfg = std::env::var("XDG_CONFIG_HOME").ok();
        let prev_home = std::env::var("HOME").ok();
        unsafe {
            std::env::set_var("XDG_STATE_HOME", &state_home);
            std::env::set_var("XDG_CONFIG_HOME", &cfg_home);
            std::env::set_var("HOME", &home_dir);
        }

        let mut ctx = Ctx::from_env(env_map);
        let defs = default_presets();

        // 1. Apply Max smoothness (144 Hz -> 141 FPS, V-Sync On).
        let res = apply_preset(&defs[1], &mut ctx, &defs, false);
        assert_eq!(res["ok"], json!(true), "apply failed: {res}");
        let txt = fs::read_to_string(&hud_conf).unwrap();
        assert!(txt.contains("fps_limit=141\n"), "hud conf:\n{txt}");
        assert!(txt.contains("vsync=on\n"), "hud conf:\n{txt}");
        assert!(txt.contains("preset=minimalist\n"), "other hud keys preserved:\n{txt}");
        assert!(txt.contains("hud_visible=1\n"), "other hud keys preserved:\n{txt}");
        assert!(!cfg_home.join("MangoHud/MangoHud.conf").exists(), "should not create stray MangoHud.conf");
        let log1 = fs::read_to_string(&reload_log).unwrap_or_default();
        assert_eq!(log1.lines().filter(|l| *l == "reload").count(), 1, "reload log: {log1:?}");

        // 2. Apply Max FPS (Uncapped 0, V-Sync Off).
        let res2 = apply_preset(&defs[0], &mut ctx, &defs, false);
        assert_eq!(res2["ok"], json!(true), "max-fps failed: {res2}");
        let txt2 = fs::read_to_string(&hud_conf).unwrap();
        assert!(txt2.contains("fps_limit=0\n"), "hud conf:\n{txt2}");
        assert!(txt2.contains("vsync=off\n"), "hud conf:\n{txt2}");

        // 3. Re-apply Max smoothness, then Restore (3 · Normal) -> restores original 0 & off.
        let _ = apply_preset(&defs[1], &mut ctx, &defs, false);
        let res3 = apply_preset(&defs[2], &mut ctx, &defs, false);
        assert_eq!(res3["ok"], json!(true), "restore failed: {res3}");
        let txt3 = fs::read_to_string(&hud_conf).unwrap();
        assert!(txt3.contains("fps_limit=0\n"), "restored fps_limit:\n{txt3}");
        assert!(txt3.contains("vsync=off\n"), "restored vsync:\n{txt3}");
        assert!(txt3.contains("preset=minimalist\n"), "other keys intact:\n{txt3}");

        unsafe {
            match prev_state {
                Some(v) => std::env::set_var("XDG_STATE_HOME", v),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
            match prev_cfg {
                Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
            match prev_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_restore_snapshot_is_persisted_before_levers_apply() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = chaos_dir("snap-order");
        let bin_dir = dir.join("bin");
        let cfg_home = dir.join("cfg");
        let state_home = dir.join("state");
        let home_dir = dir.join("home");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&cfg_home).unwrap();
        fs::create_dir_all(&state_home).unwrap();
        fs::create_dir_all(&home_dir).unwrap();

        let state_file = state_home.join("nfua/presets/state.json");
        let observed = dir.join("observed_state.json");
        let fake_power = bin_dir.join("nfua-power");
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--plan\" ] && [ -z \"$2\" ]; then\n\
               echo '{{\"active\":\"balanced\",\"offered\":[\"balanced\",\"power-saver\",\"performance\",\"max-performance\"]}}'\n\
               exit 0\n\
             fi\n\
             /bin/cp {:?} {:?}\n\
             exit 0\n",
            state_file, observed
        );
        fs::write(&fake_power, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_power, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Write a pre-existing MangoHud.conf so snapshot.files captures its original fps_limit.
        let mh = cfg_home.join("MangoHud/MangoHud.conf");
        fs::create_dir_all(mh.parent().unwrap()).unwrap();
        fs::write(&mh, "fps_limit=60\n").unwrap();

        let prev_state = env::var_os("XDG_STATE_HOME");
        env::set_var("XDG_STATE_HOME", &state_home);

        let mut env_map = HashMap::new();
        env_map.insert("NFUA_HARNESS".into(), "1".into());
        env_map.insert("NFUA_PRESETS_FENCE".into(), dir.to_string_lossy().into_owned());
        env_map.insert("HOME".into(), home_dir.to_string_lossy().into_owned());
        env_map.insert("XDG_CONFIG_HOME".into(), cfg_home.to_string_lossy().into_owned());
        env_map.insert("XDG_STATE_HOME".into(), state_home.to_string_lossy().into_owned());
        env_map.insert("PATH".into(), format!("{}:/bin:/usr/bin", bin_dir.display()));
        let mut ctx = Ctx::from_env(env_map);

        let defs = default_presets();
        let res = apply_preset(&defs[0], &mut ctx, &defs, false);
        match prev_state {
            Some(v) => env::set_var("XDG_STATE_HOME", v),
            None => env::remove_var("XDG_STATE_HOME"),
        }

        assert_eq!(res["ok"], json!(true), "apply failed: {res}");
        let seen_raw = fs::read_to_string(&observed)
            .expect("nfua-power must see state.json already on disk before running");
        let seen: Value = serde_json::from_str(&seen_raw).unwrap();
        assert_eq!(
            seen["snapshot"]["commands"]["power_plan"],
            json!("balanced"),
            "snapshot.commands must be saved BEFORE set_command runs: {seen}"
        );
        assert_eq!(
            seen["snapshot"]["files"][mh.to_string_lossy().as_ref()]["keys"]["fps_limit"],
            json!("60"),
            "snapshot.files must be saved BEFORE levers run: {seen}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_apply_summary_names_every_step() {
        let _g = crate::test_locale_guard("en");
        let res = json!({"ok": false, "steps": [
            {"title": "Frame cap", "text": "157 FPS (refresh rate - 3)", "ok": true},
            {"title": "V-Sync", "text": "on", "ok": true},
            {"title": "Power plan", "text": "High performance", "ok": false},
            {"title": "Compositor", "text": "off", "ok": null},
        ]});
        assert_eq!(
            apply_summary(&res),
            "Frame cap 157 FPS (refresh rate - 3) · V-Sync on · failed: Power plan High performance · skipped: Compositor off"
        );
        assert_eq!(apply_summary(&json!({"refused": "a game is running"})), "Not applied: a game is running");
        assert_eq!(apply_summary(&json!({"steps": []})), "Applied (no changes)");
    }

    #[test]
    fn test_automation_gate_blocks_agent_env() {
        let mut m = HashMap::new();
        assert!(gate(Some(&m)).is_none());
        m.insert("CLAUDECODE".into(), "1".into());
        assert!(gate(Some(&m)).is_some());
    }

    #[test]
    fn test_check_presets_validation() {
        let defs = default_presets();
        assert!(check_presets(&defs).is_ok());
        assert!(check_presets(&defs[..1]).is_err());
        let mut dup = defs.clone();
        dup[1].name = "max fps".into();
        assert!(check_presets(&dup).is_err());
    }

    #[test]
    fn test_kv_env_and_py_roundtrip() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-kvtest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let env_p = dir.join("MangoHud.conf");
        let mut ch = BTreeMap::new();
        ch.insert("fps_limit".into(), Some("0".into()));
        ch.insert("vsync".into(), Some("1".into()));
        assert!(kv_update(&env_p, "env", &ch, None).unwrap());
        let r = kv_read(&env_p, "env");
        assert_eq!(r.get("fps_limit").map(String::as_str), Some("0"));
        assert_eq!(r.get("vsync").map(String::as_str), Some("1"));

        let py_p = dir.join("user_settings.py");
        fs::write(&py_p, "user_settings = {\n    \"DXVK_FRAME_RATE\": \"60\",\n}\n").unwrap();
        let mut pch = BTreeMap::new();
        pch.insert("DXVK_FRAME_RATE".into(), Some("157".into()));
        pch.insert("VKD3D_FRAME_RATE".into(), Some("157".into()));
        assert!(kv_update(&py_p, "py", &pch, None).unwrap());
        let pr = kv_read(&py_p, "py");
        assert_eq!(pr.get("DXVK_FRAME_RATE").map(String::as_str), Some("157"));
        assert_eq!(pr.get("VKD3D_FRAME_RATE").map(String::as_str), Some("157"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_gpu_info_json_and_harness_guard() {
        let _g = crate::test_locale_guard("en");
        let info = parse_gpu_info_json(
            r#"{"limits":{"current":240.0,"min":100,"max":285.4,"default":285}}"#,
        )
        .expect("parse gpu info");
        assert_eq!(info.limits.current, Some(240));
        assert_eq!(info.limits.min, Some(100));
        assert_eq!(info.limits.max, Some(285));
        assert_eq!(info.limits.default, Some(285));

        // Harness guard prevents touching real system bus.
        let mut env_map = HashMap::new();
        env_map.insert("NFUA_HARNESS".into(), "1".into());
        let ctx = Ctx::from_env(env_map);
        assert!(gpu_conn(&ctx).is_none());

        // Automation gate refuses gpu_set.
        let mut env_agent = HashMap::new();
        env_agent.insert("CLAUDECODE".into(), "1".into());
        let mut ctx2 = Ctx::from_env(env_agent);
        let (ok, msg) = gpu_set(&mut ctx2, 240);
        assert!(!ok);
        assert!(msg.contains("GPU power limit:"));
    }

    #[test]
    fn test_validate_logo_patterns_value() {
        let good = json!({
            "version": 1,
            "patterns": {
                "neon-x": {
                    "name": "Neon X",
                    "squares": ["#00e5ff", "off", "#00e5ff", "off", "accent", "off", "#00e5ff", "off", "#00e5ff"],
                    "off": "hidden",
                    "glow": {"colour": "#00e5ff", "strength": 70, "size": 80},
                    "anim": "pulse",
                    "period_ms": 2000
                }
            },
            "rules": [
                {"program": {"by": "process", "value": "steam"}, "when": "running", "pattern": "neon-x", "enabled": true}
            ]
        });
        assert_eq!(validate_logo_patterns_value(&good), Ok((1, 1)));

        let bad = json!({
            "version": 1,
            "patterns": {
                "builtin:bad": {"name": "Nope", "squares": ["base"]}
            },
            "rules": [
                {"program": {"by": "process", "value": "x"}, "when": "running", "pattern": "missing", "enabled": true}
            ]
        });
        let errs = validate_logo_patterns_value(&bad).unwrap_err();
        assert_eq!(errs.len(), 2);
    }

    #[test]
    fn test_cyrillic_names_match_case_insensitively() {
        let mut items = default_presets();
        items[0].name = "Тиша".into();
        items[0].id = String::new();
        items[1].name = "тиша".into();
        let err = check_presets(&items).unwrap_err();
        assert!(err.contains("two presets are called"), "{err}");

        items[1].name = "Гра".into();
        let ok = check_presets(&items).unwrap();
        let found = find_preset(&ok, "ТИША").expect("upper-case Cyrillic finds the preset");
        assert_eq!(found.name, "Тиша");
        assert!(find_preset(&ok, "гРА").is_some());
    }

    #[test]
    fn test_has_nvidia_respects_rtd3_runtime_status() {
        let dir = std::env::temp_dir().join(format!("nfua-presets-rtd3-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let dev = dir.join("sys/class/drm/card1/device");
        fs::create_dir_all(dev.join("power")).unwrap();
        let drv_target = dir.join("sys/bus/pci/drivers/nvidia");
        fs::create_dir_all(&drv_target).unwrap();
        std::os::unix::fs::symlink(&drv_target, dev.join("driver")).unwrap();
        fs::write(dev.join("power/runtime_status"), "suspended\n").unwrap();

        let mut env_map = HashMap::new();
        env_map.insert("NFUA_GPU_ROOT".into(), dir.to_string_lossy().into_owned());
        let mut ctx = Ctx::from_env(env_map);
        assert!(!ctx.has_nvidia_read(), "suspended dGPU must be skipped");
        assert!(!ctx.has_nvidia(), "has_nvidia must not treat suspended GPU as active");
        assert!(gpu_info(&mut ctx).is_none());

        fs::write(dev.join("power/runtime_status"), "active\n").unwrap();
        ctx.has_nvidia_cache = None;
        ctx.gpu_info_cache = None;
        assert!(ctx.has_nvidia_read());
        assert!(ctx.has_nvidia());
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- polish: state lock, sessions, null-skip, Normal, migration, HUD path, symlinks ----

    /// Serializes tests that point `XDG_STATE_HOME` / `XDG_CONFIG_HOME` / `HOME` at a private
    /// dir (process-wide env), so they never see each other's `state.json`.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct PrivateEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: PathBuf,
        prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl PrivateEnv {
        /// Private XDG dirs under `/var/tmp` (not tmpfs `/tmp`), process env pointed at them.
        fn new(tag: &str) -> Self {
            let g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = PathBuf::from("/var/tmp").join(format!("nfua-presets-polish-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            for sub in ["bin", "cfg", "state", "home"] {
                fs::create_dir_all(dir.join(sub)).expect("private dir");
            }
            let mut prev = Vec::new();
            for (k, sub) in [("XDG_STATE_HOME", "state"), ("XDG_CONFIG_HOME", "cfg"), ("HOME", "home")] {
                prev.push((k, env::var_os(k)));
                env::set_var(k, dir.join(sub));
            }
            Self { _g: g, dir, prev }
        }

        fn ctx(&self, extra: &[(&str, String)]) -> Ctx {
            let mut m = HashMap::new();
            m.insert("NFUA_HARNESS".into(), "1".into());
            m.insert("NFUA_PRESETS_FENCE".into(), self.dir.to_string_lossy().into_owned());
            m.insert("HOME".into(), self.dir.join("home").to_string_lossy().into_owned());
            m.insert("XDG_CONFIG_HOME".into(), self.dir.join("cfg").to_string_lossy().into_owned());
            m.insert("XDG_STATE_HOME".into(), self.dir.join("state").to_string_lossy().into_owned());
            m.insert("PATH".into(), format!("{}:/bin:/usr/bin", self.dir.join("bin").display()));
            m.insert("NFUA_PRESETS_REFRESH".into(), "144".into());
            m.insert("NFUA_PRESETS_VRR".into(), "0".into());
            for (k, v) in extra {
                m.insert((*k).to_string(), v.clone());
            }
            Ctx::from_env(m)
        }

        fn script(&self, name: &str, body: &str) {
            let p = self.dir.join("bin").join(name);
            fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    impl Drop for PrivateEnv {
        fn drop(&mut self) {
            for (k, v) in self.prev.drain(..) {
                match v {
                    Some(v) => env::set_var(k, v),
                    None => env::remove_var(k),
                }
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn test_null_old_value_skips_lever_and_never_applies_it() {
        let pe = PrivateEnv::new("nullskip");
        let log = pe.dir.join("power.log");
        // Offers the plan but cannot say which one is active: the old value reads as null.
        pe.script(
            "nfua-power",
            &format!(
                "echo \"$@\" >> {:?}\nif [ -z \"$2\" ]; then echo '{{\"offered\":[\"balanced\",\"max-performance\"]}}'; fi\nexit 0\n",
                log
            ),
        );
        let mut ctx = pe.ctx(&[]);
        let defs = default_presets();
        let res = apply_preset(&defs[0], &mut ctx, &defs, false);
        let step = res["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["setting"] == "power_plan")
            .cloned()
            .expect("power_plan step");
        assert_eq!(step["ok"], Value::Null, "skipped, not applied: {step}");
        let calls = fs::read_to_string(&log).unwrap_or_default();
        assert!(!calls.contains("max-performance"), "lever must not run: {calls:?}");
        let st = read_state();
        assert!(st["snapshot"]["commands"].get("power_plan").is_none(), "{st:?}");
    }

    fn write_hud(pe: &PrivateEnv, txt: &str) -> PathBuf {
        let hud = pe.dir.join("cfg/nfua/hud/config.conf");
        fs::create_dir_all(hud.parent().unwrap()).unwrap();
        fs::write(&hud, txt).unwrap();
        hud
    }

    #[test]
    fn test_normal_without_snapshot_keeps_users_own_hud_cap() {
        let pe = PrivateEnv::new("normal-nosnap");
        let hud = write_hud(&pe, "fps_limit=90\nvsync=on\n");
        let mut ctx = pe.ctx(&[]);
        let defs = default_presets();
        let res = apply_preset(&defs[2], &mut ctx, &defs, false);
        assert_eq!(fs::read_to_string(&hud).unwrap(), "fps_limit=90\nvsync=on\n", "{res}");

        // A non-Normal preset set the cap but its snapshot was lost: only the cap is reset.
        let mut st = Map::new();
        st.insert("active".into(), json!("max-fps"));
        st.insert("active_settings".into(), json!({"fps_cap": 0}));
        write_state(st, None).unwrap();
        let _ = apply_preset(&defs[2], &mut ctx, &defs, false);
        let txt = fs::read_to_string(&hud).unwrap();
        assert!(txt.contains("fps_limit=0\n"), "{txt}");
        assert!(txt.contains("vsync=on\n"), "V-Sync was never set by the preset: {txt}");

        // Normal already active: nothing is touched again.
        fs::write(&hud, "fps_limit=75\nvsync=off\n").unwrap();
        let _ = apply_preset(&defs[2], &mut ctx, &defs, false);
        assert_eq!(fs::read_to_string(&hud).unwrap(), "fps_limit=75\nvsync=off\n");
    }

    #[test]
    fn test_sessions_pruned_on_reboot_or_recycled_pid() {
        let root = PathBuf::from("/var/tmp").join(format!("nfua-presets-polish-proc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("sys/kernel/random")).unwrap();
        fs::write(root.join("sys/kernel/random/boot_id"), "boot-b\n").unwrap();
        fs::create_dir_all(root.join("4242")).unwrap();
        let stat = "4242 (my game (x)) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777000 9 9\n";
        fs::write(root.join("4242/stat"), stat).unwrap();
        let r = root.to_string_lossy().into_owned();
        assert_eq!(proc_start_time(4242, &r), Some(777_000));
        assert_eq!(current_boot_id(&r).as_deref(), Some("boot-b"));

        let mut st = Map::new();
        st.insert(
            "active_sessions".into(),
            json!({
                "ok": {"pid": 4242, "start_time": 777_000, "boot_id": "boot-b"},
                "old-boot": {"pid": 4242, "start_time": 777_000, "boot_id": "boot-a"},
                "recycled": {"pid": 4242, "start_time": 5, "boot_id": "boot-b"},
                "legacy": {"pid": 4242},
                "gone": {"pid": 999_999_999},
            }),
        );
        let (live, changed) = prune_dead_sessions(&st, &r);
        assert!(changed);
        let mut keys: Vec<&str> = live.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["legacy", "ok"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_acquire_session_records_start_time_and_boot_id() {
        let _pe = PrivateEnv::new("acquire");
        let me = std::process::id() as i64;
        let sessions = acquire_session("g1", me, Some("max-fps"), "/proc").expect("acquire");
        let rec = &sessions["g1"];
        assert_eq!(rec["start_time"].as_u64(), proc_start_time(me, "/proc"));
        assert_eq!(rec["boot_id"].as_str().map(String::from), current_boot_id("/proc"));
        assert!(session_alive(rec, "/proc"));
        let left = release_session("g1", "/proc").expect("release");
        assert!(left.is_empty());
    }

    #[test]
    fn test_state_lock_contention_times_out_then_frees() {
        let pe = PrivateEnv::new("lock");
        let held = lock_state(None, Duration::from_secs(1)).expect("first lock");
        assert!(state_lock_busy());
        let t0 = Instant::now();
        let second = flock_with_timeout(&state_lock_path(), Duration::from_millis(150));
        assert!(second.is_err(), "second writer must wait, then give up");
        assert!(t0.elapsed() >= Duration::from_millis(150) && t0.elapsed() < Duration::from_secs(3));
        // An apply while the lock is held is refused cleanly instead of racing.
        let mut ctx = pe.ctx(&[]);
        let defs = default_presets();
        let mut short = defs.clone();
        short.truncate(3);
        drop(held);
        assert!(!state_lock_busy());
        let res = apply_preset(&short[1], &mut ctx, &short, false);
        assert_eq!(res["ok"], json!(true), "{res}");
    }

    #[test]
    fn test_corrupt_state_is_set_aside_and_apply_refused() {
        let pe = PrivateEnv::new("corrupt");
        let sp = state_path();
        fs::create_dir_all(sp.parent().unwrap()).unwrap();
        fs::write(&sp, "{\"snapshot\": {\"commands\": ").unwrap();
        let mut ctx = pe.ctx(&[]);
        let defs = default_presets();
        let res = apply_preset(&defs[0], &mut ctx, &defs, false);
        assert_eq!(res["ok"], json!(false), "{res}");
        assert!(res["refused"].as_str().unwrap().contains("state.json.broken"), "{res}");
        assert!(!sp.exists(), "damaged file moved away");
        assert_eq!(fs::read_to_string(broken_state_path()).unwrap(), "{\"snapshot\": {\"commands\": ");
        // The next apply starts from a clean state.
        let res2 = apply_preset(&defs[1], &mut ctx, &defs, false);
        assert_eq!(res2["ok"], json!(true), "{res2}");
    }

    #[test]
    fn test_legacy_gamemode_cleared_only_on_untouched_builtins() {
        let mut data = Map::new();
        let mut items = default_presets();
        items[0].settings.gamemode = Some(true);
        items[1].settings.gamemode = Some(true);
        items[1].settings.vsync = Some(false); // user changed Max smoothness: keep their Game Mode
        assert!(!migrate_legacy_gamemode(&data, &mut items), "no marker: user's own choice");
        assert_eq!(items[0].settings.gamemode, Some(true));
        data.insert(LEGACY_GAMEMODE_MARKER.into(), json!(true));
        assert!(migrate_legacy_gamemode(&data, &mut items));
        assert_eq!(items[0].settings, default_presets()[0].settings);
        assert_eq!(items[1].settings.gamemode, Some(true));
    }

    #[test]
    fn test_load_presets_clears_legacy_gamemode_from_file() {
        let pe = PrivateEnv::new("legacy-file");
        let cfg = pe.dir.join("cfg/nfua/presets/settings.json");
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        let mut arr: Vec<Value> = default_presets().iter().map(Preset::to_json).collect();
        arr[0]["settings"]["gamemode"] = json!(true);
        arr[1]["settings"]["gamemode"] = json!(true);
        fs::write(&cfg, json!({"presets": arr, LEGACY_GAMEMODE_MARKER: true}).to_string()).unwrap();
        let (items, err) = load_presets();
        assert!(err.is_none(), "{err:?}");
        let mf = items.iter().find(|p| p.id == "max-fps").unwrap();
        let sm = items.iter().find(|p| p.id == "smooth").unwrap();
        assert_eq!(mf.settings.gamemode, None);
        assert_eq!(sm.settings.gamemode, None);
    }

    #[test]
    fn test_nfua_hud_config_env_is_respected() {
        let mut m = HashMap::new();
        m.insert("HOME".to_string(), "/home/x".to_string());
        let ctx = Ctx::from_env(m.clone());
        assert_eq!(ctx.nfuahud_file(), PathBuf::from("/home/x/.config/nfua/hud/config.conf"));
        m.insert("NFUA_HUD_CONFIG".into(), " /srv/hud/custom.conf ".into());
        let ctx = Ctx::from_env(m.clone());
        assert_eq!(ctx.nfuahud_file(), PathBuf::from("/srv/hud/custom.conf"));
        m.insert("NFUA_HUD_CONFIG".into(), "  ".into());
        assert_eq!(Ctx::from_env(m).nfuahud_file(), PathBuf::from("/home/x/.config/nfua/hud/config.conf"));
    }

    #[test]
    fn test_kv_update_keeps_symlinked_config_a_symlink() {
        let dir = PathBuf::from("/var/tmp").join(format!("nfua-presets-polish-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("dotfiles")).unwrap();
        fs::create_dir_all(dir.join("cfg/MangoHud")).unwrap();
        let real = dir.join("dotfiles/MangoHud.conf");
        fs::write(&real, "fps_limit=60\nlegacy_layout=0\n").unwrap();
        let link = dir.join("cfg/MangoHud/MangoHud.conf");
        std::os::unix::fs::symlink("../../dotfiles/MangoHud.conf", &link).unwrap();
        let mut ch = BTreeMap::new();
        ch.insert("fps_limit".to_string(), Some("141".to_string()));
        assert!(kv_update(&link, "env", &ch, None).expect("update"));
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "still a symlink");
        assert_eq!(fs::read_to_string(&real).unwrap(), "fps_limit=141\nlegacy_layout=0\n");
        let leftovers: Vec<_> = fs::read_dir(dir.join("dotfiles")).unwrap().flatten().collect();
        assert_eq!(leftovers.len(), 1, "no temp files left: {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_hud_lock_times_out_instead_of_hanging() {
        let pe = PrivateEnv::new("hudlock");
        let hud = write_hud(&pe, "fps_limit=0\n");
        let lock = hud.parent().unwrap().join(".config.conf.lock");
        let _held = flock_with_timeout(&lock, Duration::from_secs(1)).unwrap();
        let mut keys = BTreeMap::new();
        keys.insert("fps_limit".to_string(), Some("141".to_string()));
        let mut m = HashMap::new();
        m.insert("NFUA_HARNESS".to_string(), "1".to_string());
        m.insert("NFUA_PRESETS_FENCE".to_string(), pe.dir.to_string_lossy().into_owned());
        let t0 = Instant::now();
        assert!(update_target_file(&hud, "env", "nfuahud", &keys, Some(&m)).is_err());
        assert!(t0.elapsed() < HUD_LOCK_TIMEOUT + Duration::from_secs(2));
        assert_eq!(fs::read_to_string(&hud).unwrap(), "fps_limit=0\n");
    }

    #[test]
    fn test_output_with_timeout_kills_hung_helper() {
        let t0 = Instant::now();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 30 & sleep 30"]).stdin(Stdio::null());
        let err = output_with_timeout(&mut cmd, Duration::from_millis(200)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(t0.elapsed() < Duration::from_secs(5), "took {:?}", t0.elapsed());
        let mut ok = Command::new("/bin/echo");
        ok.arg("hi");
        let out = output_with_timeout(&mut ok, Duration::from_secs(5)).unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hi\n");
    }

    #[test]
    fn test_recover_prunes_dead_sessions_without_snapshot() {
        let pe = PrivateEnv::new("recover-prune");
        let mut st = Map::new();
        st.insert("active_sessions".into(), json!({"g": {"pid": 999_999_999}}));
        write_state(st, None).unwrap();
        let mut ctx = pe.ctx(&[]);
        let res = recover(&mut ctx, &default_presets());
        assert_eq!(res["pruned"], json!(true), "{res}");
        let after = read_state();
        assert!(after["active_sessions"].as_object().unwrap().is_empty());
    }

    #[test]
    fn test_validation_errors_are_ukrainian_in_uk() {
        let _g = crate::test_locale_guard("uk");
        let mut items = default_presets();
        items[1].name = items[0].name.clone();
        let e = check_presets(&items).unwrap_err();
        assert_eq!(e, "два набори мають назву «Max FPS»");
        let e = check_presets(&items[..1]).unwrap_err();
        assert_eq!(e, "від 2 до 6 наборів");
    }
}
