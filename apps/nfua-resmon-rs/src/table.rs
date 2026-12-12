//! Sortable, checkable, scrollable table widget and collapsible accordion section
//! matching `nfua_resmon/ui/table.py` pixel-for-pixel at 100%–200% HiDPI.

use std::collections::HashSet;

use nfua_common_rs::i18n;
use nfua_common_rs::scrollbar::{HScrollbar, VScrollbar};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::graph::{draw_text_clipped_vcenter, ClipRect};
use crate::palette::{ColorKey, Palette, Rgb};

#[derive(Debug, Clone)]
pub enum SortVal {
    None,
    Num(f64),
    Text(String),
}

impl SortVal {
    pub fn cmp_val(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::None, Self::None) => std::cmp::Ordering::Equal,
            (Self::None, _) => std::cmp::Ordering::Less,
            (_, Self::None) => std::cmp::Ordering::Greater,
            (Self::Num(a), Self::Num(b)) => a.total_cmp(b),
            (Self::Num(_), Self::Text(_)) => std::cmp::Ordering::Less,
            (Self::Text(_), Self::Num(_)) => std::cmp::Ordering::Greater,
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowDim {
    Normal,
    Ended,
    Suspended,
}

#[derive(Debug, Clone)]
pub struct ColDef {
    pub title: &'static str,
    pub right: bool,
    pub default_width: i32, // logical px
    pub width_px: i32,      // current physical px
}

impl ColDef {
    pub fn new(title: &'static str, right: bool, default_width: i32) -> Self {
        Self {
            title,
            right,
            default_width,
            width_px: default_width,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TableRow {
    pub key: String,
    pub pid: Option<u32>,
    pub start: Option<u64>,
    pub cells: Vec<String>,
    pub sort_vals: Vec<SortVal>,
    pub dim: RowDim,
}

#[derive(Debug, Clone)]
pub struct HeaderPart {
    pub color: Option<ColorKey>,
    pub text: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
    pub fn to_clip(self) -> ClipRect {
        ClipRect {
            x: self.x,
            y: self.y,
            w: self.w,
            h: self.h,
        }
    }
}

pub struct TableState {
    pub cols: Vec<ColDef>,
    pub rows: Vec<TableRow>,
    pub checkable: bool,
    pub sort_col: usize,
    pub sort_desc: bool,
    pub selected_key: Option<String>,
    pub scroll_y: i32, // rows offset (in physical pixels)
    pub scroll_x: i32, // horizontal pixels
    pub widths_initialized: bool,
    // Layout rects cached on paint for hit-testing
    pub rect: Rect,
    pub header_rect: Rect,
    pub body_rect: Rect,
    pub vscroll_rect: Rect,
    pub vthumb_rect: Rect,
    pub hscroll_rect: Rect,
    pub hthumb_rect: Rect,
    pub vscroll: Option<VScrollbar>,
    pub hscroll: Option<HScrollbar>,
    pub vscroll_dragging: bool,
    pub hscroll_dragging: bool,
    pub has_vscroll: bool,
    pub has_hscroll: bool,
}

impl TableState {
    pub fn new(cols: Vec<ColDef>, checkable: bool, sort_col: usize, sort_desc: bool) -> Self {
        Self {
            cols,
            rows: Vec::new(),
            checkable,
            sort_col,
            sort_desc,
            selected_key: None,
            scroll_y: 0,
            scroll_x: 0,
            widths_initialized: false,
            rect: Rect::default(),
            header_rect: Rect::default(),
            body_rect: Rect::default(),
            vscroll_rect: Rect::default(),
            vthumb_rect: Rect::default(),
            hscroll_rect: Rect::default(),
            hthumb_rect: Rect::default(),
            vscroll: None,
            hscroll: None,
            vscroll_dragging: false,
            hscroll_dragging: false,
            has_vscroll: false,
            has_hscroll: false,
        }
    }

    pub fn init_widths(&mut self, text: &mut TextEngine, scale: f32) {
        if self.widths_initialized {
            return;
        }
        let px = |v: i32| ((v as f32) * scale).round() as i32;
        for col in &mut self.cols {
            let tw = text.measure_width(i18n::tr(col.title), 12.0, scale, FontRole::UiRegular) + px(26);
            col.width_px = px(col.default_width).max(tw);
        }
        self.widths_initialized = true;
    }

    pub fn set_rows(&mut self, mut rows: Vec<TableRow>, ticked: &HashSet<(u32, u64)>) {
        let sc = self.sort_col;
        let desc = self.sort_desc;
        rows.sort_by(|a, b| {
            let ord = match (a.sort_vals.get(sc), b.sort_vals.get(sc)) {
                (Some(va), Some(vb)) => va.cmp_val(vb),
                _ => std::cmp::Ordering::Equal,
            };
            let ord = if desc { ord.reverse() } else { ord };
            ord.then_with(|| a.key.cmp(&b.key))
        });
        if self.checkable && !ticked.is_empty() {
            rows.sort_by_key(|r| {
                let is_t = match (r.pid, r.start) {
                    (Some(p), Some(s)) => ticked.contains(&(p, s)),
                    _ => false,
                };
                !is_t
            });
        }
        self.rows = rows;
    }

    pub fn toggle_sort(&mut self, col: usize, ticked: &HashSet<(u32, u64)>) {
        if col >= self.cols.len() {
            return;
        }
        if self.sort_col == col {
            self.sort_desc = !self.sort_desc;
        } else {
            self.sort_col = col;
            self.sort_desc = self.cols[col].right;
        }
        let rows = std::mem::take(&mut self.rows);
        self.set_rows(rows, ticked);
    }

    pub fn total_cols_w(&self) -> i32 {
        self.cols.iter().map(|c| c.width_px).sum()
    }

    pub fn row_height(scale: f32) -> i32 {
        (18.0 * scale).round().max(16.0) as i32
    }

    pub fn col_header_height(scale: f32) -> i32 {
        (22.0 * scale).round().max(18.0) as i32
    }

    pub fn selected_index(&self) -> Option<usize> {
        let key = self.selected_key.as_deref()?;
        self.rows.iter().position(|r| r.key == key)
    }

    pub fn selected_row(&self) -> Option<&TableRow> {
        self.selected_index().and_then(|i| self.rows.get(i))
    }

    pub fn select_index(&mut self, idx: usize, scale: f32) {
        if let Some(r) = self.rows.get(idx) {
            self.selected_key = Some(r.key.clone());
            self.ensure_row_visible(idx, scale);
        }
    }

    pub fn ensure_row_visible(&mut self, idx: usize, scale: f32) {
        let rh = Self::row_height(scale);
        let top = idx as i32 * rh;
        let bot = top + rh;
        let vis_h = self.body_rect.h.max(rh);
        if top < self.scroll_y {
            self.scroll_y = top;
        } else if bot > self.scroll_y + vis_h {
            self.scroll_y = (bot - vis_h).max(0);
        }
    }

    pub fn move_selection(&mut self, delta: i32, scale: f32) {
        if self.rows.is_empty() {
            return;
        }
        let cur = self.selected_index().map(|i| i as i32).unwrap_or(-1);
        let next = (cur + delta).clamp(0, self.rows.len() as i32 - 1) as usize;
        self.select_index(next, scale);
    }

    pub fn clamp_scroll(&mut self, scale: f32) {
        let rh = Self::row_height(scale);
        let content_h = self.rows.len() as i32 * rh;
        let max_y = (content_h - self.body_rect.h).max(0);
        self.scroll_y = self.scroll_y.clamp(0, max_y);

        let content_w = self.total_cols_w();
        let max_x = (content_w - self.body_rect.w).max(0);
        self.scroll_x = self.scroll_x.clamp(0, max_x);
    }

    /// Hit-test column divider near `mx` in header; returns `Some(col_idx)` if within ±4px.
    pub fn hit_col_divider(&self, mx: i32, my: i32, scale: f32) -> Option<usize> {
        if !self.header_rect.contains(mx, my) {
            return None;
        }
        let tol = (4.0 * scale).round().max(3.0) as i32;
        let mut cx = self.header_rect.x - self.scroll_x;
        for (i, c) in self.cols.iter().enumerate() {
            cx += c.width_px;
            if (mx - cx).abs() <= tol {
                return Some(i);
            }
        }
        None
    }

    /// Hit-test column header click -> column index.
    pub fn hit_col_header(&self, mx: i32, my: i32) -> Option<usize> {
        if !self.header_rect.contains(mx, my) {
            return None;
        }
        let mut cx = self.header_rect.x - self.scroll_x;
        for (i, c) in self.cols.iter().enumerate() {
            if mx >= cx && mx < cx + c.width_px {
                return Some(i);
            }
            cx += c.width_px;
        }
        None
    }

    /// Hit-test body click -> `(row_index, clicked_checkbox)`.
    pub fn hit_body_row(&self, mx: i32, my: i32, scale: f32) -> Option<(usize, bool)> {
        if !self.body_rect.contains(mx, my) {
            return None;
        }
        let rh = Self::row_height(scale);
        let row_idx = ((my - self.body_rect.y + self.scroll_y) / rh) as usize;
        if row_idx >= self.rows.len() {
            return None;
        }
        let pad = (rh / 6).max(2);
        let box_sz = rh - 2 * pad;
        let col0_x = self.body_rect.x - self.scroll_x;
        let on_checkbox = self.checkable && mx >= col0_x && mx <= col0_x + box_sz + 2 * pad;
        Some((row_idx, on_checkbox))
    }

    /// Render the table inside `rect`.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        rect: Rect,
        ticked: &HashSet<(u32, u64)>,
        focused: bool,
        hover_pos: (i32, i32),
    ) {
        self.init_widths(text, scale);
        self.rect = rect;
        if rect.w < 4 || rect.h < 4 {
            return;
        }
        let px = |v: i32| ((v as f32) * scale).round() as i32;
        let b = px(1).max(1);
        let sb = px(17).max(12);
        let hh = Self::col_header_height(scale);
        let rh = Self::row_height(scale);

        // Outer border & background
        surf.fill_rect(rect.x, rect.y, rect.w, rect.h, pal.table);
        surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, b, pal.border);

        let ix = rect.x + b;
        let iy = rect.y + b;
        let iw = (rect.w - 2 * b).max(0);
        let ih = (rect.h - 2 * b).max(0);

        // Determine scrollbars
        let total_w = self.total_cols_w();
        let total_h = self.rows.len() as i32 * rh;
        let mut need_v = total_h > (ih - hh).max(0);
        let mut need_h = total_w > if need_v { iw - sb } else { iw };
        if need_h && !need_v {
            need_v = total_h > (ih - hh - sb).max(0);
        }
        if need_v && !need_h {
            need_h = total_w > (iw - sb).max(0);
        }
        self.has_vscroll = need_v && iw > sb * 2 && ih > hh + sb;
        self.has_hscroll = need_h && ih > hh + sb * 2 && iw > sb;

        let vp_w = if self.has_vscroll { (iw - sb).max(0) } else { iw };
        let vp_h = (ih - hh - if self.has_hscroll { sb } else { 0 }).max(0);

        self.header_rect = Rect { x: ix, y: iy, w: vp_w, h: hh.min(ih) };
        self.body_rect = Rect { x: ix, y: iy + hh, w: vp_w, h: vp_h };
        self.clamp_scroll(scale);

        // Column headers
        let hclip = self.header_rect.to_clip();
        surf.fill_rect(self.header_rect.x, self.header_rect.y, self.header_rect.w, self.header_rect.h, pal.col_header);
        if self.has_vscroll {
            surf.fill_rect(ix + vp_w, iy, sb, hh.min(ih), pal.col_header);
        }
        let mut cx = ix - self.scroll_x;
        let pad_l = px(5);
        let pad_r = px(14);
        for (ci, col) in self.cols.iter().enumerate() {
            let cw = col.width_px;
            if cx + cw > ix && cx < ix + vp_w {
                let cell_clip = Rect { x: cx, y: iy, w: cw, h: hh }.to_clip().intersect(hclip);
                let avail_w = (cw - pad_l - pad_r).max(0);
                let title_tr = i18n::tr(col.title);
                let elided = text.elide_right(title_tr, avail_w, 12.0, scale, FontRole::UiRegular);
                let tw = text.measure_width(&elided, 12.0, scale, FontRole::UiRegular);
                let tx = if col.right {
                    cx + cw - pad_r - tw
                } else {
                    cx + pad_l
                };
                draw_text_clipped_vcenter(
                    surf,
                    text,
                    tx,
                    iy,
                    hh,
                    cell_clip,
                    &elided,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                // Sort indicator triangle on right edge of sorted column
                if ci == self.sort_col && cw > px(16) {
                    let ax = cx + cw - px(7);
                    let ay = iy + hh / 2;
                    let sz = px(3).max(2);
                    draw_triangle(surf, ax, ay, sz, self.sort_desc, pal.text_dim, cell_clip);
                }
                // Right column divider
                let div_x = cx + cw - b;
                if div_x >= ix && div_x < ix + vp_w {
                    surf.fill_rect(div_x, iy, b, hh.min(ih), pal.header_line);
                }
            }
            cx += cw;
        }
        // Bottom header line
        if iy + hh - b >= iy && iy + hh <= iy + ih {
            surf.fill_rect(ix, iy + hh - b, iw, b, pal.line);
        }

        // Visible rows
        if vp_w > 0 && vp_h > 0 {
            let bclip = self.body_rect.to_clip();
            let first_row = (self.scroll_y / rh).max(0) as usize;
            let visible_count = (vp_h / rh) as usize + 2;
            let last_row = (first_row + visible_count).min(self.rows.len());
            let pad = (rh / 6).max(2);
            let box_sz = rh - 2 * pad;

            for r_idx in first_row..last_row {
                let row = &self.rows[r_idx];
                let ry = self.body_rect.y + (r_idx as i32) * rh - self.scroll_y;
                if ry + rh <= self.body_rect.y || ry >= self.body_rect.y + vp_h {
                    continue;
                }
                let row_clip = Rect { x: self.body_rect.x, y: ry, w: vp_w, h: rh }
                    .to_clip()
                    .intersect(bclip);
                let is_sel = self.selected_key.as_deref() == Some(row.key.as_str());
                let on_blue = is_sel && focused;
                let fg = if is_sel {
                    let bg = if focused { pal.row_sel } else { pal.selected_inactive };
                    surf.fill_rect(row_clip.x, row_clip.y, row_clip.w, row_clip.h, bg);
                    if focused { pal.row_sel_text } else { pal.table_text }
                } else {
                    match row.dim {
                        RowDim::Ended => pal.ended,
                        RowDim::Suspended => pal.suspended,
                        RowDim::Normal => pal.table_text,
                    }
                };

                let is_ticked = match (row.pid, row.start) {
                    (Some(p), Some(s)) => ticked.contains(&(p, s)),
                    _ => false,
                };

                let mut rx = ix - self.scroll_x;
                for (ci, col) in self.cols.iter().enumerate() {
                    let cw = col.width_px;
                    if rx + cw > ix && rx < ix + vp_w {
                        let cell_clip = Rect { x: rx, y: ry, w: cw, h: rh }
                            .to_clip()
                            .intersect(row_clip);
                        let mut tx = rx + pad;
                        if self.checkable && ci == 0 {
                            let bx = tx;
                            let by = ry + (rh - box_sz) / 2;
                            draw_checkbox(surf, bx, by, box_sz, scale, is_ticked, on_blue, pal, cell_clip);
                            tx += box_sz + pad;
                        }
                        if let Some(cell_text) = row.cells.get(ci) {
                            if !cell_text.is_empty() {
                                let avail = (rx + cw - tx - pad).max(0);
                                let drawn = text.elide_right(cell_text, avail, 12.0, scale, FontRole::UiRegular);
                                let draw_x = if col.right {
                                    let tw = text.measure_width(&drawn, 12.0, scale, FontRole::UiRegular);
                                    (rx + cw - pad - tw).max(tx)
                                } else {
                                    tx
                                };
                                draw_text_clipped_vcenter(
                                    surf,
                                    text,
                                    draw_x,
                                    ry,
                                    rh,
                                    cell_clip,
                                    &drawn,
                                    12.0,
                                    scale,
                                    FontRole::UiRegular,
                                    fg,
                                );
                            }
                        }
                    }
                    rx += cw;
                }
            }
        }

        // Vertical scrollbar
        let min_hit = (14.0 * scale).round() as i32;
        if self.has_vscroll {
            let sx = ix + vp_w;
            let sy = iy + hh;
            let sh = vp_h;
            self.vscroll_rect = Rect { x: sx, y: sy, w: sb, h: sh };
            let min_thumb = px(24).max(16);
            self.vscroll = VScrollbar::compute(
                sx,
                sy,
                sb,
                sh,
                vp_h,
                total_h,
                self.scroll_y,
                min_thumb,
                min_hit,
            );
            if let Some(vsb) = self.vscroll {
                surf.fill_rect(sx, sy, sb, sh, pal.scroll_track);
                let m = px(1).max(1);
                self.vthumb_rect = Rect {
                    x: sx + m,
                    y: vsb.thumb_y,
                    w: (sb - 2 * m).max(2),
                    h: vsb.thumb_h,
                };
                let active = self.vscroll_dragging || vsb.hit_track(hover_pos.0, hover_pos.1);
                let col = if active {
                    pal.scroll_handle_hover
                } else {
                    pal.scroll_handle
                };
                surf.fill_rect(
                    self.vthumb_rect.x,
                    self.vthumb_rect.y,
                    self.vthumb_rect.w,
                    self.vthumb_rect.h,
                    col,
                );
            } else {
                self.vthumb_rect = Rect::default();
            }
        } else {
            self.vscroll = None;
            self.vscroll_rect = Rect::default();
            self.vthumb_rect = Rect::default();
        }

        // Horizontal scrollbar
        if self.has_hscroll {
            let sx = ix;
            let sy = iy + hh + vp_h;
            let sw = vp_w;
            self.hscroll_rect = Rect { x: sx, y: sy, w: sw, h: sb };
            let min_thumb = px(24).max(16);
            self.hscroll = HScrollbar::compute(
                sx,
                sy,
                sw,
                sb,
                vp_w,
                total_w,
                self.scroll_x,
                min_thumb,
                min_hit,
            );
            if let Some(hsb) = self.hscroll {
                surf.fill_rect(sx, sy, sw, sb, pal.scroll_track);
                let m = px(1).max(1);
                self.hthumb_rect = Rect {
                    x: hsb.thumb_x,
                    y: sy + m,
                    w: hsb.thumb_w,
                    h: (sb - 2 * m).max(2),
                };
                let active = self.hscroll_dragging || hsb.hit_track(hover_pos.0, hover_pos.1);
                let col = if active {
                    pal.scroll_handle_hover
                } else {
                    pal.scroll_handle
                };
                surf.fill_rect(
                    self.hthumb_rect.x,
                    self.hthumb_rect.y,
                    self.hthumb_rect.w,
                    self.hthumb_rect.h,
                    col,
                );
                if self.has_vscroll {
                    surf.fill_rect(ix + vp_w, sy, sb, sb, pal.scroll_track);
                }
            } else {
                self.hthumb_rect = Rect::default();
            }
        } else {
            self.hscroll = None;
            self.hscroll_rect = Rect::default();
            self.hthumb_rect = Rect::default();
        }
    }
}

/// Draw crisp filled upward (`!down`) or downward (`down`) triangle centered at `(cx, cy)`.
pub fn draw_triangle(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    half: i32,
    down: bool,
    rgb: Rgb,
    clip: ClipRect,
) {
    let h = half.max(2);
    for dy in 0..=h {
        let span = if down { h - dy } else { dy };
        let y = cy - h / 2 + dy;
        let x0 = (cx - span).max(clip.x);
        let x1 = (cx + span + 1).min(clip.x1());
        if y >= clip.y && y < clip.y1() && x0 < x1 {
            surf.fill_rect(x0, y, x1 - x0, 1, rgb);
        }
    }
}

/// Draw crisp filled right-pointing chevron centered at `(cx, cy)`.
pub fn draw_right_chevron(surf: &mut ShmSurface, cx: i32, cy: i32, half: i32, rgb: Rgb, clip: ClipRect) {
    let h = half.max(2);
    for dx in 0..=h {
        let span = h - dx;
        let x = cx - h / 2 + dx;
        let y0 = (cy - span).max(clip.y);
        let y1 = (cy + span + 1).min(clip.y1());
        if x >= clip.x && x < clip.x1() && y0 < y1 {
            surf.fill_rect(x, y0, 1, y1 - y0, rgb);
        }
    }
}

/// Draw crisp square checkbox matching `tick-boxes-dark.png` & `tick-boxes-light.png`.
#[allow(clippy::too_many_arguments)]
fn draw_checkbox(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    scale: f32,
    checked: bool,
    on_blue: bool,
    pal: &Palette,
    clip: ClipRect,
) {
    let r = ClipRect { x, y, w: sz, h: sz }.intersect(clip);
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let border_col = if on_blue {
        pal.row_sel_text
    } else if checked {
        pal.accent
    } else {
        pal.box_border
    };
    if checked {
        surf.fill_rect(r.x, r.y, r.w, r.h, pal.accent);
        if on_blue {
            // Crisp white outer outline around accent fill on focused blue row
            let top = ClipRect { x, y, w: sz, h: bw }.intersect(clip);
            let bot = ClipRect { x, y: y + sz - bw, w: sz, h: bw }.intersect(clip);
            let lft = ClipRect { x, y, w: bw, h: sz }.intersect(clip);
            let rgt = ClipRect { x: x + sz - bw, y, w: bw, h: sz }.intersect(clip);
            for e in [top, bot, lft, rgt] {
                if e.w > 0 && e.h > 0 {
                    surf.fill_rect(e.x, e.y, e.w, e.h, pal.row_sel_text);
                }
            }
        }
        // Crisp checkmark inside box
        let thick = scale.round().max(1.0) as i32;
        let x1 = x + sz * 22 / 100;
        let y1 = y + sz * 52 / 100;
        let x2 = x + sz * 43 / 100;
        let y2 = y + sz * 73 / 100;
        let x3 = x + sz * 80 / 100;
        let y3 = y + sz * 28 / 100;
        draw_check_seg(surf, x1, y1, x2, y2, thick, pal.on_accent, clip);
        draw_check_seg(surf, x2, y2, x3, y3, thick, pal.on_accent, clip);
    } else {
        if !on_blue {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.box_bg);
        }
        let top = ClipRect { x, y, w: sz, h: bw }.intersect(clip);
        let bot = ClipRect { x, y: y + sz - bw, w: sz, h: bw }.intersect(clip);
        let lft = ClipRect { x, y, w: bw, h: sz }.intersect(clip);
        let rgt = ClipRect { x: x + sz - bw, y, w: bw, h: sz }.intersect(clip);
        for e in [top, bot, lft, rgt] {
            if e.w > 0 && e.h > 0 {
                surf.fill_rect(e.x, e.y, e.w, e.h, border_col);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_check_seg(
    surf: &mut ShmSurface,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    thick: i32,
    rgb: Rgb,
    clip: ClipRect,
) {
    let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
    for i in 0..=steps {
        let px = x0 + (x1 - x0) * i / steps;
        let py = y0 + (y1 - y0) * i / steps;
        let r = ClipRect {
            x: px - thick / 2,
            y: py - thick / 2,
            w: thick,
            h: thick,
        }
        .intersect(clip);
        if r.w > 0 && r.h > 0 {
            surf.fill_rect(r.x, r.y, r.w, r.h, rgb);
        }
    }
}

/// Render a collapsible section header bar (`24px` logical height) matching `table.Header`.
#[allow(clippy::too_many_arguments)]
pub fn render_section_header(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    rect: Rect,
    title: &str,
    open: bool,
    hover: bool,
    parts: &[HeaderPart],
) {
    if rect.w <= 0 || rect.h <= 0 {
        return;
    }
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let clip = rect.to_clip();
    surf.fill_rect(
        rect.x,
        rect.y,
        rect.w,
        rect.h,
        if hover { pal.header_bar_hover } else { pal.header_bar },
    );
    let b = px(1).max(1);
    surf.fill_rect(rect.x, rect.y + rect.h - b, rect.w, b, pal.header_line);

    let cx = rect.x + px(12);
    let cy = rect.y + rect.h / 2;
    let chev = px(4).max(3);
    if open {
        draw_triangle(surf, cx, cy, chev, true, pal.chevron, clip);
    } else {
        draw_right_chevron(surf, cx, cy, chev, pal.chevron, clip);
    }

    let mut x = rect.x + px(24);
    let tw = text.measure_width(title, 12.0, scale, FontRole::UiBold);
    draw_text_clipped_vcenter(
        surf,
        text,
        x,
        rect.y,
        rect.h,
        clip,
        title,
        12.0,
        scale,
        FontRole::UiBold,
        pal.header_text,
    );
    x += tw + px(24);

    for part in parts {
        if x > rect.x + rect.w - px(20) {
            break;
        }
        if let Some(ck) = part.color {
            let sq = px(9).max(5);
            surf.fill_rect(x, rect.y + (rect.h - sq) / 2, sq, sq, pal.color(ck));
            x += sq + px(5);
        }
        let room = (rect.x + rect.w - x - px(6)).max(0);
        let elided = text.elide_right(&part.text, room, 12.0, scale, FontRole::UiRegular);
        let pw = text.measure_width(&elided, 12.0, scale, FontRole::UiRegular);
        draw_text_clipped_vcenter(
            surf,
            text,
            x,
            rect.y,
            rect.h,
            ClipRect { x, y: rect.y, w: room + px(2), h: rect.h }.intersect(clip),
            &elided,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.header_dim,
        );
        x += pw.min(room) + px(18);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_row(pid: u32, image: &str, cpu: f64) -> TableRow {
        TableRow {
            key: format!("{pid}:100"),
            pid: Some(pid),
            start: Some(100),
            cells: vec![image.into(), pid.to_string(), format!("{cpu:.2}")],
            sort_vals: vec![
                SortVal::Text(image.to_lowercase()),
                SortVal::Num(pid as f64),
                SortVal::Num(cpu),
            ],
            dim: RowDim::Normal,
        }
    }

    #[test]
    fn test_table_sort_and_ticked_pinning() {
        let mut t = TableState::new(
            vec![
                ColDef::new("Image", false, 150),
                ColDef::new("PID", true, 60),
                ColDef::new("Average CPU", true, 86),
            ],
            true,
            2,
            true,
        );
        let mut ticked = HashSet::new();
        ticked.insert((3, 100));
        t.set_rows(
            vec![
                mk_row(1, "alpha", 12.0),
                mk_row(2, "beta", 5.0),
                mk_row(3, "gamma", 0.5),
            ],
            &ticked,
        );
        // Ticked PID 3 stays pinned at top despite lowest CPU; remaining sorted DESC
        assert_eq!(t.rows[0].pid, Some(3));
        assert_eq!(t.rows[1].pid, Some(1));
        assert_eq!(t.rows[2].pid, Some(2));

        // Toggle sort on col 2 -> ascending for unticked, ticked still pinned first
        t.toggle_sort(2, &ticked);
        assert_eq!(t.rows[0].pid, Some(3));
        assert_eq!(t.rows[1].pid, Some(2));
        assert_eq!(t.rows[2].pid, Some(1));

        // Selection movement
        t.body_rect = Rect { x: 0, y: 40, w: 400, h: 200 };
        t.move_selection(1, 2.0);
        assert_eq!(t.selected_index(), Some(0));
        t.move_selection(1, 2.0);
        assert_eq!(t.selected_index(), Some(1));
        t.move_selection(-5, 2.0);
        assert_eq!(t.selected_index(), Some(0));
    }

    #[test]
    fn test_hit_body_checkbox_vs_row() {
        let mut t = TableState::new(
            vec![ColDef::new("Image", false, 150), ColDef::new("PID", true, 60)],
            true,
            0,
            false,
        );
        t.body_rect = Rect { x: 10, y: 50, w: 300, h: 200 };
        t.set_rows(vec![mk_row(10, "worker", 1.0)], &HashSet::new());
        // Click inside checkbox region on row 0 at 200% scale (row_h=36, pad=6, box=24 -> x in [10..46])
        assert_eq!(t.hit_body_row(22, 62, 2.0), Some((0, true)));
        // Click on text part of row 0 -> selects without ticking
        assert_eq!(t.hit_body_row(120, 62, 2.0), Some((0, false)));
        // Click below last row -> None
        assert_eq!(t.hit_body_row(120, 120, 2.0), None);
    }
}
