//! Keys whose press the switcher took stay with it until they are released.
//!
//! Alt+Tab closes on the Alt release, but the Tab pressed in it (or the Enter / Esc that closed
//! it) can still be down at that moment: when Alt goes up first, or when a busy machine delivers
//! the Tab release late. Letting go of the keyboard then hands that key to the window that just got
//! the focus: its autorepeat arrives there as plain Tab presses (Alt is already up), which typed tab
//! characters into editors while Alt+Tab was mashed. So the keyboard grab outlives the session
//! until every key whose press the switcher consumed is physically up again.

use std::time::{Duration, Instant};

use x11rb::protocol::xproto::{ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

use crate::grab::ActiveKeyboardGrab;

/// Longest time the keyboard stays held for keys that never come up (a stuck key must not leave
/// the keyboard dead for everyone else).
pub const DRAIN_MAX: Duration = Duration::from_secs(3);

/// Keycodes whose press the switcher received and whose release it has not seen yet.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HeldKeys {
    codes: Vec<u8>,
}

impl HeldKeys {
    pub fn press(&mut self, code: u8) {
        if !self.codes.contains(&code) {
            self.codes.push(code);
        }
    }

    pub fn release(&mut self, code: u8) {
        self.codes.retain(|&c| c != code);
    }

    /// Forget the keys that are physically up in `keymap` (a `QueryKeymap` bit vector): their
    /// release went somewhere else. `true` while any of them is still down.
    pub fn sync(&mut self, keymap: &[u8; 32]) -> bool {
        self.codes.retain(|&c| key_is_down(keymap, c));
        !self.codes.is_empty()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.codes.is_empty()
    }
}

/// Bit `code` of a `QueryKeymap` reply.
pub fn key_is_down(keymap: &[u8; 32], code: u8) -> bool {
    keymap[usize::from(code / 8)] & (1 << (code % 8)) != 0
}

/// Whether a running drain may end: every consumed key is up, or its time ran out.
pub fn drain_done(keys_still_down: bool, now: Instant, until: Instant) -> bool {
    !keys_still_down || now >= until
}

fn query_keymap(conn: &RustConnection) -> Option<[u8; 32]> {
    conn.query_keymap().ok()?.reply().ok().map(|r| r.keys)
}

/// The consumed keys plus, after a session ended with some of them down, the keyboard grab that
/// keeps their repeats and releases away from every other window.
pub struct KeyDrain<'a> {
    pub held: HeldKeys,
    grab: Option<ActiveKeyboardGrab<'a>>,
    until: Instant,
}

impl<'a> KeyDrain<'a> {
    pub fn new() -> Self {
        Self {
            held: HeldKeys::default(),
            grab: None,
            until: Instant::now(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.grab.is_some()
    }

    /// When the drain wants the next look (while active).
    pub fn deadline(&self) -> Option<Instant> {
        self.grab.as_ref().map(|_| self.until)
    }

    /// A session ends with `grab`. Keep it (moved to the root window, as the popup is unmapped
    /// next) while a key whose press the session consumed is still down; release it otherwise.
    pub fn session_closed(&mut self, conn: &RustConnection, root: Window, mut grab: ActiveKeyboardGrab<'a>) {
        // A drain still running shares this very X grab (a session started over it): one guard.
        self.hand_over();
        let down = grab.is_held() && query_keymap(conn).is_some_and(|m| self.held.sync(&m));
        if down && grab.move_to(root) {
            self.grab = Some(grab);
            self.until = Instant::now() + DRAIN_MAX;
        } else {
            grab.release();
        }
    }

    /// A session started over the drain and took the same X keyboard grab: it owns it now.
    pub fn hand_over(&mut self) {
        if let Some(g) = self.grab.take() {
            g.disarm();
        }
    }

    /// Let go of the keyboard now (the screen is being locked).
    pub fn end(&mut self) {
        self.grab = None;
    }

    /// Once per loop pass while no session is open: end the drain when every consumed key is up
    /// (or its time ran out). Returns `true` when it ended.
    pub fn tick(&mut self, conn: &RustConnection, now: Instant) -> bool {
        if self.grab.is_none() {
            return false;
        }
        let down = query_keymap(conn).is_some_and(|m| self.held.sync(&m));
        if drain_done(down, now, self.until) {
            self.grab = None;
            if !down {
                self.held = HeldKeys::default();
            }
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keymap(down: &[u8]) -> [u8; 32] {
        let mut m = [0u8; 32];
        for &c in down {
            m[usize::from(c / 8)] |= 1 << (c % 8);
        }
        m
    }

    #[test]
    fn keymap_bits_match_keycodes() {
        let m = keymap(&[8, 23, 64, 255]);
        for c in [8u8, 23, 64, 255] {
            assert!(key_is_down(&m, c), "{c}");
        }
        for c in [9u8, 22, 24, 63, 65, 254] {
            assert!(!key_is_down(&m, c), "{c}");
        }
    }

    #[test]
    fn a_tab_still_down_when_alt_goes_up_keeps_the_keyboard() {
        let tab = 23u8;
        let mut held = HeldKeys::default();
        // Alt goes to the focused window; the switcher gets the Tab press.
        held.press(tab);
        // Alt released first (xdotool order, or the Tab release still on its way).
        assert!(held.sync(&keymap(&[tab])), "Tab is still down: hold on");
        // Autorepeat presses of the same key change nothing.
        held.press(tab);
        assert!(held.sync(&keymap(&[tab])));
        // Its release comes to us.
        held.release(tab);
        assert!(!held.sync(&keymap(&[])));
        assert!(held.is_empty());
    }

    #[test]
    fn releases_that_went_elsewhere_are_forgotten() {
        let mut held = HeldKeys::default();
        held.press(23);
        held.press(36);
        // The server says Tab is up although we never saw its release (it went to another
        // client while we had no grab): only Enter is still ours.
        assert!(held.sync(&keymap(&[36, 50])), "Enter is down");
        assert!(!held.sync(&keymap(&[50])), "a key we never consumed does not count");
        assert!(held.is_empty());
    }

    #[test]
    fn a_drain_ends_when_the_keys_are_up_or_time_runs_out() {
        let t0 = Instant::now();
        let until = t0 + DRAIN_MAX;
        assert!(!drain_done(true, t0, until));
        assert!(drain_done(false, t0, until));
        assert!(drain_done(true, until, until), "a stuck key never wedges the keyboard");
    }
}
