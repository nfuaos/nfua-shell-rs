//! Layout-aware text input for the desktop's text fields (inline F2 rename, Properties name).
//!
//! The shared `PhysicalKeys` table only knows group 0 (the first layout), which is right for
//! shortcuts but wrong for typing: with a `us,ua` keymap every Ukrainian letter came out as the
//! Latin letter on the same physical key. [`TextKeymap`] wraps the shared
//! [`nfua_common_rs::xkb::CoreKeymap`] (active XKB group from `KeyPress.state` bits 13-14, AltGr
//! levels, Caps Lock) and adds Num Lock keypad digits; [`keysym_to_char`] is the shared decoder
//! (Ukrainian alphabet) plus the keypad.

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

/// Character a keysym types: the shared NFUA decoder (Latin-1, Unicode keysyms, the
/// Ukrainian alphabet) plus the keypad digits / operators it leaves out.
pub(crate) fn keysym_to_char(sym: u32) -> Option<char> {
    xkb::keysym_to_char(sym).or(match sym {
        0xffb0..=0xffb9 => char::from_u32(u32::from(b'0') + (sym - 0xffb0)),
        0xffaa => Some('*'),
        0xffab => Some('+'),
        0xffac => Some(','),
        0xffad => Some('-'),
        0xffae => Some('.'),
        0xffaf => Some('/'),
        _ => None,
    })
}

/// `KP_Separator`..=`KP_9`: the keypad keys whose level depends on Num Lock.
fn is_keypad_numeric(sym: u32) -> bool {
    (0xffac..=0xffb9).contains(&sym) && sym != 0xffad && sym != 0xffaf
}

/// Full keyboard mapping (all groups) for decoding typed text; a thin wrapper over
/// [`xkb::CoreKeymap`] (active group, AltGr levels, Caps Lock) that adds the keypad.
#[derive(Debug, Clone, Default)]
pub(crate) struct TextKeymap {
    map: xkb::CoreKeymap,
    level3_mask: u16,
}

impl TextKeymap {
    pub(crate) fn from_connection(conn: &RustConnection) -> Self {
        let map = xkb::CoreKeymap::from_connection(conn);
        let level3_mask = xkb::level3_mask(conn, &map);
        Self { map, level3_mask }
    }

    #[cfg(test)]
    pub(crate) fn from_table(min_kc: u8, per: usize, syms: Vec<u32>) -> Self {
        Self {
            map: xkb::CoreKeymap::from_parts(min_kc, per, syms),
            level3_mask: xkb::DEFAULT_LEVEL3_MASK,
        }
    }

    /// Keysym the key produces in the active group / shift level of `state`.
    pub(crate) fn keysym(&self, detail: u8, state: u16) -> u32 {
        let sym = self.map.lookup_with_level3(detail, state, self.level3_mask);
        if state & STATE_NUM_LOCK == 0 {
            return sym;
        }
        // Num Lock swaps the keypad's levels (KEYPAD type): KP_Home <-> KP_7.
        let other = self.map.lookup_with_level3(detail, state ^ xkb::STATE_SHIFT, self.level3_mask);
        if is_keypad_numeric(sym) || is_keypad_numeric(other) {
            other
        } else {
            sym
        }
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

/// Num Lock's core modifier (`Mod2` in every stock XKB compat map).
const STATE_NUM_LOCK: u16 = 1 << 4;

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
    fn whole_cyrillic_block_decodes() {
        let word: String = [0x06c7, 0x06d2, 0x06d5, 0x06c4, 0x06c5, 0x06ce, 0x06d8]
            .iter()
            .filter_map(|&s| keysym_to_char(s))
            .collect();
        assert_eq!(word, "грудень");
        assert_eq!(keysym_to_char(0x06e1), Some('А'));
        // Letters outside the Ukrainian alphabet are not decoded (shared NFUA decoder).
        for s in [0x06d9, 0x06dc, 0x06df, 0x06a3, 0x06f9, 0x06fc, 0x06ff, 0x06b3] {
            assert_eq!(keysym_to_char(s), None, "{s:#x}");
        }
        for (s, c) in [(0x06a4, 'є'), (0x06a6, 'і'), (0x06a7, 'ї'), (0x06ad, 'ґ'), (0x06bd, 'Ґ')] {
            assert_eq!(keysym_to_char(s), Some(c));
        }
        assert_eq!(keysym_to_char(0xffb7), Some('7'));
        assert_eq!(keysym_to_char(0xff0d), None);
    }

    #[test]
    fn missing_group_falls_back_to_first_layout() {
        // Two-column table (single layout): group 1 has nothing, so use group 0.
        let km = TextKeymap::from_table(10, 2, vec![0x61, 0x41]);
        assert_eq!(km.typed_char(10, 1 << 13), Some('a'));
        assert_eq!(km.typed_char(9, 0), None);
    }

    #[test]
    fn altgr_types_the_third_level_letter() {
        // `ua` layout `г` key: г Г ґ Ґ in group 2 (columns G1L1 G1L2 G2L1 G2L2 G1L3 G1L4 G2L3 G2L4).
        let km = TextKeymap::from_table(42, 8, vec![0x67, 0x47, 0x06c7, 0x06e7, 0, 0, 0x06ad, 0x06bd]);
        let ua = 1 << 13;
        assert_eq!(km.typed_char(42, ua | xkb::STATE_MOD5), Some('ґ'));
        assert_eq!(km.typed_char(42, ua | xkb::STATE_MOD5 | 1), Some('Ґ'));
        assert_eq!(km.typed_char(42, ua), Some('г'));
    }

    #[test]
    fn num_lock_selects_keypad_digits() {
        // KP_7 key: KP_Home / KP_7; KP_Add key: KP_Add only.
        let km = TextKeymap::from_table(79, 2, vec![0xff95, 0xffb7, 0xffab, 0xffab]);
        assert_eq!(km.typed_char(79, 0), None, "Num Lock off: Home, not a digit");
        assert_eq!(km.typed_char(79, STATE_NUM_LOCK), Some('7'));
        assert_eq!(km.typed_char(79, STATE_NUM_LOCK | 1), None, "Shift undoes Num Lock");
        assert_eq!(km.typed_char(80, STATE_NUM_LOCK), Some('+'));
        assert_eq!(km.typed_char(80, 0), Some('+'));
    }

    #[test]
    fn empty_or_short_keymaps_never_panic() {
        let empty = TextKeymap::default();
        assert_eq!(empty.typed_char(38, 0), None);
        let short = TextKeymap::from_table(10, 4, vec![0x61]);
        for kc in [0u8, 9, 10, 11, 255] {
            for st in [0u16, 1, 2, 1 << 13, 3 << 13, 0xffff] {
                let _ = short.typed_char(kc, st);
            }
        }
        assert_eq!(short.typed_char(10, 0), Some('a'));
    }
}
