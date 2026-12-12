//! Layout-independent shortcuts: letters (`Super+P`, guard `K` / `R`), digit tiles `1`..`4`
//! and 2×2 grid arrow moves.
//!
//! `PhysicalKeys::group0_keysym` only reads the first layout group. With a Ukrainian-first
//! layout list (`ua,us`) the physical `P` key reports `Cyrillic_ze` in group 0, so letter
//! shortcuts silently stopped working. `LayoutKeys` remembers every keysym a keycode carries
//! across all groups / levels, so a letter shortcut matches the same physical key in any
//! layout order. It is rebuilt on `MappingNotify` so a live `setxkbmap` change is picked up.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;
use x11rb::rust_connection::RustConnection;

pub struct LayoutKeys {
    syms: Vec<Vec<u32>>,
}

impl LayoutKeys {
    /// Build from a raw `GetKeyboardMapping` reply (`keysyms_per_keycode` columns per keycode).
    pub fn from_mapping(min_keycode: u8, per: usize, keysyms: &[u32]) -> Self {
        let mut syms = vec![Vec::new(); 256];
        if per > 0 {
            for (i, row) in keysyms.chunks(per).enumerate() {
                let kc = usize::from(min_keycode) + i;
                if kc > 255 {
                    break;
                }
                syms[kc] = row.iter().copied().filter(|&s| s != 0).collect();
            }
        }
        Self { syms }
    }

    pub fn from_connection(conn: &RustConnection) -> Self {
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        conn.get_keyboard_mapping(min_kc, count)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| Self::from_mapping(min_kc, usize::from(r.keysyms_per_keycode), &r.keysyms))
            .unwrap_or_else(|| Self::from_mapping(min_kc, 0, &[]))
    }

    /// True when the physical key `detail` produces `sym` in any layout group or shift level.
    pub fn has_sym(&self, detail: u8, sym: u32) -> bool {
        self.syms
            .get(usize::from(detail))
            .is_some_and(|row| row.contains(&sym))
    }

    /// True when the physical key carries the Latin letter `lower` (or its uppercase form).
    pub fn is_letter(&self, detail: u8, lower: u32) -> bool {
        let upper = lower.wrapping_sub(0x20);
        self.has_sym(detail, lower) || self.has_sym(detail, upper)
    }
}

/// Direction of an arrow key inside the 2×2 tile grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridDir {
    Left,
    Right,
    Up,
    Down,
}

/// Next tile in the 2×2 grid (`[1 PC][2 Duplicate]` / `[3 Extend][4 Second]`).
/// Left / Right walk in reading order and wrap; Up / Down flip the row.
pub fn grid_step(selected: usize, dir: GridDir) -> usize {
    let sel = selected % 4;
    match dir {
        GridDir::Right => (sel + 1) % 4,
        GridDir::Left => (sel + 3) % 4,
        GridDir::Up | GridDir::Down => (sel + 2) % 4,
    }
}

/// Tile index for the top-row digit keys `1`..`4` and keypad `KP_1`..`KP_4`.
/// Call it with `PhysicalKeys::group0_keysym`, so the same physical keys work in any layout.
pub fn digit_choice(keysym: u32) -> Option<usize> {
    match keysym {
        0x31..=0x34 => Some((keysym - 0x31) as usize),
        0xffb1..=0xffb4 => Some((keysym - 0xffb1) as usize),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_arrows_move_in_two_by_two_and_wrap() {
        assert_eq!(grid_step(0, GridDir::Right), 1);
        assert_eq!(grid_step(1, GridDir::Right), 2);
        assert_eq!(grid_step(3, GridDir::Right), 0);
        assert_eq!(grid_step(0, GridDir::Left), 3);
        assert_eq!(grid_step(0, GridDir::Down), 2);
        assert_eq!(grid_step(1, GridDir::Down), 3);
        assert_eq!(grid_step(3, GridDir::Up), 1);
        assert_eq!(grid_step(2, GridDir::Up), 0);
        assert_eq!(grid_step(9, GridDir::Right), 2);
    }

    #[test]
    fn digits_one_to_four_pick_tiles() {
        assert_eq!(digit_choice(0x31), Some(0));
        assert_eq!(digit_choice(0x34), Some(3));
        assert_eq!(digit_choice(0xffb2), Some(1));
        assert_eq!(digit_choice(0x30), None);
        assert_eq!(digit_choice(0x35), None);
        assert_eq!(digit_choice(0x6da), None); // a Cyrillic letter is never a tile key
    }

    const XK_P: u32 = 0x70;
    const XK_K: u32 = 0x6b;
    const CYRILLIC_ZE: u32 = 0x6da;
    const CYRILLIC_CAP_ZE: u32 = 0x6fa;
    const CYRILLIC_EL: u32 = 0x6cc;
    const CYRILLIC_CAP_EL: u32 = 0x6ec;

    #[test]
    fn ukrainian_first_layout_still_matches_latin_letter_keys() {
        // `setxkbmap -layout ua,us`: keycode 33 = Cyrillic_ze Cyrillic_ZE p P,
        // keycode 45 = Cyrillic_el Cyrillic_EL k K (group 0 is Cyrillic).
        let per = 4;
        let mut table = vec![0u32; per * 40];
        let row33 = (33 - 8) * per;
        table[row33..row33 + 4].copy_from_slice(&[CYRILLIC_ZE, CYRILLIC_CAP_ZE, XK_P, 0x50]);
        let row45 = (45 - 8) * per;
        table[row45..row45 + 4].copy_from_slice(&[CYRILLIC_EL, CYRILLIC_CAP_EL, XK_K, 0x4b]);
        let lk = LayoutKeys::from_mapping(8, per, &table);
        assert!(lk.is_letter(33, XK_P));
        assert!(lk.is_letter(45, XK_K));
        assert!(!lk.is_letter(45, XK_P));
        assert!(!lk.is_letter(33, XK_K));
    }

    #[test]
    fn us_layout_and_uppercase_only_rows_match() {
        let per = 2;
        let mut table = vec![0u32; per * 40];
        let row33 = (33 - 8) * per;
        table[row33] = 0x50; // only `P` listed (lowercase implied by X core rules)
        let lk = LayoutKeys::from_mapping(8, per, &table);
        assert!(lk.is_letter(33, XK_P));
        assert!(!lk.is_letter(34, XK_P));
    }

    #[test]
    fn empty_or_bogus_mapping_never_panics() {
        let lk = LayoutKeys::from_mapping(8, 0, &[]);
        assert!(!lk.is_letter(33, XK_P));
        let lk = LayoutKeys::from_mapping(250, 2, &[XK_P; 40]);
        assert!(lk.is_letter(255, XK_P));
        assert!(!lk.has_sym(0, XK_P));
    }
}
