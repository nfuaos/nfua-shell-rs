//! Settings persistence (`~/.config/nfua/calc/settings.json`) and CLI hook validation
//! matching `nfua-calc`'s `hooks.py` and `app.py` 1:1.

use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::monitor_scale::convert_len;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::{json, Map, Value};

use crate::engine::{ANGLES, BASE_ORDER, CATEGORIES, PROG_LAYOUTS, SHIFT_MODES, WORD_ORDER};

pub const MODES: [&str; 5] = ["standard", "scientific", "programmer", "converter", "currency"];

/// A window size in device px and the UI scale it was measured at (`None`: an older file).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScaledSize {
    pub w: i32,
    pub h: i32,
    pub scale: Option<f32>,
}

impl ScaledSize {
    pub fn new(w: i32, h: i32, scale: Option<f32>) -> Self {
        Self { w, h, scale }
    }

    /// The size at `scale`, converted from the stored px every time (never from an earlier
    /// conversion), so going back and forth between monitors never drifts by a pixel. A size of
    /// unknown scale is taken as it is.
    pub fn at(self, scale: f32) -> (i32, i32) {
        match self.scale {
            Some(s) if (s - scale).abs() > 0.001 => {
                (convert_len(self.w, s, scale), convert_len(self.h, s, scale))
            }
            _ => (self.w, self.h),
        }
    }
}
pub const THEMES: [&str; 3] = ["auto", "light", "dark"];

pub fn resolve_is_dark(theme_pref: &str) -> bool {
    match theme_pref {
        "light" => false,
        "dark" => true,
        _ => theme::current_theme().apps_mode != theme::ThemeMode::Light,
    }
}

pub fn config_file() -> PathBuf {
    if let Ok(d) = env::var("NFUA_CALC_CONFIG_DIR") {
        let trimmed = d.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("settings.json");
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("calc")
        .join("settings.json")
}

pub fn rates_cache_file() -> PathBuf {
    config_file()
        .parent()
        .map(|p| p.join("rates.json"))
        .unwrap_or_else(|| PathBuf::from("rates.json"))
}

#[derive(Clone, Debug)]
pub struct CalcSettings {
    pub mode: String,
    pub theme: String,
    pub category: String,
    pub units: BTreeMap<String, (String, String)>,
    pub prog_word: String,
    pub prog_base: String,
    pub prog_shift: String,
    pub prog_layout: String,
    pub sci_angle: String,
    pub cur_from: String,
    pub cur_to: String,
    pub dock_tab: String,
    pub maximized: bool,
    /// Restore place and size of the normal (not maximized, not compact) window. The place is a
    /// screen position and never scaled; the size is in px at `geometry_scale`.
    pub geometry: Option<[i32; 4]>,
    /// UI scale the size in `geometry` was measured at; `None` in older files.
    pub geometry_scale: Option<f32>,
    /// Window size per mode, each with the scale it was measured at.
    pub sizes: BTreeMap<String, ScaledSize>,
    pub raw_baseline: Map<String, Value>,
}

impl Default for CalcSettings {
    fn default() -> Self {
        Self {
            mode: "standard".into(),
            theme: "auto".into(),
            category: "Length".into(),
            units: BTreeMap::new(),
            prog_word: "QWORD".into(),
            prog_base: "DEC".into(),
            prog_shift: "arithmetic".into(),
            prog_layout: "auto".into(),
            sci_angle: "DEG".into(),
            cur_from: "UAH".into(),
            cur_to: "USD".into(),
            dock_tab: "history".into(),
            maximized: false,
            geometry: None,
            geometry_scale: None,
            sizes: BTreeMap::new(),
            raw_baseline: Map::new(),
        }
    }
}

impl CalcSettings {
    pub fn load_from(path: &Path) -> Self {
        let raw = config::read(path);
        let mut st = Self::default();
        if let Some(m) = raw.get("mode").and_then(|v| v.as_str()) {
            if let Some(canon) = match_choice(m, &MODES) {
                st.mode = canon.to_string();
            }
        }
        if let Some(t) = raw.get("theme").and_then(|v| v.as_str()) {
            if let Some(canon) = match_choice(t, &THEMES) {
                st.theme = canon.to_string();
            }
        }
        if let Some(c) = raw.get("category").and_then(|v| v.as_str()) {
            if let Some(canon) = match_choice(c, &CATEGORIES) {
                st.category = canon.to_string();
            }
        }
        if let Some(u) = raw.get("units").and_then(|v| v.as_object()) {
            for (cat, pair) in u {
                if let Some(arr) = pair.as_array() {
                    if arr.len() == 2 {
                        if let (Some(a), Some(b)) = (arr[0].as_str(), arr[1].as_str()) {
                            st.units.insert(cat.clone(), (a.to_string(), b.to_string()));
                        }
                    }
                }
            }
        }
        if let Some(p) = raw.get("programmer").and_then(|v| v.as_object()) {
            if let Some(w) = p.get("word").and_then(|v| v.as_str()) {
                if let Some(c) = match_choice(w, &WORD_ORDER) {
                    st.prog_word = c.to_string();
                }
            }
            if let Some(b) = p.get("base").and_then(|v| v.as_str()) {
                if let Some(c) = match_choice(b, &BASE_ORDER) {
                    st.prog_base = c.to_string();
                }
            }
            if let Some(sh) = p.get("shift").and_then(|v| v.as_str()) {
                if let Some(c) = match_choice(sh, &SHIFT_MODES) {
                    st.prog_shift = c.to_string();
                }
            }
            if let Some(l) = p.get("layout").and_then(|v| v.as_str()) {
                if let Some(c) = match_choice(l, &PROG_LAYOUTS) {
                    st.prog_layout = c.to_string();
                }
            }
        }
        if let Some(sc) = raw.get("scientific").and_then(|v| v.as_object()) {
            if let Some(a) = sc.get("angle").and_then(|v| v.as_str()) {
                if let Some(c) = match_choice(a, &ANGLES) {
                    st.sci_angle = c.to_string();
                }
            }
        }
        if let Some(cur) = raw.get("currency").and_then(|v| v.as_object()) {
            if let Some(f) = cur.get("from").and_then(|v| v.as_str()) {
                if let Ok(code) = parse_iso_code(f) {
                    st.cur_from = code;
                }
            }
            if let Some(t) = cur.get("to").and_then(|v| v.as_str()) {
                if let Ok(code) = parse_iso_code(t) {
                    st.cur_to = code;
                }
            }
        }
        if let Some(dt) = raw.get("dock_tab").and_then(|v| v.as_str()) {
            if dt == "history" || dt == "memory" {
                st.dock_tab = dt.to_string();
            }
        }
        if let Some(mx) = raw.get("maximized").and_then(|v| v.as_bool()) {
            st.maximized = mx;
        }
        if let Some(g) = raw.get("geometry") {
            if let Ok(arr) = parse_geometry_val(g) {
                st.geometry = Some(arr);
            }
        }
        st.geometry_scale = raw
            .get("geometry_scale")
            .and_then(|v| v.as_f64())
            .filter(|v| (0.5..=8.0).contains(v))
            .map(|v| v as f32);
        if let Some(sz) = raw.get("sizes").and_then(|v| v.as_object()) {
            for (m, v) in sz {
                if MODES.contains(&m.as_str()) {
                    if let Some(arr) = v.as_array() {
                        // `[w, h]` at the file's `geometry_scale`, or `[w, h, scale]`.
                        let own = match arr.get(2) {
                            None => Some(st.geometry_scale),
                            Some(v) => v.as_f64().filter(|v| (0.5..=8.0).contains(v)).map(|v| Some(v as f32)),
                        };
                        if let (2..=3, Some(scale)) = (arr.len(), own) {
                            if let (Some(w), Some(h)) = (arr[0].as_i64(), arr[1].as_i64()) {
                                // Same bound as `geometry`: a huge value must not wrap in `as i32`.
                                if (1..=100_000).contains(&w) && (1..=100_000).contains(&h) {
                                    st.sizes.insert(m.clone(), ScaledSize::new(w as i32, h as i32, scale));
                                }
                            }
                        }
                    }
                }
            }
        }
        st.raw_baseline = raw;
        st
    }

    /// The restore rectangle for a window at `scale`: the saved place as it is (a screen position),
    /// the saved size converted from the scale it was measured at.
    pub fn geometry_at(&self, scale: f32) -> Option<[i32; 4]> {
        let [x, y, w, h] = self.geometry?;
        let (w, h) = ScaledSize::new(w, h, self.geometry_scale).at(scale);
        Some([x, y, w, h])
    }

    /// Remember the normal window `rect`, whose size was measured at `scale` (the scale the window
    /// had when it was last normal, not necessarily the one it has now). A size that is just the
    /// stored one converted keeps the stored px and scale, so nothing drifts.
    pub fn set_geometry(&mut self, rect: [i32; 4], scale: f32) {
        let [x, y, w, h] = rect;
        if let Some([_, _, ow, oh]) = self.geometry {
            let old = ScaledSize::new(ow, oh, self.geometry_scale);
            if old.at(scale) == (w, h) {
                self.geometry = Some([x, y, ow, oh]);
                return;
            }
        }
        self.geometry = Some(rect);
        self.geometry_scale = Some(scale);
    }

    /// The size of `mode` at `scale`.
    pub fn size_at(&self, mode: &str, scale: f32) -> Option<(i32, i32)> {
        self.sizes.get(mode).map(|s| s.at(scale))
    }

    /// Remember the size of `mode`, measured at `scale`; a size that is the stored one converted
    /// keeps the stored px and scale.
    pub fn remember_size(&mut self, mode: &str, size: (i32, i32), scale: f32) {
        if self.sizes.get(mode).is_some_and(|s| s.at(scale) == size) {
            return;
        }
        self.sizes.insert(mode.to_string(), ScaledSize::new(size.0, size.1, Some(scale)));
    }

    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("mode".into(), json!(self.mode));
        m.insert("theme".into(), json!(self.theme));
        m.insert("category".into(), json!(self.category));
        if !self.units.is_empty() {
            let mut u = Map::new();
            for (k, (a, b)) in &self.units {
                u.insert(k.clone(), json!([a, b]));
            }
            m.insert("units".into(), Value::Object(u));
        }
        m.insert(
            "programmer".into(),
            json!({
                "word": self.prog_word,
                "base": self.prog_base,
                "shift": self.prog_shift,
                "layout": self.prog_layout,
            }),
        );
        m.insert("scientific".into(), json!({ "angle": self.sci_angle }));
        m.insert(
            "currency".into(),
            json!({ "from": self.cur_from, "to": self.cur_to }),
        );
        let mut sz = Map::new();
        for (k, v) in &self.sizes {
            let same = match (v.scale, self.geometry_scale) {
                (Some(a), Some(b)) => (a - b).abs() < 0.001,
                (a, b) => a.is_none() && b.is_none(),
            };
            match v.scale.filter(|_| !same) {
                Some(sc) => sz.insert(k.clone(), json!([v.w, v.h, sc])),
                None => sz.insert(k.clone(), json!([v.w, v.h])),
            };
        }
        m.insert("sizes".into(), Value::Object(sz));
        m.insert(
            "geometry".into(),
            match self.geometry {
                Some([x, y, w, h]) => json!([x, y, w, h]),
                None => Value::Null,
            },
        );
        if let Some(sc) = self.geometry_scale {
            m.insert("geometry_scale".into(), json!(sc));
        }
        m.insert("maximized".into(), json!(self.maximized));
        m.insert("dock_tab".into(), json!(self.dock_tab));
        m
    }

    pub fn save_to(&mut self, path: &Path) {
        let now = self.to_map();
        if config::read_checked(path).is_err() {
            let _ = config::atomic_write_json(path, &now);
            self.raw_baseline = now;
            return;
        }
        let mut changes = BTreeMap::new();
        collect_leaf_diffs(&now, &self.raw_baseline, "", &mut changes);
        if !changes.is_empty() {
            let mut map = Map::new();
            for (k, v) in changes {
                map.insert(k, v);
            }
            let _ = config::merge_write(path, &map, &[], true);
        }
        self.raw_baseline = now;
    }

    pub fn save_key(path: &Path, key: &str, val: Value) {
        let mut map = Map::new();
        map.insert(key.to_string(), val);
        let _ = config::merge_write(path, &map, &[], true);
    }
}

fn collect_leaf_diffs(
    now: &Map<String, Value>,
    old: &Map<String, Value>,
    prefix: &str,
    out: &mut BTreeMap<String, Value>,
) {
    for (k, v) in now {
        let full = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        if let Value::Object(sub) = v {
            if matches!(k.as_str(), "programmer" | "units" | "scientific" | "currency") && !sub.is_empty() {
                let old_sub = old
                    .get(k)
                    .and_then(|o| o.as_object())
                    .cloned()
                    .unwrap_or_default();
                collect_leaf_diffs(sub, &old_sub, &full, out);
                continue;
            }
        }
        if old.get(k) != Some(v) {
            out.insert(full, v.clone());
        }
    }
}

pub fn match_choice<'a>(val: &str, choices: &[&'a str]) -> Option<&'a str> {
    let low = val.trim().to_ascii_lowercase();
    choices
        .iter()
        .copied()
        .find(|c| c.to_ascii_lowercase() == low)
}

pub fn parse_iso_code(s: &str) -> Result<String, String> {
    let t = s.trim();
    if t.len() == 3 && t.bytes().all(|b| b.is_ascii_alphabetic()) {
        Ok(t.to_ascii_uppercase())
    } else {
        Err("needs a three-letter currency code (UAH, USD, EUR ...)".into())
    }
}

pub fn parse_geometry_val(v: &Value) -> Result<[i32; 4], String> {
    let nums: Vec<i64> = match v {
        Value::Array(arr) => {
            let mut out = Vec::new();
            for item in arr {
                if item.is_boolean() {
                    return Err("needs x,y,w,h (whole numbers)".into());
                }
                let n = item
                    .as_i64()
                    .ok_or_else(|| "needs x,y,w,h (whole numbers)".to_string())?;
                out.push(n);
            }
            out
        }
        Value::String(s) => {
            let clean = s.trim().trim_start_matches('[').trim_end_matches(']');
            let mut out = Vec::new();
            for p in clean.replace(' ', ",").split(',') {
                if p.is_empty() {
                    continue;
                }
                let n = p
                    .parse::<i64>()
                    .map_err(|_| "needs x,y,w,h (whole numbers)".to_string())?;
                out.push(n);
            }
            out
        }
        _ => return Err("needs x,y,w,h (whole numbers)".into()),
    };
    if nums.len() != 4
        || nums[2] <= 0
        || nums[3] <= 0
        || nums.iter().any(|&n| n.abs() > 100_000)
    {
        return Err("needs x,y,w,h with w and h above 0".into());
    }
    Ok([
        nums[0] as i32,
        nums[1] as i32,
        nums[2] as i32,
        nums[3] as i32,
    ])
}

pub fn parse_bool_val(v: &Value) -> Result<bool, String> {
    match v {
        Value::Bool(b) => Ok(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err("needs on/off (or true/false)".into()),
        },
        _ => Err("needs on/off (or true/false)".into()),
    }
}

/// Validate a canonical setting key + value (matching `hooks.py` 1:1).
pub fn validate_setting(key: &str, raw: &Value) -> Result<Value, String> {
    let as_str = |v: &Value| -> Option<String> {
        v.as_str().map(|s| s.to_string())
    };
    match key {
        "mode" => {
            let s = as_str(raw).ok_or_else(|| format!("must be one of: {}", MODES.join(", ")))?;
            let c = match_choice(&s, &MODES)
                .ok_or_else(|| format!("must be one of: {}", MODES.join(", ")))?;
            Ok(json!(c))
        }
        "theme" => {
            let s = as_str(raw).ok_or_else(|| format!("must be one of: {}", THEMES.join(", ")))?;
            let c = match_choice(&s, &THEMES)
                .ok_or_else(|| format!("must be one of: {}", THEMES.join(", ")))?;
            Ok(json!(c))
        }
        "currency.from" | "currency.to" => {
            let s = as_str(raw)
                .ok_or_else(|| "needs a three-letter currency code (UAH, USD, EUR ...)".to_string())?;
            Ok(json!(parse_iso_code(&s)?))
        }
        "scientific.angle" => {
            let s = as_str(raw).ok_or_else(|| format!("must be one of: {}", ANGLES.join(", ")))?;
            let c = match_choice(&s, &ANGLES)
                .ok_or_else(|| format!("must be one of: {}", ANGLES.join(", ")))?;
            Ok(json!(c))
        }
        "category" => {
            let s =
                as_str(raw).ok_or_else(|| format!("must be one of: {}", CATEGORIES.join(", ")))?;
            let c = match_choice(&s, &CATEGORIES)
                .ok_or_else(|| format!("must be one of: {}", CATEGORIES.join(", ")))?;
            Ok(json!(c))
        }
        "programmer.word" => {
            let s =
                as_str(raw).ok_or_else(|| format!("must be one of: {}", WORD_ORDER.join(", ")))?;
            let c = match_choice(&s, &WORD_ORDER)
                .ok_or_else(|| format!("must be one of: {}", WORD_ORDER.join(", ")))?;
            Ok(json!(c))
        }
        "programmer.base" => {
            let s =
                as_str(raw).ok_or_else(|| format!("must be one of: {}", BASE_ORDER.join(", ")))?;
            let c = match_choice(&s, &BASE_ORDER)
                .ok_or_else(|| format!("must be one of: {}", BASE_ORDER.join(", ")))?;
            Ok(json!(c))
        }
        "programmer.shift" => {
            let s =
                as_str(raw).ok_or_else(|| format!("must be one of: {}", SHIFT_MODES.join(", ")))?;
            let c = match_choice(&s, &SHIFT_MODES)
                .ok_or_else(|| format!("must be one of: {}", SHIFT_MODES.join(", ")))?;
            Ok(json!(c))
        }
        "programmer.layout" => {
            let s = as_str(raw)
                .ok_or_else(|| format!("must be one of: {}", PROG_LAYOUTS.join(", ")))?;
            let c = match_choice(&s, &PROG_LAYOUTS)
                .ok_or_else(|| format!("must be one of: {}", PROG_LAYOUTS.join(", ")))?;
            Ok(json!(c))
        }
        "dock_tab" => {
            let s = as_str(raw).ok_or_else(|| "must be one of: history, memory".to_string())?;
            let c = match_choice(&s, &["history", "memory"])
                .ok_or_else(|| "must be one of: history, memory".to_string())?;
            Ok(json!(c))
        }
        "maximized" => Ok(json!(parse_bool_val(raw)?)),
        "geometry" => {
            let g = parse_geometry_val(raw)?;
            Ok(json!(g))
        }
        _ => Err(format!("unknown key: {key}")),
    }
}

pub fn build_key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert("mode", KeySpec::word("standard", &MODES, "the open mode"));
    t.insert("theme", KeySpec::word("auto", &THEMES, "color theme (auto = follow shell, light = White, dark = Dark)"));
    t.insert("currency.from", KeySpec::text("UAH", 3, false, "Currency: the 'from' currency (ISO code)"));
    t.insert("currency.to", KeySpec::text("USD", 3, false, "Currency: the 'to' currency (ISO code)"));
    t.insert("scientific.angle", KeySpec::word("DEG", &ANGLES, "Scientific angle unit"));
    t.insert("category", KeySpec::word("Length", &CATEGORIES, "converter category"));
    t.insert("programmer.word", KeySpec::word("QWORD", &WORD_ORDER, "Programmer word size"));
    t.insert("programmer.base", KeySpec::word("DEC", &BASE_ORDER, "Programmer input base"));
    t.insert("programmer.shift", KeySpec::word("arithmetic", &SHIFT_MODES, "Programmer bit shift mode"));
    t.insert("programmer.layout", KeySpec::word("auto", &PROG_LAYOUTS, "Programmer layout (auto = by width)"));
    t.insert("dock_tab", KeySpec::word("history", &["history", "memory"], "tab of the docked side panel"));
    t.insert("maximized", KeySpec::bool(false, "window maximised"));
    t.insert("geometry", KeySpec::text("", 64, true, "window place and size (device px; frame x, y, client w, h)"));
    t
}

pub fn theme_status_fields() -> Map<String, Value> {
    theme::status_fields(ThemeTarget::Apps)
}

pub fn get_effective_from_map(map: &Map<String, Value>, key: &str) -> Option<Value> {
    let default = match key {
        "mode" => json!("standard"),
        "theme" => json!("auto"),
        "currency.from" => json!("UAH"),
        "currency.to" => json!("USD"),
        "scientific.angle" => json!("DEG"),
        "category" => json!("Length"),
        "programmer.word" => json!("QWORD"),
        "programmer.base" => json!("DEC"),
        "programmer.shift" => json!("arithmetic"),
        "programmer.layout" => json!("auto"),
        "dock_tab" => json!("history"),
        "maximized" => json!(false),
        "geometry" => Value::Null,
        _ => return None,
    };
    let stored = config::get_in(map, key);
    match stored {
        Some(v) => validate_setting(key, v).ok().or(Some(default)),
        None => Some(default),
    }
}

pub fn all_effective_settings(map: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for key in [
        "mode",
        "theme",
        "currency.from",
        "currency.to",
        "scientific.angle",
        "category",
        "programmer.word",
        "programmer.base",
        "programmer.shift",
        "programmer.layout",
        "dock_tab",
        "maximized",
        "geometry",
    ] {
        if let Some(v) = get_effective_from_map(map, key) {
            out.insert(key.to_string(), v);
        }
    }
    out
}

pub fn wants_hook(args: &[String]) -> bool {
    args.iter()
        .any(|a| matches!(a.as_str(), "--status" | "--get" | "--set" | "--keys"))
}
