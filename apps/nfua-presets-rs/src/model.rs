//! 1:1 backend model for `nfua-presets-rs`:
//! - Presets store (`~/.config/nfua/presets/settings.json`) & state (`~/.local/state/nfua/presets/state.json`)
//! - `CLAUDE*` / automation dry-run safety gate & test-harness path/command fence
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
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};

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

pub fn icon_title(slot: &str) -> &'static str {
    match slot {
        "presets.maxfps" => "Speed",
        "presets.smooth" => "Gauge",
        "presets.normal" => "Back",
        "presets.beauty" => "Sparkle",
        _ => "Flash",
    }
}

pub fn setting_title(key: &str) -> &'static str {
    match key {
        "compositor" => "Compositor",
        "gamemode" => "Game Mode",
        "gamemode_cpu" => "Game Mode CPUs",
        "fps_cap" => "Frame cap",
        "vsync" => "V-Sync",
        "gpu_watts" => "GPU power limit",
        "power_plan" => "Power plan",
        _ => "Setting",
    }
}

pub fn plan_title(plan: &str) -> &str {
    match plan {
        "balanced" => "Balanced",
        "power-saver" => "Power saver",
        "performance" => "High performance",
        other => other,
    }
}

pub fn cpu_title(mode: &str) -> &str {
    match mode {
        "auto" => "automatic split",
        "manual" => "your CPU map",
        "off" => "no split",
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
    env_map.iter().any(|(k, v)| {
        !v.is_empty() && (k.starts_with("CLAUDE") || k.starts_with("ANTIGRAVITY_"))
    })
}

pub fn in_automation() -> bool {
    paths::in_automation()
        || env::vars().any(|(k, v)| {
            !v.is_empty() && (k.starts_with("CLAUDE") || k.starts_with("ANTIGRAVITY_"))
        })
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
    let nl = (l + (1.0 - l) * 0.25).max(0.68).min(1.0);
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
    Fixed(u32), // 0 = no cap, 1..=1000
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
            if (0..=1000).contains(&n) {
                return Ok(Some(Self::Fixed(n as u32)));
            }
        }
        Err("fps_cap: 0 (no cap), 1 to 1000, \"auto\" or null".into())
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
                power_plan: Some("performance".into()),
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

pub fn check_presets(items: &[Preset]) -> Result<Vec<Preset>, String> {
    if items.len() < MIN_PRESETS || items.len() > MAX_PRESETS {
        return Err(format!("between {MIN_PRESETS} and {MAX_PRESETS} presets"));
    }
    let mut out = Vec::with_capacity(items.len());
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for (i, p) in items.iter().enumerate() {
        let name = p.name.trim().to_string();
        if name.is_empty() || name.chars().count() > 32 {
            return Err(format!("preset {}: a name of 1 to 32 characters", i + 1));
        }
        let low = name.to_lowercase();
        if !names.insert(low) {
            return Err(format!("two presets are called {name}"));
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
                    return Err(format!("preset {name}: icon_file must be a path or null"));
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
        return Err(format!("between {MIN_PRESETS} and {MAX_PRESETS} presets"));
    }
    let mut raw = Vec::with_capacity(arr.len());
    for (i, v) in arr.iter().enumerate() {
        let Some(obj) = v.as_object() else {
            return Err(format!("preset {} is not an object", i + 1));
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

    // Legacy decoupling migration: if gamemode_decoupled is not set and built-ins have legacy gamemode=true
    if err.is_none() && !data.get("gamemode_decoupled").and_then(Value::as_bool).unwrap_or(false) {
        let defs = default_presets();
        for p in &mut out {
            if !p.restore && (p.id == "max-fps" || p.id == "smooth") {
                if let Some(d) = defs.iter().find(|x| x.id == p.id) {
                    let mut legacy = d.settings.clone();
                    legacy.gamemode = Some(true);
                    if p.settings == legacy {
                        p.settings.gamemode = None;
                    }
                }
            }
        }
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
    data.insert("gamemode_decoupled".into(), Value::Bool(true));
    for pr in &clean {
        for &(k, pid) in COLOUR_KEYS {
            if pr.id == pid {
                data.insert(k.into(), Value::String(pr.colour.clone()));
            }
        }
    }
    config::merge_write(&p, &data, &[], true).map_err(|e| e.to_string())?;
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

pub fn read_state() -> Map<String, Value> {
    config::read(&state_path())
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

fn pid_alive(pid: i64, proc_root: &str) -> bool {
    if pid <= 0 {
        return false;
    }
    Path::new(proc_root).join(pid.to_string()).is_dir()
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
    let mut changed = false;
    let keys: Vec<String> = sessions.keys().cloned().collect();
    for sid in keys {
        let pid = sessions
            .get(&sid)
            .and_then(Value::as_object)
            .and_then(|o| o.get("pid"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if pid <= 0 || (!proc_root.is_empty() && !pid_alive(pid, proc_root)) {
            sessions.remove(&sid);
            changed = true;
        }
    }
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
    let mut st = read_state();
    let (mut sessions, _) = prune_dead_sessions(&st, proc_root);
    if proc_root.is_empty() || pid_alive(pid, proc_root) {
        sessions.insert(
            sid.to_string(),
            json!({"pid": pid, "preset": preset_id, "at": now_unix_f64()}),
        );
    }
    st.insert("active_sessions".into(), Value::Object(sessions.clone()));
    write_state(st, None)?;
    Ok(sessions)
}

pub fn release_session(session_id: &str, proc_root: &str) -> Result<Map<String, Value>, String> {
    let sid = session_id.trim();
    let mut st = read_state();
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

fn kv_write_atomic(
    path: &Path,
    text: &str,
    env_map: Option<&HashMap<String, String>>,
) -> Result<(), String> {
    check_path(path, env_map)?;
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

    pub fn has_nvidia_read(&self) -> bool {
        if let Some(v) = self.has_nvidia_cache {
            return v;
        }
        let root = self
            .env
            .get("NFUA_GPU_ROOT")
            .or_else(|| self.env.get("NFUA_SYSROOT"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let drm = root.join("sys/class/drm");
        if let Ok(rd) = fs::read_dir(drm) {
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().to_string();
                if !name.starts_with("card") || name.contains('-') {
                    continue;
                }
                let drv = ent.path().join("device/driver");
                if let Ok(target) = fs::read_link(drv) {
                    if target.file_name().and_then(|s| s.to_str()) == Some("nvidia") {
                        return true;
                    }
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

    pub fn run(&self, argv: &[String]) -> Result<(i32, String, String), String> {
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
            if k == "NFUA_AUTOMATION"
                || k.starts_with("CLAUDE")
                || k.starts_with("ANTIGRAVITY_")
            {
                continue;
            }
            cmd.env(k, v);
        }
        match cmd.output() {
            Ok(out) => Ok((
                out.status.code().unwrap_or(1),
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            )),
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
            if let Ok(out) = Command::new("xrandr")
                .arg("--current")
                .env("DISPLAY", self.env.get("DISPLAY").cloned().unwrap_or_default())
                .stdin(Stdio::null())
                .output()
            {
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

    pub fn has_nvidia(&mut self) -> bool {
        if let Some(v) = self.has_nvidia_cache {
            return v;
        }
        let root = self
            .env
            .get("NFUA_GPU_ROOT")
            .or_else(|| self.env.get("NFUA_SYSROOT"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let drm = root.join("sys/class/drm");
        let mut found = false;
        if let Ok(rd) = fs::read_dir(drm) {
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().to_string();
                if !name.starts_with("card") || name.contains('-') {
                    continue;
                }
                let drv = ent.path().join("device/driver");
                if let Ok(target) = fs::read_link(drv) {
                    if target.file_name().and_then(|s| s.to_str()) == Some("nvidia") {
                        found = true;
                        break;
                    }
                }
            }
        }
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

pub fn auto_cap_for_hz(hz: Option<u32>, vrr: bool) -> Option<u32> {
    if !vrr {
        return Some(0);
    }
    let h = hz?;
    if h == 0 {
        return None;
    }
    Some(h.saturating_sub(3).clamp(1, 1000))
}

pub fn cap_value(cap: &FpsCap, ctx: &mut Ctx) -> Option<u32> {
    match cap {
        FpsCap::Auto => {
            let vrr = ctx.vrr_active();
            if !vrr {
                return Some(0);
            }
            let hz = ctx.refresh();
            auto_cap_for_hz(hz, true)
        }
        FpsCap::Fixed(n) => Some(*n),
    }
}

pub fn short_when(texts: &[String]) -> String {
    let mut out = Vec::new();
    for w in texts {
        let mapped = match w.as_str() {
            WHEN_NOW => "now",
            WHEN_GM_ON => "when Game Mode turns on",
            "games started from now on (Proton)" => "Proton games: next start",
            WHEN_LIVE_MH => "MangoHud: live",
            "games started from now on (MangoHud)" => "MangoHud: next start",
            "games started from now on (launch wrapper)" => "OpenGL games: per-game wrapper",
            _ => w.as_str(),
        };
        out.push(mapped.to_string());
    }
    out.join(" · ")
}

/// Exact Python `wheel.short(preset, hz, vrr)`.
pub fn short_summary(preset: &Preset, hz: Option<u32>, vrr: bool) -> String {
    if preset.restore {
        return "Restore Settings".into();
    }
    let mut bits: Vec<String> = Vec::new();
    if let Some(ref cap) = preset.settings.fps_cap {
        match cap {
            FpsCap::Auto => {
                let c = if vrr {
                    hz.and_then(|h| auto_cap_for_hz(Some(h), true))
                } else {
                    Some(0)
                };
                match c {
                    Some(0) => bits.push("No cap".into()),
                    Some(n) => bits.push(format!("{n} FPS")),
                    None => bits.push(if vrr { "cap: refresh - 3" } else { "No cap" }.into()),
                }
            }
            FpsCap::Fixed(0) => bits.push("No cap".into()),
            FpsCap::Fixed(n) => bits.push(format!("{n} FPS")),
        }
    }
    if let Some(vs) = preset.settings.vsync {
        bits.push(if vs { "V-Sync on" } else { "V-Sync off" }.into());
    }
    if preset.settings.compositor == Some(true) {
        bits.insert(0, "compositor on".into());
    }
    if bits.is_empty() {
        if let Some(gm) = preset.settings.gamemode {
            bits.push(if gm { "Game Mode on" } else { "Game Mode off" }.into());
        }
    }
    if bits.is_empty() {
        "no changes".into()
    } else {
        bits.join(" · ")
    }
}

pub fn describe_value(setting: &str, value: &Value, ctx: &mut Ctx) -> String {
    if value.is_null() {
        return "left as is".into();
    }
    match setting {
        "gamemode" | "compositor" | "vsync" => {
            if value.as_bool() == Some(true) {
                "on".into()
            } else {
                "off".into()
            }
        }
        "gamemode_cpu" => cpu_title(value.as_str().unwrap_or("")).to_string(),
        "fps_cap" => {
            if value.as_str() == Some("auto") {
                if !ctx.vrr_active() {
                    return "no cap (VRR off)".into();
                }
                if let Some(n) = cap_value(&FpsCap::Auto, ctx) {
                    format!("refresh rate - 3 ({n})")
                } else {
                    "refresh rate - 3".into()
                }
            } else {
                let n = value.as_i64().unwrap_or(0);
                if n == 0 {
                    "no cap".into()
                } else {
                    format!("{n} FPS")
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

pub fn compositor_now(ctx: &Ctx) -> Option<bool> {
    if ctx.nfua_wm() {
        return Some(false);
    }
    let cmd = ctx.which("xfconf-query")?;
    let (rc, out, _) = ctx
        .run(&[
            cmd.to_string_lossy().to_string(),
            "-c".into(),
            "xfwm4".into(),
            "-p".into(),
            "/general/use_compositing".into(),
        ])
        .ok()?;
    if rc != 0 {
        return Some(true);
    }
    match out.trim() {
        "false" => Some(false),
        "true" => Some(true),
        _ => Some(true),
    }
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
            if let Some(pid) = s.get("pid").and_then(Value::as_i64) {
                if pid_alive(pid, proc_root) {
                    return true;
                }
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
        return (false, format!("GPU power limit: {why}"));
    }
    if !ctx.has_nvidia() {
        return (false, format!("GPU power limit: {NOT_GPU}"));
    }
    let Some(info) = gpu_info(ctx) else {
        return (false, format!("GPU power limit: {NOT_YET}"));
    };
    if let (Some(lo), Some(hi)) = (info.limits.min, info.limits.max) {
        if watts < lo || watts > hi {
            return (
                false,
                format!("GPU power limit: outside the card's range {lo} to {hi} W"),
            );
        }
    }
    let Some(conn) = gpu_conn(ctx) else {
        return (false, format!("GPU power limit: {NOT_YET}"));
    };
    let proxy = match zbus::blocking::Proxy::new(&conn, GPU_BUS_NAME, GPU_OBJ_PATH, GPU_BUS_NAME) {
        Ok(p) => p,
        Err(e) => return (false, format!("GPU power limit: {e}")),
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
                    Some(p) => format!("GPU power limit {applied} W (was {p} W)"),
                    None => format!("GPU power limit {applied} W"),
                };
                (true, detail)
            } else {
                (true, format!("GPU power limit {watts} W"))
            }
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("Dismissed") {
                (false, "GPU power limit: the password prompt was closed".into())
            } else {
                let tail = msg.rsplit(':').next().unwrap_or(&msg).trim();
                let short: String = tail.chars().take(200).collect();
                (false, format!("GPU power limit: {short}"))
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
            step.notes.push(NO_COMPOSITOR.into());
        }
        "compositor" => {
            if ctx.which("xfconf-query").is_none() {
                step.available = false;
                step.notes.push("xfconf-query is not installed".into());
            } else {
                step.when.push(WHEN_NOW.into());
                if value.as_bool() == Some(true) {
                    step.notes.push("costs frames in games".into());
                }
            }
        }
        "gamemode" => {
            if ctx.which("nfua-gamemode").is_none() {
                step.available = false;
                step.notes.push("Game Mode is not installed".into());
            } else {
                step.when.push(WHEN_NOW.into());
            }
        }
        "gamemode_cpu" => {
            if ctx.which("nfua-gamemode").is_none() {
                step.available = false;
                step.notes.push("Game Mode is not installed".into());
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
                            .push("the refresh rate is not known: left as is".into());
                        return step;
                    }
                }
            }
            let targets = ctx.file_targets();
            let has_proton = targets.iter().any(|(_, _, k)| *k == "proton");
            if has_proton {
                step.when.push(format!("{WHEN_GAMES} (Proton)"));
            } else {
                step.notes
                    .push("no Proton user_settings.py found: Proton games keep their cap".into());
            }
            if setting == "fps_cap" {
                step.when.push(WHEN_LIVE_MH.into());
                if value.as_str() == Some("auto") && !ctx.vrr_active() {
                    step.notes.push(
                        "refresh - 3 applies only when variable refresh rate (VRR) is active; left uncapped on fixed refresh"
                            .into(),
                    );
                }
            } else {
                step.when.push(format!("{WHEN_GAMES} (MangoHud)"));
                step.when.push(format!("{WHEN_GAMES} (launch wrapper)"));
            }
        }
        "gpu_watts" => {
            if !ctx.has_nvidia() {
                step.available = false;
                step.notes.push(format!(
                    "{NOT_GPU} (the power limit needs an NVIDIA card on NVIDIA's driver)"
                ));
            } else if let Some(info) = gpu_info(ctx) {
                let want = value.as_u64().map(|v| v as u32).unwrap_or(0);
                if let (Some(lo), Some(hi)) = (info.limits.min, info.limits.max) {
                    if want < lo || want > hi {
                        step.available = false;
                        step.notes
                            .push(format!("outside the card's range {lo} to {hi} W"));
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
                step.notes.push(format!(
                    "{NOT_YET} (the Settings app's GPU helper is not installed)"
                ));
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
                    step.notes.push("not offered on this PC".into());
                } else {
                    step.when.push(WHEN_NOW.into());
                }
            } else {
                step.available = false;
                step.notes.push("Power Options is not installed".into());
            }
        }
        _ => {}
    }
    step
}

pub fn plan_preset(preset: &Preset, ctx: &mut Ctx, state: &Map<String, Value>) -> Value {
    let mut steps = Vec::new();
    let mut refused: Option<String> = None;
    let snap = state.get("snapshot").and_then(Value::as_object);
    if preset.restore {
        if snap.is_some() && game_running(ctx, state) {
            refused = Some(REFUSED_RESTORE_GAME.into());
        }
        if let Some(sn) = snap {
            if let Some(files) = sn.get("files").and_then(Value::as_object) {
                if !files.is_empty() {
                    let mut fnames: Vec<&str> = files.keys().map(String::as_str).collect();
                    fnames.sort_unstable();
                    steps.push(json!({
                        "setting": "files",
                        "title": "Frame cap / V-Sync files",
                        "text": "back to the saved values",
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
                "title": "Nothing to put back",
                "text": "no preset has changed anything yet",
                "when": [],
                "available": true,
                "notes": []
            }));
        }
    } else {
        if preset.settings.compositor == Some(true) && game_running(ctx, state) {
            refused = Some(REFUSED_GAME.into());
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

pub fn file_keys(
    setting: &str,
    value: &Value,
    kind: &str,
    current: &BTreeMap<String, String>,
) -> BTreeMap<String, Option<String>> {
    let mut out = BTreeMap::new();
    if setting == "fps_cap" {
        let n = value.as_i64().unwrap_or(0).to_string();
        if kind == "mangohud" {
            out.insert("fps_limit".into(), Some(n));
        } else if kind == "envd" {
            for &k in ENVD_RETIRE {
                if current.contains_key(k) {
                    out.insert(k.into(), None);
                }
            }
        } else {
            out.insert("DXVK_FRAME_RATE".into(), Some(n.clone()));
            out.insert("VKD3D_FRAME_RATE".into(), Some(n));
        }
    } else if setting == "vsync" {
        let on = if value.as_bool() == Some(true) { "1" } else { "0" };
        if kind == "mangohud" {
            out.insert(
                "vsync".into(),
                Some(if value.as_bool() == Some(true) { "3" } else { "1" }.into()),
            );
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
    let mut changed = Vec::new();
    for (p, form, kind) in targets {
        let cur = kv_read(&p, form);
        let keys = file_keys("fps_cap", &json!(cap), kind, &cur);
        if !keys.is_empty() && kv_update(&p, form, &keys, Some(&ctx.env)).unwrap_or(false) {
            changed.push(p.to_string_lossy().to_string());
        }
    }
    json!({"ok": true, "synced": true, "hz": hz, "vrr": vrr, "fps_cap": cap, "files": changed})
}

fn set_command(setting: &str, value: &Value, ctx: &mut Ctx) -> (bool, String) {
    match setting {
        "compositor" if ctx.nfua_wm() => (value.as_bool() != Some(true), NO_COMPOSITOR.into()),
        "compositor" => {
            let on = value.as_bool().unwrap_or(false);
            let Some(cmd) = ctx.which("xfconf-query") else {
                return (false, "xfconf-query is not installed".into());
            };
            let argv = vec![
                cmd.to_string_lossy().to_string(),
                "-c".into(),
                "xfwm4".into(),
                "-p".into(),
                "/general/use_compositing".into(),
                "-n".into(),
                "-t".into(),
                "bool".into(),
                "-s".into(),
                if on { "true" } else { "false" }.into(),
            ];
            match ctx.run(&argv) {
                Ok((rc, out, err)) => {
                    let msg = if !err.trim().is_empty() {
                        err.trim().to_string()
                    } else if !out.trim().is_empty() {
                        out.trim().to_string()
                    } else {
                        format!("compositor {}", if on { "on" } else { "off" })
                    };
                    (rc == 0, msg)
                }
                Err(e) => (false, e),
            }
        }
        "gamemode" => {
            let on = value.as_bool().unwrap_or(false);
            let Some(cmd) = ctx.which("nfua-gamemode") else {
                return (false, "Game Mode is not installed".into());
            };
            let argv = vec![
                cmd.to_string_lossy().to_string(),
                if on { "--on" } else { "--off" }.into(),
            ];
            match ctx.run(&argv) {
                Ok((rc, out, err)) => (
                    rc == 0,
                    if !err.trim().is_empty() {
                        err.trim().to_string()
                    } else if !out.trim().is_empty() {
                        out.trim().to_string()
                    } else {
                        format!("Game Mode {}", if on { "on" } else { "off" })
                    },
                ),
                Err(e) => (false, e),
            }
        }
        "gamemode_cpu" => {
            let mode = value.as_str().unwrap_or("auto");
            let Some(cmd) = ctx.which("nfua-gamemode") else {
                return (false, "Game Mode is not installed".into());
            };
            let argv = vec![
                cmd.to_string_lossy().to_string(),
                "--set".into(),
                format!("cpu_mode={mode}"),
            ];
            match ctx.run(&argv) {
                Ok((rc, out, err)) => (
                    rc == 0,
                    if rc == 0 {
                        format!("Game Mode CPUs: {}", cpu_title(mode))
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
                return (false, "Power Options is not installed".into());
            };
            let argv = vec![
                cmd.to_string_lossy().to_string(),
                "--plan".into(),
                name.into(),
            ];
            match ctx.run(&argv) {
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
                return (false, "gpu_watts: invalid value".into());
            };
            gpu_set(ctx, w)
        }
        _ => (false, format!("{setting}: not available")),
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
    let mut state = read_state();
    if preset.restore && !force && state.get("snapshot").is_some_and(|v| !v.is_null()) && game_running(ctx, &state) {
        return json!({
            "preset": preset.name, "id": preset.id, "restore": preset.restore,
            "at": at, "steps": [], "ok": false, "refused": REFUSED_RESTORE_GAME
        });
    }
    if !preset.restore && preset.settings.compositor == Some(true) && !force && game_running(ctx, &state) {
        return json!({
            "preset": preset.name, "id": preset.id, "restore": preset.restore,
            "at": at, "steps": [], "ok": false, "refused": REFUSED_GAME
        });
    }
    if let Err(e) = write_state(state.clone(), Some(&ctx.env)) {
        return json!({
            "preset": preset.name, "id": preset.id, "restore": preset.restore,
            "at": at, "steps": [], "ok": false, "refused": e
        });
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
                    match kv_update(p, form, &keys, Some(&ctx.env)) {
                        Ok(did) => {
                            if did {
                                changed += 1;
                            }
                            if !existed && kv_only_header_left(p) {
                                let _ = fs::remove_file(p);
                            }
                            files_map.remove(&path_str);
                        }
                        Err(e) => errors.push(e),
                    }
                }
                let ok = errors.is_empty();
                if !ok {
                    all_ok = false;
                }
                steps.push(json!({
                    "setting": "files",
                    "title": "Frame cap / V-Sync",
                    "text": "put back",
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
                    steps.push(json!({
                        "setting": k, "title": setting_title(k), "text": format!("back to {desc}"),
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
            steps.push(json!({
                "setting": Value::Null,
                "title": "Nothing to put back",
                "ok": Value::Null,
                "detail": "no preset has changed anything yet",
                "when": []
            }));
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
        for (k, v) in &pairs {
            let p = plan_setting(k, v, ctx);
            if !p.available {
                steps.push(json!({
                    "setting": k, "title": p.title, "text": p.text, "ok": Value::Null,
                    "detail": if p.notes.is_empty() { "not available".into() } else { p.notes.join("; ") },
                    "when": []
                }));
                continue;
            }
            if *k == "fps_cap" || *k == "vsync" {
                let val_for_file = if *k == "fps_cap" {
                    let cap = FpsCap::from_json(v).ok().flatten().unwrap_or(FpsCap::Fixed(0));
                    json!(cap_value(&cap, ctx).unwrap_or(0))
                } else {
                    v.clone()
                };
                let mut changed_files = Vec::new();
                let mut files_snap = snap
                    .get("files")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut err_str: Option<String> = None;
                for (path, form, kind) in ctx.file_targets() {
                    if form == "py" && !path.is_file() {
                        continue;
                    }
                    let cur = kv_read(&path, form);
                    let keys = file_keys(k, &val_for_file, kind, &cur);
                    let p_str = path.to_string_lossy().to_string();
                    let entry = files_snap.entry(p_str.clone()).or_insert_with(|| {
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
                    match kv_update(&path, form, &keys, Some(&ctx.env)) {
                        Ok(true) => changed_files.push(p_str),
                        Ok(false) => {}
                        Err(e) => {
                            err_str = Some(e);
                            break;
                        }
                    }
                }
                snap.insert("files".into(), Value::Object(files_snap));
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
                let mut cmds_snap = snap
                    .get("commands")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if !cmds_snap.contains_key(*k) {
                    let old = lever_now(k, ctx);
                    if !old.is_null() {
                        cmds_snap.insert((*k).to_string(), old);
                    }
                }
                snap.insert("commands".into(), Value::Object(cmds_snap));
                let (ok, detail) = set_command(k, v, ctx);
                if !ok {
                    all_ok = false;
                }
                steps.push(json!({
                    "setting": k, "title": p.title, "text": p.text, "when": p.when,
                    "ok": ok, "detail": detail
                }));
            }
        }
        state.insert("snapshot".into(), Value::Object(snap));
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
                logo_res.push(json!({"state": st_name, "word": word, "ok": false, "detail": "the taskbar is not installed"}));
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
    let mut state = read_state();
    let proc_root = ctx
        .env
        .get("NFUA_PRESETS_PROC")
        .map(String::as_str)
        .unwrap_or("/proc");
    let (sessions, pruned) = prune_dead_sessions(&state, proc_root);
    if pruned {
        state.insert("active_sessions".into(), Value::Object(sessions));
        let _ = write_state(state.clone(), Some(&ctx.env));
    }
    if state.get("snapshot").is_none_or(|v| v.is_null()) {
        return json!({"ok": true, "recovered": false, "reason": "no pending snapshot"});
    }
    if game_running(ctx, &state) {
        return json!({"ok": true, "recovered": false, "reason": "game still running"});
    }
    let Some(norm) = presets.iter().find(|p| p.restore) else {
        return json!({"ok": false, "recovered": false, "reason": "no restore preset"});
    };
    let mut res = apply_preset(norm, ctx, presets, false);
    let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(false);
    res["recovered"] = json!(ok);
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
    let builtins = builtin_patterns();
    let p = logo_patterns_path();
    let Ok(txt) = fs::read_to_string(&p) else {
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
            custom.push(LogoPattern {
                id: pid.clone(),
                name,
                squares,
                off,
                glow,
                anim,
                period_ms,
                builtin: false,
            });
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
    let p = logo_patterns_path();
    check_path(&p, None)?;
    let mut pats_map = Map::new();
    for pat in &data.patterns {
        let name = pat.name.trim();
        if name.is_empty() || name.chars().count() > 60 {
            return Err(format!("pattern {}: a name of 1 to 60 characters", pat.id));
        }
        pats_map.insert(pat.id.clone(), pat.to_json());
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
    config::atomic_write_json(&p, &obj).map_err(|e| e.to_string())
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
        return (false, "the taskbar is not installed".into());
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
    Ok(LogoPattern {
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
    })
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
            DISPLAY_NAME.into(),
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
        let defs = default_presets();
        assert_eq!(short_summary(&defs[0], Some(160), false), "No cap · V-Sync off");
        assert_eq!(short_summary(&defs[1], Some(160), false), "No cap · V-Sync on");
        assert_eq!(short_summary(&defs[1], Some(160), true), "157 FPS · V-Sync on");
        assert_eq!(short_summary(&defs[2], Some(160), false), "Restore Settings");
    }

    #[test]
    fn test_automation_gate_blocks_claude_env() {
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
        let mut env_claude = HashMap::new();
        env_claude.insert("CLAUDECODE".into(), "1".into());
        let mut ctx2 = Ctx::from_env(env_claude);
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
}
