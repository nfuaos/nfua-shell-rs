//! Paths, setting keys and the typed view of `~/.config/nfua/session/config.json`.

use std::path::PathBuf;

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};

use crate::inputprefs;
use crate::keyrepeat::KeyRepeat;

/// Program name used in messages, the socket name and `--status`.
pub const APP: &str = "nfua-sessiond";

/// `~/.config/nfua/session`.
pub fn session_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join(paths::ROOT)
        .join("session")
}

pub fn config_file() -> PathBuf {
    session_dir().join("config.json")
}

pub fn hotkeys_file() -> PathBuf {
    session_dir().join("hotkeys.json")
}

/// `$XDG_RUNTIME_DIR/nfua-sessiond.sock`.
pub fn socket_path() -> PathBuf {
    paths::runtime_dir().join("nfua-sessiond.sock")
}

/// Keyboard shortcut file of the previous desktop, read once when `hotkeys.json` is missing.
pub fn legacy_shortcuts_xml() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("xfce4/xfconf/xfce-perchannel-xml/xfce4-keyboard-shortcuts.xml")
}

/// Every setting `--get` / `--set` / `--keys` knows.
pub fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert("xsettings", KeySpec::bool(true, "publish XSETTINGS and RESOURCE_MANAGER"));
    t.insert("gtk_theme", KeySpec::text("", 120, true, "widget theme; empty = follow theme.json"));
    t.insert("gtk_theme_light", KeySpec::text("Adwaita", 120, false, "widget theme in light mode"));
    t.insert("gtk_theme_dark", KeySpec::text("Adwaita-dark", 120, false, "widget theme in dark mode"));
    t.insert("icon_theme", KeySpec::text("", 120, true, "icon theme; empty = follow theme.json"));
    t.insert("icon_theme_light", KeySpec::text("hicolor", 120, false, "icon theme in light mode"));
    t.insert("icon_theme_dark", KeySpec::text("hicolor", 120, false, "icon theme in dark mode"));
    t.insert("cursor_theme", KeySpec::text("NFUA-Cursors", 120, false, "mouse pointer theme"));
    t.insert("cursor_size", KeySpec::int(0, 0, 256, "pointer size in pixels; 0 = 32 x scale"));
    t.insert("font_name", KeySpec::text("", 120, true, "UI font with size; empty = the shell's UI font role at 10"));
    t.insert("xft_dpi", KeySpec::int(0, 0, 768, "font DPI; 0 = from scale.json"));
    t.insert("xft_hinting", KeySpec::word("auto", &["auto", "on", "off"], "glyph hinting"));
    t.insert(
        "xft_hint_style",
        KeySpec::word(
            "auto",
            &["auto", "hintnone", "hintslight", "hintmedium", "hintfull"],
            "hint style; auto = from fonts.json",
        ),
    );
    t.insert(
        "xft_rgba",
        KeySpec::word("none", &["none", "rgb", "bgr", "vrgb", "vbgr"], "subpixel order"),
    );
    t.insert("animations", KeySpec::bool(true, "toolkit animations"));
    t.insert("hotkeys", KeySpec::bool(true, "grab the global hotkeys"));
    t.insert("key_repeat_delay", KeySpec::int(0, 0, 5000, "ms before a held key repeats, e.g. 250; 0 = leave as it is"));
    t.insert("key_repeat_rate", KeySpec::int(0, 0, 250, "repeats per second of a held key, e.g. 40; 0 = leave as it is"));
    inputprefs::add_keys(&mut t);
    crate::accessx::add_keys(&mut t);
    t.insert("import_legacy_hotkeys", KeySpec::bool(true, "import old shortcuts once when hotkeys.json is missing"));
    t.insert("window_manager", KeySpec::text("", 400, true, "window manager command; empty = automatic (next sign-in)"));
    t.insert("desktop_name", KeySpec::text("NFUA", 60, false, "XDG_CURRENT_DESKTOP when the login did not set it"));
    t.insert("autostart", KeySpec::bool(true, "run XDG autostart entries (next sign-in)"));
    t.insert("autostart_delay_ms", KeySpec::int(500, 0, 60_000, "pause between the shell and autostart"));
    t.insert("wm_wait_ms", KeySpec::int(2000, 0, 30_000, "longest wait for the window manager before the shell starts"));
    t.insert("restart_base_ms", KeySpec::int(500, 10, 60_000, "first pause before a crashed service is started again"));
    t.insert("restart_cap_ms", KeySpec::int(30_000, 10, 600_000, "longest pause between restarts"));
    t.insert("restart_limit", KeySpec::int(8, 0, 1000, "crashes in a row before giving up; 0 = never give up"));
    t.insert("stable_after_ms", KeySpec::int(60_000, 10, 3_600_000, "run time that clears the crash count"));
    t.insert("shutdown_timeout_ms", KeySpec::int(5000, 100, 60_000, "wait after SIGTERM before SIGKILL"));
    let in_file = "a list or object: edit config.json";
    t.insert(
        "services",
        KeySpec::ReadOnly {
            default: json!([]),
            why: in_file.into(),
            help: "changes to the core services: [{name, command, enabled, restart}]".into(),
        },
    );
    t.insert(
        "xsettings_extra",
        KeySpec::ReadOnly {
            default: json!({}),
            why: in_file.into(),
            help: "more XSETTINGS: {\"Area/Name\": number | text | {\"color\": \"#rrggbb\"}}".into(),
        },
    );
    t
}

/// Restart policy of a supervised service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restart {
    /// Non-zero exit or a fatal signal.
    OnFailure,
    Always,
    Never,
}

impl Restart {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "on-failure" => Some(Self::OnFailure),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

/// One entry of the `services` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceOverride {
    pub name: String,
    pub command: Option<String>,
    pub enabled: bool,
    pub restart: Option<Restart>,
}

/// Validated settings with every default filled in.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    values: Map<String, Value>,
    pub services: Vec<ServiceOverride>,
    pub xsettings_extra: Map<String, Value>,
}

impl SessionConfig {
    /// Build from the raw contents of `config.json`.
    pub fn from_map(raw: &Map<String, Value>) -> Self {
        let services = raw
            .get("services")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(parse_override).collect())
            .unwrap_or_default();
        let xsettings_extra = raw
            .get("xsettings_extra")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        Self {
            values: key_table().effective(raw),
            services,
            xsettings_extra,
        }
    }

    pub fn text(&self, key: &str) -> &str {
        self.values.get(key).and_then(Value::as_str).unwrap_or("")
    }

    pub fn flag(&self, key: &str) -> bool {
        self.values.get(key).and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn int(&self, key: &str) -> i64 {
        self.values.get(key).and_then(Value::as_i64).unwrap_or(0)
    }

    pub fn key_repeat(&self) -> KeyRepeat {
        let of = |key| u16::try_from(self.int(key)).unwrap_or(0);
        KeyRepeat { delay: of("key_repeat_delay"), rate: of("key_repeat_rate") }
    }

    pub fn millis(&self, key: &str) -> std::time::Duration {
        std::time::Duration::from_millis(self.int(key).max(0) as u64)
    }
}

fn parse_override(v: &Value) -> Option<ServiceOverride> {
    let name = v.get("name")?.as_str()?.trim();
    if !paths::is_valid_app_name(name) {
        return None;
    }
    Some(ServiceOverride {
        name: name.to_string(),
        command: v
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string),
        enabled: v.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        restart: v.get("restart").and_then(Value::as_str).and_then(Restart::parse),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_overrides() {
        let empty = SessionConfig::from_map(&Map::new());
        assert_eq!(empty.text("cursor_theme"), "NFUA-Cursors");
        assert!(empty.flag("animations"));
        assert_eq!(empty.int("restart_limit"), 8);
        assert!(empty.services.is_empty());
        assert!(!empty.key_repeat().is_set(), "untouched unless asked for");

        let raw = json!({
            "animations": false,
            "cursor_size": 48,
            "xft_rgba": "nonsense",
            "services": [
                {"name": "nfua-osd", "enabled": false},
                {"name": "helper", "command": "helper --run", "restart": "always"},
                {"name": "../bad"},
                {"command": "no name"}
            ]
        });
        let cfg = SessionConfig::from_map(raw.as_object().unwrap());
        assert!(!cfg.flag("animations"));
        assert_eq!(cfg.int("cursor_size"), 48);
        assert_eq!(cfg.text("xft_rgba"), "none");
        assert_eq!(cfg.services.len(), 2);
        assert!(!cfg.services[0].enabled);
        assert_eq!(cfg.services[1].restart, Some(Restart::Always));
    }
}
