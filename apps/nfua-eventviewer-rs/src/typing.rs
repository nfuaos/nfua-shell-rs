//! Layout-aware text typing for the Event Viewer's free-text fields (search box, filter
//! keywords, custom view name, save path).
//!
//! Shortcuts and the Event ID / unit fields keep using the layout-independent group-0 keysym
//! (`PhysicalKeys`), so `F5`, `Ctrl+F` or `1,3,5-99` work whatever layout is active. Free-text
//! fields need the character of the *active* layout group, or a user on a Ukrainian layout
//! could only ever type Latin letters there. Decoding (XKB group, Shift, Caps Lock, AltGr and
//! the legacy Cyrillic keysyms) comes from the shared `nfua_common_rs::xkb` module.

use nfua_common_rs::xkb::{self, CoreKeymap};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, KeyButMask};
use x11rb::rust_connection::RustConnection;

/// Ask the server to report the active XKB group in bits 13-14 of core key events. Without
/// this every key press looks like the first layout.
pub fn enable_group_reporting(conn: &RustConnection) -> bool {
    xkb::enable_xkb_text_input(conn).is_some()
}

/// The character a key press types in the active layout group, if it types one.
///
/// The key's keysym row is read on every press (one tiny round trip per keystroke), so layout
/// changes never leave a stale cached keymap behind.
pub fn typed_char(conn: &RustConnection, keycode: u8, state: KeyButMask) -> Option<char> {
    if keycode < conn.setup().min_keycode {
        return None;
    }
    let rep = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    decode_row(&rep.keysyms, state)
}

/// Decode one keycode's keysym row (`[g1 lower, g1 upper, g2 lower, g2 upper, ...]`) under a
/// core event `state`. Control characters and function keys type nothing.
pub fn decode_row(row: &[u32], state: KeyButMask) -> Option<char> {
    const KC: u8 = 8;
    let map = CoreKeymap::from_parts(KC, row.len(), row.to_vec());
    xkb::keysym_to_char(map.lookup(KC, u16::from(state))).filter(|c| !c.is_control())
}

/// Insert `ch` at char index `cursor` (clamped to the text length); returns the new cursor.
pub fn insert_at(text: &mut String, cursor: usize, ch: char) -> usize {
    let idx = cursor.min(text.chars().count());
    let byte = text.char_indices().nth(idx).map_or(text.len(), |(b, _)| b);
    text.insert(byte, ch);
    idx + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUP2: u16 = 1 << 13;

    #[test]
    fn test_active_group_types_ukrainian_letters() {
        let a_key = [0x61, 0x41, 0x6c6, 0x6e6]; // a A ф Ф
        let s_key = [0x73, 0x53, 0x6a6, 0x6b6]; // s S і І
        let digit_key = [0x35, 0x25, 0, 0];
        let g2 = KeyButMask::from(GROUP2);
        assert_eq!(decode_row(&a_key, KeyButMask::default()), Some('a'));
        assert_eq!(decode_row(&a_key, KeyButMask::SHIFT), Some('A'));
        assert_eq!(decode_row(&a_key, KeyButMask::LOCK), Some('A'), "Caps Lock");
        assert_eq!(decode_row(&a_key, g2), Some('ф'));
        assert_eq!(decode_row(&a_key, g2 | KeyButMask::SHIFT), Some('Ф'));
        assert_eq!(decode_row(&s_key, g2), Some('і'));
        assert_eq!(decode_row(&s_key, g2 | KeyButMask::LOCK), Some('І'));
        assert_eq!(decode_row(&digit_key, g2), Some('5'));
    }

    #[test]
    fn test_non_text_keys_and_malformed_rows_type_nothing() {
        let g2 = KeyButMask::from(GROUP2);
        assert_eq!(decode_row(&[0xff0d, 0, 0, 0], g2), None, "Return");
        assert_eq!(decode_row(&[0xff08], KeyButMask::default()), None, "BackSpace");
        assert_eq!(decode_row(&[0x0100_0007], KeyButMask::default()), None, "U+0007 BEL");
        assert_eq!(decode_row(&[], g2), None);
        assert_eq!(decode_row(&[0], KeyButMask::default()), None);
        assert_eq!(decode_row(&[0xffff_ffff, 0xdead_beef], KeyButMask::SHIFT), None);
    }

    #[test]
    fn test_insert_at_is_char_indexed_and_clamped() {
        let mut s = String::from("їжак");
        assert_eq!(insert_at(&mut s, 2, 'X'), 3);
        assert_eq!(s, "їжXак");
        assert_eq!(insert_at(&mut s, 999, 'є'), 6);
        assert_eq!(s, "їжXакє");
        let mut e = String::new();
        assert_eq!(insert_at(&mut e, 5, 'a'), 1);
        assert_eq!(e, "a");
    }
}
