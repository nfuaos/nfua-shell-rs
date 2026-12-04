//! X11 US + Ukrainian Cyrillic keyboard layout decoder.
//!
//! Decodes X11 `KeyPress` events into printable Unicode characters across XKB groups
//! (Group 0 = US Latin, Group 1 = Ukrainian Cyrillic) while keeping shortcuts
//! layout-independent via group-0 physical keysyms.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, Mapping};
use x11rb::rust_connection::RustConnection;

pub const XK_BACKSPACE: u32 = 0xff08;
pub const XK_TAB: u32 = 0xff09;
pub const XK_ISO_LEFT_TAB: u32 = 0xfe20;
pub const XK_RETURN: u32 = 0xff0d;
pub const XK_KP_ENTER: u32 = 0xff8d;
pub const XK_ESCAPE: u32 = 0xff1b;
pub const XK_HOME: u32 = 0xff50;
pub const XK_LEFT: u32 = 0xff51;
pub const XK_UP: u32 = 0xff52;
pub const XK_RIGHT: u32 = 0xff53;
pub const XK_DOWN: u32 = 0xff54;
pub const XK_PAGE_UP: u32 = 0xff55;
pub const XK_PAGE_DOWN: u32 = 0xff56;
pub const XK_END: u32 = 0xff57;
pub const XK_DELETE: u32 = 0xffff;

/// Full multi-group X11 keyboard mapping table (`min_keycode..=max_keycode`).
#[derive(Debug, Clone)]
pub struct MultiGroupKeymap {
    min_kc: u8,
    per_kc: usize,
    keysyms: Vec<u32>,
}

impl MultiGroupKeymap {
    pub fn from_connection(conn: &RustConnection) -> Self {
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        if let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) {
            if let Ok(rep) = cookie.reply() {
                return Self {
                    min_kc,
                    per_kc: rep.keysyms_per_keycode as usize,
                    keysyms: rep.keysyms,
                };
            }
        }
        Self {
            min_kc,
            per_kc: 0,
            keysyms: Vec::new(),
        }
    }

    /// Physical group-0 unshifted keysym (layout-independent shortcut matching).
    pub fn group0_keysym(&self, detail: u8) -> u32 {
        self.sym_at(detail, 0)
    }

    /// Layout-independent shortcut keysym: the group-0 keysym, unless group 0 is a non-Latin
    /// layout (e.g. Ukrainian listed first), in which case the first Latin keysym found in any
    /// other group is used, so Ctrl+A / Ctrl+C / Ctrl+V keep working on that physical key.
    pub fn shortcut_keysym(&self, detail: u8) -> u32 {
        let g0 = self.group0_keysym(detail);
        if g0 == 0 || g0 < 0x100 || (0xfe00..=0xffff).contains(&g0) {
            return g0;
        }
        let mut col = 2;
        while col < self.per_kc {
            let ks = self.sym_at(detail, col);
            if (0x20..=0x7e).contains(&ks) {
                return ks;
            }
            col += 2;
        }
        g0
    }

    /// Resolve the keysym for `detail` and `state` (honoring XKB group bits 13..14, Shift, CapsLock).
    pub fn keysym_for_event(&self, detail: u8, state: u16) -> u32 {
        let group = ((state >> 13) & 0x03) as usize;
        let shift = (state & 0x0001) != 0;
        let caps = (state & 0x0002) != 0;

        let base_col = group * 2;
        let mut unshifted = self.sym_at(detail, base_col);
        let mut shifted = self.sym_at(detail, base_col + 1);

        // Fallback to group 0 if the active group has no keysym in that column (e.g. nav/digits).
        if unshifted == 0 && group > 0 {
            unshifted = self.sym_at(detail, 0);
            shifted = self.sym_at(detail, 1);
        }
        if shifted == 0 {
            shifted = unshifted;
        }

        let chosen = if shift { shifted } else { unshifted };
        if caps {
            if let Some(ch) = keysym_to_char(chosen) {
                if ch.is_alphabetic() {
                    let alt = if shift { unshifted } else { shifted };
                    if alt != 0 && alt != chosen {
                        return alt;
                    }
                    // Synthesize case toggle if keysym table only stored one case
                    if !shift {
                        if let Some(up) = ch.to_uppercase().next() {
                            return 0x0100_0000 | (up as u32);
                        }
                    } else if let Some(lo) = ch.to_lowercase().next() {
                        return 0x0100_0000 | (lo as u32);
                    }
                }
            }
        }
        chosen
    }

    /// Decode a `KeyPress` into a printable Unicode character (supports US Latin & Ukrainian Cyrillic).
    pub fn decode_char(&self, detail: u8, state: u16) -> Option<char> {
        let ks = self.keysym_for_event(detail, state);
        keysym_to_char(ks)
    }

    fn sym_at(&self, detail: u8, col: usize) -> u32 {
        if self.per_kc == 0 || detail < self.min_kc || col >= self.per_kc {
            return 0;
        }
        let row = (detail - self.min_kc) as usize;
        self.keysyms.get(row * self.per_kc + col).copied().unwrap_or(0)
    }
}

/// `MappingNotify` kinds that change keycode -> keysym decoding (keyboard table or modifiers).
pub fn mapping_reload_needed(request: Mapping) -> bool {
    request == Mapping::KEYBOARD || request == Mapping::MODIFIER
}

/// Convert an X11 keysym to `char`: Latin-1, Unicode `0x0100xxxx` and the Ukrainian legacy
/// Cyrillic `0x06xx` letters via `nfua_common_rs::xkb`, plus the numeric keypad.
pub fn keysym_to_char(ks: u32) -> Option<char> {
    match ks {
        0xffaa => Some('*'),
        0xffab => Some('+'),
        0xffad => Some('-'),
        0xffae => Some('.'),
        0xffaf => Some('/'),
        0xffb0..=0xffb9 => char::from_u32(b'0' as u32 + (ks - 0xffb0)),
        0xffbd => Some('='),
        _ => nfua_common_rs::xkb::keysym_to_char(ks),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_keysym_to_char_latin_and_ukrainian() {
        assert_eq!(keysym_to_char(0x0061), Some('a'));
        assert_eq!(keysym_to_char(0x0041), Some('A'));
        assert_eq!(keysym_to_char(0x06a4), Some('є'));
        assert_eq!(keysym_to_char(0x06b4), Some('Є'));
        assert_eq!(keysym_to_char(0x06a6), Some('і'));
        assert_eq!(keysym_to_char(0x06a7), Some('ї'));
        assert_eq!(keysym_to_char(0x06ad), Some('ґ'));
        assert_eq!(keysym_to_char(0x06cf), Some('о'));
        assert_eq!(keysym_to_char(0x0100_0456), Some('і'));
        assert_eq!(keysym_to_char(0xffb7), Some('7'));
        assert_eq!(keysym_to_char(0xffaa), Some('*'));
        assert_eq!(keysym_to_char(XK_ESCAPE), None);
    }

    #[test]
    fn test_keysym_to_char_has_no_non_ukrainian_legacy_cyrillic() {
        // Legacy keysyms for letters outside the Ukrainian alphabet decode to nothing.
        for ks in [0x06a3u32, 0x06b3, 0x06d9, 0x06dc, 0x06df, 0x06f9, 0x06fc, 0x06ff] {
            assert_eq!(keysym_to_char(ks), None, "keysym {ks:#x}");
        }
        assert_eq!(keysym_to_char(0x06e6), Some('Ф'));
        assert_eq!(keysym_to_char(0), None);
        assert_eq!(keysym_to_char(u32::MAX), None);
    }

    #[test]
    fn test_empty_keymap_never_panics() {
        let km = MultiGroupKeymap { min_kc: 8, per_kc: 0, keysyms: Vec::new() };
        assert_eq!(km.decode_char(0, 0xffff), None);
        assert_eq!(km.shortcut_keysym(255), 0);
        // per_kc larger than the table: out-of-range reads give 0, not a panic
        let km = MultiGroupKeymap { min_kc: 8, per_kc: 4, keysyms: vec![0x61] };
        assert_eq!(km.decode_char(8, 0), Some('a'));
        assert_eq!(km.decode_char(200, 3 << 13 | 3), None);
    }

    #[test]
    fn test_shortcut_keysym_latin_fallback_when_cyrillic_group_is_first() {
        // keycode 38 = physical "A" key, keycode 9 = Escape; 4 keysyms per keycode (2 groups)
        let mut table = vec![0u32; 4 * 2];
        // ua,us: group 0 = Cyrillic ef, group 1 = Latin a
        table[0..4].copy_from_slice(&[0x06c6, 0x06e6, 0x0061, 0x0041]);
        table[4..8].copy_from_slice(&[0xff1b, 0, 0xff1b, 0]);
        let km = MultiGroupKeymap { min_kc: 38, per_kc: 4, keysyms: table.clone() };
        assert_eq!(km.group0_keysym(38), 0x06c6);
        assert_eq!(km.shortcut_keysym(38), 0x0061, "Ctrl+A must still select all");
        assert_eq!(km.shortcut_keysym(39), 0xff1b, "function keys are unchanged");
        assert_eq!(km.decode_char(38, 0), Some('ф'), "typing still uses the active group");
        // us,ua: Latin first -> unchanged
        table[0..4].copy_from_slice(&[0x0061, 0x0041, 0x06c6, 0x06e6]);
        let km = MultiGroupKeymap { min_kc: 38, per_kc: 4, keysyms: table };
        assert_eq!(km.shortcut_keysym(38), 0x0061);
        assert_eq!(km.decode_char(38, 1 << 13), Some('ф'));
    }

    #[test]
    fn test_mapping_notify_kinds_that_reload_keymap() {
        assert!(mapping_reload_needed(Mapping::KEYBOARD));
        assert!(mapping_reload_needed(Mapping::MODIFIER));
        assert!(!mapping_reload_needed(Mapping::POINTER));
    }
}
