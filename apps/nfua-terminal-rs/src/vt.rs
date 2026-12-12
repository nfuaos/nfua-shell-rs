//! Pure-Rust VT100 / ANSI / xterm-256color / 24-bit TrueColor terminal emulator grid.
//!
//! Features:
//! - Exact NFUA Dark & Light 16-color ANSI palettes (matching `nfua_terminal/theme_gtk.py`).
//! - Scroll regions (`CSI t;b r`), insert/delete lines & chars, alternate screen (`?1049h/l`).
//! - Cursor visibility (`?25h/l`), application cursor keys (`?1h/l`), bracketed paste (`?2004h/l`).
//! - Pending-wrap (`DECAWM`), UTF-8 + Ukrainian Cyrillic, 10,000-line scrollback ring.
//! - OSC 0/2 title, OSC 7 working directory URI, OSC 133 prompt markers, DSR (`CSI 6 n`).
//! - Word/line boundary selection helpers and scrollback substring search.

use std::collections::VecDeque;
use std::path::PathBuf;

pub const DEFAULT_MAX_SCROLLBACK: usize = 10_000;

pub const ATTR_BOLD: u8 = 1 << 0;
pub const ATTR_ITALIC: u8 = 1 << 1;
pub const ATTR_UNDERLINE: u8 = 1 << 2;
pub const ATTR_INVERSE: u8 = 1 << 3;
pub const ATTR_DIM: u8 = 1 << 4;
pub const ATTR_DEFAULT_FG: u8 = 1 << 5;
pub const ATTR_DEFAULT_BG: u8 = 1 << 6;
pub const ATTR_STRIKE: u8 = 1 << 7;

/// Placeholder stored in the right half of a double-width (CJK / emoji) character.
/// It is never drawn and is skipped whenever row text is extracted.
pub const WIDE_SPACER: char = '\0';

/// Display width of `ch` in terminal cells (0, 1 or 2), close to glibc `wcwidth`
/// so the grid stays in step with what the shell (readline) assumes.
pub fn char_cells(ch: char) -> usize {
    let cp = ch as u32;
    if cp < 0x300 {
        return 1;
    }
    const ZERO: &[(u32, u32)] = &[
        (0x0300, 0x036f),
        (0x0483, 0x0489),
        (0x0591, 0x05bd),
        (0x0610, 0x061a),
        (0x064b, 0x065f),
        (0x1ab0, 0x1aff),
        (0x1dc0, 0x1dff),
        (0x200b, 0x200f),
        (0x2028, 0x202e),
        (0x2060, 0x2064),
        (0x20d0, 0x20ff),
        (0xfe00, 0xfe0f),
        (0xfe20, 0xfe2f),
        (0xfeff, 0xfeff),
        (0xe0100, 0xe01ef),
    ];
    const WIDE: &[(u32, u32)] = &[
        (0x1100, 0x115f),
        (0x231a, 0x231b),
        (0x2329, 0x232a),
        (0x23e9, 0x23ec),
        (0x23f0, 0x23f0),
        (0x23f3, 0x23f3),
        (0x25fd, 0x25fe),
        (0x2614, 0x2615),
        (0x2648, 0x2653),
        (0x267f, 0x267f),
        (0x2693, 0x2693),
        (0x26a1, 0x26a1),
        (0x26aa, 0x26ab),
        (0x26bd, 0x26be),
        (0x26c4, 0x26c5),
        (0x26ce, 0x26ce),
        (0x26d4, 0x26d4),
        (0x26ea, 0x26ea),
        (0x26f2, 0x26f3),
        (0x26f5, 0x26f5),
        (0x26fa, 0x26fa),
        (0x26fd, 0x26fd),
        (0x2705, 0x2705),
        (0x270a, 0x270b),
        (0x2728, 0x2728),
        (0x274c, 0x274c),
        (0x274e, 0x274e),
        (0x2753, 0x2755),
        (0x2757, 0x2757),
        (0x2795, 0x2797),
        (0x27b0, 0x27b0),
        (0x27bf, 0x27bf),
        (0x2b1b, 0x2b1c),
        (0x2b50, 0x2b50),
        (0x2b55, 0x2b55),
        (0x2e80, 0x303e),
        (0x3041, 0x33ff),
        (0x3400, 0x4dbf),
        (0x4e00, 0x9fff),
        (0xa000, 0xa4cf),
        (0xa960, 0xa97f),
        (0xac00, 0xd7a3),
        (0xf900, 0xfaff),
        (0xfe10, 0xfe19),
        (0xfe30, 0xfe6f),
        (0xff00, 0xff60),
        (0xffe0, 0xffe6),
        (0x16fe0, 0x18cff),
        (0x1b000, 0x1b2ff),
        (0x1f004, 0x1f004),
        (0x1f0cf, 0x1f0cf),
        (0x1f18e, 0x1f18e),
        (0x1f191, 0x1f19a),
        (0x1f200, 0x1f251),
        (0x1f300, 0x1f320),
        (0x1f32d, 0x1f335),
        (0x1f337, 0x1f37c),
        (0x1f37e, 0x1f393),
        (0x1f3a0, 0x1f3ca),
        (0x1f3cf, 0x1f3d3),
        (0x1f3e0, 0x1f3f0),
        (0x1f3f4, 0x1f3f4),
        (0x1f3f8, 0x1f43e),
        (0x1f440, 0x1f440),
        (0x1f442, 0x1f4fc),
        (0x1f4ff, 0x1f53d),
        (0x1f54b, 0x1f54e),
        (0x1f550, 0x1f567),
        (0x1f57a, 0x1f57a),
        (0x1f595, 0x1f596),
        (0x1f5a4, 0x1f5a4),
        (0x1f5fb, 0x1f64f),
        (0x1f680, 0x1f6c5),
        (0x1f6cc, 0x1f6cc),
        (0x1f6d0, 0x1f6d2),
        (0x1f6d5, 0x1f6d7),
        (0x1f6dc, 0x1f6df),
        (0x1f6eb, 0x1f6ec),
        (0x1f6f4, 0x1f6fc),
        (0x1f7e0, 0x1f7eb),
        (0x1f7f0, 0x1f7f0),
        (0x1f90c, 0x1f93a),
        (0x1f93c, 0x1f945),
        (0x1f947, 0x1f9ff),
        (0x1fa70, 0x1faff),
        (0x20000, 0x2fffd),
        (0x30000, 0x3fffd),
    ];
    let hit = |tbl: &[(u32, u32)]| {
        tbl.binary_search_by(|&(lo, hi)| {
            if cp < lo {
                std::cmp::Ordering::Greater
            } else if cp > hi {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
    };
    if hit(ZERO) {
        0
    } else if hit(WIDE) {
        2
    } else {
        1
    }
}

/// Compose a base letter with a following combining mark where a precomposed
/// form exists (decomposed Ukrainian `й` / `ї` and common Latin accents).
fn compose_mark(base: char, mark: char) -> Option<char> {
    let out = match (base, mark) {
        ('и', '\u{306}') => 'й',
        ('И', '\u{306}') => 'Й',
        ('і', '\u{308}') => 'ї',
        ('І', '\u{308}') => 'Ї',
        ('a', '\u{301}') => 'á',
        ('e', '\u{301}') => 'é',
        ('i', '\u{301}') => 'í',
        ('o', '\u{301}') => 'ó',
        ('u', '\u{301}') => 'ú',
        ('A', '\u{301}') => 'Á',
        ('E', '\u{301}') => 'É',
        ('a', '\u{300}') => 'à',
        ('e', '\u{300}') => 'è',
        ('a', '\u{308}') => 'ä',
        ('o', '\u{308}') => 'ö',
        ('u', '\u{308}') => 'ü',
        ('A', '\u{308}') => 'Ä',
        ('O', '\u{308}') => 'Ö',
        ('U', '\u{308}') => 'Ü',
        ('n', '\u{303}') => 'ñ',
        ('c', '\u{327}') => 'ç',
        _ => return None,
    };
    Some(out)
}

/// Row text with double-width spacer cells removed.
pub fn cells_text(cells: &[Cell]) -> String {
    cells
        .iter()
        .filter(|c| c.ch != WIDE_SPACER)
        .map(|c| c.ch)
        .collect()
}

/// Copy a `old_cols x old_rows` screen into `new_cols x new_rows`, dropping the
/// first `shift` rows (the caller moves them to scrollback first).
fn reshape_cells(
    cells: &[Cell],
    old_cols: usize,
    old_rows: usize,
    new_cols: usize,
    new_rows: usize,
    shift: usize,
    blank: Cell,
) -> Vec<Cell> {
    let mut next = vec![blank; new_cols * new_rows];
    let copy_r = old_rows.saturating_sub(shift).min(new_rows);
    let copy_c = old_cols.min(new_cols);
    for r in 0..copy_r {
        let src = (r + shift) * old_cols;
        if src + copy_c > cells.len() {
            break;
        }
        next[r * new_cols..r * new_cols + copy_c].copy_from_slice(&cells[src..src + copy_c]);
    }
    next
}

const MAX_OSC_DEFAULT: usize = 4096;
/// Largest numeric CSI parameter honoured (xterm uses the same 16-bit ceiling).
const MAX_CSI_PARAM: usize = 65_535;
const MAX_OSC52_RAW: usize = 1_500_000;
const MAX_OSC52_DECODED: usize = 1_048_576; // 1 MiB safety cap
const MAX_HYPERLINKS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseMode {
    Off,
    /// `?1000h`: click, release, and wheel reporting.
    Normal,
    /// `?1002h`: normal + drag motion while a button is held.
    Button,
    /// `?1003h`: all motion events even with no button held.
    Any,
}

impl MouseMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Normal => "normal",
            Self::Button => "button",
            Self::Any => "any",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlSpan {
    pub row: usize,
    pub start_col: usize,
    pub end_col: usize, // exclusive
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SavedCursor {
    col: usize,
    row: usize,
    fg: (u8, u8, u8),
    bg: (u8, u8, u8),
    attr: u8,
    link_id: u32,
    pending_wrap: bool,
}

/// Exact NFUA Dark 16-color ANSI palette (`theme_gtk.DARK_PALETTE_HEX`).
pub const DARK_ANSI16: [(u8, u8, u8); 16] = [
    (0x1c, 0x1c, 0x1c), // 0 black
    (0xe7, 0x48, 0x56), // 1 red
    (0x16, 0xc6, 0x0c), // 2 green
    (0xf9, 0xf1, 0xa5), // 3 yellow
    (0x3b, 0x78, 0xff), // 4 blue
    (0xb4, 0x00, 0x9e), // 5 magenta
    (0x61, 0xd6, 0xd6), // 6 cyan
    (0xcc, 0xcc, 0xcc), // 7 white
    (0x76, 0x76, 0x76), // 8 bright black
    (0xf1, 0x70, 0x7a), // 9 bright red
    (0x38, 0xf2, 0xaf), // 10 bright green
    (0xff, 0xf8, 0xb8), // 11 bright yellow
    (0x61, 0xa8, 0xff), // 12 bright blue
    (0xd6, 0x70, 0xd6), // 13 bright magenta
    (0x8b, 0xe9, 0xfd), // 14 bright cyan
    (0xf2, 0xf2, 0xf2), // 15 bright white
];

/// Exact NFUA Light 16-color ANSI palette (`theme_gtk.LIGHT_PALETTE_HEX`).
pub const LIGHT_ANSI16: [(u8, u8, u8); 16] = [
    (0x00, 0x00, 0x00), // 0 black
    (0xc5, 0x0f, 0x1f), // 1 red
    (0x13, 0xa1, 0x0e), // 2 green
    (0x9a, 0x67, 0x00), // 3 yellow
    (0x00, 0x5f, 0xb8), // 4 blue
    (0x88, 0x17, 0x98), // 5 magenta
    (0x0b, 0x72, 0x85), // 6 cyan
    (0x59, 0x59, 0x59), // 7 white
    (0x6d, 0x6d, 0x6d), // 8 bright black
    (0xe8, 0x11, 0x23), // 9 bright red
    (0x10, 0x7c, 0x10), // 10 bright green
    (0xb3, 0x6b, 0x00), // 11 bright yellow
    (0x00, 0x78, 0xd7), // 12 bright blue
    (0xb4, 0x00, 0x9e), // 13 bright magenta
    (0x00, 0x82, 0x72), // 14 bright cyan
    (0x20, 0x20, 0x20), // 15 bright white
];

pub const DARK_TERM_BG: (u8, u8, u8) = (0x14, 0x18, 0x1f); // #14181f
pub const DARK_TERM_FG: (u8, u8, u8) = (0xf0, 0xf3, 0xf7); // #f0f3f7
pub const LIGHT_TERM_BG: (u8, u8, u8) = (0xff, 0xff, 0xff); // #ffffff
pub const LIGHT_TERM_FG: (u8, u8, u8) = (0x11, 0x11, 0x11); // #111111

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: (u8, u8, u8),
    pub bg: (u8, u8, u8),
    pub attr: u8,
    /// `0` = no explicit OSC 8 hyperlink; `n > 0` = index `n - 1` in `TerminalGrid::hyperlinks`.
    pub link_id: u32,
}

impl Cell {
    pub fn blank(fg: (u8, u8, u8), bg: (u8, u8, u8)) -> Self {
        Self {
            ch: ' ',
            fg,
            bg,
            attr: ATTR_DEFAULT_FG | ATTR_DEFAULT_BG,
            link_id: 0,
        }
    }

    pub fn blank_styled(fg: (u8, u8, u8), bg: (u8, u8, u8), default_flags: u8) -> Self {
        Self {
            ch: ' ',
            fg,
            bg,
            attr: default_flags & (ATTR_DEFAULT_FG | ATTR_DEFAULT_BG),
            link_id: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseState {
    Ground,
    Esc,
    EscCharset,
    Csi,
    Osc,
    OscEsc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    /// Absolute row index across `scrollback` (`0..scrollback.len()`) + active screen (`scrollback.len()..`).
    pub abs_row: usize,
    pub start_col: usize,
    pub end_col: usize, // exclusive
}

pub struct TerminalGrid {
    pub cols: usize,
    pub rows: usize,
    pub cur_col: usize,
    pub cur_row: usize,
    pending_wrap: bool,
    saved_cur: SavedCursor,
    pub dark: bool,
    pub default_fg: (u8, u8, u8),
    pub default_bg: (u8, u8, u8),
    pub cur_fg: (u8, u8, u8),
    pub cur_bg: (u8, u8, u8),
    pub cur_attr: u8,
    pub cells: Vec<Cell>,
    pub scrollback: VecDeque<Vec<Cell>>,
    pub max_scrollback: usize,
    pub scroll_offset: usize,
    pub scroll_top: usize,
    pub scroll_bottom: usize,
    pub alt_screen: bool,
    alt_saved_cells: Vec<Cell>,
    alt_saved_cur: (usize, usize),
    alt_saved_scroll: (usize, usize),
    pub cursor_visible: bool,
    pub app_cursor_keys: bool,
    pub bracketed_paste: bool,
    pub bell_rung: bool,
    pub mouse_mode: MouseMode,
    pub mouse_sgr: bool,
    pub focus_reporting: bool,
    pub title: String,
    pub cwd_uri: Option<String>,
    pub osc133_at_prompt: bool,
    pub osc133_prompt_col: Option<usize>,
    pub osc133_prompt_row: Option<usize>,
    /// Queued responses to send back to PTY (e.g. DSR `\x1b[row;colR`, DA1, DA2).
    pub pending_replies: Vec<Vec<u8>>,
    /// Clipboard text received via `OSC 52;c;<base64>` ready for the X11 loop to publish.
    pub pending_clipboard: Option<String>,
    /// Interned `OSC 8` explicit hyperlink URIs (`cell.link_id - 1`).
    pub hyperlinks: Vec<String>,
    cur_link_id: u32,
    state: ParseState,
    csi_buf: Vec<u8>,
    osc_buf: Vec<u8>,
    utf8_buf: [u8; 4],
    utf8_len: usize,
    utf8_need: usize,
}

pub fn color_256(idx: u8, dark: bool) -> (u8, u8, u8) {
    if idx < 16 {
        return if dark {
            DARK_ANSI16[idx as usize]
        } else {
            LIGHT_ANSI16[idx as usize]
        };
    }
    if idx >= 232 {
        let g = 8 + (idx - 232) * 10;
        return (g, g, g);
    }
    let i = idx - 16;
    let r = i / 36;
    let g = (i % 36) / 6;
    let b = i % 6;
    let map = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
    (map(r), map(g), map(b))
}

impl TerminalGrid {
    pub fn new(cols: usize, rows: usize, dark: bool) -> Self {
        let cols = cols.max(10);
        let rows = rows.max(4);
        let (fg, bg) = if dark {
            (DARK_TERM_FG, DARK_TERM_BG)
        } else {
            (LIGHT_TERM_FG, LIGHT_TERM_BG)
        };
        let blank = Cell::blank(fg, bg);
        let def_attr = ATTR_DEFAULT_FG | ATTR_DEFAULT_BG;
        Self {
            cols,
            rows,
            cur_col: 0,
            cur_row: 0,
            pending_wrap: false,
            saved_cur: SavedCursor {
                col: 0,
                row: 0,
                fg,
                bg,
                attr: def_attr,
                link_id: 0,
                pending_wrap: false,
            },
            dark,
            default_fg: fg,
            default_bg: bg,
            cur_fg: fg,
            cur_bg: bg,
            cur_attr: def_attr,
            cells: vec![blank; cols * rows],
            scrollback: VecDeque::with_capacity(1024),
            max_scrollback: DEFAULT_MAX_SCROLLBACK,
            scroll_offset: 0,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            alt_screen: false,
            alt_saved_cells: Vec::new(),
            alt_saved_cur: (0, 0),
            alt_saved_scroll: (0, rows - 1),
            cursor_visible: true,
            app_cursor_keys: false,
            bracketed_paste: false,
            bell_rung: false,
            mouse_mode: MouseMode::Off,
            mouse_sgr: false,
            focus_reporting: false,
            title: String::new(),
            cwd_uri: None,
            osc133_at_prompt: false,
            osc133_prompt_col: None,
            osc133_prompt_row: None,
            pending_replies: Vec::new(),
            pending_clipboard: None,
            hyperlinks: Vec::new(),
            cur_link_id: 0,
            state: ParseState::Ground,
            csi_buf: Vec::with_capacity(64),
            osc_buf: Vec::with_capacity(128),
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
        }
    }

    pub fn mouse_reporting_active(&self) -> bool {
        self.mouse_mode != MouseMode::Off
    }

    pub fn mouse_report_motion(&self, button_held: bool) -> bool {
        match self.mouse_mode {
            MouseMode::Any => true,
            MouseMode::Button => button_held,
            MouseMode::Off | MouseMode::Normal => false,
        }
    }

    pub fn set_max_scrollback(&mut self, max_lines: usize) {
        self.max_scrollback = max_lines.clamp(100, 200_000);
        while self.scrollback.len() > self.max_scrollback {
            self.scrollback.pop_front();
        }
        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
    }

    /// Update Dark/Light palette dynamically on live theme switch.
    pub fn set_theme(&mut self, dark: bool) {
        if self.dark == dark {
            return;
        }
        let (old_fg, old_bg) = (self.default_fg, self.default_bg);
        let (new_fg, new_bg) = if dark {
            (DARK_TERM_FG, DARK_TERM_BG)
        } else {
            (LIGHT_TERM_FG, LIGHT_TERM_BG)
        };
        self.dark = dark;
        self.default_fg = new_fg;
        self.default_bg = new_bg;
        if (self.cur_attr & ATTR_DEFAULT_FG) != 0 || self.cur_fg == old_fg {
            self.cur_fg = new_fg;
        }
        if (self.cur_attr & ATTR_DEFAULT_BG) != 0 || self.cur_bg == old_bg {
            self.cur_bg = new_bg;
        }
        let (old_pal, new_pal) = if dark {
            (&LIGHT_ANSI16, &DARK_ANSI16)
        } else {
            (&DARK_ANSI16, &LIGHT_ANSI16)
        };
        // Colors from the 16-color ANSI palette follow the theme too (dark-theme
        // yellow is unreadable on the light background otherwise).
        let swap_pal = |col: &mut (u8, u8, u8)| {
            if let Some(i) = old_pal.iter().position(|p| p == col) {
                *col = new_pal[i];
            }
        };
        if (self.cur_attr & ATTR_DEFAULT_FG) == 0 && self.cur_fg != new_fg {
            swap_pal(&mut self.cur_fg);
        }
        if (self.cur_attr & ATTR_DEFAULT_BG) == 0 && self.cur_bg != new_bg {
            swap_pal(&mut self.cur_bg);
        }
        let remap = |c: &mut Cell| {
            if (c.attr & ATTR_DEFAULT_FG) != 0 || c.fg == old_fg {
                c.fg = new_fg;
            } else {
                swap_pal(&mut c.fg);
            }
            if (c.attr & ATTR_DEFAULT_BG) != 0 || c.bg == old_bg {
                c.bg = new_bg;
            } else {
                swap_pal(&mut c.bg);
            }
        };
        for c in &mut self.cells {
            remap(c);
        }
        for c in &mut self.alt_saved_cells {
            remap(c);
        }
        for line in &mut self.scrollback {
            for c in line {
                remap(c);
            }
        }
    }

    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(10);
        let new_rows = new_rows.max(4);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }
        let blank = Cell::blank(self.default_fg, self.default_bg);
        let (old_cols, old_rows) = (self.cols, self.rows);

        // Shrinking the height must keep the cursor line on screen: the rows above
        // it move into scrollback instead of the bottom rows being thrown away.
        let shift = (self.cur_row + 1).saturating_sub(new_rows);
        if !self.alt_screen {
            self.push_rows_to_scrollback(shift);
        }
        self.cells =
            reshape_cells(&self.cells, old_cols, old_rows, new_cols, new_rows, shift, blank);
        self.cur_row -= shift;

        // The main screen saved behind an alt-screen app (vim, less, htop) is
        // resized too, otherwise it is discarded when the app exits.
        if self.alt_screen && !self.alt_saved_cells.is_empty() {
            let saved_shift = (self.alt_saved_cur.1 + 1).saturating_sub(new_rows);
            for r in 0..saved_shift {
                let start = r * old_cols;
                if start + old_cols <= self.alt_saved_cells.len() {
                    if self.scrollback.len() >= self.max_scrollback {
                        self.scrollback.pop_front();
                    }
                    self.scrollback
                        .push_back(self.alt_saved_cells[start..start + old_cols].to_vec());
                }
            }
            self.alt_saved_cells = reshape_cells(
                &self.alt_saved_cells,
                old_cols,
                old_rows,
                new_cols,
                new_rows,
                saved_shift,
                blank,
            );
            self.alt_saved_cur.1 -= saved_shift;
            self.alt_saved_cur.0 = self.alt_saved_cur.0.min(new_cols - 1);
            self.alt_saved_scroll = (0, new_rows - 1);
        }

        self.saved_cur.row = self.saved_cur.row.saturating_sub(shift).min(new_rows - 1);
        self.saved_cur.col = self.saved_cur.col.min(new_cols - 1);
        self.osc133_prompt_row = self
            .osc133_prompt_row
            .and_then(|r| r.checked_sub(shift))
            .filter(|&r| r < new_rows);
        self.cols = new_cols;
        self.rows = new_rows;
        self.cur_col = self.cur_col.min(new_cols - 1);
        self.cur_row = self.cur_row.min(new_rows - 1);
        self.scroll_top = 0;
        self.scroll_bottom = new_rows - 1;
        self.pending_wrap = false;
        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
    }

    fn push_rows_to_scrollback(&mut self, n: usize) {
        for r in 0..n.min(self.rows) {
            if self.scrollback.len() >= self.max_scrollback {
                self.scrollback.pop_front();
            }
            let start = r * self.cols;
            self.scrollback.push_back(self.cells[start..start + self.cols].to_vec());
        }
    }

    pub fn clear_all(&mut self) {
        let blank = Cell::blank(self.default_fg, self.default_bg);
        self.cells.fill(blank);
        self.cur_col = 0;
        self.cur_row = 0;
        self.pending_wrap = false;
        self.scroll_offset = 0;
    }

    /// Hard Reset (`RIS` / `ESC c` / `Ctrl+Shift+R`): resets all terminal modes,
    /// clears alt screen, scrollback, hyperlinks, saved cursor, and attributes.
    pub fn hard_reset(&mut self) {
        self.alt_screen = false;
        self.alt_saved_cells.clear();
        self.scroll_top = 0;
        self.scroll_bottom = self.rows.saturating_sub(1);
        self.cursor_visible = true;
        self.app_cursor_keys = false;
        self.bracketed_paste = false;
        self.mouse_mode = MouseMode::Off;
        self.mouse_sgr = false;
        self.focus_reporting = false;
        self.osc133_at_prompt = false;
        self.osc133_prompt_col = None;
        self.osc133_prompt_row = None;
        self.cur_fg = self.default_fg;
        self.cur_bg = self.default_bg;
        self.cur_attr = ATTR_DEFAULT_FG | ATTR_DEFAULT_BG;
        self.cur_link_id = 0;
        self.hyperlinks.clear();
        self.saved_cur = SavedCursor {
            col: 0,
            row: 0,
            fg: self.default_fg,
            bg: self.default_bg,
            attr: self.cur_attr,
            link_id: 0,
            pending_wrap: false,
        };
        self.scrollback.clear();
        self.clear_all();
    }

    pub fn feed(&mut self, data: &[u8]) {
        for &b in data {
            match self.state {
                ParseState::Ground => self.handle_ground(b),
                ParseState::Esc => self.handle_esc(b),
                ParseState::EscCharset => {
                    self.state = ParseState::Ground;
                }
                ParseState::Csi => self.handle_csi(b),
                ParseState::Osc => {
                    if b == 0x07 {
                        self.finish_osc();
                        self.state = ParseState::Ground;
                    } else if b == 0x1b {
                        self.state = ParseState::OscEsc;
                    } else {
                        let cap = if self.osc_buf.starts_with(b"52;") {
                            MAX_OSC52_RAW
                        } else {
                            MAX_OSC_DEFAULT
                        };
                        if self.osc_buf.len() < cap {
                            self.osc_buf.push(b);
                        }
                    }
                }
                ParseState::OscEsc => {
                    if b == b'\\' {
                        self.finish_osc();
                    }
                    self.state = ParseState::Ground;
                }
            }
        }
    }

    fn handle_ground(&mut self, b: u8) {
        if self.utf8_need > 0 {
            if (b & 0xc0) == 0x80 {
                self.utf8_buf[self.utf8_len] = b;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_need {
                    if let Ok(s) = std::str::from_utf8(&self.utf8_buf[..self.utf8_len]) {
                        if let Some(ch) = s.chars().next() {
                            self.put_char(ch);
                        }
                    }
                    self.utf8_len = 0;
                    self.utf8_need = 0;
                }
                return;
            }
            self.utf8_len = 0;
            self.utf8_need = 0;
        }
        match b {
            0x1b => self.state = ParseState::Esc,
            b'\r' => {
                self.cur_col = 0;
                self.pending_wrap = false;
            }
            b'\n' | 0x0b | 0x0c => {
                self.pending_wrap = false;
                self.line_feed();
            }
            0x08 => {
                self.pending_wrap = false;
                self.cur_col = self.cur_col.saturating_sub(1);
            }
            b'\t' => {
                self.pending_wrap = false;
                let next = ((self.cur_col / 8) + 1) * 8;
                self.cur_col = next.min(self.cols - 1);
            }
            0x07 => {
                self.bell_rung = true;
            } // BEL
            0x20..=0x7e => self.put_char(b as char),
            0xc2..=0xdf => {
                self.utf8_buf[0] = b;
                self.utf8_len = 1;
                self.utf8_need = 2;
            }
            0xe0..=0xef => {
                self.utf8_buf[0] = b;
                self.utf8_len = 1;
                self.utf8_need = 3;
            }
            0xf0..=0xf4 => {
                self.utf8_buf[0] = b;
                self.utf8_len = 1;
                self.utf8_need = 4;
            }
            _ => {}
        }
    }

    fn handle_esc(&mut self, b: u8) {
        match b {
            b'[' => {
                self.csi_buf.clear();
                self.state = ParseState::Csi;
            }
            b']' => {
                self.osc_buf.clear();
                self.state = ParseState::Osc;
            }
            b'(' | b')' | b'*' | b'+' => {
                self.state = ParseState::EscCharset;
            }
            b'7' => {
                self.save_cursor();
                self.state = ParseState::Ground;
            }
            b'8' => {
                self.restore_cursor();
                self.state = ParseState::Ground;
            }
            b'M' => {
                self.pending_wrap = false;
                self.reverse_index();
                self.state = ParseState::Ground;
            }
            b'D' => {
                self.pending_wrap = false;
                self.line_feed();
                self.state = ParseState::Ground;
            }
            b'E' => {
                self.cur_col = 0;
                self.pending_wrap = false;
                self.line_feed();
                self.state = ParseState::Ground;
            }
            b'c' => {
                self.hard_reset();
                self.state = ParseState::Ground;
            }
            _ => self.state = ParseState::Ground,
        }
    }

    fn save_cursor(&mut self) {
        self.saved_cur = SavedCursor {
            col: self.cur_col,
            row: self.cur_row,
            fg: self.cur_fg,
            bg: self.cur_bg,
            attr: self.cur_attr,
            link_id: self.cur_link_id,
            pending_wrap: self.pending_wrap,
        };
    }

    fn restore_cursor(&mut self) {
        self.cur_col = self.saved_cur.col.min(self.cols - 1);
        self.cur_row = self.saved_cur.row.min(self.rows - 1);
        self.cur_fg = self.saved_cur.fg;
        self.cur_bg = self.saved_cur.bg;
        self.cur_attr = self.saved_cur.attr;
        self.cur_link_id = self.saved_cur.link_id;
        self.pending_wrap = self.saved_cur.pending_wrap;
    }

    fn handle_csi(&mut self, b: u8) {
        if (0x40..=0x7e).contains(&b) {
            self.exec_csi(b);
            self.state = ParseState::Ground;
        } else if self.csi_buf.len() < 128 {
            self.csi_buf.push(b);
        }
    }

    fn exec_csi(&mut self, fin: u8) {
        let raw = std::str::from_utf8(&self.csi_buf).unwrap_or("");
        let private = raw.starts_with('?');
        let secondary = raw.starts_with('>');
        let body = raw
            .strip_prefix('?')
            .or_else(|| raw.strip_prefix('>'))
            .unwrap_or(raw);
        let nums: Vec<usize> = if body.is_empty() {
            Vec::new()
        } else {
            body.split(';')
                .map(|p| {
                    // Cap like xterm: a hostile `CSI 18446744073709551615 A` must not
                    // overflow the cursor arithmetic (panic in debug, wrap in release).
                    let digits = p.split(':').next().unwrap_or("");
                    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
                        0
                    } else {
                        digits.parse::<usize>().unwrap_or(MAX_CSI_PARAM).min(MAX_CSI_PARAM)
                    }
                })
                .collect()
        };
        let p0 = nums.first().copied().unwrap_or(0);
        let p1 = nums.get(1).copied().unwrap_or(0);

        if private {
            if fin == b'h' || fin == b'l' {
                let enable = fin == b'h';
                for &code in &nums {
                    match code {
                        1 => self.app_cursor_keys = enable,
                        25 => self.cursor_visible = enable,
                        1000 => {
                            self.mouse_mode = if enable {
                                MouseMode::Normal
                            } else {
                                MouseMode::Off
                            };
                        }
                        1002 => {
                            self.mouse_mode = if enable {
                                MouseMode::Button
                            } else {
                                MouseMode::Off
                            };
                        }
                        1003 => {
                            self.mouse_mode = if enable {
                                MouseMode::Any
                            } else {
                                MouseMode::Off
                            };
                        }
                        1004 => self.focus_reporting = enable,
                        1006 => self.mouse_sgr = enable,
                        2004 => self.bracketed_paste = enable,
                        1049 | 47 | 1047 => {
                            if enable && !self.alt_screen {
                                self.alt_saved_cells = self.cells.clone();
                                self.alt_saved_cur = (self.cur_col, self.cur_row);
                                self.alt_saved_scroll = (self.scroll_top, self.scroll_bottom);
                                self.alt_screen = true;
                                self.scroll_top = 0;
                                self.scroll_bottom = self.rows - 1;
                                self.osc133_at_prompt = false;
                                self.clear_all();
                            } else if !enable && self.alt_screen {
                                self.alt_screen = false;
                                if self.alt_saved_cells.len() == self.cols * self.rows {
                                    self.cells = std::mem::take(&mut self.alt_saved_cells);
                                }
                                self.cur_col = self.alt_saved_cur.0.min(self.cols - 1);
                                self.cur_row = self.alt_saved_cur.1.min(self.rows - 1);
                                self.scroll_top = self.alt_saved_scroll.0.min(self.rows - 1);
                                self.scroll_bottom = self.alt_saved_scroll.1.min(self.rows - 1);
                                self.pending_wrap = false;
                            }
                        }
                        _ => {}
                    }
                }
            }
            return;
        }

        if secondary {
            if fin == b'c' && p0 == 0 {
                // DA2: Secondary Device Attributes (xterm-compatible VT220)
                self.pending_replies.push(b"\x1b[>0;115;0c".to_vec());
            }
            return;
        }

        match fin {
            b'm' => self.apply_sgr(&nums),
            b'A' => {
                self.pending_wrap = false;
                self.cur_row = self.cur_row.saturating_sub(p0.max(1));
            }
            b'B' => {
                self.pending_wrap = false;
                self.cur_row = (self.cur_row + p0.max(1)).min(self.rows - 1);
            }
            b'C' => {
                self.pending_wrap = false;
                self.cur_col = (self.cur_col + p0.max(1)).min(self.cols - 1);
            }
            b'D' => {
                self.pending_wrap = false;
                self.cur_col = self.cur_col.saturating_sub(p0.max(1));
            }
            b'E' => {
                self.pending_wrap = false;
                self.cur_row = (self.cur_row + p0.max(1)).min(self.rows - 1);
                self.cur_col = 0;
            }
            b'F' => {
                self.pending_wrap = false;
                self.cur_row = self.cur_row.saturating_sub(p0.max(1));
                self.cur_col = 0;
            }
            b'G' | b'`' => {
                self.pending_wrap = false;
                self.cur_col = p0.saturating_sub(1).min(self.cols - 1);
            }
            b'd' => {
                self.pending_wrap = false;
                self.cur_row = p0.saturating_sub(1).min(self.rows - 1);
            }
            b'H' | b'f' => {
                self.pending_wrap = false;
                self.cur_row = p0.saturating_sub(1).min(self.rows - 1);
                self.cur_col = p1.saturating_sub(1).min(self.cols - 1);
            }
            b'J' => {
                let blank = Cell::blank_styled(self.cur_fg, self.cur_bg, self.cur_attr);
                match p0 {
                    2 => {
                        self.cells.fill(blank);
                    }
                    3 => {
                        self.scrollback.clear();
                        self.scroll_offset = 0;
                    }
                    0 => {
                        let start = self.cur_row * self.cols + self.cur_col;
                        if start < self.cells.len() {
                            for c in &mut self.cells[start..] {
                                *c = blank;
                            }
                        }
                    }
                    1 => {
                        let end = (self.cur_row * self.cols + self.cur_col + 1).min(self.cells.len());
                        for c in &mut self.cells[..end] {
                            *c = blank;
                        }
                    }
                    _ => {}
                }
            }
            b'K' => {
                let blank = Cell::blank_styled(self.cur_fg, self.cur_bg, self.cur_attr);
                let row_s = self.cur_row * self.cols;
                match p0 {
                    0 => {
                        for c in &mut self.cells[row_s + self.cur_col..row_s + self.cols] {
                            *c = blank;
                        }
                    }
                    1 => {
                        for c in &mut self.cells[row_s..=(row_s + self.cur_col).min(row_s + self.cols - 1)] {
                            *c = blank;
                        }
                    }
                    2 => {
                        for c in &mut self.cells[row_s..row_s + self.cols] {
                            *c = blank;
                        }
                    }
                    _ => {}
                }
            }
            b'L' => {
                // Insert lines in scroll region
                let n = p0.max(1);
                if self.cur_row >= self.scroll_top && self.cur_row <= self.scroll_bottom {
                    self.scroll_region_down(self.cur_row, self.scroll_bottom, n);
                }
            }
            b'M' => {
                // Delete lines in scroll region
                let n = p0.max(1);
                if self.cur_row >= self.scroll_top && self.cur_row <= self.scroll_bottom {
                    self.scroll_region_up(self.cur_row, self.scroll_bottom, n, false);
                }
            }
            b'S' => {
                // Scroll up
                let n = p0.max(1);
                self.scroll_region_up(self.scroll_top, self.scroll_bottom, n, !self.alt_screen && self.scroll_top == 0);
            }
            b'T' => {
                // Scroll down
                let n = p0.max(1);
                self.scroll_region_down(self.scroll_top, self.scroll_bottom, n);
            }
            b'@' => {
                // Insert blank chars
                let n = p0.max(1).min(self.cols.saturating_sub(self.cur_col));
                let row_s = self.cur_row * self.cols;
                let blank = Cell::blank_styled(self.cur_fg, self.cur_bg, self.cur_attr);
                if self.cur_col + n < self.cols {
                    self.cells.copy_within(
                        row_s + self.cur_col..row_s + self.cols - n,
                        row_s + self.cur_col + n,
                    );
                }
                for c in &mut self.cells[row_s + self.cur_col..row_s + (self.cur_col + n).min(self.cols)] {
                    *c = blank;
                }
            }
            b'P' => {
                // Delete chars
                let n = p0.max(1).min(self.cols.saturating_sub(self.cur_col));
                let row_s = self.cur_row * self.cols;
                let blank = Cell::blank_styled(self.cur_fg, self.cur_bg, self.cur_attr);
                if self.cur_col + n < self.cols {
                    self.cells.copy_within(
                        row_s + self.cur_col + n..row_s + self.cols,
                        row_s + self.cur_col,
                    );
                }
                let fill_start = row_s + self.cols - n;
                for c in &mut self.cells[fill_start..row_s + self.cols] {
                    *c = blank;
                }
            }
            b'X' => {
                // Erase chars
                let n = p0.max(1).min(self.cols.saturating_sub(self.cur_col));
                let row_s = self.cur_row * self.cols;
                let blank = Cell::blank_styled(self.cur_fg, self.cur_bg, self.cur_attr);
                for c in &mut self.cells[row_s + self.cur_col..row_s + self.cur_col + n] {
                    *c = blank;
                }
            }
            b'r' => {
                // DECSTBM set scrolling region
                let top = p0.saturating_sub(1).min(self.rows - 1);
                let bot = if p1 == 0 {
                    self.rows - 1
                } else {
                    p1.saturating_sub(1).min(self.rows - 1)
                };
                if top < bot {
                    self.scroll_top = top;
                    self.scroll_bottom = bot;
                } else {
                    self.scroll_top = 0;
                    self.scroll_bottom = self.rows - 1;
                }
                self.cur_col = 0;
                self.cur_row = 0;
                self.pending_wrap = false;
            }
            b'c' => {
                if p0 == 0 {
                    // DA1: Primary Device Attributes (VT220 + ANSI color)
                    self.pending_replies.push(b"\x1b[?62;22c".to_vec());
                }
            }
            b'n' => {
                if p0 == 5 {
                    // DSR: Device Status Report -> Terminal OK
                    self.pending_replies.push(b"\x1b[0n".to_vec());
                } else if p0 == 6 {
                    let reply = format!("\x1b[{};{}R", self.cur_row + 1, self.cur_col + 1);
                    self.pending_replies.push(reply.into_bytes());
                }
            }
            b's' => self.save_cursor(),
            b'u' => self.restore_cursor(),
            _ => {}
        }
    }

    fn apply_sgr(&mut self, nums: &[usize]) {
        if nums.is_empty() {
            self.cur_fg = self.default_fg;
            self.cur_bg = self.default_bg;
            self.cur_attr = ATTR_DEFAULT_FG | ATTR_DEFAULT_BG;
            return;
        }
        let pal = if self.dark { &DARK_ANSI16 } else { &LIGHT_ANSI16 };
        let mut i = 0;
        while i < nums.len() {
            match nums[i] {
                0 => {
                    self.cur_fg = self.default_fg;
                    self.cur_bg = self.default_bg;
                    self.cur_attr = ATTR_DEFAULT_FG | ATTR_DEFAULT_BG;
                }
                1 => self.cur_attr |= ATTR_BOLD,
                2 => self.cur_attr |= ATTR_DIM,
                3 => self.cur_attr |= ATTR_ITALIC,
                4 => self.cur_attr |= ATTR_UNDERLINE,
                7 => self.cur_attr |= ATTR_INVERSE,
                9 => self.cur_attr |= ATTR_STRIKE,
                22 => self.cur_attr &= !(ATTR_BOLD | ATTR_DIM),
                23 => self.cur_attr &= !ATTR_ITALIC,
                24 => self.cur_attr &= !ATTR_UNDERLINE,
                27 => self.cur_attr &= !ATTR_INVERSE,
                29 => self.cur_attr &= !ATTR_STRIKE,
                30..=37 => {
                    self.cur_fg = pal[nums[i] - 30];
                    self.cur_attr &= !ATTR_DEFAULT_FG;
                }
                39 => {
                    self.cur_fg = self.default_fg;
                    self.cur_attr |= ATTR_DEFAULT_FG;
                }
                40..=47 => {
                    self.cur_bg = pal[nums[i] - 40];
                    self.cur_attr &= !ATTR_DEFAULT_BG;
                }
                49 => {
                    self.cur_bg = self.default_bg;
                    self.cur_attr |= ATTR_DEFAULT_BG;
                }
                90..=97 => {
                    self.cur_fg = pal[nums[i] - 90 + 8];
                    self.cur_attr &= !ATTR_DEFAULT_FG;
                }
                100..=107 => {
                    self.cur_bg = pal[nums[i] - 100 + 8];
                    self.cur_attr &= !ATTR_DEFAULT_BG;
                }
                38 | 48 => {
                    let is_fg = nums[i] == 38;
                    if i + 2 < nums.len() && nums[i + 1] == 5 {
                        let col = color_256(nums[i + 2].min(255) as u8, self.dark);
                        if is_fg {
                            self.cur_fg = col;
                            self.cur_attr &= !ATTR_DEFAULT_FG;
                        } else {
                            self.cur_bg = col;
                            self.cur_attr &= !ATTR_DEFAULT_BG;
                        }
                        i += 2;
                    } else if i + 4 < nums.len() && nums[i + 1] == 2 {
                        let col = (
                            nums[i + 2].min(255) as u8,
                            nums[i + 3].min(255) as u8,
                            nums[i + 4].min(255) as u8,
                        );
                        if is_fg {
                            self.cur_fg = col;
                            self.cur_attr &= !ATTR_DEFAULT_FG;
                        } else {
                            self.cur_bg = col;
                            self.cur_attr &= !ATTR_DEFAULT_BG;
                        }
                        i += 4;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn finish_osc(&mut self) {
        let s = String::from_utf8_lossy(&self.osc_buf);
        if let Some(rest) = s.strip_prefix("0;").or_else(|| s.strip_prefix("2;")) {
            let t = rest.trim();
            if !t.is_empty() {
                // Control characters (ESC, C1, newlines) never reach the WM title.
                self.title = t.chars().filter(|c| !c.is_control()).take(64).collect();
            }
        } else if let Some(rest) = s.strip_prefix("7;") {
            let uri = rest.trim();
            if !uri.is_empty() && parse_local_file_uri(uri).is_some() {
                self.cwd_uri = Some(uri.to_string());
            }
        } else if let Some(rest) = s.strip_prefix("8;") {
            if let Some((_, uri_raw)) = rest.split_once(';') {
                let uri = uri_raw.trim();
                if uri.is_empty() {
                    self.cur_link_id = 0;
                } else if uri.len() <= 2048 && is_safe_open_uri(uri) {
                    if let Some(pos) = self.hyperlinks.iter().position(|u| u == uri) {
                        self.cur_link_id = (pos + 1) as u32;
                    } else if self.hyperlinks.len() < MAX_HYPERLINKS {
                        self.hyperlinks.push(uri.to_string());
                        self.cur_link_id = self.hyperlinks.len() as u32;
                    }
                }
            }
        } else if let Some(rest) = s.strip_prefix("52;") {
            if let Some((targets, payload)) = rest.split_once(';') {
                let p = payload.trim();
                // Security: NEVER answer `?` clipboard read queries!
                if p != "?" && !p.is_empty() {
                    let wants_clip =
                        targets.is_empty() || targets.contains('c') || targets.contains('p');
                    if wants_clip {
                        if let Some(decoded) = decode_base64_capped(p.as_bytes(), MAX_OSC52_DECODED)
                        {
                            if let Ok(text) = String::from_utf8(decoded) {
                                let clean: String = text
                                    .chars()
                                    .filter(|&c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
                                    .collect();
                                if !clean.is_empty() {
                                    self.pending_clipboard = Some(clean);
                                }
                            }
                        }
                    }
                }
            }
        } else if let Some(rest) = s.strip_prefix("133;") {
            if rest.starts_with('B') {
                self.osc133_at_prompt = !self.alt_screen;
                self.osc133_prompt_col = Some(self.cur_col);
                self.osc133_prompt_row = Some(self.cur_row);
            } else if rest.starts_with('C') || rest.starts_with('A') || rest.starts_with('D') {
                self.osc133_at_prompt = false;
                if rest.starts_with('A') {
                    self.osc133_prompt_col = None;
                    self.osc133_prompt_row = None;
                }
            }
        }
    }

    fn put_char(&mut self, ch: char) {
        let width = char_cells(ch);
        if width == 0 {
            self.put_zero_width(ch);
            return;
        }
        if self.pending_wrap {
            self.cur_col = 0;
            self.pending_wrap = false;
            self.line_feed();
        }
        if width == 2 && self.cur_col + 2 > self.cols {
            // No room for both halves: pad the last column and wrap first.
            self.clear_wide_at(self.cur_row, self.cur_col);
            let idx = self.cur_row * self.cols + self.cur_col;
            if let Some(cell) = self.cells.get_mut(idx) {
                *cell = Cell::blank_styled(self.cur_fg, self.cur_bg, self.cur_attr);
            }
            self.cur_col = 0;
            self.line_feed();
        }
        let (row, col) = (self.cur_row, self.cur_col);
        self.clear_wide_at(row, col);
        if width == 2 {
            self.clear_wide_at(row, col + 1);
        }
        let cell = Cell {
            ch,
            fg: self.cur_fg,
            bg: self.cur_bg,
            attr: self.cur_attr,
            link_id: self.cur_link_id,
        };
        let idx = row * self.cols + col;
        if let Some(c) = self.cells.get_mut(idx) {
            *c = cell;
        }
        if width == 2 {
            if let Some(c) = self.cells.get_mut(idx + 1) {
                *c = Cell {
                    ch: WIDE_SPACER,
                    ..cell
                };
            }
        }
        if col + width >= self.cols {
            self.cur_col = self.cols - 1;
            self.pending_wrap = true;
        } else {
            self.cur_col = col + width;
        }
    }

    /// Before overwriting `(row, col)`, blank the other half of any double-width
    /// character that occupies it so no orphaned half is left behind.
    fn clear_wide_at(&mut self, row: usize, col: usize) {
        if col >= self.cols {
            return;
        }
        let base = row * self.cols;
        let Some(cur) = self.cells.get(base + col).copied() else {
            return;
        };
        let blank = Cell::blank_styled(cur.fg, cur.bg, cur.attr);
        if cur.ch == WIDE_SPACER && col > 0 {
            self.cells[base + col - 1] = Cell { ch: ' ', ..self.cells[base + col - 1] };
            self.cells[base + col] = Cell { ch: ' ', ..blank };
        } else if col + 1 < self.cols && self.cells[base + col + 1].ch == WIDE_SPACER {
            self.cells[base + col + 1] = Cell { ch: ' ', ..self.cells[base + col + 1] };
        }
    }

    /// Combining marks / zero-width characters do not advance the cursor. When a
    /// precomposed form exists the previous cell is updated, otherwise the mark is dropped.
    fn put_zero_width(&mut self, mark: char) {
        let row = self.cur_row;
        let prev_col = if self.pending_wrap {
            Some(self.cur_col)
        } else {
            self.cur_col.checked_sub(1)
        };
        let Some(mut col) = prev_col else {
            return;
        };
        let base = row * self.cols;
        if col > 0 && self.cells.get(base + col).is_some_and(|c| c.ch == WIDE_SPACER) {
            col -= 1;
        }
        if let Some(cell) = self.cells.get_mut(base + col) {
            if let Some(composed) = compose_mark(cell.ch, mark) {
                cell.ch = composed;
            }
        }
    }

    fn line_feed(&mut self) {
        if self.cur_row == self.scroll_bottom {
            let push_sb = !self.alt_screen && self.scroll_top == 0 && self.scroll_bottom == self.rows - 1;
            self.scroll_region_up(self.scroll_top, self.scroll_bottom, 1, push_sb);
        } else if self.cur_row + 1 < self.rows {
            self.cur_row += 1;
        }
    }

    fn reverse_index(&mut self) {
        if self.cur_row == self.scroll_top {
            self.scroll_region_down(self.scroll_top, self.scroll_bottom, 1);
        } else if self.cur_row > 0 {
            self.cur_row -= 1;
        }
    }

    fn scroll_region_up(&mut self, top: usize, bottom: usize, n: usize, push_scrollback: bool) {
        let region_h = bottom.saturating_sub(top) + 1;
        let n = n.min(region_h);
        if n == 0 {
            return;
        }
        if push_scrollback {
            for r in top..top + n {
                if self.scrollback.len() >= self.max_scrollback {
                    self.scrollback.pop_front();
                }
                let start = r * self.cols;
                self.scrollback.push_back(self.cells[start..start + self.cols].to_vec());
            }
            if self.scroll_offset > 0 {
                self.scroll_offset = (self.scroll_offset + n).min(self.scrollback.len());
            }
        }
        let src_start = (top + n) * self.cols;
        let src_end = (bottom + 1) * self.cols;
        let dst_start = top * self.cols;
        if src_start < src_end {
            self.cells.copy_within(src_start..src_end, dst_start);
        }
        let blank = Cell::blank(self.default_fg, self.default_bg);
        let clear_start = (bottom + 1 - n) * self.cols;
        self.cells[clear_start..src_end].fill(blank);
    }

    fn scroll_region_down(&mut self, top: usize, bottom: usize, n: usize) {
        let region_h = bottom.saturating_sub(top) + 1;
        let n = n.min(region_h);
        if n == 0 {
            return;
        }
        let src_start = top * self.cols;
        let src_end = (bottom + 1 - n) * self.cols;
        let dst_start = (top + n) * self.cols;
        if src_start < src_end {
            self.cells.copy_within(src_start..src_end, dst_start);
        }
        let blank = Cell::blank(self.default_fg, self.default_bg);
        let clear_end = (top + n) * self.cols;
        self.cells[src_start..clear_end].fill(blank);
    }

    /// Total lines (scrollback + active rows).
    pub fn total_lines(&self) -> usize {
        self.scrollback.len() + self.rows
    }

    /// Absolute row index corresponding to visible viewport row `vis_row`.
    pub fn visible_to_abs_row(&self, vis_row: usize) -> usize {
        let sb_len = self.scrollback.len();
        let offset = self.scroll_offset.min(sb_len);
        (sb_len - offset) + vis_row
    }

    /// Extract the current cursor line up to `cur_col` (for R26 prompt & ghost-text detection).
    pub fn current_line_prefix(&self) -> String {
        let start = self.cur_row * self.cols;
        let end = (start + self.cur_col.min(self.cols)).min(self.cells.len());
        cells_text(&self.cells[start..end])
    }

    /// True if there are no non-space characters after the cursor on the current row.
    pub fn cursor_at_eol(&self) -> bool {
        let start = self.cur_row * self.cols;
        let cur = (start + self.cur_col.min(self.cols)).min(self.cells.len());
        let row_end = (start + self.cols).min(self.cells.len());
        self.cells[cur..row_end].iter().all(|c| c.ch == ' ')
    }

    /// Full text of current cursor row (trimmed).
    pub fn current_row_text(&self) -> String {
        let start = self.cur_row * self.cols;
        let end = (start + self.cols).min(self.cells.len());
        cells_text(&self.cells[start..end]).trim_end().to_string()
    }

    pub fn visible_row(&self, vis_row: usize) -> &[Cell] {
        if self.scroll_offset == 0 {
            let s = vis_row.min(self.rows - 1) * self.cols;
            return &self.cells[s..s + self.cols];
        }
        let sb_len = self.scrollback.len();
        let offset = self.scroll_offset.min(sb_len);
        if vis_row < offset {
            let sb_idx = sb_len - offset + vis_row;
            if let Some(line) = self.scrollback.get(sb_idx) {
                return line.as_slice();
            }
        }
        let grid_r = vis_row.saturating_sub(offset).min(self.rows - 1);
        let s = grid_r * self.cols;
        &self.cells[s..s + self.cols]
    }

    pub fn abs_row(&self, abs_r: usize) -> Option<&[Cell]> {
        let sb_len = self.scrollback.len();
        if abs_r < sb_len {
            self.scrollback.get(abs_r).map(|v| v.as_slice())
        } else {
            let gr = abs_r - sb_len;
            if gr < self.rows {
                let s = gr * self.cols;
                Some(&self.cells[s..s + self.cols])
            } else {
                None
            }
        }
    }

    /// Compute word selection `(start_col, end_col_inclusive)` on visible row `vis_row` at `col`.
    pub fn word_bounds_at(&self, vis_row: usize, col: usize) -> (usize, usize) {
        let row = self.visible_row(vis_row);
        if row.is_empty() {
            return (0, 0);
        }
        let col = col.min(row.len() - 1);
        // The right half of a double-width character belongs to its left half.
        let class_at = |i: usize| {
            if row[i].ch == WIDE_SPACER && i > 0 {
                char_class(row[i - 1].ch)
            } else {
                char_class(row[i].ch)
            }
        };
        let kind = class_at(col);
        let mut s = col;
        while s > 0 && class_at(s - 1) == kind {
            s -= 1;
        }
        let mut e = col;
        while e + 1 < row.len() && class_at(e + 1) == kind {
            e += 1;
        }
        (s, e)
    }

    /// Compute non-empty line bounds `(0, last_non_space_or_end)` for triple-click selection.
    pub fn line_bounds_at(&self, vis_row: usize) -> (usize, usize) {
        let row = self.visible_row(vis_row);
        if row.is_empty() {
            return (0, 0);
        }
        (0, row.len() - 1)
    }

    /// Search scrollback + active rows for `query`. Returns all matches ordered top-to-bottom.
    pub fn search(&self, query: &str, match_case: bool) -> Vec<SearchMatch> {
        if query.is_empty() {
            return Vec::new();
        }
        let needle: Vec<char> = if match_case {
            query.chars().collect()
        } else {
            query.to_lowercase().chars().collect()
        };
        if needle.is_empty() {
            return Vec::new();
        }
        let nlen = needle.len();
        let mut out = Vec::new();
        let total = self.total_lines();
        for abs_r in 0..total {
            let Some(row) = self.abs_row(abs_r) else {
                continue;
            };
            if row.len() < nlen {
                continue;
            }
            let hay: Vec<char> = if match_case {
                row.iter().map(|c| c.ch).collect()
            } else {
                row.iter()
                    .map(|c| c.ch.to_lowercase().next().unwrap_or(c.ch))
                    .collect()
            };
            let mut c = 0;
            while c + nlen <= hay.len() {
                if hay[c..c + nlen] == needle[..] {
                    out.push(SearchMatch {
                        abs_row: abs_r,
                        start_col: c,
                        end_col: c + nlen,
                    });
                    c += nlen;
                } else {
                    c += 1;
                }
            }
        }
        out
    }

    /// Scroll viewport so `abs_row` is centered/visible.
    pub fn scroll_to_abs_row(&mut self, abs_row: usize) {
        let sb_len = self.scrollback.len();
        let top_visible = sb_len.saturating_sub(self.scroll_offset);
        let bot_visible = top_visible + self.rows.saturating_sub(1);
        if abs_row >= top_visible && abs_row <= bot_visible {
            return;
        }
        let desired_top = abs_row.saturating_sub(self.rows / 3);
        self.scroll_offset = sb_len.saturating_sub(desired_top).min(sb_len);
    }

    /// Raw character vector for active screen row `row`.
    pub fn active_row_chars(&self, row: usize) -> Vec<char> {
        let start = row.min(self.rows.saturating_sub(1)) * self.cols;
        let end = (start + self.cols).min(self.cells.len());
        self.cells[start..end].iter().map(|c| c.ch).collect()
    }

    /// Column index one past the last non-space char on active row `row`.
    pub fn active_row_content_len(&self, row: usize) -> usize {
        let start = row.min(self.rows.saturating_sub(1)) * self.cols;
        let end = (start + self.cols).min(self.cells.len());
        let slice = &self.cells[start..end];
        let mut len = slice.len();
        while len > 0 && slice[len - 1].ch == ' ' {
            len -= 1;
        }
        len
    }

    /// Detect explicit OSC 8 hyperlink or plain `http://` / `https://` / `file://` URL under `(vis_row, col)`.
    pub fn url_at(&self, vis_row: usize, col: usize) -> Option<UrlSpan> {
        let row = self.visible_row(vis_row);
        if col >= row.len() {
            return None;
        }
        // 1. Explicit OSC 8 hyperlink on cell
        let lid = row[col].link_id;
        if lid != 0 {
            if let Some(uri) = self.hyperlinks.get((lid - 1) as usize) {
                let mut sc = col;
                while sc > 0 && row[sc - 1].link_id == lid {
                    sc -= 1;
                }
                let mut ec = col + 1;
                while ec < row.len() && row[ec].link_id == lid {
                    ec += 1;
                }
                return Some(UrlSpan {
                    row: vis_row,
                    start_col: sc,
                    end_col: ec,
                    url: uri.clone(),
                });
            }
        }
        // 2. Plain text URL scan on the visible row
        let chars: Vec<char> = row.iter().map(|c| c.ch).collect();
        let line: String = chars.iter().collect();
        let mut search_from = 0usize;
        while search_from < line.len() {
            let tail = &line[search_from..];
            let next_hit = ["https://", "http://", "file://"]
                .iter()
                .filter_map(|p| tail.find(p))
                .min();
            let Some(rel) = next_hit else {
                break;
            };
            let byte_start = search_from + rel;
            let col_start = line[..byte_start].chars().count();
            let mut col_end = col_start;
            while col_end < chars.len() && is_url_char(chars[col_end]) {
                col_end += 1;
            }
            // Strip trailing punctuation and unbalanced closing brackets
            while col_end > col_start {
                let last = chars[col_end - 1];
                let strip = match last {
                    '.' | ',' | ';' | ':' | '!' | '?' => true,
                    ')' => {
                        let opens = chars[col_start..col_end].iter().filter(|&&c| c == '(').count();
                        let closes = chars[col_start..col_end].iter().filter(|&&c| c == ')').count();
                        closes > opens
                    }
                    ']' => {
                        let opens = chars[col_start..col_end].iter().filter(|&&c| c == '[').count();
                        let closes = chars[col_start..col_end].iter().filter(|&&c| c == ']').count();
                        closes > opens
                    }
                    _ => false,
                };
                if strip {
                    col_end -= 1;
                } else {
                    break;
                }
            }
            if col >= col_start && col < col_end {
                let url: String = chars[col_start..col_end].iter().collect();
                if url.len() > 8 {
                    return Some(UrlSpan {
                        row: vis_row,
                        start_col: col_start,
                        end_col: col_end,
                        url,
                    });
                }
            }
            // Advance past this occurrence
            search_from = byte_start + 7;
        }
        None
    }
}

/// Encode an X11 mouse event for PTY reporting (SGR 1006 or classic X10).
///
/// - `button_code`: `0` = Left, `1` = Middle, `2` = Right, `3` = No-button/Release,
///   `64` = Wheel Up, `65` = Wheel Down.
/// - `col`, `row`: 0-based grid coordinates.
/// - `press`: `true` for press/wheel/motion, `false` for button release.
#[allow(clippy::too_many_arguments)]
pub fn encode_mouse_event(
    button_code: u8,
    col: usize,
    row: usize,
    press: bool,
    sgr: bool,
    shift: bool,
    alt: bool,
    ctrl: bool,
    motion: bool,
) -> Option<Vec<u8>> {
    let mut cb: u8 = if !press && !sgr { 3 } else { button_code };
    if shift {
        cb |= 4;
    }
    if alt {
        cb |= 8;
    }
    if ctrl {
        cb |= 16;
    }
    if motion {
        cb |= 32;
    }
    let col1 = col.saturating_add(1);
    let row1 = row.saturating_add(1);
    if sgr {
        let suffix = if press { 'M' } else { 'm' };
        Some(format!("\x1b[<{cb};{col1};{row1}{suffix}").into_bytes())
    } else {
        if col1 > 223 || row1 > 223 {
            return None;
        }
        Some(vec![
            0x1b,
            b'[',
            b'M',
            cb.saturating_add(32),
            (col1 as u8).saturating_add(32),
            (row1 as u8).saturating_add(32),
        ])
    }
}

fn is_url_char(ch: char) -> bool {
    !ch.is_whitespace()
        && !ch.is_control()
        && !matches!(ch, '<' | '>' | '"' | '\'' | '`' | '{' | '}' | '|' | '^')
}

fn is_safe_open_uri(uri: &str) -> bool {
    uri.starts_with("http://")
        || uri.starts_with("https://")
        || uri.starts_with("mailto:")
}

/// Pure-Rust RFC 4648 base64 decoder with strict decoded-byte cap (for OSC 52).
pub fn decode_base64_capped(input: &[u8], max_out: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() * 3 / 4).min(max_out));
    let mut quad = [0u8; 4];
    let mut qlen = 0usize;
    let mut pad = 0usize;

    for &b in input {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad += 1;
            quad[qlen] = 0;
            qlen += 1;
        } else {
            if pad > 0 {
                return None;
            }
            let val = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                _ => return None,
            };
            quad[qlen] = val;
            qlen += 1;
        }
        if qlen == 4 {
            let b0 = (quad[0] << 2) | (quad[1] >> 4);
            let b1 = (quad[1] << 4) | (quad[2] >> 2);
            let b2 = (quad[2] << 6) | quad[3];
            let emit = match pad {
                0 => 3,
                1 => 2,
                2 => 1,
                _ => return None,
            };
            if out.len() + emit > max_out {
                return None;
            }
            out.push(b0);
            if emit >= 2 {
                out.push(b1);
            }
            if emit == 3 {
                out.push(b2);
            }
            qlen = 0;
            pad = 0;
        }
    }
    if qlen != 0 {
        // Tolerate unpadded trailing base64 (2 or 3 chars)
        if qlen == 2 {
            if out.len() + 1 > max_out {
                return None;
            }
            out.push((quad[0] << 2) | (quad[1] >> 4));
        } else if qlen == 3 {
            if out.len() + 2 > max_out {
                return None;
            }
            out.push((quad[0] << 2) | (quad[1] >> 4));
            out.push((quad[1] << 4) | (quad[2] >> 2));
        } else {
            return None;
        }
    }
    Some(out)
}

fn char_class(ch: char) -> u8 {
    if ch.is_whitespace() {
        0
    } else if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '~' | ':' | '@') {
        1
    } else {
        2
    }
}

pub(crate) fn local_hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(s) = std::str::from_utf8(&buf[..end]) {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    String::new()
}

pub(crate) fn parse_local_file_uri(uri: &str) -> Option<PathBuf> {
    let prefix = uri.get(..7)?;
    if !prefix.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &uri[7..];
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    let local = local_hostname();
    let host_ok = host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "::1"
        || (!local.is_empty() && host.eq_ignore_ascii_case(&local));
    if !host_ok {
        return None;
    }
    let encoded = &rest[slash..];
    let mut bytes = Vec::with_capacity(encoded.len());
    let raw = encoded.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(v) = u8::from_str_radix(
                std::str::from_utf8(&raw[i + 1..i + 3]).unwrap_or(""),
                16,
            ) {
                bytes.push(v);
                i += 3;
                continue;
            }
        }
        bytes.push(raw[i]);
        i += 1;
    }
    if bytes.contains(&0) {
        return None;
    }
    let path_str = String::from_utf8(bytes).ok()?;
    if path_str.chars().any(char::is_control) {
        return None;
    }
    Some(PathBuf::from(path_str))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Chaos: every CSI final byte with hostile parameters (huge, zero, overflowing,
    /// many params, private / secondary prefixes), truncated UTF-8 and runaway OSC
    /// must never panic (debug builds trap integer overflow) and must keep the cursor
    /// inside the grid, also after resizing to the minimum size.
    #[test]
    fn test_chaos_hostile_sequences_never_panic() {
        let huge = [
            "0",
            "1",
            "65535",
            "4294967295",
            "18446744073709551615",
            "99999999999999999999999",
            "",
            "-1",
        ];
        let prefixes = ["", "?", ">", "!", "=", " "];
        for (cols, rows) in [(80usize, 24usize), (10, 4), (1, 1)] {
            let mut vt = TerminalGrid::new(cols, rows, true);
            for fin in 0x40u8..=0x7e {
                for pre in prefixes {
                    for h in huge {
                        let seq = format!("\x1b[{pre}{h};{h};{h}{}", fin as char);
                        vt.feed(seq.as_bytes());
                        vt.feed(b"x\xe2\x82\xd0\x1b]0;\x01\x02t\x07");
                        assert!(vt.cur_row < vt.rows, "row {} >= {} after {seq:?}", vt.cur_row, vt.rows);
                        assert!(vt.cur_col < vt.cols, "col {} >= {} after {seq:?}", vt.cur_col, vt.cols);
                        assert!(vt.scroll_top <= vt.scroll_bottom && vt.scroll_bottom < vt.rows);
                    }
                }
            }
            let many: String = (0..500).map(|i| format!("{i};")).collect();
            vt.feed(format!("\x1b[{many}m\x1b[38;5;999999m\x1b[38;2;999;-1;3m").as_bytes());
            vt.feed(b"\x1b[?1049h\x1b[999;999r\x1b[5;2r\x1b[?1049l");
            vt.feed(&vec![b'A'; 10_000]);
            let mut osc = b"\x1b]2;".to_vec();
            osc.extend(std::iter::repeat_n(b'z', 100_000));
            osc.push(0x07);
            vt.feed(&osc);
            assert!(vt.title.chars().count() <= 64);
            vt.feed("\x1b]0;a\u{9b}b\x01c\x07".as_bytes());
            assert_eq!(vt.title, "abc");
            vt.feed(b"\x1b]52;c;!!!not-base64!!!\x07\x1b]133;B\x07\x1b]8;;javascript:alert(1)\x07");
            assert!(vt.hyperlinks.iter().all(|u| !u.starts_with("javascript:")));
            vt.resize(1, 1);
            vt.feed("日本😀й\u{301}\x1b[6n".as_bytes());
            assert!(vt.cur_row < vt.rows && vt.cur_col < vt.cols);
        }
    }

    #[test]
    fn test_vt_truecolor_cyrillic_alt_screen_and_scrollback() {
        let mut vt = TerminalGrid::new(80, 24, true);
        vt.feed("\x1b[38;2;6;182;212mПривіт Київ є і ї ґ\x1b[0m\r\n".as_bytes());
        assert_eq!(vt.cells[0].ch, 'П');
        assert_eq!(vt.cells[0].fg, (6, 182, 212));
        // Alternate screen switches and restores cleanly
        vt.feed(b"\x1b[?1049hVIM");
        assert!(vt.alt_screen);
        assert_eq!(vt.cells[0].ch, 'V');
        vt.feed(b"\x1b[?1049l");
        assert!(!vt.alt_screen);
        assert_eq!(vt.cells[0].ch, 'П');
    }

    #[test]
    fn test_word_bounds_and_search() {
        let mut vt = TerminalGrid::new(40, 6, true);
        vt.feed("hello world_123 Привіт\r\nsecond Hello line\r\n".as_bytes());
        assert_eq!(vt.word_bounds_at(0, 7), (6, 14)); // "world_123"
        assert_eq!(vt.word_bounds_at(0, 17), (16, 21)); // "Привіт"
        let matches_ci = vt.search("hello", false);
        assert_eq!(matches_ci.len(), 2);
        let matches_cs = vt.search("Hello", true);
        assert_eq!(matches_cs.len(), 1);
        assert_eq!(matches_cs[0].abs_row, 1);
    }

    #[test]
    fn test_scroll_region_and_theme_switch() {
        let mut vt = TerminalGrid::new(20, 6, true);
        vt.feed(b"HDR\r\nL1\r\nL2\r\nL3\r\nL4\r\nFTR");
        vt.feed(b"\x1b[2;5r\x1b[5;1H\nNEW");
        // Header row 0 and footer row 5 untouched
        assert_eq!(vt.cells[0].ch, 'H');
        assert_eq!(vt.cells[5 * 20].ch, 'F');
        // Theme switch remaps default bg/fg
        vt.set_theme(false);
        assert_eq!(vt.default_bg, LIGHT_TERM_BG);
        assert_eq!(vt.cells[0].bg, LIGHT_TERM_BG);
    }

    #[test]
    fn test_mouse_reporting_modes_and_sgr_x10_encoding() {
        let mut vt = TerminalGrid::new(80, 24, true);
        assert_eq!(vt.mouse_mode, MouseMode::Off);
        assert!(!vt.mouse_sgr);
        assert!(!vt.focus_reporting);

        vt.feed(b"\x1b[?1000;1006;1004h");
        assert_eq!(vt.mouse_mode, MouseMode::Normal);
        assert!(vt.mouse_reporting_active());
        assert!(vt.mouse_sgr);
        assert!(vt.focus_reporting);

        // SGR press & release at col=9, row=4 (1-based: 10, 5)
        assert_eq!(
            encode_mouse_event(0, 9, 4, true, true, false, false, false, false).unwrap(),
            b"\x1b[<0;10;5M"
        );
        assert_eq!(
            encode_mouse_event(0, 9, 4, false, true, false, false, false, false).unwrap(),
            b"\x1b[<0;10;5m"
        );
        // Wheel up SGR
        assert_eq!(
            encode_mouse_event(64, 2, 3, true, true, false, false, false, false).unwrap(),
            b"\x1b[<64;3;4M"
        );
        // Classic X10 press & release
        assert_eq!(
            encode_mouse_event(0, 0, 0, true, false, false, false, false, false).unwrap(),
            vec![0x1b, b'[', b'M', 32, 33, 33]
        );
        assert_eq!(
            encode_mouse_event(0, 0, 0, false, false, false, false, false, false).unwrap(),
            vec![0x1b, b'[', b'M', 35, 33, 33]
        );

        vt.feed(b"\x1b[?1002h");
        assert_eq!(vt.mouse_mode, MouseMode::Button);
        assert!(vt.mouse_report_motion(true));
        assert!(!vt.mouse_report_motion(false));

        vt.feed(b"\x1b[?1003h");
        assert_eq!(vt.mouse_mode, MouseMode::Any);
        assert!(vt.mouse_report_motion(false));

        vt.feed(b"\x1b[?1003l\x1b[?1006l\x1b[?1004l");
        assert_eq!(vt.mouse_mode, MouseMode::Off);
        assert!(!vt.mouse_sgr);
        assert!(!vt.focus_reporting);
    }

    #[test]
    fn test_da1_da2_dsr5n_and_sgr9_decsc_csi3j() {
        let mut vt = TerminalGrid::new(40, 6, true);
        // DA1, DA2, DSR 5n
        vt.feed(b"\x1b[c\x1b[0c\x1b[>c\x1b[5n");
        assert_eq!(
            vt.pending_replies,
            vec![
                b"\x1b[?62;22c".to_vec(),
                b"\x1b[?62;22c".to_vec(),
                b"\x1b[>0;115;0c".to_vec(),
                b"\x1b[0n".to_vec(),
            ]
        );

        // SGR 9 strikethrough + ESC 7/8 save/restore cursor & attrs
        vt.feed(b"\x1b[9;31mA\x1b7\x1b[0;32m\x1b[3;5HB\x1b8C");
        assert_eq!(vt.cells[0].ch, 'A');
        assert_ne!(vt.cells[0].attr & ATTR_STRIKE, 0);
        assert_eq!(vt.cells[1].ch, 'C');
        assert_ne!(vt.cells[1].attr & ATTR_STRIKE, 0);
        assert_eq!(vt.cells[1].fg, DARK_ANSI16[1]);

        // ESC M reverse index at top of screen scrolls down
        vt.feed(b"\x1b[1;1HTOP\x1b[1;1H\x1bMNEW");
        assert_eq!(vt.cells[0].ch, 'N');
        assert_eq!(vt.cells[40].ch, 'T');

        // Push scrollback and clear with CSI 3 J (scrollback cleared, screen kept)
        for i in 0..10 {
            vt.feed(format!("line {i}\r\n").as_bytes());
        }
        assert!(!vt.scrollback.is_empty());
        vt.feed(b"\x1b[3J");
        assert!(vt.scrollback.is_empty());
        assert_eq!(vt.scroll_offset, 0);
    }

    #[test]
    fn test_osc52_base64_and_osc8_url_detection() {
        let mut vt = TerminalGrid::new(80, 6, true);
        // OSC 52 clipboard write ("hello NFUA")
        vt.feed(b"\x1b]52;c;aGVsbG8gTkZVQQ==\x07");
        assert_eq!(vt.pending_clipboard.take().as_deref(), Some("hello NFUA"));

        // OSC 52 '?' read query MUST be ignored for security (no reply, no clipboard clobber)
        vt.pending_replies.clear();
        vt.feed(b"\x1b]52;c;?\x07");
        assert!(vt.pending_replies.is_empty());
        assert!(vt.pending_clipboard.is_none());

        // Plain URL detection with trailing punctuation stripped
        vt.feed(b"Visit (https://example.org/docs/guide), thanks.\r\n");
        let span = vt.url_at(0, 12).expect("plain https url");
        assert_eq!(span.url, "https://example.org/docs/guide");
        assert_eq!(span.start_col, 7);
        assert_eq!(span.end_col, 37);
        assert!(vt.url_at(0, 0).is_none());

        // OSC 8 explicit hyperlink (ST terminated)
        vt.feed(b"See \x1b]8;;https://nfua.local/status\x1b\\Status Page\x1b]8;;\x1b\\ now\r\n");
        let osc8 = vt.url_at(1, 6).expect("osc8 hyperlink");
        assert_eq!(osc8.url, "https://nfua.local/status");
        assert_eq!(osc8.start_col, 4);
        assert_eq!(osc8.end_col, 15);
        assert!(vt.url_at(1, 16).is_none());
    }

    fn row_text(vt: &TerminalGrid, r: usize) -> String {
        cells_text(&vt.cells[r * vt.cols..(r + 1) * vt.cols])
            .trim_end()
            .to_string()
    }

    #[test]
    fn test_char_cells_widths() {
        assert_eq!(char_cells('a'), 1);
        assert_eq!(char_cells('ї'), 1);
        assert_eq!(char_cells('─'), 1);
        assert_eq!(char_cells('日'), 2);
        assert_eq!(char_cells('😀'), 2);
        assert_eq!(char_cells('\u{301}'), 0);
        assert_eq!(char_cells('\u{200d}'), 0);
        assert_eq!(char_cells('\u{fe0f}'), 0);
    }

    #[test]
    fn test_wide_chars_take_two_cells_and_stay_in_step_with_shell() {
        let mut vt = TerminalGrid::new(20, 4, true);
        vt.feed("|日本|😀x".as_bytes());
        // 1 + 2 + 2 + 1 + 2 + 1 = 9 columns, exactly what readline's wcwidth assumes.
        assert_eq!(vt.cur_col, 9);
        assert_eq!(vt.cells[1].ch, '日');
        assert_eq!(vt.cells[2].ch, WIDE_SPACER);
        assert_eq!(vt.cells[3].ch, '本');
        assert_eq!(vt.cells[7].ch, WIDE_SPACER);
        assert_eq!(vt.cells[8].ch, 'x');
        // Extracted text never contains the spacer placeholder.
        assert_eq!(row_text(&vt, 0), "|日本|😀x");
        assert_eq!(vt.current_line_prefix(), "|日本|😀x");
        // Double-click on either half selects the whole CJK word.
        assert_eq!(vt.word_bounds_at(0, 2), (1, 4));
    }

    #[test]
    fn test_wide_char_at_last_column_wraps_whole() {
        let mut vt = TerminalGrid::new(10, 4, true);
        vt.feed("123456789日".as_bytes());
        assert_eq!(row_text(&vt, 0), "123456789");
        assert_eq!(vt.cells[10].ch, '日');
        assert_eq!(vt.cells[11].ch, WIDE_SPACER);
        assert_eq!((vt.cur_row, vt.cur_col), (1, 2));
    }

    #[test]
    fn test_overwriting_half_of_wide_char_clears_other_half() {
        let mut vt = TerminalGrid::new(10, 4, true);
        vt.feed("日本".as_bytes());
        // Overwrite the spacer of the first character.
        vt.feed(b"\x1b[1;2HX");
        assert_eq!(vt.cells[0].ch, ' ');
        assert_eq!(vt.cells[1].ch, 'X');
        assert_eq!(vt.cells[2].ch, '本');
        // Overwrite the left half of the second one.
        vt.feed(b"\x1b[1;3HY");
        assert_eq!(vt.cells[2].ch, 'Y');
        assert_eq!(vt.cells[3].ch, ' ');
        assert!(!row_text(&vt, 0).contains(WIDE_SPACER));
    }

    #[test]
    fn test_combining_marks_do_not_advance_and_compose() {
        let mut vt = TerminalGrid::new(20, 4, true);
        // Decomposed Ukrainian letters (as stored by some file systems) and Latin e + acute.
        vt.feed("и\u{306}і\u{308}e\u{301}q\u{301}!".as_bytes());
        assert_eq!(row_text(&vt, 0), "йїéq!");
        assert_eq!(vt.cur_col, 5);
        // A mark at column 0 with nothing before it is ignored safely.
        let mut vt2 = TerminalGrid::new(10, 4, true);
        vt2.feed("\u{301}a".as_bytes());
        assert_eq!(row_text(&vt2, 0), "a");
    }

    #[test]
    fn test_theme_switch_remaps_ansi_palette_colors() {
        let mut vt = TerminalGrid::new(40, 4, true);
        vt.feed(b"\x1b[33mY\x1b[43mB\x1b[0m\x1b[38;2;1;2;3mT\x1b[0m");
        assert_eq!(vt.cells[0].fg, DARK_ANSI16[3]);
        vt.set_theme(false);
        assert_eq!(vt.cells[0].fg, LIGHT_ANSI16[3], "yellow must be readable on white");
        assert_eq!(vt.cells[1].bg, LIGHT_ANSI16[3]);
        assert_eq!(vt.cells[2].fg, (1, 2, 3), "truecolor stays untouched");
        assert_eq!(vt.cells[5].bg, LIGHT_TERM_BG);
        vt.set_theme(true);
        assert_eq!(vt.cells[0].fg, DARK_ANSI16[3]);
        assert_eq!(vt.cells[1].bg, DARK_ANSI16[3]);
        // The pen color in use also follows the theme.
        vt.feed(b"\x1b[31m");
        vt.set_theme(false);
        assert_eq!(vt.cur_fg, LIGHT_ANSI16[1]);
    }

    #[test]
    fn test_shrinking_height_moves_top_rows_to_scrollback() {
        let mut vt = TerminalGrid::new(20, 10, true);
        for i in 1..=9 {
            vt.feed(format!("line{i}\r\n").as_bytes());
        }
        vt.feed(b"$ ");
        assert_eq!(vt.cur_row, 9);
        vt.resize(20, 4);
        // Cursor line (the prompt) is still on screen, nothing was thrown away.
        assert_eq!(vt.cur_row, 3);
        assert_eq!(row_text(&vt, 3), "$");
        assert_eq!(row_text(&vt, 0), "line7");
        let sb: Vec<String> = vt
            .scrollback
            .iter()
            .map(|l| cells_text(l).trim_end().to_string())
            .collect();
        assert_eq!(sb, ["line1", "line2", "line3", "line4", "line5", "line6"]);
        // Growing back keeps the content in place.
        vt.resize(20, 10);
        assert_eq!(row_text(&vt, 0), "line7");
        assert_eq!(vt.cur_row, 3);
    }

    #[test]
    fn test_shrinking_height_with_cursor_on_top_keeps_rows_in_place() {
        let mut vt = TerminalGrid::new(20, 10, true);
        vt.feed(b"top\r\nsecond");
        vt.resize(20, 4);
        assert!(vt.scrollback.is_empty());
        assert_eq!(row_text(&vt, 0), "top");
        assert_eq!((vt.cur_row, vt.cur_col), (1, 6));
    }

    #[test]
    fn test_resize_inside_alt_screen_keeps_main_screen() {
        let mut vt = TerminalGrid::new(30, 8, true);
        vt.feed(b"MAIN-MARKER\r\n$ less file");
        vt.feed(b"\x1b[?1049h\x1b[HPAGER CONTENT");
        vt.resize(24, 6);
        vt.feed(b"\x1b[?1049l");
        assert!(!vt.alt_screen);
        assert_eq!(row_text(&vt, 0), "MAIN-MARKER");
        assert_eq!(row_text(&vt, 1), "$ less file");
        assert_eq!(vt.cells.len(), 24 * 6);
        assert_eq!(vt.cur_row, 1);
        // Same when shrinking below the saved cursor row: rows go to scrollback.
        let mut vt2 = TerminalGrid::new(30, 8, true);
        for i in 1..=7 {
            vt2.feed(format!("m{i}\r\n").as_bytes());
        }
        vt2.feed(b"$ vim");
        vt2.feed(b"\x1b[?1049hEDITOR");
        vt2.resize(30, 4);
        vt2.feed(b"\x1b[?1049l");
        assert_eq!(row_text(&vt2, 3), "$ vim");
        assert_eq!(row_text(&vt2, 0), "m5");
        assert_eq!(vt2.scrollback.len(), 4);
    }

    #[test]
    fn test_osc52_strips_controls_and_osc7_rejects_remote_hosts() {
        let mut vt = TerminalGrid::new(80, 6, true);
        // "hi\x1b[201~\x07\nok" -> base64 "aGkbWzIwMX4HCm9r"
        vt.feed(b"\x1b]52;c;aGkbWzIwMX4HCm9r\x07");
        assert_eq!(vt.pending_clipboard.take().as_deref(), Some("hi[201~\nok"));

        // Remote host OSC 7 MUST be ignored
        vt.feed(b"\x1b]7;file://attacker.example/etc\x07");
        assert!(vt.cwd_uri.is_none());

        // Localhost / empty host OSC 7 is accepted
        vt.feed(b"\x1b]7;file://localhost/tmp\x07");
        assert_eq!(vt.cwd_uri.as_deref(), Some("file://localhost/tmp"));
        vt.feed(b"\x1b]7;file:///var/tmp\x07");
        assert_eq!(vt.cwd_uri.as_deref(), Some("file:///var/tmp"));

        // Local machine hostname is accepted
        let host = local_hostname();
        if !host.is_empty() {
            let seq = format!("\x1b]7;file://{host}/tmp\x07");
            vt.feed(seq.as_bytes());
            assert_eq!(vt.cwd_uri.as_deref(), Some(format!("file://{host}/tmp").as_str()));
        }

        // Security: OSC 8 must reject file:// URIs (preventing xdg-open execution of local files)
        assert!(is_safe_open_uri("https://example.com"));
        assert!(is_safe_open_uri("http://example.com"));
        assert!(is_safe_open_uri("mailto:user@example.com"));
        assert!(!is_safe_open_uri("file:///tmp/evil.desktop"));
        assert!(!is_safe_open_uri("file:///tmp/evil.AppImage"));
    }
}
