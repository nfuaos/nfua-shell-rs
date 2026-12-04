//! 1:1 pixel-perfect NFUA Notepad layout, glyph-accurate hit-testing, word wrap,
//! scrollbars, inline Find/Replace/GoTo/Path bars, Super User Mode gutter + syntax colors,
//! and zero-flicker MIT-SHM rendering at 100%-200%+ HiDPI scaling.

use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme as shell_theme;
use nfua_common_rs::scrollbar::clamp_len;

use crate::doc::{char_to_byte, tokenize_line, Document, Pos, TokenKind};
use crate::fonts::EditorFont;
use crate::menus::TOP_MENUS;
use crate::settings::NotepadSettings;

/// Exact CSS/Qt point-to-logical-pixel factor (`9pt = 12 logical px = 24 phys px @ 200%`).
pub const PT_TO_PX: f32 = 96.0 / 72.0;
pub const UI_PT: f32 = 9.0;
pub const UI_LOGICAL_PX: f32 = UI_PT * PT_TO_PX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarMode {
    None,
    Find,
    Replace,
    GoTo,
    OpenPath,
    SavePath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFocus {
    Editor,
    BarPrimary,
    BarSecondary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverTarget {
    None,
    MenuItem(usize),
    BarButton(BarBtn),
    VScrollThumb,
    HScrollThumb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarBtn {
    FindNext,
    FindPrev,
    ReplaceOne,
    ReplaceAll,
    ToggleCase,
    ToggleWrap,
    Encoding,
    Confirm,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualRow {
    pub line: usize,
    pub col_start: usize,
    pub col_end: usize,
}

#[derive(Debug, Clone)]
pub struct UiState {
    pub bar_mode: BarMode,
    pub focus: InputFocus,
    pub find_query: String,
    pub repl_query: String,
    pub goto_input: String,
    /// The Go To field still holds its prefilled line number, shown selected:
    /// the first typed digit / paste replaces it instead of appending to it.
    pub goto_prefilled: bool,
    pub path_input: String,
    pub match_case: bool,
    pub wrap_around: bool,
    pub status_notice: Option<String>,
    pub scroll_row: usize,
    pub scroll_x: i32,
    pub active_menu: Option<usize>,
    pub hover: HoverTarget,
    pub caret_visible: bool,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            bar_mode: BarMode::None,
            focus: InputFocus::Editor,
            find_query: String::new(),
            repl_query: String::new(),
            goto_input: String::new(),
            goto_prefilled: false,
            path_input: String::new(),
            match_case: false,
            wrap_around: true,
            status_notice: None,
            scroll_row: 0,
            scroll_x: 0,
            active_menu: None,
            hover: HoverTarget::None,
            caret_visible: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FrameLayout {
    pub menu_rects: [Rect; 5],
    pub menu_bar_rect: Rect,
    pub bar_primary_rect: Option<Rect>,
    pub bar_secondary_rect: Option<Rect>,
    pub bar_buttons: Vec<(Rect, BarBtn)>,
    pub editor_rect: Rect,
    pub text_x0: i32,
    pub gutter_w: i32,
    pub row_h: i32,
    pub visible_rows: usize,
    pub total_rows: usize,
    pub max_line_w: i32,
    pub vscroll_track: Option<Rect>,
    pub vscroll_thumb: Option<Rect>,
    pub hscroll_track: Option<Rect>,
    pub hscroll_thumb: Option<Rect>,
    pub status_cells: Vec<(Rect, &'static str)>,
    pub visual_rows: Vec<VisualRow>,
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub menu_bg: (u8, u8, u8),
    pub menu_fg: (u8, u8, u8),
    pub menu_border: (u8, u8, u8),
    pub menu_hover_bg: (u8, u8, u8),
    pub menu_hover_bdr: (u8, u8, u8),
    pub menu_press_bg: (u8, u8, u8),
    pub menu_press_bdr: (u8, u8, u8),
    pub ed_bg: (u8, u8, u8),
    pub ed_fg: (u8, u8, u8),
    pub sel_bg: (u8, u8, u8),
    pub sel_fg: (u8, u8, u8),
    pub find_match_bg: (u8, u8, u8),
    pub caret: (u8, u8, u8),
    pub line_bg: (u8, u8, u8),
    pub guide: (u8, u8, u8),
    pub gutter_bg: (u8, u8, u8),
    pub gutter_fg: (u8, u8, u8),
    pub gutter_cur: (u8, u8, u8),
    pub sb_track: (u8, u8, u8),
    pub sb_thumb: (u8, u8, u8),
    pub sb_hover: (u8, u8, u8),
    pub status_bg: (u8, u8, u8),
    pub status_fg: (u8, u8, u8),
    pub status_line: (u8, u8, u8),
    pub bar_bg: (u8, u8, u8),
    pub inp_bg: (u8, u8, u8),
    pub inp_bdr: (u8, u8, u8),
    pub btn_bg: (u8, u8, u8),
    pub btn_bdr: (u8, u8, u8),
    pub btn_hover_bg: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub dim: (u8, u8, u8),
}

impl Palette {
    pub fn for_mode(dark: bool, accent: (u8, u8, u8)) -> Self {
        // Borders, check marks and headings are drawn in the accent: never let it blend into the
        // dialog surface (black accent in Dark, white accent in Light).
        let surface = if dark { (43, 43, 43) } else { (240, 240, 240) };
        let accent = shell_theme::ensure_visible_on_bg(accent, surface, 3.5);
        if dark {
            Self {
                menu_bg: (43, 43, 43),          // #2b2b2b
                menu_fg: (255, 255, 255),       // #ffffff
                menu_border: (60, 60, 60),      // #3c3c3c
                menu_hover_bg: (65, 65, 65),    // #414141
                menu_hover_bdr: (65, 65, 65),
                menu_press_bg: (85, 85, 85),    // #555555
                menu_press_bdr: (85, 85, 85),
                ed_bg: (30, 30, 30),            // #1e1e1e
                ed_fg: (255, 255, 255),         // #ffffff
                sel_bg: (0, 120, 215),          // #0078d7
                sel_fg: (255, 255, 255),
                find_match_bg: (97, 74, 24),
                caret: (255, 255, 255),
                line_bg: (40, 40, 40),          // #282828
                guide: (64, 64, 64),            // #404040
                gutter_bg: (30, 30, 30),        // #1e1e1e
                gutter_fg: (133, 133, 133),     // #858585
                gutter_cur: (198, 198, 198),    // #c6c6c6
                sb_track: (23, 23, 23),         // #171717
                sb_thumb: (77, 77, 77),         // #4d4d4d
                sb_hover: (122, 122, 122),      // #7a7a7a
                status_bg: (43, 43, 43),        // #2b2b2b
                status_fg: (255, 255, 255),
                status_line: (83, 83, 83),      // #535353
                bar_bg: (43, 43, 43),
                inp_bg: (30, 30, 30),
                inp_bdr: (155, 155, 155),
                btn_bg: (51, 51, 51),
                btn_bdr: (155, 155, 155),
                btn_hover_bg: (61, 61, 61),
                accent,
                dim: (154, 154, 154),
            }
        } else {
            Self {
                menu_bg: (255, 255, 255),       // #ffffff
                menu_fg: (0, 0, 0),             // #000000
                menu_border: (213, 213, 213),   // #d5d5d5
                menu_hover_bg: (229, 243, 255), // #e5f3ff
                menu_hover_bdr: (204, 232, 255),// #cce8ff
                menu_press_bg: (204, 232, 255), // #cce8ff
                menu_press_bdr: (153, 209, 255),// #99d1ff
                ed_bg: (255, 255, 255),         // #ffffff
                ed_fg: (0, 0, 0),               // #000000
                sel_bg: (0, 120, 215),          // #0078d7
                sel_fg: (255, 255, 255),
                find_match_bg: (255, 236, 153),
                caret: (0, 0, 0),
                line_bg: (243, 243, 243),       // #f3f3f3
                guide: (211, 211, 211),         // #d3d3d3
                gutter_bg: (255, 255, 255),     // #ffffff
                gutter_fg: (35, 120, 147),      // #237893
                gutter_cur: (11, 33, 111),      // #0b216f
                sb_track: (240, 240, 240),      // #f0f0f0
                sb_thumb: (205, 205, 205),      // #cdcdcd
                sb_hover: (166, 166, 166),      // #a6a6a6
                status_bg: (240, 240, 240),     // #f0f0f0
                status_fg: (0, 0, 0),
                status_line: (215, 215, 215),   // #d7d7d7
                bar_bg: (240, 240, 240),
                inp_bg: (255, 255, 255),
                inp_bdr: (122, 122, 122),
                btn_bg: (225, 225, 225),
                btn_bdr: (173, 173, 173),
                btn_hover_bg: (229, 241, 251),
                accent,
                dim: (109, 109, 109),
            }
        }
    }

    pub fn token_color(&self, kind: TokenKind, dark: bool) -> (u8, u8, u8) {
        if dark {
            match kind {
                TokenKind::Keyword => (86, 156, 214),
                TokenKind::String => (206, 145, 120),
                TokenKind::Comment => (106, 153, 85),
                TokenKind::Number => (181, 206, 168),
                TokenKind::TypeName => (78, 201, 176),
                TokenKind::Macro => (220, 220, 170),
            }
        } else {
            match kind {
                TokenKind::Keyword => (0, 0, 255),
                TokenKind::String => (163, 21, 21),
                TokenKind::Comment => (0, 128, 0),
                TokenKind::Number => (9, 134, 88),
                TokenKind::TypeName => (38, 127, 153),
                TokenKind::Macro => (121, 94, 38),
            }
        }
    }
}

pub fn editor_logical_px(st: &NotepadSettings) -> f32 {
    (st.font_pt * (st.zoom as f32 / 100.0) * PT_TO_PX).max(4.0)
}

pub fn editor_row_height(ed_font: &mut EditorFont, st: &NotepadSettings, scale: f32) -> (i32, i32) {
    let lpx = editor_logical_px(st);
    let (asc, desc, _lh) = ed_font.line_metrics(lpx, scale);
    // Match Qt's QFontMetricsF::height() for Arial 11pt @ 200% (32px = asc + desc)
    let phys_px = (lpx * scale.max(0.5)).round() as i32;
    let row_h = (asc + desc).max(((phys_px as f32) * 1.10).round() as i32).max(8);
    (asc, row_h)
}

/// Compute exact physical x-offset for every character boundary `0..=chars.len()` on a line,
/// expanding `\t` to 8-space tab stops so caret, selection, and click hit-testing match 100%.
pub fn line_char_xs(
    ed_font: &mut EditorFont,
    line: &str,
    lpx: f32,
    scale: f32,
) -> Vec<i32> {
    let space_w = ed_font.measure_width(" ", lpx, scale).max(1);
    let tab_w = space_w * 8;
    let mut xs = Vec::with_capacity(line.chars().count() + 1);
    xs.push(0);
    let mut x = 0i32;

    let mut seg_start = 0usize;
    for (bidx, ch) in line.char_indices() {
        if ch == '\t' {
            if bidx > seg_start {
                for adv in ed_font.char_advances(&line[seg_start..bidx], lpx, scale) {
                    x += adv;
                    xs.push(x);
                }
            }
            let next_stop = ((x / tab_w) + 1) * tab_w;
            x = next_stop;
            xs.push(x);
            seg_start = bidx + 1;
        }
    }
    if seg_start < line.len() {
        for adv in ed_font.char_advances(&line[seg_start..], lpx, scale) {
            x += adv;
            xs.push(x);
        }
    }
    xs
}

/// Build the list of visual rows (1:1 with logical lines when wrap is off; wrapped at viewport
/// width when Word Wrap is on).
pub fn build_visual_rows(
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    scale: f32,
    wrap_width_px: i32,
) -> (Vec<VisualRow>, i32) {
    let lpx = editor_logical_px(st);
    let mut rows = Vec::with_capacity(doc.lines.len());
    let mut max_w = 0i32;

    if !st.wrap || wrap_width_px <= 32 {
        for (l, s) in doc.lines.iter().enumerate() {
            let char_len = s.chars().count();
            rows.push(VisualRow {
                line: l,
                col_start: 0,
                col_end: char_len,
            });
            if !s.is_empty() && doc.lines.len() <= 4000 {
                let xs = line_char_xs(ed_font, s, lpx, scale);
                max_w = max_w.max(*xs.last().unwrap_or(&0));
            }
        }
        return (rows, max_w);
    }

    for (l, s) in doc.lines.iter().enumerate() {
        let chars: Vec<char> = s.chars().collect();
        if chars.is_empty() {
            rows.push(VisualRow {
                line: l,
                col_start: 0,
                col_end: 0,
            });
            continue;
        }
        let xs = line_char_xs(ed_font, s, lpx, scale);
        let mut start = 0usize;
        while start < chars.len() {
            let base_x = xs[start];
            let mut end = start + 1;
            let mut last_space: Option<usize> = None;
            while end <= chars.len() {
                let w = xs[end] - base_x;
                if w > wrap_width_px && end > start + 1 {
                    break;
                }
                if chars[end - 1].is_whitespace() {
                    last_space = Some(end);
                }
                end += 1;
            }
            let break_at = if end > chars.len() {
                chars.len()
            } else {
                let fit_end = (end - 1).max(start + 1);
                if let Some(sp) = last_space {
                    if sp > start && sp <= fit_end {
                        sp
                    } else {
                        fit_end
                    }
                } else {
                    fit_end
                }
            };
            max_w = max_w.max(xs[break_at] - base_x);
            rows.push(VisualRow {
                line: l,
                col_start: start,
                col_end: break_at,
            });
            start = break_at;
        }
    }
    (rows, max_w)
}

/// Find the visual row index containing `pos`.
pub fn visual_row_of(rows: &[VisualRow], pos: Pos) -> usize {
    for (idx, r) in rows.iter().enumerate() {
        if r.line == pos.line {
            let is_last_of_line = rows.get(idx + 1).is_none_or(|n| n.line != pos.line);
            if is_last_of_line || (pos.col >= r.col_start && pos.col < r.col_end) {
                return idx;
            }
        }
    }
    rows.len().saturating_sub(1)
}

/// Last caret column that still belongs to visual row `idx`. On a wrapped row
/// that continues on the next row, `col_end` is also the next row's first
/// column (and `visual_row_of` maps it there), so the caret stops one column
/// earlier. Otherwise End / Up / Down on a wrapped line jumped one row too far
/// and Up could get stuck at a row boundary.
pub fn row_caret_end(rows: &[VisualRow], idx: usize) -> usize {
    let Some(r) = rows.get(idx) else {
        return 0;
    };
    let continues = rows.get(idx + 1).is_some_and(|n| n.line == r.line);
    if continues && r.col_end > r.col_start {
        r.col_end - 1
    } else {
        r.col_end
    }
}

/// Hit-test physical `(px, py)` inside the editor viewport to exact document `Pos`.
pub fn hit_test_editor(
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    ui: &UiState,
    layout: &FrameLayout,
    scale: f32,
    px: i32,
    py: i32,
) -> Pos {
    if layout.visual_rows.is_empty() {
        return Pos::new(0, 0);
    }
    let rel_y = (py - layout.editor_rect.y).max(0);
    let vis_idx = (rel_y / layout.row_h.max(1)) as usize;
    let ridx = (ui.scroll_row + vis_idx).min(layout.visual_rows.len() - 1);
    let vrow = layout.visual_rows[ridx];
    let line_str = &doc.lines[vrow.line];
    let lpx = editor_logical_px(st);
    let xs = line_char_xs(ed_font, line_str, lpx, scale);
    let row_base_x = xs[vrow.col_start];
    let target_x = (px - layout.text_x0 + ui.scroll_x).max(0) + row_base_x;

    let mut best_col = vrow.col_end;
    for c in vrow.col_start..vrow.col_end {
        let mid = (xs[c] + xs[c + 1]) / 2;
        if target_x < mid {
            best_col = c;
            break;
        }
    }
    best_col = best_col.min(row_caret_end(&layout.visual_rows, ridx));
    Pos::new(vrow.line, best_col.min(line_str.chars().count()))
}

/// Physical pixel `(x, y)` center of character boundary `pos` inside the window (for live tests & caret).
pub fn pos_to_xy(
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    ui: &UiState,
    layout: &FrameLayout,
    scale: f32,
    pos: Pos,
) -> (i32, i32) {
    let ridx = visual_row_of(&layout.visual_rows, pos);
    let vrow = layout.visual_rows[ridx];
    let line_str = &doc.lines[vrow.line];
    let lpx = editor_logical_px(st);
    let xs = line_char_xs(ed_font, line_str, lpx, scale);
    let c = pos.col.min(xs.len().saturating_sub(1));
    let x = layout.text_x0 - ui.scroll_x + (xs[c] - xs[vrow.col_start]);
    let y = layout.editor_rect.y + ((ridx as i32 - ui.scroll_row as i32) * layout.row_h);
    (x, y)
}

/// Text typed or pasted into the inline bar field of `mode`: the Go To field
/// keeps only ASCII digits (a line number), every other field takes it as is.
pub fn bar_input_filter(mode: BarMode, input: &str) -> String {
    if mode == BarMode::GoTo {
        input.chars().filter(char::is_ascii_digit).collect()
    } else {
        input.to_string()
    }
}

/// Ensure the caret is scrolled into view vertically and horizontally.
pub fn ensure_caret_visible(
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    ui: &mut UiState,
    layout: &FrameLayout,
    scale: f32,
) {
    if layout.visual_rows.is_empty() {
        ui.scroll_row = 0;
        ui.scroll_x = 0;
        return;
    }
    let ridx = visual_row_of(&layout.visual_rows, doc.cur);
    let vis = layout.visible_rows.max(1);
    if ridx < ui.scroll_row {
        ui.scroll_row = ridx;
    } else if ridx >= ui.scroll_row + vis {
        ui.scroll_row = ridx + 1 - vis;
    }
    let max_top = layout.visual_rows.len().saturating_sub(vis);
    ui.scroll_row = ui.scroll_row.min(max_top);

    if st.wrap {
        ui.scroll_x = 0;
    } else {
        let lpx = editor_logical_px(st);
        let xs = line_char_xs(ed_font, &doc.lines[doc.cur.line], lpx, scale);
        let cx = xs[doc.cur.col.min(xs.len() - 1)];
        let view_w = (layout.editor_rect.w - layout.gutter_w - (4.0 * scale).round() as i32).max(20);
        ui.scroll_x = caret_scroll_x(cx, ui.scroll_x, view_w, scale);
    }
}

/// Horizontal scroll offset that keeps a caret at pixel `cx` in view.
/// Never negative: `i32::saturating_sub` does not stop at 0, so the old
/// `cx.saturating_sub(margin)` left a gap before column 1 after End → Home.
pub fn caret_scroll_x(cx: i32, scroll_x: i32, view_w: i32, scale: f32) -> i32 {
    let scroll_x = scroll_x.max(0);
    if cx < scroll_x {
        (cx - (16.0 * scale).round() as i32).max(0)
    } else if cx > scroll_x + view_w - (12.0 * scale).round() as i32 {
        (cx - view_w + (24.0 * scale).round() as i32).max(0)
    } else {
        scroll_x
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_run_with_tabs(
    surf: &mut ShmSurface,
    ed_font: &mut EditorFont,
    x_origin: i32,
    baseline_y: i32,
    clip_min_x: i32,
    clip_max_x: i32,
    slice: &str,
    xs: &[i32],
    col_offset: usize,
    base_col_x: i32,
    lpx: f32,
    scale: f32,
    color: (u8, u8, u8),
) {
    if slice.is_empty() || clip_max_x <= clip_min_x {
        return;
    }
    let mut run_start_b = 0usize;
    let mut run_start_c = 0usize;
    let mut c_idx = 0usize;
    for (bidx, ch) in slice.char_indices() {
        if ch == '\t' {
            if bidx > run_start_b {
                let rx = x_origin + (xs[col_offset + run_start_c] - base_col_x);
                if rx < clip_max_x {
                    ed_font.draw_line(
                        surf,
                        rx,
                        baseline_y,
                        clip_min_x,
                        clip_max_x,
                        &slice[run_start_b..bidx],
                        lpx,
                        scale,
                        color,
                    );
                }
            }
            run_start_b = bidx + 1;
            run_start_c = c_idx + 1;
        }
        c_idx += 1;
    }
    if run_start_b < slice.len() {
        let rx = x_origin + (xs[col_offset + run_start_c] - base_col_x);
        if rx < clip_max_x {
            ed_font.draw_line(
                surf,
                rx,
                baseline_y,
                clip_min_x,
                clip_max_x,
                &slice[run_start_b..],
                lpx,
                scale,
                color,
            );
        }
    }
}

/// Compute layout and render the complete Notepad frame into `surf`.
#[allow(clippy::too_many_arguments)]
pub fn render_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    ui: &UiState,
    scale: f32,
    dark: bool,
    accent: (u8, u8, u8),
) -> FrameLayout {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let pal = Palette::for_mode(dark, accent);

    let (ui_asc, ui_desc, _ui_lh) = text.line_metrics(UI_LOGICAL_PX, scale, FontRole::UiRegular);
    let (ed_asc, row_h) = editor_row_height(ed_font, st, scale);
    let ed_lpx = editor_logical_px(st);
    let bdr_px = s(1).max(1);

    // 1. Menu Bar (23 logical px = 46 physical px at 200%, 1px bottom border)
    let menu_h = s(23);
    let menu_bar_rect = Rect::new(0, 0, w, menu_h);
    surf.fill_rect(0, 0, w, menu_h, pal.menu_bg);
    surf.fill_rect(0, menu_h - bdr_px, w, bdr_px, pal.menu_border);

    let mut menu_rects = [Rect::new(0, 0, 0, 0); 5];
    let mut mx = s(3);
    let pad_x = s(12);
    let menu_text_y = ((menu_h - bdr_px) - (ui_asc + ui_desc)) / 2 + ui_asc;
    for (i, label) in TOP_MENUS.iter().enumerate() {
        let lw = text.measure_width(label, UI_LOGICAL_PX, scale, FontRole::UiRegular);
        let iw = lw + pad_x * 2;
        let r = Rect::new(mx, 0, iw, menu_h - bdr_px);
        menu_rects[i] = r;
        let is_active = ui.active_menu == Some(i);
        let is_hover = ui.hover == HoverTarget::MenuItem(i);
        if is_active {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.menu_press_bg);
            surf.stroke_rect(r.x, r.y, r.w, r.h, bdr_px, pal.menu_press_bdr);
        } else if is_hover {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.menu_hover_bg);
            surf.stroke_rect(r.x, r.y, r.w, r.h, bdr_px, pal.menu_hover_bdr);
        }
        surf.draw_text(
            text,
            r.x + pad_x,
            menu_text_y,
            r.x + r.w - s(2),
            label,
            UI_LOGICAL_PX,
            scale,
            FontRole::UiRegular,
            pal.menu_fg,
        );
        mx += iw;
    }

    // 2. Inline Find / Replace / Go To / Open / Save Path bar (optional)
    let bar_h = match ui.bar_mode {
        BarMode::None => 0,
        BarMode::Find | BarMode::GoTo | BarMode::OpenPath | BarMode::SavePath => s(34),
        BarMode::Replace => s(66),
    };
    let bar_rect = (bar_h > 0).then(|| Rect::new(0, menu_h, w, bar_h));
    let mut bar_primary_rect = None;
    let mut bar_secondary_rect = None;
    let mut bar_buttons = Vec::new();

    if let Some(br) = bar_rect {
        surf.fill_rect(br.x, br.y, br.w, br.h, pal.bar_bg);
        surf.fill_rect(br.x, br.y + br.h - bdr_px, br.w, bdr_px, pal.menu_border);

        let draw_btn = |surf: &mut ShmSurface,
                        text: &mut TextEngine,
                        btns: &mut Vec<(Rect, BarBtn)>,
                        x: i32,
                        y: i32,
                        bw: i32,
                        bh: i32,
                        lbl: &str,
                        btn: BarBtn,
                        checked: Option<bool>| {
            let r = Rect::new(x, y, bw, bh);
            let hov = ui.hover == HoverTarget::BarButton(btn);
            let bg = if checked == Some(true) {
                pal.accent
            } else if hov {
                pal.btn_hover_bg
            } else {
                pal.btn_bg
            };
            let bdr = if hov || checked == Some(true) {
                pal.accent
            } else {
                pal.btn_bdr
            };
            let fg = if checked == Some(true) {
                shell_theme::contrast_ink(pal.accent)
            } else {
                pal.menu_fg
            };
            surf.fill_rect(r.x, r.y, r.w, r.h, bg);
            surf.stroke_rect(r.x, r.y, r.w, r.h, bdr_px, bdr);
            let tw = text.measure_width(lbl, UI_LOGICAL_PX, scale, FontRole::UiRegular);
            let tx = r.x + ((r.w - tw) / 2).max(s(4));
            let ty = r.y + (r.h - (ui_asc + ui_desc)) / 2 + ui_asc;
            surf.draw_text(
                text,
                tx,
                ty,
                r.x + r.w - s(2),
                lbl,
                UI_LOGICAL_PX,
                scale,
                FontRole::UiRegular,
                fg,
            );
            btns.push((r, btn));
        };

        let draw_input = |surf: &mut ShmSurface,
                          text: &mut TextEngine,
                          r: Rect,
                          val: &str,
                          focused: bool,
                          selected: bool| {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.inp_bg);
            surf.stroke_rect(
                r.x,
                r.y,
                r.w,
                r.h,
                bdr_px,
                if focused { pal.accent } else { pal.inp_bdr },
            );
            let ty = r.y + (r.h - (ui_asc + ui_desc)) / 2 + ui_asc;
            let sel = focused && selected && !val.is_empty();
            if sel {
                let tw = text.measure_width(val, UI_LOGICAL_PX, scale, FontRole::UiRegular);
                let sw = tw.min(r.w - s(10));
                surf.fill_rect(r.x + s(5), r.y + s(4), sw + s(2), r.h - s(8), pal.sel_bg);
            }
            let drawn = surf.draw_text(
                text,
                r.x + s(6),
                ty,
                r.x + r.w - s(6),
                val,
                UI_LOGICAL_PX,
                scale,
                FontRole::UiRegular,
                if sel { pal.sel_fg } else { pal.ed_fg },
            );
            if focused && ui.caret_visible && !sel {
                let cx = (r.x + s(6) + drawn).min(r.x + r.w - s(4));
                surf.fill_rect(cx, r.y + s(4), s(1).max(1), r.h - s(8), pal.caret);
            }
        };

        let r1_y = br.y + s(5);
        let bh = s(24);
        let lbl_y1 = r1_y + (bh - (ui_asc + ui_desc)) / 2 + ui_asc;

        match ui.bar_mode {
            BarMode::Find | BarMode::Replace => {
                surf.draw_text(
                    text,
                    s(10),
                    lbl_y1,
                    s(86),
                    "Find what:",
                    UI_LOGICAL_PX,
                    scale,
                    FontRole::UiRegular,
                    pal.menu_fg,
                );
                let inp1 = Rect::new(s(88), r1_y, s(220), bh);
                draw_input(surf, text, inp1, &ui.find_query, ui.focus == InputFocus::BarPrimary, false);
                bar_primary_rect = Some(inp1);

                let mut bx = inp1.x + inp1.w + s(8);
                draw_btn(surf, text, &mut bar_buttons, bx, r1_y, s(74), bh, "Find Next", BarBtn::FindNext, None);
                bx += s(80);
                draw_btn(surf, text, &mut bar_buttons, bx, r1_y, s(66), bh, "Previous", BarBtn::FindPrev, None);
                bx += s(74);
                draw_btn(
                    surf,
                    text,
                    &mut bar_buttons,
                    bx,
                    r1_y,
                    s(84),
                    bh,
                    "Match case",
                    BarBtn::ToggleCase,
                    Some(ui.match_case),
                );
                bx += s(90);
                draw_btn(
                    surf,
                    text,
                    &mut bar_buttons,
                    bx,
                    r1_y,
                    s(90),
                    bh,
                    "Wrap around",
                    BarBtn::ToggleWrap,
                    Some(ui.wrap_around),
                );
                bx += s(98);

                if !ui.find_query.is_empty() {
                    let cnt = doc.count_matches(&ui.find_query, ui.match_case);
                    let info = if cnt == 0 {
                        "No matches".to_string()
                    } else if cnt == 1 {
                        "1 match".to_string()
                    } else {
                        format!("{cnt} matches")
                    };
                    surf.draw_text(
                        text,
                        bx,
                        lbl_y1,
                        w - s(38),
                        &info,
                        UI_LOGICAL_PX,
                        scale,
                        FontRole::UiRegular,
                        pal.dim,
                    );
                }
                draw_btn(surf, text, &mut bar_buttons, w - s(32), r1_y, s(24), bh, "×", BarBtn::Close, None);

                if ui.bar_mode == BarMode::Replace {
                    let r2_y = br.y + s(36);
                    let lbl_y2 = r2_y + (bh - (ui_asc + ui_desc)) / 2 + ui_asc;
                    surf.draw_text(
                        text,
                        s(10),
                        lbl_y2,
                        s(86),
                        "Replace:",
                        UI_LOGICAL_PX,
                        scale,
                        FontRole::UiRegular,
                        pal.menu_fg,
                    );
                    let inp2 = Rect::new(s(88), r2_y, s(220), bh);
                    draw_input(surf, text, inp2, &ui.repl_query, ui.focus == InputFocus::BarSecondary, false);
                    bar_secondary_rect = Some(inp2);

                    let rx = inp2.x + inp2.w + s(8);
                    draw_btn(surf, text, &mut bar_buttons, rx, r2_y, s(74), bh, "Replace", BarBtn::ReplaceOne, None);
                    draw_btn(
                        surf,
                        text,
                        &mut bar_buttons,
                        rx + s(80),
                        r2_y,
                        s(84),
                        bh,
                        "Replace All",
                        BarBtn::ReplaceAll,
                        None,
                    );
                }
            }
            BarMode::GoTo => {
                surf.draw_text(
                    text,
                    s(10),
                    lbl_y1,
                    s(106),
                    "Line number:",
                    UI_LOGICAL_PX,
                    scale,
                    FontRole::UiRegular,
                    pal.menu_fg,
                );
                let inp1 = Rect::new(s(108), r1_y, s(120), bh);
                draw_input(surf, text, inp1, &ui.goto_input, ui.focus == InputFocus::BarPrimary, ui.goto_prefilled);
                bar_primary_rect = Some(inp1);
                draw_btn(surf, text, &mut bar_buttons, inp1.x + inp1.w + s(8), r1_y, s(66), bh, "Go To", BarBtn::Confirm, None);
                let hint = format!("1 .. {}", doc.lines.len());
                surf.draw_text(
                    text,
                    inp1.x + inp1.w + s(84),
                    lbl_y1,
                    w - s(38),
                    &hint,
                    UI_LOGICAL_PX,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
                draw_btn(surf, text, &mut bar_buttons, w - s(32), r1_y, s(24), bh, "×", BarBtn::Close, None);
            }
            BarMode::OpenPath | BarMode::SavePath => {
                let is_save = ui.bar_mode == BarMode::SavePath;
                let lbl = if is_save { "Save As:" } else { "Open path:" };
                surf.draw_text(
                    text,
                    s(10),
                    lbl_y1,
                    s(94),
                    lbl,
                    UI_LOGICAL_PX,
                    scale,
                    FontRole::UiRegular,
                    pal.menu_fg,
                );
                let enc_w = if is_save { s(126) } else { 0 };
                let inp_w = (w - s(230) - enc_w).max(s(140));
                let inp1 = Rect::new(s(96), r1_y, inp_w, bh);
                draw_input(surf, text, inp1, &ui.path_input, ui.focus == InputFocus::BarPrimary, false);
                bar_primary_rect = Some(inp1);
                let mut next_x = inp1.x + inp1.w + s(8);
                if is_save {
                    let enc_lbl = format!("{} v", doc.encoding.short_label());
                    draw_btn(
                        surf,
                        text,
                        &mut bar_buttons,
                        next_x,
                        r1_y,
                        s(118),
                        bh,
                        &enc_lbl,
                        BarBtn::Encoding,
                        None,
                    );
                    next_x += s(126);
                }
                let ok_lbl = if is_save { "Save" } else { "Open" };
                draw_btn(surf, text, &mut bar_buttons, next_x, r1_y, s(72), bh, ok_lbl, BarBtn::Confirm, None);
                draw_btn(surf, text, &mut bar_buttons, w - s(32), r1_y, s(24), bh, "×", BarBtn::Close, None);
            }
            BarMode::None => {}
        }
    }

    // 3. Status bar geometry (22 logical px = 44 physical px at 200%)
    let status_h = if st.statusbar { s(22) } else { 0 };
    let status_rect = (status_h > 0).then(|| Rect::new(0, h - status_h, w, status_h));

    // 4. Editor body geometry + scrollbars
    let ed_y = menu_h + bar_h;
    let avail_ed_h = (h - ed_y - status_h).max(row_h);
    let sb_size = s(17);

    // Super User Mode line-number gutter width (0 by default!)
    let gutter_w = if st.super_mode {
        let digits = doc.lines.len().max(10).to_string().len().max(3);
        let sample = "9".repeat(digits);
        let gw = ed_font.measure_width(&sample, ed_lpx, scale);
        gw + s(18)
    } else {
        0
    };
    let base_margin = s(2).max(2);

    // First pass visual rows to determine if vertical/horizontal scrollbars are needed
    let approx_vis = (avail_ed_h / row_h.max(1)).max(1) as usize;
    let need_v_est = doc.lines.len() > approx_vis;
    let est_vp_w = w - if need_v_est { sb_size } else { 0 };
    let wrap_w = (est_vp_w - gutter_w - base_margin * 2).max(64);
    let (visual_rows, max_line_w) = build_visual_rows(ed_font, doc, st, scale, wrap_w);

    let need_v = visual_rows.len() > approx_vis;
    let vp_w_after_v = w - if need_v { sb_size } else { 0 };
    let need_h = !st.wrap && max_line_w > (vp_w_after_v - gutter_w - base_margin * 2);
    let ed_h = (avail_ed_h - if need_h { sb_size } else { 0 }).max(row_h);
    let visible_rows = (ed_h / row_h.max(1)).max(1) as usize;
    // Re-check need_v if horizontal scrollbar reduced ed_h
    let need_v = need_v || visual_rows.len() > visible_rows;
    let ed_w = (w - if need_v { sb_size } else { 0 }).max(40);
    let editor_rect = Rect::new(0, ed_y, ed_w, ed_h);
    let text_x0 = gutter_w + base_margin;

    // Fill editor background
    surf.fill_rect(0, ed_y, w, avail_ed_h, pal.ed_bg);
    if gutter_w > 0 {
        surf.fill_rect(0, ed_y, gutter_w, ed_h, pal.gutter_bg);
        surf.fill_rect(gutter_w - bdr_px, ed_y, bdr_px, ed_h, pal.guide);
    }

    let (sel_a, sel_b) = doc.sel_range();
    let has_sel = sel_a != sel_b;
    let lang = if st.super_mode {
        doc.detected_lang_name()
    } else {
        "Plain Text"
    };
    let show_find_hi = matches!(ui.bar_mode, BarMode::Find | BarMode::Replace) && !ui.find_query.is_empty();

    let total_rows = visual_rows.len();
    let start_row = ui.scroll_row.min(total_rows.saturating_sub(1));
    let end_row = (start_row + visible_rows + 1).min(total_rows);
    let clip_right = ed_w;

    for (vis_i, ridx) in (start_row..end_row).enumerate() {
        let vrow = visual_rows[ridx];
        let ry = ed_y + (vis_i as i32) * row_h;
        if ry >= ed_y + ed_h {
            break;
        }
        let draw_h = row_h.min(ed_y + ed_h - ry);
        let line_str = &doc.lines[vrow.line];
        let is_cur_line = vrow.line == doc.cur.line;

        if st.super_mode && is_cur_line {
            surf.fill_rect(gutter_w, ry, ed_w - gutter_w, draw_h, pal.line_bg);
        }

        // Line number in Super User Mode (only on first visual segment of a logical line)
        if gutter_w > 0 && vrow.col_start == 0 {
            let num_s = format!("{}", vrow.line + 1);
            let nw = ed_font.measure_width(&num_s, ed_lpx, scale);
            let nx = (gutter_w - s(8) - nw).max(s(2));
            let gcol = if is_cur_line { pal.gutter_cur } else { pal.gutter_fg };
            ed_font.draw_line(
                surf,
                nx,
                ry + ed_asc,
                0,
                gutter_w - s(4),
                &num_s,
                ed_lpx,
                scale,
                gcol,
            );
        }

        let xs = line_char_xs(ed_font, line_str, ed_lpx, scale);
        let base_col_x = xs[vrow.col_start];
        let x_origin = text_x0 - ui.scroll_x;

        // Indent guides in Super User Mode
        if st.super_mode && vrow.col_start == 0 {
            let leading_spaces = line_str.chars().take_while(|&c| c == ' ').count();
            if leading_spaces >= 4 {
                let step = 4usize;
                let mut col = step;
                while col <= leading_spaces {
                    let gx = x_origin + xs[col];
                    if gx >= gutter_w && gx < clip_right {
                        surf.fill_rect(gx, ry, 1, draw_h, pal.guide);
                    }
                    col += step;
                }
            }
        }

        // Find match soft highlights (behind selection)
        if show_find_hi {
            for (m0, m1) in doc.find_matches_in_line(vrow.line, &ui.find_query, ui.match_case) {
                let c0 = m0.max(vrow.col_start);
                let c1 = m1.min(vrow.col_end);
                if c0 < c1 {
                    let hx0 = (x_origin + (xs[c0] - base_col_x)).max(gutter_w);
                    let hx1 = (x_origin + (xs[c1] - base_col_x)).min(clip_right);
                    if hx1 > hx0 {
                        surf.fill_rect(hx0, ry, hx1 - hx0, draw_h, pal.find_match_bg);
                    }
                }
            }
        }

        // Compute selection column span on this visual row
        let sel_cols: Option<(usize, usize)> = if has_sel && vrow.line >= sel_a.line && vrow.line <= sel_b.line {
            let sc0 = if vrow.line == sel_a.line {
                sel_a.col.max(vrow.col_start)
            } else {
                vrow.col_start
            };
            let sc1 = if vrow.line == sel_b.line {
                sel_b.col.min(vrow.col_end)
            } else {
                vrow.col_end
            };
            if sc0 < sc1 || (vrow.line < sel_b.line && sc0 == vrow.col_end) {
                Some((sc0, sc1))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((sc0, sc1)) = sel_cols {
            let sx0 = (x_origin + (xs[sc0] - base_col_x)).max(gutter_w);
            let mut sx1 = (x_origin + (xs[sc1] - base_col_x)).min(clip_right);
            // Trailing newline selection bar (classic Notepad shows a small block after EOL)
            if vrow.line < sel_b.line && sc1 == vrow.col_end {
                sx1 = (sx1 + s(6)).min(clip_right);
            }
            if sx1 > sx0 {
                surf.fill_rect(sx0, ry, sx1 - sx0, draw_h, pal.sel_bg);
            }
        }

        // Draw text (with syntax coloring in Super User Mode, and white text over selection)
        let row_b0 = char_to_byte(line_str, vrow.col_start);
        let row_b1 = char_to_byte(line_str, vrow.col_end);
        let row_slice = &line_str[row_b0..row_b1];

        if !row_slice.is_empty() {
            if st.super_mode && lang != "Plain Text" {
                let toks = tokenize_line(line_str, lang);
                let mut cur_c = vrow.col_start;
                for (t0, t1, kind) in toks {
                    let s0 = t0.max(vrow.col_start);
                    let s1 = t1.min(vrow.col_end);
                    if s0 >= s1 {
                        continue;
                    }
                    if s0 > cur_c {
                        let b0 = char_to_byte(line_str, cur_c);
                        let b1 = char_to_byte(line_str, s0);
                        draw_text_run_with_tabs(
                            surf, ed_font, x_origin, ry + ed_asc, gutter_w, clip_right,
                            &line_str[b0..b1], &xs, cur_c, base_col_x, ed_lpx, scale, pal.ed_fg,
                        );
                    }
                    let b0 = char_to_byte(line_str, s0);
                    let b1 = char_to_byte(line_str, s1);
                    let tcol = pal.token_color(kind, dark);
                    draw_text_run_with_tabs(
                        surf, ed_font, x_origin, ry + ed_asc, gutter_w, clip_right,
                        &line_str[b0..b1], &xs, s0, base_col_x, ed_lpx, scale, tcol,
                    );
                    cur_c = s1;
                }
                if cur_c < vrow.col_end {
                    let b0 = char_to_byte(line_str, cur_c);
                    let b1 = char_to_byte(line_str, vrow.col_end);
                    draw_text_run_with_tabs(
                        surf, ed_font, x_origin, ry + ed_asc, gutter_w, clip_right,
                        &line_str[b0..b1], &xs, cur_c, base_col_x, ed_lpx, scale, pal.ed_fg,
                    );
                }
            } else {
                draw_text_run_with_tabs(
                    surf, ed_font, x_origin, ry + ed_asc, gutter_w, clip_right,
                    row_slice, &xs, vrow.col_start, base_col_x, ed_lpx, scale, pal.ed_fg,
                );
            }

            // Overdraw selected text cleanly in white (`pal.sel_fg`)
            if let Some((sc0, sc1)) = sel_cols {
                if sc0 < sc1 {
                    let b0 = char_to_byte(line_str, sc0);
                    let b1 = char_to_byte(line_str, sc1);
                    draw_text_run_with_tabs(
                        surf, ed_font, x_origin, ry + ed_asc, gutter_w, clip_right,
                        &line_str[b0..b1], &xs, sc0, base_col_x, ed_lpx, scale, pal.sel_fg,
                    );
                }
            }
        }

        // Draw blinking I-beam caret when editor has focus
        if ui.focus == InputFocus::Editor && ui.caret_visible && vrow.line == doc.cur.line {
            let is_last_of_line = visual_rows.get(ridx + 1).is_none_or(|n| n.line != vrow.line);
            if doc.cur.col >= vrow.col_start
                && (doc.cur.col < vrow.col_end || (is_last_of_line && doc.cur.col <= vrow.col_end))
            {
                let cx = x_origin + (xs[doc.cur.col] - base_col_x);
                let caret_w = s(1).max(1);
                if cx >= gutter_w && cx < clip_right {
                    surf.fill_rect(cx, ry, caret_w, draw_h, pal.caret);
                }
            }
        }
    }

    // 5. Scrollbars (17 logical px)
    let mut vscroll_track = None;
    let mut vscroll_thumb = None;
    if need_v {
        let track = Rect::new(ed_w, ed_y, sb_size, ed_h);
        surf.fill_rect(track.x, track.y, track.w, track.h, pal.sb_track);
        let max_scroll = total_rows.saturating_sub(visible_rows).max(1);
        let thumb_h = clamp_len(
            ((visible_rows as f32 / total_rows.max(1) as f32) * track.h as f32).round() as i32,
            s(24),
            track.h,
        );
        let avail_t = (track.h - thumb_h).max(0);
        let ty = track.y + ((ui.scroll_row.min(max_scroll) as f32 / max_scroll as f32) * avail_t as f32).round() as i32;
        let thumb = Rect::new(track.x + s(2), ty, (sb_size - s(4)).max(4), thumb_h);
        let tcol = if ui.hover == HoverTarget::VScrollThumb {
            pal.sb_hover
        } else {
            pal.sb_thumb
        };
        surf.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, tcol);
        vscroll_track = Some(track);
        vscroll_thumb = Some(thumb);
    }

    let mut hscroll_track = None;
    let mut hscroll_thumb = None;
    if need_h {
        let track = Rect::new(0, ed_y + ed_h, ed_w, sb_size);
        surf.fill_rect(track.x, track.y, track.w, track.h, pal.sb_track);
        let view_w = (ed_w - gutter_w - base_margin * 2).max(1);
        let content_w = max_line_w.max(view_w + 1);
        let max_scroll = (content_w - view_w).max(1);
        let thumb_w = clamp_len(
            ((view_w as f32 / content_w as f32) * track.w as f32).round() as i32,
            s(24),
            track.w,
        );
        let avail_t = (track.w - thumb_w).max(0);
        let tx = track.x + ((ui.scroll_x.min(max_scroll) as f32 / max_scroll as f32) * avail_t as f32).round() as i32;
        let thumb = Rect::new(tx, track.y + s(2), thumb_w, (sb_size - s(4)).max(4));
        let tcol = if ui.hover == HoverTarget::HScrollThumb {
            pal.sb_hover
        } else {
            pal.sb_thumb
        };
        surf.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, tcol);
        hscroll_track = Some(track);
        hscroll_thumb = Some(thumb);
        if need_v {
            surf.fill_rect(ed_w, ed_y + ed_h, sb_size, sb_size, pal.sb_track);
        }
    }

    // 6. Status Bar (exact match to npui.py::StatusBar)
    let mut status_cells = Vec::new();
    if let Some(sr) = status_rect {
        surf.fill_rect(sr.x, sr.y, sr.w, sr.h, pal.status_bg);
        surf.fill_rect(sr.x, sr.y, sr.w, bdr_px, pal.status_line);

        let pos_txt = format!("Ln {}, Col {}", doc.cur.line + 1, doc.cur.col + 1);
        let zoom_txt = format!("{}%", st.zoom);
        let eol_txt = if doc.mixed_eol {
            format!("{} mixed", doc.default_eol.display_name())
        } else {
            doc.default_eol.display_name().to_string()
        };
        let enc_txt = doc.encoding.short_label().to_string();
        let lang_txt = if st.super_mode {
            doc.detected_lang_name().to_string()
        } else {
            String::new()
        };

        let mut cell_specs: Vec<(&'static str, String, i32)> = vec![
            (
                "enc",
                enc_txt.clone(),
                s(120).max(text.measure_width(&enc_txt, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(24)),
            ),
            (
                "eol",
                eol_txt.clone(),
                s(120).max(text.measure_width(&eol_txt, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(24)),
            ),
            ("zoom", zoom_txt.clone(), s(50)),
            (
                "pos",
                pos_txt.clone(),
                s(150).max(text.measure_width(&pos_txt, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(24)),
            ),
        ];
        if !lang_txt.is_empty() {
            let lw = s(110).max(text.measure_width(&lang_txt, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(24));
            cell_specs.push(("lang", lang_txt, lw));
        }

        let mut cx = w - s(16);
        let st_ty = sr.y + (sr.h - (ui_asc + ui_desc)) / 2 + ui_asc;
        for (key, txt, cw) in cell_specs {
            cx -= cw;
            let cr = Rect::new(cx, sr.y, cw, sr.h);
            surf.fill_rect(cr.x, sr.y + s(3), bdr_px, sr.h - s(6), pal.status_line);
            surf.draw_text(
                text,
                cr.x + s(7),
                st_ty,
                cr.x + cr.w - s(2),
                &txt,
                UI_LOGICAL_PX,
                scale,
                FontRole::UiRegular,
                pal.status_fg,
            );
            status_cells.push((cr, key));
        }

        if let Some(ref notice) = ui.status_notice {
            let max_x = cx - s(12);
            if max_x > s(24) {
                surf.draw_text(
                    text,
                    s(10),
                    st_ty,
                    max_x,
                    notice,
                    UI_LOGICAL_PX,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
            }
        }
    }

    FrameLayout {
        menu_rects,
        menu_bar_rect,
        bar_primary_rect,
        bar_secondary_rect,
        bar_buttons,
        editor_rect,
        text_x0,
        gutter_w,
        row_h,
        visible_rows,
        total_rows,
        max_line_w,
        vscroll_track,
        vscroll_thumb,
        hscroll_track,
        hscroll_thumb,
        status_cells,
        visual_rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(line: usize, col_start: usize, col_end: usize) -> VisualRow {
        VisualRow { line, col_start, col_end }
    }

    /// Scrollbar thumbs used `.clamp(s(24), track.h)`, which panics once the track is shorter
    /// than the minimum thumb (tiny window, Find bar open, 10 % zoom).
    #[test]
    fn render_frame_never_panics_on_tiny_windows() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let Some(mut ed_font) = EditorFont::new(None, "Regular", text.mode()) else {
            return;
        };
        let long = "слово ".repeat(400);
        let content = (0..300).map(|i| format!("{i} {long}")).collect::<Vec<_>>().join("\n");
        let doc = Document::from_str(&content, None);
        let empty = Document::from_str("", None);
        let mut ui = UiState::default();
        ui.scroll_row = 10_000;
        ui.scroll_x = 1_000_000;
        for (w, h) in [(1, 1), (40, 30), (320, 240), (320, 60), (90, 2160)] {
            for wrap in [false, true] {
                for zoom in [10, 100, 500] {
                    let st = NotepadSettings { wrap, zoom, super_mode: true, ..Default::default() };
                    for scale in [1.0, 2.0] {
                        for d in [&doc, &empty] {
                            let mut surf = ShmSurface::new_offscreen(w, h);
                            let l = render_frame(&mut surf, &mut text, &mut ed_font, d, &st, &ui, scale, true, (0, 120, 215));
                            for t in [l.vscroll_thumb, l.hscroll_thumb].into_iter().flatten() {
                                assert!(t.w >= 0 && t.h >= 0, "{w}x{h}: {t:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn caret_scroll_x_never_goes_negative_after_end_then_home() {
        // End on a long line scrolled far right, then Home (caret x = 0):
        // the old `saturating_sub` left scroll_x at -32 and a gap before column 1.
        assert_eq!(caret_scroll_x(0, 6104, 1960, 2.0), 0);
        assert_eq!(caret_scroll_x(10, 6104, 1960, 2.0), 0);
        assert_eq!(caret_scroll_x(5000, 6104, 1960, 2.0), 5000 - 32);
        // Caret already visible: no change; stale negative input is repaired.
        assert_eq!(caret_scroll_x(500, 100, 1960, 2.0), 100);
        assert_eq!(caret_scroll_x(10, -32, 1960, 2.0), 0);
        // Caret past the right edge scrolls just enough.
        assert_eq!(caret_scroll_x(3000, 0, 1960, 2.0), 3000 - 1960 + 48);
    }

    #[test]
    fn goto_field_accepts_digits_only_other_fields_take_everything() {
        assert_eq!(bar_input_filter(BarMode::GoTo, "a4x2-"), "42");
        assert_eq!(bar_input_filter(BarMode::GoTo, "Ї"), "");
        assert_eq!(bar_input_filter(BarMode::Find, "a4 Ї-"), "a4 Ї-");
        assert_eq!(bar_input_filter(BarMode::Replace, "x y"), "x y");
        assert_eq!(bar_input_filter(BarMode::SavePath, "/tmp/a b.txt"), "/tmp/a b.txt");
    }

    #[test]
    fn row_caret_end_stays_on_its_own_wrapped_row() {
        // One logical line wrapped into three rows + a short second line.
        let rows = [row(0, 0, 5), row(0, 5, 84), row(0, 84, 110), row(1, 0, 4)];
        assert_eq!(row_caret_end(&rows, 0), 4);
        assert_eq!(row_caret_end(&rows, 1), 83);
        assert_eq!(row_caret_end(&rows, 2), 110); // last row of its line
        assert_eq!(row_caret_end(&rows, 3), 4);
        assert_eq!(row_caret_end(&rows, 9), 0);
        // The column End / Up / Down put the caret at maps back to the same
        // row, so End is idempotent and Up can always leave a row.
        for idx in 0..rows.len() {
            let p = Pos::new(rows[idx].line, row_caret_end(&rows, idx));
            assert_eq!(visual_row_of(&rows, p), idx, "row {idx}");
        }
        // A one-column wrapped row keeps its only column.
        let narrow = [row(0, 0, 1), row(0, 1, 2)];
        assert_eq!(row_caret_end(&narrow, 0), 0);
        assert_eq!(visual_row_of(&narrow, Pos::new(0, 0)), 0);
    }
}
