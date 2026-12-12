//! User config (`~/.config/nfua/dispatcher/config.json`), per-app rules and
//! self-learned profiles (`profiles.json`). Missing or broken files fall back to defaults.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use nfua_common_rs::paths;

/// Manual per-executable rule. Rules always win over learned profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    /// Always a game: pinned to the game lane.
    Game,
    /// Always background clutter: evicted to the background lane while gaming.
    Background,
    /// A game that always gets all cores (never locked to one CCD).
    All,
    /// Never touched.
    Ignore,
}

impl Rule {
    pub fn parse(s: &str) -> Option<Rule> {
        match s.trim().to_ascii_lowercase().as_str() {
            "game" => Some(Rule::Game),
            "background" | "bg" => Some(Rule::Background),
            "all" | "all-cores" | "all_cores" => Some(Rule::All),
            "ignore" | "none" => Some(Rule::Ignore),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Rule::Game => "game",
            Rule::Background => "background",
            Rule::All => "all",
            Rule::Ignore => "ignore",
        }
    }
}

/// Normalise an executable name for rule / profile lookup (basename, lowercase).
pub fn exe_key(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    base.trim().to_ascii_lowercase()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub interval_ms: u64,
    pub spill_high_pct: f64,
    pub spill_low_pct: f64,
    pub spill_up_ticks: u32,
    pub spill_down_ticks: u32,
    /// How much to lower a game's nice value (clamped to what the system allows).
    pub game_nice_boost: i32,
    /// How much to raise evicted background apps' nice value (only when reversible).
    pub bg_nice: i32,
    /// Evict background clutter to the background lane while gaming.
    pub evict_background: bool,
    /// Single-CCD CPUs: physical cores reserved for background work (0-2).
    pub single_ccd_reserve: usize,
    /// Use the active fullscreen X11 window as a game signal.
    pub fullscreen_detect: bool,
    pub rules: BTreeMap<String, Rule>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            interval_ms: 500,
            spill_high_pct: 85.0,
            spill_low_pct: 65.0,
            spill_up_ticks: 2,
            spill_down_ticks: 3,
            game_nice_boost: 5,
            bg_nice: 5,
            evict_background: true,
            single_ccd_reserve: 0,
            fullscreen_detect: true,
            rules: BTreeMap::new(),
        }
    }
}

impl Config {
    pub fn rule_for(&self, names: &[&str]) -> Option<Rule> {
        names.iter().find_map(|n| self.rules.get(&exe_key(n)).copied())
    }
    /// Clamp nonsense values from hand-edited files.
    pub fn sanitize(&mut self) {
        self.interval_ms = self.interval_ms.clamp(100, 10_000);
        self.spill_high_pct = self.spill_high_pct.clamp(10.0, 100.0);
        self.spill_low_pct = self.spill_low_pct.clamp(0.0, self.spill_high_pct);
        self.spill_up_ticks = self.spill_up_ticks.max(1);
        self.spill_down_ticks = self.spill_down_ticks.max(1);
        self.game_nice_boost = self.game_nice_boost.clamp(0, 10);
        self.bg_nice = self.bg_nice.clamp(0, 10);
        self.single_ccd_reserve = self.single_ccd_reserve.min(2);
        self.rules = std::mem::take(&mut self.rules)
            .into_iter()
            .map(|(k, v)| (exe_key(&k), v))
            .filter(|(k, _)| !k.is_empty())
            .collect();
    }
}

/// Learned hint for one executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Hint {
    #[default]
    PreferSingleCcd,
    PreferAllCores,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub gaming_seconds: f64,
    pub saturated_seconds: f64,
    pub peak_threads: usize,
    pub peak_cpu_pct: f64,
    pub spill_count: u64,
    pub sessions: u64,
    pub hint: Hint,
}

/// Minimum observed time before a hint switches to all cores.
pub const LEARN_MIN_SECONDS: f64 = 60.0;
/// Share of the runtime spent saturated that makes an app prefer all cores.
pub const LEARN_SATURATED_SHARE: f64 = 0.70;

impl Profile {
    pub fn relearn(&mut self) {
        self.hint = if self.gaming_seconds >= LEARN_MIN_SECONDS
            && self.saturated_seconds > LEARN_SATURATED_SHARE * self.gaming_seconds
        {
            Hint::PreferAllCores
        } else {
            Hint::PreferSingleCcd
        };
    }
}

pub type Profiles = BTreeMap<String, Profile>;

// ------------------------------------------------------------------ paths & IO

/// `~/.config/nfua/dispatcher` (override: `NFUA_DISPATCHER_CONFIG_DIR`).
pub fn config_dir() -> PathBuf {
    if let Some(d) = env::var_os("NFUA_DISPATCHER_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(d);
    }
    paths::xdg_base(paths::XdgKind::Config).join("nfua").join("dispatcher")
}

/// `$XDG_RUNTIME_DIR/nfua-dispatcher` or `/tmp/nfua-dispatcher-<uid>`
/// (override: `NFUA_DISPATCHER_RUNTIME_DIR`).
pub fn runtime_dir() -> PathBuf {
    if let Some(d) = env::var_os("NFUA_DISPATCHER_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(d);
    }
    match env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d).join("nfua-dispatcher"),
        None => PathBuf::from(format!("/tmp/nfua-dispatcher-{}", paths::effective_uid())),
    }
}

pub fn state_path() -> PathBuf {
    runtime_dir().join("state.json")
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Atomic write: private temp file + fsync + rename.
pub fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent"))?;
    fs::create_dir_all(dir)?;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    let tmp = dir.join(format!(
        ".{}.tmp{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    {
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

pub fn load_config_from(dir: &Path) -> Config {
    let mut c: Config = read_json(&dir.join("config.json"));
    c.sanitize();
    c
}

pub fn save_config_to(dir: &Path, cfg: &Config) -> io::Result<()> {
    let text = serde_json::to_string_pretty(cfg).map_err(io::Error::other)?;
    write_atomic(&dir.join("config.json"), &(text + "\n"))
}

pub fn load_profiles_from(dir: &Path) -> Profiles {
    read_json(&dir.join("profiles.json"))
}

pub fn save_profiles_to(dir: &Path, p: &Profiles) -> io::Result<()> {
    let text = serde_json::to_string_pretty(p).map_err(io::Error::other)?;
    write_atomic(&dir.join("profiles.json"), &(text + "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::testfs::TempTree;

    #[test]
    fn rule_parse_and_keys() {
        assert_eq!(Rule::parse("GAME"), Some(Rule::Game));
        assert_eq!(Rule::parse("all"), Some(Rule::All));
        assert_eq!(Rule::parse("nope"), None);
        assert_eq!(exe_key("C:\\Games\\Overwatch.exe"), "overwatch.exe");
        assert_eq!(exe_key("/opt/x/Game.x86_64"), "game.x86_64");
    }

    #[test]
    fn config_roundtrip_and_sanitize() {
        let t = TempTree::new("cfg");
        let mut c = Config::default();
        c.rules.insert("Overwatch.exe".into(), Rule::Game);
        c.spill_low_pct = 99.0;
        save_config_to(&t.root, &c).unwrap();
        let back = load_config_from(&t.root);
        assert_eq!(back.rules.get("overwatch.exe"), Some(&Rule::Game));
        assert_eq!(back.spill_low_pct, back.spill_high_pct);
        assert_eq!(back.rule_for(&["x", "OVERWATCH.EXE"]), Some(Rule::Game));
        // Broken file → defaults.
        fs::write(t.root.join("config.json"), "{broken").unwrap();
        assert_eq!(load_config_from(&t.root).interval_ms, 500);
    }

    #[test]
    fn profile_learning_threshold() {
        let mut p = Profile { gaming_seconds: 100.0, saturated_seconds: 75.0, ..Default::default() };
        p.relearn();
        assert_eq!(p.hint, Hint::PreferAllCores);
        p.saturated_seconds = 50.0;
        p.relearn();
        assert_eq!(p.hint, Hint::PreferSingleCcd);
        let mut short = Profile { gaming_seconds: 10.0, saturated_seconds: 10.0, ..Default::default() };
        short.relearn();
        assert_eq!(short.hint, Hint::PreferSingleCcd, "too little data");
    }
}
