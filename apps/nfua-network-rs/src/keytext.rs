//! Layout-aware typing: which character a key press produces with the ACTIVE keyboard
//! layout (XKB group, AltGr level 3, Caps Lock), not just the first (Latin) group.
//!
//! Thin wrapper over the shared [`nfua_common_rs::xkb`] decoder so every NFUA text field
//! uses one keysym table (Ukrainian letters only) and one set of AltGr / Caps rules.

use nfua_common_rs::xkb::{self, CoreKeymap};
use x11rb::rust_connection::RustConnection;

/// The live keymap plus the server's AltGr modifier mask.
#[derive(Debug, Clone, Default)]
pub struct KeyText {
    keymap: CoreKeymap,
    level3_mask: u16,
}

impl KeyText {
    /// Read the core keyboard mapping (all groups) and the AltGr modifier from the server.
    pub fn load(conn: &RustConnection) -> Self {
        let keymap = CoreKeymap::from_connection(conn);
        let level3_mask = xkb::level3_mask(conn, &keymap);
        Self {
            keymap,
            level3_mask,
        }
    }

    #[cfg(test)]
    pub fn from_keymap(keymap: CoreKeymap, level3_mask: u16) -> Self {
        Self {
            keymap,
            level3_mask,
        }
    }

    /// Character typed by `keycode` with modifier/group `state`, if it is printable.
    pub fn typed_char(&self, keycode: u8, state: u16) -> Option<char> {
        let sym = self
            .keymap
            .lookup_with_level3(keycode, state, self.level3_mask);
        xkb::keysym_to_char(sym).filter(|c| !c.is_control())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G2: u16 = 1 << 13;
    const SHIFT: u16 = 1;
    const CAPS: u16 = 2;
    const ALTGR: u16 = xkb::STATE_MOD5;

    /// us,ua keymap with 8 columns per key (G1L1 G1L2 G2L1 G2L2 G1L3 G1L4 G2L3 G2L4),
    /// min keycode 8: Esc, f/а, ]/ї, '/є, s/і, u/г (AltGr ґ), 1/!.
    fn us_ua() -> KeyText {
        let rows: [[u32; 8]; 7] = [
            [0xff1b, 0, 0, 0, 0, 0, 0, 0],
            [0x66, 0x46, 0x6c1, 0x6e1, 0, 0, 0, 0],
            [0x5d, 0x7d, 0x6a7, 0x6b7, 0, 0, 0, 0],
            [0x27, 0x22, 0x6a4, 0x6b4, 0, 0, 0, 0],
            [0x73, 0x53, 0x6a6, 0x6b6, 0, 0, 0, 0],
            [0x75, 0x55, 0x6c7, 0x6e7, 0, 0, 0x6ad, 0x6bd],
            [0x31, 0x21, 0, 0, 0, 0, 0, 0],
        ];
        let flat: Vec<u32> = rows.iter().flat_map(|r| r.iter().copied()).collect();
        KeyText::from_keymap(CoreKeymap::from_parts(8, 8, flat), xkb::DEFAULT_LEVEL3_MASK)
    }

    #[test]
    fn latin_group_types_latin() {
        let k = us_ua();
        assert_eq!(k.typed_char(9, 0), Some('f'));
        assert_eq!(k.typed_char(9, SHIFT), Some('F'));
    }

    #[test]
    fn ukrainian_group_types_cyrillic_not_latin() {
        let k = us_ua();
        assert_eq!(k.typed_char(9, G2), Some('а'));
        assert_eq!(k.typed_char(9, G2 | SHIFT), Some('А'));
        assert_eq!(k.typed_char(10, G2), Some('ї'));
        assert_eq!(k.typed_char(11, G2 | SHIFT), Some('Є'));
        assert_eq!(k.typed_char(12, G2), Some('і'));
        // Caps Lock flips letters in the Ukrainian group too; Shift+Caps is lowercase.
        assert_eq!(k.typed_char(9, G2 | CAPS), Some('А'));
        assert_eq!(k.typed_char(9, G2 | CAPS | SHIFT), Some('а'));
    }

    #[test]
    fn altgr_types_ukrainian_ghe_with_upturn() {
        let k = us_ua();
        assert_eq!(k.typed_char(13, G2), Some('г'));
        assert_eq!(k.typed_char(13, G2 | ALTGR), Some('ґ'));
        assert_eq!(k.typed_char(13, G2 | ALTGR | SHIFT), Some('Ґ'));
    }

    #[test]
    fn single_group_key_falls_back_to_group_zero() {
        let k = us_ua();
        assert_eq!(k.typed_char(14, G2), Some('1'));
        assert_eq!(k.typed_char(14, G2 | SHIFT), Some('!'));
    }

    #[test]
    fn non_printable_and_unknown_keycodes_type_nothing() {
        let k = us_ua();
        assert_eq!(k.typed_char(8, 0), None); // Escape
        assert_eq!(k.typed_char(3, 0), None); // below min keycode
        assert_eq!(k.typed_char(200, 0), None); // past the table
        assert_eq!(KeyText::default().typed_char(9, 0), None); // empty keymap
    }

    #[test]
    fn only_ukrainian_cyrillic_keysyms_decode() {
        for (sym, ch) in [(0x6ad, 'ґ'), (0x6bd, 'Ґ'), (0x6a4, 'є'), (0x6a6, 'і'), (0x6a7, 'ї')] {
            assert_eq!(xkb::keysym_to_char(sym), Some(ch));
        }
        // Letters that are not in the Ukrainian alphabet are never produced.
        for sym in [0x6a3, 0x6b3, 0x6d9, 0x6dc, 0x6df, 0x6f9, 0x6fc, 0x6ff] {
            assert_eq!(xkb::keysym_to_char(sym), None, "keysym {sym:#x}");
        }
        assert_eq!(xkb::keysym_to_char(0x0100_0491), Some('ґ'));
        assert_eq!(xkb::keysym_to_char(0xff0d), None);
    }
}
