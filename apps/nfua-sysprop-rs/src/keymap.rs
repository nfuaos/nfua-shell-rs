//! Layout-aware text input for every text box (computer description, variable name / value,
//! typed confirmations, list entries).
//!
//! The shared `PhysicalKeys` table only knows group 0 (the first layout), which is right for
//! shortcuts (Ctrl+C works in any layout) but wrong for typed text: with the Ukrainian layout
//! active every letter came out as its Latin twin, and legacy Cyrillic keysyms (`0x06xx`) were
//! dropped entirely. The decoding itself lives in [`nfua_common_rs::xkb`] (all groups of the core
//! keyboard mapping, group bits of the key state, Shift / Caps / AltGr levels); this module keeps
//! one table per GUI thread in [`TEXT_KEYS`]. Every event loop passes its events through
//! [`observe`] so a reconfigured keyboard (setxkbmap, a plugged-in keyboard, a remapped spare
//! keycode) is re-read at once.

pub use nfua_common_rs::xkb::CoreKeymap as TextKeymap;
use nfua_common_rs::xkb::{self, enable_xkb_text_input, is_xkb_keymap_change};
#[cfg(test)]
use nfua_common_rs::xkb::keysym_to_char;
use x11rb::rust_connection::RustConnection;

struct TextKeyState {
    map: TextKeymap,
    /// AltGr modifier mask read from the server's modifier map (usually Mod5).
    level3: u16,
    xkb_event: Option<u8>,
}

thread_local! {
    static TEXT_KEYS: std::cell::RefCell<Option<TextKeyState>> = const { std::cell::RefCell::new(None) };
}

fn load(conn: &RustConnection) -> (TextKeymap, u16) {
    let map = TextKeymap::from_connection(conn);
    let level3 = xkb::level3_mask(conn, &map);
    (map, level3)
}

/// Turn on XKB group reporting for `conn` and load the full keymap (call once per GUI thread).
pub fn init(conn: &RustConnection) {
    let xkb_event = enable_xkb_text_input(conn);
    let (map, level3) = load(conn);
    TEXT_KEYS.with(|s| *s.borrow_mut() = Some(TextKeyState { map, level3, xkb_event }));
}

/// Re-read the keymap when `ev` reports a keyboard mapping change.
pub fn observe(conn: &RustConnection, ev: &x11rb::protocol::Event) {
    use x11rb::protocol::xproto::Mapping;
    use x11rb::protocol::Event;
    TEXT_KEYS.with(|s| {
        let mut st = s.borrow_mut();
        let Some(st) = st.as_mut() else { return };
        let changed = match ev {
            Event::MappingNotify(m) => m.request != Mapping::POINTER,
            Event::Unknown(raw) => st.xkb_event.is_some_and(|code| is_xkb_keymap_change(raw, code)),
            _ => false,
        };
        if changed {
            (st.map, st.level3) = load(conn);
        }
    });
}

/// Printable character typed by `keycode` under `state` (Shift / Caps / AltGr / XKB group),
/// or `None` for function keys or before [`init`].
pub fn typed_char(keycode: u8, state: u16) -> Option<char> {
    TEXT_KEYS.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| xkb::keysym_to_char(st.map.lookup_with_level3(keycode, state, st.level3)))
    })
}

#[cfg(test)]
pub fn install_for_test(map: TextKeymap) {
    TEXT_KEYS.with(|s| {
        *s.borrow_mut() = Some(TextKeyState {
            map,
            level3: xkb::DEFAULT_LEVEL3_MASK,
            xkb_event: None,
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn altgr_on_a_non_mod5_modifier_still_reaches_level_three() {
        // ISO_Level3_Shift (0xfe03) on keycode 12, mapped to Mod3 (bit 5) instead of Mod5.
        let km = TextKeymap::from_parts(10, 6, vec![0x75, 0x55, 0x06c7, 0x06e7, 0x06ad, 0x06bd, 0, 0, 0, 0, 0, 0, 0xfe03, 0, 0, 0, 0, 0]);
        let mut modmap = vec![0u8; 8];
        modmap[5] = 12;
        let l3 = xkb::level3_mask_from_modmap(&km, 1, &modmap);
        assert_eq!(l3, 1 << 5);
        TEXT_KEYS.with(|s| *s.borrow_mut() = Some(TextKeyState { map: km, level3: l3, xkb_event: None }));
        assert_eq!(typed_char(10, (1 << 13) | (1 << 5)), Some('ґ'));
        assert_eq!(typed_char(10, 1 << 13), Some('г'));
    }

    #[test]
    fn typed_char_follows_the_active_layout_group() {
        install_for_test(us_ua());
        assert_eq!(typed_char(10, 0), Some('a'));
        assert_eq!(typed_char(10, 1 << 13), Some('ф'));
        assert_eq!(typed_char(11, (1 << 13) | 1), Some('І'));
        assert_eq!(typed_char(99, 0), None);
    }
}
