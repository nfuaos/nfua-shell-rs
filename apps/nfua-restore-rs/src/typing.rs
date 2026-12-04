//! Layout-aware text typing for the Create dialog's description field.
//!
//! Shortcuts (Alt+N, Ctrl+A, ...) use the layout-independent group-0 keysym. The description
//! field instead needs the character of the *active* layout group (Ukrainian letters, AltGr
//! `ґ`, Caps Lock). Decoding lives in the shared [`nfua_common_rs::xkb`] module, so this app
//! carries no keysym table of its own.

use nfua_common_rs::xkb::{self, CoreKeymap};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, KeyButMask};
use x11rb::rust_connection::RustConnection;

/// Announce XKB awareness, so core key events carry the active layout group in bits 13-14
/// of `state`, and return the server's AltGr modifier mask (usually `Mod5`).
pub fn enable(conn: &RustConnection) -> u16 {
    let _ = xkb::enable_xkb_text_input(conn);
    xkb::level3_mask(conn, &CoreKeymap::from_connection(conn))
}

/// The character a key press types in the active layout group, if it types one.
///
/// The key's keysym row is read from the server on every press: layouts can be added or
/// reordered while the dialog is open, and one small round trip per keystroke is nothing at
/// typing speed.
pub fn typed_char(conn: &RustConnection, keycode: u8, state: KeyButMask, level3_mask: u16) -> Option<char> {
    if keycode < conn.setup().min_keycode {
        return None;
    }
    let rep = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    decode_row(keycode, &rep.keysyms, state, level3_mask)
}

/// Decode one keycode's full keysym row (`[G1L1, G1L2, G2L1, G2L2, G1L3, G1L4, ...]`) under
/// a core event `state`.
pub fn decode_row(keycode: u8, row: &[u32], state: KeyButMask, level3_mask: u16) -> Option<char> {
    if let Some(ch) = keypad_char(row, state) {
        return Some(ch);
    }
    let map = CoreKeymap::from_parts(keycode, row.len(), row.to_vec());
    xkb::keysym_to_char(map.lookup_with_level3(keycode, u16::from(state), level3_mask))
}

/// Keypad digits / decimal point: with Num Lock (`Mod2`) on, the keypad's second level
/// (`KP_7`, ...) types; Shift temporarily turns it back into navigation (`KP_Home`).
fn keypad_char(row: &[u32], state: KeyButMask) -> Option<char> {
    let num = state.contains(KeyButMask::MOD2) != state.contains(KeyButMask::SHIFT);
    if !num {
        return None;
    }
    match row.get(1).copied()? {
        ks @ 0xffb0..=0xffb9 => char::from_digit(ks - 0xffb0, 10),
        0xffae => Some('.'),
        0xffac => Some(','),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUP2: u16 = 1 << 13;
    const KC: u8 = 38;
    const L3: u16 = xkb::DEFAULT_LEVEL3_MASK;

    fn dec(row: &[u32], state: KeyButMask) -> Option<char> {
        decode_row(KC, row, state, L3)
    }

    #[test]
    fn test_active_group_types_ukrainian_letters() {
        // Rows laid out like a US + Ukrainian keymap: [g1 lower, g1 upper, g2 lower, g2 upper].
        let a_key = [0x61, 0x41, 0x6c6, 0x6e6]; // a A ф Ф
        let s_key = [0x73, 0x53, 0x6a6, 0x6b6]; // s S і І
        let digit_key = [0x35, 0x25, 0, 0]; // nothing in group 2: keeps its group-1 character
        let g2 = KeyButMask::from(GROUP2);
        assert_eq!(dec(&a_key, KeyButMask::default()), Some('a'));
        assert_eq!(dec(&a_key, KeyButMask::SHIFT), Some('A'));
        assert_eq!(dec(&a_key, g2), Some('ф'));
        assert_eq!(dec(&a_key, g2 | KeyButMask::SHIFT), Some('Ф'));
        assert_eq!(dec(&s_key, g2), Some('і'));
        assert_eq!(dec(&s_key, g2 | KeyButMask::LOCK), Some('І'));
        assert_eq!(dec(&s_key, g2 | KeyButMask::LOCK | KeyButMask::SHIFT), Some('і'));
        assert_eq!(dec(&digit_key, g2), Some('5'));
        assert_eq!(dec(&digit_key, g2 | KeyButMask::LOCK), Some('5'), "Caps Lock leaves digits");
        assert_eq!(dec(&[0xff0d, 0, 0, 0], g2), None, "Return types nothing");
        assert_eq!(dec(&[], g2), None);
    }

    #[test]
    fn test_altgr_types_ukrainian_ghe_with_upturn() {
        // г key on `us,ua`: group 2 has ґ/Ґ on levels 3/4 (packed into columns 4/5).
        let g_key = [0x75, 0x55, 0x6c7, 0x6e7, 0x6ad, 0x6bd];
        let g2 = KeyButMask::from(GROUP2);
        let altgr = KeyButMask::from(L3);
        assert_eq!(dec(&g_key, g2), Some('г'));
        assert_eq!(dec(&g_key, g2 | altgr), Some('ґ'));
        assert_eq!(dec(&g_key, g2 | altgr | KeyButMask::SHIFT), Some('Ґ'));
    }

    #[test]
    fn test_no_russian_only_letters_are_typed() {
        // Legacy Cyrillic keysyms for letters outside the Ukrainian alphabet: the shared
        // decoder never produces them, so the description field cannot receive them.
        for ks in [0x6d9u32, 0x6dc, 0x6df, 0x6a3, 0x6f9, 0x6fc, 0x6ff, 0x6b3] {
            assert_eq!(dec(&[ks, 0, 0, 0], KeyButMask::default()), None, "keysym {ks:#x}");
        }
    }

    #[test]
    fn test_ukrainian_alphabet_and_unicode_keysyms() {
        let typed: String = [
            0x6e1, 0x6c2, 0x6d7, 0x6c7, 0x6ad, 0x6c4, 0x6c5, 0x6a4, 0x6d6, 0x6da, 0x6c9, 0x6a6,
            0x6a7, 0x6ca, 0x6cb, 0x6cc, 0x6cd, 0x6ce, 0x6cf, 0x6d0, 0x6d2, 0x6d3, 0x6d4, 0x6d5,
            0x6c6, 0x6c8, 0x6c3, 0x6de, 0x6db, 0x6dd, 0x6d8, 0x6c0, 0x6d1,
        ]
        .iter()
        .filter_map(|&k| xkb::keysym_to_char(k))
        .collect();
        assert_eq!(typed, "Абвгґдеєжзиіїйклмнопрстуфхцчшщьюя");
        assert_eq!(dec(&[0x0100_2019, 0, 0, 0], KeyButMask::default()), Some('\u{2019}'));
        assert_eq!(dec(&[0xe9, 0, 0, 0], KeyButMask::default()), Some('é'));
        assert_eq!(dec(&[0xffe1, 0, 0, 0], KeyButMask::default()), None, "Shift_L");
    }

    #[test]
    fn test_keypad_digits_follow_num_lock() {
        let kp7 = [0xff95, 0xffb7, 0xff95, 0xffb7]; // KP_Home / KP_7
        let kp_dec = [0xff9f, 0xffae, 0, 0]; // KP_Delete / KP_Decimal
        let num = KeyButMask::MOD2;
        assert_eq!(dec(&kp7, num), Some('7'));
        assert_eq!(dec(&kp7, num | KeyButMask::from(GROUP2)), Some('7'));
        assert_eq!(dec(&kp7, KeyButMask::default()), None, "Num Lock off: navigation");
        assert_eq!(dec(&kp7, num | KeyButMask::SHIFT), None, "Shift flips back to navigation");
        assert_eq!(dec(&kp_dec, num), Some('.'));
        assert_eq!(dec(&[0x61, 0x41], num), Some('a'), "letters ignore Num Lock");
    }
}
