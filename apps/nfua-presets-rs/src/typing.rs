//! Layout-aware text typing for the editor's text fields (preset name, pattern name,
//! program rule, list filter).
//!
//! Shortcuts keep using the layout-independent group-0 keysym. Text fields instead need the
//! character of the *active* layout group, or a user on a Ukrainian layout could only ever
//! type Latin letters there. The keysym rules (XKB group, Shift, Caps Lock, AltGr, the
//! Ukrainian keysym block) come from the shared [`nfua_common_rs::xkb`] decoder; this module
//! only adds the per-press keymap read and keypad digits.

use nfua_common_rs::xkb::{self, CoreKeymap};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, KeyButMask};
use x11rb::rust_connection::RustConnection;

/// Tell the server this client understands XKB, so core key events carry the active
/// layout group in bits 13-14 of `state`.
pub fn enable_xkb_group_reporting(conn: &RustConnection) -> bool {
    xkb::enable_xkb_text_input(conn).is_some()
}

/// The character a key press types in the active layout group, if it types one.
///
/// The key's keysym row is read from the server on every press: a table cached at start
/// would go stale when layouts are added or reordered. One small round trip per keystroke
/// is nothing at typing speed.
pub fn typed_char(conn: &RustConnection, keycode: u8, state: KeyButMask) -> Option<char> {
    if keycode < conn.setup().min_keycode {
        return None;
    }
    let rep = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    decode_row(keycode, &rep.keysyms, state)
}

/// Decode one keycode's keysym row (core columns `G1L1 G1L2 G2L1 G2L2 G1L3 G1L4 ...`)
/// under a core event `state`.
pub fn decode_row(keycode: u8, row: &[u32], state: KeyButMask) -> Option<char> {
    if row.is_empty() {
        return None;
    }
    let map = CoreKeymap::from_parts(keycode, row.len(), row.to_vec());
    keysym_to_char(map.lookup(keycode, u16::from(state)))
}

/// Printable character of a keysym: the shared decoder plus keypad digits / decimal point.
pub fn keysym_to_char(ks: u32) -> Option<char> {
    match ks {
        // Keypad 0..9 and the keypad decimal point (NumLock on)
        0xffb0..=0xffb9 => char::from_u32(u32::from(b'0') + (ks - 0xffb0)),
        0xffae => Some('.'),
        _ => xkb::keysym_to_char(ks),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUP2: u16 = 1 << 13;
    const MOD5: u16 = 1 << 7;
    const KC: u8 = 38;

    #[test]
    fn test_active_group_types_ukrainian_letters() {
        // Rows laid out like a US + Ukrainian keymap: [g1 lower, g1 upper, g2 lower, g2 upper].
        let a_key = [0x61, 0x41, 0x6c6, 0x6e6]; // a A ф Ф
        let s_key = [0x73, 0x53, 0x6a6, 0x6b6]; // s S і І
        let digit_key = [0x35, 0x25, 0, 0]; // nothing in group 2: keeps its group-1 character
        let g2 = KeyButMask::from(GROUP2);
        assert_eq!(decode_row(KC, &a_key, KeyButMask::default()), Some('a'));
        assert_eq!(decode_row(KC, &a_key, KeyButMask::SHIFT), Some('A'));
        assert_eq!(decode_row(KC, &a_key, g2), Some('ф'));
        assert_eq!(decode_row(KC, &a_key, g2 | KeyButMask::SHIFT), Some('Ф'));
        assert_eq!(decode_row(KC, &s_key, g2), Some('і'));
        assert_eq!(decode_row(KC, &s_key, g2 | KeyButMask::LOCK), Some('І'));
        assert_eq!(
            decode_row(KC, &s_key, g2 | KeyButMask::LOCK | KeyButMask::SHIFT),
            Some('і')
        );
        assert_eq!(decode_row(KC, &digit_key, g2), Some('5'));
        assert_eq!(decode_row(KC, &digit_key, g2 | KeyButMask::LOCK), Some('5'), "Caps ignores digits");
        assert_eq!(decode_row(KC, &[0xff0d, 0, 0, 0], g2), None, "Return types nothing");
        assert_eq!(decode_row(KC, &[], g2), None);
    }

    #[test]
    fn test_altgr_level3_types_ghe_with_upturn() {
        // A key with a third level in group 2 (e.g. a Ukrainian variant putting ґ on AltGr+г).
        let row = [0x75, 0x55, 0x6c7, 0x6e7, 0, 0, 0x6ad, 0x6bd]; // u U г Г - - ґ Ґ
        let g2 = KeyButMask::from(GROUP2);
        let altgr = KeyButMask::from(MOD5);
        assert_eq!(decode_row(KC, &row, g2), Some('г'));
        assert_eq!(decode_row(KC, &row, g2 | altgr), Some('ґ'));
        assert_eq!(decode_row(KC, &row, g2 | altgr | KeyButMask::SHIFT), Some('Ґ'));
    }

    #[test]
    fn test_keysym_to_char_covers_ukrainian_alphabet() {
        let typed: String = [
            0x6e1, 0x6c2, 0x6d7, 0x6c7, 0x6ad, 0x6c4, 0x6c5, 0x6a4, 0x6d6, 0x6da, 0x6c9, 0x6a6,
            0x6a7, 0x6ca, 0x6cb, 0x6cc, 0x6cd, 0x6ce, 0x6cf, 0x6d0, 0x6d2, 0x6d3, 0x6d4, 0x6d5,
            0x6c6, 0x6c8, 0x6c3, 0x6de, 0x6db, 0x6dd, 0x6d8, 0x6c0, 0x6d1,
        ]
        .iter()
        .filter_map(|&k| keysym_to_char(k))
        .collect();
        assert_eq!(typed, "Абвгґдеєжзиіїйклмнопрстуфхцчшщьюя");
        assert_eq!(keysym_to_char(0x6bd), Some('Ґ'));
        assert_eq!(keysym_to_char(0x6b0), Some('№'));
        assert_eq!(keysym_to_char(0x0100_2019), Some('\u{2019}'));
        assert_eq!(keysym_to_char(0xe9), Some('é'));
        assert_eq!(keysym_to_char(0xffb7), Some('7'));
        assert_eq!(keysym_to_char(0xffae), Some('.'));
        assert_eq!(keysym_to_char(0xff0d), None);
        assert_eq!(keysym_to_char(0xffe1), None);
        assert_eq!(keysym_to_char(0x0100_0007), None, "control code points never type");
    }
}
