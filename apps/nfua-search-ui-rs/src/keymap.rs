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
    core: nfua_common_rs::xkb::CoreKeymap,
    level3_mask: u16,
}

impl MultiGroupKeymap {
    pub fn from_connection(conn: &RustConnection) -> Self {
        let _ = nfua_common_rs::xkb::enable_xkb_text_input(conn);
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        if let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) {
            if let Ok(rep) = cookie.reply() {
                let per_kc = rep.keysyms_per_keycode as usize;
                let core = nfua_common_rs::xkb::CoreKeymap::from_parts(
                    min_kc,
                    per_kc,
                    rep.keysyms.clone(),
                );
                let level3_mask = nfua_common_rs::xkb::level3_mask(conn, &core);
                return Self {
                    min_kc,
                    per_kc,
                    keysyms: rep.keysyms,
                    core,
                    level3_mask,
                };
            }
        }
        Self::from_parts(min_kc, 0, Vec::new())
    }

    pub fn from_parts(min_kc: u8, per_kc: usize, keysyms: Vec<u32>) -> Self {
        let core = nfua_common_rs::xkb::CoreKeymap::from_parts(min_kc, per_kc, keysyms.clone());
        Self {
            min_kc,
            per_kc,
            keysyms,
            core,
            level3_mask: nfua_common_rs::xkb::DEFAULT_LEVEL3_MASK,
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

    /// Resolve the keysym for `detail` and `state` via `nfua_common_rs::xkb::CoreKeymap`
    /// (honoring XKB group bits 13..14, Shift, CapsLock, AltGr, and keypad NumLock).
    pub fn keysym_for_event(&self, detail: u8, state: u16) -> u32 {
        self.core.lookup_with_level3(detail, state, self.level3_mask)
    }

    /// Decode a `KeyPress` into a printable Unicode character (supports US Latin,
    /// Ukrainian Cyrillic, AltGr, and NumLock keypad).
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

/// Convert an X11 keysym to `char`: Latin-1, Unicode `0x0100xxxx`, printable numeric keypad,
/// and Ukrainian legacy Cyrillic `0x06xx` letters via `nfua_common_rs::xkb`.
pub fn keysym_to_char(ks: u32) -> Option<char> {
    nfua_common_rs::xkb::keysym_to_char(ks)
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
        let km = MultiGroupKeymap::from_parts(8, 0, Vec::new());
        assert_eq!(km.decode_char(0, 0xffff), None);
        assert_eq!(km.shortcut_keysym(255), 0);
        // per_kc larger than the table: out-of-range reads give 0, not a panic
        let km = MultiGroupKeymap::from_parts(8, 4, vec![0x61]);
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
        let km = MultiGroupKeymap::from_parts(38, 4, table.clone());
        assert_eq!(km.group0_keysym(38), 0x06c6);
        assert_eq!(km.shortcut_keysym(38), 0x0061, "Ctrl+A must still select all");
        assert_eq!(km.shortcut_keysym(39), 0xff1b, "function keys are unchanged");
        assert_eq!(km.decode_char(38, 0), Some('ф'), "typing still uses the active group");
        // us,ua: Latin first -> unchanged
        table[0..4].copy_from_slice(&[0x0061, 0x0041, 0x06c6, 0x06e6]);
        let km = MultiGroupKeymap::from_parts(38, 4, table);
        assert_eq!(km.shortcut_keysym(38), 0x0061);
        assert_eq!(km.decode_char(38, 1 << 13), Some('ф'));
    }

    #[test]
    fn test_numpad_numlock_and_ukrainian_group() {
        // Keycode 87 = KP_End (0xff9c) / KP_1 (0xffb1); keycode 42 = g / G / п / П + AltGr ґ / Ґ
        let table = vec![
            0xff9c, 0xffb1, 0, 0, 0, 0, // kc 87: KP_End / KP_1
            0x0067, 0x0047, 0x06d0, 0x06f0, 0x06ad, 0x06bd, // kc 88: g G п П ґ Ґ
        ];
        let km = MultiGroupKeymap::from_parts(87, 6, table);
        // NumLock off -> KP_End (non-printable navigation)
        assert_eq!(km.decode_char(87, 0), None);
        // NumLock on (Mod2 = 0x10) -> '1'
        assert_eq!(km.decode_char(87, nfua_common_rs::xkb::STATE_MOD2), Some('1'));
        // NumLock + Shift -> KP_End (Shift inverts NumLock)
        assert_eq!(
            km.decode_char(
                87,
                nfua_common_rs::xkb::STATE_MOD2 | nfua_common_rs::xkb::STATE_SHIFT
            ),
            None
        );
        // Ukrainian group 1 + AltGr -> 'ґ', Shift+AltGr -> 'Ґ'
        let g1 = 1u16 << 13;
        assert_eq!(km.decode_char(88, g1), Some('п'));
        assert_eq!(km.decode_char(88, g1 | nfua_common_rs::xkb::DEFAULT_LEVEL3_MASK), Some('ґ'));
        assert_eq!(
            km.decode_char(
                88,
                g1 | nfua_common_rs::xkb::DEFAULT_LEVEL3_MASK | nfua_common_rs::xkb::STATE_SHIFT
            ),
            Some('Ґ')
        );
    }

    #[test]
    fn test_mapping_notify_kinds_that_reload_keymap() {
        assert!(mapping_reload_needed(Mapping::KEYBOARD));
        assert!(mapping_reload_needed(Mapping::MODIFIER));
        assert!(!mapping_reload_needed(Mapping::POINTER));
    }
}
