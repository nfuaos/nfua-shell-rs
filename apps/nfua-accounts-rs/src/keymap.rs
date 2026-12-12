//! Layout-aware text input for the account name, password, description and group fields.
//!
//! The shared `PhysicalKeys` table only knows group 0 (the first layout), which is right for
//! shortcuts (Ctrl+C works in any layout) but wrong for typed text. The multi-group table, the
//! XKB opt-in and the Ukrainian keysym decoder live in [`nfua_common_rs::xkb`]; this module
//! only keeps the app's historical names so the call sites stay unchanged.

pub use nfua_common_rs::xkb::{enable_xkb_text_input, keysym_to_char};

/// Full multi-group core keymap (the shared [`nfua_common_rs::xkb::CoreKeymap`]).
pub type TextKeymap = nfua_common_rs::xkb::CoreKeymap;

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::xkb::is_xkb_keymap_change;

    // Two keycodes (min 10), 4 columns: [us lower, us upper, ua lower, ua upper].
    fn us_ua() -> TextKeymap {
        TextKeymap::from_parts(
            10,
            4,
            vec![
                0x0061, 0x0041, 0x06c6, 0x06e6, // a A ф Ф
                0x0073, 0x0053, 0x06a6, 0x06b6, // s S і І
            ],
        )
    }

    #[test]
    fn group_bits_pick_the_active_layout() {
        let km = us_ua();
        assert_eq!(keysym_to_char(km.lookup(10, 0)), Some('a'));
        assert_eq!(keysym_to_char(km.lookup(10, 1)), Some('A'));
        let g1 = 1 << 13;
        assert_eq!(keysym_to_char(km.lookup(10, g1)), Some('ф'));
        assert_eq!(keysym_to_char(km.lookup(10, g1 | 1)), Some('Ф'));
        assert_eq!(keysym_to_char(km.lookup(11, g1)), Some('і'));
        // Caps Lock flips letters, Caps+Shift gives lower case again.
        assert_eq!(keysym_to_char(km.lookup(11, g1 | 2)), Some('І'));
        assert_eq!(keysym_to_char(km.lookup(11, g1 | 2 | 1)), Some('і'));
        // AltGr (Mod5) reaches level 3/4 of the active group.
        let km3 = TextKeymap::from_parts(10, 7, vec![0x06c7, 0x06e7, 0x06c7, 0x06e7, 0x06ad, 0x06bd, 0x06ad]);
        assert_eq!(keysym_to_char(km3.lookup(10, 0x80)), Some('ґ'));
        assert_eq!(keysym_to_char(km3.lookup(10, 0x80 | 1)), Some('Ґ'));
        assert_eq!(keysym_to_char(km3.lookup(10, 0)), Some('г'));
        // `us,ua`: group 2's third level packed into columns 4/5.
        let km_usua = TextKeymap::from_parts(10, 6, vec![0x75, 0x55, 0x06c7, 0x06e7, 0x06ad, 0x06bd]);
        assert_eq!(keysym_to_char(km_usua.lookup(10, (1 << 13) | 0x80)), Some('ґ'));
        assert_eq!(keysym_to_char(km_usua.lookup(10, 1 << 13)), Some('г'));
        assert_eq!(keysym_to_char(km_usua.lookup(10, 0)), Some('u'));
        // Out of range keycodes are harmless.
        assert_eq!(km.lookup(3, 0), 0);
        assert_eq!(km.lookup(200, 0), 0);
    }

    #[test]
    fn xkb_keymap_change_events_are_recognised() {
        assert!(is_xkb_keymap_change(&[85, 0, 0, 0], 85)); // NewKeyboardNotify
        assert!(is_xkb_keymap_change(&[85 | 0x80, 1, 0, 0], 85)); // MapNotify (sent flag)
        assert!(!is_xkb_keymap_change(&[85, 2, 0, 0], 85)); // StateNotify: group switch only
        assert!(!is_xkb_keymap_change(&[86, 1], 85));
        assert!(!is_xkb_keymap_change(&[85], 85));
    }

    #[test]
    fn single_ukrainian_layout_and_unicode_keysyms_produce_text() {
        let km = TextKeymap::from_parts(10, 2, vec![0x06d1, 0x06f1, 0x0100_0491, 0]);
        assert_eq!(keysym_to_char(km.lookup(10, 0)), Some('я'));
        assert_eq!(keysym_to_char(km.lookup(10, 1)), Some('Я'));
        assert_eq!(keysym_to_char(km.lookup(11, 0)), Some('ґ'));
        assert_eq!(keysym_to_char(km.lookup(11, 1)), Some('Ґ'));
        for (ks, ch) in [(0x06a4, 'є'), (0x06a7, 'ї'), (0x06ad, 'ґ'), (0x00e9, 'é'), (0x20, ' ')] {
            assert_eq!(keysym_to_char(ks), Some(ch));
        }
        // Function keys and control code points never become text.
        for ks in [0xff0d, 0xff08, 0xffbe, 0x0100_0008, 0x0100_007f] {
            assert_eq!(keysym_to_char(ks), None, "{ks:#x}");
        }
    }

    #[test]
    fn russian_only_legacy_keysyms_never_become_text() {
        // Cyrillic_io / IO / yeru / YERU / e / E / hardsign / HARDSIGN (keysymdef.h): not in the
        // Ukrainian alphabet, so they never type anything.
        for ks in [0x06a3, 0x06b3, 0x06d9, 0x06f9, 0x06dc, 0x06fc, 0x06df, 0x06ff] {
            assert_eq!(keysym_to_char(ks), None, "{ks:#x}");
        }
    }

    #[test]
    fn empty_or_short_keymaps_never_panic() {
        let empty = TextKeymap::from_parts(8, 0, Vec::new());
        assert_eq!(empty.lookup(9, 0), 0);
        // Declared 4 columns but the table is cut short mid-row.
        let short = TextKeymap::from_parts(8, 4, vec![0x61, 0x41]);
        assert_eq!(keysym_to_char(short.lookup(8, 0)), Some('a'));
        assert_eq!(short.lookup(8, 3 << 13), 0x61);
        assert_eq!(short.lookup(9, 0), 0);
        assert_eq!(short.lookup(255, 0xffff), 0);
    }
}
