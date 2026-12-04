//! Layout-aware text input for the import window's text fields (group names, More options).
//!
//! The shared `PhysicalKeys` table only knows group 0 (the first layout), which is right for
//! shortcuts but wrong for typing: with a `us,ua` keymap every Ukrainian letter came out as the
//! Latin letter on the same physical key. [`TextKeymap`] reads the full X keyboard mapping and
//! picks the column of the active XKB group (`KeyPress.state` bits 13-14) and the AltGr level
//! through the shared `nfua_common_rs::xkb` decoder, which knows the Ukrainian alphabet.

use nfua_common_rs::xkb;
use x11rb::rust_connection::RustConnection;

/// Tell the X server this client understands XKB. Without it the server folds the active
/// layout group into a core modifier (Mod5 by the default compat map) instead of reporting it
/// in `state` bits 13-14, so the second layout could never be told apart from the first.
/// Harmless if XKB is missing (the group then simply stays 0).
pub(crate) fn announce_xkb(conn: &RustConnection) {
    use x11rb::protocol::xkb::{self, ConnectionExt as _};
    let Ok(cookie) = conn.xkb_use_extension(1, 0) else {
        return;
    };
    if !cookie.reply().is_ok_and(|r| r.supported) {
        return;
    }
    // XKB-aware clients no longer get core MappingNotify: ask for the XKB keymap-change events
    // instead so [`TextKeymap`] can be re-read when layouts are added or switched sets.
    let wanted = xkb::EventType::MAP_NOTIFY | xkb::EventType::NEW_KEYBOARD_NOTIFY;
    let _ = conn.xkb_select_events(
        u16::from(xkb::ID::USE_CORE_KBD),
        xkb::EventType::from(0u16),
        wanted,
        xkb::MapPart::KEY_SYMS,
        xkb::MapPart::KEY_SYMS,
        &xkb::SelectEventsAux::new(),
    );
}

/// True for the events after which the keyboard mapping must be re-read.
pub(crate) fn is_keymap_change(ev: &x11rb::protocol::Event) -> bool {
    use x11rb::protocol::Event;
    matches!(
        ev,
        Event::MappingNotify(_) | Event::XkbMapNotify(_) | Event::XkbNewKeyboardNotify(_)
    )
}

/// Num Lock modifier (`Mod2` in every stock modifier map).
const STATE_NUM_LOCK: u16 = 1 << 4;

/// Convert an X11 keysym into the character it types: everything the shared
/// [`xkb::keysym_to_char`] knows (Latin-1, Unicode keysyms, the Ukrainian Cyrillic letters)
/// plus the keypad digits / operators, which the text fields also accept.
pub(crate) fn keysym_to_char(sym: u32) -> Option<char> {
    if let Some(c) = xkb::keysym_to_char(sym) {
        return Some(c);
    }
    match sym {
        0xffb0..=0xffb9 => char::from_u32(u32::from(b'0') + (sym - 0xffb0)),
        0xffaa => Some('*'),
        0xffab => Some('+'),
        0xffad => Some('-'),
        0xffae => Some('.'),
        0xffaf => Some('/'),
        _ => None,
    }
}

fn is_keypad_text_sym(sym: u32) -> bool {
    matches!(sym, 0xffaa | 0xffab | 0xffad | 0xffae | 0xffaf | 0xffb0..=0xffb9)
}

/// Full keyboard mapping (all groups + AltGr levels) for decoding typed text. A thin wrapper
/// over the shared [`xkb::CoreKeymap`] that adds the text-field rules of this app: Ctrl / Alt
/// combos never type, and Num Lock turns the keypad into digits.
#[derive(Debug, Clone, Default)]
pub(crate) struct TextKeymap {
    km: xkb::CoreKeymap,
    level3_mask: u16,
}

impl TextKeymap {
    pub(crate) fn from_connection(conn: &RustConnection) -> Self {
        let km = xkb::CoreKeymap::from_connection(conn);
        let level3_mask = xkb::level3_mask(conn, &km);
        Self { km, level3_mask }
    }

    #[cfg(test)]
    pub(crate) fn from_table(min_kc: u8, per: usize, syms: Vec<u32>) -> Self {
        Self {
            km: xkb::CoreKeymap::from_parts(min_kc, per, syms),
            level3_mask: xkb::DEFAULT_LEVEL3_MASK,
        }
    }

    /// Keysym the key produces in the active group / shift level / AltGr level of `state`.
    pub(crate) fn keysym(&self, detail: u8, state: u16) -> u32 {
        let sym = self.km.lookup_with_level3(detail, state, self.level3_mask);
        if state & STATE_NUM_LOCK != 0 && state & xkb::STATE_SHIFT == 0 {
            // Keypad keys: level 1 is KP_Home etc., level 2 the digit. Num Lock picks level 2.
            let shifted = self.km.lookup_with_level3(detail, state | xkb::STATE_SHIFT, self.level3_mask);
            if is_keypad_text_sym(shifted) {
                return shifted;
            }
        }
        sym
    }

    /// Character typed by one key press, or `None` for non-text keys and for any press with
    /// Ctrl or Alt held (those are shortcuts and must never insert a letter).
    pub(crate) fn typed_char(&self, detail: u8, state: u16) -> Option<char> {
        if state & (xkb::STATE_CONTROL | xkb::STATE_MOD1) != 0 {
            return None;
        }
        keysym_to_char(self.keysym(detail, state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Keycode 42 = the `g` key of a `us,ua` keymap: g G Cyrillic_ghe Cyrillic_GHE.
    fn us_ua() -> TextKeymap {
        TextKeymap::from_table(42, 4, vec![0x67, 0x47, 0x06c7, 0x06e7])
    }

    #[test]
    fn second_layout_group_types_ukrainian_letters() {
        let km = us_ua();
        assert_eq!(km.typed_char(42, 0), Some('g'));
        assert_eq!(km.typed_char(42, 1), Some('G'));
        assert_eq!(km.typed_char(42, 1 << 13), Some('г'));
        assert_eq!(km.typed_char(42, (1 << 13) | 1), Some('Г'));
        // Caps Lock flips case in both layouts.
        assert_eq!(km.typed_char(42, (1 << 13) | 2), Some('Г'));
    }

    #[test]
    fn ctrl_and_alt_combos_never_type_text() {
        let km = us_ua();
        assert_eq!(km.typed_char(42, 1 << 2), None);
        assert_eq!(km.typed_char(42, 1 << 3), None);
        assert_eq!(km.typed_char(42, (1 << 13) | (1 << 2)), None);
    }

    #[test]
    fn ukrainian_alphabet_decodes_and_non_ukrainian_letters_do_not() {
        let word: String = [0x06c7, 0x06d2, 0x06d5, 0x06c4, 0x06c5, 0x06ce, 0x06d8]
            .iter()
            .filter_map(|&s| keysym_to_char(s))
            .collect();
        assert_eq!(word, "грудень");
        assert_eq!(keysym_to_char(0x06e1), Some('А'));
        for (s, c) in [(0x06a4, 'є'), (0x06a6, 'і'), (0x06a7, 'ї'), (0x06ad, 'ґ'), (0x06bd, 'Ґ')] {
            assert_eq!(keysym_to_char(s), Some(c));
        }
        // Letters outside the Ukrainian alphabet are not typed.
        for s in [0x06d9u32, 0x06dc, 0x06df, 0x06a3, 0x06ff] {
            assert_eq!(keysym_to_char(s), None, "keysym {s:#x}");
        }
        assert_eq!(keysym_to_char(0xffb7), Some('7'));
        assert_eq!(keysym_to_char(0xff0d), None);
        assert_eq!(keysym_to_char(0), None);
        assert_eq!(keysym_to_char(u32::MAX), None);
    }

    #[test]
    fn altgr_level_types_ukrainian_ghe_with_upturn() {
        // `г` key of `us,ua`: g G | г Г in groups 1/2, ґ Ґ on group 2's AltGr levels
        // (packed into columns 4/5 when group 1 has no third level).
        let km = TextKeymap::from_table(42, 6, vec![0x67, 0x47, 0x06c7, 0x06e7, 0x06ad, 0x06bd]);
        let g2 = 1 << 13;
        assert_eq!(km.typed_char(42, g2), Some('г'));
        assert_eq!(km.typed_char(42, g2 | xkb::DEFAULT_LEVEL3_MASK), Some('ґ'));
        assert_eq!(km.typed_char(42, g2 | xkb::DEFAULT_LEVEL3_MASK | 1), Some('Ґ'));
    }

    #[test]
    fn num_lock_turns_keypad_into_digits() {
        // KP_7 key: KP_Home / KP_7.
        let km = TextKeymap::from_table(79, 2, vec![0xff95, 0xffb7]);
        assert_eq!(km.typed_char(79, 0), None);
        assert_eq!(km.typed_char(79, STATE_NUM_LOCK), Some('7'));
        assert_eq!(km.typed_char(79, 1), Some('7'));
    }

    #[test]
    fn malformed_keymaps_never_panic() {
        let empty = TextKeymap::default();
        assert_eq!(empty.typed_char(42, 0), None);
        let short = TextKeymap::from_table(10, 4, vec![0x61]);
        assert_eq!(short.typed_char(10, 0), Some('a'));
        assert_eq!(short.typed_char(11, 1 << 13), None);
        assert_eq!(short.typed_char(255, 0xffff), None);
    }

    #[test]
    fn missing_group_falls_back_to_first_layout() {
        // Two-column table (single layout): group 1 has nothing, so use group 0.
        let km = TextKeymap::from_table(10, 2, vec![0x61, 0x41]);
        assert_eq!(km.typed_char(10, 1 << 13), Some('a'));
        assert_eq!(km.typed_char(9, 0), None);
    }
}
