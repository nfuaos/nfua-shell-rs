//! Full X11 US + Ukrainian Cyrillic keyboard layout decoder.
//!
//! Decodes X11 `KeyPress` events into printable Unicode characters across XKB groups
//! (Group 0 = US Latin, Group 1 = Ukrainian Cyrillic) while keeping shortcuts
//! layout-independent via group-0 physical keysyms.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;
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

/// Convert an X11 keysym (Latin-1, Unicode `0x0100xxxx`, legacy Cyrillic `0x06xx`, or numpad) to `char`.
pub fn keysym_to_char(ks: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&ks) || (0x00a0..=0x00ff).contains(&ks) {
        return char::from_u32(ks);
    }
    if (0x0100_0000..=0x0110_ffff).contains(&ks) {
        let cp = ks - 0x0100_0000;
        let ch = char::from_u32(cp)?;
        return if !ch.is_control() { Some(ch) } else { None };
    }
    // Numpad keys
    match ks {
        0xffaa => return Some('*'),
        0xffab => return Some('+'),
        0xffad => return Some('-'),
        0xffae => return Some('.'),
        0xffaf => return Some('/'),
        0xffb0..=0xffb9 => return char::from_u32(b'0' as u32 + (ks - 0xffb0)),
        0xffbd => return Some('='),
        _ => {}
    }
    // Legacy X11 Cyrillic keysyms (including full Ukrainian alphabet: є/Є, і/І, ї/Ї, ґ/Ґ)
    let cyr = match ks {
        0x06a1 => 'ђ',
        0x06a2 => 'ѓ',
        0x06a3 => 'ё',
        0x06a4 => 'є',
        0x06a5 => 'ѕ',
        0x06a6 => 'і',
        0x06a7 => 'ї',
        0x06a8 => 'ј',
        0x06a9 => 'љ',
        0x06aa => 'њ',
        0x06ab => 'ћ',
        0x06ac => 'ќ',
        0x06ad => 'ґ',
        0x06ae => 'ў',
        0x06af => 'џ',
        0x06b0 => '№',
        0x06b1 => 'Ђ',
        0x06b2 => 'Ѓ',
        0x06b3 => 'Ё',
        0x06b4 => 'Є',
        0x06b5 => 'Ѕ',
        0x06b6 => 'І',
        0x06b7 => 'Ї',
        0x06b8 => 'Ј',
        0x06b9 => 'Љ',
        0x06ba => 'Њ',
        0x06bb => 'Ћ',
        0x06bc => 'Ќ',
        0x06bd => 'Ґ',
        0x06be => 'Ў',
        0x06bf => 'Џ',
        0x06c0 => 'ю',
        0x06c1 => 'а',
        0x06c2 => 'б',
        0x06c3 => 'ц',
        0x06c4 => 'д',
        0x06c5 => 'е',
        0x06c6 => 'ф',
        0x06c7 => 'г',
        0x06c8 => 'х',
        0x06c9 => 'и',
        0x06ca => 'й',
        0x06cb => 'к',
        0x06cc => 'л',
        0x06cd => 'м',
        0x06ce => 'н',
        0x06cf => 'о',
        0x06d0 => 'п',
        0x06d1 => 'я',
        0x06d2 => 'р',
        0x06d3 => 'с',
        0x06d4 => 'т',
        0x06d5 => 'у',
        0x06d6 => 'ж',
        0x06d7 => 'в',
        0x06d8 => 'ь',
        0x06d9 => 'ы',
        0x06da => 'з',
        0x06db => 'ш',
        0x06dc => 'э',
        0x06dd => 'щ',
        0x06de => 'ч',
        0x06df => 'ъ',
        0x06e0 => 'Ю',
        0x06e1 => 'А',
        0x06e2 => 'Б',
        0x06e3 => 'Ц',
        0x06e4 => 'Д',
        0x06e5 => 'Е',
        0x06e6 => 'Ф',
        0x06e7 => 'Г',
        0x06e8 => 'Х',
        0x06e9 => 'И',
        0x06ea => 'Й',
        0x06eb => 'К',
        0x06ec => 'Л',
        0x06ed => 'М',
        0x06ee => 'Н',
        0x06ef => 'О',
        0x06f0 => 'П',
        0x06f1 => 'Я',
        0x06f2 => 'Р',
        0x06f3 => 'С',
        0x06f4 => 'Т',
        0x06f5 => 'У',
        0x06f6 => 'Ж',
        0x06f7 => 'В',
        0x06f8 => 'Ь',
        0x06f9 => 'Ы',
        0x06fa => 'З',
        0x06fb => 'Ш',
        0x06fc => 'Э',
        0x06fd => 'Щ',
        0x06fe => 'Ч',
        0x06ff => 'Ъ',
        _ => return None,
    };
    Some(cyr)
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
}
