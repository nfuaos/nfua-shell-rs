//! Layout-aware text input for every text field (rule editors, search, dry-run preview).
//!
//! The shared `PhysicalKeys` table only knows group 0 (the first layout), which is right for
//! shortcuts (Ctrl+A works in any layout) but wrong for typed text: with the Ukrainian layout
//! active every letter came out as its Latin twin, and with a single Ukrainian layout the
//! legacy Cyrillic keysyms (`0x06xx`) were dropped entirely. This table reads every group from
//! the core keyboard mapping and picks the column from the XKB group bits of the key state.
//! The decoding itself is `nfua_common_rs::xkb`; this module only keeps the per-thread table.

use std::cell::RefCell;
use x11rb::rust_connection::RustConnection;

pub use nfua_common_rs::xkb::{enable_xkb_text_input, keysym_to_char};
use nfua_common_rs::xkb::{self, CoreKeymap};

/// Multi-group core keymap + the live AltGr modifier mask (shared decoding rules live in
/// `nfua_common_rs::xkb`, so every NFUA text field types Ukrainian / AltGr / Caps the same way).
#[derive(Debug, Clone, Default)]
pub struct TextKeymap {
    core: CoreKeymap,
    level3_mask: u16,
}

impl TextKeymap {
    pub fn from_connection(conn: &RustConnection) -> Self {
        let core = CoreKeymap::from_connection(conn);
        let level3_mask = xkb::level3_mask(conn, &core);
        Self { core, level3_mask }
    }

    #[cfg(test)]
    pub fn from_parts(min_kc: u8, per_kc: usize, keysyms: Vec<u32>) -> Self {
        Self {
            core: CoreKeymap::from_parts(min_kc, per_kc, keysyms),
            level3_mask: xkb::DEFAULT_LEVEL3_MASK,
        }
    }

    /// Keysym for `keycode` under the modifier/group `state` of a core KeyPress event
    /// (bit 0 = Shift, bit 1 = Lock, AltGr = level-3 modifier, bits 13-14 = XKB group).
    pub fn lookup(&self, keycode: u8, state: u16) -> u32 {
        self.core.lookup_with_level3(keycode, state, self.level3_mask)
    }
}

thread_local! {
    static ACTIVE: RefCell<TextKeymap> = RefCell::new(TextKeymap::default());
}

/// Re-read the text keymap of `conn` (startup, dialog open, layout reconfigured).
pub fn reload(conn: &RustConnection) {
    let km = TextKeymap::from_connection(conn);
    ACTIVE.with(|a| *a.borrow_mut() = km);
}

/// Install an explicit keymap (tests).
#[cfg(test)]
pub fn install(km: TextKeymap) {
    ACTIVE.with(|a| *a.borrow_mut() = km);
}

/// Printable character for a KeyPress `keycode` + `state` under the active layout group.
pub fn text_char(keycode: u8, state: u16) -> Option<char> {
    ACTIVE.with(|a| keysym_to_char(a.borrow().lookup(keycode, state)))
}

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
    fn text_fields_type_ukrainian_from_the_active_group() {
        // Regression: text fields used group 0 only, so the Ukrainian layout typed Latin letters.
        install(us_ua());
        let g1 = 1 << 13;
        assert_eq!(text_char(10, 0), Some('a'));
        assert_eq!(text_char(10, g1), Some('ф'));
        assert_eq!(text_char(10, g1 | 1), Some('Ф'));
        assert_eq!(text_char(11, g1), Some('і'));
        // Control-mask bits (Ctrl = 4) do not change the chosen layout column.
        assert_eq!(text_char(11, g1 | 4), Some('і'));
        install(TextKeymap::default());
        assert_eq!(text_char(10, g1), None, "empty table falls back to the group-0 path");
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
}
