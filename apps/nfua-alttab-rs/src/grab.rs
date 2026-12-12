//! Compile-time leak-proof RAII X11 keyboard grab guard (eliminating the `R24`
//! keyboard-freeze bug by construction) + passive Alt+Tab / Ctrl+Alt+Tab / Super+Tab grabs
//! with dynamic modifier mapping and exponential retry backoff.

use nfua_common_rs::shm_surface::{PhysicalKeys, XK_ALT_L, XK_ALT_R, XK_SUPER_L, XK_SUPER_R, XK_TAB};
use nfua_common_rs::x11::KeyboardGrabGuard;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Allow, ConnectionExt, GrabMode, ModMask, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;
use x11rb::CURRENT_TIME;

pub const MOD_SHIFT: u16 = 0x0001;
pub const MOD_LOCK: u16 = 0x0002; // CapsLock
pub const MOD_CTRL: u16 = 0x0004;
pub const MOD_ALT: u16 = 0x0008; // Mod1

const XK_NUM_LOCK: u32 = 0xff7f;
const XK_SCROLL_LOCK: u32 = 0xff14;

/// Backoff waits (ms) when another client holds Alt+Tab (matching `nfua_alttab.py:GRAB_RETRY_MS`).
const GRAB_RETRY_MS: &[u64] = &[200, 1000, 5000, 30_000];

/// Active keyboard grab held strictly for the lifetime of an open Alt+Tab / Task View session.
///
/// Wraps `nfua_common_rs::x11::KeyboardGrabGuard` and unconditionally calls
/// `allow_events(ASYNC_KEYBOARD)` + `ungrab_keyboard(CURRENT_TIME)` + `flush()` on `Drop`,
/// making leaked grabs (`R24`) impossible on `Escape`, `FocusOut`, lock, vanished windows,
/// X11 errors, early returns, or panics.
pub struct ActiveKeyboardGrab<'a> {
    conn: &'a RustConnection,
    guard: Option<KeyboardGrabGuard<'a, RustConnection>>,
}

impl<'a> ActiveKeyboardGrab<'a> {
    pub fn acquire(conn: &'a RustConnection, preferred_win: Window, root: Window) -> Self {
        let mut g = Self { conn, guard: None };
        g.try_acquire(preferred_win, root);
        // Always ensure async keyboard delivery so a frozen sync passive grab can never wedge input.
        let _ = conn.allow_events(Allow::ASYNC_KEYBOARD, CURRENT_TIME);
        let _ = conn.flush();
        g
    }

    /// Attempt to acquire the active keyboard grab if not already held (used to retry transient
    /// `AlreadyGrabbed` right after launching from a desktop double-click or hotkey).
    pub fn try_acquire(&mut self, preferred_win: Window, root: Window) -> bool {
        if self.guard.is_some() {
            return true;
        }
        let mut guard = if preferred_win != 0 {
            KeyboardGrabGuard::acquire(self.conn, preferred_win, false)
                .ok()
                .flatten()
        } else {
            None
        };
        if guard.is_none() {
            guard = KeyboardGrabGuard::acquire(self.conn, root, false)
                .ok()
                .flatten();
        }
        if guard.is_some() {
            let _ = self.conn.allow_events(Allow::ASYNC_KEYBOARD, CURRENT_TIME);
            let _ = self.conn.flush();
            self.guard = guard;
            true
        } else {
            false
        }
    }

    pub fn is_held(&self) -> bool {
        self.guard.is_some()
    }

    /// Point the held grab at `win` (the server updates a grab its own client re-requests).
    /// `false` when no grab is held or the server refused.
    pub fn move_to(&mut self, win: Window) -> bool {
        if self.guard.is_none() {
            return false;
        }
        self.conn
            .grab_keyboard(false, win, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == x11rb::protocol::xproto::GrabStatus::SUCCESS)
    }

    /// Give up this guard without ungrabbing: another guard of ours now stands for the same X
    /// keyboard grab (a client holds at most one).
    pub fn disarm(mut self) {
        if let Some(g) = self.guard.take() {
            std::mem::forget(g);
        }
        std::mem::forget(self);
    }

    /// Release immediately (also guaranteed by `Drop`).
    pub fn release(&mut self) {
        if let Some(g) = self.guard.take() {
            g.release();
        }
        let _ = self.conn.allow_events(Allow::ASYNC_KEYBOARD, CURRENT_TIME);
        let _ = self.conn.ungrab_keyboard(CURRENT_TIME);
        let _ = self.conn.flush();
    }
}

impl Drop for ActiveKeyboardGrab<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

/// Query physical keycodes currently held down via `QueryKeymap`.
pub fn any_key_down(conn: &RustConnection, codes: &[u8]) -> bool {
    if codes.is_empty() {
        return false;
    }
    let Ok(cookie) = conn.query_keymap() else {
        return false;
    };
    let Ok(rep) = cookie.reply() else {
        return false;
    };
    codes.iter().any(|&kc| {
        let byte_idx = (kc / 8) as usize;
        let bit = 1u8 << (kc % 8);
        rep.keys.get(byte_idx).is_some_and(|&b| (b & bit) != 0)
    })
}

/// Read modifier mapping `{mod_idx 0..8 -> keycodes}`.
fn read_modifier_map(conn: &RustConnection) -> [Vec<u8>; 8] {
    let mut out: [Vec<u8>; 8] = Default::default();
    let Ok(cookie) = conn.get_modifier_mapping() else {
        return out;
    };
    let Ok(rep) = cookie.reply() else {
        return out;
    };
    let per = rep.keycodes_per_modifier() as usize;
    if per == 0 {
        return out;
    }
    for (m, slot) in out.iter_mut().enumerate() {
        let start = m * per;
        let end = (start + per).min(rep.keycodes.len());
        for &kc in &rep.keycodes[start..end] {
            if kc != 0 && !slot.contains(&kc) {
                slot.push(kc);
            }
        }
    }
    out
}

/// Registered passive key grabs (`Alt+Tab`, `Alt+Shift+Tab`, `Ctrl+Alt+Tab`, optional `Super+Tab`)
/// with dynamic modifier resolution and exponential retry backoff.
pub struct PassiveGrabs {
    pub tab_keycode: u8,
    pub alt_codes: Vec<u8>,
    pub super_mask: u16,
    pub alt_ok: bool,
    pub sticky_ok: bool,
    pub taskview_ok: bool,
    pub retry_tries: u32,
    pub retry_next_ms: u64,
    pub retry_at: Option<Instant>,
    grabbed: Vec<(u8, u16)>,
    /// Keys and modifiers the grabs were made for.
    made_for: Option<(u8, u16, Vec<u16>)>,
}

impl PassiveGrabs {
    fn empty() -> Self {
        Self {
            tab_keycode: 23,
            alt_codes: Vec::new(),
            super_mask: 0x0040,
            alt_ok: false,
            sticky_ok: false,
            taskview_ok: false,
            retry_tries: 0,
            retry_next_ms: 0,
            retry_at: None,
            grabbed: Vec::new(),
            made_for: None,
        }
    }

    pub fn register(
        conn: &RustConnection,
        root: Window,
        pkeys: &PhysicalKeys,
        want_sticky: bool,
    ) -> Self {
        let mut pg = Self::empty();
        pg.apply(conn, root, pkeys, want_sticky);
        pg
    }

    /// Resolve Tab / Alt / Super keycodes and modifier masks WITHOUT installing any passive grabs
    /// on the root window (used by `--standalone --taskview/--show/--sticky` so it coexists
    /// peacefully alongside a live resident daemon).
    pub fn detect_only(conn: &RustConnection, pkeys: &PhysicalKeys) -> Self {
        let mut pg = Self::empty();
        let _ = pg.resolve_keys(conn, pkeys);
        pg
    }

    /// Refresh resolved keycodes/modifier masks without touching any passive grabs.
    pub fn refresh_keys_only(&mut self, conn: &RustConnection, pkeys: &PhysicalKeys) {
        let _ = self.resolve_keys(conn, pkeys);
    }

    /// Whether one of our own combinations with Tab has these modifiers.
    pub fn claims(&self, mods: u16) -> bool {
        if mods & MOD_ALT != 0 {
            return if mods & MOD_CTRL != 0 { self.sticky_ok } else { self.alt_ok };
        }
        self.taskview_ok && mods & self.super_mask != 0 && mods & (MOD_CTRL | MOD_SHIFT) == 0
    }

    /// Follow a new keyboard mapping. Servers announce one whenever another input device is used, so
    /// working grabs are only touched when a key really moved: no press can fall into a gap.
    pub fn keymap_changed(
        &mut self,
        conn: &RustConnection,
        root: Window,
        pkeys: &PhysicalKeys,
        want_sticky: bool,
    ) {
        let combos = self.resolve_keys(conn, pkeys);
        let now = Some((self.tab_keycode, self.super_mask, combos));
        if !self.alt_ok || self.made_for != now {
            self.regrab(conn, root, pkeys, want_sticky);
        }
    }

    pub fn regrab(
        &mut self,
        conn: &RustConnection,
        root: Window,
        pkeys: &PhysicalKeys,
        want_sticky: bool,
    ) {
        self.retry_tries = 0;
        self.retry_next_ms = 0;
        self.retry_at = None;
        self.apply(conn, root, pkeys, want_sticky);
    }

    pub fn retry_if_due(
        &mut self,
        conn: &RustConnection,
        root: Window,
        pkeys: &PhysicalKeys,
        want_sticky: bool,
    ) {
        if let Some(at) = self.retry_at {
            if Instant::now() >= at {
                self.retry_at = None;
                self.retry_next_ms = 0;
                self.apply(conn, root, pkeys, want_sticky);
            }
        }
    }

    fn resolve_keys(&mut self, conn: &RustConnection, pkeys: &PhysicalKeys) -> Vec<u16> {
        let mod_map = read_modifier_map(conn);
        self.tab_keycode = pkeys.code_for_keysym(XK_TAB).unwrap_or(23);

        // Mod1 is index 3 in X11 modifier map
        let mut alt_codes = mod_map[3].clone();
        if alt_codes.is_empty() {
            for sym in [XK_ALT_L, XK_ALT_R] {
                if let Some(kc) = pkeys.code_for_keysym(sym) {
                    if !alt_codes.contains(&kc) {
                        alt_codes.push(kc);
                    }
                }
            }
        }
        self.alt_codes = alt_codes;

        // Detect ignorable lock modifiers (CapsLock + NumLock + ScrollLock)
        let mut ignorable = vec![MOD_LOCK];
        for sym in [XK_NUM_LOCK, XK_SCROLL_LOCK] {
            if let Some(kc) = pkeys.code_for_keysym(sym) {
                for (m, codes) in mod_map.iter().enumerate() {
                    let bit = 1u16 << m;
                    if codes.contains(&kc)
                        && !matches!(bit, MOD_SHIFT | MOD_LOCK | MOD_CTRL | MOD_ALT)
                        && !ignorable.contains(&bit)
                    {
                        ignorable.push(bit);
                    }
                }
            }
        }
        let mut combos = vec![0u16];
        for bit in ignorable {
            let cur_len = combos.len();
            for i in 0..cur_len {
                combos.push(combos[i] | bit);
            }
        }

        // Detect Super modifier mask (usually Mod4 = 0x0040)
        let super_codes: Vec<u8> = [XK_SUPER_L, XK_SUPER_R]
            .into_iter()
            .filter_map(|sym| pkeys.code_for_keysym(sym))
            .collect();
        self.super_mask = 0;
        for (m, codes) in mod_map.iter().enumerate().skip(3) {
            let bit = 1u16 << m;
            if bit != MOD_ALT && super_codes.iter().any(|sc| codes.contains(sc)) {
                self.super_mask = bit;
                break;
            }
        }
        if self.super_mask == 0 {
            self.super_mask = 0x0040;
        }
        combos
    }

    fn apply(
        &mut self,
        conn: &RustConnection,
        root: Window,
        pkeys: &PhysicalKeys,
        want_sticky: bool,
    ) {
        self.ungrab_all(conn, root);
        let combos = self.resolve_keys(conn, pkeys);
        self.made_for = Some((self.tab_keycode, self.super_mask, combos.clone()));

        let tab_kc = self.tab_keycode;
        let alt_fwd = self.grab_combo(conn, root, tab_kc, MOD_ALT, &combos);
        let alt_rev = self.grab_combo(conn, root, tab_kc, MOD_ALT | MOD_SHIFT, &combos);
        self.alt_ok = tab_kc != 0 && alt_fwd && alt_rev;

        if want_sticky {
            let st_fwd = self.grab_combo(conn, root, tab_kc, MOD_CTRL | MOD_ALT, &combos);
            let st_rev =
                self.grab_combo(conn, root, tab_kc, MOD_CTRL | MOD_ALT | MOD_SHIFT, &combos);
            self.sticky_ok = st_fwd && st_rev;
        } else {
            self.sticky_ok = false;
        }

        self.taskview_ok = if self.super_mask != 0 && tab_kc != 0 {
            self.grab_combo(conn, root, tab_kc, self.super_mask, &combos)
        } else {
            false
        };

        if self.alt_ok {
            self.retry_tries = 0;
            self.retry_next_ms = 0;
            self.retry_at = None;
        } else {
            let idx = (self.retry_tries as usize).min(GRAB_RETRY_MS.len() - 1);
            let wait_ms = GRAB_RETRY_MS[idx];
            self.retry_tries = self.retry_tries.saturating_add(1);
            self.retry_next_ms = wait_ms;
            self.retry_at = Some(Instant::now() + Duration::from_millis(wait_ms));
        }

        let _ = conn.flush();
    }

    fn grab_combo(
        &mut self,
        conn: &RustConnection,
        root: Window,
        kc: u8,
        base_mods: u16,
        combos: &[u16],
    ) -> bool {
        let mut added = Vec::with_capacity(combos.len());
        let mut ok_all = true;
        for &ign in combos {
            let mods = base_mods | ign;
            let res = conn
                .grab_key(
                    false,
                    root,
                    ModMask::from(mods),
                    kc,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )
                .ok()
                .and_then(|c| c.check().ok());
            if res.is_some() {
                added.push((kc, mods));
            } else {
                ok_all = false;
            }
        }
        if ok_all {
            self.grabbed.extend(added);
            true
        } else {
            for (k, m) in added {
                let _ = conn.ungrab_key(k, root, ModMask::from(m));
            }
            let _ = conn.sync();
            false
        }
    }

    pub fn ungrab_all(&mut self, conn: &RustConnection, root: Window) {
        for (kc, mods) in self.grabbed.drain(..) {
            let _ = conn.ungrab_key(kc, root, ModMask::from(mods));
        }
        let _ = conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_granted_combinations_are_ours() {
        let mut g = PassiveGrabs::empty();
        g.super_mask = 0x40;
        assert!(!g.claims(MOD_ALT) && !g.claims(0x40), "nothing granted, nothing claimed");
        (g.alt_ok, g.taskview_ok) = (true, true);
        assert!(g.claims(MOD_ALT) && g.claims(MOD_ALT | MOD_SHIFT | MOD_LOCK));
        assert!(!g.claims(MOD_ALT | MOD_CTRL), "the sticky grab is off");
        g.sticky_ok = true;
        assert!(g.claims(MOD_ALT | MOD_CTRL));
        assert!(g.claims(0x40) && !g.claims(0x40 | MOD_CTRL));
        assert!(!g.claims(0) && !g.claims(MOD_LOCK));
    }
}
