//! Passive key grabs on the root window.
//!
//! Bindings are keysyms of the first layout group turned into keycodes, so they sit on the same
//! physical keys in every keyboard layout.

use crate::snap::Dir;
use nfua_common_rs::shm_surface::{PhysicalKeys, XK_DOWN, XK_LEFT, XK_RIGHT, XK_SPACE, XK_UP};
use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, ModMask, Window};
use x11rb::rust_connection::RustConnection;

const SHIFT: u16 = 1;
const LOCK: u16 = 1 << 1;
const CTRL: u16 = 1 << 2;
const ALT: u16 = 1 << 3;
const NUM: u16 = 1 << 4;
const SUPER: u16 = 1 << 6;
/// Set by servers that map the second layout group onto a modifier.
const GROUP: u16 = 1 << 7;
const REAL: u16 = SHIFT | CTRL | ALT | SUPER;

const XK_F4: u32 = 0xffc1;
const XK_D: u32 = 0x64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Close,
    Menu,
    Snap(Dir),
    /// Desktop `n` places further.
    Desktop(i32),
    ShowDesktop,
}

const TABLE: [(u32, u16, &str, Action); 9] = [
    (XK_F4, ALT, "Alt+F4", Action::Close),
    (XK_SPACE, ALT, "Alt+Space", Action::Menu),
    (XK_LEFT, SUPER, "Super+Left", Action::Snap(Dir::Left)),
    (XK_RIGHT, SUPER, "Super+Right", Action::Snap(Dir::Right)),
    (XK_UP, SUPER, "Super+Up", Action::Snap(Dir::Up)),
    (XK_DOWN, SUPER, "Super+Down", Action::Snap(Dir::Down)),
    (XK_LEFT, SUPER | CTRL, "Super+Ctrl+Left", Action::Desktop(-1)),
    (XK_RIGHT, SUPER | CTRL, "Super+Ctrl+Right", Action::Desktop(1)),
    (XK_D, SUPER, "Super+D", Action::ShowDesktop),
];

/// Every combination of the modifiers that must not matter.
fn lock_states() -> impl Iterator<Item = u16> {
    (0..8u16).map(|i| [LOCK, NUM, GROUP].iter().enumerate().filter(|(b, _)| i >> b & 1 == 1).map(|(_, m)| m).sum())
}

#[derive(Debug, Default)]
pub struct Keys {
    bound: Vec<(u8, u16, Action)>,
    /// Keys another program already holds; shown in `--status`.
    pub conflicts: Vec<&'static str>,
    /// Desktop switching keys the session's own hotkeys already serve. Nothing is missing then.
    pub yielded: Vec<&'static str>,
}

impl Keys {
    /// Install the grabs, or follow a changed keyboard mapping.
    ///
    /// Servers announce a "new" mapping whenever another input device is used. Nothing is touched then
    /// unless a key really moved, so no key press can fall into a gap without grabs.
    pub fn grab(&mut self, conn: &RustConnection, root: Window) {
        let map = PhysicalKeys::from_connection(conn);
        let want: Vec<_> = TABLE
            .into_iter()
            .filter_map(|(sym, mods, name, action)| Some((name, (map.code_for_keysym(sym)?, mods, action))))
            .collect();
        if want.iter().map(|w| &w.1).eq(&self.bound) {
            return;
        }
        self.release(conn, root);
        let mut asked = Vec::new();
        for (name, (code, mods, action)) in want {
            self.bound.push((code, mods, action));
            for extra in lock_states() {
                let mask = ModMask::from(mods | extra);
                asked.push((name, conn.grab_key(false, root, mask, code, GrabMode::ASYNC, GrabMode::ASYNC)));
            }
        }
        // All requests are out; now collect the refusals.
        for (name, cookie) in asked {
            let refused = !cookie.is_ok_and(|c| c.check().is_ok());
            if !refused {
                continue;
            }
            let switches = TABLE.iter().any(|t| t.2 == name && matches!(t.3, Action::Desktop(_)));
            let list = if switches { &mut self.yielded } else { &mut self.conflicts };
            if !list.contains(&name) {
                crate::wm::debug(&format!("{name} is held by another program"));
                list.push(name);
            }
        }
        // One program per key: no half of the lock combinations stays with us.
        for (sym, mods, name, _) in TABLE {
            if let (true, Some(code)) = (self.yielded.contains(&name), map.code_for_keysym(sym)) {
                for extra in lock_states() {
                    let _ = conn.ungrab_key(code, root, ModMask::from(mods | extra));
                }
            }
        }
    }

    pub fn release(&mut self, conn: &RustConnection, root: Window) {
        self.conflicts.clear();
        self.yielded.clear();
        for (code, mods, _) in self.bound.drain(..) {
            for extra in lock_states() {
                let _ = conn.ungrab_key(code, root, ModMask::from(mods | extra));
            }
        }
    }

    pub fn find(&self, code: u8, state: u16) -> Option<Action> {
        self.bound.iter().find(|b| b.0 == code && b.1 == state & REAL).map(|b| b.2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_do_not_matter_but_real_modifiers_do() {
        let keys = Keys {
            bound: vec![(70, ALT, Action::Close), (113, SUPER, Action::Snap(Dir::Left)),
                (113, SUPER | CTRL, Action::Desktop(-1))],
            ..Keys::default()
        };
        assert_eq!(keys.find(70, ALT), Some(Action::Close));
        assert_eq!(keys.find(70, ALT | LOCK | NUM | GROUP), Some(Action::Close));
        assert_eq!(keys.find(70, ALT | CTRL), None);
        assert_eq!(keys.find(113, SUPER | NUM), Some(Action::Snap(Dir::Left)));
        assert_eq!(keys.find(113, SUPER | CTRL), Some(Action::Desktop(-1)));
        assert_eq!(keys.find(71, ALT), None);
    }

    #[test]
    fn all_lock_combinations_are_grabbed_once() {
        let mut all: Vec<u16> = lock_states().collect();
        assert!(all.contains(&0) && all.contains(&(LOCK | NUM)) && all.contains(&(LOCK | NUM | GROUP)));
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 8);
        assert!(all.iter().all(|m| m & REAL == 0));
    }
}
