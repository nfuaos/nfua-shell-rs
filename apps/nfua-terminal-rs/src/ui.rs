//! NFUA Terminal UI renderer — **C6 — Titanium Neon** (Code C Shapes + Titanium Neon
//! High-Contrast Palette via `nfua_common_rs::modern_ui::ModernTokens`) for the top tab bar,
//! pill controls, helper bar, floating scrollback search card, and cheat sheet overlay, while
//! preserving exact terminal PTY/VTE grid colors, 200% HiDPI `PT_TO_PX`, split panes, scrollbar,
//! selection highlight, and R26 ghost text.

use std::time::Instant;

use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, fill_rounded_rect_alpha, mix_rgb, stroke_rounded_rect,
    ModernTokens,
};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;

use crate::pty::PtyPane;
use crate::suggest::{LocalSuggester, PasteCheck, SuggestionPopup};
use crate::vt::{
    SearchMatch, ATTR_BOLD, ATTR_DIM, ATTR_INVERSE, ATTR_STRIKE, ATTR_UNDERLINE, DARK_TERM_BG,
    LIGHT_TERM_BG, WIDE_SPACER,
};

pub const PT_TO_PX: f32 = 96.0 / 72.0;
pub const UI_FONT_PX: f32 = 9.0 * PT_TO_PX; // 12.0 logical px -> 24px @ 200% (uniform 2px stems)
pub const UI_SMALL_PX: f32 = 8.25 * PT_TO_PX; // 11.0 logical px -> 22px @ 200%

pub const TAB_BAR_H: i32 = 40;
pub const HELPER_BAR_H: i32 = 34;
pub const SEARCH_BAR_H: i32 = 44;
pub const SCROLLBAR_W: i32 = 12;
pub const PANE_TOP_ACCENT_H: i32 = 2;
/// Logical left / right padding of the grid viewport, so column 0 never touches the window border.
pub const PANE_PAD_X: i32 = 6;
pub const PANE_PAD_Y: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
    Block,
    IBeam,
    Underline,
}

impl CursorShape {
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "ibeam" | "beam" => Self::IBeam,
            "underline" => Self::Underline,
            _ => Self::Block,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::IBeam => "ibeam",
            Self::Underline => "underline",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct UiPalette {
    pub dark: bool,
    pub tok: ModernTokens,
    pub accent_hover: (u8, u8, u8),
    pub accent_text_bg: (u8, u8, u8),
    pub field: (u8, u8, u8),
    pub term_bg: (u8, u8, u8),
    pub ghost: (u8, u8, u8),
    pub sb_track: (u8, u8, u8),
    pub sb_thumb: (u8, u8, u8),
    pub sb_thumb_hover: (u8, u8, u8),
    pub search_hit_bg: (u8, u8, u8),
    pub search_cur_bg: (u8, u8, u8),
}

impl UiPalette {
    pub fn build(dark: bool, accent_hex: &str) -> Self {
        let tok = ModernTokens::from_mode_accent(!dark, accent_hex);
        let accent_hover = mix_rgb(tok.accent, if dark { (255, 255, 255) } else { (0, 0, 0) }, 0.14);
        if dark {
            Self {
                dark: true,
                tok,
                accent_hover,
                accent_text_bg: tok.accent,
                field: tok.canvas,
                term_bg: DARK_TERM_BG,
                ghost: (108, 118, 134),
                sb_track: tok.sidebar,
                sb_thumb: tok.border_strong,
                sb_thumb_hover: tok.muted,
                search_hit_bg: (0x5c, 0x4b, 0x12),
                search_cur_bg: (0xb8, 0x7c, 0x00),
            }
        } else {
            Self {
                dark: false,
                tok,
                accent_hover,
                accent_text_bg: mix_rgb(tok.accent, (0, 0, 0), 0.10),
                field: tok.card,
                term_bg: LIGHT_TERM_BG,
                ghost: (144, 150, 160),
                sb_track: tok.sidebar,
                sb_thumb: tok.border_strong,
                sb_thumb_hover: tok.muted,
                search_hit_bg: (0xff, 0xec, 0x99),
                search_cur_bg: (0xff, 0xb3, 0x00),
            }
        }
    }
}

pub fn blend(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    mix_rgb(a, b, t)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitRect {
    pub id: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl HitRect {
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// Binary split-pane layout tree inside a single tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitDir {
    Horizontal, // side-by-side (left | right)
    Vertical,   // stacked (top / bottom)
}

/// Pane id paired with its `(x, y, w, h)` pixel rectangle.
pub type PaneRect = (u64, (i32, i32, i32, i32));

pub enum SplitNode {
    Leaf(u64), // pane id
    Branch {
        dir: SplitDir,
        ratio: f32,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

impl SplitNode {
    pub fn split_leaf(&mut self, target_id: u64, new_id: u64, dir: SplitDir) -> bool {
        match self {
            SplitNode::Leaf(id) if *id == target_id => {
                let existing = *id;
                *self = SplitNode::Branch {
                    dir,
                    ratio: 0.5,
                    first: Box::new(SplitNode::Leaf(existing)),
                    second: Box::new(SplitNode::Leaf(new_id)),
                };
                true
            }
            SplitNode::Leaf(_) => false,
            SplitNode::Branch { first, second, .. } => {
                first.split_leaf(target_id, new_id, dir)
                    || second.split_leaf(target_id, new_id, dir)
            }
        }
    }

    pub fn remove_leaf(&mut self, target_id: u64) -> Option<bool> {
        // Returns Some(true) if THIS node itself became empty (was the target leaf).
        match self {
            SplitNode::Leaf(id) => {
                if *id == target_id {
                    Some(true)
                } else {
                    None
                }
            }
            SplitNode::Branch { first, second, .. } => {
                if let Some(true) = first.remove_leaf(target_id) {
                    let replacement = std::mem::replace(second.as_mut(), SplitNode::Leaf(0));
                    *self = replacement;
                    return Some(false);
                }
                if let Some(true) = second.remove_leaf(target_id) {
                    let replacement = std::mem::replace(first.as_mut(), SplitNode::Leaf(0));
                    *self = replacement;
                    return Some(false);
                }
                None
            }
        }
    }

    pub fn collect_ids(&self, out: &mut Vec<u64>) {
        match self {
            SplitNode::Leaf(id) => out.push(*id),
            SplitNode::Branch { first, second, .. } => {
                first.collect_ids(out);
                second.collect_ids(out);
            }
        }
    }

    /// Pane id and pixel rectangle `(x, y, w, h)`.
    pub fn compute_rects(
        &self,
        rect: (i32, i32, i32, i32),
        div_px: i32,
        out: &mut Vec<PaneRect>,
        dividers: &mut Vec<(i32, i32, i32, i32)>,
    ) {
        let (x, y, w, h) = rect;
        match self {
            SplitNode::Leaf(id) => out.push((*id, rect)),
            SplitNode::Branch {
                dir,
                ratio,
                first,
                second,
            } => match dir {
                SplitDir::Horizontal => {
                    let w1 = (((w - div_px) as f32) * *ratio).round() as i32;
                    let w1 = w1.clamp(40, (w - div_px - 40).max(40));
                    let w2 = (w - div_px - w1).max(40);
                    dividers.push((x + w1, y, div_px, h));
                    first.compute_rects((x, y, w1, h), div_px, out, dividers);
                    second.compute_rects((x + w1 + div_px, y, w2, h), div_px, out, dividers);
                }
                SplitDir::Vertical => {
                    let h1 = (((h - div_px) as f32) * *ratio).round() as i32;
                    let h1 = h1.clamp(40, (h - div_px - 40).max(40));
                    let h2 = (h - div_px - h1).max(40);
                    dividers.push((x, y + h1, w, div_px));
                    first.compute_rects((x, y, w, h1), div_px, out, dividers);
                    second.compute_rects((x, y + h1 + div_px, w, h2), div_px, out, dividers);
                }
            },
        }
    }
}

pub struct Tab {
    pub root: SplitNode,
    pub panes: Vec<PtyPane>,
    pub active_pane_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavDir {
    Left,
    Right,
    Up,
    Down,
}

impl Tab {
    pub fn new(pane: PtyPane) -> Self {
        let id = pane.id;
        Self {
            root: SplitNode::Leaf(id),
            panes: vec![pane],
            active_pane_id: id,
        }
    }

    pub fn active_pane(&self) -> &PtyPane {
        self.panes
            .iter()
            .find(|p| p.id == self.active_pane_id)
            .unwrap_or(&self.panes[0])
    }

    pub fn active_pane_mut(&mut self) -> &mut PtyPane {
        let aid = self.active_pane_id;
        if let Some(pos) = self.panes.iter().position(|p| p.id == aid) {
            &mut self.panes[pos]
        } else {
            &mut self.panes[0]
        }
    }

    pub fn pane_by_id(&self, id: u64) -> Option<&PtyPane> {
        self.panes.iter().find(|p| p.id == id)
    }

    pub fn pane_by_id_mut(&mut self, id: u64) -> Option<&mut PtyPane> {
        self.panes.iter_mut().find(|p| p.id == id)
    }

    pub fn title(&self) -> String {
        self.active_pane().title_text()
    }

    pub fn cycle_pane(&mut self) {
        if self.panes.len() <= 1 {
            return;
        }
        let mut order = Vec::new();
        self.root.collect_ids(&mut order);
        if let Some(pos) = order.iter().position(|&id| id == self.active_pane_id) {
            self.active_pane_id = order[(pos + 1) % order.len()];
        }
    }

    /// Move focus spatially to the nearest split pane in `dir` based on `pane.rect` geometry.
    pub fn focus_pane_direction(&mut self, dir: NavDir) -> bool {
        if self.panes.len() <= 1 {
            return false;
        }
        let cur = self.active_pane().rect;
        let (cx, cy, cw, ch) = cur;
        let ccx = cx + cw / 2;
        let ccy = cy + ch / 2;

        let mut best: Option<(i64, u64)> = None;
        for p in &self.panes {
            if p.id == self.active_pane_id {
                continue;
            }
            let (px, py, pw, ph) = p.rect;
            let pcx = px + pw / 2;
            let pcy = py + ph / 2;

            let (primary, ortho, overlaps) = match dir {
                NavDir::Left => {
                    if pcx >= ccx {
                        continue;
                    }
                    let ov = (py < cy + ch) && (py + ph > cy);
                    ((ccx - pcx) as i64, (ccy - pcy).abs() as i64, ov)
                }
                NavDir::Right => {
                    if pcx <= ccx {
                        continue;
                    }
                    let ov = (py < cy + ch) && (py + ph > cy);
                    ((pcx - ccx) as i64, (ccy - pcy).abs() as i64, ov)
                }
                NavDir::Up => {
                    if pcy >= ccy {
                        continue;
                    }
                    let ov = (px < cx + cw) && (px + pw > cx);
                    ((ccy - pcy) as i64, (ccx - pcx).abs() as i64, ov)
                }
                NavDir::Down => {
                    if pcy <= ccy {
                        continue;
                    }
                    let ov = (px < cx + cw) && (px + pw > cx);
                    ((pcy - ccy) as i64, (ccx - pcx).abs() as i64, ov)
                }
            };
            // Strongly prefer panes that share an edge / overlap along the orthogonal axis
            let score = (if overlaps { 0 } else { 1_000_000 }) + primary * 4 + ortho;
            if best.is_none_or(|(bs, _)| score < bs) {
                best = Some((score, p.id));
            }
        }
        if let Some((_, target)) = best {
            self.active_pane_id = target;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseTarget {
    Tab(usize),
    Window,
}

#[derive(Debug, Clone, Default)]
pub enum TermModal {
    #[default]
    None,
    SafePaste(PasteCheck),
    ConfirmClose {
        target: CloseTarget,
        proc_name: String,
    },
    Preferences,
    About,
}

#[derive(Debug, Clone, Copy)]
pub struct PrefsView {
    pub font_size: f32,
    pub scrollback_lines: usize,
    pub cursor_shape: &'static str,
    pub easy_mode: bool,
    pub audible_bell: bool,
    pub safe_paste_warn: bool,
    pub confirm_close_running: bool,
    pub suggestions: bool,
}

impl Default for PrefsView {
    fn default() -> Self {
        Self {
            font_size: 11.0,
            scrollback_lines: 10000,
            cursor_shape: "block",
            easy_mode: true,
            audible_bell: false,
            safe_paste_warn: true,
            confirm_close_running: true,
            suggestions: true,
        }
    }
}

pub struct RenderState<'a> {
    pub tabs: &'a [Tab],
    pub active_tab: usize,
    pub pal: &'a UiPalette,
    pub suggester: &'a LocalSuggester,
    pub easy_mode: bool,
    pub helper_bar: bool,
    pub suggestions_enabled: bool,
    pub search_open: bool,
    pub search_query: &'a str,
    pub search_case: bool,
    pub search_matches: &'a [SearchMatch],
    pub search_idx: usize,
    pub cheatsheet_open: bool,
    pub modal: &'a TermModal,
    pub prefs: PrefsView,
    pub suggestion_popup: Option<&'a SuggestionPopup>,
    pub cursor_shape: CursorShape,
    pub cursor_blink_on: bool,
    pub hovered_id: Option<&'a str>,
    /// Active `Ctrl+hover` URL highlight: `(pane_id, vis_row, start_col, end_col_excl)`.
    pub hovered_url: Option<(u64, usize, usize, usize)>,
    pub mono_px: f32,
    pub cell_w: i32,
    pub cell_h: i32,
    pub ascent: i32,
    pub scale: f32,
    pub demo_ghost_mode: bool,
}

pub fn top_chrome_height_px(easy_mode: bool, helper_bar: bool, _search_open: bool, scale: f32) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let mut y = s(TAB_BAR_H) + s(1).max(1);
    if easy_mode && helper_bar {
        y += s(HELPER_BAR_H);
    }
    y
}

pub fn pane_grid_origin(pane_rect: (i32, i32, i32, i32), scale: f32) -> (i32, i32, i32, i32) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let (px, py, pw, ph) = pane_rect;
    let sb_w = s(SCROLLBAR_W);
    let top_bar = s(PANE_TOP_ACCENT_H).max(2);
    let gx = px + s(PANE_PAD_X);
    let gy = py + top_bar + s(PANE_PAD_Y);
    let gw = (pw - sb_w - s(PANE_PAD_X) * 2).max(16);
    let gh = (ph - top_bar - s(PANE_PAD_Y) * 2).max(16);
    (gx, gy, gw, gh)
}

pub fn calc_pane_cols_rows(
    pane_rect: (i32, i32, i32, i32),
    cell_w: i32,
    cell_h: i32,
    scale: f32,
) -> (usize, usize) {
    let (_, _, gw, gh) = pane_grid_origin(pane_rect, scale);
    let cols = (gw / cell_w.max(1)).max(10) as usize;
    let rows = (gh / cell_h.max(1)).max(4) as usize;
    (cols, rows)
}

/// Layout all panes of `tab` into `content_rect` and resize PTYs when cell dims change.
pub fn layout_tab_panes(
    tab: &mut Tab,
    content_rect: (i32, i32, i32, i32),
    cell_w: i32,
    cell_h: i32,
    scale: f32,
) {
    let div_px = ((2.0 * scale).round() as i32).max(2);
    let mut rects = Vec::new();
    let mut dividers = Vec::new();
    tab.root
        .compute_rects(content_rect, div_px, &mut rects, &mut dividers);
    for (id, r) in rects {
        if let Some(p) = tab.pane_by_id_mut(id) {
            p.rect = r;
            let (cols, rows) = calc_pane_cols_rows(r, cell_w, cell_h, scale);
            p.resize(cols, rows);
        }
    }
}

pub fn render_terminal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &RenderState<'_>,
) -> (Vec<HitRect>, f64) {
    let t0 = Instant::now();
    let scale = st.scale;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let pal = st.pal;
    let tok = &pal.tok;
    let mut hits: Vec<HitRect> = Vec::with_capacity(32);

    surf.clear(pal.term_bg);

    // ------------------------------------------------------------------
    // 1. Modern Top Tab Bar (C6 — Titanium Neon: Tabs + Pill Controls)
    // ------------------------------------------------------------------
    let tb_h = s(TAB_BAR_H);
    let line_h = s(1).max(1);
    let bw = s(1).max(1);
    surf.fill_rect(0, 0, pw, tb_h, tok.sidebar);
    surf.fill_rect(0, tb_h, pw, line_h, tok.border);

    let (ui_asc, _, ui_lh) = text.line_metrics(UI_FONT_PX, scale, FontRole::UiRegular);
    let btn_h = s(26);
    let btn_y = (tb_h - btn_h) / 2;
    let gap = s(5);
    let sq_w = s(28);
    let drop_w = s(24);

    // Measure right-side pill action cluster from right to left so tabs never collide
    let mode_lbl = if st.easy_mode {
        i18n::tr("Mode: Easy")
    } else {
        i18n::tr("Mode: Standard")
    };
    let mode_role = if st.easy_mode {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let mode_w = text.measure_width(mode_lbl, UI_FONT_PX, scale, mode_role) + s(20);
    let theme_lbl = if pal.dark {
        i18n::tr("White")
    } else {
        i18n::tr("Dark")
    };
    let theme_w =
        s(24) + text.measure_width(theme_lbl, UI_FONT_PX, scale, FontRole::UiRegular) + s(12);
    let find_lbl = i18n::tr("Find");
    let find_w = s(22) + text.measure_width(find_lbl, UI_FONT_PX, scale, FontRole::UiRegular) + s(10);

    let cheat_x = pw - s(8) - sq_w;
    let theme_x = cheat_x - gap - theme_w;
    let mode_x = theme_x - gap - mode_w;
    let find_x = mode_x - gap - find_w;
    let split_v_x = find_x - gap - sq_w;
    let split_h_x = split_v_x - gap - sq_w;

    // Reserve room for inline `+` (New Tab) & `▾` (Profiles / Menu) pills right next to the tabs
    let inline_ctrl_w = sq_w + s(4) + drop_w;
    let tabs_right_limit = (split_h_x - s(16) - inline_ctrl_w).max(s(76));

    // Draw tabs on the left
    let tab_y = s(5);
    let tab_h = tb_h - s(10);
    let tab_gap = s(4);
    let n_tabs = st.tabs.len().max(1) as i32;
    let avail_tabs_w = (tabs_right_limit - s(8)).max(s(64));
    let tab_w = ((avail_tabs_w - tab_gap * (n_tabs - 1)) / n_tabs).clamp(s(76), s(196));
    let mut tx = s(8);
    let accent_bar_h = s(2).max(2);

    for (i, t) in st.tabs.iter().enumerate() {
        if tx + s(44) > tabs_right_limit {
            break;
        }
        let tw = tab_w.min(tabs_right_limit - tx);
        let is_act = i == st.active_tab;
        let tab_id = format!("tab:{i}");
        let close_id = format!("close:{i}");
        let is_hov = st.hovered_id == Some(tab_id.as_str());
        let is_close_hov = st.hovered_id == Some(close_id.as_str());
        let r_tab = ModernTokens::radius_px(8, tw, tab_h, scale);

        if is_act {
            // Elevated rounded pill tab (`rx=8`) with crisp border_strong rim + 2px accent bar
            let act_bg = if pal.dark { tok.card2 } else { tok.card };
            fill_rounded_rect(surf, tx, tab_y, tw, tab_h, r_tab, act_bg);
            stroke_rounded_rect(surf, tx, tab_y, tw, tab_h, r_tab, bw, tok.border_strong);
            let bar_inset = r_tab.max(s(8));
            let bar_w = (tw - bar_inset * 2).max(s(12)).min(tw - bw * 2);
            let bar_x = tx + (tw - bar_w) / 2;
            let bar_y = tab_y + tab_h - accent_bar_h - bw;
            fill_rounded_rect(
                surf,
                bar_x,
                bar_y,
                bar_w,
                accent_bar_h,
                accent_bar_h / 2,
                tok.accent,
            );
        } else if is_hov || is_close_hov {
            fill_rounded_rect(surf, tx, tab_y, tw, tab_h, r_tab, tok.hover);
        } else if i + 1 < st.tabs.len() {
            let next_is_act = i + 1 == st.active_tab;
            let next_tab_id = format!("tab:{}", i + 1);
            let next_close_id = format!("close:{}", i + 1);
            let next_hov = st.hovered_id == Some(next_tab_id.as_str())
                || st.hovered_id == Some(next_close_id.as_str());
            if !next_is_act && !next_hov {
                let sep_h = (tab_h - s(12)).max(s(10));
                let sep_y = tab_y + (tab_h - sep_h) / 2;
                let sep_col = mix_rgb(tok.border, tok.sidebar, 0.35);
                surf.fill_rect(tx + tw + tab_gap / 2, sep_y, bw, sep_h, sep_col);
            }
        }

        let close_sz = s(18);
        let close_x = tx + tw - close_sz - s(6);
        let close_y = tab_y + (tab_h - close_sz) / 2;

        // Crisp `>_` shell icon inside tab when room permits
        let text_x = if tw >= s(96) {
            let ic_cx = tx + s(15);
            let ic_cy = tab_y + tab_h / 2;
            let ic_col = if is_act {
                tok.accent
            } else if is_hov || is_close_hov {
                tok.text
            } else {
                tok.muted
            };
            draw_prompt_icon(surf, ic_cx, ic_cy, ic_col, bw, scale);
            tx + s(26)
        } else {
            tx + s(10)
        };

        let raw_title = t.title();
        let role = if is_act {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let max_lbl_w = (close_x - text_x - s(4)).max(s(16));
        let lbl = text.elide_right(&raw_title, max_lbl_w, UI_FONT_PX, scale, role);
        let ty = tab_y + (tab_h - ui_lh) / 2 + ui_asc;
        let title_col = if is_act || is_hov || is_close_hov {
            tok.text
        } else {
            tok.muted
        };
        surf.draw_text(
            text,
            text_x,
            ty,
            close_x - s(2),
            &lbl,
            UI_FONT_PX,
            scale,
            role,
            title_col,
        );

        // Circular hover-highlighted `×` close pill
        if is_close_hov {
            let close_bg = mix_rgb(tok.hover, tok.border_strong, 0.42);
            fill_rounded_rect(surf, close_x, close_y, close_sz, close_sz, close_sz / 2, close_bg);
        }
        let x_col = if is_close_hov {
            tok.text
        } else if is_act || is_hov {
            tok.muted
        } else {
            mix_rgb(tok.muted, tok.sidebar, 0.30)
        };
        draw_close_x(
            surf,
            close_x + close_sz / 2,
            close_y + close_sz / 2,
            s(3).max(3),
            x_col,
            bw,
        );

        hits.push(HitRect {
            id: close_id,
            x: close_x,
            y: close_y,
            w: close_sz,
            h: close_sz,
        });
        hits.push(HitRect {
            id: tab_id,
            x: tx,
            y: tab_y,
            w: (close_x - tx).max(1),
            h: tab_h,
        });
        tx += tw + tab_gap;
    }

    // Inline `+` (New Tab) & `▾` (Profiles / Menu) sleek pill controls right next to the tabs
    let plus_x = (tx + s(2)).min((split_h_x - s(12) - inline_ctrl_w).max(s(8)));
    let drop_x = plus_x + sq_w + s(4);

    let plus_hov = st.hovered_id == Some("new_tab");
    draw_pill_btn(surf, plus_x, btn_y, sq_w, btn_h, false, plus_hov, tok, bw, scale);
    draw_plus_icon(
        surf,
        plus_x + sq_w / 2,
        btn_y + btn_h / 2,
        s(4).max(4),
        tok.text,
        bw,
    );
    hits.push(HitRect { id: "new_tab".into(), x: plus_x, y: btn_y, w: sq_w, h: btn_h });

    let menu_hov = st.hovered_id == Some("menu");
    draw_pill_btn(surf, drop_x, btn_y, drop_w, btn_h, false, menu_hov, tok, bw, scale);
    draw_chevron_down(
        surf,
        drop_x + drop_w / 2,
        btn_y + btn_h / 2,
        s(3).max(3),
        if menu_hov { tok.text } else { tok.muted },
        bw,
    );
    hits.push(HitRect { id: "menu".into(), x: drop_x, y: btn_y, w: drop_w, h: btn_h });

    // Subtle hairline separator before right-side action cluster when space permits
    if split_h_x - s(8) > drop_x + drop_w + s(4) {
        let sep_h = s(16);
        surf.fill_rect(split_h_x - s(8), (tb_h - sep_h) / 2, bw, sep_h, tok.border);
    }

    // Draw right-side sleek pill action cluster
    // 1. Split Horizontal
    let sh_hov = st.hovered_id == Some("split_h");
    draw_pill_btn(surf, split_h_x, btn_y, sq_w, btn_h, false, sh_hov, tok, bw, scale);
    draw_split_h_icon(surf, split_h_x, btn_y, sq_w, btn_h, tok.text, bw, scale);
    hits.push(HitRect { id: "split_h".into(), x: split_h_x, y: btn_y, w: sq_w, h: btn_h });

    // 2. Split Vertical
    let sv_hov = st.hovered_id == Some("split_v");
    draw_pill_btn(surf, split_v_x, btn_y, sq_w, btn_h, false, sv_hov, tok, bw, scale);
    draw_split_v_icon(surf, split_v_x, btn_y, sq_w, btn_h, tok.text, bw, scale);
    hits.push(HitRect { id: "split_v".into(), x: split_v_x, y: btn_y, w: sq_w, h: btn_h });

    // 3. Find pill (with crisp magnifying glass vector icon)
    let find_hov = st.hovered_id == Some("find");
    draw_pill_btn(surf, find_x, btn_y, find_w, btn_h, st.search_open, find_hov, tok, bw, scale);
    draw_search_icon(
        surf,
        find_x + s(13),
        btn_y + btn_h / 2,
        s(4).max(4),
        if st.search_open { tok.accent } else { tok.muted },
        bw,
    );
    surf.draw_text(
        text,
        find_x + s(23),
        btn_y + (btn_h - ui_lh) / 2 + ui_asc,
        find_x + find_w - s(4),
        find_lbl,
        UI_FONT_PX,
        scale,
        if st.search_open { FontRole::UiBold } else { FontRole::UiRegular },
        tok.text,
    );
    hits.push(HitRect { id: "find".into(), x: find_x, y: btn_y, w: find_w, h: btn_h });

    // 4. Mode: Easy / Mode: Standard (1-click pill toggle)
    let mode_hov = st.hovered_id == Some("toggle_mode");
    let mode_fg = if st.easy_mode {
        let r_m = ModernTokens::radius_px(tok.r_pill, mode_w, btn_h, scale);
        let fill = if mode_hov {
            pal.accent_hover
        } else {
            pal.accent_text_bg
        };
        fill_rounded_rect(surf, mode_x, btn_y, mode_w, btn_h, r_m, fill);
        stroke_rounded_rect(surf, mode_x, btn_y, mode_w, btn_h, r_m, bw, tok.accent);
        theme::contrast_ink(fill)
    } else {
        draw_pill_btn(surf, mode_x, btn_y, mode_w, btn_h, false, mode_hov, tok, bw, scale);
        tok.text
    };
    let mlw = text.measure_width(mode_lbl, UI_FONT_PX, scale, mode_role);
    surf.draw_text(
        text,
        mode_x + (mode_w - mlw) / 2,
        btn_y + (btn_h - ui_lh) / 2 + ui_asc,
        mode_x + mode_w - s(4),
        mode_lbl,
        UI_FONT_PX,
        scale,
        mode_role,
        mode_fg,
    );
    hits.push(HitRect { id: "toggle_mode".into(), x: mode_x, y: btn_y, w: mode_w, h: btn_h });

    // 5. 1-Click White / Dark Mode pill toggle
    let th_hov = st.hovered_id == Some("toggle_theme");
    draw_pill_btn(surf, theme_x, btn_y, theme_w, btn_h, false, th_hov, tok, bw, scale);
    let icon_cx = theme_x + s(13);
    let icon_cy = btn_y + btn_h / 2;
    if pal.dark {
        draw_sun_icon(surf, icon_cx, icon_cy, s(4).max(4), (250, 204, 21), bw);
    } else {
        draw_moon_icon(surf, icon_cx, icon_cy, s(4).max(4), (48, 86, 152));
    }
    surf.draw_text(
        text,
        theme_x + s(24),
        btn_y + (btn_h - ui_lh) / 2 + ui_asc,
        theme_x + theme_w - s(4),
        theme_lbl,
        UI_FONT_PX,
        scale,
        FontRole::UiRegular,
        tok.text,
    );
    hits.push(HitRect { id: "toggle_theme".into(), x: theme_x, y: btn_y, w: theme_w, h: btn_h });

    // 6. "?" Cheat Sheet pill
    let ch_hov = st.hovered_id == Some("cheatsheet");
    draw_pill_btn(surf, cheat_x, btn_y, sq_w, btn_h, st.cheatsheet_open, ch_hov, tok, bw, scale);
    let qw = text.measure_width("?", UI_FONT_PX, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        cheat_x + (sq_w - qw) / 2,
        btn_y + (btn_h - ui_lh) / 2 + ui_asc,
        cheat_x + sq_w - s(2),
        "?",
        UI_FONT_PX,
        scale,
        FontRole::UiBold,
        if st.cheatsheet_open { tok.accent } else { tok.text },
    );
    hits.push(HitRect { id: "cheatsheet".into(), x: cheat_x, y: btn_y, w: sq_w, h: btn_h });

    // ------------------------------------------------------------------
    // 2. Optional Beginner Helper Bar (Easy Mode, off by default)
    // ------------------------------------------------------------------
    let mut cur_y = tb_h + line_h;
    if st.easy_mode && st.helper_bar {
        let hh = s(HELPER_BAR_H);
        surf.fill_rect(0, cur_y, pw, hh, tok.card);
        surf.fill_rect(0, cur_y + hh - line_h, pw, line_h, tok.border);
        let h_btns: [(&str, &str); 5] = [
            ("new_tab", i18n::tr("New Tab")),
            ("split_h", i18n::tr("Split")),
            ("find", i18n::tr("Find")),
            ("clear", i18n::tr("Clear")),
            ("cheatsheet", i18n::tr("Cheat Sheet")),
        ];
        let mut hx = s(8);
        let hbh = s(24);
        let hby = cur_y + (hh - hbh) / 2;
        let (sa, _, slh) = text.line_metrics(UI_SMALL_PX, scale, FontRole::UiRegular);
        for (hid, hlbl) in h_btns {
            let hbw = text.measure_width(hlbl, UI_SMALL_PX, scale, FontRole::UiRegular) + s(18);
            let hov = st.hovered_id == Some(hid);
            draw_pill_btn(surf, hx, hby, hbw, hbh, false, hov, tok, bw, scale);
            surf.draw_text(
                text,
                hx + s(9),
                hby + (hbh - slh) / 2 + sa,
                hx + hbw - s(4),
                hlbl,
                UI_SMALL_PX,
                scale,
                FontRole::UiRegular,
                tok.text,
            );
            hits.push(HitRect { id: hid.into(), x: hx, y: hby, w: hbw, h: hbh });
            hx += hbw + s(6);
        }
        let hint = i18n::tr("Easy Mode: Ctrl+C copy/interrupt · Ctrl+V paste · Click prompt to move cursor");
        let hw = text.measure_width(hint, UI_SMALL_PX, scale, FontRole::UiRegular);
        if hx + hw + s(12) < pw {
            surf.draw_text(
                text,
                pw - s(10) - hw,
                cur_y + (hh - slh) / 2 + sa,
                pw - s(6),
                hint,
                UI_SMALL_PX,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );
        }
        cur_y += hh;
    }

    // ------------------------------------------------------------------
    // 3. Active Tab Panes (Split Tree + Grid + Scrollbar + Cursor + Ghost)
    // ------------------------------------------------------------------
    let content_rect = (0, cur_y, pw, (ph - cur_y).max(16));
    let tab = &st.tabs[st.active_tab];
    let div_px = s(2).max(2);
    let mut pane_rects = Vec::new();
    let mut dividers = Vec::new();
    tab.root
        .compute_rects(content_rect, div_px, &mut pane_rects, &mut dividers);

    for (dx, dy, dw, dh) in dividers {
        surf.fill_rect(dx, dy, dw, dh, tok.border);
    }

    let mut run_buf = String::with_capacity(160);
    let mut focused_cursor_xy: Option<(i32, i32)> = None;
    for (pane_id, prect) in pane_rects {
        let Some(pane) = tab.pane_by_id(pane_id) else {
            continue;
        };
        let is_focused = pane.id == tab.active_pane_id;
        if is_focused {
            let (gx0, gy0, _, _) = pane_grid_origin(prect, scale);
            focused_cursor_xy = Some((
                gx0 + (pane.grid.cur_col as i32) * st.cell_w,
                gy0 + (pane.grid.cur_row as i32) * st.cell_h,
            ));
        }
        render_pane(
            surf,
            text,
            pane,
            prect,
            is_focused,
            st,
            &mut run_buf,
            &mut hits,
        );
    }

    // ------------------------------------------------------------------
    // 4. Floating Overlays (SuggestionPopup + Search Card + Cheat Sheet + Modals)
    // ------------------------------------------------------------------
    let mut overlay_hits: Vec<HitRect> = Vec::new();
    if let (Some(popup), Some((cx, cy))) = (st.suggestion_popup, focused_cursor_xy) {
        if popup.open && !popup.items.is_empty() && matches!(st.modal, TermModal::None) {
            render_suggestion_popup(surf, text, pw, ph, cx, cy, st, popup, &mut overlay_hits);
        }
    }
    if st.search_open {
        render_search_overlay(surf, text, pw, cur_y, st, &mut overlay_hits);
    }
    if st.cheatsheet_open {
        let cs_top = if st.search_open {
            cur_y + s(SEARCH_BAR_H + 14)
        } else {
            cur_y
        };
        render_cheatsheet_overlay(surf, text, pw, ph, cs_top, pal, scale, &mut overlay_hits);
    }
    if !matches!(st.modal, TermModal::None) {
        render_term_modal(surf, text, pw, ph, st, &mut overlay_hits);
    }
    if !overlay_hits.is_empty() {
        hits.splice(0..0, overlay_hits);
    }

    let ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
    (hits, ms)
}

#[allow(clippy::too_many_arguments)]
fn render_pane(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pane: &PtyPane,
    prect: (i32, i32, i32, i32),
    is_focused: bool,
    st: &RenderState<'_>,
    run_buf: &mut String,
    hits: &mut Vec<HitRect>,
) {
    let scale = st.scale;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pal = st.pal;
    let (px, py, pw, ph) = prect;
    let top_bar_h = s(PANE_TOP_ACCENT_H).max(2);
    let sb_w = s(SCROLLBAR_W);

    // Clear pane background
    surf.fill_rect(px, py, pw, ph, pane.grid.default_bg);

    // Focused-pane 2px accent top border (exact match with `.nfua-pane-focused`!)
    if is_focused {
        surf.fill_rect(px, py, pw, top_bar_h, pal.tok.accent);
    }

    let (gx0, gy0, gw, _gh) = pane_grid_origin(prect, scale);
    let max_x = gx0 + gw;
    let max_y = py + ph;
    let def_bg = pane.grid.default_bg;
    let sel_norm = pane.normalized_selection();
    let cell_w = st.cell_w;
    let cell_h = st.cell_h;
    let ascent = st.ascent;
    let mono_px = st.mono_px;

    // Fast search-hit lookup for this pane if focused and search open
    let has_search = is_focused && st.search_open && !st.search_matches.is_empty();

    for r in 0..pane.grid.rows {
        let row = pane.grid.visible_row(r);
        let ry = gy0 + (r as i32) * cell_h;
        if ry >= max_y {
            break;
        }
        let abs_r = pane.grid.visible_to_abs_row(r);
        let mut c = 0usize;
        while c < row.len() {
            let cell = row[c];
            let is_sel = sel_norm.is_some_and(|(s0, e0)| (r, c) >= s0 && (r, c) <= e0);
            let search_state = if has_search {
                search_cell_state(st.search_matches, st.search_idx, abs_r, c)
            } else {
                0
            };

            let (mut fg, mut bg) = if (cell.attr & ATTR_INVERSE) != 0 {
                (cell.bg, cell.fg)
            } else {
                (cell.fg, cell.bg)
            };
            if (cell.attr & ATTR_DIM) != 0 {
                fg = blend(fg, bg, 0.35);
            }
            if is_sel {
                bg = pal.tok.accent;
                fg = pal.tok.accent_ink;
            } else if search_state == 2 {
                bg = pal.search_cur_bg;
                fg = theme::contrast_ink(bg);
            } else if search_state == 1 {
                bg = pal.search_hit_bg;
                fg = theme::contrast_ink(bg);
            }

            if bg != def_bg {
                surf.fill_rect(gx0 + (c as i32) * cell_w, ry, cell_w, cell_h, bg);
            }
            let deco_h = s(1).max(1);
            if cell.ch == ' ' || cell.ch == WIDE_SPACER {
                if (cell.attr & ATTR_UNDERLINE) != 0 {
                    surf.fill_rect(
                        gx0 + (c as i32) * cell_w,
                        ry + cell_h - deco_h - 1,
                        cell_w,
                        deco_h,
                        fg,
                    );
                }
                if (cell.attr & ATTR_STRIKE) != 0 {
                    surf.fill_rect(
                        gx0 + (c as i32) * cell_w,
                        ry + cell_h / 2,
                        cell_w,
                        deco_h,
                        fg,
                    );
                }
                c += 1;
                continue;
            }

            // Batch contiguous non-space chars sharing same fg/attr/selection/search
            run_buf.clear();
            let start_c = c;
            let attr = cell.attr;
            while c < row.len() {
                let cc = row[c];
                let sel_c = sel_norm.is_some_and(|(s0, e0)| (r, c) >= s0 && (r, c) <= e0);
                let ss_c = if has_search {
                    search_cell_state(st.search_matches, st.search_idx, abs_r, c)
                } else {
                    0
                };
                let (mut cfg, cbg) = if (cc.attr & ATTR_INVERSE) != 0 {
                    (cc.bg, cc.fg)
                } else {
                    (cc.fg, cc.bg)
                };
                if (cc.attr & ATTR_DIM) != 0 {
                    cfg = blend(cfg, cbg, 0.35);
                }
                let (efg, ebg) = if sel_c {
                    (pal.tok.accent_ink, pal.tok.accent)
                } else if ss_c == 2 {
                    let b = pal.search_cur_bg;
                    (theme::contrast_ink(b), b)
                } else if ss_c == 1 {
                    let b = pal.search_hit_bg;
                    (theme::contrast_ink(b), b)
                } else {
                    (cfg, cbg)
                };
                if efg != fg || cc.attr != attr || sel_c != is_sel || ss_c != search_state {
                    break;
                }
                // Glyphs outside ASCII may come from fallback fonts with other
                // advances: draw each at its own cell so later columns stay aligned.
                if !run_cell_batchable(cc.ch) && c > start_c {
                    break;
                }
                if ebg != def_bg && c > start_c {
                    surf.fill_rect(gx0 + (c as i32) * cell_w, ry, cell_w, cell_h, ebg);
                }
                run_buf.push(cc.ch);
                c += 1;
                if !run_cell_batchable(cc.ch) {
                    break;
                }
            }
            // A double-width character also covers the spacer cell after it.
            let mut span_end = c;
            while span_end < row.len() && row[span_end].ch == WIDE_SPACER {
                span_end += 1;
            }
            let rx = gx0 + (start_c as i32) * cell_w;
            let rw = ((span_end - start_c) as i32) * cell_w;
            surf.draw_text(
                text,
                rx,
                ry + ascent,
                max_x,
                run_buf,
                mono_px,
                scale,
                FontRole::Mono,
                fg,
            );
            if (attr & ATTR_BOLD) != 0 {
                // No bold monospace face is loaded: overstrike one pixel to the right.
                surf.draw_text(
                    text,
                    rx + 1,
                    ry + ascent,
                    max_x,
                    run_buf,
                    mono_px,
                    scale,
                    FontRole::Mono,
                    fg,
                );
            }
            if (attr & ATTR_UNDERLINE) != 0 {
                surf.fill_rect(rx, ry + cell_h - deco_h - 1, rw, deco_h, fg);
            }
            if (attr & ATTR_STRIKE) != 0 {
                surf.fill_rect(rx, ry + cell_h / 2, rw, deco_h, fg);
            }
        }

        // Ctrl+Hover URL / OSC 8 hyperlink highlight underline
        if let Some((hp, hr, hsc, hec)) = st.hovered_url {
            if hp == pane.id && hr == r && hsc < hec {
                let ux = gx0 + (hsc as i32) * cell_w;
                let uw = ((hec - hsc) as i32) * cell_w;
                let uh = s(1).max(2);
                surf.fill_rect(ux, ry + cell_h - uh, uw, uh, pal.tok.accent);
            }
        }
    }

    // Cursor + R26 Inline Ghost-Text Autocomplete!
    if pane.grid.scroll_offset == 0 && pane.grid.cursor_visible {
        let cx = gx0 + (pane.grid.cur_col as i32) * cell_w;
        let cy = gy0 + (pane.grid.cur_row as i32) * cell_h;
        if cy + cell_h <= max_y {
            if is_focused && st.cursor_blink_on && !st.search_open {
                match st.cursor_shape {
                    CursorShape::Block => {
                        surf.fill_rect(cx, cy, cell_w, cell_h, pal.tok.accent);
                        let row = pane.grid.visible_row(pane.grid.cur_row);
                        if let Some(cell) = row.get(pane.grid.cur_col) {
                            if cell.ch != ' ' {
                                let mut ch_buf = [0u8; 4];
                                let ch_str = cell.ch.encode_utf8(&mut ch_buf);
                                surf.draw_text(
                                    text,
                                    cx,
                                    cy + ascent,
                                    max_x,
                                    ch_str,
                                    mono_px,
                                    scale,
                                    FontRole::Mono,
                                    pal.tok.accent_ink,
                                );
                            }
                        }
                    }
                    CursorShape::IBeam => {
                        surf.fill_rect(cx, cy, s(2).max(2), cell_h, pal.tok.accent);
                    }
                    CursorShape::Underline => {
                        let uh = s(2).max(2);
                        surf.fill_rect(cx, cy + cell_h - uh, cell_w, uh, pal.tok.accent);
                    }
                }
            } else if !is_focused {
                // Hollow outline cursor on unfocused split pane
                draw_outline_rect(surf, cx, cy, cell_w, cell_h, pal.tok.muted, s(1).max(1));
            }

            if is_focused {
                if let Some(ghost) =
                    pane.compute_ghost(st.suggester, st.suggestions_enabled, st.demo_ghost_mode)
                {
                    let ghost_col_start = if st.cursor_shape == CursorShape::Block {
                        // Draw ghost starting right at cur_col (with first char over block cursor in accent_ink, rest in ghost)
                        pane.grid.cur_col
                    } else {
                        pane.grid.cur_col
                    };
                    let max_chars = pane.grid.cols.saturating_sub(ghost_col_start);
                    let shown: String = ghost.chars().take(max_chars).collect();
                    if !shown.is_empty() {
                        if st.cursor_shape == CursorShape::Block && st.cursor_blink_on && !st.search_open {
                            let mut chars = shown.chars();
                            if let Some(first) = chars.next() {
                                let mut b = [0u8; 4];
                                surf.draw_text(
                                    text,
                                    cx,
                                    cy + ascent,
                                    max_x,
                                    first.encode_utf8(&mut b),
                                    mono_px,
                                    scale,
                                    FontRole::Mono,
                                    pal.tok.accent_ink,
                                );
                            }
                            let rest: String = chars.collect();
                            if !rest.is_empty() {
                                surf.draw_text(
                                    text,
                                    cx + cell_w,
                                    cy + ascent,
                                    max_x,
                                    &rest,
                                    mono_px,
                                    scale,
                                    FontRole::Mono,
                                    pal.ghost,
                                );
                            }
                        } else {
                            surf.draw_text(
                                text,
                                cx + s(2),
                                cy + ascent,
                                max_x,
                                &shown,
                                mono_px,
                                scale,
                                FontRole::Mono,
                                pal.ghost,
                            );
                        }
                    }
                }
            }
        }
    }

    // Right-edge Vertical Scrollbar (clickable & draggable)
    let sb_x = px + pw - sb_w;
    let sb_y = py + top_bar_h;
    let sb_h = (ph - top_bar_h).max(1);
    surf.fill_rect(sb_x, sb_y, sb_w, sb_h, pal.sb_track);

    let total_lines = pane.grid.total_lines().max(1);
    let vis_rows = pane.grid.rows.max(1);
    let sb_max = pane.grid.scrollback.len();
    let pad = s(2).max(2);
    let inner_h = (sb_h - pad * 2).max(16);
    let thumb_h = scrollbar_thumb_h(sb_max, vis_rows, total_lines, inner_h, s(24));
    let thumb_y = if sb_max == 0 {
        sb_y + pad
    } else {
        let frac_from_top = 1.0 - ((pane.grid.scroll_offset as f32) / (sb_max as f32));
        sb_y + pad + (((inner_h - thumb_h) as f32) * frac_from_top).round() as i32
    };
    let sb_id = format!("sb:{}", pane.id);
    let sb_hov = st.hovered_id == Some(sb_id.as_str());
    let thumb_w = (sb_w - pad * 2).max(4);
    fill_rounded_rect(
        surf,
        sb_x + pad,
        thumb_y,
        thumb_w,
        thumb_h,
        thumb_w / 2,
        if sb_hov { pal.sb_thumb_hover } else { pal.sb_thumb },
    );
    hits.push(HitRect {
        id: sb_id,
        x: sb_x,
        y: sb_y,
        w: sb_w,
        h: sb_h,
    });
}

/// Characters that can share one `draw_text` run with their neighbours: printable
/// ASCII, whose advance in the monospace face equals the cell width.
fn run_cell_batchable(ch: char) -> bool {
    ch.is_ascii() && ch != WIDE_SPACER
}

fn render_search_overlay(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pw: i32,
    top_y: i32,
    st: &RenderState<'_>,
    overlay_hits: &mut Vec<HitRect>,
) {
    let scale = st.scale;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pal = st.pal;
    let tok = &pal.tok;
    let bw = s(1).max(1);
    let sb_w = s(SCROLLBAR_W);

    let card_h = s(SEARCH_BAR_H);
    let fld_h = s(28);
    let btn_sz = fld_h;
    let pad_x = s(10);
    let gap = s(6);
    let (ui_asc, _, ui_lh) = text.line_metrics(UI_FONT_PX, scale, FontRole::UiRegular);
    let (sa, _, slh) = text.line_metrics(UI_SMALL_PX, scale, FontRole::UiRegular);

    let cnt_text = if st.search_query.is_empty() {
        None
    } else if st.search_matches.is_empty() {
        Some("0/0".to_string())
    } else {
        Some(format!("{}/{}", st.search_idx + 1, st.search_matches.len()))
    };
    let cnt_w = cnt_text
        .as_ref()
        .map(|c| text.measure_width(c, UI_SMALL_PX, scale, FontRole::UiBold) + s(16))
        .unwrap_or(0);
    let case_w = text.measure_width("Aa", UI_SMALL_PX, scale, FontRole::UiBold) + s(14);

    let max_card_w = (pw - sb_w - s(24)).max(s(220));
    let controls_w = pad_x * 2
        + if cnt_w > 0 { cnt_w + gap } else { 0 }
        + case_w
        + gap
        + btn_sz * 3
        + gap * 3;
    let ph_txt = i18n::tr("Search scrollback...");
    let ph_need = text.measure_width(ph_txt, UI_FONT_PX, scale, FontRole::UiRegular) + s(40);
    let fld_w = ph_need.max(s(220)).min((max_card_w - controls_w).max(s(96)));
    let card_w = (fld_w + controls_w).min(max_card_w);
    let card_x = (pw - sb_w - s(12) - card_w).max(s(8));
    let card_y = top_y + s(8);
    let r_card = ModernTokens::radius_px(tok.r_card, card_w, card_h, scale);

    // Subtle shadow halo + 12 lpx rounded C6 Titanium Neon floating card
    let shadow_col = if pal.dark { tok.canvas } else { tok.border_strong };
    fill_rounded_rect_alpha(
        surf,
        card_x - bw,
        card_y + bw,
        card_w + bw * 2,
        card_h + bw * 2,
        r_card + bw,
        shadow_col,
        if pal.dark { 0.55 } else { 0.22 },
    );
    draw_card(surf, card_x, card_y, card_w, card_h, scale, tok);
    stroke_rounded_rect(surf, card_x, card_y, card_w, card_h, r_card, bw, tok.border_strong);

    // Rounded 10 lpx search input
    let mut sx = card_x + pad_x;
    let fld_y = card_y + (card_h - fld_h) / 2;
    let r_in = ModernTokens::radius_px(tok.r_input, fld_w, fld_h, scale);
    fill_rounded_rect(surf, sx, fld_y, fld_w, fld_h, r_in, pal.field);
    stroke_rounded_rect(surf, sx, fld_y, fld_w, fld_h, r_in, bw, tok.accent);

    draw_search_icon(
        surf,
        sx + s(12),
        fld_y + fld_h / 2,
        s(4).max(4),
        tok.muted,
        bw,
    );
    let q_x = sx + s(24);
    let q_text = if st.search_query.is_empty() {
        ph_txt
    } else {
        st.search_query
    };
    let q_col = if st.search_query.is_empty() {
        tok.muted
    } else {
        tok.text
    };
    let drawn_w = surf.draw_text(
        text,
        q_x,
        fld_y + (fld_h - ui_lh) / 2 + ui_asc,
        sx + fld_w - s(8),
        q_text,
        UI_FONT_PX,
        scale,
        FontRole::UiRegular,
        q_col,
    );
    if st.cursor_blink_on {
        let caret_x = if st.search_query.is_empty() {
            q_x
        } else {
            (q_x + drawn_w + s(1)).min(sx + fld_w - s(6))
        };
        surf.fill_rect(caret_x, fld_y + s(5), s(1).max(2), fld_h - s(10), tok.accent);
    }
    overlay_hits.push(HitRect {
        id: "search_field".into(),
        x: sx,
        y: fld_y,
        w: fld_w,
        h: fld_h,
    });
    sx += fld_w + gap;

    // Match counter pill
    if let Some(ref cnt) = cnt_text {
        let badge_h = s(22);
        let badge_y = card_y + (card_h - badge_h) / 2;
        let r_badge = ModernTokens::radius_px(tok.r_pill, cnt_w, badge_h, scale);
        let (b_fill, b_bd, b_fg) = if st.search_matches.is_empty() {
            (
                mix_rgb(tok.card, tok.danger, if pal.dark { 0.24 } else { 0.14 }),
                tok.danger,
                if pal.dark { tok.text } else { tok.danger },
            )
        } else {
            (tok.accent_soft, tok.accent, tok.text)
        };
        fill_rounded_rect(surf, sx, badge_y, cnt_w, badge_h, r_badge, b_fill);
        stroke_rounded_rect(surf, sx, badge_y, cnt_w, badge_h, r_badge, bw, b_bd);
        let cw_txt = text.measure_width(cnt, UI_SMALL_PX, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            sx + (cnt_w - cw_txt) / 2,
            badge_y + (badge_h - slh) / 2 + sa,
            sx + cnt_w - s(2),
            cnt,
            UI_SMALL_PX,
            scale,
            FontRole::UiBold,
            b_fg,
        );
        sx += cnt_w + gap;
    }

    // Match Case ("Aa") pill toggle
    let mc_hov = st.hovered_id == Some("search_case");
    draw_pill_btn(surf, sx, fld_y, case_w, fld_h, st.search_case, mc_hov, tok, bw, scale);
    let aa_role = if st.search_case {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let aa_w = text.measure_width("Aa", UI_SMALL_PX, scale, aa_role);
    surf.draw_text(
        text,
        sx + (case_w - aa_w) / 2,
        fld_y + (fld_h - slh) / 2 + sa,
        sx + case_w - s(2),
        "Aa",
        UI_SMALL_PX,
        scale,
        aa_role,
        if st.search_case || mc_hov { tok.text } else { tok.muted },
    );
    overlay_hits.push(HitRect {
        id: "search_case".into(),
        x: sx,
        y: fld_y,
        w: case_w,
        h: fld_h,
    });
    sx += case_w + gap;

    // Prev / Next / Close circular pill buttons
    let has_hits = !st.search_matches.is_empty();
    let prev_hov = st.hovered_id == Some("search_prev");
    draw_pill_btn(surf, sx, fld_y, btn_sz, fld_h, false, prev_hov, tok, bw, scale);
    draw_chevron_up(
        surf,
        sx + btn_sz / 2,
        fld_y + fld_h / 2,
        s(3).max(3),
        if has_hits { tok.text } else { tok.muted },
        bw,
    );
    overlay_hits.push(HitRect {
        id: "search_prev".into(),
        x: sx,
        y: fld_y,
        w: btn_sz,
        h: fld_h,
    });
    sx += btn_sz + gap;

    let next_hov = st.hovered_id == Some("search_next");
    draw_pill_btn(surf, sx, fld_y, btn_sz, fld_h, false, next_hov, tok, bw, scale);
    draw_chevron_down(
        surf,
        sx + btn_sz / 2,
        fld_y + fld_h / 2,
        s(3).max(3),
        if has_hits { tok.text } else { tok.muted },
        bw,
    );
    overlay_hits.push(HitRect {
        id: "search_next".into(),
        x: sx,
        y: fld_y,
        w: btn_sz,
        h: fld_h,
    });
    sx += btn_sz + gap;

    let close_hov = st.hovered_id == Some("search_close");
    draw_pill_btn(surf, sx, fld_y, btn_sz, fld_h, false, close_hov, tok, bw, scale);
    draw_close_x(
        surf,
        sx + btn_sz / 2,
        fld_y + fld_h / 2,
        s(4).max(4),
        if close_hov { tok.text } else { tok.muted },
        bw,
    );
    overlay_hits.push(HitRect {
        id: "search_close".into(),
        x: sx,
        y: fld_y,
        w: btn_sz,
        h: fld_h,
    });

    // Catch-all card hit so clicks on card padding do not fall through to underlying panes
    overlay_hits.push(HitRect {
        id: "search_field".into(),
        x: card_x,
        y: card_y,
        w: card_w,
        h: card_h,
    });
}

#[allow(clippy::too_many_arguments)]
fn render_cheatsheet_overlay(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pw: i32,
    ph: i32,
    top_y: i32,
    pal: &UiPalette,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let tok = &pal.tok;
    let sb_w = s(SCROLLBAR_W);
    let rows: [(&str, &str, &str); 10] = [
        ("cls", "clear", i18n::tr("Clear terminal screen")),
        ("dir", "ls -la", i18n::tr("List files with details")),
        ("ipconfig", "ip a", i18n::tr("Show network interfaces")),
        (i18n::tr("copy / move"), "cp / mv", i18n::tr("Copy or move files")),
        ("del", "rm -r", i18n::tr("Delete files or folders")),
        ("findstr", "grep -rn", i18n::tr("Search inside files")),
        ("tasklist", "ps aux", i18n::tr("List running processes")),
        ("Ctrl+C", i18n::tr("Copy / ^C"), i18n::tr("Easy: Copy selection or SIGINT")),
        (i18n::tr("Ctrl+V / ^A"), i18n::tr("Paste / All"), i18n::tr("Easy: Paste / Select all")),
        ("Ctrl+Z", i18n::tr("Undo"), i18n::tr("Easy: Undo line edit at prompt")),
    ];
    let title_txt = i18n::tr("Command Cheat Sheet & Easy Mode");
    let c1_max = rows
        .iter()
        .map(|(l, _, _)| text.measure_width(l, UI_SMALL_PX, scale, FontRole::UiBold))
        .max()
        .unwrap_or(0)
        .max(s(84));
    let c2_max = rows
        .iter()
        .map(|(_, m, _)| text.measure_width(m, UI_SMALL_PX, scale, FontRole::Mono))
        .max()
        .unwrap_or(0)
        .max(s(74));
    let c3_max = rows
        .iter()
        .map(|(_, _, d)| text.measure_width(d, UI_SMALL_PX, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let hdr_w = text.measure_width(title_txt, UI_FONT_PX, scale, FontRole::UiBold) + s(38);
    let need_cw = (s(14) + c1_max + s(10) + c2_max + s(10) + c3_max + s(16)).max(hdr_w);
    let cw = need_cw.max(s(386)).min((pw - sb_w - s(24)).max(s(220)));
    let row_h = s(24);
    let hdr_h = s(34);
    let ch = hdr_h + (rows.len() as i32) * row_h + s(18);
    let cx = (pw - sb_w - s(12) - cw).max(s(8));
    let cy = (top_y + s(8)).min((ph - ch - s(8)).max(top_y));
    let bw = s(1).max(1);
    let r_card = ModernTokens::radius_px(tok.r_card, cw, ch, scale);

    let shadow_col = if pal.dark { tok.canvas } else { tok.border_strong };
    fill_rounded_rect_alpha(
        surf,
        cx - bw,
        cy + bw,
        cw + bw * 2,
        ch + bw * 2,
        r_card + bw,
        shadow_col,
        if pal.dark { 0.55 } else { 0.22 },
    );
    draw_card(surf, cx, cy, cw, ch, scale, tok);
    stroke_rounded_rect(surf, cx, cy, cw, ch, r_card, bw, tok.border_strong);

    // Header accent pill + bold title + 1px bottom hairline
    let acc_w = s(3).max(3);
    let acc_h = s(14);
    fill_rounded_rect(
        surf,
        cx + s(12),
        cy + (hdr_h - acc_h) / 2,
        acc_w,
        acc_h,
        acc_w / 2,
        tok.accent,
    );
    surf.fill_rect(cx + s(10), cy + hdr_h, cw - s(20), bw, tok.border);

    let (ua, _, ulh) = text.line_metrics(UI_FONT_PX, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        cx + s(21),
        cy + (hdr_h - ulh) / 2 + ua,
        cx + cw - s(12),
        title_txt,
        UI_FONT_PX,
        scale,
        FontRole::UiBold,
        tok.text,
    );

    let (sa, _, slh) = text.line_metrics(UI_SMALL_PX, scale, FontRole::UiRegular);
    let r_row = ModernTokens::radius_px(6, cw - s(16), row_h, scale);
    let c1_x = cx + s(14);
    let c2_x = (c1_x + c1_max + s(10)).min(cx + cw / 2);
    let c3_x = (c2_x + c2_max + s(10)).min(cx + (cw * 65) / 100);
    let c3_avail = (cx + cw - s(12) - c3_x).max(s(40));
    for (i, (left, mid, desc)) in rows.iter().enumerate() {
        let ry = cy + hdr_h + s(8) + (i as i32) * row_h;
        if i % 2 == 1 {
            fill_rounded_rect(surf, cx + s(8), ry, cw - s(16), row_h, r_row, tok.card2);
        }
        let ty = ry + (row_h - slh) / 2 + sa;
        let l_shown = text.elide_right(left, (c2_x - c1_x - s(6)).max(s(24)), UI_SMALL_PX, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            c1_x,
            ty,
            c2_x - s(4),
            &l_shown,
            UI_SMALL_PX,
            scale,
            FontRole::UiBold,
            tok.accent,
        );
        let m_shown = text.elide_right(mid, (c3_x - c2_x - s(6)).max(s(24)), UI_SMALL_PX, scale, FontRole::Mono);
        surf.draw_text(
            text,
            c2_x,
            ty,
            c3_x - s(4),
            &m_shown,
            UI_SMALL_PX,
            scale,
            FontRole::Mono,
            tok.text,
        );
        let d_shown = text.elide_right(desc, c3_avail, UI_SMALL_PX, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            c3_x,
            ty,
            cx + cw - s(12),
            &d_shown,
            UI_SMALL_PX,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );
    }

    hits.push(HitRect {
        id: "cheatsheet_card".into(),
        x: cx,
        y: cy,
        w: cw,
        h: ch,
    });
}

fn search_cell_state(matches: &[SearchMatch], cur_idx: usize, abs_r: usize, col: usize) -> u8 {
    // Binary search by abs_row for fast per-cell check
    let idx = matches.partition_point(|m| m.abs_row < abs_r);
    let mut best = 0u8;
    let mut i = idx;
    while i < matches.len() && matches[i].abs_row == abs_r {
        let m = matches[i];
        if col >= m.start_col && col < m.end_col {
            if i == cur_idx {
                return 2;
            }
            best = 1;
        }
        i += 1;
    }
    best
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_btn(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    active: bool,
    hovered: bool,
    tok: &ModernTokens,
    bw: i32,
    scale: f32,
) {
    let r = ModernTokens::radius_px(tok.r_pill, w, h, scale);
    let (fill, border) = if active {
        (
            if hovered {
                mix_rgb(tok.accent_soft, tok.accent, 0.25)
            } else {
                tok.accent_soft
            },
            tok.accent,
        )
    } else if hovered {
        (tok.hover, tok.border_strong)
    } else {
        (tok.card2, tok.border)
    };
    fill_rounded_rect(surf, x, y, w, h, r, fill);
    stroke_rounded_rect(surf, x, y, w, h, r, bw, border);
}

fn draw_outline_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    border: (u8, u8, u8),
    bw: i32,
) {
    let bw = bw.max(1);
    surf.fill_rect(x, y, w, bw, border);
    surf.fill_rect(x, y + h - bw, w, bw, border);
    surf.fill_rect(x, y, bw, h, border);
    surf.fill_rect(x + w - bw, y, bw, h, border);
}

fn draw_prompt_icon(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    col: (u8, u8, u8),
    thick: i32,
    scale: f32,
) {
    let t = thick.max(1);
    let arm = ((3.0 * scale).round() as i32).max(3);
    let apex_x = cx - ((1.0 * scale).round() as i32).max(1);
    for d in 0..=arm {
        surf.fill_rect(apex_x - d - t / 2, cy - d - t / 2, t, t, col);
        surf.fill_rect(apex_x - d - t / 2, cy + d - t / 2, t, t, col);
    }
    let ul_x = apex_x + ((2.0 * scale).round() as i32).max(2);
    let ul_w = ((4.0 * scale).round() as i32).max(4);
    surf.fill_rect(ul_x, cy + arm - t / 2, ul_w, t, col);
}

fn draw_plus_icon(surf: &mut ShmSurface, cx: i32, cy: i32, r: i32, col: (u8, u8, u8), thick: i32) {
    let t = thick.max(1);
    surf.fill_rect(cx - r, cy - t / 2, r * 2 + 1, t, col);
    surf.fill_rect(cx - t / 2, cy - r, t, r * 2 + 1, col);
}

fn draw_chevron_down(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    r: i32,
    col: (u8, u8, u8),
    thick: i32,
) {
    let t = thick.max(1);
    let base_y = cy + r / 2;
    for d in 0..=r {
        surf.fill_rect(cx - d - t / 2, base_y - d - t / 2, t, t, col);
        surf.fill_rect(cx + d - t / 2, base_y - d - t / 2, t, t, col);
    }
}

fn draw_chevron_up(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    r: i32,
    col: (u8, u8, u8),
    thick: i32,
) {
    let t = thick.max(1);
    let base_y = cy - r / 2;
    for d in 0..=r {
        surf.fill_rect(cx - d - t / 2, base_y + d - t / 2, t, t, col);
        surf.fill_rect(cx + d - t / 2, base_y + d - t / 2, t, t, col);
    }
}

fn draw_search_icon(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    r: i32,
    col: (u8, u8, u8),
    thick: i32,
) {
    let t = thick.max(1);
    let lcx = cx - r / 3;
    let lcy = cy - r / 3;
    stroke_rounded_rect(surf, lcx - r, lcy - r, r * 2, r * 2, r, t, col);
    let diag = (r * 7) / 10;
    let hlen = (r * 3) / 4;
    for step in 0..=hlen {
        surf.fill_rect(
            lcx + diag + step - t / 2,
            lcy + diag + step - t / 2,
            t,
            t,
            col,
        );
    }
}

fn draw_close_x(surf: &mut ShmSurface, cx: i32, cy: i32, r: i32, col: (u8, u8, u8), thick: i32) {
    let t = thick.max(1);
    for d in -r..=r {
        surf.fill_rect(cx + d - t / 2, cy + d - t / 2, t, t, col);
        surf.fill_rect(cx + d - t / 2, cy - d - t / 2, t, t, col);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_split_h_icon(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    col: (u8, u8, u8),
    bw: i32,
    scale: f32,
) {
    let iw = ((12.0 * scale).round() as i32).max(10);
    let ih = ((10.0 * scale).round() as i32).max(8);
    let ix = x + (w - iw) / 2;
    let iy = y + (h - ih) / 2;
    let r = ModernTokens::radius_px(2, iw, ih, scale);
    stroke_rounded_rect(surf, ix, iy, iw, ih, r, bw, col);
    surf.fill_rect(ix + iw / 2 - bw / 2, iy + bw, bw, ih - bw * 2, col);
}

#[allow(clippy::too_many_arguments)]
fn draw_split_v_icon(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    col: (u8, u8, u8),
    bw: i32,
    scale: f32,
) {
    let iw = ((12.0 * scale).round() as i32).max(10);
    let ih = ((10.0 * scale).round() as i32).max(8);
    let ix = x + (w - iw) / 2;
    let iy = y + (h - ih) / 2;
    let r = ModernTokens::radius_px(2, iw, ih, scale);
    stroke_rounded_rect(surf, ix, iy, iw, ih, r, bw, col);
    surf.fill_rect(ix + bw, iy + ih / 2 - bw / 2, iw - bw * 2, bw, col);
}

fn draw_sun_icon(surf: &mut ShmSurface, cx: i32, cy: i32, r: i32, col: (u8, u8, u8), t: i32) {
    let cr = (r / 2).max(2);
    // Center disc
    for dy in -cr..=cr {
        for dx in -cr..=cr {
            if dx * dx + dy * dy <= cr * cr + 1 {
                surf.fill_rect(cx + dx, cy + dy, 1, 1, col);
            }
        }
    }
    // 8 crisp rays
    let ray_in = cr + t + 1;
    let ray_out = r + t;
    surf.fill_rect(cx - t / 2, cy - ray_out, t, ray_out - ray_in + 1, col);
    surf.fill_rect(cx - t / 2, cy + ray_in, t, ray_out - ray_in + 1, col);
    surf.fill_rect(cx - ray_out, cy - t / 2, ray_out - ray_in + 1, t, col);
    surf.fill_rect(cx + ray_in, cy - t / 2, ray_out - ray_in + 1, t, col);
    let diag = (ray_out * 7) / 10;
    for (sx, sy) in [(-1, -1), (1, -1), (-1, 1), (1, 1)] {
        surf.fill_rect(cx + sx * diag - t / 2, cy + sy * diag - t / 2, t, t, col);
    }
}

fn draw_moon_icon(surf: &mut ShmSurface, cx: i32, cy: i32, r: i32, col: (u8, u8, u8)) {
    let r2 = r * r;
    let cut_x = r / 2;
    let cut_y = -r / 4;
    let cut_r2 = (r * r * 75) / 100;
    for dy in -r..=r {
        for dx in -r..=r {
            if dx * dx + dy * dy <= r2 {
                let cdx = dx - cut_x;
                let cdy = dy - cut_y;
                if cdx * cdx + cdy * cdy >= cut_r2 {
                    surf.fill_rect(cx + dx, cy + dy, 1, 1, col);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_suggestion_popup(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pw: i32,
    ph: i32,
    cur_x: i32,
    cur_y: i32,
    st: &RenderState<'_>,
    popup: &SuggestionPopup,
    overlay_hits: &mut Vec<HitRect>,
) {
    let scale = st.scale;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let tok = &st.pal.tok;
    let bw = s(1).max(1);
    let row_h = s(24);
    let pad = s(6);
    let rows = popup.items.len().min(7);
    if rows == 0 {
        return;
    }
    let foot_txt = i18n::tr("Up/Down select · Tab accept · Esc dismiss");
    let foot_need = text.measure_width(foot_txt, UI_SMALL_PX, scale, FontRole::UiRegular) + pad * 2 + s(16);
    let card_w = foot_need.max(s(360)).min((pw - s(24)).max(s(180)));
    let card_h = (rows as i32) * row_h + pad * 2 + s(18);
    let card_x = cur_x.clamp(s(8), (pw - card_w - s(8)).max(s(8)));
    let below_y = cur_y + st.cell_h + s(4);
    let card_y = if below_y + card_h <= ph - s(6) {
        below_y
    } else {
        (cur_y - card_h - s(4)).max(s(4))
    };

    let r_card = ModernTokens::radius_px(8, card_w, card_h, scale);
    draw_card(surf, card_x, card_y, card_w, card_h, scale, tok);
    stroke_rounded_rect(surf, card_x, card_y, card_w, card_h, r_card, bw, tok.border_strong);

    let (ua, _, ulh) = text.line_metrics(UI_SMALL_PX, scale, FontRole::UiRegular);
    let (ma, _, mlh) = text.line_metrics(UI_SMALL_PX, scale, FontRole::Mono);
    for (i, item) in popup.items.iter().take(rows).enumerate() {
        let ry = card_y + pad + (i as i32) * row_h;
        let sel = i == popup.selected;
        let row_id = format!("sug:{i}");
        let hov = st.hovered_id == Some(row_id.as_str());
        if sel {
            fill_rounded_rect(surf, card_x + pad, ry, card_w - pad * 2, row_h, s(4), tok.accent);
        } else if hov {
            fill_rounded_rect(surf, card_x + pad, ry, card_w - pad * 2, row_h, s(4), tok.card2);
        }
        let badge_w = s(38);
        let fg = if sel { tok.accent_ink } else { tok.text };
        let dim = if sel { tok.accent_ink } else { tok.muted };
        surf.draw_text(
            text,
            card_x + pad + s(6),
            ry + (row_h - ulh) / 2 + ua,
            card_x + pad + badge_w,
            item.kind,
            UI_SMALL_PX,
            scale,
            FontRole::UiBold,
            dim,
        );
        surf.draw_text(
            text,
            card_x + pad + badge_w + s(4),
            ry + (row_h - mlh) / 2 + ma,
            card_x + card_w - pad - s(6),
            &item.display,
            UI_SMALL_PX,
            scale,
            FontRole::Mono,
            fg,
        );
        overlay_hits.push(HitRect {
            id: row_id,
            x: card_x + pad,
            y: ry,
            w: card_w - pad * 2,
            h: row_h,
        });
    }
    let foot_y = card_y + pad + (rows as i32) * row_h + s(2);
    surf.draw_text(
        text,
        card_x + pad + s(6),
        foot_y + ua,
        card_x + card_w - pad,
        foot_txt,
        UI_SMALL_PX,
        scale,
        FontRole::UiRegular,
        tok.muted,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_term_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pw: i32,
    ph: i32,
    st: &RenderState<'_>,
    overlay_hits: &mut Vec<HitRect>,
) {
    let scale = st.scale;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let tok = &st.pal.tok;
    let bw = s(1).max(1);
    surf.blend_rect(0, 0, pw, ph, (0, 0, 0), 135);

    let (ui_asc, _, ui_lh) = text.line_metrics(UI_FONT_PX, scale, FontRole::UiRegular);
    let (ub_asc, _, ub_lh) = text.line_metrics(UI_FONT_PX, scale, FontRole::UiBold);
    let (sm_asc, _, sm_lh) = text.line_metrics(UI_SMALL_PX, scale, FontRole::UiRegular);

    let draw_btn = |surf: &mut ShmSurface,
                    text: &mut TextEngine,
                    hits: &mut Vec<HitRect>,
                    id: &str,
                    label: &str,
                    x: i32,
                    y: i32,
                    w: i32,
                    h: i32,
                    primary: bool| {
        let hov = st.hovered_id == Some(id);
        let r = ModernTokens::radius_px(6, w, h, scale);
        if primary {
            fill_rounded_rect(surf, x, y, w, h, r, tok.accent);
        } else {
            draw_pill_btn(surf, x, y, w, h, false, hov, tok, bw, scale);
        }
        let role = if primary { FontRole::UiBold } else { FontRole::UiRegular };
        let lw = text.measure_width(label, UI_FONT_PX, scale, role);
        let col = if primary { tok.accent_ink } else { tok.text };
        surf.draw_text(
            text,
            x + (w - lw) / 2,
            y + (h - ui_lh) / 2 + ui_asc,
            x + w - s(4),
            label,
            UI_FONT_PX,
            scale,
            role,
            col,
        );
        hits.push(HitRect { id: id.into(), x, y, w, h });
    };

    match st.modal {
        TermModal::None => {}
        TermModal::SafePaste(check) => {
            let cancel_lbl = i18n::tr("Cancel");
            let strip_lbl = i18n::tr("Without Enter");
            let raw_lbl = i18n::tr("Paste Anyway");
            let w_cancel = (text.measure_width(cancel_lbl, UI_FONT_PX, scale, FontRole::UiRegular) + s(24)).max(s(82));
            let w_strip = (text.measure_width(strip_lbl, UI_FONT_PX, scale, FontRole::UiRegular) + s(24)).max(s(116));
            let w_raw = (text.measure_width(raw_lbl, UI_FONT_PX, scale, FontRole::UiBold) + s(24)).max(s(116));

            let title = if check.line_count > 1 {
                let base = i18n::tr("Confirm Risky Paste");
                if base == "Confirm Risky Paste" {
                    format!("Confirm Multi-Line / Risky Paste ({} lines)", check.line_count)
                } else {
                    format!("{base} ({})", check.line_count)
                }
            } else {
                i18n::tr("Confirm Risky Paste").to_string()
            };
            let title_need = text.measure_width(&title, UI_FONT_PX, scale, FontRole::UiBold) + s(36);
            let reason_need = check
                .reasons
                .iter()
                .take(3)
                .map(|r| text.measure_width(&format!("• {r}"), UI_SMALL_PX, scale, FontRole::UiRegular) + s(36))
                .max()
                .unwrap_or(0);
            let btns_need = s(36) + w_cancel + w_strip + w_raw + s(16);
            let mw = title_need.max(reason_need).max(btns_need).max(s(490)).min(pw - s(24));
            let mh = s(310).min(ph - s(32));
            let mx = (pw - mw) / 2;
            let my = (ph - mh) / 2;
            let r_card = ModernTokens::radius_px(tok.r_card, mw, mh, scale);
            draw_card(surf, mx, my, mw, mh, scale, tok);
            stroke_rounded_rect(surf, mx, my, mw, mh, r_card, bw, tok.border_strong);

            surf.draw_text(
                text,
                mx + s(18),
                my + s(18) + ub_asc,
                mx + mw - s(18),
                &title,
                UI_FONT_PX,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            let mut y = my + s(46);
            for r in check.reasons.iter().take(3) {
                let line = text.elide_right(&format!("• {r}"), mw - s(36), UI_SMALL_PX, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    mx + s(18),
                    y + sm_asc,
                    mx + mw - s(18),
                    &line,
                    UI_SMALL_PX,
                    scale,
                    FontRole::UiRegular,
                    (230, 145, 70),
                );
                y += sm_lh + s(4);
            }
            // Preview box
            let py = y + s(6);
            let ph_box = (my + mh - s(64) - py).max(s(54));
            surf.fill_rect(mx + s(18), py, mw - s(36), ph_box, tok.canvas);
            surf.stroke_rect(mx + s(18), py, mw - s(36), ph_box, bw, tok.border);
            let mut ly = py + s(8);
            for line in check.preview.lines().take(5) {
                if ly + sm_lh > py + ph_box - s(4) {
                    break;
                }
                surf.draw_text(
                    text,
                    mx + s(24),
                    ly + sm_asc,
                    mx + mw - s(24),
                    line,
                    UI_SMALL_PX,
                    scale,
                    FontRole::Mono,
                    tok.text,
                );
                ly += sm_lh + s(2);
            }

            let by = my + mh - s(44);
            let bh = s(28);
            let x_cancel = mx + mw - s(18) - w_cancel;
            let x_strip = x_cancel - s(8) - w_strip;
            let x_raw = x_strip - s(8) - w_raw;
            draw_btn(surf, text, overlay_hits, "modal:cancel", cancel_lbl, x_cancel, by, w_cancel, bh, false);
            draw_btn(surf, text, overlay_hits, "modal:paste_strip", strip_lbl, x_strip, by, w_strip, bh, false);
            draw_btn(surf, text, overlay_hits, "modal:paste_raw", raw_lbl, x_raw, by, w_raw, bh, true);
        }
        TermModal::ConfirmClose { target, proc_name } => {
            let title = match target {
                CloseTarget::Tab(_) => i18n::tr("Close Running Tab?"),
                CloseTarget::Window => i18n::tr("Close Terminal Window?"),
            };
            let msg = if i18n::tr("still running") == "still running" {
                format!("A process ({proc_name}) is still running in this terminal.")
            } else {
                format!("{} ({proc_name}) — {}", i18n::tr("Process"), i18n::tr("still running"))
            };
            let sub = i18n::tr("Closing will terminate the running command.");
            let cancel_lbl = i18n::tr("Cancel");
            let confirm_lbl = i18n::tr("Close Anyway");
            let w_cancel = (text.measure_width(cancel_lbl, UI_FONT_PX, scale, FontRole::UiRegular) + s(24)).max(s(84));
            let w_confirm = (text.measure_width(confirm_lbl, UI_FONT_PX, scale, FontRole::UiBold) + s(24)).max(s(118));

            let need_mw = s(36)
                + text.measure_width(title, UI_FONT_PX, scale, FontRole::UiBold)
                    .max(text.measure_width(&msg, UI_FONT_PX, scale, FontRole::UiRegular))
                    .max(text.measure_width(sub, UI_SMALL_PX, scale, FontRole::UiRegular))
                    .max(w_cancel + s(8) + w_confirm);
            let mw = need_mw.max(s(430)).min(pw - s(24));
            let mh = s(172).min(ph - s(32));
            let mx = (pw - mw) / 2;
            let my = (ph - mh) / 2;
            let r_card = ModernTokens::radius_px(tok.r_card, mw, mh, scale);
            draw_card(surf, mx, my, mw, mh, scale, tok);
            stroke_rounded_rect(surf, mx, my, mw, mh, r_card, bw, tok.border_strong);

            surf.draw_text(text, mx + s(18), my + s(18) + ub_asc, mx + mw - s(18), title, UI_FONT_PX, scale, FontRole::UiBold, tok.text);
            let msg_elided = text.elide_right(&msg, mw - s(36), UI_FONT_PX, scale, FontRole::UiRegular);
            surf.draw_text(text, mx + s(18), my + s(54) + ui_asc, mx + mw - s(18), &msg_elided, UI_FONT_PX, scale, FontRole::UiRegular, tok.text);
            let sub_elided = text.elide_right(sub, mw - s(36), UI_SMALL_PX, scale, FontRole::UiRegular);
            surf.draw_text(text, mx + s(18), my + s(80) + sm_asc, mx + mw - s(18), &sub_elided, UI_SMALL_PX, scale, FontRole::UiRegular, tok.muted);

            let by = my + mh - s(44);
            let bh = s(28);
            let x_cancel = mx + mw - s(18) - w_cancel;
            let x_confirm = x_cancel - s(8) - w_confirm;
            draw_btn(surf, text, overlay_hits, "modal:cancel", cancel_lbl, x_cancel, by, w_cancel, bh, false);
            draw_btn(surf, text, overlay_hits, "modal:close_confirm", confirm_lbl, x_confirm, by, w_confirm, bh, true);
        }
        TermModal::Preferences => {
            let p = st.prefs;
            let title_lbl = i18n::tr("Terminal Preferences");
            let font_lbl = if i18n::tr("Font size") == "Font size" {
                format!("Font size ({:.0} pt):", p.font_size)
            } else {
                format!("{} ({:.0} {}):", i18n::tr("Font size"), p.font_size, i18n::tr("pt"))
            };
            let sb_lbl = i18n::tr("Scrollback lines:");
            let cur_lbl = i18n::tr("Cursor shape:");
            let mode_lbl = i18n::tr("Input mode:");
            let reset_lbl = i18n::tr("Reset");
            let close_lbl = i18n::tr("Close");
            let sb_val = if i18n::tr("Scrollback lines:") == "Scrollback lines:" {
                format!("{} lines  v", p.scrollback_lines)
            } else {
                format!("{}  v", p.scrollback_lines)
            };
            let cur_val = format!("{}  v", p.cursor_shape);
            let mode_val = if p.easy_mode {
                i18n::tr("Easy / Notepad")
            } else {
                i18n::tr("Standard POSIX")
            };
            let toggles = [
                ("pref:bell", i18n::tr("Audible bell on BEL (0x07)"), p.audible_bell),
                ("pref:safe_paste", i18n::tr("Warn before risky / multi-line paste (Easy mode)"), p.safe_paste_warn),
                ("pref:confirm_close", i18n::tr("Confirm closing tab/window with running command"), p.confirm_close_running),
                ("pref:suggestions", i18n::tr("Command suggestions & popup completion"), p.suggestions),
            ];

            let label_col_w = [&font_lbl, sb_lbl, cur_lbl, mode_lbl]
                .iter()
                .map(|l| text.measure_width(l, UI_FONT_PX, scale, FontRole::UiRegular))
                .max()
                .unwrap_or(0)
                .max(s(178));
            let w_reset = (text.measure_width(reset_lbl, UI_FONT_PX, scale, FontRole::UiRegular) + s(20)).max(s(66));
            let ctrl_row0_w = s(34) + s(6) + s(34) + s(6) + w_reset;
            let ctrl_val_w = [&sb_val, &cur_val, &mode_val.to_string()]
                .iter()
                .map(|v| text.measure_width(v, UI_FONT_PX, scale, FontRole::UiRegular) + s(24))
                .max()
                .unwrap_or(0)
                .max(ctrl_row0_w)
                .max(s(156));
            let toggle_max_w = toggles
                .iter()
                .map(|(_, l, _)| text.measure_width(&format!("[x]  {l}"), UI_FONT_PX, scale, FontRole::UiRegular) + s(24))
                .max()
                .unwrap_or(0);
            let w_close = (text.measure_width(close_lbl, UI_FONT_PX, scale, FontRole::UiBold) + s(24)).max(s(84));
            let need_mw = (s(36) + label_col_w + s(14) + ctrl_val_w)
                .max(s(36) + toggle_max_w)
                .max(text.measure_width(title_lbl, UI_FONT_PX, scale, FontRole::UiBold) + s(36))
                .max(w_close + s(36));

            let mw = need_mw.max(s(460)).min(pw - s(24));
            let mh = s(376).min(ph - s(32));
            let mx = (pw - mw) / 2;
            let my = (ph - mh) / 2;
            let r_card = ModernTokens::radius_px(tok.r_card, mw, mh, scale);
            draw_card(surf, mx, my, mw, mh, scale, tok);
            stroke_rounded_rect(surf, mx, my, mw, mh, r_card, bw, tok.border_strong);

            surf.draw_text(text, mx + s(18), my + s(16) + ub_asc, mx + mw - s(18), title_lbl, UI_FONT_PX, scale, FontRole::UiBold, tok.text);
            surf.fill_rect(mx + s(12), my + s(42), mw - s(24), bw, tok.border);

            let mut y = my + s(54);
            let rh = s(28);
            let step = s(34);
            let lx = mx + s(18);
            let rx = (lx + label_col_w + s(14)).min(mx + mw - s(18) - ctrl_val_w.min(mw - s(180)));
            let rbtn_w = (mx + mw - s(18) - rx).min(ctrl_val_w).max(s(120));

            // Font size
            surf.draw_text(text, lx, y + (rh - ui_lh) / 2 + ui_asc, rx - s(6), &font_lbl, UI_FONT_PX, scale, FontRole::UiRegular, tok.text);
            draw_btn(surf, text, overlay_hits, "pref:font_dec", "-", rx, y, s(34), rh, false);
            draw_btn(surf, text, overlay_hits, "pref:font_inc", "+", rx + s(40), y, s(34), rh, false);
            draw_btn(surf, text, overlay_hits, "pref:font_reset", reset_lbl, rx + s(80), y, (rbtn_w - s(80)).max(w_reset), rh, false);
            y += step;

            // Scrollback
            surf.draw_text(text, lx, y + (rh - ui_lh) / 2 + ui_asc, rx - s(6), sb_lbl, UI_FONT_PX, scale, FontRole::UiRegular, tok.text);
            draw_btn(surf, text, overlay_hits, "pref:scrollback", &sb_val, rx, y, rbtn_w, rh, false);
            y += step;

            // Cursor shape
            surf.draw_text(text, lx, y + (rh - ui_lh) / 2 + ui_asc, rx - s(6), cur_lbl, UI_FONT_PX, scale, FontRole::UiRegular, tok.text);
            draw_btn(surf, text, overlay_hits, "pref:cursor", &cur_val, rx, y, rbtn_w, rh, false);
            y += step;

            // Mode
            surf.draw_text(text, lx, y + (rh - ui_lh) / 2 + ui_asc, rx - s(6), mode_lbl, UI_FONT_PX, scale, FontRole::UiRegular, tok.text);
            draw_btn(surf, text, overlay_hits, "pref:mode", mode_val, rx, y, rbtn_w, rh, false);
            y += step + s(4);

            // Boolean toggles
            for (id, label, on) in toggles {
                let full_txt = format!("{}  {label}", if on { "[x]" } else { "[ ]" });
                let txt = text.elide_right(&full_txt, mw - s(48), UI_FONT_PX, scale, FontRole::UiRegular);
                draw_btn(surf, text, overlay_hits, id, &txt, lx, y, mw - s(36), s(26), false);
                y += s(30);
            }

            let by = my + mh - s(44);
            draw_btn(surf, text, overlay_hits, "modal:cancel", close_lbl, mx + mw - s(18) - w_close, by, w_close, s(28), true);
        }
        TermModal::About => {
            let title_lbl = i18n::tr("NFUA Terminal");
            let sub_lbl = i18n::tr("Version 1.0 — Pure-Rust X11 MIT-SHM Terminal");
            let bullets = [
                i18n::tr("• TrueColor VT100/xterm emulator with tabs & splits"),
                i18n::tr("• Easy Mode (Ctrl+C copy/SIGINT, Ctrl+V safe paste)"),
                i18n::tr("• Local command suggestions & interactive popup (Ctrl+Space)"),
                i18n::tr("• Drag-and-drop file path insertion & zero-flicker rendering"),
            ];
            let ok_lbl = i18n::tr("OK");
            let w_ok = (text.measure_width(ok_lbl, UI_FONT_PX, scale, FontRole::UiBold) + s(24)).max(s(84));
            let hdr_need = s(70) + text.measure_width(title_lbl, UI_FONT_PX, scale, FontRole::UiBold)
                .max(text.measure_width(sub_lbl, UI_SMALL_PX, scale, FontRole::UiRegular)) + s(20);
            let bul_need = bullets
                .iter()
                .map(|b| text.measure_width(b, UI_SMALL_PX, scale, FontRole::UiRegular) + s(40))
                .max()
                .unwrap_or(0);
            let mw = hdr_need.max(bul_need).max(w_ok + s(36)).max(s(420)).min(pw - s(24));
            let mh = s(260).min(ph - s(32));
            let mx = (pw - mw) / 2;
            let my = (ph - mh) / 2;
            let r_card = ModernTokens::radius_px(tok.r_card, mw, mh, scale);
            draw_card(surf, mx, my, mw, mh, scale, tok);
            stroke_rounded_rect(surf, mx, my, mw, mh, r_card, bw, tok.border_strong);

            // Strict 90-degree sharp-cornered 3x3 NFUA square emblem (NFUA logo rule #1: rx=0!)
            let ex = mx + s(20);
            let ey = my + s(20);
            let sq = s(10);
            let gap = s(3);
            for gy in 0..3 {
                for gx in 0..3 {
                    surf.fill_rect(ex + gx * (sq + gap), ey + gy * (sq + gap), sq, sq, tok.accent);
                }
            }

            surf.draw_text(text, mx + s(70), my + s(22) + ub_asc, mx + mw - s(18), title_lbl, UI_FONT_PX, scale, FontRole::UiBold, tok.text);
            surf.draw_text(text, mx + s(70), my + s(22) + ub_lh + s(4) + sm_asc, mx + mw - s(18), sub_lbl, UI_SMALL_PX, scale, FontRole::UiRegular, tok.muted);

            let mut y = my + s(78);
            for b in bullets {
                let shown = text.elide_right(b, mw - s(40), UI_SMALL_PX, scale, FontRole::UiRegular);
                surf.draw_text(text, mx + s(20), y + sm_asc, mx + mw - s(20), &shown, UI_SMALL_PX, scale, FontRole::UiRegular, tok.text);
                y += sm_lh + s(6);
            }

            let by = my + mh - s(44);
            draw_btn(surf, text, overlay_hits, "modal:cancel", ok_lbl, mx + mw - s(18) - w_ok, by, w_ok, s(28), true);
        }
    }

    // Catch-all backdrop hit so clicks outside modal card do not hit underlying panes
    overlay_hits.push(HitRect {
        id: "modal:backdrop".into(),
        x: 0,
        y: 0,
        w: pw,
        h: ph,
    });
}

/// Scrollbar thumb length: proportional to the visible share, at least `min_h` but never
/// longer than the track. Uses `clamp_len` so a tiny split pane (track shorter than the
/// 48 px minimum at 200 %) cannot hit `clamp(min > max)` and panic.
fn scrollbar_thumb_h(sb_max: usize, vis_rows: usize, total_lines: usize, inner_h: i32, min_h: i32) -> i32 {
    if sb_max == 0 {
        return inner_h;
    }
    let prop = ((vis_rows as f32) / (total_lines.max(1) as f32)) * (inner_h as f32);
    nfua_common_rs::scrollbar::clamp_len(prop.round() as i32, min_h, inner_h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scrollbar_thumb_never_panics_on_tiny_panes() {
        // 16 px track (tiny split pane) with a 48 px minimum at 200 %: capped, no panic.
        assert_eq!(scrollbar_thumb_h(500, 4, 504, 16, 48), 16);
        assert_eq!(scrollbar_thumb_h(0, 4, 4, 16, 48), 16);
        assert_eq!(scrollbar_thumb_h(10, 20, 30, 300, 48), 200);
        assert_eq!(scrollbar_thumb_h(100_000, 20, 100_020, 300, 48), 48);
        assert!(scrollbar_thumb_h(5, 0, 0, 0, 48) >= 0);
    }

    #[test]
    fn test_only_ascii_glyphs_share_a_text_run() {
        assert!(run_cell_batchable('a'));
        assert!(run_cell_batchable(' '));
        assert!(run_cell_batchable('~'));
        // Box drawing, Cyrillic, symbols and wide glyphs are placed cell by cell so a
        // fallback font with another advance can never push later columns off the grid.
        for ch in ['─', '┌', 'ї', '✓', '日', '😀'] {
            assert!(!run_cell_batchable(ch), "{ch} must be drawn at its own cell");
        }
        assert!(!run_cell_batchable(WIDE_SPACER));
    }
}
