//! Keyboard input backed by `nfua_common_rs::xkb::CoreKeymap` so every text field gets full
//! multi-group XKB decoding (Ukrainian Cyrillic, AltGr level 3, Caps Lock, and NumLock keypad
//! digits/operators) plus editing keysym constants.

use nfua_common_rs::xkb::{self, CoreKeymap};
use x11rb::rust_connection::RustConnection;

pub use nfua_common_rs::xkb::{
    keysym_to_char, DEFAULT_LEVEL3_MASK, STATE_CONTROL, STATE_LOCK, STATE_MOD1, STATE_MOD2,
    STATE_SHIFT,
};

pub const XK_BACKSPACE: u32 = 0xff08;
pub const XK_TAB: u32 = 0xff09;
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
pub const XK_ISO_LEFT_TAB: u32 = 0xfe20;

// Keypad navigation keysyms (when NumLock is off or Shift inverts NumLock).
pub const XK_KP_HOME: u32 = 0xff95;
pub const XK_KP_LEFT: u32 = 0xff96;
pub const XK_KP_UP: u32 = 0xff97;
pub const XK_KP_RIGHT: u32 = 0xff98;
pub const XK_KP_DOWN: u32 = 0xff99;
pub const XK_KP_PRIOR: u32 = 0xff9a;
pub const XK_KP_NEXT: u32 = 0xff9b;
pub const XK_KP_END: u32 = 0xff9c;
pub const XK_KP_DELETE: u32 = 0xff9f;

/// The keymap (all XKB layout groups + AltGr level-3 modifier mask).
#[derive(Debug, Clone)]
pub struct Keymap {
    core: CoreKeymap,
    level3_mask: u16,
}

impl Default for Keymap {
    fn default() -> Self {
        Self { core: CoreKeymap::default(), level3_mask: DEFAULT_LEVEL3_MASK }
    }
}

impl Keymap {
    /// Read the server keyboard mapping via `CoreKeymap::from_connection` (which also enables XKB
    /// text input so group bits 13-14 are populated in core key events) and detect the AltGr mask.
    pub fn from_connection(conn: &RustConnection) -> Self {
        let core = CoreKeymap::from_connection(conn);
        let level3_mask = xkb::level3_mask(conn, &core);
        Self { core, level3_mask }
    }

    #[cfg(test)]
    pub fn from_parts(min_kc: u8, per: usize, syms: Vec<u32>) -> Self {
        Self {
            core: CoreKeymap::from_parts(min_kc, per, syms),
            level3_mask: DEFAULT_LEVEL3_MASK,
        }
    }

    /// The keysym of a key press (active group from bits 13-14 of `state`, Shift, Lock, NumLock,
    /// AltGr).
    pub fn keysym(&self, keycode: u8, state: u16) -> u32 {
        self.core.lookup_with_level3(keycode, state, self.level3_mask)
    }

    /// Group-0 (Latin) keysym for `keycode`, used for `Ctrl+A/C/X/V` shortcuts regardless of the
    /// active keyboard layout (e.g. Ukrainian).
    pub fn latin_keysym(&self, keycode: u8) -> u32 {
        self.core.lookup_with_level3(keycode, 0, self.level3_mask)
    }

    /// The printable character a key press types (Ukrainian Cyrillic, AltGr, Caps Lock, NumPad).
    pub fn char_of(&self, keycode: u8, state: u16) -> Option<char> {
        keysym_to_char(self.core.lookup_with_level3(keycode, state, self.level3_mask))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysyms_ukrainian_and_numpad() {
        assert_eq!(keysym_to_char(0x61), Some('a'));
        assert_eq!(keysym_to_char(0x06c1), Some('а'));
        assert_eq!(keysym_to_char(0x06a7), Some('ї'));
        assert_eq!(keysym_to_char(0x06bd), Some('Ґ'));
        assert_eq!(keysym_to_char(XK_RETURN), None);
        // no letters outside the Ukrainian alphabet from the legacy block
        for ks in [0x06d9u32, 0x06dc, 0x06df] {
            assert_eq!(keysym_to_char(ks), None);
        }
        let km = Keymap::from_parts(8, 4, vec![0x61, 0x41, 0x06c6, 0x06e6]);
        assert_eq!(km.char_of(8, 0), Some('a'));
        assert_eq!(km.char_of(8, STATE_SHIFT), Some('A'));
        assert_eq!(km.char_of(8, 1 << 13), Some('ф'), "second group");
        assert_eq!(km.char_of(8, (1 << 13) | STATE_SHIFT), Some('Ф'));
        assert_eq!(km.char_of(8, STATE_LOCK), Some('A'));
        assert_eq!(km.latin_keysym(8), 0x61);
        assert_eq!(km.char_of(9, 0), None);

        // NumPad digits + operators under NumLock (STATE_MOD2) and in Ukrainian group
        let kp = Keymap::from_parts(
            80,
            2,
            vec![
                0xff9c, 0xffb1, // 80: KP_End / KP_1
                0xff9f, 0xffae, // 81: KP_Delete / KP_Decimal
                0xffab, 0,      // 82: KP_Add
            ],
        );
        assert_eq!(kp.char_of(80, STATE_MOD2), Some('1'));
        assert_eq!(kp.char_of(80, (1 << 13) | STATE_MOD2), Some('1'));
        assert_eq!(kp.keysym(80, 0), XK_KP_END);
        assert_eq!(kp.char_of(80, 0), None);
        assert_eq!(kp.char_of(81, STATE_MOD2), Some('.'));
        assert_eq!(kp.keysym(81, 0), XK_KP_DELETE);
        assert_eq!(kp.char_of(82, 0), Some('+'));
    }
}
