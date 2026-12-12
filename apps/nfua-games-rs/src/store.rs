//! Settings (`~/.config/nfua/games/settings.json`), per-game profiles (`profiles.json`),
//! "What to play?" weighted picker + 30-day snooze (`picks.json`), and Steam launch-option
//! records (`~/.local/state/nfua/games/steam-launch-options.json`).

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::{config, i18n};
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};

pub const APP: &str = "nfua-games";
pub const SHORT: &str = "games";
pub const DISPLAY_NAME: &str = "Game Library";
pub const VERSION: &str = "0.1.0";
/// Highest per-game FPS cap: the shared display sanity bound (any real panel, 1000 Hz+ included).
pub const FPS_MAX: i32 = nfua_common_rs::display_hz::MAX_SANE_HZ as i32;
/// `fps_cap` value meaning "the screen's refresh rate minus 3" (stored as `"auto"`).
pub const FPS_AUTO: i32 = -1;
pub const RECENT_DAYS: f64 = 3.0;
pub const SNOOZE_DAYS: f64 = 30.0;
pub const DAY_SECS: f64 = 86400.0;

pub const VIEWS: &[(&str, &str)] = &[
    ("all", "All games"),
    ("recent", "Recently played"),
    ("favourites", "Favourites"),
    ("steam", "Steam"),
    ("local", "Other games"),
    ("running", "Running now"),
    ("hidden", "Hidden"),
];

pub const SORTS: &[(&str, &str)] = &[
    ("recent", "Last played"),
    ("name", "Name"),
    ("playtime", "Play time"),
];

pub const TILE_VIEWS: &[(&str, &str)] = &[
    ("large", "Large tiles"),
    ("medium", "Medium tiles"),
    ("small", "Small tiles"),
    ("list", "List"),
];

pub const CPU_MODES: &[(&str, &str)] = &[
    ("default", "Leave as it is"),
    ("auto", "Auto (by the CPU's layout)"),
    ("manual", "Manual (your CPU map)"),
    ("off", "No split"),
];

pub const HUD_MODES: &[(&str, &str)] = &[
    ("default", "Leave as it is"),
    ("off", "Off for this game"),
    ("minimal", "Minimal"),
    ("pro", "Pro"),
    ("detailed", "Detailed"),
    ("custom", "Custom"),
];

pub fn view_title(view: &str) -> &'static str {
    VIEWS
        .iter()
        .find(|(k, _)| *k == view)
        .map(|(_, t)| *t)
        .unwrap_or("All games")
}

pub fn config_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("nfua").join(SHORT)
}

pub fn state_dir() -> PathBuf {
    paths::xdg_base(XdgKind::State).join("nfua").join(SHORT)
}

pub fn cache_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Cache).join("nfua").join(SHORT)
}

pub fn runtime_dir() -> PathBuf {
    paths::runtime_dir().join("nfua").join(SHORT)
}

pub fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn profiles_path() -> PathBuf {
    config_dir().join("profiles.json")
}

pub fn picks_path() -> PathBuf {
    config_dir().join("picks.json")
}

pub fn own_games_path() -> PathBuf {
    config_dir().join("games.json")
}

pub fn playtime_path() -> PathBuf {
    state_dir().join("playtime.json")
}

pub fn running_path() -> PathBuf {
    runtime_dir().join("running.json")
}

pub fn steam_records_path() -> PathBuf {
    state_dir().join("steam-launch-options.json")
}

pub fn steam_backups_dir() -> PathBuf {
    state_dir().join("steam-backups")
}

pub fn key_table() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "theme",
        KeySpec::word("follow", &["follow", "light", "dark"], i18n::tr("look: follow the apps setting, or pinned light / dark")),
    );
    keys.insert(
        "tile_size",
        KeySpec::word("large", &["small", "medium", "large"], i18n::tr("size of the game tiles")),
    );
    keys.insert(
        "layout",
        KeySpec::word("tiles", &["tiles", "list"], i18n::tr("the games as tiles (covers) or as a list (dense rows for big libraries: sortable columns, type to find)")),
    );
    keys.insert(
        "sort",
        KeySpec::word("recent", &["recent", "name", "playtime"], i18n::tr("order of the tiles: last played, name, play time")),
    );
    keys.insert(
        "start_view",
        KeySpec::word("all", &["all", "recent", "favourites", "steam", "local", "running"], i18n::tr("the list on the left the window opens with: the last one chosen (Hidden is not kept)")),
    );
    keys.insert(
        "list_sort",
        KeySpec::word("none", &["none", "name", "source", "state", "size", "last", "time"], i18n::tr("the list view's column sort (a header click); none = the sort box's order")),
    );
    keys.insert(
        "list_sort_desc",
        KeySpec::bool(false, i18n::tr("the list view's column sort goes downwards")),
    );
    keys.insert(
        "show",
        KeySpec::word("all", &["installed", "not_installed", "all"], i18n::tr("the filter on top (all owned / installed / not installed): the last choice, kept across starts")),
    );
    keys.insert(
        "confirm_play",
        KeySpec::bool(false, i18n::tr("ask before starting a game")),
    );
    keys.insert(
        "pick_not_installed",
        KeySpec::bool(true, i18n::tr("What to play?: also pick games that are not installed (the first pick is still one that is, when there is one)")),
    );
    keys.insert(
        "ask_password",
        KeySpec::bool(true, i18n::tr("ask for my password before installing or running programs (polkit's window; off = only the are-you-sure confirmation)")),
    );
    keys.insert(
        "steam_options_all",
        KeySpec::bool(false, i18n::tr("the automatic Steam setup: every Steam game (new ones too) gets the Game Library's launch option whenever Steam is closed; off = only games switched on one by one")),
    );
    keys.insert(
        "steam_setup_asked",
        KeySpec::bool(false, i18n::tr("the first-start card about the Steam setup was answered")),
    );
    keys.insert(
        "steam_online",
        KeySpec::bool(false, i18n::tr("the full list of owned games through Steam's Web API")),
    );
    keys.insert(
        "online_covers",
        KeySpec::bool(false, i18n::tr("download covers of games that are not installed from Steam's picture server")),
    );
    keys.insert(
        "ui_mode",
        KeySpec::word("easy", &["easy", "advanced"], i18n::tr("the game panel: easy (three one-click profiles) or advanced (every setting)")),
    );
    keys.insert(
        "steam_shader_precaching",
        KeySpec::bool(false, i18n::tr("Steam shader pre-caching in config.vdf (off by default once applied; requires Steam closed)")),
    );
    keys
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub theme: String,
    pub tile_size: String,
    pub layout: String,
    pub sort: String,
    pub start_view: String,
    pub list_sort: String,
    pub list_sort_desc: bool,
    pub show: String,
    pub confirm_play: bool,
    pub pick_not_installed: bool,
    pub ask_password: bool,
    pub steam_options_all: bool,
    pub steam_setup_asked: bool,
    pub steam_online: bool,
    pub online_covers: bool,
    pub steam_shader_precaching: bool,
    pub ui_mode: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "follow".into(),
            tile_size: "large".into(),
            layout: "tiles".into(),
            sort: "recent".into(),
            start_view: "all".into(),
            list_sort: "none".into(),
            list_sort_desc: false,
            show: "all".into(),
            confirm_play: false,
            pick_not_installed: true,
            ask_password: true,
            steam_options_all: false,
            steam_setup_asked: false,
            steam_online: false,
            online_covers: false,
            steam_shader_precaching: false,
            ui_mode: "easy".into(),
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        let keys = key_table();
        let raw = config::read(&settings_path());
        let eff = keys.effective(&raw);
        Self::from_map(&eff)
    }

    pub fn from_map(m: &Map<String, Value>) -> Self {
        let s = |k: &str, def: &str| -> String {
            m.get(k).and_then(Value::as_str).unwrap_or(def).to_string()
        };
        let b = |k: &str, def: bool| -> bool { m.get(k).and_then(Value::as_bool).unwrap_or(def) };
        Self {
            theme: s("theme", "follow"),
            tile_size: s("tile_size", "large"),
            layout: s("layout", "tiles"),
            sort: s("sort", "recent"),
            start_view: s("start_view", "all"),
            list_sort: s("list_sort", "none"),
            list_sort_desc: b("list_sort_desc", false),
            show: s("show", "all"),
            confirm_play: b("confirm_play", false),
            pick_not_installed: b("pick_not_installed", true),
            ask_password: b("ask_password", true),
            steam_options_all: b("steam_options_all", false),
            steam_setup_asked: b("steam_setup_asked", false),
            steam_online: b("steam_online", false),
            online_covers: b("online_covers", false),
            steam_shader_precaching: b("steam_shader_precaching", false),
            ui_mode: s("ui_mode", "easy"),
        }
    }

    pub fn save_key(&mut self, key: &str, val: Value) -> Result<(), String> {
        let keys = key_table();
        let parsed = keys.parse(key, &val)?;
        let mut ch = Map::new();
        ch.insert(key.to_string(), parsed);
        config::merge_write(&settings_path(), &ch, &[], true).map_err(|e| e.to_string())?;
        *self = Self::load();
        Ok(())
    }
}

/// Per-game profile matching `profiles.DEFAULTS` 1:1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameProfile {
    pub game_mode: String,
    pub cpu_mode: String,
    pub hud: String,
    pub fps_cap: i32,
    pub vsync: String,
    pub preset: String,
    pub restore_after: bool,
    pub cover: String,
    pub favourite: bool,
    pub hidden: bool,
    pub env: String,
    pub steam_option: String,
    pub wow64: String,
}

impl Default for GameProfile {
    fn default() -> Self {
        Self {
            game_mode: "default".into(),
            cpu_mode: "default".into(),
            hud: "default".into(),
            fps_cap: 0,
            vsync: "default".into(),
            preset: String::new(),
            restore_after: true,
            cover: String::new(),
            favourite: false,
            hidden: false,
            env: String::new(),
            steam_option: "default".into(),
            wow64: "auto".into(),
        }
    }
}

impl GameProfile {
    pub fn to_json(&self, game_id: &str) -> Value {
        json!({
            "game": game_id,
            "game_mode": self.game_mode,
            "cpu_mode": self.cpu_mode,
            "hud": self.hud,
            "fps_cap": fps_cap_json(self.fps_cap),
            "vsync": self.vsync,
            "preset": self.preset,
            "restore_after": self.restore_after,
            "cover": self.cover,
            "favourite": self.favourite,
            "hidden": self.hidden,
            "env": self.env,
            "steam_option": self.steam_option,
            "wow64": self.wow64,
        })
    }

    pub fn diff_map(&self) -> Map<String, Value> {
        let def = Self::default();
        let mut m = Map::new();
        if self.game_mode != def.game_mode {
            m.insert("game_mode".into(), json!(self.game_mode));
        }
        if self.cpu_mode != def.cpu_mode {
            m.insert("cpu_mode".into(), json!(self.cpu_mode));
        }
        if self.hud != def.hud {
            m.insert("hud".into(), json!(self.hud));
        }
        if self.fps_cap != def.fps_cap {
            m.insert("fps_cap".into(), fps_cap_json(self.fps_cap));
        }
        if self.vsync != def.vsync {
            m.insert("vsync".into(), json!(self.vsync));
        }
        if self.preset != def.preset {
            m.insert("preset".into(), json!(self.preset));
        }
        if self.restore_after != def.restore_after {
            m.insert("restore_after".into(), json!(self.restore_after));
        }
        if self.cover != def.cover {
            m.insert("cover".into(), json!(self.cover));
        }
        if self.favourite != def.favourite {
            m.insert("favourite".into(), json!(self.favourite));
        }
        if self.hidden != def.hidden {
            m.insert("hidden".into(), json!(self.hidden));
        }
        if self.env != def.env {
            m.insert("env".into(), json!(self.env));
        }
        if self.steam_option != def.steam_option {
            m.insert("steam_option".into(), json!(self.steam_option));
        }
        if self.wow64 != def.wow64 {
            m.insert("wow64".into(), json!(self.wow64));
        }
        m
    }
}

/// `fps_cap` as stored in `profiles.json`: a number, or `"auto"` for the refresh-rate cap.
pub fn fps_cap_json(cap: i32) -> Value {
    if cap == FPS_AUTO {
        json!("auto")
    } else {
        json!(cap)
    }
}

pub fn parse_env_pairs(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(out);
    }
    let words = shell_split(trimmed)?;
    for it in words {
        let Some((name, val)) = it.split_once('=') else {
            return Err(format!("environment: {it:?} is not NAME=value"));
        };
        if !is_valid_env_name(name) {
            return Err(format!("environment: {it:?} is not NAME=value"));
        }
        out.push((name.to_string(), val.to_string()));
    }
    Ok(out)
}

fn is_valid_env_name(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn shell_split(input: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut esc = false;
    for ch in input.chars() {
        if esc {
            cur.push(ch);
            in_word = true;
            esc = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                esc = true;
            } else if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\\' => {
                esc = true;
                in_word = true;
            }
            '\'' | '"' => {
                quote = Some(ch);
                in_word = true;
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            _ => {
                cur.push(ch);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return Err("No closing quotation".into());
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

pub fn load_all_profiles() -> HashMap<String, GameProfile> {
    let raw = config::read(&profiles_path());
    let mut out = HashMap::new();
    if let Some(games) = raw.get("games").and_then(Value::as_object) {
        for (gid, v) in games {
            if let Some(obj) = v.as_object() {
                let mut p = GameProfile::default();
                for (k, val) in obj {
                    let _ = apply_profile_field(&mut p, k, val);
                }
                out.insert(gid.clone(), p);
            }
        }
    }
    out
}

pub fn load_profile(game_id: &str) -> GameProfile {
    load_all_profiles().remove(game_id).unwrap_or_default()
}

pub fn apply_profile_field(p: &mut GameProfile, key: &str, val: &Value) -> Result<(), String> {
    let as_str = |v: &Value| -> String {
        match v {
            Value::String(s) => s.clone(),
            Value::Bool(b) => if *b { "true" } else { "false" }.into(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        }
    };
    let as_bool = |v: &Value| -> Result<bool, String> {
        if let Some(b) = v.as_bool() {
            return Ok(b);
        }
        match as_str(v).trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(format!("{key}: true or false")),
        }
    };
    match key {
        "game_mode" => {
            let s = as_str(val).trim().to_ascii_lowercase();
            if matches!(s.as_str(), "default" | "on" | "off") {
                p.game_mode = s;
                Ok(())
            } else {
                Err("game_mode: one of default, on, off".into())
            }
        }
        "cpu_mode" => {
            let s = as_str(val).trim().to_ascii_lowercase();
            if matches!(s.as_str(), "default" | "auto" | "manual" | "off") {
                p.cpu_mode = s;
                Ok(())
            } else {
                Err("cpu_mode: one of default, auto, manual, off".into())
            }
        }
        "hud" => {
            let s = as_str(val).trim().to_ascii_lowercase();
            if matches!(s.as_str(), "default" | "off" | "minimal" | "pro" | "detailed" | "custom") {
                p.hud = s;
                Ok(())
            } else {
                Err("hud: one of default, off, minimal, pro, detailed, custom".into())
            }
        }
        "vsync" => {
            let s = as_str(val).trim().to_ascii_lowercase();
            if matches!(s.as_str(), "default" | "on" | "off") {
                p.vsync = s;
                Ok(())
            } else {
                Err("vsync: one of default, on, off".into())
            }
        }
        "steam_option" => {
            let s = as_str(val).trim().to_ascii_lowercase();
            if matches!(s.as_str(), "default" | "on" | "off") {
                p.steam_option = s;
                Ok(())
            } else {
                Err("steam_option: one of default, on, off".into())
            }
        }
        "wow64" => {
            let s = as_str(val).trim().to_ascii_lowercase();
            if matches!(s.as_str(), "auto" | "on" | "off") {
                p.wow64 = s;
                Ok(())
            } else {
                Err("wow64: one of auto, on, off".into())
            }
        }
        "fps_cap" => {
            if val.is_boolean() {
                return Err(format!("fps_cap: a number 0..{FPS_MAX}"));
            }
            let s = as_str(val).trim().to_ascii_lowercase();
            if matches!(s.as_str(), "" | "off" | "none" | "default") {
                p.fps_cap = 0;
                return Ok(());
            }
            if s == "auto" || s == "-1" {
                p.fps_cap = FPS_AUTO;
                return Ok(());
            }
            let n = s
                .parse::<i32>()
                .map_err(|_| format!("fps_cap: a number 0..{FPS_MAX} (0 = none), or auto (refresh rate - 3)"))?;
            if !(0..=FPS_MAX).contains(&n) || (n > 0 && n < 10) {
                return Err(format!("fps_cap: 10..{FPS_MAX}, or 0 for none"));
            }
            p.fps_cap = n;
            Ok(())
        }
        "restore_after" => {
            p.restore_after = as_bool(val)?;
            Ok(())
        }
        "favourite" => {
            p.favourite = as_bool(val)?;
            Ok(())
        }
        "hidden" => {
            p.hidden = as_bool(val)?;
            Ok(())
        }
        "preset" => {
            let s = as_str(val).trim().to_string();
            if s.len() > 80 || s.chars().any(|c| (c as u32) < 32) {
                return Err("preset: a preset name or id of Performance Presets".into());
            }
            p.preset = s;
            Ok(())
        }
        "cover" => {
            let s = as_str(val).trim().to_string();
            if !s.is_empty() && !s.starts_with('/') {
                return Err("cover: an absolute path to a picture, or empty".into());
            }
            p.cover = s;
            Ok(())
        }
        "env" => {
            let s = as_str(val).trim().to_string();
            parse_env_pairs(&s)?;
            p.env = s;
            Ok(())
        }
        _ => Err(format!("unknown field {key}")),
    }
}

pub fn save_profile(game_id: &str, prof: &GameProfile) -> Result<(), String> {
    if game_id.is_empty() || game_id.len() > 200 {
        return Err("a game id".into());
    }
    let mut raw = config::read(&profiles_path());
    let mut games = raw
        .get("games")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let diff = prof.diff_map();
    if diff.is_empty() {
        games.remove(game_id);
    } else {
        games.insert(game_id.to_string(), Value::Object(diff));
    }
    raw.insert("format".into(), json!(1));
    raw.insert("games".into(), Value::Object(games));
    config::atomic_write_json(&profiles_path(), &raw).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Steam launch option records (`steam-launch-options.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SteamOptionRecord {
    pub old: Option<String>,
    pub new: String,
}

pub fn load_steam_records() -> HashMap<String, SteamOptionRecord> {
    let raw = config::read(&steam_records_path());
    let mut out = HashMap::new();
    if let Some(games) = raw.get("games").and_then(Value::as_object) {
        for (k, v) in games {
            if let Some(obj) = v.as_object() {
                let old = obj.get("old").and_then(Value::as_str).map(|s| s.to_string());
                let new = obj.get("new").and_then(Value::as_str).unwrap_or("").to_string();
                out.insert(k.clone(), SteamOptionRecord { old, new });
            }
        }
    }
    out
}

pub fn save_steam_records(recs: &HashMap<String, SteamOptionRecord>) -> Result<(), String> {
    let mut games = Map::new();
    for (k, r) in recs {
        games.insert(
            k.clone(),
            json!({
                "old": r.old,
                "new": r.new,
            }),
        );
    }
    let mut root = Map::new();
    root.insert("format".into(), json!(1));
    root.insert("games".into(), Value::Object(games));
    config::atomic_write_json(&steam_records_path(), &root).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// "What to play?" weighted picker + 30-day snooze (`picks.json`)
// ---------------------------------------------------------------------------

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn load_snoozed(now: i64) -> HashMap<String, i64> {
    let raw = config::read(&picks_path());
    let mut out = HashMap::new();
    if let Some(sn) = raw.get("snoozed").and_then(Value::as_object) {
        for (k, v) in sn {
            if let Some(until) = v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)) {
                if until > now {
                    out.insert(k.clone(), until);
                }
            }
        }
    }
    out
}

pub fn snooze_game(gid: &str) -> Result<i64, String> {
    let now = now_unix();
    let mut items = load_snoozed(now);
    let until = now + (SNOOZE_DAYS * DAY_SECS) as i64;
    items.insert(gid.to_string(), until);
    let mut m = Map::new();
    for (k, v) in items {
        m.insert(k, json!(v));
    }
    let mut root = Map::new();
    root.insert("format".into(), json!(1));
    root.insert("snoozed".into(), Value::Object(m));
    config::atomic_write_json(&picks_path(), &root).map_err(|e| e.to_string())?;
    Ok(until)
}

pub fn forget_snoozed() {
    let _ = fs::remove_file(picks_path());
}

#[derive(Debug, Clone)]
pub struct PickCandidate<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub playtime: u32,
    pub last_played: i64,
    pub installed: bool,
    pub available: bool,
    pub hidden: bool,
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickEntry {
    pub id: String,
    pub name: String,
    pub why: String,
    pub installed: bool,
}

fn ago_text(days: f64) -> String {
    if days >= 365.0 {
        let y = (days / 365.0).floor() as i64;
        if y == 1 {
            "a year".into()
        } else {
            format!("{y} years")
        }
    } else if days >= 60.0 {
        format!("{} months", (days / 30.0).floor() as i64)
    } else if days >= 14.0 {
        format!("{} weeks", (days / 7.0).floor() as i64)
    } else {
        format!("{} days", days.floor() as i64)
    }
}

fn hours_text(minutes: u32) -> String {
    let h = minutes as f64 / 60.0;
    if h < 1.0 {
        format!("{minutes} min")
    } else if h >= 10.0 {
        format!("{:.0} h", h)
    } else {
        format!("{:.1} h", h)
    }
}

fn heavy_limit(games: &[PickCandidate<'_>]) -> f64 {
    let mut hours: Vec<f64> = games
        .iter()
        .filter(|g| g.playtime > 0)
        .map(|g| g.playtime as f64 / 60.0)
        .collect();
    hours.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let top = if hours.len() >= 10 {
        hours[(hours.len() as f64 * 0.9) as usize]
    } else {
        0.0
    };
    top.max(100.0)
}

fn weigh_game(g: &PickCandidate<'_>, now: i64, heavy: f64) -> (f64, String) {
    let pt = g.playtime;
    let last = g.last_played;
    let days = if last > 0 {
        Some((now - last) as f64 / DAY_SECS)
    } else {
        None
    };
    let (mut w, mut why) = if pt == 0 && last == 0 {
        (1.6, "Never played".to_string())
    } else if (pt as f64 / 60.0) >= heavy {
        let text = match days {
            Some(d) => format!("Played {}, last {} ago", hours_text(pt), ago_text(d)),
            None => format!("Played {}", hours_text(pt)),
        };
        (0.15, text)
    } else if pt > 0 && pt < 300 && days.is_some_and(|d| d >= 60.0) {
        (1.4, format!("Started ({}), left {} ago", hours_text(pt), ago_text(days.unwrap())))
    } else if let Some(d) = days.filter(|d| *d >= 365.0) {
        (1.2, format!("Not played for {}", ago_text(d)))
    } else if let Some(d) = days {
        (1.0, format!("Last played {} ago", ago_text(d)))
    } else if pt > 0 {
        (1.0, format!("Played {}", hours_text(pt)))
    } else {
        (1.0, "Never played".to_string())
    };

    if !g.installed {
        w *= 0.6;
        why.push_str(" · not installed");
    }
    (w, why)
}

struct SimpleRng(u64);

impl SimpleRng {
    fn from_seed_str(seed: Option<&str>) -> Self {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        if let Some(s) = seed {
            for b in s.as_bytes() {
                h ^= *b as u64;
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        } else {
            let t = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x1234_5678);
            h ^= t ^ ((std::process::id() as u64) << 17);
        }
        if h == 0 {
            h = 0x9e37_79b9_7f4a_7c15;
        }
        Self(h)
    }

    fn next_f64(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        ((x >> 11) as f64) / ((1u64 << 53) as f64)
    }
}

pub fn pick_games(
    games: &[PickCandidate<'_>],
    n: usize,
    include_not_installed: bool,
    exclude: &[String],
    seed_override: Option<&str>,
    now_override: Option<i64>,
) -> Vec<PickEntry> {
    let now = now_override.unwrap_or_else(now_unix);
    let env_seed = env::var("NFUA_GAMES_PICK_SEED").ok();
    let seed = seed_override.or(env_seed.as_deref());
    let mut rng = SimpleRng::from_seed_str(seed);
    let sn = load_snoozed(now);
    let heavy = heavy_limit(games);

    let build_pool = |skip_recent: bool, skip_shown: bool| -> Vec<(f64, String, usize)> {
        let mut out = Vec::new();
        for (idx, g) in games.iter().enumerate() {
            if g.hidden || g.running || sn.contains_key(g.id) {
                continue;
            }
            if !g.installed && !include_not_installed {
                continue;
            }
            if g.installed && !g.available {
                continue;
            }
            if skip_shown && exclude.iter().any(|e| e == g.id) {
                continue;
            }
            if skip_recent && g.last_played > 0 && ((now - g.last_played) as f64) < RECENT_DAYS * DAY_SECS {
                continue;
            }
            let (w, why) = weigh_game(g, now, heavy);
            if w > 0.0 {
                out.push((w, why, idx));
            }
        }
        out
    };

    let mut cands = build_pool(true, true);
    if cands.len() < n {
        cands = build_pool(true, false);
    }
    if cands.len() < n {
        cands = build_pool(false, false);
    }
    cands.sort_by(|a, b| games[a.2].id.cmp(games[b.2].id));

    let draw_idx = |rng: &mut SimpleRng, pool: &[(f64, String, usize)]| -> usize {
        let total: f64 = pool.iter().map(|c| c.0).sum();
        let target = rng.next_f64() * total;
        let mut acc = 0.0;
        for (i, c) in pool.iter().enumerate() {
            acc += c.0;
            if target <= acc {
                return i;
            }
        }
        pool.len().saturating_sub(1)
    };

    let mut picked = Vec::with_capacity(n);
    // R22: When not-installed games are included, ensure the FIRST pick is installed when one exists!
    if include_not_installed && n >= 2 {
        let ready: Vec<(f64, String, usize)> = cands
            .iter()
            .filter(|c| games[c.2].installed)
            .cloned()
            .collect();
        if !ready.is_empty() && ready.len() < cands.len() {
            let ri = draw_idx(&mut rng, &ready);
            let chosen = ready[ri].clone();
            if let Some(pos) = cands.iter().position(|c| c.2 == chosen.2) {
                cands.remove(pos);
            }
            let g = &games[chosen.2];
            picked.push(PickEntry {
                id: g.id.to_string(),
                name: g.name.to_string(),
                why: chosen.1,
                installed: g.installed,
            });
        }
    }

    while !cands.is_empty() && picked.len() < n {
        let i = draw_idx(&mut rng, &cands);
        let (_, why, gi) = cands.remove(i);
        let g = &games[gi];
        picked.push(PickEntry {
            id: g.id.to_string(),
            name: g.name.to_string(),
            why,
            installed: g.installed,
        });
    }
    picked
}

// ---------------------------------------------------------------------------
// Clean formatting helpers matching `nfua_common.fmt`
// ---------------------------------------------------------------------------

pub fn fmt_size(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    let kb = bytes as f64 / 1024.0;
    let mb = kb / 1024.0;
    let gb = mb / 1024.0;
    if gb >= 100.0 {
        format!("{:.0} GB", gb)
    } else if gb >= 10.0 {
        format!("{:.1} GB", gb)
    } else if gb >= 1.0 {
        format!("{:.2} GB", gb)
    } else if mb >= 10.0 {
        format!("{:.0} MB", mb)
    } else if mb >= 1.0 {
        format!("{:.1} MB", mb)
    } else {
        format!("{:.0} KB", kb.max(1.0))
    }
}

pub fn fmt_date(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = ts as libc::time_t;
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!("{:02}/{:02}/{:04}", tm.tm_mon + 1, tm.tm_mday, tm.tm_year + 1900)
}

pub fn fmt_playtime_short(minutes: u32) -> String {
    if minutes < 60 {
        format!("{minutes} min")
    } else {
        format!("{} h", minutes / 60)
    }
}

pub fn fmt_playtime_full(minutes: u32) -> String {
    if minutes == 0 {
        "-".into()
    } else if minutes >= 60 {
        format!("{} h {} min", minutes / 60, minutes % 60)
    } else {
        format!("{minutes} min")
    }
}

pub fn fmt_playtime_list(minutes: u32) -> String {
    if minutes == 0 {
        String::new()
    } else if minutes >= 60 {
        format!("{} h {:02} min", minutes / 60, minutes % 60)
    } else {
        format!("{minutes} min")
    }
}

pub fn fmt_playtime_2wks(minutes: u32) -> String {
    if minutes == 0 {
        "-".into()
    } else if minutes >= 60 {
        format!("{:.1} h", minutes as f64 / 60.0)
    } else {
        format!("{minutes} min")
    }
}
