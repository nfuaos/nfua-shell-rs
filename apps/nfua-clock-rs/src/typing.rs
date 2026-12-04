//! Layout-aware text typing for the Clock's name fields.
//!
//! Shortcuts and the length / time fields use the layout-independent group-0 keysym (so
//! `5m` or `07:30` type the same whatever layout is active). Name fields instead need the
//! character of the *active* layout group, or a user on a Ukrainian layout could only ever
//! type Latin letters there.

use nfua_common_rs::xkb::{self, CoreKeymap};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, KeyButMask};
use x11rb::rust_connection::RustConnection;

/// Tell the server this client understands XKB, so core key events carry the active
/// layout group in bits 13-14 of `state`. A client that never does this gets the group
/// stripped, and every key press looks like the first layout.
pub fn enable_xkb_group_reporting(conn: &RustConnection) -> bool {
    xkb::enable_xkb_text_input(conn).is_some()
}

/// The character a key press types in the active layout group, if it types one.
///
/// The key's keysym row is read from the server on every press: layouts can be added or
/// reordered at any time, and one small round trip per keystroke is nothing at typing speed.
pub fn typed_char(conn: &RustConnection, keycode: u8, state: KeyButMask) -> Option<char> {
    if keycode < conn.setup().min_keycode {
        return None;
    }
    let rep = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    // A one-keycode reply holds exactly that key's keysym row.
    decode_row(&rep.keysyms, state)
}

/// Decode one keycode's keysym row (`[g1 lower, g1 upper, g2 lower, g2 upper, ...]`)
/// under a core event `state` (group in bits 13-14, Shift, Caps Lock, AltGr on Mod5).
pub fn decode_row(row: &[u32], state: KeyButMask) -> Option<char> {
    const KC: u8 = 8;
    let map = CoreKeymap::from_parts(KC, row.len(), row.to_vec());
    keysym_to_char(map.lookup(KC, u16::from(state)))
}

/// Printable character of a keysym: the shared decoder (ASCII, Latin-1, Unicode keysyms and
/// the Ukrainian letters of the legacy Cyrillic block) plus the keypad digits.
pub fn keysym_to_char(ks: u32) -> Option<char> {
    match ks {
        0xffb0..=0xffb9 => char::from_u32(u32::from(b'0') + (ks - 0xffb0)),
        0xffae => Some('.'),
        _ => xkb::keysym_to_char(ks),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUP2: u16 = 1 << 13;

    #[test]
    fn test_active_group_types_ukrainian_letters() {
        // Rows laid out like a US + Ukrainian keymap: [g1 lower, g1 upper, g2 lower, g2 upper].
        let a_key = [0x61, 0x41, 0x6c6, 0x6e6]; // a A ф Ф
        let s_key = [0x73, 0x53, 0x6a6, 0x6b6]; // s S і І
        let digit_key = [0x35, 0x25, 0, 0]; // nothing in group 2: keeps its group-1 character
        let g2 = KeyButMask::from(GROUP2);
        assert_eq!(decode_row(&a_key, KeyButMask::default()), Some('a'));
        assert_eq!(decode_row(&a_key, KeyButMask::SHIFT), Some('A'));
        assert_eq!(decode_row(&a_key, g2), Some('ф'));
        assert_eq!(decode_row(&a_key, g2 | KeyButMask::SHIFT), Some('Ф'));
        assert_eq!(decode_row(&s_key, g2), Some('і'));
        assert_eq!(decode_row(&s_key, g2 | KeyButMask::LOCK), Some('І'));
        assert_eq!(
            decode_row(&s_key, g2 | KeyButMask::LOCK | KeyButMask::SHIFT),
            Some('і')
        );
        assert_eq!(decode_row(&digit_key, g2), Some('5'));
        assert_eq!(decode_row(&[0xff0d, 0, 0, 0], g2), None, "Return types nothing");
        assert_eq!(decode_row(&[], g2), None);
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
        assert_eq!(keysym_to_char(0xff0d), None);
        assert_eq!(keysym_to_char(0xffe1), None);
    }

    #[test]
    fn test_keysym_decoder_types_only_ukrainian_cyrillic() {
        // Legacy Cyrillic keysyms outside the Ukrainian alphabet type nothing.
        for ks in [0x6a3, 0x6b3, 0x6d9, 0x6f9, 0x6dc, 0x6fc, 0x6df, 0x6ff, 0x6a1, 0x6ae] {
            assert_eq!(keysym_to_char(ks), None, "keysym {ks:#x}");
        }
        // Lower- and upper-case Ukrainian letters still decode.
        assert_eq!(keysym_to_char(0x6c1), Some('а'));
        assert_eq!(keysym_to_char(0x6e1), Some('А'));
        assert_eq!(keysym_to_char(0x6a7), Some('ї'));
        assert_eq!(keysym_to_char(0x6b7), Some('Ї'));
    }

    #[test]
    fn test_decode_row_survives_malformed_rows() {
        // Odd-length / short rows and out-of-range groups never panic.
        let g3 = KeyButMask::from(3u16 << 13);
        assert_eq!(decode_row(&[0x61], g3), Some('a'));
        assert_eq!(decode_row(&[0x61], KeyButMask::SHIFT), Some('A'));
        assert_eq!(decode_row(&[0, 0, 0], KeyButMask::default()), None);
        assert_eq!(decode_row(&[0x6a6, 0x6b6, 0x6a7], g3 | KeyButMask::LOCK), Some('І'));
    }
}
