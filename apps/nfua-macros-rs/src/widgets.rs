//! Reusable 200% HiDPI **Code C / C6 — Titanium Neon** native X11 widgets for
//! `nfua-macros-rs` (zero flicker MIT-SHM), powered by `nfua_common_rs::modern_ui`.

use crate::theme_ui::{Palette, Rgb};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT,
    XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use std::time::Duration;
use x11rb::protocol::xproto::{KeyButMask, KeyPressEvent, Window};
use x11rb::rust_connection::RustConnection;

const XK_BACKSPACE: u32 = 0xff08;

/// Convenience wrapper for `ShmSurface::draw_text` clipping to surface width.
#[allow(clippy::too_many_arguments)]
pub fn draw_text(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    s: &str,
    x: i32,
    baseline_y: i32,
    lpx: f32,
    scale: f32,
    role: FontRole,
    rgb: Rgb,
) {
    let clip_x = surf.width() as i32;
    surf.draw_text(text_eng, x, baseline_y, clip_x, s, lpx, scale, role, rgb);
}

pub const UI_LPX: f32 = 12.0; // ~9pt at 96 DPI
pub const TITLE_LPX: f32 = 16.0;
pub const CHIP_LPX: f32 = 11.3; // ~8.5pt
pub const BADGE_LPX: f32 = 10.8;
/// Horizontal text padding on each side of a `draw_button` label (logical px).
pub const BTN_PAD_LPX: f32 = 8.0;

/// Width a template-variable chip needs so `draw_button` shows `{var}` without eliding it.
pub fn chip_width(text: &mut TextEngine, var: &str, scale: f32) -> i32 {
    let tok = format!("{{{var}}}");
    text.measure_width(&tok, CHIP_LPX, scale, FontRole::Mono) + sc(BTN_PAD_LPX, scale) * 2 + sc(4.0, scale)
}

/// Lay out the `Insert:` label + one chip per template variable on a single row starting at
/// `x0`. Shared by the snippet editor and the macro step editor so both size chips the same.
pub fn chip_row(
    text: &mut TextEngine,
    vars: &[&str],
    x0: i32,
    y: i32,
    scale: f32,
) -> Vec<(String, UiRect)> {
    let mut cx = x0
        + text.measure_width(i18n::tr("Insert:"), UI_LPX, scale, FontRole::UiRegular)
        + sc(8.0, scale);
    let chip_h = sc(26.0, scale);
    let mut chips = Vec::new();
    for &v in vars {
        let cw = chip_width(text, v, scale);
        chips.push((v.to_string(), UiRect::new(cx, y, cw, chip_h)));
        cx += cw + sc(5.0, scale);
    }
    chips
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UiRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl UiRect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

pub fn sc(val: f32, scale: f32) -> i32 {
    (val * scale).round() as i32
}

/// Draw a Code C elevated card (`r_card` radius, crisp border).
pub fn draw_panel_card(surf: &mut ShmSurface, r: UiRect, scale: f32, pal: &Palette) {
    draw_card(surf, r.x, r.y, r.w, r.h, scale, &pal.tok);
}

/// Draw an anti-aliased rounded rectangle with optional border.
#[allow(clippy::too_many_arguments)]
pub fn draw_rounded_box(
    surf: &mut ShmSurface,
    r: UiRect,
    fill: Rgb,
    border: Rgb,
    border_px: i32,
    radius_lpx: i32,
    scale: f32,
) {
    let rad = ModernTokens::radius_px(radius_lpx, r.w, r.h, scale);
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, fill);
    if border_px > 0 {
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, border_px, border);
    }
}

/// Draw a Code C full-pill button (standard, primary accent, danger, or chip).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtnStyle {
    Normal,
    Primary,
    Chip,
    Danger,
}

#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    r: UiRect,
    label: &str,
    style: BtnStyle,
    hovered: bool,
    pressed: bool,
    enabled: bool,
    scale: f32,
) {
    let b1 = sc(1.0, scale).max(1);
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, scale);
    let (fill, border_opt, fg, role, lpx) = match style {
        BtnStyle::Primary => {
            if !enabled {
                (
                    pal.tok.card2,
                    Some(pal.button_border_disabled),
                    pal.text_disabled,
                    FontRole::UiBold,
                    UI_LPX,
                )
            } else if pressed {
                (
                    pal.accent_pressed,
                    None,
                    pal.accent_text,
                    FontRole::UiBold,
                    UI_LPX,
                )
            } else if hovered {
                (
                    pal.accent_hover,
                    None,
                    pal.accent_text,
                    FontRole::UiBold,
                    UI_LPX,
                )
            } else {
                (
                    pal.accent_text_bg,
                    None,
                    pal.accent_text,
                    FontRole::UiBold,
                    UI_LPX,
                )
            }
        }
        BtnStyle::Danger => {
            if !enabled {
                (
                    pal.tok.card2,
                    Some(pal.button_border_disabled),
                    pal.text_disabled,
                    FontRole::UiRegular,
                    UI_LPX,
                )
            } else if pressed {
                (
                    pal.danger_hover,
                    None,
                    (255, 255, 255),
                    FontRole::UiBold,
                    UI_LPX,
                )
            } else if hovered {
                (
                    pal.tok.danger,
                    None,
                    (255, 255, 255),
                    FontRole::UiBold,
                    UI_LPX,
                )
            } else {
                (
                    mix_rgb(
                        pal.tok.card2,
                        pal.tok.danger,
                        if pal.light { 0.10 } else { 0.18 },
                    ),
                    Some(mix_rgb(pal.tok.border, pal.tok.danger, 0.55)),
                    pal.conflict,
                    FontRole::UiRegular,
                    UI_LPX,
                )
            }
        }
        BtnStyle::Chip => (
            if hovered { pal.selected } else { pal.chip_bg },
            Some(if hovered { pal.accent } else { pal.chip_border }),
            if hovered {
                pal.text
            } else {
                pal.pill_snippet_fg
            },
            FontRole::Mono,
            CHIP_LPX,
        ),
        BtnStyle::Normal => {
            let fill = if !enabled {
                pal.tok.card2
            } else if pressed {
                pal.pressed
            } else if hovered {
                pal.button_hover
            } else {
                pal.button
            };
            let border = if !enabled {
                pal.button_border_disabled
            } else if hovered {
                pal.button_border_hover
            } else {
                pal.button_border
            };
            let fg = if enabled { pal.text } else { pal.text_disabled };
            (fill, Some(border), fg, FontRole::UiRegular, UI_LPX)
        }
    };

    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, fill);
    if let Some(border) = border_opt {
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, b1, border);
    }

    let (asc, _desc, lh) = text.line_metrics(lpx, scale, role);
    let pad_h = sc(BTN_PAD_LPX, scale);
    let avail = (r.w - pad_h * 2).max(4);
    let shown = text.elide_right(label, avail, lpx, scale, role);
    let tw = text.measure_width(&shown, lpx, scale, role);
    let tx = r.x + (r.w - tw) / 2;
    let ty = r.y + (r.h - lh) / 2 + asc;
    draw_text(surf, text, &shown, tx, ty, lpx, scale, role, fg);
}

/// Draw a compact Code C full-pill semantic badge with optional leading status dot.
#[allow(clippy::too_many_arguments)]
pub fn draw_pill_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    y: i32,
    h: i32,
    max_w: i32,
    label: &str,
    bg: Rgb,
    fg: Rgb,
    dot: Option<Rgb>,
    scale: f32,
) -> i32 {
    let b1 = sc(1.0, scale).max(1);
    let pad_x = sc(8.0, scale);
    let dot_sz = sc(5.5, scale).max(4);
    let dot_gap = sc(5.0, scale);
    let dot_w = if dot.is_some() { dot_sz + dot_gap } else { 0 };
    let max_text_w = (max_w - pad_x * 2 - dot_w).max(8);
    let shown = text.elide_right(label, max_text_w, BADGE_LPX, scale, FontRole::UiBold);
    let tw = text.measure_width(&shown, BADGE_LPX, scale, FontRole::UiBold);
    let w = (pad_x * 2 + dot_w + tw).min(max_w).max(h);
    let rad = ModernTokens::radius_px(pal.tok.r_pill, w, h, scale);

    fill_rounded_rect(surf, x, y, w, h, rad, bg);
    let bdr = mix_rgb(bg, dot.unwrap_or(fg), 0.30);
    stroke_rounded_rect(surf, x, y, w, h, rad, b1, bdr);

    let mut tx = x + pad_x;
    if let Some(dc) = dot {
        fill_rounded_rect(surf, tx, y + (h - dot_sz) / 2, dot_sz, dot_sz, dot_sz / 2, dc);
        tx += dot_sz + dot_gap;
    }
    let (asc, _desc, lh) = text.line_metrics(BADGE_LPX, scale, FontRole::UiBold);
    draw_text(
        surf,
        text,
        &shown,
        tx,
        y + (h - lh) / 2 + asc,
        BADGE_LPX,
        scale,
        FontRole::UiBold,
        fg,
    );
    w
}

/// Draw a Code C full-pill toggle switch powered by `nfua_common_rs::modern_ui::draw_toggle_switch`.
#[allow(clippy::too_many_arguments)]
pub fn draw_toggle(
    surf: &mut ShmSurface,
    pal: &Palette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    on: bool,
    hovered: bool,
    scale: f32,
) {
    draw_toggle_switch(surf, x, y, w, h, on, &pal.tok);
    if hovered {
        let b1 = sc(1.0, scale).max(1);
        let ring = if on {
            mix_rgb(pal.accent, (255, 255, 255), 0.32)
        } else {
            mix_rgb(pal.tok.border_strong, pal.text, 0.28)
        };
        stroke_rounded_rect(surf, x, y, w, h, h / 2, b1, ring);
    }
}

/// Draw a Code C rounded dropdown combo box with right-aligned downward triangle arrow.
#[allow(clippy::too_many_arguments)]
pub fn draw_combo(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    r: UiRect,
    label: &str,
    hovered: bool,
    focused: bool,
    enabled: bool,
    scale: f32,
) {
    let b1 = sc(1.0, scale).max(1);
    let bt = if focused && enabled {
        sc(2.0, scale).max(2)
    } else {
        b1
    };
    let fill = if enabled { pal.field } else { pal.bar };
    let border = if !enabled {
        pal.button_border_disabled
    } else if focused {
        pal.field_border_focus
    } else if hovered {
        pal.field_border_hover
    } else {
        pal.field_border
    };
    let fg = if enabled {
        pal.field_text
    } else {
        pal.text_disabled
    };
    draw_rounded_box(surf, r, fill, border, bt, pal.tok.r_input, scale);

    let pad_l = sc(10.0, scale);
    let arrow_zone = sc(24.0, scale);
    let avail = (r.w - pad_l - arrow_zone).max(8);
    let shown = text.elide_right(label, avail, UI_LPX, scale, FontRole::UiRegular);
    let (asc, _desc, lh) = text.line_metrics(UI_LPX, scale, FontRole::UiRegular);
    let ty = r.y + (r.h - lh) / 2 + asc;
    draw_text(
        surf,
        text,
        &shown,
        r.x + pad_l,
        ty,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        fg,
    );

    // Crisp filled downward triangle
    let cx = r.x + r.w - sc(12.0, scale);
    let cy = r.y + r.h / 2;
    let tri_h = sc(4.0, scale).max(3);
    let tri_col = if enabled {
        if hovered {
            pal.text
        } else {
            pal.text_dim
        }
    } else {
        pal.text_disabled
    };
    for row in 0..tri_h {
        let half = tri_h - 1 - row;
        surf.fill_rect(cx - half, cy - tri_h / 2 + row, half * 2 + 1, 1, tri_col);
    }
}

/// Draw a modern Code C rounded checkbox with a crisp checkmark when checked.
#[allow(clippy::too_many_arguments)]
pub fn draw_checkbox(
    surf: &mut ShmSurface,
    pal: &Palette,
    x: i32,
    y: i32,
    size: i32,
    checked: bool,
    hovered: bool,
    enabled: bool,
    scale: f32,
) {
    let b1 = sc(1.0, scale).max(1);
    let rad = ModernTokens::radius_px(4, size, size, scale);
    if checked {
        let fill = if !enabled {
            pal.button_border_disabled
        } else if hovered {
            pal.accent_hover
        } else {
            pal.accent
        };
        fill_rounded_rect(surf, x, y, size, size, rad, fill);
        if hovered && enabled {
            stroke_rounded_rect(
                surf,
                x,
                y,
                size,
                size,
                rad,
                b1,
                mix_rgb(pal.accent, (255, 255, 255), 0.35),
            );
        }
        // Crisp scaled checkmark inside the rounded box
        let ink = if enabled {
            pal.accent_text
        } else {
            pal.text_disabled
        };
        let stroke = sc(1.8, scale).max(2);
        let p0 = (x as f32 + size as f32 * 0.22, y as f32 + size as f32 * 0.52);
        let p1 = (x as f32 + size as f32 * 0.42, y as f32 + size as f32 * 0.72);
        let p2 = (x as f32 + size as f32 * 0.78, y as f32 + size as f32 * 0.30);
        let steps1 = (size / 3).max(4);
        for i in 0..=steps1 {
            let t = i as f32 / steps1 as f32;
            let px = (p0.0 + (p1.0 - p0.0) * t).round() as i32;
            let py = (p0.1 + (p1.1 - p0.1) * t).round() as i32;
            surf.fill_rect(px - stroke / 2, py - stroke / 2, stroke, stroke, ink);
        }
        let steps2 = (size / 2).max(6);
        for i in 0..=steps2 {
            let t = i as f32 / steps2 as f32;
            let px = (p1.0 + (p2.0 - p1.0) * t).round() as i32;
            let py = (p1.1 + (p2.1 - p1.1) * t).round() as i32;
            surf.fill_rect(px - stroke / 2, py - stroke / 2, stroke, stroke, ink);
        }
    } else {
        let fill = if enabled { pal.box_bg } else { pal.bar };
        let border = if !enabled {
            pal.button_border_disabled
        } else if hovered {
            pal.accent
        } else {
            pal.box_border
        };
        fill_rounded_rect(surf, x, y, size, size, rad, fill);
        stroke_rounded_rect(surf, x, y, size, size, rad, b1, border);
    }
}

/// Draw a Code C elevated section card with a crisp accent bar & bold section header.
pub fn draw_group_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    r: UiRect,
    title: &str,
    scale: f32,
) {
    draw_panel_card(surf, r, scale, pal);
    let (asc, _desc, lh) = text.line_metrics(UI_LPX, scale, FontRole::UiBold);
    let hdr_y = r.y + sc(7.0, scale);
    let bar_w = sc(3.0, scale).max(2);
    let bar_h = (lh - sc(2.0, scale)).max(sc(10.0, scale));
    let bar_x = r.x + sc(10.0, scale);
    fill_rounded_rect(
        surf,
        bar_x,
        hdr_y + (lh - bar_h) / 2,
        bar_w,
        bar_h,
        bar_w / 2,
        pal.accent,
    );
    let title_x = bar_x + bar_w + sc(7.0, scale);
    let max_title_w = (r.x + r.w - sc(10.0, scale) - title_x).max(20);
    let shown_title = text.elide_right(title, max_title_w, UI_LPX, scale, FontRole::UiBold);
    draw_text(
        surf,
        text,
        &shown_title,
        title_x,
        hdr_y + asc,
        UI_LPX,
        scale,
        FontRole::UiBold,
        pal.text,
    );
}

/// Draw a sleek Code C floating full-pill vertical scrollbar and return its hit/drag helper.
#[allow(clippy::too_many_arguments)]
pub fn draw_vscrollbar(
    surf: &mut ShmSurface,
    pal: &Palette,
    track: UiRect,
    total_items: usize,
    visible_items: usize,
    scroll_offset: usize,
    scale: f32,
    hovered: bool,
    active: bool,
) -> Option<VScrollbar> {
    if total_items <= visible_items || track.h <= 4 {
        return None;
    }
    let pad = sc(3.0, scale).max(2);
    let inner_h = (track.h - pad * 2).max(1);
    let min_hit_w = (14.0 * scale).round() as i32;
    let sb = VScrollbar::from_counts(
        track.x,
        track.y + pad,
        track.w,
        inner_h,
        visible_items as i32,
        total_items as i32,
        scroll_offset as i32,
        sc(24.0, scale),
        min_hit_w,
    )?;
    let track_r = (track.w / 2).max(2);
    fill_rounded_rect(
        surf,
        track.x + sc(1.0, scale),
        track.y + pad,
        (track.w - sc(2.0, scale)).max(2),
        (track.h - pad * 2).max(2),
        track_r,
        pal.scroll_track,
    );
    let thumb_w = (track.w - pad * 2).max(4);
    let thumb_col = if active {
        pal.accent
    } else if hovered {
        pal.scroll_handle_hover
    } else {
        pal.scroll_handle
    };
    fill_rounded_rect(
        surf,
        track.x + (track.w - thumb_w) / 2,
        sb.thumb_y,
        thumb_w,
        sb.thumb_h,
        thumb_w / 2,
        thumb_col,
    );
    Some(sb)
}

/// Full interactive single-line or multi-line text input widget with selection & clipboard.
#[derive(Debug, Clone)]
pub struct TextInput {
    pub text: String,
    pub placeholder: String,
    pub multiline: bool,
    pub mono: bool,
    pub clear_btn: bool,
    pub enabled: bool,
    pub cursor: usize, // byte offset (always on char boundary)
    pub anchor: usize, // selection anchor byte offset
    pub scroll_x: i32,
    pub scroll_line: usize,
}

impl TextInput {
    pub fn single(placeholder: impl Into<String>, mono: bool) -> Self {
        Self {
            text: String::new(),
            placeholder: placeholder.into(),
            multiline: false,
            mono,
            clear_btn: false,
            enabled: true,
            cursor: 0,
            anchor: 0,
            scroll_x: 0,
            scroll_line: 0,
        }
    }

    pub fn multi(placeholder: impl Into<String>, mono: bool) -> Self {
        Self {
            text: String::new(),
            placeholder: placeholder.into(),
            multiline: true,
            mono,
            clear_btn: false,
            enabled: true,
            cursor: 0,
            anchor: 0,
            scroll_x: 0,
            scroll_line: 0,
        }
    }

    pub fn with_clear(mut self) -> Self {
        self.clear_btn = true;
        self
    }

    pub fn set_text(&mut self, s: impl Into<String>) {
        self.text = s.into();
        self.cursor = self.text.len();
        self.anchor = self.cursor;
        self.scroll_x = 0;
        self.scroll_line = 0;
    }

    pub fn has_selection(&self) -> bool {
        self.cursor != self.anchor
    }

    pub fn selection_range(&self) -> (usize, usize) {
        if self.cursor <= self.anchor {
            (self.cursor, self.anchor)
        } else {
            (self.anchor, self.cursor)
        }
    }

    pub fn selected_text(&self) -> &str {
        let (a, b) = self.selection_range();
        &self.text[a..b]
    }

    pub fn delete_selection(&mut self) -> bool {
        if !self.has_selection() {
            return false;
        }
        let (a, b) = self.selection_range();
        self.text.replace_range(a..b, "");
        self.cursor = a;
        self.anchor = a;
        true
    }

    pub fn insert_str(&mut self, s: &str) {
        let clean: String = if self.multiline {
            s.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            s.replace(['\r', '\n'], " ")
        };
        self.delete_selection();
        self.text.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.anchor = self.cursor;
    }

    fn prev_char_boundary(&self, pos: usize) -> usize {
        if pos == 0 {
            return 0;
        }
        let mut p = pos - 1;
        while p > 0 && !self.text.is_char_boundary(p) {
            p -= 1;
        }
        p
    }

    fn next_char_boundary(&self, pos: usize) -> usize {
        if pos >= self.text.len() {
            return self.text.len();
        }
        let mut p = pos + 1;
        while p < self.text.len() && !self.text.is_char_boundary(p) {
            p += 1;
        }
        p
    }

    pub fn clear_button_rect(&self, r: UiRect, scale: f32) -> Option<UiRect> {
        if !self.clear_btn || self.text.is_empty() || !self.enabled {
            return None;
        }
        let sz = sc(18.0, scale);
        Some(UiRect::new(
            r.x + r.w - sz - sc(4.0, scale),
            r.y + (r.h - sz) / 2,
            sz,
            sz,
        ))
    }

    /// Handle click inside `r`. Returns `true` if text changed (e.g. clear button clicked).
    pub fn handle_click(
        &mut self,
        r: UiRect,
        px: i32,
        py: i32,
        text_eng: &mut TextEngine,
        scale: f32,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(cr) = self.clear_button_rect(r, scale) {
            if cr.contains(px, py) {
                self.set_text("");
                return true;
            }
        }
        let role = if self.mono {
            FontRole::Mono
        } else {
            FontRole::UiRegular
        };
        let pad_x = sc(10.0, scale);
        if !self.multiline {
            let rel_x = px - (r.x + pad_x) + self.scroll_x;
            let mut best = self.text.len();
            let mut best_dist = i32::MAX;
            for (idx, _) in self.text.char_indices().chain(std::iter::once((self.text.len(), '\0'))) {
                let w = text_eng.measure_width(&self.text[..idx], UI_LPX, scale, role);
                let d = (w - rel_x).abs();
                if d < best_dist {
                    best_dist = d;
                    best = idx;
                }
            }
            self.cursor = best;
            self.anchor = best;
        } else {
            let (_asc, _desc, lh) = text_eng.line_metrics(UI_LPX, scale, role);
            let pad_y = sc(6.0, scale);
            let line_idx = (((py - (r.y + pad_y)).max(0) / lh.max(1)) as usize) + self.scroll_line;
            let rel_x = px - (r.x + pad_x);
            let mut cur_line = 0usize;
            let mut line_start = 0usize;
            let mut line_end = self.text.len();
            for (i, ch) in self.text.char_indices() {
                if ch == '\n' {
                    if cur_line == line_idx {
                        line_end = i;
                        break;
                    }
                    cur_line += 1;
                    line_start = i + 1;
                }
            }
            let slice = &self.text[line_start..line_end];
            let mut best = line_end;
            let mut best_dist = i32::MAX;
            for (rel_idx, _) in slice.char_indices().chain(std::iter::once((slice.len(), '\0'))) {
                let w = text_eng.measure_width(&slice[..rel_idx], UI_LPX, scale, role);
                let d = (w - rel_x).abs();
                if d < best_dist {
                    best_dist = d;
                    best = line_start + rel_idx;
                }
            }
            self.cursor = best;
            self.anchor = best;
        }
        false
    }

    /// Handle KeyPress when this input is focused.
    /// Returns `(consumed, text_changed)`.
    pub fn handle_key(
        &mut self,
        kp: &KeyPressEvent,
        keys: &PhysicalKeys,
        conn: &RustConnection,
        win: Window,
        clip: &mut ClipboardManager,
    ) -> (bool, bool) {
        if !self.enabled {
            return (false, false);
        }
        let ctrl = kp.state.contains(KeyButMask::CONTROL);
        let alt = kp.state.contains(KeyButMask::MOD1);
        let shift = kp.state.contains(KeyButMask::SHIFT);
        let caps = kp.state.contains(KeyButMask::LOCK);
        let base_ks = keys.group0_keysym(kp.detail);

        if ctrl && !alt {
            match base_ks {
                0x61 | 0x41 => {
                    // Ctrl+A
                    self.anchor = 0;
                    self.cursor = self.text.len();
                    return (true, false);
                }
                0x63 | 0x43 => {
                    // Ctrl+C
                    let sel = self.selected_text().to_string();
                    if !sel.is_empty() {
                        clip.set_text(conn, win, sel);
                    }
                    return (true, false);
                }
                0x78 | 0x58 => {
                    // Ctrl+X
                    let sel = self.selected_text().to_string();
                    if !sel.is_empty() {
                        clip.set_text(conn, win, sel);
                        self.delete_selection();
                        return (true, true);
                    }
                    return (true, false);
                }
                0x76 | 0x56 => {
                    // Ctrl+V
                    if let Some(pasted) =
                        clip.read_text(conn, win, false, Duration::from_millis(200))
                    {
                        self.insert_str(&pasted);
                        return (true, true);
                    }
                    return (true, false);
                }
                _ => return (false, false),
            }
        }
        if alt {
            return (false, false);
        }

        match base_ks {
            XK_LEFT => {
                let next = if !shift && self.has_selection() {
                    self.selection_range().0
                } else {
                    self.prev_char_boundary(self.cursor)
                };
                self.cursor = next;
                if !shift {
                    self.anchor = next;
                }
                (true, false)
            }
            XK_RIGHT => {
                let next = if !shift && self.has_selection() {
                    self.selection_range().1
                } else {
                    self.next_char_boundary(self.cursor)
                };
                self.cursor = next;
                if !shift {
                    self.anchor = next;
                }
                (true, false)
            }
            XK_HOME => {
                let next = if self.multiline {
                    self.text[..self.cursor]
                        .rfind('\n')
                        .map(|i| i + 1)
                        .unwrap_or(0)
                } else {
                    0
                };
                self.cursor = next;
                if !shift {
                    self.anchor = next;
                }
                (true, false)
            }
            XK_END => {
                let next = if self.multiline {
                    self.text[self.cursor..]
                        .find('\n')
                        .map(|i| self.cursor + i)
                        .unwrap_or(self.text.len())
                } else {
                    self.text.len()
                };
                self.cursor = next;
                if !shift {
                    self.anchor = next;
                }
                (true, false)
            }
            XK_UP if self.multiline => {
                let cur_start = self.text[..self.cursor]
                    .rfind('\n')
                    .map(|i| i + 1)
                    .unwrap_or(0);
                if cur_start > 0 {
                    let col = self.text[cur_start..self.cursor].chars().count();
                    let prev_end = cur_start - 1;
                    let prev_start = self.text[..prev_end]
                        .rfind('\n')
                        .map(|i| i + 1)
                        .unwrap_or(0);
                    let next = self.text[prev_start..prev_end]
                        .char_indices()
                        .nth(col)
                        .map(|(off, _)| prev_start + off)
                        .unwrap_or(prev_end);
                    self.cursor = next;
                    if !shift {
                        self.anchor = next;
                    }
                }
                (true, false)
            }
            XK_DOWN if self.multiline => {
                let cur_start = self.text[..self.cursor]
                    .rfind('\n')
                    .map(|i| i + 1)
                    .unwrap_or(0);
                let col = self.text[cur_start..self.cursor].chars().count();
                if let Some(rel_nl) = self.text[self.cursor..].find('\n') {
                    let next_start = self.cursor + rel_nl + 1;
                    let next_end = self.text[next_start..]
                        .find('\n')
                        .map(|i| next_start + i)
                        .unwrap_or(self.text.len());
                    let next = self.text[next_start..next_end]
                        .char_indices()
                        .nth(col)
                        .map(|(off, _)| next_start + off)
                        .unwrap_or(next_end);
                    self.cursor = next;
                    if !shift {
                        self.anchor = next;
                    }
                }
                (true, false)
            }
            XK_BACKSPACE => {
                if self.delete_selection() {
                    return (true, true);
                }
                if self.cursor > 0 {
                    let prev = self.prev_char_boundary(self.cursor);
                    self.text.replace_range(prev..self.cursor, "");
                    self.cursor = prev;
                    self.anchor = prev;
                    return (true, true);
                }
                (true, false)
            }
            XK_DELETE => {
                if self.delete_selection() {
                    return (true, true);
                }
                if self.cursor < self.text.len() {
                    let nxt = self.next_char_boundary(self.cursor);
                    self.text.replace_range(self.cursor..nxt, "");
                    return (true, true);
                }
                (true, false)
            }
            XK_RETURN | 0xff8d if self.multiline => {
                self.insert_str("\n");
                (true, true)
            }
            XK_TAB => (false, false),
            _ => {
                let is_alpha = (b'a' as u32..=b'z' as u32).contains(&base_ks)
                    || (b'A' as u32..=b'Z' as u32).contains(&base_ks);
                let eff_shift = if is_alpha { shift ^ caps } else { shift };
                // Layout-aware first (active XKB group: Ukrainian letters), then group 0.
                let ch = crate::keymap::text_char(kp.detail, u16::from(kp.state))
                    .or_else(|| keysym_to_printable(keys.shifted_keysym(kp.detail, eff_shift)));
                if let Some(ch) = ch {
                    let mut buf = [0u8; 4];
                    self.insert_str(ch.encode_utf8(&mut buf));
                    return (true, true);
                }
                (false, false)
            }
        }
    }

    pub fn draw(
        &mut self,
        surf: &mut ShmSurface,
        text_eng: &mut TextEngine,
        pal: &Palette,
        r: UiRect,
        state: (bool, bool),
        scale: f32,
    ) {
        let (focused, hovered) = state;
        let b1 = sc(1.0, scale).max(1);
        let bt = if focused && self.enabled {
            sc(2.0, scale).max(2)
        } else {
            b1
        };
        let fill = if self.enabled { pal.field } else { pal.bar };
        let border = if !self.enabled {
            pal.button_border_disabled
        } else if focused {
            pal.field_border_focus
        } else if hovered {
            pal.field_border_hover
        } else {
            pal.field_border
        };
        draw_rounded_box(surf, r, fill, border, bt, pal.tok.r_input, scale);

        let role = if self.mono {
            FontRole::Mono
        } else {
            FontRole::UiRegular
        };
        let (asc, _desc, lh) = text_eng.line_metrics(UI_LPX, scale, role);
        let pad_x = sc(10.0, scale);
        let pad_y = sc(6.0, scale);
        let right_reserve = if self.clear_button_rect(r, scale).is_some() {
            sc(26.0, scale)
        } else {
            pad_x
        };
        let avail_w = (r.w - pad_x - right_reserve).max(8);

        if self.text.is_empty() {
            let ph = text_eng.elide_right(&self.placeholder, avail_w, UI_LPX, scale, role);
            let ty = if self.multiline {
                r.y + pad_y + asc
            } else {
                r.y + (r.h - lh) / 2 + asc
            };
            draw_text(
                surf,
                text_eng,
                &ph,
                r.x + pad_x,
                ty,
                UI_LPX,
                scale,
                role,
                pal.text_faint,
            );
            if focused && self.enabled {
                let cy = if self.multiline {
                    r.y + pad_y
                } else {
                    r.y + (r.h - lh) / 2
                };
                surf.fill_rect(r.x + pad_x, cy, b1, lh, pal.accent);
            }
            return;
        }

        let fg = if self.enabled {
            pal.field_text
        } else {
            pal.text_disabled
        };

        if !self.multiline {
            let cur_w = text_eng.measure_width(&self.text[..self.cursor], UI_LPX, scale, role);
            if cur_w - self.scroll_x > avail_w - sc(4.0, scale) {
                self.scroll_x = (cur_w - avail_w + sc(8.0, scale)).max(0);
            } else if cur_w < self.scroll_x {
                self.scroll_x = cur_w.max(0);
            }
            if !focused {
                self.scroll_x = 0;
            }
            let ty = r.y + (r.h - lh) / 2 + asc;
            let base_y = r.y + (r.h - lh) / 2;

            // Clip left/right visible substring cleanly
            let mut start_b = 0usize;
            for (idx, _) in self.text.char_indices() {
                if text_eng.measure_width(&self.text[..idx], UI_LPX, scale, role) >= self.scroll_x {
                    start_b = idx;
                    break;
                }
            }
            let x_shift = text_eng.measure_width(&self.text[..start_b], UI_LPX, scale, role);
            let mut end_b = self.text.len();
            for (idx, _) in self.text[start_b..].char_indices() {
                let abs = start_b + idx;
                let w = text_eng.measure_width(&self.text[start_b..abs], UI_LPX, scale, role);
                if w > avail_w {
                    end_b = abs;
                    break;
                }
            }

            if focused && self.has_selection() {
                let (sa, sb) = self.selection_range();
                let va = sa.clamp(start_b, end_b);
                let vb = sb.clamp(start_b, end_b);
                if vb > va {
                    let sx = r.x
                        + pad_x
                        + text_eng.measure_width(&self.text[start_b..va], UI_LPX, scale, role);
                    let sw = text_eng.measure_width(&self.text[va..vb], UI_LPX, scale, role);
                    fill_rounded_rect(
                        surf,
                        sx,
                        base_y,
                        sw.max(2),
                        lh,
                        sc(3.0, scale),
                        pal.selected,
                    );
                }
            }

            draw_text(
                surf,
                text_eng,
                &self.text[start_b..end_b],
                r.x + pad_x,
                ty,
                UI_LPX,
                scale,
                role,
                fg,
            );

            if focused && self.enabled {
                let cx = r.x + pad_x + (cur_w - x_shift).clamp(0, avail_w);
                surf.fill_rect(cx, base_y, b1, lh, pal.accent);
            }

            if let Some(cr) = self.clear_button_rect(r, scale) {
                fill_rounded_rect(
                    surf,
                    cr.x,
                    cr.y,
                    cr.w,
                    cr.h,
                    cr.h / 2,
                    if hovered { pal.hover } else { pal.tok.card },
                );
                surf.draw_x_mark(cr.x, cr.y, cr.w, cr.h, sc(4.5, scale), b1, pal.text_dim);
            }
        } else {
            let lines: Vec<(usize, &str)> = {
                let mut v = Vec::new();
                let mut off = 0usize;
                for line in self.text.split('\n') {
                    v.push((off, line));
                    off += line.len() + 1;
                }
                v
            };
            let vis_lines = ((r.h - pad_y * 2) / lh.max(1)).max(1) as usize;
            // Keep cursor line visible
            let mut cur_line_idx = 0usize;
            for (li, (off, line)) in lines.iter().enumerate() {
                if self.cursor >= *off && self.cursor <= off + line.len() {
                    cur_line_idx = li;
                    break;
                }
            }
            if cur_line_idx < self.scroll_line {
                self.scroll_line = cur_line_idx;
            } else if cur_line_idx >= self.scroll_line + vis_lines {
                self.scroll_line = cur_line_idx + 1 - vis_lines;
            }

            for (row, (off, line)) in lines
                .iter()
                .enumerate()
                .skip(self.scroll_line)
                .take(vis_lines)
            {
                let ly = r.y + pad_y + (row - self.scroll_line) as i32 * lh;
                let shown = text_eng.elide_right(line, avail_w, UI_LPX, scale, role);
                draw_text(
                    surf,
                    text_eng,
                    &shown,
                    r.x + pad_x,
                    ly + asc,
                    UI_LPX,
                    scale,
                    role,
                    fg,
                );
                if focused && self.enabled && row == cur_line_idx {
                    let rel = self.cursor.saturating_sub(*off).min(line.len());
                    let cx = r.x
                        + pad_x
                        + text_eng
                            .measure_width(&line[..rel], UI_LPX, scale, role)
                            .min(avail_w);
                    surf.fill_rect(cx, ly, b1, lh, pal.accent);
                }
            }
        }
    }
}

pub fn keysym_to_printable(ks: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&ks) || (0x00a0..=0x00ff).contains(&ks) {
        return char::from_u32(ks);
    }
    if (0x0100_0000..=0x0110_ffff).contains(&ks) {
        return char::from_u32(ks & 0x00ff_ffff);
    }
    None
}
