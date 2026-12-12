//! AccessX off at sign-in: holding Shift for 8 seconds or tapping it 5 times must not switch on slow or
//! sticky keys in the middle of a game or of typing.
//!
//! At `--start` the XKB controls `ACCESS_X_KEYS` (the keyboard shortcuts themselves), `STICKY_KEYS`,
//! `SLOW_KEYS`, `BOUNCE_KEYS` and `ACCESS_X_TIMEOUT_MASK` are cleared on the core keyboard, in one
//! XKB `SetControls` request on a connection of its own, without any helper program. A control stays as
//! it is when the user switched it on:
//!
//! * `config.json`: `a11y_sticky_keys` / `a11y_slow_keys` / `a11y_bounce_keys` = `on`, and
//!   `a11y_shortcut_keys` = `on` for the shortcuts (and the timeout that goes with them);
//! * otherwise (`auto`) the desktop's accessibility channel, read as files: `StickyKeys`, `SlowKeys`,
//!   `BounceKeys`, `AccessXKeys` = `true` in `xfce4/xfconf/xfce-perchannel-xml/accessibility.xml` below
//!   `$XDG_CONFIG_HOME`, then `$XDG_CONFIG_DIRS`.
//!
//! Runs once; no polling. An X server without XKB is logged and skipped.

use std::path::PathBuf;

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::paths::{self, XdgKind};
use x11rb::protocol::xkb::{self, AXOption, BoolCtrl, Control, VMod};
use x11rb::protocol::xproto::ModMask;

use crate::config::SessionConfig;

const USE_CORE_KEYBOARD: xkb::DeviceSpec = 0x100;
const CHANNEL: &str = "xfce4/xfconf/xfce-perchannel-xml/accessibility.xml";

/// Cleared at sign-in unless the user wants them.
pub const ACCESSX_CLEAR: [BoolCtrl; 5] = [
    BoolCtrl::ACCESS_X_KEYS,
    BoolCtrl::STICKY_KEYS,
    BoolCtrl::SLOW_KEYS,
    BoolCtrl::BOUNCE_KEYS,
    BoolCtrl::ACCESS_X_TIMEOUT_MASK,
];

pub fn add_keys(t: &mut KeyTable) {
    t.insert(
        "a11y_shortcut_keys",
        KeySpec::word(
            "auto",
            &["auto", "on", "off"],
            "5 x Shift / hold Shift 8 s switch accessibility keys on; auto = off unless the desktop's accessibility settings say so",
        ),
    );
}

/// What the user explicitly wants kept; `None` = no wish (cleared).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AccessxPrefs {
    pub shortcut_keys: Option<bool>,
    pub sticky: Option<bool>,
    pub slow: Option<bool>,
    pub bounce: Option<bool>,
}

impl AccessxPrefs {
    /// `config.json` first; `auto` falls back to the desktop's accessibility channel (`legacy`).
    pub fn from_config(cfg: &SessionConfig, legacy: &dyn Fn(&str) -> Option<bool>) -> Self {
        let pick = |key: &str, prop: &str| match cfg.text(key) {
            "on" => Some(true),
            "off" => Some(false),
            _ => legacy(prop),
        };
        Self {
            shortcut_keys: pick("a11y_shortcut_keys", "AccessXKeys"),
            sticky: pick("a11y_sticky_keys", "StickyKeys"),
            slow: pick("a11y_slow_keys", "SlowKeys"),
            bounce: pick("a11y_bounce_keys", "BounceKeys"),
        }
    }

    /// The controls to clear: all five unless the user switched one on.
    pub fn clear_mask(&self) -> BoolCtrl {
        let mut keeps = BoolCtrl::default();
        for (want, ctrl) in [
            // The shortcuts and the timeout that switches the features off again go together.
            (self.shortcut_keys, BoolCtrl::ACCESS_X_KEYS | BoolCtrl::ACCESS_X_TIMEOUT_MASK),
            (self.sticky, BoolCtrl::STICKY_KEYS),
            (self.slow, BoolCtrl::SLOW_KEYS),
            (self.bounce, BoolCtrl::BOUNCE_KEYS),
        ] {
            if want == Some(true) {
                keeps |= ctrl;
            }
        }
        let all = ACCESSX_CLEAR.iter().fold(BoolCtrl::default(), |a, c| a | *c);
        BoolCtrl::from(u32::from(all) & !u32::from(keeps))
    }

    /// Clear what is on and should not be. `Ok(None)` = nothing to do; `Ok(Some(mask))` = cleared.
    pub fn apply(&self) -> Result<Option<BoolCtrl>, Box<dyn std::error::Error>> {
        let mask = self.clear_mask();
        if mask == BoolCtrl::default() {
            return Ok(None);
        }
        let (conn, _) = x11rb::connect(None)?;
        if !xkb::use_extension(&conn, 1, 0)?.reply()?.supported {
            return Err("the X server has no XKB".into());
        }
        let now = xkb::get_controls(&conn, USE_CORE_KEYBOARD)?.reply()?;
        let on = now.enabled_controls & mask;
        if on == BoolCtrl::default() {
            return Ok(None);
        }
        let (mods, vmods) = (ModMask::default(), VMod::default());
        let (ax, none) = (AXOption::default(), BoolCtrl::default());
        // Only `on` is affected, and it is switched off; everything else is masked out.
        xkb::set_controls(
            &conn, USE_CORE_KEYBOARD, mods, mods, mods, mods, vmods, vmods, vmods, vmods,
            now.mouse_keys_dflt_btn, now.groups_wrap, ax, on, none, Control::default(),
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, none, none, ax, ax, &now.per_key_repeat,
        )?
        .check()?;
        Ok(Some(on))
    }
}

/// Pseudo variable name `gated` asks its probe for: "is this an agent session" (hashed agent-session
/// and tool-family prefixes or a neutral marker, see `agent_gate`).
pub const AGENT_SESSION: &str = "agent session";

/// Why the step is skipped: no display, or an automation session / test harness on a display that is
/// not a private hidden one (`:100` and up).
pub fn gated(display: &str, env: &dyn Fn(&str) -> bool) -> Option<String> {
    if display.is_empty() {
        return Some("no DISPLAY".into());
    }
    let automation = env(AGENT_SESSION) || env("NFUA_HARNESS") || env("NFUA_HIDDEN_DISPLAY");
    let number = display.rsplit(':').next().and_then(|n| n.split('.').next()).and_then(|n| n.parse::<u32>().ok());
    (automation && number.is_none_or(|n| n < 100)).then(|| format!("skipped in a test or automation session on {display}"))
}

/// A top-level boolean of an xfconf channel file: `<property name="StickyKeys" type="bool" value="true"/>`.
pub fn channel_bool(xml: &str, name: &str) -> Option<bool> {
    let mut depth = 0usize;
    let mut rest = xml;
    while let Some(at) = rest.find('<') {
        rest = &rest[at + 1..];
        let end = rest.find('>')?;
        let tag = &rest[..end];
        rest = &rest[end + 1..];
        if tag.starts_with('?') || tag.starts_with('!') {
            continue;
        }
        if let Some(t) = tag.strip_prefix('/') {
            if t.trim() == "property" {
                depth = depth.saturating_sub(1);
            }
            continue;
        }
        let Some(attrs) = tag.strip_prefix("property") else { continue };
        let closed = attrs.trim_end().ends_with('/');
        let attr = |key: &str| {
            let pat = format!("{key}=\"");
            let from = attrs.find(&pat)? + pat.len();
            attrs[from..].split('"').next()
        };
        if depth == 0 && attr("name") == Some(name) {
            return match attr("value").map(str::trim) {
                Some("true") => Some(true),
                Some("false") => Some(false),
                _ => None,
            };
        }
        if !closed {
            depth += 1;
        }
    }
    None
}

/// The accessibility channel files, the user's first.
pub fn channel_files() -> Vec<PathBuf> {
    let mut v = vec![paths::xdg_base(XdgKind::Config).join(CHANNEL)];
    let dirs = std::env::var("XDG_CONFIG_DIRS").ok().filter(|d| !d.is_empty());
    let dirs = dirs.unwrap_or_else(|| "/etc/xdg/xdg-nfua:/etc/xdg".into());
    v.extend(dirs.split(':').filter(|d| d.starts_with('/')).map(|d| PathBuf::from(d).join(CHANNEL)));
    v
}

/// The first file that has the property decides.
pub fn legacy_value(files: &[PathBuf], name: &str) -> Option<bool> {
    files.iter().find_map(|f| std::fs::read_to_string(f).ok().and_then(|t| channel_bool(&t, name)))
}

/// The sign-in step. Never fails the session: problems are only described.
pub fn sign_in(cfg: &SessionConfig) -> String {
    let display = std::env::var("DISPLAY").unwrap_or_default();
    let env = |k: &str| {
        if k == AGENT_SESSION {
            use nfua_common_rs::agent_gate;
            std::env::vars_os().any(|(n, v)| {
                let n = n.as_encoded_bytes();
                agent_gate::is_agent_env_key(n)
                    || agent_gate::is_family_env_key(n)
                    || agent_gate::is_agent_env_pair(n, v.as_encoded_bytes())
            })
        } else {
            std::env::var_os(k).is_some()
        }
    };
    if let Some(why) = gated(&display, &env) {
        return format!("AccessX: {why}");
    }
    let files = channel_files();
    let prefs = AccessxPrefs::from_config(cfg, &|p| legacy_value(&files, p));
    match prefs.apply() {
        Ok(None) => "AccessX: nothing to switch off".into(),
        Ok(Some(m)) => format!("AccessX: switched off {}", names(m).join(", ")),
        Err(e) => format!("AccessX: left as it is ({e})"),
    }
}

/// Readable names of the controls in `m`.
pub fn names(m: BoolCtrl) -> Vec<&'static str> {
    let all = ["shortcut keys", "sticky keys", "slow keys", "bounce keys", "AccessX timeout"];
    ACCESSX_CLEAR.iter().zip(all).filter(|(c, _)| m.contains(**c)).map(|(_, n)| n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg(v: serde_json::Value) -> SessionConfig {
        SessionConfig::from_map(v.as_object().unwrap())
    }

    fn all() -> BoolCtrl {
        BoolCtrl::ACCESS_X_KEYS
            | BoolCtrl::STICKY_KEYS
            | BoolCtrl::SLOW_KEYS
            | BoolCtrl::BOUNCE_KEYS
            | BoolCtrl::ACCESS_X_TIMEOUT_MASK
    }

    #[test]
    fn by_default_all_five_are_cleared() {
        let p = AccessxPrefs::from_config(&cfg(json!({})), &|_| None);
        assert_eq!(p, AccessxPrefs::default());
        assert_eq!(p.clear_mask(), all());
        assert_eq!(names(p.clear_mask()).len(), 5);
        // "off" everywhere is the same.
        let off = json!({"a11y_sticky_keys": "off", "a11y_slow_keys": "off", "a11y_bounce_keys": "off", "a11y_shortcut_keys": "off"});
        assert_eq!(AccessxPrefs::from_config(&cfg(off), &|_| Some(true)).clear_mask(), all());
        // Mouse keys and the rest of the controls are never touched.
        assert!(!all().contains(BoolCtrl::MOUSE_KEYS) && !all().contains(BoolCtrl::REPEAT_KEYS));
    }

    #[test]
    fn what_the_user_switched_on_is_kept() {
        let p = AccessxPrefs::from_config(&cfg(json!({"a11y_sticky_keys": "on"})), &|_| None);
        assert_eq!(p.clear_mask(), BoolCtrl::ACCESS_X_KEYS | BoolCtrl::SLOW_KEYS | BoolCtrl::BOUNCE_KEYS | BoolCtrl::ACCESS_X_TIMEOUT_MASK);
        let p = AccessxPrefs::from_config(&cfg(json!({"a11y_slow_keys": "on", "a11y_bounce_keys": "on"})), &|_| None);
        assert_eq!(p.clear_mask(), BoolCtrl::ACCESS_X_KEYS | BoolCtrl::STICKY_KEYS | BoolCtrl::ACCESS_X_TIMEOUT_MASK);
        let p = AccessxPrefs::from_config(&cfg(json!({"a11y_shortcut_keys": "on"})), &|_| None);
        assert_eq!(p.clear_mask(), BoolCtrl::STICKY_KEYS | BoolCtrl::SLOW_KEYS | BoolCtrl::BOUNCE_KEYS);
        let every = json!({"a11y_sticky_keys": "on", "a11y_slow_keys": "on", "a11y_bounce_keys": "on", "a11y_shortcut_keys": "on"});
        let p = AccessxPrefs::from_config(&cfg(every), &|_| None);
        assert_eq!(p.clear_mask(), BoolCtrl::default());
        // Nothing to clear needs no display at all.
        assert_eq!(p.apply().unwrap(), None);
    }

    #[test]
    fn auto_follows_the_desktop_accessibility_channel() {
        let legacy = |p: &str| match p {
            "StickyKeys" => Some(true),
            "AccessXKeys" => Some(true),
            _ => Some(false),
        };
        let p = AccessxPrefs::from_config(&cfg(json!({"a11y_slow_keys": "auto"})), &legacy);
        assert_eq!((p.sticky, p.slow, p.shortcut_keys), (Some(true), Some(false), Some(true)));
        assert_eq!(p.clear_mask(), BoolCtrl::SLOW_KEYS | BoolCtrl::BOUNCE_KEYS);
        // config.json wins over the channel.
        let p = AccessxPrefs::from_config(&cfg(json!({"a11y_sticky_keys": "off"})), &legacy);
        assert!(p.clear_mask().contains(BoolCtrl::STICKY_KEYS));
    }

    #[test]
    fn channel_files_are_read_without_a_program() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- <property name="StickyKeys" type="bool" value="true"/> in a comment -->
<channel name="accessibility" version="1.0">
  <property name="Nested" type="empty">
    <property name="StickyKeys" type="bool" value="true"/>
  </property>
  <property name="AccessXKeys" type="bool" value="false"/>
  <property name="StickyKeys" type="bool" value="true"/>
  <property name="SlowKeys" type="string" value="maybe"/>
</channel>"#;
        assert_eq!(channel_bool(xml, "StickyKeys"), Some(true));
        assert_eq!(channel_bool(xml, "AccessXKeys"), Some(false));
        assert_eq!(channel_bool(xml, "SlowKeys"), None);
        assert_eq!(channel_bool(xml, "BounceKeys"), None);
        assert_eq!(channel_bool("<broken", "StickyKeys"), None);
        let dir = std::env::temp_dir().join(format!("nfua-accessx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (user, system) = (dir.join("user.xml"), dir.join("system.xml"));
        std::fs::write(&user, "<channel><property name=\"SlowKeys\" type=\"bool\" value=\"true\"/></channel>").unwrap();
        std::fs::write(&system, xml).unwrap();
        let files = [dir.join("missing.xml"), user, system];
        assert_eq!(legacy_value(&files, "SlowKeys"), Some(true));
        assert_eq!(legacy_value(&files, "StickyKeys"), Some(true));
        assert_eq!(legacy_value(&files, "BounceKeys"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn automation_never_touches_a_real_display() {
        let auto = |k: &str| k == AGENT_SESSION;
        let plain = |_: &str| false;
        assert!(gated("", &plain).is_some());
        assert!(gated(":0", &auto).is_some());
        assert!(gated(":0.0", &auto).is_some());
        assert!(gated("localhost:10.0", &auto).is_some());
        assert!(gated(":100", &auto).is_none());
        assert!(gated(":0", &plain).is_none());
    }
}
