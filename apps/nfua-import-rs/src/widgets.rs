//! Shared 1:1 HiDPI UI palette (**C6 — Titanium Neon** / Code C plush shapes),
//! drawing primitives, text input, and layout helpers.

use nfua_common_rs::modern_ui::{
    fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub tok: ModernTokens,
    pub window: (u8, u8, u8),
    pub sidebar: (u8, u8, u8),
    pub heading: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub text_dim: (u8, u8, u8),
    pub text_disabled: (u8, u8, u8),
    pub warn: (u8, u8, u8),
    pub good: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub accent_ink: (u8, u8, u8),
    pub accent_hover: (u8, u8, u8),
    pub accent_soft: (u8, u8, u8),
    pub banner: (u8, u8, u8),
    pub banner_border: (u8, u8, u8),
    pub banner_text: (u8, u8, u8),
    pub card: (u8, u8, u8),
    pub card2: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub border: (u8, u8, u8),
    pub border_strong: (u8, u8, u8),
    pub field: (u8, u8, u8),
    pub field_text: (u8, u8, u8),
    pub field_border: (u8, u8, u8),
    pub field_border_focus: (u8, u8, u8),
    pub button: (u8, u8, u8),
    pub button_hover: (u8, u8, u8),
    pub button_border: (u8, u8, u8),
    pub button_border_hover: (u8, u8, u8),
    pub button_border_disabled: (u8, u8, u8),
    pub bar_bg: (u8, u8, u8),
    pub bar: (u8, u8, u8),
    pub scroll_track: (u8, u8, u8),
    pub scroll_handle: (u8, u8, u8),
    pub scroll_handle_hover: (u8, u8, u8),
    pub box_bg: (u8, u8, u8),
    pub box_border: (u8, u8, u8),
    pub box_hover: (u8, u8, u8),
    pub slider_track: (u8, u8, u8),
    pub slider_thumb: (u8, u8, u8),
    pub slider_thumb_border: (u8, u8, u8),
}

impl Palette {
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        let tok = ModernTokens::from_mode_accent(light, accent_hex);
        let accent = tok.accent;
        let accent_ink = tok.accent_ink;
        let accent_hover = if light {
            mix_rgb(accent, (0, 0, 0), 0.12)
        } else {
            mix_rgb(accent, (255, 255, 255), 0.14)
        };
        let warn = if light {
            mix_rgb(tok.danger, (0, 0, 0), 0.14)
        } else {
            tok.danger
        };
        let good = if light {
            mix_rgb(tok.success, (0, 0, 0), 0.24)
        } else {
            tok.success
        };
        let (banner, banner_border, banner_text) = if light {
            (
                mix_rgb(tok.warning, tok.card, 0.85),
                mix_rgb(tok.warning, tok.border, 0.45),
                mix_rgb(tok.warning, (0, 0, 0), 0.48),
            )
        } else {
            (
                mix_rgb(tok.warning, tok.canvas, 0.84),
                mix_rgb(tok.warning, tok.border, 0.50),
                mix_rgb(tok.warning, (255, 255, 255), 0.36),
            )
        };
        let field = if light { tok.card } else { tok.sidebar };
        let slider_thumb = if light { (255, 255, 255) } else { tok.text };

        Self {
            light,
            tok,
            window: tok.canvas,
            sidebar: tok.sidebar,
            heading: tok.text,
            text: tok.text,
            text_dim: tok.muted,
            text_disabled: mix_rgb(tok.muted, tok.canvas, 0.42),
            warn,
            good,
            accent,
            accent_ink,
            accent_hover,
            accent_soft: tok.accent_soft,
            banner,
            banner_border,
            banner_text,
            card: tok.card,
            card2: tok.card2,
            hover: tok.hover,
            border: tok.border,
            border_strong: tok.border_strong,
            field,
            field_text: tok.text,
            field_border: tok.border_strong,
            field_border_focus: accent,
            button: tok.card2,
            button_hover: tok.hover,
            button_border: tok.border_strong,
            button_border_hover: accent,
            button_border_disabled: tok.border,
            bar_bg: tok.card2,
            bar: accent,
            scroll_track: tok.sidebar,
            scroll_handle: tok.border_strong,
            scroll_handle_hover: mix_rgb(tok.border_strong, tok.text, 0.30),
            box_bg: field,
            box_border: tok.border_strong,
            box_hover: accent,
            slider_track: tok.border,
            slider_thumb,
            slider_thumb_border: accent,
        }
    }
}

pub fn px(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

pub fn px1(scale: f32) -> i32 {
    px(1, scale).max(1)
}

pub fn input_pad_x(scale: f32) -> i32 {
    px(10, scale)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckState {
    Unchecked,
    Checked,
    Partial,
}

pub fn draw_checkbox(
    surf: &mut ShmSurface,
    r: Rect,
    state: CheckState,
    hovered: bool,
    pal: &Palette,
    scale: f32,
) {
    let bdr = px1(scale);
    let rad = ModernTokens::radius_px(4, r.w, r.h, scale);
    match state {
        CheckState::Unchecked => {
            fill_rounded_rect(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                rad,
                if hovered { pal.hover } else { pal.box_bg },
            );
            stroke_rounded_rect(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                rad,
                bdr,
                if hovered { pal.box_hover } else { pal.box_border },
            );
        }
        CheckState::Checked => {
            let fill = if hovered { pal.accent_hover } else { pal.accent };
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, fill);
            let ink = pal.accent_ink;
            let sw = (r.w / 10).max(2);
            let x0 = r.x + (r.w * 22) / 100;
            let y0 = r.y + (r.h * 52) / 100;
            let xm = r.x + (r.w * 43) / 100;
            let ym = r.y + (r.h * 72) / 100;
            let x1 = r.x + (r.w * 79) / 100;
            let y1 = r.y + (r.h * 28) / 100;
            draw_thick_line(surf, x0, y0, xm, ym, sw, ink);
            draw_thick_line(surf, xm, ym, x1, y1, sw, ink);
        }
        CheckState::Partial => {
            let fill = if hovered { pal.accent_hover } else { pal.accent };
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, fill);
            let pad = (r.w * 24) / 100;
            let bh = (r.h / 6).max(2);
            fill_rounded_rect(
                surf,
                r.x + pad,
                r.y + (r.h - bh) / 2,
                r.w - pad * 2,
                bh,
                bh / 2,
                pal.accent_ink,
            );
        }
    }
}

pub fn draw_thick_line(
    surf: &mut ShmSurface,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    thickness: i32,
    rgb: (u8, u8, u8),
) {
    let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
    let half = thickness / 2;
    for i in 0..=steps {
        let x = x0 + (x1 - x0) * i / steps;
        let y = y0 + (y1 - y0) * i / steps;
        surf.fill_rect(x - half, y - half, thickness.max(1), thickness.max(1), rgb);
    }
}

/// Code C full-pill (`999 lpx`) action button.
#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    scale: f32,
    pal: &Palette,
    is_default: bool,
    enabled: bool,
    hovered: bool,
) {
    let b1 = px1(scale);
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, scale);

    let (bg, bdr_c, fg, role) = if !enabled {
        (
            pal.card,
            Some(pal.button_border_disabled),
            pal.text_disabled,
            FontRole::UiRegular,
        )
    } else if is_default {
        let bg = if hovered {
            pal.accent_hover
        } else {
            pal.accent
        };
        (bg, None, pal.accent_ink, FontRole::UiBold)
    } else if hovered {
        (
            pal.button_hover,
            Some(pal.button_border_hover),
            pal.text,
            FontRole::UiRegular,
        )
    } else {
        (
            pal.button,
            Some(pal.button_border),
            pal.text,
            FontRole::UiRegular,
        )
    };

    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if let Some(bc) = bdr_c {
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, b1, bc);
    }

    let (asc, desc, _) = text.line_metrics(12.0, scale, role);
    let tw = text.measure_width(label, 12.0, scale, role);
    let pad_x = px(8, scale);
    let tx = r.x + ((r.w - tw) / 2).max(pad_x);
    let ty = r.y + (r.h - (asc + desc)) / 2 + asc;
    surf.draw_text(
        text,
        tx,
        ty,
        r.x + r.w - px(4, scale),
        label,
        12.0,
        scale,
        role,
        fg,
    );
}

/// Code C full-pill (`999 lpx`) compact filter chip button (e.g. `All new`, `All`, `None`).
#[allow(clippy::too_many_arguments)]
pub fn draw_filter_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    scale: f32,
    pal: &Palette,
    active: bool,
    hovered: bool,
) {
    let b1 = px1(scale);
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, scale);
    let (bg, bdr, fg, role) = if active {
        (
            pal.accent_soft,
            pal.accent,
            if pal.light { pal.accent } else { pal.text },
            FontRole::UiBold,
        )
    } else if hovered {
        (pal.hover, pal.border_strong, pal.text, FontRole::UiRegular)
    } else {
        (pal.card2, pal.border, pal.text_dim, FontRole::UiRegular)
    };

    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, b1, bdr);

    let (asc, desc, _) = text.line_metrics(12.0, scale, role);
    let tw = text.measure_width(label, 12.0, scale, role);
    let tx = r.x + ((r.w - tw) / 2).max(px(4, scale));
    let ty = r.y + (r.h - (asc + desc)) / 2 + asc;
    surf.draw_text(
        text,
        tx,
        ty,
        r.x + r.w - px(2, scale),
        label,
        12.0,
        scale,
        role,
        fg,
    );
}

/// Code C full-pill progress bar (determinate or animated indeterminate).
pub fn draw_progress_bar(
    surf: &mut ShmSurface,
    r: Rect,
    fraction: Option<f32>,
    pulse_phase: f32,
    pal: &Palette,
    scale: f32,
) {
    let b1 = px1(scale);
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, scale);
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.bar_bg);
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, b1, pal.border);

    let inner_x = r.x + b1;
    let inner_y = r.y + b1;
    let inner_w = (r.w - b1 * 2).max(0);
    let inner_h = (r.h - b1 * 2).max(0);
    if inner_w <= 0 || inner_h <= 0 {
        return;
    }
    let irad = (inner_h / 2).max(0);
    match fraction {
        Some(f) => {
            let frac = f.clamp(0.0, 1.0);
            if frac > 0.0 {
                let cw = ((inner_w as f32) * frac)
                    .round()
                    .max(inner_h as f32)
                    .min(inner_w as f32) as i32;
                fill_rounded_rect(surf, inner_x, inner_y, cw, inner_h, irad, pal.bar);
            }
        }
        None => {
            let seg_w = (inner_w / 4).max(px(48, scale)).min(inner_w);
            let span = (inner_w + seg_w) as f32;
            let pos = (pulse_phase.fract() * span) as i32 - seg_w;
            let x0 = (inner_x + pos).max(inner_x);
            let x1 = (inner_x + pos + seg_w).min(inner_x + inner_w);
            let sw = x1 - x0;
            if sw > 0 {
                fill_rounded_rect(surf, x0, inner_y, sw, inner_h, irad.min(sw / 2), pal.bar);
            }
        }
    }
}

/// Code C pill vertical scrollbar.
#[allow(clippy::too_many_arguments)]
pub fn draw_v_scrollbar(
    surf: &mut ShmSurface,
    track: Rect,
    content_h: i32,
    view_h: i32,
    scroll_y: i32,
    hovered: bool,
    pal: &Palette,
    scale: f32,
) -> Option<Rect> {
    if content_h <= view_h || track.w <= 0 || track.h <= 0 {
        return None;
    }
    let tr_rad = (track.w / 2).max(0);
    fill_rounded_rect(surf, track.x, track.y, track.w, track.h, tr_rad, pal.scroll_track);
    let margin = px(2, scale).max(1);
    let min_h = px(28, scale);
    let th = ((track.h as f64 * view_h as f64) / content_h as f64)
        .round()
        .max(min_h as f64)
        .min(track.h as f64) as i32;
    let max_scroll = (content_h - view_h).max(1);
    let frac = (scroll_y as f64 / max_scroll as f64).clamp(0.0, 1.0);
    let ty = track.y + ((track.h - th) as f64 * frac).round() as i32;
    let thumb = Rect::new(track.x + margin, ty, (track.w - margin * 2).max(4), th);
    let th_rad = (thumb.w / 2).max(0);
    fill_rounded_rect(
        surf,
        thumb.x,
        thumb.y,
        thumb.w,
        thumb.h,
        th_rad,
        if hovered {
            pal.scroll_handle_hover
        } else {
            pal.scroll_handle
        },
    );
    Some(thumb)
}

pub fn elide_middle(
    text_eng: &mut TextEngine,
    s: &str,
    max_phys_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> String {
    if max_phys_w <= 0 || s.is_empty() {
        return String::new();
    }
    if text_eng.measure_width(s, logical_px, scale, role) <= max_phys_w {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 4 {
        return text_eng.elide_right(s, max_phys_w, logical_px, scale, role);
    }
    let ell = "...";
    let mut best = ell.to_string();
    for total in (2..chars.len()).rev() {
        let left = (total + 1) / 2;
        let right = total - left;
        let cand: String = chars[..left]
            .iter()
            .copied()
            .chain(ell.chars())
            .chain(chars[chars.len() - right..].iter().copied())
            .collect();
        if text_eng.measure_width(&cand, logical_px, scale, role) <= max_phys_w {
            best = cand;
            break;
        }
    }
    best
}

pub fn wrap_lines(
    text_eng: &mut TextEngine,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    max_w: i32,
) -> Vec<String> {
    if max_w <= 20 || s.is_empty() {
        return vec![s.to_string()];
    }
    let mut out = Vec::new();
    for para in s.split('\n') {
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text_eng.measure_width(&cand, logical_px, scale, role) <= max_w {
                cur = cand;
            } else if cur.is_empty() {
                let mut part = String::new();
                for ch in word.chars() {
                    let mut next = part.clone();
                    next.push(ch);
                    if !part.is_empty()
                        && text_eng.measure_width(&next, logical_px, scale, role) > max_w
                    {
                        out.push(part);
                        part = ch.to_string();
                    } else {
                        part = next;
                    }
                }
                cur = part;
            } else {
                out.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() || para.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

#[derive(Debug, Clone, Default)]
pub struct TextInput {
    pub text: String,
    pub placeholder: String,
    pub cursor: usize, // char index
    pub select_all: bool,
}

impl TextInput {
    pub fn new(text: impl Into<String>, placeholder: impl Into<String>) -> Self {
        let s = text.into();
        let len = s.chars().count();
        Self {
            text: s,
            placeholder: placeholder.into(),
            cursor: len,
            select_all: false,
        }
    }

    pub fn set_text(&mut self, s: impl Into<String>) {
        self.text = s.into();
        self.cursor = self.text.chars().count();
        self.select_all = false;
    }

    pub fn insert_str(&mut self, ins: &str) {
        if self.select_all {
            self.text.clear();
            self.cursor = 0;
            self.select_all = false;
        }
        let clean: String = ins.chars().filter(|&c| (c as u32) >= 0x20).collect();
        if clean.is_empty() {
            return;
        }
        let byte_idx = self.char_to_byte(self.cursor);
        self.text.insert_str(byte_idx, &clean);
        self.cursor += clean.chars().count();
    }

    pub fn insert_char(&mut self, ch: char) {
        if (ch as u32) < 0x20 {
            return;
        }
        if self.select_all {
            self.text.clear();
            self.cursor = 0;
            self.select_all = false;
        }
        let byte_idx = self.char_to_byte(self.cursor);
        self.text.insert(byte_idx, ch);
        self.cursor += 1;
    }

    pub fn backspace(&mut self) -> bool {
        if self.select_all {
            self.text.clear();
            self.cursor = 0;
            self.select_all = false;
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let prev = self.cursor - 1;
        let b0 = self.char_to_byte(prev);
        let b1 = self.char_to_byte(self.cursor);
        self.text.replace_range(b0..b1, "");
        self.cursor = prev;
        true
    }

    pub fn delete(&mut self) -> bool {
        if self.select_all {
            self.text.clear();
            self.cursor = 0;
            self.select_all = false;
            return true;
        }
        let len = self.text.chars().count();
        if self.cursor >= len {
            return false;
        }
        let b0 = self.char_to_byte(self.cursor);
        let b1 = self.char_to_byte(self.cursor + 1);
        self.text.replace_range(b0..b1, "");
        true
    }

    pub fn move_left(&mut self) {
        self.select_all = false;
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        self.select_all = false;
        let len = self.text.chars().count();
        self.cursor = (self.cursor + 1).min(len);
    }

    pub fn move_home(&mut self) {
        self.select_all = false;
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.select_all = false;
        self.cursor = self.text.chars().count();
    }

    pub fn place_cursor_at_x(&mut self, text_eng: &mut TextEngine, rel_x: i32, scale: f32) {
        self.select_all = false;
        if rel_x <= 0 || self.text.is_empty() {
            self.cursor = 0;
            return;
        }
        let layout = text_eng.layout_line(&self.text, 12.0, scale, FontRole::UiRegular);
        let mut best = layout.glyphs.len();
        for (i, g) in layout.glyphs.iter().enumerate() {
            let mid = g.x_phys + g.advance_phys / 2;
            if rel_x < mid {
                best = i;
                break;
            }
        }
        self.cursor = best;
    }

    fn char_to_byte(&self, ci: usize) -> usize {
        self.text
            .char_indices()
            .nth(ci)
            .map(|(i, _)| i)
            .unwrap_or(self.text.len())
    }

    /// Draw a Code C `10 lpx` rounded text input field.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        surf: &mut ShmSurface,
        text_eng: &mut TextEngine,
        r: Rect,
        focused: bool,
        pal: &Palette,
        scale: f32,
        right_reserved: i32,
    ) {
        let b1 = px1(scale);
        let b2 = px(2, scale).max(2);
        let pad_x = input_pad_x(scale);
        let rad = ModernTokens::radius_px(pal.tok.r_input, r.w, r.h, scale);

        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.field);
        stroke_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            if focused { b2 } else { b1 },
            if focused {
                pal.field_border_focus
            } else {
                pal.field_border
            },
        );

        let (asc, desc, lh) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);
        let ty = r.y + (r.h - (asc + desc)) / 2 + asc;
        let clip_x = r.x + r.w - pad_x - right_reserved;
        let avail_w = (clip_x - (r.x + pad_x)).max(10);

        if self.text.is_empty() {
            if !self.placeholder.is_empty() {
                surf.draw_text(
                    text_eng,
                    r.x + pad_x,
                    ty,
                    clip_x,
                    &self.placeholder,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
            if focused {
                let cy = r.y + (r.h - lh) / 2;
                surf.fill_rect(
                    r.x + pad_x,
                    cy.max(r.y + b2 + 1),
                    b1,
                    lh.min(r.h - b2 * 2 - 2),
                    pal.accent,
                );
            }
            return;
        }

        // Scroll text horizontally if cursor exceeds visible box
        let prefix: String = self.text.chars().take(self.cursor).collect();
        let caret_px = text_eng.measure_width(&prefix, 12.0, scale, FontRole::UiRegular);
        let scroll_x = if caret_px > avail_w - px(4, scale) {
            caret_px - (avail_w - px(4, scale))
        } else {
            0
        };
        let draw_x = r.x + pad_x - scroll_x;

        if self.select_all && focused {
            let full_w = text_eng.measure_width(&self.text, 12.0, scale, FontRole::UiRegular);
            let sx = (r.x + pad_x).min(clip_x);
            let sw = full_w.min(clip_x - sx).max(0);
            let sy = r.y + (r.h - lh) / 2;
            fill_rounded_rect(
                surf,
                sx,
                sy.max(r.y + b2 + 1),
                sw,
                lh.min(r.h - b2 * 2 - 2),
                px(3, scale),
                pal.accent,
            );
        }

        let fg = if self.select_all && focused {
            pal.accent_ink
        } else {
            pal.field_text
        };

        // Clip left edge cleanly when scrolled
        let shown: &str = if scroll_x > 0 {
            let mut start_ci = 0usize;
            let layout = text_eng.layout_line(&self.text, 12.0, scale, FontRole::UiRegular);
            for (i, g) in layout.glyphs.iter().enumerate() {
                if g.x_phys >= scroll_x {
                    start_ci = i;
                    break;
                }
            }
            let b_off = self.char_to_byte(start_ci);
            &self.text[b_off..]
        } else {
            &self.text
        };
        let actual_x = if scroll_x > 0 { r.x + pad_x } else { draw_x };
        surf.draw_text(
            text_eng,
            actual_x,
            ty,
            clip_x,
            shown,
            12.0,
            scale,
            FontRole::UiRegular,
            fg,
        );

        if focused && !self.select_all {
            let cx = (r.x + pad_x + caret_px - scroll_x).clamp(r.x + pad_x, clip_x);
            let cy = r.y + (r.h - lh) / 2;
            surf.fill_rect(
                cx,
                cy.max(r.y + b2 + 1),
                b1,
                lh.min(r.h - b2 * 2 - 2),
                pal.accent,
            );
        }
    }
}

pub fn keysym_to_char(ks: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&ks) {
        return char::from_u32(ks);
    }
    if (0x00a0..=0x00ff).contains(&ks) {
        return char::from_u32(ks);
    }
    // Unicode keysym encoding (0x01000000 | codepoint)
    if (ks & 0xff00_0000) == 0x0100_0000 {
        let cp = ks & 0x00ff_ffff;
        if cp >= 0x20 {
            return char::from_u32(cp);
        }
    }
    // Numpad digits / symbols
    match ks {
        0xffb0..=0xffb9 => char::from_u32(b'0' as u32 + (ks - 0xffb0)),
        0xffae => Some('.'),
        0xffab => Some('+'),
        0xffad => Some('-'),
        0xffaa => Some('*'),
        0xffaf => Some('/'),
        _ => None,
    }
}
