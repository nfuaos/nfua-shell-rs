//! Layout-aware text decoding for key presses.
//!
//! Shortcuts (F-keys, Ctrl+letter, arrows) stay on the physical group-0 keys through
//! `PhysicalKeys`, so they work in every keyboard layout. Typed *text* must follow the
//! active layout instead: with a two-layout keyboard (for example `us,ua`) the second
//! layout's letters live in core-keymap columns 2/3. The core key event does not tell a
//! plain core-protocol client which layout group is active (the X server only reports it
//! through a `Mode_switch` modifier, which modern keymaps do not bind), so the group is
//! read from the event state when present and otherwise asked from XKB (`GetState`).
//! Keysyms become `char`s through `nfua_common_rs::xkb::keysym_to_char` (Latin-1, Unicode
//! and the Ukrainian letters of the legacy Cyrillic block).

use std::io::IoSlice;
use std::sync::OnceLock;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::ParseError;
use x11rb::protocol::xproto::{ConnectionExt, KeyButMask};
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::TryParse;

/// XKB core-keyboard device spec (`XkbUseCoreKbd`).
const XKB_USE_CORE_KBD: u16 = 0x0100;
const XKB_USE_EXTENSION: u8 = 0;
const XKB_GET_STATE: u8 = 4;

/// Raw 32-byte reply; only a couple of bytes are read.
struct RawReply([u8; 32]);

impl TryParse for RawReply {
    fn try_parse(value: &[u8]) -> Result<(Self, &[u8]), ParseError> {
        if value.len() < 32 {
            return Err(ParseError::InsufficientData);
        }
        let mut b = [0u8; 32];
        b.copy_from_slice(&value[..32]);
        Ok((Self(b), &value[32..]))
    }
}

/// Encode an 8-byte XKB request: major opcode, minor opcode, length 2 words, two u16 fields.
/// X11 requests use the client's byte order, which x11rb announces as native.
fn encode_xkb_request(major_opcode: u8, minor: u8, a: u16, b: u16) -> [u8; 8] {
    let len = 2u16.to_ne_bytes();
    let a = a.to_ne_bytes();
    let b = b.to_ne_bytes();
    [major_opcode, minor, len[0], len[1], a[0], a[1], b[0], b[1]]
}

fn xkb_request(conn: &RustConnection, req: [u8; 8]) -> Option<[u8; 32]> {
    let cookie = conn
        .send_request_with_reply::<RawReply>(&[IoSlice::new(&req)], Vec::new())
        .ok()?;
    cookie.reply().ok().map(|r| r.0)
}

/// XKB major opcode after a successful `UseExtension` (once per process: the app has one
/// X connection). `None` when the server has no usable XKB.
fn xkb_opcode(conn: &RustConnection) -> Option<u8> {
    static OPCODE: OnceLock<Option<u8>> = OnceLock::new();
    *OPCODE.get_or_init(|| {
        let info = conn.extension_information("XKEYBOARD").ok()??;
        let op = info.major_opcode;
        // wantedMajor 1, wantedMinor 0; reply byte 1 = supported
        let rep = xkb_request(conn, encode_xkb_request(op, XKB_USE_EXTENSION, 1, 0))?;
        (rep[1] != 0).then_some(op)
    })
}

/// Active (effective) layout group from XKB `GetState`; reply byte 12 = group.
fn query_group(conn: &RustConnection) -> Option<usize> {
    let op = xkb_opcode(conn)?;
    let rep = xkb_request(conn, encode_xkb_request(op, XKB_GET_STATE, XKB_USE_CORE_KBD, 0))?;
    Some(rep[12] as usize & 0x3)
}

#[derive(Debug, Clone, Default)]
pub struct TextKeymap {
    min_keycode: u8,
    per: usize,
    syms: Vec<u32>,
}

impl TextKeymap {
    pub fn from_connection(conn: &RustConnection) -> Self {
        let setup = conn.setup();
        let min_kc = setup.min_keycode;
        let count = setup.max_keycode.saturating_sub(min_kc).saturating_add(1);
        conn.get_keyboard_mapping(min_kc, count)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|rep| Self::from_raw(min_kc, rep.keysyms_per_keycode as usize, rep.keysyms))
            .unwrap_or_default()
    }

    pub fn from_raw(min_keycode: u8, per: usize, syms: Vec<u32>) -> Self {
        Self { min_keycode, per, syms }
    }

    fn col(&self, detail: u8, col: usize) -> u32 {
        if self.per == 0 || col >= self.per || detail < self.min_keycode {
            return 0;
        }
        let idx = (detail - self.min_keycode) as usize * self.per + col;
        self.syms.get(idx).copied().unwrap_or(0)
    }

    /// True when this key has a symbol in the second layout group.
    fn has_second_group(&self, detail: u8) -> bool {
        self.col(detail, 2) != 0
    }

    /// Keysym for this key in layout `group` at the shift level.
    pub fn keysym_in_group(&self, detail: u8, group: usize, shift: bool) -> u32 {
        // Only groups 1-2 have a fixed place in the core keymap (columns 0-1 / 2-3).
        let base = if group == 1 && self.has_second_group(detail) { 2 } else { 0 };
        let lower = self.col(detail, base);
        if !shift {
            return lower;
        }
        let upper = self.col(detail, base + 1);
        if upper != 0 {
            upper
        } else {
            // Single-keysym column: X11 derives the shifted level by case conversion.
            keysym_to_char(lower)
                .filter(|c| c.is_lowercase())
                .and_then(|c| c.to_uppercase().next())
                .map(|c| 0x0100_0000 + c as u32)
                .unwrap_or(lower)
        }
    }

    /// Typed character for a key press, following the active layout.
    /// `conn` is used to ask XKB for the group when the event state does not carry it.
    pub fn char_for(&self, conn: Option<&RustConnection>, detail: u8, state: KeyButMask) -> Option<char> {
        let mut group = nfua_common_rs::xkb::active_group(u16::from(state));
        if group == 0 && self.has_second_group(detail) {
            if let Some(g) = conn.and_then(query_group) {
                group = g;
            }
        }
        keysym_to_char(self.keysym_in_group(detail, group, state.contains(KeyButMask::SHIFT)))
    }
}

/// Shared decoder: Latin-1, Unicode keysyms and the Ukrainian letters of the legacy X11
/// Cyrillic block (the same table every NFUA app uses).
pub use nfua_common_rs::xkb::keysym_to_char;

#[cfg(test)]
mod tests {
    use super::*;

    const KC_G: u8 = 42;
    const KC_S: u8 = 39;
    const KC_1: u8 = 10;

    /// Minimal `us,ua` style keymap: keycodes 8.., 4 columns per key.
    fn us_ua() -> TextKeymap {
        let per = 4;
        let mut syms = vec![0u32; 256 * per];
        let mut set = |kc: u8, cols: [u32; 4]| {
            let i = (kc as usize - 8) * per;
            syms[i..i + 4].copy_from_slice(&cols);
        };
        set(KC_G, [0x67, 0x47, 0x6d0, 0x6f0]); // g G п П
        set(KC_S, [0x73, 0x53, 0x6a6, 0x6b6]); // s S і І
        set(KC_1, [0x31, 0x21, 0, 0]); // digit row not defined in group 2
        TextKeymap::from_raw(8, per, syms)
    }

    fn st(group: u16, shift: bool) -> KeyButMask {
        let mut raw = group << 13;
        if shift {
            raw |= u16::from(KeyButMask::SHIFT);
        }
        KeyButMask::from(raw)
    }

    #[test]
    fn xkb_request_layout() {
        let req = encode_xkb_request(135, XKB_GET_STATE, XKB_USE_CORE_KBD, 0);
        assert_eq!(req[0], 135);
        assert_eq!(req[1], 4, "GetState is XKB minor opcode 4");
        assert_eq!(u16::from_ne_bytes([req[2], req[3]]), 2, "request length in 4-byte words");
        assert_eq!(u16::from_ne_bytes([req[4], req[5]]), 0x0100, "core keyboard");
        assert_eq!(u16::from_ne_bytes([req[6], req[7]]), 0);
        let use_ext = encode_xkb_request(135, XKB_USE_EXTENSION, 1, 0);
        assert_eq!(use_ext[1], 0);
        assert_eq!(u16::from_ne_bytes([use_ext[4], use_ext[5]]), 1, "wanted XKB major version");
    }

    #[test]
    fn first_group_types_latin() {
        let km = us_ua();
        assert_eq!(km.char_for(None, KC_G, st(0, false)), Some('g'));
        assert_eq!(km.char_for(None, KC_G, st(0, true)), Some('G'));
    }

    #[test]
    fn second_group_types_ukrainian() {
        let km = us_ua();
        assert_eq!(km.char_for(None, KC_G, st(1, false)), Some('п'));
        assert_eq!(km.char_for(None, KC_G, st(1, true)), Some('П'));
        assert_eq!(km.char_for(None, KC_S, st(1, false)), Some('і'));
        assert_eq!(km.char_for(None, KC_S, st(1, true)), Some('І'));
    }

    #[test]
    fn empty_group_column_falls_back_to_first_group() {
        let km = us_ua();
        assert_eq!(km.char_for(None, KC_1, st(1, false)), Some('1'));
        assert_eq!(km.char_for(None, KC_1, st(1, true)), Some('!'));
    }

    #[test]
    fn ukrainian_letters_decode() {
        assert_eq!(keysym_to_char(0x6a4), Some('є'));
        assert_eq!(keysym_to_char(0x6b4), Some('Є'));
        assert_eq!(keysym_to_char(0x6a7), Some('ї'));
        assert_eq!(keysym_to_char(0x6b7), Some('Ї'));
        assert_eq!(keysym_to_char(0x6ad), Some('ґ'));
        assert_eq!(keysym_to_char(0x6bd), Some('Ґ'));
        assert_eq!(keysym_to_char(0x6c1), Some('а'));
        assert_eq!(keysym_to_char(0x6c9), Some('и'));
        assert_eq!(keysym_to_char(0x6d8), Some('ь'));
        assert_eq!(keysym_to_char(0x6b0), Some('№'));
        // Letters outside the Ukrainian alphabet are not decoded.
        for ks in [0x6d9u32, 0x6dc, 0x6df, 0x6f9, 0x6fc, 0x6ff, 0x6a3, 0x6b3] {
            assert_eq!(keysym_to_char(ks), None, "{ks:#x}");
        }
        assert_eq!(keysym_to_char(0x6c0), Some('ю'));
        assert_eq!(keysym_to_char(0x6e0), Some('Ю'));
    }

    #[test]
    fn latin1_and_unicode_keysyms_decode() {
        assert_eq!(keysym_to_char(0xe9), Some('é'));
        assert_eq!(keysym_to_char(0x0100_02bc), Some('ʼ'));
        assert_eq!(keysym_to_char(0xff0d), None); // Return
        assert_eq!(keysym_to_char(0x0100_0007), None); // control char
    }

    #[test]
    fn single_column_letter_uppercases_with_shift() {
        let mut syms = vec![0u32; 256 * 2];
        syms[(KC_G as usize - 8) * 2] = 0x6d0; // only lowercase п
        let km = TextKeymap::from_raw(8, 2, syms);
        assert_eq!(km.char_for(None, KC_G, st(0, true)), Some('П'));
    }
}
