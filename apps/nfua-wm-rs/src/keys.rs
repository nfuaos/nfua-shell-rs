//! Passive key grabs on the root window.
//!
//! Bindings are keysyms of the first layout group turned into keycodes, so they sit on the same
//! physical keys in every keyboard layout.

use crate::snap::Dir;
use nfua_common_rs::shm_surface::{PhysicalKeys, XK_DOWN, XK_HOME, XK_LEFT, XK_RIGHT, XK_SPACE, XK_UP};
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
const XK_M: u32 = 0x6d;
const XK_Z: u32 = 0x7a;
const XK_PAUSE: u32 = 0xff13;
const XK_PRINT: u32 = 0xff61;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Close,
    Menu,
    Snap(Dir),
    /// Open the Snap Layouts Flyout for the active window (`Super+Z`).
    SnapLayouts,
    /// Desktop `n` places further.
    Desktop(i32),
    ShowDesktop,
    /// Minimize all normal visible windows on the current desktop (`Super+M`).
    MinimizeAll,
    /// Restore windows minimized by `Super+M` (`Super+Shift+M`).
    RestoreMinimizedAll,
    /// Minimize all other windows on the current desktop, or restore them (`Super+Home`).
    MinimizeOthersToggle,
    /// Open Settings on the System About page (`Super+Pause`).
    OpenSystemAbout,
    /// Capture and save an instant full-screen screenshot (`Super+Print`).
    QuickFullScreenshot,
    /// Carry the window to the monitor `n` places further (left to right, wrapping).
    MoveMonitor(i32),
}

const TABLE: [(u32, u16, &str, Action); 17] = [
    (XK_F4, ALT, "Alt+F4", Action::Close),
    (XK_SPACE, ALT, "Alt+Space", Action::Menu),
    (XK_LEFT, SUPER, "Super+Left", Action::Snap(Dir::Left)),
    (XK_RIGHT, SUPER, "Super+Right", Action::Snap(Dir::Right)),
    (XK_UP, SUPER, "Super+Up", Action::Snap(Dir::Up)),
    (XK_DOWN, SUPER, "Super+Down", Action::Snap(Dir::Down)),
    (XK_Z, SUPER, "Super+Z", Action::SnapLayouts),
    (XK_LEFT, SUPER | CTRL, "Super+Ctrl+Left", Action::Desktop(-1)),
    (XK_RIGHT, SUPER | CTRL, "Super+Ctrl+Right", Action::Desktop(1)),
    (XK_D, SUPER, "Super+D", Action::ShowDesktop),
    (XK_M, SUPER, "Super+M", Action::MinimizeAll),
    (XK_M, SUPER | SHIFT, "Super+Shift+M", Action::RestoreMinimizedAll),
    (XK_HOME, SUPER, "Super+Home", Action::MinimizeOthersToggle),
    (XK_PAUSE, SUPER, "Super+Pause", Action::OpenSystemAbout),
    (XK_PRINT, SUPER, "Super+Print", Action::QuickFullScreenshot),
    (XK_LEFT, SUPER | SHIFT, "Super+Shift+Left", Action::MoveMonitor(-1)),
    (XK_RIGHT, SUPER | SHIFT, "Super+Shift+Right", Action::MoveMonitor(1)),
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
    fn super_shift_arrows_move_to_the_neighbour_monitor() {
        let row = |name: &str| TABLE.iter().find(|t| t.2 == name).copied().unwrap();
        assert_eq!(row("Super+Shift+Left"), (XK_LEFT, SUPER | SHIFT, "Super+Shift+Left", Action::MoveMonitor(-1)));
        assert_eq!(row("Super+Shift+Right"), (XK_RIGHT, SUPER | SHIFT, "Super+Shift+Right", Action::MoveMonitor(1)));
        // Every key + modifier pair is bound once, so Super+Shift+arrows never shadow Super+arrows.
        for (i, a) in TABLE.iter().enumerate() {
            assert!(TABLE[i + 1..].iter().all(|b| (a.0, a.1) != (b.0, b.1)), "{} bound twice", a.2);
        }
        let keys = Keys {
            bound: vec![(113, SUPER, Action::Snap(Dir::Left)), (113, SUPER | SHIFT, Action::MoveMonitor(-1)),
                (114, SUPER | SHIFT, Action::MoveMonitor(1))],
            ..Keys::default()
        };
        assert_eq!(keys.find(113, SUPER | SHIFT | NUM), Some(Action::MoveMonitor(-1)));
        assert_eq!(keys.find(114, SUPER | SHIFT | LOCK), Some(Action::MoveMonitor(1)));
        assert_eq!(keys.find(113, SUPER), Some(Action::Snap(Dir::Left)));
        assert_eq!(keys.find(114, SUPER | SHIFT | CTRL), None);
    }

    #[test]
    fn super_everyday_shortcuts_are_bound_cleanly_without_collisions() {
        let row = |name: &str| TABLE.iter().find(|t| t.2 == name).copied().unwrap();
        assert_eq!(row("Super+M"), (XK_M, SUPER, "Super+M", Action::MinimizeAll));
        assert_eq!(row("Super+Shift+M"), (XK_M, SUPER | SHIFT, "Super+Shift+M", Action::RestoreMinimizedAll));
        assert_eq!(row("Super+Home"), (XK_HOME, SUPER, "Super+Home", Action::MinimizeOthersToggle));
        assert_eq!(row("Super+Pause"), (XK_PAUSE, SUPER, "Super+Pause", Action::OpenSystemAbout));
        assert_eq!(row("Super+Print"), (XK_PRINT, SUPER, "Super+Print", Action::QuickFullScreenshot));

        // Super+M and Super+Shift+M share a physical keycode but stay distinct by modifier mask,
        // while Super+Print never matches an unmodified Print press.
        let keys = Keys {
            bound: vec![
                (58, SUPER, Action::MinimizeAll),
                (58, SUPER | SHIFT, Action::RestoreMinimizedAll),
                (110, SUPER, Action::MinimizeOthersToggle),
                (127, SUPER, Action::OpenSystemAbout),
                (107, SUPER, Action::QuickFullScreenshot),
            ],
            ..Keys::default()
        };
        assert_eq!(keys.find(58, SUPER), Some(Action::MinimizeAll));
        assert_eq!(keys.find(58, SUPER | NUM | LOCK), Some(Action::MinimizeAll));
        assert_eq!(keys.find(58, SUPER | SHIFT), Some(Action::RestoreMinimizedAll));
        assert_eq!(keys.find(58, SUPER | SHIFT | GROUP), Some(Action::RestoreMinimizedAll));
        assert_eq!(keys.find(58, SUPER | CTRL), None);
        assert_eq!(keys.find(110, SUPER), Some(Action::MinimizeOthersToggle));
        assert_eq!(keys.find(110, SUPER | NUM), Some(Action::MinimizeOthersToggle));
        assert_eq!(keys.find(110, SUPER | SHIFT), None);
        assert_eq!(keys.find(127, SUPER), Some(Action::OpenSystemAbout));
        assert_eq!(keys.find(127, SUPER | LOCK), Some(Action::OpenSystemAbout));
        assert_eq!(keys.find(107, SUPER), Some(Action::QuickFullScreenshot));
        assert_eq!(keys.find(107, SUPER | NUM), Some(Action::QuickFullScreenshot));
        assert_eq!(keys.find(107, 0), None);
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
