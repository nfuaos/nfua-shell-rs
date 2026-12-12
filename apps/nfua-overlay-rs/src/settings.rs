//! Settings, key specs, bench-settings, mic-muted state, and MangoHud.conf sync
//! matching `nfua_overlay/settings.py` and `nfua_overlay/stats.py`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};

use crate::replay::{self, ReplayConfig};

pub const APP: &str = "nfua-overlay";
pub const SHORT: &str = "overlay";
pub const DISPLAY_NAME: &str = "NFUA Overlay";
pub const VERSION: &str = "0.1.0";

pub const HOTKEY_ACTIONS: &[&str] = &[
    "panel",
    "save_replay",
    "replay",
    "record",
    "mic",
    "screenshot",
    "open_last",
    "fps",
    "hud_reset",
    "bench",
];

pub fn hotkey_default(action: &str) -> &'static str {
    match action {
        "panel" => "Alt+Shift+Z",
        "save_replay" => "Alt+F10",
        "replay" => "Alt+Shift+F10",
        "record" => "Alt+F9",
        "mic" => "Alt+F8",
        "fps" => "Alt+R",
        "bench" => "Alt+Shift+F2",
        "open_last" => "Alt+F7",
        "screenshot" => "Alt+F1",
        "hud_reset" => "Alt+Shift+R",
        _ => "",
    }
}

/// Readable row title for a hotkey action (the raw names are config keys, not UI text).
pub fn hotkey_title(action: &str) -> &'static str {
    let en = match action {
        "panel" => "Overlay panel",
        "save_replay" => "Save replay",
        "replay" => "Instant replay",
        "record" => "Record",
        "mic" => "Microphone",
        "screenshot" => "Screenshot",
        "open_last" => "Open last clip",
        "fps" => "Performance HUD",
        "hud_reset" => "Reset HUD stats",
        "bench" => "Benchmark",
        _ => "",
    };
    if en.is_empty() { "" } else { i18n::tr(en) }
}

/// The other action already bound to `combo` (case-insensitive), if any.
pub fn hotkey_conflict(cfg: &OverlaySettings, action: &str, combo: &str) -> Option<&'static str> {
    let combo = combo.trim();
    if combo.is_empty() {
        return None;
    }
    HOTKEY_ACTIONS
        .iter()
        .copied()
        .filter(|&a| a != action)
        .find(|&a| cfg.key_for(a).trim().eq_ignore_ascii_case(combo))
}

pub fn hotkey_help(action: &str) -> &'static str {
    let en = match action {
        "panel" => "open / close the overlay panel",
        "save_replay" => "save the instant replay",
        "replay" => "instant replay on / off",
        "record" => "start / stop recording",
        "mic" => "microphone on / off",
        "screenshot" => "screenshot of the whole screen (Snip), into the clips folder",
        "open_last" => "open the last saved clip",
        "fps" => "Performance overlay on / off (in the game)",
        "hud_reset" => "start the average and the 1 % / 0.1 % lows again (in the game)",
        "bench" => "start / stop a benchmark run",
        _ => "",
    };
    if en.is_empty() { "" } else { i18n::tr(en) }
}

pub fn config_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("nfua").join(SHORT)
}

pub fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn bench_settings_path() -> PathBuf {
    config_dir().join("bench-settings.json")
}

pub fn state_dir() -> PathBuf {
    paths::xdg_base(XdgKind::State).join("nfua").join(SHORT)
}

pub fn runtime_dir() -> PathBuf {
    paths::runtime_dir().join("nfua").join(SHORT)
}

pub fn panel_flag_path() -> PathBuf {
    runtime_dir().join("panel.open")
}

pub fn splash_flag_path() -> PathBuf {
    runtime_dir().join("splash.open")
}

pub fn state_json_path() -> PathBuf {
    runtime_dir().join("state.json")
}

pub fn bench_state_path() -> PathBuf {
    runtime_dir().join("bench.json")
}

static KEY_HELPER_IN_PROCESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn key_helper_flag_path() -> PathBuf {
    runtime_dir().join("key_helper.active")
}

pub fn set_key_helper_active(active: bool) {
    KEY_HELPER_IN_PROCESS.store(active, std::sync::atomic::Ordering::SeqCst);
    let p = key_helper_flag_path();
    if active {
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(p, std::process::id().to_string());
    } else {
        let _ = fs::remove_file(p);
    }
}

pub fn key_helper_active() -> bool {
    if KEY_HELPER_IN_PROCESS.load(std::sync::atomic::Ordering::SeqCst) {
        return true;
    }
    let Ok(raw) = fs::read_to_string(key_helper_flag_path()) else {
        return false;
    };
    let pid = raw.trim();
    !pid.is_empty()
        && pid.chars().all(|c| c.is_ascii_digit())
        && Path::new("/proc").join(pid).exists()
}

pub fn mango_conf_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("MangoHud")
        .join("MangoHud.conf")
}

pub fn clips_root(cfg: &OverlaySettings) -> PathBuf {
    if !cfg.folder.trim().is_empty() {
        if let Some(rest) = cfg.folder.strip_prefix("~/") {
            if let Ok(home) = env::var("HOME") {
                return PathBuf::from(home).join(rest);
            }
        }
        return PathBuf::from(&cfg.folder);
    }
    let home = env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home).join("Videos")
}

pub fn bench_root() -> PathBuf {
    if let Ok(p) = env::var("NFUA_OVERLAY_BENCH") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let home = env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home).join("Documents").join("Benchmarks")
}

/// Complete key table matching `nfua_overlay/settings.py::KEYS`.
pub fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "backend",
        KeySpec::word(
            "auto",
            &["auto", "gsr", "ffmpeg"],
            "capture program: auto = gpu-screen-recorder when installed, else ffmpeg",
        ),
    );
    t.insert(
        "replay_seconds",
        KeySpec::int(
            replay::DEFAULT_SECONDS,
            30,
            1200,
            "older name of replay.seconds (both always hold the same value)",
        ),
    );
    replay::insert_keys(&mut t);
    t.insert(
        "quality",
        KeySpec::word(
            "balanced",
            &["low", "balanced", "high", "custom"],
            "video quality: low 20, balanced 35, high 60 Mbit/s, or custom",
        ),
    );
    t.insert(
        "fps",
        KeySpec::word("60", &["30", "60", "120", "160"], "frames per second captured"),
    );
    t.insert(
        "resolution",
        KeySpec::word(
            "native",
            &["native", "2160", "1440", "1080", "720"],
            "video height (native = the screen's own size)",
        ),
    );
    t.insert(
        "codec",
        KeySpec::word("hevc", &["hevc", "h264", "av1"], "video codec"),
    );
    t.insert(
        "bitrate",
        KeySpec::int(50, 5, 200, "video bit rate in Mbit/s when quality is custom"),
    );
    t.insert(
        "container",
        KeySpec::word("mkv", &["mkv", "mp4"], "file type of saved clips and recordings"),
    );
    t.insert(
        "cursor",
        KeySpec::bool(true, "show the mouse pointer in the video"),
    );
    t.insert(
        "desktop_audio",
        KeySpec::bool(true, "record the desktop sound (its own track)"),
    );
    t.insert(
        "mic",
        KeySpec::bool(true, "record the microphone (its own track)"),
    );
    t.insert(
        "separate_tracks",
        KeySpec::bool(false, "also keep desktop sound and microphone as separate tracks"),
    );
    t.insert(
        "mic_gain_db",
        KeySpec::int(0, 0, 20, "microphone boost in dB in the overlay's own mix"),
    );
    t.insert(
        "desktop_source",
        KeySpec::text("", 256, true, "sound device for the desktop track"),
    );
    t.insert("mic_source", KeySpec::text("", 256, true, "microphone device"));
    t.insert(
        "folder",
        KeySpec::text("", 512, true, "folder of clips and recordings ('' = Videos folder)"),
    );
    t.insert(
        "replay_at_signin",
        KeySpec::bool(false, "older switch without effect: use replay.enabled"),
    );
    t.insert(
        "replay_mode",
        KeySpec::word("game", &["game", "always"], "replay run mode: game or always"),
    );
    t.insert(
        "replay_mic",
        KeySpec::word(
            "game",
            &["game", "always", "never"],
            "microphone in the instant replay: game, always, or never",
        ),
    );
    t.insert(
        "min_free_gb",
        KeySpec::int(2, 0, 100000, "recording stops when free space falls below GB"),
    );
    t.insert(
        "max_disk_gb",
        KeySpec::int(0, 0, 100000, "maximum clips folder disk quota in GB (0 = unlimited)"),
    );
    t.insert(
        "desktop_capture",
        KeySpec::bool(true, "allow desktop capture outside fullscreen games (privacy toggle)"),
    );
    t.insert(
        "cleanup_days",
        KeySpec::int(0, 0, 3650, "move clips older than N days to Trash (0 = never)"),
    );
    t.insert(
        "mic_on_colour",
        KeySpec::text("#4cd37a", 16, false, "colour of MIC icon while live (#rrggbb)"),
    );
    t.insert(
        "mic_off_colour",
        KeySpec::text("#8a8a8a", 16, false, "colour of MIC OFF icon while muted (#rrggbb)"),
    );
    t.insert(
        "dot",
        KeySpec::word(
            "top-right",
            &["top-right", "top-left", "bottom-right", "bottom-left", "off"],
            "status dot corner",
        ),
    );
    t.insert(
        "panel_corner",
        KeySpec::word(
            "top",
            &["top", "left", "right"],
            "where the overlay panel opens",
        ),
    );
    t.insert(
        "gpu_stats",
        KeySpec::bool(true, "graphics card numbers in the panel while open"),
    );
    t.insert(
        "fps_cap_last",
        KeySpec::int(0, 0, 1000, "last non-zero frame cap remembered for quick toggle"),
    );
    t.insert(
        "hotkeys_enabled",
        KeySpec::bool(false, "listen for global X11 hotkeys in the background"),
    );
    t.insert(
        "hud_preset",
        KeySpec::word(
            "pro",
            &["minimal", "pro", "detailed", "custom"],
            "Performance overlay preset",
        ),
    );
    t.insert(
        "hud_full_preset",
        KeySpec::word(
            "pro",
            &["pro", "detailed", "custom"],
            "remembered full Performance overlay preset for Alt+R cycling",
        ),
    );
    t.insert(
        "hud_items",
        KeySpec::text(
            "fps,avg,low1,low01,frametime,frame_graph,gpu_load,gpu_temp,gpu_power,vram,throttling,cpu_load,cpu_temp,ram",
            512,
            true,
            "items of the custom Performance overlay",
        ),
    );
    t.insert(
        "hud_position",
        KeySpec::word(
            "top-left",
            &[
                "top-left",
                "top-center",
                "top-right",
                "bottom-left",
                "bottom-right",
            ],
            "where the Performance overlay sits",
        ),
    );
    t.insert(
        "hud_offset_x",
        KeySpec::int(0, 0, 4000, "Performance overlay horizontal offset in px"),
    );
    t.insert(
        "hud_offset_y",
        KeySpec::int(0, 0, 4000, "Performance overlay vertical offset in px"),
    );
    t.insert(
        "hud_scale",
        KeySpec::int(100, 50, 300, "Performance overlay size in %"),
    );
    t.insert(
        "hud_opacity",
        KeySpec::int(40, 0, 100, "Performance overlay background opacity in %"),
    );
    t.insert(
        "hud_backdrop",
        KeySpec::word(
            "transparent",
            &["transparent", "card"],
            "Performance overlay backdrop: transparent (letters only) or card (solid dark box)",
        ),
    );
    t.insert(
        "hud_layout",
        KeySpec::word(
            "vertical",
            &["vertical", "horizontal"],
            "Performance overlay layout",
        ),
    );
    t.insert(
        "hud_outline",
        KeySpec::bool(true, "outlined text in the Performance overlay"),
    );
    t.insert(
        "hud_labels",
        KeySpec::word(
            "classic",
            &["classic", "accent", "plain"],
            "label colour scheme",
        ),
    );
    t.insert(
        "hud_compact",
        KeySpec::bool(false, "tighter rows, short labels"),
    );
    t.insert(
        "hud_text_colour",
        KeySpec::text("#f8fafc", 16, false, "colour of the numbers in the Performance overlay"),
    );
    t.insert(
        "hud_start",
        KeySpec::word("hidden", &["hidden", "shown"], "Performance overlay at start"),
    );
    t.insert(
        "hud_sampling_ms",
        KeySpec::int(500, 100, 2000, "FPS sampling period in ms"),
    );
    for a in HOTKEY_ACTIONS {
        t.insert(
            format!("key_{a}"),
            KeySpec::text(hotkey_default(a), 64, true, format!("hotkey: {}", hotkey_help(a))),
        );
    }
    t
}

/// Make `--get` / `--status` report what the overlay really uses: where a `replay.*` value comes
/// from an older stored setting, that value becomes the key's default in `keys`.
pub fn show_carried_over_values(keys: &mut KeyTable) {
    let now = OverlaySettings::load().replay;
    for (name, value) in [("replay.seconds", now.seconds), ("replay_seconds", now.seconds), ("replay.fps", now.fps)] {
        if let Some(KeySpec::Int { min, max, help, .. }) = keys.get(name).cloned() {
            keys.insert(name, KeySpec::int(value, min, max, help));
        }
    }
    for (name, value) in [("replay.audio", now.audio), ("replay.dir", now.dir)] {
        if let Some(KeySpec::Text { max_len, allow_empty, help, .. }) = keys.get(name).cloned() {
            keys.insert(name, KeySpec::text(value, max_len, allow_empty, help));
        }
    }
}

#[derive(Debug, Clone)]
pub struct OverlaySettings {
    pub raw: Map<String, Value>,
    pub backend: String,
    pub replay_seconds: i64,
    pub replay: ReplayConfig,
    pub quality: String,
    pub fps: i64,
    pub resolution: String,
    pub codec: String,
    pub bitrate: i64,
    pub container: String,
    pub cursor: bool,
    pub desktop_audio: bool,
    pub mic: bool,
    pub separate_tracks: bool,
    pub mic_gain_db: i64,
    pub desktop_source: String,
    pub mic_source: String,
    pub folder: String,
    pub min_free_gb: i64,
    pub max_disk_gb: i64,
    pub cleanup_days: i64,
    pub replay_mode: String,
    pub replay_mic: String,
    pub desktop_capture: bool,
    pub mic_on_colour: String,
    pub mic_off_colour: String,
    pub dot: String,
    pub panel_corner: String,
    pub gpu_stats: bool,
    pub fps_cap_last: i64,
    pub hotkeys_enabled: bool,
    pub hud_preset: String,
    pub hud_full_preset: String,
    pub hud_items: String,
    pub hud_position: String,
    pub hud_offset_x: i64,
    pub hud_offset_y: i64,
    pub hud_scale: i64,
    pub hud_opacity: i64,
    pub hud_backdrop: String,
    pub hud_layout: String,
    pub hud_outline: bool,
    pub hud_labels: String,
    pub hud_compact: bool,
    pub hud_text_colour: String,
    pub hud_start: String,
    pub hud_sampling_ms: i64,
}

impl OverlaySettings {
    pub fn load() -> Self {
        Self::from_path(&settings_path())
    }

    pub fn from_path(path: &Path) -> Self {
        let keys = key_table();
        let mut stored = config::read(path);
        if let Some(n) = stored.get("fps").and_then(Value::as_i64) {
            stored.insert("fps".to_string(), Value::String(n.to_string()));
        }
        let mut eff = keys.effective(&stored);
        let replay = ReplayConfig::resolve(&stored, &eff);
        replay.write_into(&mut eff);
        let str_of = |k: &str, d: &str| {
            eff.get(k)
                .and_then(Value::as_str)
                .unwrap_or(d)
                .to_string()
        };
        let int_of = |k: &str, d: i64| eff.get(k).and_then(Value::as_i64).unwrap_or(d);
        let bool_of = |k: &str, d: bool| eff.get(k).and_then(Value::as_bool).unwrap_or(d);
        let fps_val = str_of("fps", "60").parse::<i64>().unwrap_or(60).clamp(30, 160);

        Self {
            backend: str_of("backend", "auto"),
            replay_seconds: replay.seconds,
            replay,
            quality: str_of("quality", "balanced"),
            fps: fps_val,
            resolution: str_of("resolution", "native"),
            codec: str_of("codec", "hevc"),
            bitrate: int_of("bitrate", 50),
            container: str_of("container", "mkv"),
            cursor: bool_of("cursor", true),
            desktop_audio: bool_of("desktop_audio", true),
            mic: bool_of("mic", true),
            separate_tracks: bool_of("separate_tracks", false),
            mic_gain_db: int_of("mic_gain_db", 0),
            desktop_source: str_of("desktop_source", ""),
            mic_source: str_of("mic_source", ""),
            folder: str_of("folder", ""),
            min_free_gb: int_of("min_free_gb", 2),
            max_disk_gb: int_of("max_disk_gb", 0),
            cleanup_days: int_of("cleanup_days", 0),
            replay_mode: str_of("replay_mode", "game"),
            replay_mic: str_of("replay_mic", "game"),
            desktop_capture: bool_of("desktop_capture", true),
            mic_on_colour: str_of("mic_on_colour", "#4cd37a"),
            mic_off_colour: str_of("mic_off_colour", "#8a8a8a"),
            dot: str_of("dot", "top-right"),
            panel_corner: str_of("panel_corner", "top"),
            gpu_stats: bool_of("gpu_stats", true),
            fps_cap_last: int_of("fps_cap_last", 0),
            hotkeys_enabled: bool_of("hotkeys_enabled", false),
            hud_preset: str_of("hud_preset", "pro"),
            hud_full_preset: {
                let cur_p = str_of("hud_preset", "pro");
                if matches!(cur_p.as_str(), "pro" | "detailed" | "custom") {
                    cur_p
                } else {
                    let stored_full = str_of("hud_full_preset", "pro");
                    if matches!(stored_full.as_str(), "pro" | "detailed" | "custom") {
                        stored_full
                    } else {
                        "pro".to_string()
                    }
                }
            },
            hud_items: str_of(
                "hud_items",
                "fps,avg,low1,low01,frametime,frame_graph,gpu_load,gpu_temp,gpu_power,vram,throttling,cpu_load,cpu_temp,ram",
            ),
            hud_position: str_of("hud_position", "top-left"),
            hud_offset_x: int_of("hud_offset_x", 0),
            hud_offset_y: int_of("hud_offset_y", 0),
            hud_scale: int_of("hud_scale", 100),
            hud_opacity: int_of("hud_opacity", 40),
            hud_backdrop: str_of("hud_backdrop", "transparent"),
            hud_layout: str_of("hud_layout", "vertical"),
            hud_outline: bool_of("hud_outline", true),
            hud_labels: str_of("hud_labels", "classic"),
            hud_compact: bool_of("hud_compact", false),
            hud_text_colour: str_of("hud_text_colour", "#f8fafc"),
            hud_start: str_of("hud_start", "hidden"),
            hud_sampling_ms: int_of("hud_sampling_ms", 500),
            raw: eff,
        }
    }

    pub fn bitrate_now(&self) -> i64 {
        match self.quality.as_str() {
            "low" => 20,
            "balanced" => 35,
            "high" => 60,
            _ => self.bitrate.clamp(5, 200),
        }
    }

    pub fn out_size(&self, w: u32, h: u32) -> (u32, u32) {
        let mut ow = w.max(2) as f64;
        let mut oh = h.max(2) as f64;
        if self.resolution != "native" {
            if let Ok(th) = self.resolution.parse::<f64>() {
                if th >= 2.0 && th < oh {
                    ow = ow * th / oh;
                    oh = th;
                }
            }
        }
        let ew = ((ow as u32) / 2 * 2).max(2);
        let eh = ((oh as u32) / 2 * 2).max(2);
        (ew, eh)
    }

    pub fn is_transparent_backdrop(&self) -> bool {
        is_transparent_backdrop(&self.hud_backdrop)
    }

    pub fn key_for(&self, action: &str) -> String {
        let k = format!("key_{action}");
        self.raw
            .get(&k)
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| hotkey_default(action).to_string())
    }
}

pub fn is_transparent_backdrop(val: &str) -> bool {
    !val.trim().eq_ignore_ascii_case("card")
}

/// Effective Performance HUD mode (`"off"`, `"minimal"`, or `"full"`).
pub fn hud_mode_of(cfg: &OverlaySettings) -> &'static str {
    if cfg.hud_start != "shown" {
        "off"
    } else if cfg.hud_preset == "minimal" {
        "minimal"
    } else {
        "full"
    }
}

/// Compute the settings patch and next mode for `Alt+R` / Tile 3 (`off -> minimal -> full -> off`).
pub fn cycle_hud_mode_patch(cfg: &OverlaySettings) -> (Map<String, Value>, &'static str) {
    let mut m = Map::new();
    match hud_mode_of(cfg) {
        "off" => {
            if matches!(cfg.hud_preset.as_str(), "pro" | "detailed" | "custom") {
                m.insert("hud_full_preset".into(), json!(cfg.hud_preset));
            }
            m.insert("hud_preset".into(), json!("minimal"));
            m.insert("hud_start".into(), json!("shown"));
            (m, "minimal")
        }
        "minimal" => {
            let full = if matches!(cfg.hud_full_preset.as_str(), "pro" | "detailed" | "custom") {
                cfg.hud_full_preset.as_str()
            } else {
                "pro"
            };
            m.insert("hud_preset".into(), json!(full));
            m.insert("hud_start".into(), json!("shown"));
            (m, "full")
        }
        _ => {
            if matches!(cfg.hud_preset.as_str(), "pro" | "detailed" | "custom") {
                m.insert("hud_full_preset".into(), json!(cfg.hud_preset));
            }
            m.insert("hud_start".into(), json!("hidden"));
            (m, "off")
        }
    }
}

pub fn apply_settings(updates: Map<String, Value>) -> Result<(), String> {
    apply_settings_at(&settings_path(), &mango_conf_path(), updates)
}

pub fn apply_settings_at(
    cfg_path: &Path,
    mango_path: &Path,
    updates: Map<String, Value>,
) -> Result<(), String> {
    let keys = key_table();
    let mut validated = keys.parse_many(&updates)?;
    if let Some((k, v)) = replay::mirrored_seconds(&validated) {
        validated.insert(k.to_string(), v);
    }
    if let Some(p) = validated.get("hud_preset").and_then(Value::as_str) {
        if matches!(p, "pro" | "detailed" | "custom") && !validated.contains_key("hud_full_preset")
        {
            validated.insert("hud_full_preset".into(), json!(p));
        }
    }
    config::merge_write(cfg_path, &validated, &[], false).map_err(|e| e.to_string())?;
    let touches_hud = validated.keys().any(|k| {
        k.starts_with("hud_")
            || matches!(
                k.as_str(),
                "hotkeys_enabled" | "key_fps" | "key_hud_reset" | "key_bench"
            )
    });
    if touches_hud {
        let _ = write_mango_conf_at(cfg_path, mango_path, None);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchSettings {
    pub fps_limit: i32,
    pub vsync: String,
}

impl Default for BenchSettings {
    fn default() -> Self {
        Self {
            fps_limit: 0,
            vsync: "game".to_string(),
        }
    }
}

impl BenchSettings {
    pub fn load() -> Self {
        let d = config::read(&bench_settings_path());
        let lim = d
            .get("fps_limit")
            .and_then(Value::as_i64)
            .filter(|v| (0..=1000).contains(v))
            .unwrap_or(0) as i32;
        let vs = match d.get("vsync").and_then(Value::as_str) {
            Some("off") => "off",
            Some("on") => "on",
            _ => "game",
        }
        .to_string();
        Self {
            fps_limit: lim,
            vsync: vs,
        }
    }

    pub fn save_and_sync(&self) {
        let mut m = Map::new();
        m.insert("fps_limit".to_string(), json!(self.fps_limit));
        m.insert("vsync".to_string(), json!(self.vsync));
        let _ = config::atomic_write_json(&bench_settings_path(), &m);
        let _ = write_mango_conf(Some(self));
    }
}

pub fn mic_muted() -> bool {
    fs::read_to_string(state_dir().join("mic-muted"))
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

pub fn set_mic_muted(muted: bool) {
    let dir = state_dir();
    let _ = fs::create_dir_all(&dir);
    let _ = fs::write(dir.join("mic-muted"), if muted { "1" } else { "0" });
}

pub fn last_clip_on_disk() -> Option<String> {
    let p = fs::read_to_string(state_dir().join("last-clip")).ok()?;
    let trimmed = p.trim();
    if !trimmed.is_empty() && Path::new(trimmed).is_file() {
        Some(trimmed.to_string())
    } else {
        None
    }
}

pub fn remember_last_clip(path: &str) {
    if path.is_empty() {
        return;
    }
    let dir = state_dir();
    let _ = fs::create_dir_all(&dir);
    let _ = fs::write(dir.join("last-clip"), path);
}

pub fn stopped_state_json() -> Value {
    json!({
        "replay": false,
        "recording": false,
        "capturing": false,
        "daemon": false,
        "mic_muted": mic_muted(),
    })
}

/// True when `DISPLAY` points to a private hidden test X server (`:100` or higher, never `:0`).
pub fn is_hidden_test_display() -> bool {
    let disp = env::var("DISPLAY").unwrap_or_default();
    let after = disp.rsplit_once(':').map(|(_, r)| r).unwrap_or("");
    let num = after.split('.').next().unwrap_or("");
    num.parse::<u32>().map(|n| n >= 100).unwrap_or(false)
}

/// True when an explicit test recorder stand-in binary is configured.
pub fn has_recorder_override() -> bool {
    env::var("NFUA_OVERLAY_RECORDER")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
        || env::var("NFUA_OVERLAY_GSR")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
}

fn in_agent_env() -> bool {
    if paths::in_automation() {
        return true;
    }
    nfua_common_rs::agent_gate::current_env_is_agent()
}

/// Read-only gate reason matching `nfua_overlay/gate.py`:
/// - `--dry-run` is always interactive (never invokes real capture).
/// - `$NFUA_OVERLAY_READONLY=1` forces read-only mode.
/// - Agent sessions (agent-session env prefixes, see `agent_gate`; `NFUA_AUTOMATION`) are gated read-only
///   UNLESS running an explicit stand-in recorder (`$NFUA_OVERLAY_RECORDER` / `$NFUA_OVERLAY_GSR`)
///   on a private hidden test display (`:100+`), so tests never record `:0`.
pub fn readonly_reason(dry_run: bool) -> Option<String> {
    if dry_run {
        return None;
    }
    if env::var("NFUA_OVERLAY_READONLY")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
    {
        return Some(
            i18n::tr("Read-only mode ($NFUA_OVERLAY_READONLY): nothing is captured or changed.")
                .to_string(),
        );
    }
    if in_agent_env() && !(has_recorder_override() && is_hidden_test_display()) {
        return Some(
            i18n::tr(
                "Started from an automated session: the overlay only reports here. Start it yourself to capture.",
            )
            .to_string(),
        );
    }
    None
}

pub fn is_dry_run(cli_dry_run: bool) -> bool {
    cli_dry_run
        || env::var("NFUA_OVERLAY_DRYRUN")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false)
}

pub(crate) const MANGO_BEGIN: &str =
    "# --- NFUA Overlay: start (managed; the lines below up to the end mark are rewritten) ---";
pub(crate) const MANGO_END: &str = "# --- NFUA Overlay: end ---";

pub fn mango_key(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = text.split('+').collect();
    if parts.is_empty() {
        return String::new();
    }
    let mut out = Vec::with_capacity(parts.len());
    for &p in &parts[..parts.len() - 1] {
        out.push(match p {
            "Ctrl" => "Control_L".to_string(),
            "Shift" => "Shift_L".to_string(),
            "Alt" => "Alt_L".to_string(),
            "Super" => "Super_L".to_string(),
            other => other.to_string(),
        });
    }
    let last = parts[parts.len() - 1];
    if last.len() == 1 {
        out.push(last.to_ascii_lowercase());
    } else {
        out.push(last.to_string());
    }
    out.join("+")
}

fn mango_line_key(line: &str) -> Option<&str> {
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') {
        return None;
    }
    Some(t.split('=').next()?.trim())
}

pub fn merge_mango_text(
    old: &str,
    ours: &[String],
    live: Option<&BenchSettings>,
) -> String {
    let lines: Vec<&str> = old.lines().collect();
    let mut outside: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let t = lines[i].trim();
        if t == MANGO_BEGIN {
            if let Some(rel_end) = lines[i + 1..].iter().position(|ln| ln.trim() == MANGO_END) {
                i = i + 1 + rel_end + 1;
                continue;
            }
            // Orphan BEGIN without a matching END: drop only the marker line so user keys stay intact.
            i += 1;
            continue;
        }
        if t == MANGO_END {
            i += 1;
            continue;
        }
        outside.push(lines[i].to_string());
        i += 1;
    }
    if let Some(b) = live {
        let entries: [(&str, Option<String>); 3] = [
            (
                "fps_limit",
                if b.fps_limit > 0 {
                    Some(b.fps_limit.to_string())
                } else {
                    None
                },
            ),
            (
                "vsync",
                match b.vsync.as_str() {
                    "off" => Some("1".to_string()),
                    "on" => Some("3".to_string()),
                    _ => None,
                },
            ),
            (
                "gl_vsync",
                match b.vsync.as_str() {
                    "off" => Some("0".to_string()),
                    "on" => Some("1".to_string()),
                    _ => None,
                },
            ),
        ];
        for (k, v) in entries {
            let mut found = false;
            let mut next = Vec::with_capacity(outside.len() + 1);
            for ln in outside {
                if mango_line_key(&ln) == Some(k) {
                    found = true;
                    if let Some(ref val) = v {
                        next.push(format!("{k}={val}"));
                    }
                } else {
                    next.push(ln);
                }
            }
            if !found {
                if let Some(val) = v {
                    next.push(format!("{k}={val}"));
                }
            }
            outside = next;
        }
    }
    let user_keys: std::collections::HashSet<String> = outside
        .iter()
        .filter_map(|ln| mango_line_key(ln).map(ToString::to_string))
        .collect();
    let mut out = Vec::new();
    out.push(MANGO_BEGIN.to_string());
    for ln in ours {
        if let Some(k) = mango_line_key(ln) {
            if !user_keys.contains(k) {
                out.push(ln.clone());
            }
        }
    }
    out.push(MANGO_END.to_string());
    out.extend(outside);
    let mut text = out.join("\n");
    while text.ends_with('\n') {
        text.pop();
    }
    text.push('\n');
    text
}

pub fn write_mango_conf(live: Option<&BenchSettings>) -> Result<PathBuf, String> {
    write_mango_conf_at(&settings_path(), &mango_conf_path(), live)
}

pub fn write_mango_conf_at(
    cfg_path: &Path,
    mango_path: &Path,
    live: Option<&BenchSettings>,
) -> Result<PathBuf, String> {
    if let Some(parent) = mango_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let old = fs::read_to_string(mango_path).ok();
    let s = OverlaySettings::from_path(cfg_path);
    let ours = crate::hud::block_lines(&s);
    let text = merge_mango_text(old.as_deref().unwrap_or(""), &ours, live);
    if old.as_deref() == Some(text.as_str()) {
        return Ok(mango_path.to_path_buf());
    }
    let tmp = mango_path.with_extension("conf.nfua-overlay.tmp");
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    fs::rename(&tmp, mango_path).map_err(|e| e.to_string())?;
    Ok(mango_path.to_path_buf())
}

pub fn format_mmss(sec: i64) -> String {
    let sec = sec.max(0);
    if sec < 3600 {
        format!("{}:{:02}", sec / 60, sec % 60)
    } else {
        format!("{}:{:02}:{:02}", sec / 3600, (sec / 60) % 60, sec % 60)
    }
}

/// Short localized minute unit derived from the `"1 min"` catalog entry when non-English.
pub fn unit_min() -> &'static str {
    if i18n::current_locale() == "en" {
        return "min";
    }
    let one_min = i18n::tr("1 min");
    if let Some(rest) = one_min.strip_prefix("1 ") {
        let trimmed = rest.trim();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    "min"
}

pub fn format_length_text(sec: i64) -> String {
    let sec = sec.max(0);
    let s_unit = i18n::tr("s");
    let min_unit = unit_min();
    if sec < 60 {
        format!("{sec} {s_unit}")
    } else if sec % 60 == 0 {
        format!("{} {min_unit}", sec / 60)
    } else {
        format!("{} {min_unit} {} {s_unit}", sec / 60, sec % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_json(body: &str) -> OverlaySettings {
        let dir = env::temp_dir().join(format!(
            "nfua-overlay-fps-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("settings.json");
        fs::write(&p, body).unwrap();
        let cfg = OverlaySettings::from_path(&p);
        let _ = fs::remove_dir_all(&dir);
        cfg
    }

    #[test]
    fn test_fps_supports_160_and_numeric_json_values() {
        let table = key_table();
        assert_eq!(table.get("fps").unwrap().effective(Some(&serde_json::json!("160"))), serde_json::json!("160"));

        let s160 = load_json(r#"{"fps": "160"}"#);
        assert_eq!(s160.fps, 160);

        let n160 = load_json(r#"{"fps": 160}"#);
        assert_eq!(n160.fps, 160);
        assert_eq!(n160.replay.fps, 160);

        let n120 = load_json(r#"{"fps": 120}"#);
        assert_eq!(n120.fps, 120);
        assert_eq!(n120.replay.fps, 120);

        let n30 = load_json(r#"{"fps": 30}"#);
        assert_eq!(n30.fps, 30);

        let invalid = load_json(r#"{"fps": 999}"#);
        assert_eq!(invalid.fps, 60);
    }
}
