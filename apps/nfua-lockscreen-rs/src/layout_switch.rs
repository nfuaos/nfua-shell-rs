//! Keyboard layout switch on the release of Ctrl+Shift (or Alt+Shift) while the screen is locked.
//!
//! The session's switch key lives in `~/.config/nfua/session/keyboard.json` (`"switch"`):
//! `ctrl_shift_release` / `alt_shift_release` switch here; a `grp:…` XKB option switches by itself and
//! an empty value means no switch key. A missing file or a missing `switch` means
//! `ctrl_shift_release`. The switch is only used with 2+ layouts and no live `grp:` option, so
//! nothing ever switches twice through XKB.
//!
//! The saver sees the keys through XInput 2 raw events (they arrive while xsecurelock holds the
//! keyboard grab). Modifier keys type nothing, so the password box never gets a character.
//! The layout is switched only when the two keys are let go with no other key or mouse button in
//! between: Ctrl+Shift+A, Ctrl+Shift+Esc or Ctrl+Shift+click never switch.
//!
//! The session daemon may run the same switch on the same raw events. [`PendingSwitch`] therefore
//! waits a moment after the release and leaves the layout alone if it has changed meanwhile.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::paths::{self, XdgKind};
use serde::Deserialize;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

pub const CTRL_SHIFT_RELEASE: &str = "ctrl_shift_release";
pub const ALT_SHIFT_RELEASE: &str = "alt_shift_release";

/// How long a fired switch waits for another switcher (the session daemon) to act first.
pub const GRACE: Duration = Duration::from_millis(120);

/// `~/.config/nfua/session/keyboard.json`.
pub fn keyboard_file() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join(paths::ROOT).join("session").join("keyboard.json")
}

/// The part of `keyboard.json` the lock screen needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct KeyboardFile {
    #[serde(default)]
    pub layouts: Vec<String>,
    #[serde(default)]
    pub switch: Option<String>,
}

/// `None` when the file is missing or unreadable (then the defaults apply).
pub fn load(path: &Path) -> Option<KeyboardFile> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

/// The two keys of a release switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pair {
    CtrlShift,
    AltShift,
}

/// Which pair switches layouts on the lock screen, if any.
pub fn switch_pair(file: Option<&KeyboardFile>, live_layouts: usize, live_options: &[String]) -> Option<Pair> {
    let switch = file.and_then(|f| f.switch.as_deref()).unwrap_or(CTRL_SHIFT_RELEASE).trim();
    let pair = match switch {
        CTRL_SHIFT_RELEASE => Pair::CtrlShift,
        ALT_SHIFT_RELEASE => Pair::AltShift,
        _ => return None,
    };
    let file_layouts = file.map_or(0, |f| f.layouts.iter().filter(|l| !l.trim().is_empty()).count());
    let layouts = if file_layouts > 0 { file_layouts } else { live_layouts };
    let has_grp = live_options.iter().any(|o| o.trim().starts_with("grp:"));
    (layouts >= 2 && !has_grp).then_some(pair)
}

/// What a key is to the switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyKind {
    Ctrl,
    Shift,
    Alt,
    Other,
}

pub fn kind_of_keysym(sym: u32) -> KeyKind {
    match sym {
        0xffe3 | 0xffe4 => KeyKind::Ctrl,
        0xffe1 | 0xffe2 => KeyKind::Shift,
        0xffe9 | 0xffea => KeyKind::Alt,
        _ => KeyKind::Other,
    }
}

/// Modifier keycodes from a keyboard mapping (`per` keysyms per keycode, from keycode `min`).
pub fn modifier_codes(min: u8, per: usize, syms: &[u32]) -> HashMap<u32, KeyKind> {
    syms.chunks(per.max(1))
        .enumerate()
        .filter_map(|(i, row)| {
            let kind = kind_of_keysym(row.iter().copied().find(|&s| s != 0)?);
            (kind != KeyKind::Other).then(|| (u32::from(min) + i as u32, kind))
        })
        .collect()
}

/// Read the modifier keycodes of the X server's keyboard mapping.
pub fn read_modifier_codes(conn: &RustConnection) -> HashMap<u32, KeyKind> {
    let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
    let Some(count) = max.checked_sub(min).and_then(|d| d.checked_add(1)) else { return HashMap::new() };
    conn.get_keyboard_mapping(min, count)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|kb| modifier_codes(min, usize::from(kb.keysyms_per_keycode), &kb.keysyms))
        .unwrap_or_default()
}

/// The release state machine, free of any X connection.
#[derive(Debug, Clone)]
pub struct ReleaseSwitch {
    pair: Pair,
    held: Vec<(u32, KeyKind)>,
    armed: bool,
    dirty: bool,
}

impl ReleaseSwitch {
    pub fn new(pair: Pair) -> Self {
        Self { pair, held: Vec::new(), armed: false, dirty: false }
    }

    #[cfg(test)]
    pub fn armed(&self) -> bool {
        self.armed
    }

    fn is_trigger(&self, k: KeyKind) -> bool {
        match self.pair {
            Pair::CtrlShift => matches!(k, KeyKind::Ctrl | KeyKind::Shift),
            Pair::AltShift => matches!(k, KeyKind::Alt | KeyKind::Shift),
        }
    }

    fn holds(&self, k: KeyKind) -> bool {
        self.held.iter().any(|&(_, h)| h == k)
    }

    fn trigger_held(&self) -> bool {
        self.held.iter().any(|&(_, k)| self.is_trigger(k))
    }

    fn both_held(&self) -> bool {
        let first = match self.pair {
            Pair::CtrlShift => KeyKind::Ctrl,
            Pair::AltShift => KeyKind::Alt,
        };
        self.holds(first) && self.holds(KeyKind::Shift)
    }

    fn spoil(&mut self) {
        self.dirty = true;
        self.armed = false;
    }

    /// A key went down.
    pub fn press(&mut self, code: u32, kind: KeyKind) {
        if self.held.iter().any(|&(c, _)| c == code) {
            return; // auto-repeat
        }
        self.held.push((code, kind));
        if self.is_trigger(kind) {
            if self.held.iter().any(|&(_, k)| !self.is_trigger(k)) {
                self.spoil();
            } else if self.both_held() && !self.dirty {
                self.armed = true;
            }
        } else if self.trigger_held() {
            // Ctrl+Shift+A, Ctrl+Shift+Esc, Alt+Shift+Tab…: a shortcut, not a switch.
            self.spoil();
        }
    }

    /// Any mouse button while a trigger key is down spoils the switch.
    pub fn button(&mut self) {
        if self.trigger_held() {
            self.spoil();
        }
    }

    /// A key was let go. `true`: switch to the next layout now.
    pub fn release(&mut self, code: u32) -> bool {
        let Some(at) = self.held.iter().position(|&(c, _)| c == code) else { return false };
        let (_, kind) = self.held.remove(at);
        let mut fire = false;
        if self.is_trigger(kind) && self.armed && !self.dirty {
            fire = true;
            self.armed = false; // the second key's release must not switch again
        }
        if !self.trigger_held() {
            (self.armed, self.dirty) = (false, false);
        }
        fire
    }

    /// Forget every key (the role of this saver changed, the mapping changed…).
    pub fn reset(&mut self) {
        *self = Self::new(self.pair);
    }
}

/// The layout after `current` of `count`.
pub fn next_group(current: usize, count: usize) -> usize {
    if count == 0 {
        0
    } else {
        (current.min(count - 1) + 1) % count
    }
}

/// A switch that fired and waits [`GRACE`] for another switcher to act first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingSwitch {
    pub from_group: usize,
    pub due: Instant,
}

impl PendingSwitch {
    pub fn new(from_group: usize, now: Instant) -> Self {
        Self { from_group, due: now + GRACE }
    }

    pub fn is_due(&self, now: Instant) -> bool {
        now >= self.due
    }

    /// The group to lock, or `None` when the layout changed meanwhile (someone else switched).
    pub fn decide(&self, current_group: usize, count: usize) -> Option<usize> {
        (count >= 2 && current_group == self.from_group).then(|| next_group(self.from_group, count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LCTRL: u32 = 37;
    const LSHIFT: u32 = 50;
    const LALT: u32 = 64;
    const KEY_A: u32 = 38;

    fn ctrl_shift() -> ReleaseSwitch {
        ReleaseSwitch::new(Pair::CtrlShift)
    }

    #[test]
    fn ctrl_shift_release_cycles_the_group_once() {
        let mut m = ctrl_shift();
        m.press(LCTRL, KeyKind::Ctrl);
        m.press(LSHIFT, KeyKind::Shift);
        assert!(m.armed());
        assert!(m.release(LSHIFT));
        assert!(!m.release(LCTRL), "the second release must not switch again");
        // Shift first, then Ctrl, works the same.
        m.press(LSHIFT, KeyKind::Shift);
        m.press(LCTRL, KeyKind::Ctrl);
        assert!(m.release(LCTRL));
        assert!(!m.release(LSHIFT));
        assert_eq!(next_group(0, 2), 1);
        assert_eq!(next_group(1, 2), 0);
        assert_eq!(next_group(2, 3), 0);
        assert_eq!(next_group(7, 2), 0);
        assert_eq!(next_group(0, 0), 0);
    }

    #[test]
    fn ctrl_shift_a_does_not_switch() {
        let mut m = ctrl_shift();
        m.press(LCTRL, KeyKind::Ctrl);
        m.press(LSHIFT, KeyKind::Shift);
        m.press(KEY_A, KeyKind::Other);
        assert!(!m.armed());
        assert!(!m.release(KEY_A));
        assert!(!m.release(LSHIFT));
        assert!(!m.release(LCTRL));
        // Clean again afterwards.
        m.press(LCTRL, KeyKind::Ctrl);
        m.press(LSHIFT, KeyKind::Shift);
        assert!(m.release(LCTRL));
    }

    #[test]
    fn a_key_held_before_the_pair_spoils_it() {
        let mut m = ctrl_shift();
        m.press(KEY_A, KeyKind::Other);
        m.press(LCTRL, KeyKind::Ctrl);
        m.press(LSHIFT, KeyKind::Shift);
        assert!(!m.release(LSHIFT));
        assert!(!m.release(LCTRL));
        assert!(!m.release(KEY_A));
    }

    #[test]
    fn a_click_spoils_the_switch_and_repeats_are_ignored() {
        let mut m = ctrl_shift();
        m.press(LCTRL, KeyKind::Ctrl);
        m.press(LCTRL, KeyKind::Ctrl); // auto-repeat
        m.press(LSHIFT, KeyKind::Shift);
        m.button();
        assert!(!m.release(LSHIFT));
        assert!(!m.release(LCTRL));
        assert!(!m.release(999), "unknown releases are ignored");
    }

    #[test]
    fn alt_shift_when_configured_and_alt_spoils_ctrl_shift() {
        let mut m = ReleaseSwitch::new(Pair::AltShift);
        m.press(LALT, KeyKind::Alt);
        m.press(LSHIFT, KeyKind::Shift);
        assert!(m.release(LALT));
        assert!(!m.release(LSHIFT));
        // Ctrl+Shift does nothing in Alt+Shift mode (Ctrl is just another key).
        m.press(LCTRL, KeyKind::Ctrl);
        m.press(LSHIFT, KeyKind::Shift);
        assert!(!m.release(LSHIFT));
        assert!(!m.release(LCTRL));
        // Ctrl+Alt+Shift switches neither way.
        let mut c = ctrl_shift();
        c.press(LCTRL, KeyKind::Ctrl);
        c.press(LSHIFT, KeyKind::Shift);
        c.press(LALT, KeyKind::Alt);
        assert!(!c.release(LALT));
        assert!(!c.release(LSHIFT));
        assert!(!c.release(LCTRL));
    }

    #[test]
    fn the_switch_key_comes_from_the_session_file() {
        let none: Vec<String> = Vec::new();
        let file = |layouts: &[&str], switch: Option<&str>| KeyboardFile {
            layouts: layouts.iter().map(|s| s.to_string()).collect(),
            switch: switch.map(str::to_string),
        };
        // No file: Ctrl+Shift with 2+ live layouts and no grp: option.
        assert_eq!(switch_pair(None, 2, &none), Some(Pair::CtrlShift));
        assert_eq!(switch_pair(None, 1, &none), None);
        assert_eq!(switch_pair(None, 2, &["grp:alt_shift_toggle".into()]), None);
        assert_eq!(switch_pair(None, 2, &["compose:menu".into()]), Some(Pair::CtrlShift));
        // A file without a switch means Ctrl+Shift.
        assert_eq!(switch_pair(Some(&file(&["us", "ua"], None)), 1, &none), Some(Pair::CtrlShift));
        assert_eq!(switch_pair(Some(&file(&[], None)), 2, &none), Some(Pair::CtrlShift));
        assert_eq!(switch_pair(Some(&file(&["us"], None)), 2, &none), None);
        assert_eq!(
            switch_pair(Some(&file(&["us", "ua"], Some("alt_shift_release"))), 2, &none),
            Some(Pair::AltShift)
        );
        assert_eq!(switch_pair(Some(&file(&["us", "ua"], Some("grp:win_space_toggle"))), 2, &none), None);
        assert_eq!(switch_pair(Some(&file(&["us", "ua"], Some(""))), 2, &none), None);
    }

    #[test]
    fn the_file_is_read_leniently() {
        let dir = std::env::temp_dir().join(format!("nfua-lock-kbd-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("keyboard.json");
        assert_eq!(load(&p), None);
        fs::write(&p, r#"{"layouts":["us","ua"],"variants":["",""],"switch":"alt_shift_release","options":["compose:menu"],"model":""}"#)
            .unwrap();
        let f = load(&p).unwrap();
        assert_eq!(f.layouts, ["us", "ua"]);
        assert_eq!(f.switch.as_deref(), Some("alt_shift_release"));
        fs::write(&p, "{broken").unwrap();
        assert_eq!(load(&p), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn modifier_keycodes_come_from_the_mapping() {
        // keycodes 8..=11, two keysyms each.
        let syms = [0xffe3, 0, 0, 0xffe2, 0x61, 0x41, 0xffe9, 0xffe7];
        let m = modifier_codes(8, 2, &syms);
        assert_eq!(m.get(&8), Some(&KeyKind::Ctrl));
        assert_eq!(m.get(&9), Some(&KeyKind::Shift));
        assert_eq!(m.get(&10), None);
        assert_eq!(m.get(&11), Some(&KeyKind::Alt));
    }

    #[test]
    fn a_switch_by_the_session_daemon_is_not_doubled() {
        let t0 = Instant::now();
        let p = PendingSwitch::new(0, t0);
        assert!(!p.is_due(t0));
        assert!(p.is_due(t0 + GRACE));
        assert_eq!(p.decide(0, 2), Some(1), "nobody switched: the lock screen does");
        assert_eq!(p.decide(1, 2), None, "the layout changed already: leave it");
        assert_eq!(PendingSwitch::new(2, t0).decide(2, 3), Some(0));
        assert_eq!(PendingSwitch::new(0, t0).decide(0, 1), None);
    }
}

#[cfg(test)]
mod query_tests {
    #[test]
    fn setxkbmap_query_gives_layouts_and_options() {
        let (l, o) = crate::settings::parse_xkb_query(
            "rules:      evdev\nmodel:      pc105\nlayout:     us,ua\noptions:    compose:menu,grp:alt_shift_toggle\n",
        );
        assert_eq!(l, ["us", "ua"]);
        assert_eq!(o, ["compose:menu", "grp:alt_shift_toggle"]);
        let (l, o) = crate::settings::parse_xkb_query("");
        assert_eq!(l, ["us"]);
        assert!(o.is_empty());
    }
}
