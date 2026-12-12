//! Shared layout-aware key decoding (Ukrainian / AltGr / Caps Lock / XKB groups).
//!
//! One table + one set of rules for every NFUA OS text field, so apps stop carrying their own
//! copies of the keysym tables:
//! - Active XKB group from bits 13-14 of a core `KeyPress` state ([`active_group`]); the
//!   server only fills them in after [`enable_xkb_text_input`] (`XkbUseExtension`).
//! - AltGr (`ISO_Level3_Shift`, normally `Mod5`) selects shift levels 3/4, so `AltGr+г` → `ґ`
//!   and `Shift+AltGr+г` → `Ґ` ([`pick_level_keysym`], [`CoreKeymap::lookup`]).
//! - Caps Lock inverts the case of letters only; `Shift+Caps` types lowercase, digits and
//!   punctuation ignore Caps Lock.
//! - [`keysym_to_char`]: Latin-1, Unicode keysyms (`0x0100_0000..=0x0110_ffff`) and the legacy
//!   X11 Cyrillic keysyms of the Ukrainian alphabet (`0x06xx`).
//!
//! Pure functions are unit-tested without an X server; [`CoreKeymap::from_connection`],
//! [`level3_mask`] and [`enable_xkb_text_input`] are the thin optional X11 helpers.

use std::io::IoSlice;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::ParseError;
use x11rb::protocol::xproto::ConnectionExt;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::TryParse;

/// `ISO_Level3_Shift` (AltGr) keysym.
pub const XK_ISO_LEVEL3_SHIFT: u32 = 0xfe03;
/// Core state bits.
pub const STATE_SHIFT: u16 = 1 << 0;
pub const STATE_LOCK: u16 = 1 << 1;
pub const STATE_CONTROL: u16 = 1 << 2;
pub const STATE_MOD1: u16 = 1 << 3;
/// NumLock modifier bit (`Mod2`).
pub const STATE_MOD2: u16 = 1 << 4;
pub const STATE_MOD5: u16 = 1 << 7;
/// Default AltGr modifier mask (`Mod5`) when the modifier map can't be read.
pub const DEFAULT_LEVEL3_MASK: u16 = STATE_MOD5;

/// Active XKB layout group (0..=3) from a core event state (bits 13-14).
#[inline]
pub fn active_group(state: u16) -> usize {
    ((state >> 13) & 0x3) as usize
}

/// Decoded modifier state of a core key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyMods {
    pub shift: bool,
    pub caps: bool,
    pub ctrl: bool,
    pub alt: bool,
    /// NumLock (`Mod2`) active.
    pub numlock: bool,
    /// AltGr / `ISO_Level3_Shift` held.
    pub level3: bool,
    pub group: usize,
}

impl KeyMods {
    /// Decode a core `KeyPress` state with the AltGr modifier mask `level3_mask`
    /// (see [`level3_mask`]; pass [`DEFAULT_LEVEL3_MASK`] when unknown).
    pub fn from_state(state: u16, level3_mask: u16) -> Self {
        let l3 = if level3_mask == 0 { DEFAULT_LEVEL3_MASK } else { level3_mask };
        Self {
            shift: state & STATE_SHIFT != 0,
            caps: state & STATE_LOCK != 0,
            ctrl: state & STATE_CONTROL != 0,
            alt: state & STATE_MOD1 != 0,
            numlock: state & STATE_MOD2 != 0,
            level3: state & l3 != 0,
            group: active_group(state),
        }
    }
}

/// Pick the keysym from a key's four shift levels the way XKB's `ALPHABETIC` /
/// `FOUR_LEVEL_ALPHABETIC` types do: AltGr selects levels 3/4 (when the key has them), Shift
/// selects the upper level, Caps Lock inverts the case of letters only.
pub fn pick_level_keysym(levels: [u32; 4], shift: bool, caps: bool, level3: bool) -> u32 {
    let (lo, hi) = if level3 && levels[2] != 0 {
        (levels[2], levels[3])
    } else {
        (levels[0], levels[1])
    };
    let alphabetic = keysym_to_char(lo).is_some_and(|c| c.is_alphabetic() && c.is_lowercase());
    let upper = if alphabetic { shift != caps } else { shift };
    if !upper {
        return lo;
    }
    if hi != 0 {
        return hi;
    }
    if alphabetic {
        if let Some(up) = keysym_to_char(lo).and_then(|c| c.to_uppercase().next()) {
            return char_to_keysym(up);
        }
    }
    lo
}

/// Keysym for a printable `char` (ASCII stays Latin-1, everything else becomes a Unicode keysym).
pub fn char_to_keysym(c: char) -> u32 {
    let cp = c as u32;
    if (0x20..=0x7e).contains(&cp) || (0xa0..=0xff).contains(&cp) {
        cp
    } else {
        0x0100_0000 | cp
    }
}

/// Convert an X11 keysym (Latin-1, Unicode `0x0100_0000+`, printable NumPad `0xff80..=0xffbd`,
/// legacy Ukrainian Cyrillic `0x06xx`) into a printable `char`. Function keys, keypad navigation
/// keys, and control code points return `None`.
pub fn keysym_to_char(ks: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&ks) || (0x00a0..=0x00ff).contains(&ks) {
        return char::from_u32(ks);
    }
    if (0x0100_0000..=0x0110_ffff).contains(&ks) {
        let ch = char::from_u32(ks - 0x0100_0000)?;
        return (!ch.is_control()).then_some(ch);
    }
    // Printable X11 keypad keysyms (keysymdef.h).
    match ks {
        0xff80 => return Some(' '), // XK_KP_Space
        0xffaa => return Some('*'), // XK_KP_Multiply
        0xffab => return Some('+'), // XK_KP_Add
        0xffac => return Some(','), // XK_KP_Separator
        0xffad => return Some('-'), // XK_KP_Subtract
        0xffae => return Some('.'), // XK_KP_Decimal
        0xffaf => return Some('/'), // XK_KP_Divide
        0xffb0..=0xffb9 => return char::from_u32(('0' as u32) + (ks - 0xffb0)), // XK_KP_0..=XK_KP_9
        0xffbd => return Some('='), // XK_KP_Equal
        _ => {}
    }
    // Legacy X11 Cyrillic keysyms (keysymdef.h): the letters of the Ukrainian alphabet only.
    match ks {
        0x06a4 => Some('є'),
        0x06a6 => Some('і'),
        0x06a7 => Some('ї'),
        0x06ad => Some('ґ'),
        0x06b4 => Some('Є'),
        0x06b6 => Some('І'),
        0x06b7 => Some('Ї'),
        0x06bd => Some('Ґ'),
        0x06b0 => Some('№'),
        0x06c0..=0x06df => {
            const LOWER: [char; 32] = [
                'ю', 'а', 'б', 'ц', 'д', 'е', 'ф', 'г', 'х', 'и', 'й', 'к', 'л', 'м', 'н', 'о',
                'п', 'я', 'р', 'с', 'т', 'у', 'ж', 'в', 'ь', '\0', 'з', 'ш', '\0', 'щ', 'ч', '\0',
            ];
            Some(LOWER[(ks - 0x06c0) as usize]).filter(|&c| c != '\0')
        }
        0x06e0..=0x06ff => {
            const UPPER: [char; 32] = [
                'Ю', 'А', 'Б', 'Ц', 'Д', 'Е', 'Ф', 'Г', 'Х', 'И', 'Й', 'К', 'Л', 'М', 'Н', 'О',
                'П', 'Я', 'Р', 'С', 'Т', 'У', 'Ж', 'В', 'Ь', '\0', 'З', 'Ш', '\0', 'Щ', 'Ч', '\0',
            ];
            Some(UPPER[(ks - 0x06e0) as usize]).filter(|&c| c != '\0')
        }
        _ => None,
    }
}

/// Full multi-group core keymap (every keysym column per keycode).
#[derive(Debug, Clone, Default)]
pub struct CoreKeymap {
    min_kc: u8,
    per_kc: usize,
    keysyms: Vec<u32>,
}

impl CoreKeymap {
    /// Read the core keyboard mapping (all groups) from the server.
    /// Automatically enables XKB text input on `conn` so group bits (bits 13-14)
    /// are populated in core key events for every app using [`CoreKeymap`].
    pub fn from_connection(conn: &RustConnection) -> Self {
        let _ = enable_xkb_text_input(conn);
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        if let Ok(Ok(rep)) = conn.get_keyboard_mapping(min_kc, count).map(|c| c.reply()) {
            return Self::from_parts(min_kc, rep.keysyms_per_keycode as usize, rep.keysyms);
        }
        Self::default()
    }

    pub fn from_parts(min_kc: u8, per_kc: usize, keysyms: Vec<u32>) -> Self {
        Self { min_kc, per_kc, keysyms }
    }

    pub fn is_empty(&self) -> bool {
        self.per_kc == 0 || self.keysyms.is_empty()
    }

    /// Keysym for `keycode` under a core `KeyPress` state with AltGr on `Mod5`.
    pub fn lookup(&self, keycode: u8, state: u16) -> u32 {
        self.lookup_with_level3(keycode, state, DEFAULT_LEVEL3_MASK)
    }

    /// Keysym for `keycode` under a core `KeyPress` state (bit 0 Shift, bit 1 Lock, bits 13-14
    /// XKB group, `level3_mask` = AltGr modifier).
    pub fn lookup_with_level3(&self, keycode: u8, state: u16, level3_mask: u16) -> u32 {
        if self.per_kc == 0 || keycode < self.min_kc {
            return 0;
        }
        let base = (keycode - self.min_kc) as usize * self.per_kc;
        if base >= self.keysyms.len() {
            return 0;
        }
        let at = |off: usize| -> u32 {
            if off < self.per_kc {
                self.keysyms.get(base + off).copied().unwrap_or(0)
            } else {
                0
            }
        };
        let mods = KeyMods::from_state(state, level3_mask);

        // Core columns under XKB: G1L1 G1L2 G2L1 G2L2 G1L3 G1L4 G2L3 G2L4. An empty group
        // falls back to group 1.
        let group = mods.group;
        let goff = if group > 0 && at(group * 2) != 0 { group * 2 } else { 0 };
        // When group 1 has no third level the server packs group 2's levels 3/4 into columns
        // 4/5 (seen with `us,ua`), so group 2 tries column 6 first, then 4.
        let l3_candidates: &[usize] = match goff {
            0 => &[4],
            2 => &[6, 4],
            _ => &[],
        };
        let l3off = if mods.level3 {
            l3_candidates.iter().copied().find(|&o| at(o) != 0)
        } else {
            None
        };
        let levels = match l3off {
            Some(o) => [at(o), at(o + 1), 0, 0],
            None => [at(goff), at(goff + 1), 0, 0],
        };
        // X11 KEYPAD rule: keypad keys (0xff80..=0xffbd) with a second keypad/printable level
        // (e.g. KP_End / KP_1, KP_Delete / KP_Decimal) select level 2 when `numlock != shift`,
        // and level 1 otherwise. Single-level keypad operators (KP_Add, KP_Subtract, etc.)
        // return level 1 directly.
        if (0xff80..=0xffbd).contains(&levels[0]) {
            if levels[1] != 0
                && ((0xff80..=0xffbd).contains(&levels[1]) || keysym_to_char(levels[1]).is_some())
            {
                return if mods.numlock != mods.shift { levels[1] } else { levels[0] };
            }
            return levels[0];
        }
        pick_level_keysym(levels, mods.shift, mods.caps, false)
    }

    /// Printable character for `keycode` + `state`, if any.
    pub fn text_char(&self, keycode: u8, state: u16) -> Option<char> {
        keysym_to_char(self.lookup(keycode, state))
    }

    /// First keycode producing `keysym` in any column.
    pub fn keycode_for(&self, keysym: u32) -> Option<u8> {
        if self.per_kc == 0 {
            return None;
        }
        let pos = self.keysyms.iter().position(|&k| k == keysym)?;
        u8::try_from(pos / self.per_kc + self.min_kc as usize).ok()
    }
}

/// AltGr modifier mask from a core modifier map: the modifier whose keycodes include one that
/// produces `ISO_Level3_Shift`. Falls back to [`DEFAULT_LEVEL3_MASK`].
pub fn level3_mask_from_modmap(keymap: &CoreKeymap, keycodes_per_modifier: usize, modmap: &[u8]) -> u16 {
    if keycodes_per_modifier == 0 {
        return DEFAULT_LEVEL3_MASK;
    }
    let Some(l3) = keymap.keycode_for(XK_ISO_LEVEL3_SHIFT) else {
        return DEFAULT_LEVEL3_MASK;
    };
    for (m, chunk) in modmap.chunks(keycodes_per_modifier).enumerate().take(8) {
        if chunk.contains(&l3) {
            return 1u16 << m;
        }
    }
    DEFAULT_LEVEL3_MASK
}

/// AltGr modifier mask of the live server (usually `Mod5`).
pub fn level3_mask(conn: &RustConnection, keymap: &CoreKeymap) -> u16 {
    match conn.get_modifier_mapping().map(|c| c.reply()) {
        Ok(Ok(rep)) => {
            let per = rep.keycodes.len() / 8;
            level3_mask_from_modmap(keymap, per, &rep.keycodes)
        }
        _ => DEFAULT_LEVEL3_MASK,
    }
}

/// Reply of `XkbUseExtension` (only `supported` matters).
struct XkbUseExtensionReply {
    supported: bool,
}

impl TryParse for XkbUseExtensionReply {
    fn try_parse(value: &[u8]) -> Result<(Self, &[u8]), ParseError> {
        if value.len() < 32 {
            return Err(ParseError::InsufficientData);
        }
        Ok((Self { supported: value[1] != 0 }, &value[32..]))
    }
}

const XKB_NEW_KEYBOARD_NOTIFY_MASK: u16 = 1 << 0;
const XKB_MAP_NOTIFY_MASK: u16 = 1 << 1;

/// Announce this connection as XKB-aware (`XkbUseExtension` 1.0) so the server puts the active
/// layout group into bits 13-14 of core key states, and select XKB `NewKeyboardNotify` +
/// `MapNotify` (an XKB-aware client no longer gets core `MappingNotify`). Returns the XKB first
/// event code for [`is_xkb_keymap_change`], or `None` without XKEYBOARD.
pub fn enable_xkb_text_input(conn: &RustConnection) -> Option<u8> {
    // Through x11rb's extension cache, not a bare QueryExtension: once XKEYBOARD is cached,
    // its events parse as typed `Event::Xkb*` on this connection instead of being attributed
    // to whichever cached extension has the nearest lower event base.
    let ext = conn.extension_information("XKEYBOARD").ok()??;
    let op = ext.major_opcode;
    // UseExtension: minor 0, length 2 words, wantedMajor 1, wantedMinor 0.
    let use_ext: [u8; 8] = [op, 0, 2, 0, 1, 0, 0, 0];
    let cookie = conn
        .send_request_with_reply::<XkbUseExtensionReply>(&[IoSlice::new(&use_ext)], Vec::new())
        .ok()?;
    if !cookie.reply().ok()?.supported {
        return None;
    }
    // SelectEvents: minor 1, length 4 words, deviceSpec UseCoreKbd (0x0100),
    // affectWhich = selectAll = NewKeyboardNotify | MapNotify, clear 0, affectMap = map = all.
    const EVENTS: u16 = XKB_NEW_KEYBOARD_NOTIFY_MASK | XKB_MAP_NOTIFY_MASK;
    let mut sel = vec![op, 1, 4, 0];
    for v in [0x0100u16, EVENTS, 0, EVENTS, 0x00ff, 0x00ff] {
        sel.extend_from_slice(&v.to_ne_bytes());
    }
    conn.send_request_without_reply(&[IoSlice::new(&sel)], Vec::new()).ok()?;
    let _ = conn.flush();
    Some(ext.first_event)
}

/// True for a raw XKB `NewKeyboardNotify` (xkbType 0) or `MapNotify` (xkbType 1) event: the
/// keymap must be re-read with [`CoreKeymap::from_connection`].
pub fn is_xkb_keymap_change(raw: &[u8], xkb_first_event: u8) -> bool {
    raw.len() >= 2 && raw[0] & 0x7f == xkb_first_event && raw[1] <= 1
}

/// True when `ev` means the keymap changed and must be re-read: an XKB `NewKeyboardNotify` or
/// `MapNotify`, typed or raw. x11rb only parses XKB events into typed variants when this
/// connection has XKEYBOARD in its extension cache (any typed XKB request or
/// `extension_information("XKEYBOARD")`); otherwise they arrive as `Event::Unknown`. Matching
/// both keeps the arm alive whichever way the connection was set up. `xkb_first_event` is the
/// value [`enable_xkb_text_input`] returned.
pub fn is_keymap_change_event(ev: &Event, xkb_first_event: Option<u8>) -> bool {
    match ev {
        Event::XkbNewKeyboardNotify(_) | Event::XkbMapNotify(_) => true,
        Event::Unknown(raw) => xkb_first_event.is_some_and(|code| is_xkb_keymap_change(raw, code)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G1: u16 = 1 << 13;

    // Two keycodes (min 10), 4 columns: [us lower, us upper, ua lower, ua upper].
    fn us_ua() -> CoreKeymap {
        CoreKeymap::from_parts(
            10,
            4,
            vec![
                0x0061, 0x0041, 0x06c6, 0x06e6, // a A ф Ф
                0x0073, 0x0053, 0x06a6, 0x06b6, // s S і І
            ],
        )
    }

    #[test]
    fn test_active_group_and_key_mods_decode() {
        assert_eq!(active_group(0), 0);
        assert_eq!(active_group(G1), 1);
        assert_eq!(active_group(2 << 13), 2);
        assert_eq!(active_group((3 << 13) | 0xff), 3);
        let m = KeyMods::from_state(G1 | STATE_SHIFT | STATE_LOCK | STATE_MOD5, 0);
        assert!(m.shift && m.caps && m.level3 && !m.ctrl && !m.alt);
        assert_eq!(m.group, 1);
        // AltGr bound to Mod3 (0x20) instead of Mod5
        let m3 = KeyMods::from_state(0x20, 0x20);
        assert!(m3.level3);
        assert!(!KeyMods::from_state(STATE_MOD5, 0x20).level3);
    }

    #[test]
    fn test_group_bits_pick_the_active_layout_and_caps_letters_only() {
        let km = us_ua();
        assert_eq!(km.text_char(10, 0), Some('a'));
        assert_eq!(km.text_char(10, STATE_SHIFT), Some('A'));
        assert_eq!(km.text_char(10, G1), Some('ф'));
        assert_eq!(km.text_char(10, G1 | STATE_SHIFT), Some('Ф'));
        assert_eq!(km.text_char(11, G1), Some('і'));
        assert_eq!(km.text_char(11, G1 | STATE_LOCK), Some('І'));
        assert_eq!(km.text_char(11, G1 | STATE_LOCK | STATE_SHIFT), Some('і'));
        // Ctrl does not change the chosen column
        assert_eq!(km.text_char(11, G1 | STATE_CONTROL), Some('і'));
        // Caps Lock leaves digits / punctuation alone
        let digits = CoreKeymap::from_parts(10, 2, vec![0x31, 0x21]);
        assert_eq!(digits.text_char(10, STATE_LOCK), Some('1'));
        assert_eq!(digits.text_char(10, STATE_LOCK | STATE_SHIFT), Some('!'));
        // Out-of-range keycodes are harmless
        assert_eq!(km.lookup(3, 0), 0);
        assert_eq!(km.lookup(200, 0), 0);
        assert!(CoreKeymap::default().text_char(10, 0).is_none());
    }

    #[test]
    fn test_altgr_level3_ukrainian_ghe_with_upturn() {
        let km3 = CoreKeymap::from_parts(10, 7, vec![0x06c7, 0x06e7, 0x06c7, 0x06e7, 0x06ad, 0x06bd, 0x06ad]);
        assert_eq!(km3.text_char(10, STATE_MOD5), Some('ґ'));
        assert_eq!(km3.text_char(10, STATE_MOD5 | STATE_SHIFT), Some('Ґ'));
        assert_eq!(km3.text_char(10, STATE_MOD5 | STATE_LOCK), Some('Ґ'));
        assert_eq!(km3.text_char(10, 0), Some('г'));
        // `us,ua`: group 2's third level packed into columns 4/5.
        let usua = CoreKeymap::from_parts(10, 6, vec![0x75, 0x55, 0x06c7, 0x06e7, 0x06ad, 0x06bd]);
        assert_eq!(usua.text_char(10, G1 | STATE_MOD5), Some('ґ'));
        assert_eq!(usua.text_char(10, G1 | STATE_MOD5 | STATE_SHIFT), Some('Ґ'));
        assert_eq!(usua.text_char(10, G1), Some('г'));
        assert_eq!(usua.text_char(10, 0), Some('u'));
        // Custom AltGr mask
        assert_eq!(usua.lookup_with_level3(10, G1 | 0x20, 0x20), 0x06ad);
    }

    #[test]
    fn test_pick_level_keysym_rules() {
        let g = [0x06c7, 0x06e7, 0x06ad, 0x06bd];
        assert_eq!(keysym_to_char(pick_level_keysym(g, false, false, false)), Some('г'));
        assert_eq!(keysym_to_char(pick_level_keysym(g, true, false, false)), Some('Г'));
        assert_eq!(keysym_to_char(pick_level_keysym(g, false, false, true)), Some('ґ'));
        assert_eq!(keysym_to_char(pick_level_keysym(g, true, false, true)), Some('Ґ'));
        assert_eq!(keysym_to_char(pick_level_keysym(g, true, true, true)), Some('ґ'));
        // Level 3 missing → falls back to level 1/2
        let no3 = [0x61, 0x41, 0, 0];
        assert_eq!(pick_level_keysym(no3, false, false, true), 0x61);
        // Single-column Unicode letter: derive the capital
        let single = [0x0100_0491, 0, 0, 0];
        assert_eq!(keysym_to_char(pick_level_keysym(single, true, false, false)), Some('Ґ'));
        assert_eq!(char_to_keysym('a'), 0x61);
        assert_eq!(char_to_keysym('Ґ'), 0x0100_0490);
    }

    #[test]
    fn test_keysym_to_char_unicode_and_ukrainian_cyrillic() {
        for (ks, ch) in [
            (0x06a4, 'є'), (0x06a7, 'ї'), (0x06ad, 'ґ'), (0x06bd, 'Ґ'), (0x06b6, 'І'),
            (0x06d1, 'я'), (0x06f1, 'Я'), (0x06b0, '№'), (0x00e9, 'é'), (0x20, ' '),
            (0x0100_65e5, '日'), (0x0100_0491, 'ґ'),
        ] {
            assert_eq!(keysym_to_char(ks), Some(ch), "{ks:#x}");
        }
        for ks in [0xff0d, 0xff08, 0xffbe, 0xfe03, 0x0100_0008, 0x0100_007f, 0x06d9, 0x06df, 0x06dc] {
            assert_eq!(keysym_to_char(ks), None, "{ks:#x}");
        }
    }

    #[test]
    fn test_level3_mask_from_modmap_and_xkb_events() {
        // keycode 92 = ISO_Level3_Shift, bound to Mod5 (index 7) with 2 keycodes per modifier
        let km = CoreKeymap::from_parts(90, 1, vec![0x61, 0x62, XK_ISO_LEVEL3_SHIFT]);
        let mut modmap = vec![0u8; 16];
        modmap[14] = 92;
        assert_eq!(level3_mask_from_modmap(&km, 2, &modmap), STATE_MOD5);
        let mut mod3 = vec![0u8; 16];
        mod3[10] = 92; // Mod3 = index 5
        assert_eq!(level3_mask_from_modmap(&km, 2, &mod3), 1 << 5);
        assert_eq!(level3_mask_from_modmap(&us_ua(), 2, &modmap), DEFAULT_LEVEL3_MASK);
        assert_eq!(level3_mask_from_modmap(&km, 0, &[]), DEFAULT_LEVEL3_MASK);

        assert!(is_xkb_keymap_change(&[85, 0, 0, 0], 85));
        assert!(is_xkb_keymap_change(&[85 | 0x80, 1, 0, 0], 85));
        assert!(!is_xkb_keymap_change(&[85, 2, 0, 0], 85));
        assert!(!is_xkb_keymap_change(&[86, 1], 85));
        assert!(!is_xkb_keymap_change(&[85], 85));
    }

    #[test]
    fn test_keymap_change_event_typed_and_raw() {
        use x11rb::protocol::xkb::{MapNotifyEvent, NewKeyboardNotifyEvent, StateNotifyEvent};
        // Typed form (XKEYBOARD cached on the connection), with or without a raw event code.
        assert!(is_keymap_change_event(&Event::XkbMapNotify(MapNotifyEvent::default()), Some(85)));
        assert!(is_keymap_change_event(&Event::XkbMapNotify(MapNotifyEvent::default()), None));
        assert!(is_keymap_change_event(
            &Event::XkbNewKeyboardNotify(NewKeyboardNotifyEvent::default()),
            Some(85)
        ));
        assert!(!is_keymap_change_event(&Event::XkbStateNotify(StateNotifyEvent::default()), Some(85)));
        // Raw form (XKEYBOARD not cached).
        assert!(is_keymap_change_event(&Event::Unknown(vec![85, 1, 0, 0]), Some(85)));
        assert!(is_keymap_change_event(&Event::Unknown(vec![85 | 0x80, 0, 0, 0]), Some(85)));
        assert!(!is_keymap_change_event(&Event::Unknown(vec![85, 2, 0, 0]), Some(85)));
        assert!(!is_keymap_change_event(&Event::Unknown(vec![85, 1, 0, 0]), None));
        assert!(!is_keymap_change_event(&Event::Unknown(vec![86, 1, 0, 0]), Some(85)));
    }

    #[test]
    fn test_numpad_digits_decimal_navigation_and_operators() {
        // Keycodes 80..97: KP_0..KP_9, KP_Decimal, and single-level keypad operators.
        // 2 columns per keycode: [level1 (nav/op), level2 (digit/decimal or 0)].
        let km = CoreKeymap::from_parts(
            80,
            2,
            vec![
                0xff9e, 0xffb0, // 80: KP_Insert / KP_0
                0xff9c, 0xffb1, // 81: KP_End    / KP_1
                0xff99, 0xffb2, // 82: KP_Down   / KP_2
                0xff9b, 0xffb3, // 83: KP_Next   / KP_3
                0xff96, 0xffb4, // 84: KP_Left   / KP_4
                0xff9d, 0xffb5, // 85: KP_Begin  / KP_5
                0xff98, 0xffb6, // 86: KP_Right  / KP_6
                0xff95, 0xffb7, // 87: KP_Home   / KP_7
                0xff97, 0xffb8, // 88: KP_Up     / KP_8
                0xff9a, 0xffb9, // 89: KP_Prior  / KP_9
                0xff9f, 0xffae, // 90: KP_Delete / KP_Decimal
                0xffab, 0,      // 91: KP_Add
                0xffad, 0,      // 92: KP_Subtract
                0xffaa, 0xffaa, // 93: KP_Multiply
                0xffaf, 0,      // 94: KP_Divide
                0xffbd, 0,      // 95: KP_Equal
                0xffac, 0,      // 96: KP_Separator
                0xff80, 0,      // 97: KP_Space
            ],
        );

        let m = KeyMods::from_state(STATE_MOD2, 0);
        assert!(m.numlock && !m.shift);

        // NumLock ON (no Shift): types '0'..'9' and '.'
        for d in 0u8..=9 {
            let expected = (b'0' + d) as char;
            assert_eq!(km.text_char(80 + d, STATE_MOD2), Some(expected));
            // Also works in Ukrainian group (G1) when group 2 column is absent
            assert_eq!(km.text_char(80 + d, G1 | STATE_MOD2), Some(expected));
        }
        assert_eq!(km.text_char(90, STATE_MOD2), Some('.'));

        // NumLock OFF + Shift: also types '0'..'9' and '.'
        for d in 0u8..=9 {
            let expected = (b'0' + d) as char;
            assert_eq!(km.text_char(80 + d, STATE_SHIFT), Some(expected));
        }
        assert_eq!(km.text_char(90, STATE_SHIFT), Some('.'));

        // NumLock ON + Shift: reverts to navigation keysym (e.g. KP_End, KP_Delete)
        assert_eq!(km.lookup(81, STATE_MOD2 | STATE_SHIFT), 0xff9c); // XK_KP_End
        assert_eq!(km.text_char(81, STATE_MOD2 | STATE_SHIFT), None);
        assert_eq!(km.lookup(90, STATE_MOD2 | STATE_SHIFT), 0xff9f); // XK_KP_Delete
        assert_eq!(km.text_char(90, STATE_MOD2 | STATE_SHIFT), None);

        // NumLock OFF (no Shift): navigation keysyms
        assert_eq!(km.lookup(81, 0), 0xff9c);
        assert_eq!(km.text_char(81, 0), None);
        assert_eq!(km.lookup(90, 0), 0xff9f);
        assert_eq!(km.text_char(90, 0), None);

        // Keypad operators type properly regardless of NumLock or Shift
        for (kc, ch) in [
            (91, '+'), (92, '-'), (93, '*'), (94, '/'), (95, '='), (96, ','), (97, ' '),
        ] {
            assert_eq!(km.text_char(kc, 0), Some(ch));
            assert_eq!(km.text_char(kc, STATE_MOD2), Some(ch));
            assert_eq!(km.text_char(kc, STATE_SHIFT), Some(ch));
            assert_eq!(km.text_char(kc, STATE_MOD2 | STATE_SHIFT), Some(ch));
        }

        // Non-printable keypad keys return None from keysym_to_char
        for ks in [0xff8d, 0xff95, 0xff96, 0xff97, 0xff98, 0xff9c, 0xff9e, 0xff9f] {
            assert_eq!(keysym_to_char(ks), None, "{ks:#x}");
        }
    }
}
