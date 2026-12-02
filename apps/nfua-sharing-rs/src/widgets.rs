//! Reusable HiDPI zero-flicker modern native X11 widgets for `nfua-sharing-rs`.

use crate::icons;
use crate::theme_pal::{px, Palette, Rgb};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DELETE, XK_END, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use std::time::Duration;
use x11rb::protocol::xproto::{KeyButMask, Window};
use x11rb::rust_connection::RustConnection;

pub const XK_BACKSPACE: u32 = 0xff08;
pub const XK_KP_ENTER: u32 = 0xff8d;
pub const XK_PAGE_UP: u32 = 0xff55;
pub const XK_PAGE_DOWN: u32 = 0xff56;

/// Logical/physical integer rectangle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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

    pub fn contains(self, px_: i32, py_: i32) -> bool {
        px_ >= self.x && px_ < self.x + self.w && py_ >= self.y && py_ < self.y + self.h
    }

    pub fn right(self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(self) -> i32 {
        self.y + self.h
    }
}

// ---------------------------------------------------------------------------
// Text measurement, wrapping & clipped rendering helpers
// ---------------------------------------------------------------------------

pub fn text_width(
    text: &mut TextEngine,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> i32 {
    text.layout_line(s, logical_px, scale, role).width_phys
}

pub fn line_metrics(
    text: &mut TextEngine,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> (i32, i32) {
    let lay = text.layout_line("Ag", logical_px, scale, role);
    (lay.ascent_phys, lay.line_height_phys.max(px(logical_px as i32 + 4, scale)))
}

/// Vertically center a single line of text inside `[y, y + h]`, returning the baseline Y.
pub fn center_baseline(
    text: &mut TextEngine,
    y: i32,
    h: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> i32 {
    let lay = text.layout_line("Ag", logical_px, scale, role);
    let glyph_h = (lay.ascent_phys + lay.descent_phys).max(1);
    y + (h - glyph_h) / 2 + lay.ascent_phys
}

/// Word-wrap `s` into lines fitting within `max_w` physical pixels.
pub fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let max_w = max_w.max(px(40, scale));
    let mut out = Vec::new();
    for para in s.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            if cur.is_empty() {
                cur.push_str(word);
            } else {
                let candidate = format!("{cur} {word}");
                if text_width(text, &candidate, logical_px, scale, role) <= max_w {
                    cur = candidate;
                } else {
                    out.push(cur);
                    cur = word.to_string();
                }
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Draw word-wrapped text starting at `(x, y)` within `max_w`, returning total height consumed.
/// Only draws lines overlapping `[clip_top, clip_bot]`.
#[allow(clippy::too_many_arguments)]
pub fn draw_wrapped_clipped(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let lines = wrap_lines(text, s, max_w, logical_px, scale, role);
    let (ascent, lh) = line_metrics(text, logical_px, scale, role);
    let step = lh + px(2, scale);
    let mut cy = y;
    for line in &lines {
        if cy + step >= clip_top && cy <= clip_bot && !line.is_empty() {
            surf.draw_text(
                text,
                x,
                cy + ascent,
                x + max_w,
                line,
                logical_px,
                scale,
                role,
                color,
            );
        }
        cy += step;
    }
    (lines.len() as i32) * step
}

pub fn measure_wrapped_height(
    text: &mut TextEngine,
    max_w: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> i32 {
    let lines = wrap_lines(text, s, max_w, logical_px, scale, role);
    let (_, lh) = line_metrics(text, logical_px, scale, role);
    (lines.len() as i32) * (lh + px(2, scale))
}

// ---------------------------------------------------------------------------
// Modern Card, Status Pill, Button, BannerBar, Link & ScrollBar rendering
// ---------------------------------------------------------------------------

/// Draw a modern surface card (`rx=8`, `#22252a` dark / `#ffffff` light, 1px hairline border).
#[allow(clippy::too_many_arguments)]
pub fn draw_card_clipped(
    surf: &mut ShmSurface,
    rect: Rect,
    scale: f32,
    pal: &Palette,
    clip_top: i32,
    clip_bot: i32,
) {
    if rect.bottom() <= clip_top || rect.y >= clip_bot {
        return;
    }
    let r = (8.0 * scale).max(4.0);
    let st = px(1, scale).max(1);
    icons::fill_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, pal.card_bg, clip_top, clip_bot);
    icons::stroke_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, st, pal.card_border, clip_top, clip_bot);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillTone {
    Ok,
    Off,
    Danger,
    Badge,
}

pub fn measure_pill_width(
    text: &mut TextEngine,
    label: &str,
    with_dot: bool,
    scale: f32,
) -> i32 {
    let tw = text_width(text, label, 11.0, scale, FontRole::UiBold);
    let dot_extra = if with_dot { px(12, scale) } else { 0 };
    tw + dot_extra + px(18, scale)
}

/// Draw a sleek rounded status pill badge with optional colored status dot.
#[allow(clippy::too_many_arguments)]
pub fn draw_pill_clipped(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    label: &str,
    tone: PillTone,
    with_dot: bool,
    scale: f32,
    pal: &Palette,
    clip_top: i32,
    clip_bot: i32,
) {
    if rect.bottom() <= clip_top || rect.y >= clip_bot {
        return;
    }
    let (bg, fg, bdr) = match tone {
        PillTone::Ok => (pal.ok_bg, pal.ok_fg, pal.ok_border),
        PillTone::Off => (pal.off_bg, pal.off_fg, pal.off_border),
        PillTone::Danger => (pal.danger_bg, pal.danger_fg, pal.danger_border),
        PillTone::Badge => (pal.badge_bg, pal.badge_fg, pal.badge_border),
    };
    let r = rect.h as f32 * 0.5;
    let st = px(1, scale).max(1);
    icons::fill_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, bg, clip_top, clip_bot);
    icons::stroke_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, st, bdr, clip_top, clip_bot);

    let mut tx = rect.x + px(9, scale);
    if with_dot {
        let dot_r = (3.2 * scale).max(2.5);
        let dcx = tx as f32 + dot_r;
        let dcy = rect.y as f32 + rect.h as f32 * 0.5;
        icons::fill_circle_clipped(surf, dcx, dcy, dot_r, fg, clip_top, clip_bot);
        tx += px(12, scale);
    }
    let by = center_baseline(text, rect.y, rect.h, 11.0, scale, FontRole::UiBold);
    if by >= clip_top && by <= clip_bot + px(12, scale) {
        surf.draw_text(
            text,
            tx,
            by,
            rect.right() - px(6, scale),
            label,
            11.0,
            scale,
            FontRole::UiBold,
            fg,
        );
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ButtonStyle {
    pub enabled: bool,
    pub hovered: bool,
    pub pressed: bool,
    pub default: bool,
    pub shield: bool,
    pub primary: bool,
    pub danger: bool,
    pub pill: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_ld: &mut IconLoader,
    rect: Rect,
    label: &str,
    style: ButtonStyle,
    scale: f32,
    pal: &Palette,
) {
    let h = surf.height() as i32;
    draw_button_clipped(surf, text, icons_ld, rect, label, style, scale, pal, 0, h);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_button_clipped(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_ld: &mut IconLoader,
    rect: Rect,
    label: &str,
    style: ButtonStyle,
    scale: f32,
    pal: &Palette,
    clip_top: i32,
    clip_bot: i32,
) {
    if rect.bottom() <= clip_top || rect.y >= clip_bot {
        return;
    }
    let is_primary = style.primary || (style.default && !style.danger);
    let (bg, bdr, fg) = if !style.enabled {
        (pal.button_disabled, pal.button_border_disabled, pal.disabled_text)
    } else if is_primary {
        let bg = if style.pressed {
            pal.accent_pressed
        } else if style.hovered {
            pal.accent_hover
        } else {
            pal.accent
        };
        (bg, bg, pal.accent_ink)
    } else if style.danger {
        let bg = if style.hovered { pal.danger_bg } else { pal.button };
        let bdr = if style.hovered { pal.danger_border } else { pal.button_border };
        let fg = if style.hovered { pal.danger_fg } else { pal.text };
        (bg, bdr, fg)
    } else {
        let bg = if style.pressed {
            pal.button_pressed
        } else if style.hovered {
            pal.button_hover
        } else {
            pal.button
        };
        let bdr = if style.hovered { pal.accent } else { pal.button_border };
        (bg, bdr, pal.text)
    };

    let bdr_w = px(1, scale).max(1);
    let r = if style.pill {
        rect.h as f32 * 0.5
    } else {
        (6.0 * scale).max(3.0)
    };
    icons::fill_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, bg, clip_top, clip_bot);
    if !is_primary || !style.enabled {
        icons::stroke_rounded_rect_clipped(
            surf, rect.x, rect.y, rect.w, rect.h, r, bdr_w, bdr, clip_top, clip_bot,
        );
    }

    let font_px = if style.pill { 11.5 } else { 12.0 };
    let role = if is_primary { FontRole::UiBold } else { FontRole::UiRegular };
    let icon_sz = if style.shield { px(15, scale) } else { 0 };
    let gap = if style.shield { px(6, scale) } else { 0 };
    let tw = text_width(text, label, font_px, scale, role);
    let total_w = icon_sz + gap + tw;
    let start_x = rect.x + ((rect.w - total_w) / 2).max(px(8, scale));
    if style.shield {
        let iy = rect.y + (rect.h - icon_sz) / 2;
        if iy >= clip_top && iy + icon_sz <= clip_bot {
            icons::draw_admin_shield(surf, icons_ld, start_x, iy, icon_sz, pal);
        }
    }
    let by = center_baseline(text, rect.y, rect.h, font_px, scale, role);
    if by >= clip_top && by <= clip_bot + px(14, scale) {
        surf.draw_text(
            text,
            start_x + icon_sz + gap,
            by,
            rect.right() - px(6, scale),
            label,
            font_px,
            scale,
            role,
            fg,
        );
    }
}

pub fn measure_button_width(
    text: &mut TextEngine,
    label: &str,
    shield: bool,
    scale: f32,
) -> i32 {
    let tw = text_width(text, label, 12.0, scale, FontRole::UiBold);
    let icon_extra = if shield { px(21, scale) } else { 0 };
    (tw + icon_extra + px(26, scale)).max(px(76, scale))
}

pub fn measure_pill_button_width(
    text: &mut TextEngine,
    label: &str,
    shield: bool,
    scale: f32,
) -> i32 {
    let tw = text_width(text, label, 11.5, scale, FontRole::UiBold);
    let icon_extra = if shield { px(20, scale) } else { 0 };
    tw + icon_extra + px(22, scale)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerKind {
    Info,
    Warn,
}

#[allow(clippy::too_many_arguments)]
pub fn measure_banner_height(
    text: &mut TextEngine,
    w: i32,
    msg: &str,
    has_extra_row: bool,
    scale: f32,
) -> i32 {
    let pad_x = px(12, scale);
    let pad_y = px(9, scale);
    let icon_sz = px(16, scale);
    let gap = px(10, scale);
    let text_w = (w - pad_x * 2 - icon_sz - gap).max(px(60, scale));
    let th = measure_wrapped_height(text, text_w, msg, 12.0, scale, FontRole::UiRegular);
    let extra_h = if has_extra_row {
        px(6, scale) + px(26, scale)
    } else {
        0
    };
    pad_y * 2 + th.max(icon_sz) + extra_h
}

/// Draw a modern rounded notification bar (warn/info) with 16px icon and optional extra widget row.
/// Returns the `Rect` where an inline button or checkbox can be drawn if `has_extra_row` is true.
#[allow(clippy::too_many_arguments)]
pub fn draw_banner(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    kind: BannerKind,
    msg: &str,
    has_extra_row: bool,
    scale: f32,
    pal: &Palette,
    clip_top: i32,
    clip_bot: i32,
) -> Option<Rect> {
    if rect.bottom() <= clip_top || rect.y >= clip_bot {
        return None;
    }
    let (bg, bdr, fg) = match kind {
        BannerKind::Warn => (pal.warn_bg, pal.warn_line, pal.warn_text),
        BannerKind::Info => (pal.info_bg, pal.info_line, pal.text),
    };
    let r = (8.0 * scale).max(4.0);
    let st = px(1, scale).max(1);
    icons::fill_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, bg, clip_top, clip_bot);
    icons::stroke_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, st, bdr, clip_top, clip_bot);

    let pad_x = px(12, scale);
    let pad_y = px(9, scale);
    let icon_sz = px(16, scale);
    let gap = px(10, scale);
    let ix = rect.x + pad_x;
    let iy = rect.y + pad_y + px(1, scale);
    if iy >= clip_top && iy + icon_sz <= clip_bot {
        match kind {
            BannerKind::Warn => icons::draw_error_sign(surf, ix, iy, icon_sz),
            BannerKind::Info => icons::draw_warning_sign(surf, ix, iy, icon_sz),
        }
    }
    let tx = ix + icon_sz + gap;
    let tw = (rect.right() - pad_x - tx).max(px(40, scale));
    let th = draw_wrapped_clipped(
        surf,
        text,
        tx,
        rect.y + pad_y,
        tw,
        msg,
        12.0,
        scale,
        FontRole::UiRegular,
        fg,
        clip_top,
        clip_bot,
    );
    if has_extra_row {
        Some(Rect::new(
            tx,
            rect.y + pad_y + th + px(6, scale),
            tw,
            px(26, scale),
        ))
    } else {
        None
    }
}

/// Draw a clickable link with underline when hovered.
#[allow(clippy::too_many_arguments)]
pub fn draw_link(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    label: &str,
    enabled: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) -> Rect {
    let (ascent, lh) = line_metrics(text, 12.0, scale, FontRole::UiRegular);
    let tw = text_width(text, label, 12.0, scale, FontRole::UiRegular).min(max_w);
    let col = if !enabled {
        pal.disabled_text
    } else if hovered {
        pal.link_hover
    } else {
        pal.link
    };
    surf.draw_text(
        text,
        x,
        y + ascent,
        x + max_w,
        label,
        12.0,
        scale,
        FontRole::UiRegular,
        col,
    );
    if enabled && hovered {
        let u_y = y + ascent + px(2, scale);
        surf.fill_rect(x, u_y, tw, px(1, scale).max(1), col);
    }
    Rect::new(x, y, tw, lh + px(2, scale))
}

/// Draw a sleek vertical scrollbar track & rounded pill thumb, returning the thumb `Rect`.
pub fn draw_scrollbar(
    surf: &mut ShmSurface,
    track: Rect,
    content_h: i32,
    viewport_h: i32,
    scroll_y: i32,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) -> Option<Rect> {
    if content_h <= viewport_h || track.w <= 0 || track.h <= 0 {
        return None;
    }
    surf.fill_rect(track.x, track.y, track.w, track.h, pal.scrollbar_track);
    let min_thumb = px(28, scale);
    let thumb_h = ((viewport_h as f64 / content_h as f64) * track.h as f64)
        .round()
        .max(min_thumb as f64) as i32;
    let max_scroll = (content_h - viewport_h).max(1);
    let usable = (track.h - thumb_h).max(1);
    let thumb_y = track.y + ((scroll_y as f64 / max_scroll as f64) * usable as f64).round() as i32;
    let pad = px(3, scale);
    let thumb = Rect::new(
        track.x + pad,
        thumb_y.clamp(track.y + pad, (track.bottom() - thumb_h - pad).max(track.y)),
        (track.w - pad * 2).max(px(4, scale)),
        thumb_h,
    );
    let col = if hovered {
        pal.scrollbar_thumb_hover
    } else {
        pal.scrollbar_thumb
    };
    icons::fill_rounded_rect_clipped(
        surf,
        thumb.x,
        thumb.y,
        thumb.w,
        thumb.h,
        thumb.w as f32 * 0.5,
        col,
        track.y,
        track.bottom(),
    );
    Some(thumb)
}

// ---------------------------------------------------------------------------
// Editable text input (single-line, multiline, password)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TextInput {
    pub text: String,
    pub cursor: usize, // byte index (always char boundary)
    pub anchor: usize, // selection anchor byte index
    pub focused: bool,
    pub password: bool,
    pub multiline: bool,
    pub max_chars: usize,
    pub placeholder: String,
}

impl TextInput {
    pub fn new(initial: impl Into<String>) -> Self {
        let s = initial.into();
        let len = s.len();
        Self {
            text: s,
            cursor: len,
            anchor: len,
            focused: false,
            password: false,
            multiline: false,
            max_chars: 256,
            placeholder: String::new(),
        }
    }

    pub fn set_text(&mut self, s: impl Into<String>) {
        self.text = s.into();
        self.cursor = self.text.len();
        self.anchor = self.cursor;
    }

    pub fn clear_secure(&mut self) {
        unsafe {
            for b in self.text.as_bytes_mut() {
                std::ptr::write_volatile(b, 0);
            }
        }
        self.text.clear();
        self.cursor = 0;
        self.anchor = 0;
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.len();
    }

    fn sel_range(&self) -> (usize, usize) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    fn delete_selection(&mut self) -> bool {
        let (a, b) = self.sel_range();
        if a == b {
            return false;
        }
        self.text.replace_range(a..b, "");
        self.cursor = a;
        self.anchor = a;
        true
    }

    fn prev_char_boundary(&self, idx: usize) -> usize {
        if idx == 0 {
            return 0;
        }
        let mut i = idx - 1;
        while i > 0 && !self.text.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    fn next_char_boundary(&self, idx: usize) -> usize {
        if idx >= self.text.len() {
            return self.text.len();
        }
        let mut i = idx + 1;
        while i < self.text.len() && !self.text.is_char_boundary(i) {
            i += 1;
        }
        i
    }

    pub fn insert_str(&mut self, s: &str) {
        self.delete_selection();
        for ch in s.chars() {
            if ch == '\r' || ch == '\0' {
                continue;
            }
            if ch == '\n' && !self.multiline {
                continue;
            }
            if self.text.chars().count() >= self.max_chars {
                break;
            }
            self.text.insert(self.cursor, ch);
            self.cursor += ch.len_utf8();
            self.anchor = self.cursor;
        }
    }

    /// Handle a key press while focused. Returns `true` if the text or caret changed.
    pub fn handle_key(
        &mut self,
        detail: u8,
        state: KeyButMask,
        keys: &PhysicalKeys,
        conn: &RustConnection,
        win: Window,
        clip: &mut ClipboardManager,
    ) -> bool {
        let ctrl = state.contains(KeyButMask::CONTROL);
        let shift = state.contains(KeyButMask::SHIFT);
        let sym0 = keys.group0_keysym(detail);
        let sym = keys.shifted_keysym(detail, shift);

        if ctrl {
            match sym0 {
                0x61 | 0x41 => {
                    self.select_all();
                    return true;
                }
                0x63 | 0x43 => {
                    if !self.password {
                        let (a, b) = self.sel_range();
                        if a < b {
                            clip.set_text(conn, win, self.text[a..b].to_string());
                        }
                    }
                    return false;
                }
                0x78 | 0x58 => {
                    if !self.password {
                        let (a, b) = self.sel_range();
                        if a < b {
                            clip.set_text(conn, win, self.text[a..b].to_string());
                            self.delete_selection();
                            return true;
                        }
                    }
                    return false;
                }
                0x76 | 0x56 => {
                    if let Some(pasted) =
                        clip.read_text(conn, win, false, Duration::from_millis(200))
                    {
                        self.insert_str(&pasted);
                        return true;
                    }
                    return false;
                }
                _ => return false,
            }
        }

        match sym0 {
            XK_LEFT => {
                let next = self.prev_char_boundary(self.cursor);
                self.cursor = next;
                if !shift {
                    self.anchor = next;
                }
                true
            }
            XK_RIGHT => {
                let next = self.next_char_boundary(self.cursor);
                self.cursor = next;
                if !shift {
                    self.anchor = next;
                }
                true
            }
            XK_HOME => {
                self.cursor = 0;
                if !shift {
                    self.anchor = 0;
                }
                true
            }
            XK_END => {
                self.cursor = self.text.len();
                if !shift {
                    self.anchor = self.cursor;
                }
                true
            }
            XK_BACKSPACE => {
                if !self.delete_selection() && self.cursor > 0 {
                    let prev = self.prev_char_boundary(self.cursor);
                    self.text.replace_range(prev..self.cursor, "");
                    self.cursor = prev;
                    self.anchor = prev;
                }
                true
            }
            XK_DELETE => {
                if !self.delete_selection() && self.cursor < self.text.len() {
                    let next = self.next_char_boundary(self.cursor);
                    self.text.replace_range(self.cursor..next, "");
                }
                true
            }
            XK_RETURN | XK_KP_ENTER if self.multiline => {
                self.insert_str("\n");
                true
            }
            _ => {
                if let Some(ch) = keysym_to_char(sym) {
                    let mut buf = [0u8; 4];
                    self.insert_str(ch.encode_utf8(&mut buf));
                    true
                } else {
                    false
                }
            }
        }
    }

    pub fn display_text(&self) -> String {
        if self.password {
            "•".repeat(self.text.chars().count())
        } else {
            self.text.clone()
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        surf: &mut ShmSurface,
        text_eng: &mut TextEngine,
        rect: Rect,
        enabled: bool,
        hovered: bool,
        right_reserved: i32,
        scale: f32,
        pal: &Palette,
    ) {
        let bg = if enabled { pal.field } else { pal.button_disabled };
        let bdr = if !enabled {
            pal.button_border_disabled
        } else if self.focused {
            pal.field_border_focus
        } else if hovered {
            pal.field_border_hover
        } else {
            pal.field_border
        };
        let st = px(1, scale).max(1);
        let r = (5.0 * scale).max(3.0);
        let bh = surf.height() as i32;
        icons::fill_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, bg, 0, bh);
        icons::stroke_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, st, bdr, 0, bh);

        let pad_x = px(8, scale);
        let pad_y = px(5, scale);
        let max_x = rect.right() - pad_x - right_reserved;
        let disp = self.display_text();

        if disp.is_empty() && !self.placeholder.is_empty() && !self.focused {
            let by = if self.multiline {
                let (asc, _) = line_metrics(text_eng, 12.0, scale, FontRole::UiRegular);
                rect.y + pad_y + asc
            } else {
                center_baseline(text_eng, rect.y, rect.h, 12.0, scale, FontRole::UiRegular)
            };
            surf.draw_text(
                text_eng,
                rect.x + pad_x,
                by,
                max_x,
                &self.placeholder,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.disabled_text,
            );
            return;
        }

        let fg = if enabled {
            pal.field_text
        } else {
            pal.disabled_text
        };

        if self.multiline {
            let (ascent, lh) = line_metrics(text_eng, 12.0, scale, FontRole::UiRegular);
            let step = lh + px(2, scale);
            let mut cy = rect.y + pad_y;
            let lines: Vec<&str> = disp.split('\n').collect();
            for line in &lines {
                if cy + step > rect.bottom() - px(2, scale) {
                    break;
                }
                if !line.is_empty() {
                    surf.draw_text(
                        text_eng,
                        rect.x + pad_x,
                        cy + ascent,
                        max_x,
                        line,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        fg,
                    );
                }
                cy += step;
            }
            if self.focused && enabled {
                let before = &self.text[..self.cursor.min(self.text.len())];
                let line_idx = before.matches('\n').count() as i32;
                let cur_line = before.rsplit('\n').next().unwrap_or("");
                let cx = rect.x
                    + pad_x
                    + text_width(text_eng, cur_line, 12.0, scale, FontRole::UiRegular);
                let caret_y = rect.y + pad_y + line_idx * step;
                if caret_y + lh <= rect.bottom() && cx < max_x {
                    surf.fill_rect(cx, caret_y, px(1, scale).max(1), lh, fg);
                }
            }
        } else {
            let by = center_baseline(text_eng, rect.y, rect.h, 12.0, scale, FontRole::UiRegular);
            let (_, lh) = line_metrics(text_eng, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text_eng,
                rect.x + pad_x,
                by,
                max_x,
                &disp,
                12.0,
                scale,
                FontRole::UiRegular,
                fg,
            );
            let (sel_a, sel_b) = self.sel_range();
            if self.focused && enabled && sel_a < sel_b {
                let pre = if self.password {
                    "•".repeat(self.text[..sel_a].chars().count())
                } else {
                    self.text[..sel_a].to_string()
                };
                let mid = if self.password {
                    "•".repeat(self.text[sel_a..sel_b].chars().count())
                } else {
                    self.text[sel_a..sel_b].to_string()
                };
                let sx = rect.x + pad_x + text_width(text_eng, &pre, 12.0, scale, FontRole::UiRegular);
                let sw = text_width(text_eng, &mid, 12.0, scale, FontRole::UiRegular);
                let sy = rect.y + (rect.h - lh) / 2;
                let clip_w = (sx + sw).min(max_x) - sx;
                if clip_w > 0 {
                    surf.fill_rect(sx, sy, clip_w, lh, pal.accent);
                    surf.draw_text(
                        text_eng,
                        sx,
                        by,
                        sx + clip_w,
                        &mid,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.accent_ink,
                    );
                }
            }
            if self.focused && enabled {
                let pre = if self.password {
                    "•".repeat(self.text[..self.cursor.min(self.text.len())].chars().count())
                } else {
                    self.text[..self.cursor.min(self.text.len())].to_string()
                };
                let cx = rect.x + pad_x + text_width(text_eng, &pre, 12.0, scale, FontRole::UiRegular);
                let sy = rect.y + (rect.h - lh) / 2;
                if cx < max_x {
                    surf.fill_rect(cx, sy, px(1, scale).max(1), lh, fg);
                }
            }
        }
    }
}

/// Convert an X11 keysym into a printable Unicode character (ASCII + Latin-1 + Unicode + Cyrillic).
pub fn keysym_to_char(sym: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&sym) || (0x00a0..=0x00ff).contains(&sym) {
        return char::from_u32(sym);
    }
    if (0x0100_0100..=0x0110_ffff).contains(&sym) {
        return char::from_u32(sym - 0x0100_0000);
    }
    // Common X11 Cyrillic keysyms (0x06a0..=0x06ff)
    match sym {
        0x06c1 => Some('а'),
        0x06c2 => Some('б'),
        0x06d7 => Some('в'),
        0x06c7 => Some('г'),
        0x06c4 => Some('д'),
        0x06c5 => Some('е'),
        0x06a4 => Some('є'),
        0x06d6 => Some('ж'),
        0x06da => Some('з'),
        0x06c9 => Some('и'),
        0x06a6 => Some('і'),
        0x06a7 => Some('ї'),
        0x06ca => Some('й'),
        0x06cb => Some('к'),
        0x06cc => Some('л'),
        0x06cd => Some('м'),
        0x06ce => Some('н'),
        0x06cf => Some('о'),
        0x06d0 => Some('п'),
        0x06d2 => Some('р'),
        0x06d3 => Some('с'),
        0x06d4 => Some('т'),
        0x06d5 => Some('у'),
        0x06c6 => Some('ф'),
        0x06c8 => Some('х'),
        0x06c3 => Some('ц'),
        0x06de => Some('ч'),
        0x06db => Some('ш'),
        0x06dd => Some('щ'),
        0x06d8 => Some('ь'),
        0x06c0 => Some('ю'),
        0x06d1 => Some('я'),
        0x06e1 => Some('А'),
        0x06e2 => Some('Б'),
        0x06f7 => Some('В'),
        0x06e7 => Some('Г'),
        0x06e4 => Some('Д'),
        0x06e5 => Some('Е'),
        0x06b4 => Some('Є'),
        0x06f6 => Some('Ж'),
        0x06fa => Some('З'),
        0x06e9 => Some('И'),
        0x06b6 => Some('І'),
        0x06b7 => Some('Ї'),
        0x06ea => Some('Й'),
        0x06eb => Some('К'),
        0x06ec => Some('Л'),
        0x06ed => Some('М'),
        0x06ee => Some('Н'),
        0x06ef => Some('О'),
        0x06f0 => Some('П'),
        0x06f2 => Some('Р'),
        0x06f3 => Some('С'),
        0x06f4 => Some('Т'),
        0x06f5 => Some('У'),
        0x06e6 => Some('Ф'),
        0x06e8 => Some('Х'),
        0x06e3 => Some('Ц'),
        0x06fe => Some('Ч'),
        0x06fb => Some('Ш'),
        0x06fd => Some('Щ'),
        0x06f8 => Some('Ь'),
        0x06e0 => Some('Ю'),
        0x06f1 => Some('Я'),
        _ => None,
    }
}
