//! Layout-aware typed-text decoding for the window's one-line fields (US + Ukrainian layouts,
//! Shift, Caps Lock), plus small list-scrolling and text-fitting helpers.

use nfua_common_rs::xkb::{self, CoreKeymap, KeyMods};

/// The character typed by `keycode` with modifier `state` through the shared NFUA keymap rules
/// (`nfua_common_rs::xkb`: active layout group from state bits 13-14, AltGr levels, Shift,
/// Caps Lock, Ukrainian alphabet only). Returns None while Ctrl or Alt is held, so shortcuts
/// never type letters.
pub fn typed_char(keymap: &CoreKeymap, keycode: u8, state: u16, level3_mask: u16) -> Option<char> {
    let mods = KeyMods::from_state(state, level3_mask);
    if mods.ctrl || mods.alt {
        return None;
    }
    xkb::keysym_to_char(keymap.lookup_with_level3(keycode, state, level3_mask))
}

/// New first-visible row so that `selected` stays inside a window of `visible` rows.
pub fn scroll_to_show(scroll: usize, selected: usize, visible: usize) -> usize {
    let visible = visible.max(1);
    if selected < scroll {
        selected
    } else if selected >= scroll + visible {
        selected + 1 - visible
    } else {
        scroll
    }
}

/// Largest font size in `[min, start]` (stepping down by 0.5) whose rendered width fits.
pub fn fit_font_size<F: FnMut(f32) -> bool>(start: f32, min: f32, mut fits: F) -> f32 {
    let mut sz = start;
    while sz > min && !fits(sz) {
        sz -= 0.5;
    }
    sz.max(min)
}

#[cfg(test)]
mod tests {
    use super::*;

    use nfua_common_rs::xkb::{keysym_to_char, DEFAULT_LEVEL3_MASK, STATE_CONTROL, STATE_LOCK, STATE_MOD1, STATE_SHIFT};

    const G2: u16 = 1 << 13;

    #[test]
    fn keysym_table_covers_ukrainian_alphabet_only() {
        let ua = "абвгґдеєжзиіїйклмнопрстуфхцчшщьюя";
        let syms: Vec<u32> = vec![
            0x6c1, 0x6c2, 0x6d7, 0x6c7, 0x6ad, 0x6c4, 0x6c5, 0x6a4, 0x6d6, 0x6da, 0x6c9, 0x6a6,
            0x6a7, 0x6ca, 0x6cb, 0x6cc, 0x6cd, 0x6ce, 0x6cf, 0x6d0, 0x6d2, 0x6d3, 0x6d4, 0x6d5,
            0x6c6, 0x6c8, 0x6c3, 0x6de, 0x6db, 0x6dd, 0x6d8, 0x6c0, 0x6d1,
        ];
        let typed: String = syms.iter().filter_map(|&s| keysym_to_char(s)).collect();
        assert_eq!(typed, ua);
        assert_eq!(keysym_to_char(0x6f4), Some('Т'));
        assert_eq!(keysym_to_char(0x6b6), Some('І'));
        // Letters that are not in the Ukrainian alphabet never type (0x6d9, 0x6dc, 0x6df,
        // 0x6a3 and their upper-case keysyms).
        for ks in [0x6d9, 0x6dc, 0x6df, 0x6a3, 0x6f9, 0x6fc, 0x6ff, 0x6b3] {
            assert_eq!(keysym_to_char(ks), None, "keysym {ks:#x}");
        }
        assert_eq!(keysym_to_char(0xff0d), None);
        assert_eq!(keysym_to_char(0xff08), None);
        assert_eq!(keysym_to_char(0x0100_0007), None);
        assert_eq!(keysym_to_char(0xffff_ffff), None);
    }

    // Keycodes 57 (n N Cyrillic_te Cyrillic_TE) and 10 (1 ! 1 !) on a us,ua keymap.
    fn us_ua() -> CoreKeymap {
        let mut syms = vec![0u32; 48 * 4];
        syms[..4].copy_from_slice(&[0x31, 0x21, 0, 0]);
        syms[47 * 4..].copy_from_slice(&[0x6e, 0x4e, 0x6d4, 0x6f4]);
        CoreKeymap::from_parts(10, 4, syms)
    }

    #[test]
    fn ukrainian_group_types_cyrillic_not_latin() {
        let km = us_ua();
        let t = |kc, st| typed_char(&km, kc, st, DEFAULT_LEVEL3_MASK);
        assert_eq!(t(57, 0), Some('n'));
        assert_eq!(t(57, STATE_SHIFT), Some('N'));
        assert_eq!(t(57, G2), Some('т'));
        assert_eq!(t(57, G2 | STATE_SHIFT), Some('Т'));
        assert_eq!(t(57, G2 | STATE_LOCK), Some('Т'));
        assert_eq!(t(57, G2 | STATE_LOCK | STATE_SHIFT), Some('т'));
        // A key with no second-group symbols falls back to the first group.
        assert_eq!(t(10, G2), Some('1'));
    }

    #[test]
    fn ctrl_and_alt_chords_type_nothing() {
        let km = us_ua();
        assert_eq!(typed_char(&km, 57, STATE_CONTROL, DEFAULT_LEVEL3_MASK), None);
        assert_eq!(typed_char(&km, 57, STATE_MOD1, DEFAULT_LEVEL3_MASK), None);
        assert_eq!(typed_char(&km, 57, G2 | STATE_CONTROL, DEFAULT_LEVEL3_MASK), None);
    }

    #[test]
    fn malformed_keymaps_never_panic() {
        // Empty keymap, keycode below the minimum, keycode past the table end.
        let empty = CoreKeymap::default();
        assert_eq!(typed_char(&empty, 57, 0, DEFAULT_LEVEL3_MASK), None);
        let km = us_ua();
        assert_eq!(typed_char(&km, 0, 0, DEFAULT_LEVEL3_MASK), None);
        assert_eq!(typed_char(&km, 255, G2 | STATE_SHIFT, 0), None);
        // Truncated row (fewer columns than keysyms_per_keycode claims).
        let short = CoreKeymap::from_parts(8, 4, vec![0x61, 0x41]);
        assert_eq!(typed_char(&short, 8, G2 | STATE_SHIFT, DEFAULT_LEVEL3_MASK), Some('A'));
        assert_eq!(typed_char(&short, 9, 0, DEFAULT_LEVEL3_MASK), None);
    }

    #[test]
    fn scroll_follows_keyboard_selection() {
        // 13 runs, 11 visible rows: moving to the last row scrolls by two.
        assert_eq!(scroll_to_show(0, 12, 11), 2);
        assert_eq!(scroll_to_show(0, 10, 11), 0);
        assert_eq!(scroll_to_show(2, 1, 11), 1);
        assert_eq!(scroll_to_show(5, 7, 11), 5);
        assert_eq!(scroll_to_show(0, 3, 0), 3);
    }

    #[test]
    fn fit_font_size_shrinks_until_text_fits() {
        // Width grows 10 px per font point; 95 px fits at 9.5.
        assert_eq!(fit_font_size(10.5, 8.0, |sz| sz * 10.0 <= 95.0), 9.5);
        assert_eq!(fit_font_size(10.5, 8.0, |_| true), 10.5);
        assert_eq!(fit_font_size(10.5, 8.0, |_| false), 8.0);
    }
}
