//! Real Global X11 Hotkey Grabber (`overlayx.c` + `hotkeys.py` parity).
//!
//! Combines BOTH:
//! - XInput2 `XI_RawKeyPress` on the root window (`XIAllMasterDevices`) + live `QueryKeymap`
//!   modifier inspection so hotkeys (`Alt+Shift+Z`, `Alt+F9`, `Alt+F10`, `Alt+F1`, `Alt+R`, `Alt+F11`,
//!   etc.) work reliably even over fullscreen games holding keyboard grabs.
//! - Passive `XGrabKey` on the root window across NumLock / CapsLock mask variants so standard
//!   desktop sessions & Xvfb/XTest dispatches are caught seamlessly.
//! - Per-action 250 ms debounce prevents double-firing when both XI2 raw & passive grab deliver
//!   the same key press.
//! - Strictly respects `settings::readonly_reason` (agent-session / test display gates)
//!   and `lockwatch::is_session_locked()` (fail-closed when locked).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use nfua_common_rs::lockwatch;
use nfua_common_rs::shm_surface::PhysicalKeys;
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as XinputExt, XIEventMask};
use x11rb::protocol::xproto::{
    ConnectionExt, GrabMode, KeyButMask, ModMask, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::settings::{self, OverlaySettings, HOTKEY_ACTIONS};

pub const MOD_SHIFT: u8 = 1 << 0;
pub const MOD_CTRL: u8 = 1 << 1;
pub const MOD_ALT: u8 = 1 << 2;
pub const MOD_SUPER: u8 = 1 << 3;

const DEBOUNCE_MS: u64 = 250;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySpec {
    pub action: String,
    pub combo: String,
    pub mods: u8,
    pub keysym: u32,
}

#[derive(Debug, Clone)]
struct GrabbedKey {
    action: String,
    mods: u8,
    keycode: u8,
    grabbed_passive: bool,
}

/// Parse a human hotkey string like `"Alt+Z"`, `"Alt+Shift+F10"`, `"Ctrl+Alt+F11"` into `(mods, keysym)`.
pub fn parse_hotkey(combo: &str) -> Option<(u8, u32)> {
    let trimmed = combo.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("off") {
        return None;
    }
    let mut mods = 0u8;
    let mut key_tok = "";
    for raw in trimmed.split('+') {
        let tok = raw.trim();
        if tok.is_empty() {
            continue;
        }
        match tok.to_ascii_lowercase().as_str() {
            "alt" | "mod1" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "ctrl" | "control" => mods |= MOD_CTRL,
            "super" | "meta" | "mod4" | "win" => mods |= MOD_SUPER,
            _ => key_tok = tok,
        }
    }
    if key_tok.is_empty() {
        return None;
    }
    let ks = key_name_to_keysym(key_tok)?;
    Some((mods, ks))
}

/// Format `(mods, keysym)` back into a canonical string like `"Alt+Shift+F10"`.
pub fn format_hotkey(mods: u8, keysym: u32) -> Option<String> {
    let key = keysym_to_key_name(keysym)?;
    let mut parts: Vec<&str> = Vec::new();
    if mods & MOD_CTRL != 0 {
        parts.push("Ctrl");
    }
    if mods & MOD_ALT != 0 {
        parts.push("Alt");
    }
    if mods & MOD_SHIFT != 0 {
        parts.push("Shift");
    }
    if mods & MOD_SUPER != 0 {
        parts.push("Super");
    }
    parts.push(&key);
    Some(parts.join("+"))
}

pub fn key_name_to_keysym(name: &str) -> Option<u32> {
    let low = name.trim().to_ascii_lowercase();
    if low.len() == 1 {
        let ch = low.chars().next()?;
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            return Some(ch as u32);
        }
    }
    if let Some(rest) = low.strip_prefix('f') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=12).contains(&n) {
                return Some(0xffbe + (n - 1)); // XK_F1..XK_F12
            }
        }
    }
    match low.as_str() {
        "print" | "sysreq" => Some(0xff61),
        "pause" => Some(0xff13),
        "scroll_lock" | "scrolllock" => Some(0xff14),
        "insert" => Some(0xff63),
        "delete" => Some(0xffff),
        "home" => Some(0xff50),
        "end" => Some(0xff57),
        "page_up" | "pageup" | "prior" => Some(0xff55),
        "page_down" | "pagedown" | "next" => Some(0xff56),
        "space" => Some(0x0020),
        "tab" => Some(0xff09),
        "grave" | "backtick" => Some(0x0060),
        "minus" => Some(0x002d),
        "equal" | "plus" => Some(0x003d),
        _ => None,
    }
}

pub fn keysym_to_key_name(ks: u32) -> Option<String> {
    if (0xffbe..=0xffc9).contains(&ks) {
        return Some(format!("F{}", ks - 0xffbe + 1));
    }
    if (b'a' as u32..=b'z' as u32).contains(&ks) {
        return Some(((ks as u8).to_ascii_uppercase() as char).to_string());
    }
    if (b'A' as u32..=b'Z' as u32).contains(&ks) || (b'0' as u32..=b'9' as u32).contains(&ks) {
        return Some((ks as u8 as char).to_string());
    }
    match ks {
        0xff61 => Some("Print".into()),
        0xff13 => Some("Pause".into()),
        0xff14 => Some("Scroll_Lock".into()),
        0xff63 => Some("Insert".into()),
        0xffff => Some("Delete".into()),
        0xff50 => Some("Home".into()),
        0xff57 => Some("End".into()),
        0xff55 => Some("Page_Up".into()),
        0xff56 => Some("Page_Down".into()),
        0x0020 => Some("Space".into()),
        0xff09 => Some("Tab".into()),
        0x0060 => Some("grave".into()),
        _ => None,
    }
}

fn mods_to_x11_mask(mods: u8) -> ModMask {
    let mut m = ModMask::from(0u16);
    if mods & MOD_SHIFT != 0 {
        m |= ModMask::SHIFT;
    }
    if mods & MOD_CTRL != 0 {
        m |= ModMask::CONTROL;
    }
    if mods & MOD_ALT != 0 {
        m |= ModMask::M1;
    }
    if mods & MOD_SUPER != 0 {
        m |= ModMask::M4;
    }
    m
}

pub fn keybut_to_mods(state: KeyButMask) -> u8 {
    let mut m = 0u8;
    if state.contains(KeyButMask::SHIFT) {
        m |= MOD_SHIFT;
    }
    if state.contains(KeyButMask::CONTROL) {
        m |= MOD_CTRL;
    }
    if state.contains(KeyButMask::MOD1) {
        m |= MOD_ALT;
    }
    if state.contains(KeyButMask::MOD4) {
        m |= MOD_SUPER;
    }
    m
}

/// Build the configured list of active hotkey bindings from `OverlaySettings`
/// (including `Alt+F11` fullscreen-capture/replay convenience binding when configured).
pub fn collect_bindings(cfg: &OverlaySettings) -> Vec<HotkeySpec> {
    let mut out = Vec::new();
    for &action in HOTKEY_ACTIONS {
        let combo = cfg.key_for(action);
        if let Some((mods, keysym)) = parse_hotkey(&combo) {
            out.push(HotkeySpec {
                action: action.to_string(),
                combo,
                mods,
                keysym,
            });
        }
    }
    // Optional extra hotkey: Alt+F11 -> fullscreen screenshot / highlight clip if unused
    let alt_f11 = parse_hotkey("Alt+F11");
    if let Some((m, ks)) = alt_f11 {
        if !out.iter().any(|b| b.mods == m && b.keysym == ks) {
            out.push(HotkeySpec {
                action: "screenshot".to_string(),
                combo: "Alt+F11".to_string(),
                mods: m,
                keysym: ks,
            });
        }
    }
    out
}

/// Global X11 hotkey listener using XInput2 raw key presses + passive `XGrabKey` on root.
pub struct GlobalHotkeyListener {
    root: Window,
    xi2_active: bool,
    binds: Vec<GrabbedKey>,
    shift_codes: Vec<u8>,
    ctrl_codes: Vec<u8>,
    alt_codes: Vec<u8>,
    super_codes: Vec<u8>,
    held_mod_codes: Vec<u8>,
    last_fire: HashMap<String, Instant>,
}

impl GlobalHotkeyListener {
    /// Install global X11 hotkey listeners on `root` unless gated by automation / read-only rules.
    pub fn start(
        conn: &RustConnection,
        root: Window,
        cfg: &OverlaySettings,
        dry_run: bool,
    ) -> Result<Self, String> {
        if let Some(why) = settings::readonly_reason(dry_run) {
            if !settings::is_hidden_test_display() {
                return Err(why);
            }
        }
        let pkeys = PhysicalKeys::from_connection(conn);
        let specs = collect_bindings(cfg);

        // Try enabling XInput2 raw key press listening on root (works over fullscreen game grabs!).
        // Negotiate XI 2.2 (>= 2.1 required so Xorg delivers XI_Raw* events during active grabs).
        let xi2_active = conn
            .xinput_xi_query_version(2, 2)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some()
            && conn
                .xinput_xi_select_events(
                    root,
                    &[xinput::EventMask {
                        deviceid: 1, // XIAllMasterDevices
                        mask: vec![XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE],
                    }],
                )
                .is_ok();

        let lock_variants = [
            ModMask::from(0u16),
            ModMask::LOCK,
            ModMask::M2,
            ModMask::LOCK | ModMask::M2,
        ];

        let mut binds = Vec::new();
        for sp in specs {
            let Some(kc) = pkeys.code_for_keysym(sp.keysym) else {
                continue;
            };
            let base_mod = mods_to_x11_mask(sp.mods);
            let mut passive_ok = false;
            for lv in lock_variants {
                if conn
                    .grab_key(
                        true,
                        root,
                        base_mod | lv,
                        kc,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )
                    .is_ok()
                {
                    passive_ok = true;
                }
            }
            binds.push(GrabbedKey {
                action: sp.action,
                mods: sp.mods,
                keycode: kc,
                grabbed_passive: passive_ok,
            });
        }
        let _ = conn.flush();

        let collect_codes = |syms: &[u32]| -> Vec<u8> {
            syms.iter()
                .filter_map(|&s| pkeys.code_for_keysym(s))
                .collect()
        };

        let mut listener = Self {
            root,
            xi2_active,
            binds,
            shift_codes: collect_codes(&[0xffe1, 0xffe2]), // Shift_L, Shift_R
            ctrl_codes: collect_codes(&[0xffe3, 0xffe4]),  // Control_L, Control_R
            alt_codes: collect_codes(&[0xffe9, 0xffea]),   // Alt_L, Alt_R
            super_codes: collect_codes(&[0xffeb, 0xffec]), // Super_L, Super_R
            held_mod_codes: Vec::with_capacity(8),
            last_fire: HashMap::new(),
        };
        if xi2_active {
            listener.seed_held_mods(conn);
        }
        Ok(listener)
    }

    pub fn xi2_active(&self) -> bool {
        self.xi2_active
    }

    pub fn binding_count(&self) -> usize {
        self.binds.len()
    }

    fn query_live_mods(&self, conn: &RustConnection) -> u8 {
        let Ok(km) = conn.query_keymap().ok().and_then(|c| c.reply().ok()).ok_or(()) else {
            return 0;
        };
        let is_down = |codes: &[u8]| -> bool {
            codes.iter().any(|&kc| {
                let idx = (kc / 8) as usize;
                let bit = 1u8 << (kc % 8);
                km.keys.get(idx).is_some_and(|&b| (b & bit) != 0)
            })
        };
        let mut m = 0u8;
        if is_down(&self.shift_codes) {
            m |= MOD_SHIFT;
        }
        if is_down(&self.ctrl_codes) {
            m |= MOD_CTRL;
        }
        if is_down(&self.alt_codes) {
            m |= MOD_ALT;
        }
        if is_down(&self.super_codes) {
            m |= MOD_SUPER;
        }
        m
    }

    fn seed_held_mods(&mut self, conn: &RustConnection) {
        let Some(km) = conn.query_keymap().ok().and_then(|c| c.reply().ok()) else {
            return;
        };
        self.held_mod_codes.clear();
        for codes in [
            &self.shift_codes,
            &self.ctrl_codes,
            &self.alt_codes,
            &self.super_codes,
        ] {
            for &kc in codes {
                let idx = (kc / 8) as usize;
                let bit = 1u8 << (kc % 8);
                if km.keys.get(idx).is_some_and(|&b| (b & bit) != 0)
                    && !self.held_mod_codes.contains(&kc)
                {
                    self.held_mod_codes.push(kc);
                }
            }
        }
    }

    fn is_modifier_keycode(&self, keycode: u8) -> bool {
        self.shift_codes.contains(&keycode)
            || self.ctrl_codes.contains(&keycode)
            || self.alt_codes.contains(&keycode)
            || self.super_codes.contains(&keycode)
    }

    fn note_raw_key_release(&mut self, keycode: u8) {
        if self.is_modifier_keycode(keycode) {
            self.held_mod_codes.retain(|&kc| kc != keycode);
        }
    }

    fn held_mods(&self) -> u8 {
        let mut m = 0u8;
        if self.held_mod_codes.iter().any(|kc| self.shift_codes.contains(kc)) {
            m |= MOD_SHIFT;
        }
        if self.held_mod_codes.iter().any(|kc| self.ctrl_codes.contains(kc)) {
            m |= MOD_CTRL;
        }
        if self.held_mod_codes.iter().any(|kc| self.alt_codes.contains(kc)) {
            m |= MOD_ALT;
        }
        if self.held_mod_codes.iter().any(|kc| self.super_codes.contains(kc)) {
            m |= MOD_SUPER;
        }
        m
    }

    fn reconcile_held_mods(&mut self, live_mods: u8) {
        if live_mods & MOD_SHIFT == 0 {
            self.held_mod_codes.retain(|kc| !self.shift_codes.contains(kc));
        }
        if live_mods & MOD_CTRL == 0 {
            self.held_mod_codes.retain(|kc| !self.ctrl_codes.contains(kc));
        }
        if live_mods & MOD_ALT == 0 {
            self.held_mod_codes.retain(|kc| !self.alt_codes.contains(kc));
        }
        if live_mods & MOD_SUPER == 0 {
            self.held_mod_codes.retain(|kc| !self.super_codes.contains(kc));
        }
    }

    fn match_and_debounce(&mut self, keycode: u8, mods: u8) -> Option<String> {
        let action = self
            .binds
            .iter()
            .find(|b| b.keycode == keycode && b.mods == mods)
            .map(|b| b.action.clone())?;
        if lockwatch::is_session_locked_fast() {
            return None;
        }
        let now = Instant::now();
        if let Some(prev) = self.last_fire.get(&action) {
            if now.duration_since(*prev) < Duration::from_millis(DEBOUNCE_MS) {
                return None;
            }
        }
        self.last_fire.insert(action.clone(), now);
        Some(action)
    }

    fn has_bound_keycode(&self, keycode: u8) -> bool {
        self.binds.iter().any(|b| b.keycode == keycode)
    }

    fn handle_raw_keycode<F>(&mut self, keycode: u8, query_mods: F) -> Option<String>
    where
        F: FnOnce(&Self) -> u8,
    {
        if self.is_modifier_keycode(keycode) {
            if !self.held_mod_codes.contains(&keycode) {
                self.held_mod_codes.push(keycode);
            }
            return None;
        }
        if !self.has_bound_keycode(keycode) {
            return None;
        }
        let held = self.held_mods();
        if !self
            .binds
            .iter()
            .any(|b| b.keycode == keycode && (b.mods & held) == b.mods)
        {
            return None;
        }
        let mods = if held == 0 {
            0
        } else {
            let live = query_mods(self);
            self.reconcile_held_mods(live);
            live
        };
        self.match_and_debounce(keycode, mods)
    }

    /// Inspect an incoming X11 event (`XinputRawKeyPress`, `XinputRawKeyRelease`, or grabbed `KeyPress`).
    /// Returns the matched action name (e.g. `"panel"`, `"record"`, `"save_replay"`).
    pub fn handle_event(&mut self, conn: &RustConnection, ev: &Event) -> Option<String> {
        match ev {
            Event::XinputRawKeyPress(raw) => {
                let kc = u8::try_from(raw.detail).ok()?;
                self.handle_raw_keycode(kc, |this| this.query_live_mods(conn))
            }
            Event::XinputRawKeyRelease(raw) => {
                if let Ok(kc) = u8::try_from(raw.detail) {
                    self.note_raw_key_release(kc);
                }
                None
            }
            Event::KeyPress(kp) if kp.event == self.root => {
                let mods = keybut_to_mods(kp.state);
                self.match_and_debounce(kp.detail, mods)
            }
            _ => None,
        }
    }

    /// Inspect a `KeyPress` delivered to an active modal window grab (such as `panel_win`)
    /// so panel/capture hotkeys (notably `Alt+Shift+Z`) still close or toggle cleanly when grabbed.
    pub fn handle_grabbed_keypress(
        &mut self,
        kp: &x11rb::protocol::xproto::KeyPressEvent,
    ) -> Option<String> {
        let mods = keybut_to_mods(kp.state);
        self.match_and_debounce(kp.detail, mods)
    }

    /// Release all passive root grabs cleanly.
    pub fn ungrab_all(&mut self, conn: &RustConnection) {
        let lock_variants = [
            ModMask::from(0u16),
            ModMask::LOCK,
            ModMask::M2,
            ModMask::LOCK | ModMask::M2,
        ];
        for b in &self.binds {
            if b.grabbed_passive {
                let base_mod = mods_to_x11_mask(b.mods);
                for lv in lock_variants {
                    let _ = conn.ungrab_key(b.keycode, self.root, base_mod | lv);
                }
            }
        }
        self.binds.clear();
        let _ = conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn test_parse_and_format_overlay_hotkeys() {
        assert_eq!(parse_hotkey("Alt+Z"), Some((MOD_ALT, b'z' as u32)));
        assert_eq!(
            parse_hotkey("Alt+Shift+Z"),
            Some((MOD_ALT | MOD_SHIFT, b'z' as u32))
        );
        assert_eq!(parse_hotkey("Alt+F9"), Some((MOD_ALT, 0xffc6)));
        assert_eq!(parse_hotkey("Alt+F10"), Some((MOD_ALT, 0xffc7)));
        assert_eq!(
            parse_hotkey("Alt+Shift+F10"),
            Some((MOD_ALT | MOD_SHIFT, 0xffc7))
        );
        assert_eq!(parse_hotkey("Alt+F1"), Some((MOD_ALT, 0xffbe)));
        assert_eq!(parse_hotkey("Alt+R"), Some((MOD_ALT, b'r' as u32)));
        assert_eq!(parse_hotkey("Alt+F11"), Some((MOD_ALT, 0xffc8)));
        assert_eq!(parse_hotkey(""), None);

        assert_eq!(format_hotkey(MOD_ALT, b'z' as u32).as_deref(), Some("Alt+Z"));
        assert_eq!(
            format_hotkey(MOD_ALT | MOD_SHIFT, b'z' as u32).as_deref(),
            Some("Alt+Shift+Z")
        );
        assert_eq!(
            format_hotkey(MOD_ALT | MOD_SHIFT, 0xffc7).as_deref(),
            Some("Alt+Shift+F10")
        );

        let cfg = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let binds = collect_bindings(&cfg);
        assert!(binds.iter().any(|b| b.action == "panel" && b.combo == "Alt+Shift+Z"));
        assert!(binds.iter().any(|b| b.action == "record" && b.combo == "Alt+F9"));
        assert!(binds.iter().any(|b| b.action == "save_replay" && b.combo == "Alt+F10"));
        assert!(binds.iter().any(|b| b.action == "fps" && b.combo == "Alt+R"));
        assert!(binds.iter().any(|b| b.combo == "Alt+F11"));
    }

    #[test]
    fn test_raw_keycode_short_circuits_without_keymap_query() {
        let mut hk = GlobalHotkeyListener {
            root: 1,
            xi2_active: true,
            binds: vec![
                GrabbedKey {
                    action: "panel".into(),
                    mods: MOD_ALT,
                    keycode: 52, // Z
                    grabbed_passive: true,
                },
                GrabbedKey {
                    action: "record".into(),
                    mods: MOD_ALT,
                    keycode: 75, // F9
                    grabbed_passive: true,
                },
            ],
            shift_codes: vec![50],
            ctrl_codes: vec![37],
            alt_codes: vec![64],
            super_codes: vec![133],
            held_mod_codes: Vec::new(),
            last_fire: HashMap::new(),
        };

        let mut queries = 0usize;
        // Non-bound gameplay keys (W, A, S, D, Q, E, R, Space) must NEVER query keymap.
        for kc in [25u8, 38, 39, 40, 24, 26, 27, 65] {
            let act = hk.handle_raw_keycode(kc, |_| {
                queries += 1;
                MOD_ALT
            });
            assert_eq!(act, None);
        }
        assert_eq!(queries, 0, "unbound keycodes must do zero X11 keymap queries");

        // Plain bound keycode (Z) with NO modifier held must also do zero X11 keymap queries.
        let plain_z = hk.handle_raw_keycode(52, |_| {
            queries += 1;
            0
        });
        assert_eq!(plain_z, None);
        assert_eq!(queries, 0, "plain Z with no modifier held must do zero keymap queries");

        // Holding an unrelated modifier (Shift) + pressing Z must also do zero keymap queries.
        assert_eq!(hk.handle_raw_keycode(50, |_| { queries += 1; MOD_SHIFT }), None);
        let shift_z = hk.handle_raw_keycode(52, |_| {
            queries += 1;
            MOD_SHIFT
        });
        assert_eq!(shift_z, None);
        assert_eq!(queries, 0, "Shift+Z when only Alt+Z is bound must do zero keymap queries");
        hk.note_raw_key_release(50);

        // Holding Alt + pressing Z queries once and fires (when session is unlocked).
        assert_eq!(hk.handle_raw_keycode(64, |_| { queries += 1; MOD_ALT }), None);
        let hit = hk.handle_raw_keycode(52, |_| {
            queries += 1;
            MOD_ALT
        });
        assert_eq!(queries, 1);
        if !lockwatch::is_session_locked_fast() {
            assert_eq!(hit.as_deref(), Some("panel"));
            // Immediate repeat within debounce window is suppressed.
            let dup = hk.handle_raw_keycode(52, |_| {
                queries += 1;
                MOD_ALT
            });
            assert_eq!(dup, None);
            assert_eq!(queries, 2);
        }

        // Releasing Alt returns Z to zero keymap queries.
        hk.note_raw_key_release(64);
        let after_rel = hk.handle_raw_keycode(52, |_| {
            queries += 1;
            0
        });
        assert_eq!(after_rel, None);
        let q_after_rel = queries;

        // If a modifier release was ever missed, a live query returning 0 reconciles held_mod_codes.
        assert_eq!(hk.handle_raw_keycode(64, |_| { queries += 1; 0 }), None);
        let stale = hk.handle_raw_keycode(52, |_| {
            queries += 1;
            0
        });
        assert_eq!(stale, None);
        assert_eq!(queries, q_after_rel + 1);
        // Subsequent plain Z does zero queries again because stale Alt was pruned.
        let clean = hk.handle_raw_keycode(52, |_| {
            queries += 1;
            0
        });
        assert_eq!(clean, None);
        assert_eq!(queries, q_after_rel + 1);
    }
}
