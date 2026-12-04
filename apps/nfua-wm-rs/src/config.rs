//! `~/.config/nfua/wm/config.json`: key table, defaults and the typed view the WM uses.

use crate::composite::Choice;
use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::paths;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// `WM_CLASS` names of windows that flicker when shown through Present on the NVIDIA driver and
/// stay still with plain copies (the Epic Games Launcher's CEF window). Only `auto` follows this.
pub const COPY_ON_NVIDIA_CLASSES: &[&str] = &["EpicGamesLauncher", "epicgameslauncher"];

/// True when the NVIDIA kernel driver is loaded under `root` (`/` live, a temp dir in tests).
pub fn nvidia_driver_loaded(root: &Path) -> bool {
    root.join("proc/driver/nvidia/version").exists() || root.join("sys/module/nvidia").is_dir()
}

/// How keyboard focus follows the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusMode {
    /// Focus and raise on click.
    Click,
    /// Focus follows the pointer, a click still raises.
    Sloppy,
}

/// Typed settings, always valid (bad stored values fall back to their defaults).
#[derive(Debug, Clone, PartialEq)]
pub struct WmConfig {
    pub focus_mode: FocusMode,
    /// Title bar height in logical px, top border included.
    pub titlebar_height: i32,
    /// Find frame-synced clients with an embedded full-size child by their protocols and redirect them.
    pub selective_composite_auto: bool,
    /// `WM_CLASS` names that are redirected as well.
    pub selective_composite_classes: Vec<String>,
    /// How redirected windows get to the screen.
    pub composite_backend: Choice,
    pub workspaces: u32,
    /// Half, quarter and maximize zones at the screen edges while dragging.
    pub edge_snap: bool,
    /// Reach of the glue at the left and right workarea borders in logical px, 0 = off.
    pub edge_magnet_px: i32,
    /// Reopen windows where they were closed.
    pub window_memory: bool,
    /// Passive root key grabs (close, snap, desktops, window menu).
    pub key_bindings: bool,
    /// Raw input watcher for the security window and the lone Super tap.
    pub raw_input_hooks: bool,
}

pub fn path() -> PathBuf {
    paths::config_dir("wm")
        .unwrap_or_else(|_| PathBuf::from("wm"))
        .join("config.json")
}

pub fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "focus_mode",
        KeySpec::word("click", &["click", "sloppy"], "click = focus on click, sloppy = focus follows the pointer"),
    );
    t.insert(
        "titlebar_height",
        KeySpec::int(31, 20, 64, "title bar height in logical px, top border included"),
    );
    t.insert(
        "selective_composite_classes",
        KeySpec::Names {
            default: vec![],
            most: 64,
            max_len: 128,
            help: "window classes that get per-window redirection on top of the automatic detection".into(),
        },
    );
    t.insert(
        "selective_composite_auto",
        KeySpec::bool(true, "redirect frame-synced windows with an embedded full-size child, never fullscreen ones"),
    );
    t.insert(
        "selective_composite_backend",
        KeySpec::word(
            "auto",
            &["auto", "glx", "copy", "present"],
            "how redirected windows are shown: auto = present where it works, else copy (copy for the Epic Games \
             Launcher on NVIDIA); present = changed area at \
             the vertical blank; copy = changed area at once; glx = whole window through OpenGL, else copy",
        ),
    );
    t.insert("workspaces", KeySpec::int(4, 1, 16, "number of virtual desktops"));
    t.insert("edge_snap", KeySpec::bool(true, "snap windows dragged to a screen edge or corner"));
    t.insert(
        "edge_magnet_px",
        KeySpec::int(
            12, 0, 100,
            "logical px within which a moved window sticks to the left and right screen edge, 0 = off",
        ),
    );
    t.insert("window_memory", KeySpec::bool(true, "reopen windows at their last position and size"));
    // Both reach outside the managed windows, so a test harness has to ask for them.
    let live = !paths::in_test();
    t.insert("key_bindings", KeySpec::bool(live, "window keys: close, snap, desktops, window menu"));
    t.insert(
        "raw_input_hooks",
        KeySpec::bool(live, "the lone Super tap, also over fullscreen programs (Ctrl+Alt+Del always works)"),
    );
    t
}

impl WmConfig {
    pub fn from_map(raw: &Map<String, Value>) -> Self {
        let eff = key_table().effective(raw);
        let int = |k: &str, d: i64| eff.get(k).and_then(Value::as_i64).unwrap_or(d);
        let on = |k: &str| eff.get(k).and_then(Value::as_bool).unwrap_or(false);
        Self {
            focus_mode: match eff.get("focus_mode").and_then(Value::as_str) {
                Some("sloppy") => FocusMode::Sloppy,
                _ => FocusMode::Click,
            },
            titlebar_height: int("titlebar_height", 31) as i32,
            selective_composite_classes: eff
                .get("selective_composite_classes")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default(),
            selective_composite_auto: on("selective_composite_auto"),
            composite_backend: match eff.get("selective_composite_backend").and_then(Value::as_str) {
                Some("glx") => Choice::Glx,
                Some("copy") => Choice::Copy,
                Some("present") => Choice::Present,
                _ => Choice::Auto,
            },
            workspaces: int("workspaces", 4) as u32,
            edge_snap: on("edge_snap"),
            edge_magnet_px: int("edge_magnet_px", 12) as i32,
            window_memory: on("window_memory"),
            key_bindings: on("key_bindings"),
            raw_input_hooks: on("raw_input_hooks"),
        }
    }

    /// True when either half of `WM_CLASS` is listed (case-insensitive).
    pub fn wants_composite(&self, instance: &str, class: &str) -> bool {
        self.selective_composite_classes
            .iter()
            .any(|c| c.eq_ignore_ascii_case(instance) || c.eq_ignore_ascii_case(class))
    }
}

impl WmConfig {
    /// `auto` asks for plain copies instead of Present: the window is one of
    /// [`COPY_ON_NVIDIA_CLASSES`] and the NVIDIA driver is loaded. An explicit backend always wins.
    pub fn prefers_copy(&self, instance: &str, class: &str, nvidia: bool) -> bool {
        self.composite_backend == Choice::Auto
            && nvidia
            && COPY_ON_NVIDIA_CLASSES
                .iter()
                .any(|c| c.eq_ignore_ascii_case(instance) || c.eq_ignore_ascii_case(class))
    }
}

impl Default for WmConfig {
    fn default() -> Self {
        Self::from_map(&Map::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn defaults_are_the_documented_ones() {
        let c = WmConfig::default();
        assert_eq!(c.focus_mode, FocusMode::Click);
        assert_eq!(c.titlebar_height, 31);
        assert_eq!(c.workspaces, 4);
        assert!(c.selective_composite_classes.is_empty(), "no built-in application names");
        assert_eq!(c.composite_backend, Choice::Auto);
        assert!(c.selective_composite_auto && c.edge_snap && c.window_memory);
        assert_eq!(c.edge_magnet_px, 12);
    }

    #[test]
    fn stored_values_win_and_bad_ones_fall_back() {
        let c = WmConfig::from_map(&map(json!({
            "focus_mode": "sloppy", "titlebar_height": 40, "workspaces": 999,
            "selective_composite_classes": ["demo"],
        })));
        assert_eq!(c.focus_mode, FocusMode::Sloppy);
        assert_eq!(c.titlebar_height, 40);
        assert_eq!(c.workspaces, 4);
        assert!(c.wants_composite("DEMO", "x"));
        assert!(c.wants_composite("x", "Demo"));
        assert!(!c.wants_composite("x", "demo2"));
    }

    #[test]
    fn the_composite_backend_is_one_of_four_words() {
        let of = |v: &str| WmConfig::from_map(&map(json!({"selective_composite_backend": v}))).composite_backend;
        let words = ["auto", "glx", "copy", "present", "vulkan"];
        assert_eq!(words.map(of), [Choice::Auto, Choice::Glx, Choice::Copy, Choice::Present, Choice::Auto]);
    }

    #[test]
    fn auto_copies_the_epic_launcher_on_nvidia_only() {
        let auto = WmConfig::default();
        assert!(auto.prefers_copy("epicgameslauncher", "EpicGamesLauncher", true));
        assert!(auto.prefers_copy("x", "EPICGAMESLAUNCHER", true));
        assert!(!auto.prefers_copy("epicgameslauncher", "EpicGamesLauncher", false), "other drivers keep present");
        assert!(!auto.prefers_copy("steam", "Steam", true), "other windows keep present");
        for word in ["glx", "copy", "present"] {
            let c = WmConfig::from_map(&map(json!({"selective_composite_backend": word})));
            assert!(!c.prefers_copy("epicgameslauncher", "EpicGamesLauncher", true), "{word} is the user's choice");
        }
    }

    #[test]
    fn the_nvidia_driver_is_found_under_a_root() {
        let root = std::env::temp_dir().join(format!("nfua-wm-nvidia-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(!nvidia_driver_loaded(&root));
        std::fs::create_dir_all(root.join("proc/driver/nvidia")).unwrap();
        std::fs::write(root.join("proc/driver/nvidia/version"), "NVRM version: test\n").unwrap();
        assert!(nvidia_driver_loaded(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn key_table_rejects_out_of_range() {
        let t = key_table();
        assert!(t.parse("workspaces", &json!("17")).is_err());
        assert!(t.parse("focus_mode", &json!("hover")).is_err());
        assert_eq!(t.parse("titlebar_height", &json!("36")).unwrap(), json!(36));
        assert_eq!(t.names().len(), 11);
    }

    #[test]
    fn the_edge_magnet_takes_zero_and_refuses_nonsense() {
        let of = |v: Value| WmConfig::from_map(&map(json!({"edge_magnet_px": v}))).edge_magnet_px;
        assert_eq!([of(json!(0)), of(json!(20)), of(json!(-1)), of(json!(101)), of(json!("x"))], [0, 20, 12, 12, 12]);
        let t = key_table();
        assert_eq!(t.parse("edge_magnet_px", &json!("0")).unwrap(), json!(0));
        assert!(t.parse("edge_magnet_px", &json!("-1")).is_err());
        assert!(t.parse("edge_magnet_px", &json!("101")).is_err());
    }
}
