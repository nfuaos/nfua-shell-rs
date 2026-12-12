//! App settings (`~/.config/nfua/bench/settings.json`) through `nfua_common_rs::cli`.

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::{config, i18n, paths};
use serde_json::{Map, Value};
use std::path::PathBuf;

pub const APP: &str = "nfua-bench";
pub const CFG_APP: &str = "bench";
pub const DATA_APP: &str = "bench";
pub const DISPLAY_NAME: &str = "NFUA Performance Index";
pub const INDEX_VERSION: &str = "NFUA-IDX v3.0";
pub const SEASON: &str = "Season 2026";
pub const VERSION: &str = "0.3.0";

pub fn keys() -> KeyTable {
    let mut kt = KeyTable::new();
    kt.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "light", "dark"],
            i18n::tr("look: follow the apps setting, or light / dark"),
        ),
    );
    kt.insert(
        "quick_default",
        KeySpec::bool(false, "default UI run button to quick (~2 s) mode"),
    );
    kt.insert(
        "display_handle",
        KeySpec::text(
            "",
            32,
            true,
            "optional display handle for opt-in leaderboard submissions",
        ),
    );
    kt
}

pub fn path() -> PathBuf {
    paths::config_dir(CFG_APP)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Config).join("nfua").join(CFG_APP))
        .join("settings.json")
}

pub fn load() -> Map<String, Value> {
    let kt = keys();
    kt.effective(&config::read(&path()))
}

pub fn load_theme() -> String {
    load()
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("follow")
        .to_string()
}

pub fn load_display_handle() -> String {
    load()
        .get("display_handle")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub fn save(changes: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let kt = keys();
    let parsed = kt.parse_many(changes)?;
    let p = path();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    config::merge_write(&p, &parsed, &[], true).map_err(|e| e.to_string())?;
    Ok(parsed)
}
