//! Native 200% HiDPI zero-flicker MIT-SHM sub-dialogs for Devices and Printers,
//! styled with the official NFUA OS **C6 — Titanium Neon** (Code C Plush Shapes) design system
//! via `nfua_common_rs::modern_ui`:
//! - Properties (General + Hardware segmented pill tabs, Device Manager launch, Printing preferences link)
//! - Troubleshoot (read-only Check/Answer card with semantic pills + summary alert card)
//! - See what's printing (Print Queue window with Printer/Document menubar, job card, right-click job menu)
//! - Printing Preferences (CUPS `lpoptions -p NAME -l` rounded dropdowns, atomic single `lpoptions` save)
//! - Add a device (BlueZ live search, Bluetooth toggle, pair + trust + connect, error recovery)
//! - Add a printer (3-step wizard: discovered printers, manual IPP/URI entry, queue name + Add)

use crate::actions::{self, PerformAction};
use crate::cups::{self, DiscoveredPrinter, DriverOption};
use crate::dbus_ops::{self, BtDevice};
use crate::hw::{format_size, kind_info, Page, Tile};
use crate::icons::Pictures;
use crate::troubleshoot;
use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuItem, MenuMark, MenuOutcome,
};
use nfua_common_rs::dialogs::{self, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_TAB, XK_UP,
};

const XK_BACKSPACE: u32 = 0xff08;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub tok: ModernTokens,
    pub light: bool,
    pub window: (u8, u8, u8),
    pub content: (u8, u8, u8),
    pub bar_bg: (u8, u8, u8),
    pub bar_line: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub text_dim: (u8, u8, u8),
    pub disabled_text: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub button: (u8, u8, u8),
    pub button_border: (u8, u8, u8),
    pub button_border_hover: (u8, u8, u8),
    pub field: (u8, u8, u8),
    pub field_border: (u8, u8, u8),
    pub link: (u8, u8, u8),
    pub tile_hover: (u8, u8, u8),
    pub tile_sel: (u8, u8, u8),
    pub tile_text: (u8, u8, u8),
    pub label_dim: (u8, u8, u8),
    pub banner: (u8, u8, u8),
    pub banner_line: (u8, u8, u8),
    pub sb_track: (u8, u8, u8),
    pub sb_thumb: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub accent_ink: (u8, u8, u8),
    pub accent_hover: (u8, u8, u8),
    pub danger_hover: (u8, u8, u8),
    pub pill_ok_bg: (u8, u8, u8),
    pub pill_ok_fg: (u8, u8, u8),
    pub pill_warn_bg: (u8, u8, u8),
    pub pill_warn_fg: (u8, u8, u8),
    pub pill_danger_bg: (u8, u8, u8),
    pub pill_danger_fg: (u8, u8, u8),
    pub pill_accent_bg: (u8, u8, u8),
    pub pill_accent_fg: (u8, u8, u8),
    pub pill_muted_bg: (u8, u8, u8),
    pub pill_muted_fg: (u8, u8, u8),
}

impl Palette {
    pub fn from_tokens(tok: ModernTokens) -> Self {
        let light = tok.is_light;
        let accent = tok.accent;
        let accent_hover = if light {
            mix_rgb(accent, (0, 0, 0), 0.12)
        } else {
            mix_rgb(accent, (255, 255, 255), 0.16)
        };
        let danger_hover = if light {
            mix_rgb(tok.danger, (0, 0, 0), 0.12)
        } else {
            mix_rgb(tok.danger, (255, 255, 255), 0.14)
        };
        let disabled_text = mix_rgb(tok.muted, tok.card, if light { 0.36 } else { 0.44 });
        let link = if light {
            mix_rgb(accent, (0, 0, 0), 0.14)
        } else {
            accent
        };
        let (pill_ok_fg, pill_warn_fg, pill_danger_fg, pill_accent_fg) = if light {
            (
                mix_rgb(tok.success, (0, 0, 0), 0.28),
                mix_rgb(tok.warning, (0, 0, 0), 0.34),
                mix_rgb(tok.danger, (0, 0, 0), 0.12),
                mix_rgb(accent, (0, 0, 0), 0.18),
            )
        } else {
            (
                tok.success,
                tok.warning,
                mix_rgb(tok.danger, (255, 255, 255), 0.20),
                mix_rgb(accent, (255, 255, 255), 0.22),
            )
        };
        let field = if light { tok.card } else { tok.card2 };

        Self {
            tok,
            light,
            window: tok.canvas,
            content: tok.canvas,
            bar_bg: tok.sidebar,
            bar_line: tok.border,
            text: tok.text,
            text_dim: tok.muted,
            disabled_text,
            hover: tok.hover,
            button: tok.card2,
            button_border: tok.border,
            button_border_hover: tok.border_strong,
            field,
            field_border: tok.border_strong,
            link,
            tile_hover: tok.hover,
            tile_sel: tok.accent_soft,
            tile_text: tok.text,
            label_dim: tok.muted,
            banner: mix_rgb(tok.card, tok.warning, if light { 0.12 } else { 0.16 }),
            banner_line: mix_rgb(tok.border, tok.warning, if light { 0.48 } else { 0.56 }),
            sb_track: tok.sidebar,
            sb_thumb: tok.border_strong,
            accent,
            accent_ink: tok.accent_ink,
            accent_hover,
            danger_hover,
            pill_ok_bg: mix_rgb(tok.card, tok.success, if light { 0.13 } else { 0.20 }),
            pill_ok_fg,
            pill_warn_bg: mix_rgb(tok.card, tok.warning, if light { 0.14 } else { 0.20 }),
            pill_warn_fg,
            pill_danger_bg: mix_rgb(tok.card, tok.danger, if light { 0.11 } else { 0.22 }),
            pill_danger_fg,
            pill_accent_bg: mix_rgb(tok.card, accent, if light { 0.13 } else { 0.22 }),
            pill_accent_fg,
            pill_muted_bg: tok.card2,
            pill_muted_fg: tok.muted,
        }
    }

    pub fn for_mode(light: bool, accent: (u8, u8, u8)) -> Self {
        let hex = format!("#{:02x}{:02x}{:02x}", accent.0, accent.1, accent.2);
        Self::from_tokens(ModernTokens::from_mode_accent(light, &hex))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonStyle {
    Primary,
    Secondary,
    AccentSoft,
    DangerSoft,
}

#[derive(Debug, Clone, Copy, Default)]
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

pub fn draw_text_line(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    s: &str,
    style: (f32, f32, FontRole, (u8, u8, u8)),
) {
    let (lpx, scale, role, rgb) = style;
    if max_w <= 2 || s.is_empty() {
        return;
    }
    let bw = surf.width();
    let bh = surf.height();
    let (ascent, _, _) = text.line_metrics(lpx, scale, role);
    let elided = text.elide_right(s, max_w, lpx, scale, role);
    text.draw_line_bgra(
        surf.pixels_mut(),
        bw,
        bh,
        x,
        y + ascent,
        x + max_w,
        &elided,
        lpx,
        scale,
        role,
        rgb,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    scale: f32,
    pal: &Palette,
    hovered: bool,
    enabled: bool,
    style: ButtonStyle,
) {
    let bdr = (1.0 * scale).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, scale);
    let (bg, border_opt, fg, role) = if !enabled {
        (
            pal.tok.card2,
            Some(pal.tok.border),
            pal.disabled_text,
            if style == ButtonStyle::Primary {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            },
        )
    } else {
        match style {
            ButtonStyle::Primary => (
                if hovered { pal.accent_hover } else { pal.accent },
                None,
                pal.accent_ink,
                FontRole::UiBold,
            ),
            ButtonStyle::Secondary => (
                if hovered { pal.hover } else { pal.button },
                Some(if hovered {
                    pal.button_border_hover
                } else {
                    pal.button_border
                }),
                pal.text,
                FontRole::UiRegular,
            ),
            ButtonStyle::AccentSoft => {
                let fill = if hovered {
                    mix_rgb(pal.tok.card, pal.accent, if pal.light { 0.22 } else { 0.34 })
                } else {
                    pal.pill_accent_bg
                };
                let bcol = mix_rgb(pal.tok.border, pal.accent, if hovered { 0.72 } else { 0.48 });
                (fill, Some(bcol), pal.pill_accent_fg, FontRole::UiBold)
            }
            ButtonStyle::DangerSoft => {
                if hovered {
                    (pal.danger_hover, None, (255, 255, 255), FontRole::UiBold)
                } else {
                    let bcol = mix_rgb(pal.tok.border, pal.tok.danger, 0.52);
                    (pal.pill_danger_bg, Some(bcol), pal.pill_danger_fg, FontRole::UiBold)
                }
            }
        }
    };

    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if let Some(bc) = border_opt {
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bdr, bc);
    }

    let lpx = 12.0;
    let tw = text.measure_width(label, lpx, scale, role);
    let (_asc, _desc, lh) = text.line_metrics(lpx, scale, role);
    let pad = (8.0 * scale).round() as i32;
    let tx = r.x + ((r.w - tw) / 2).max(pad);
    let ty = r.y + ((r.h - lh) / 2).max(0);
    draw_text_line(surf, text, tx, ty, (r.w - pad * 2).max(8), label, (lpx, scale, role, fg));
}

#[allow(clippy::too_many_arguments)]
pub fn draw_pill_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    bg: (u8, u8, u8),
    fg: (u8, u8, u8),
    dot: Option<(u8, u8, u8)>,
    scale: f32,
    pal: &Palette,
) -> (i32, i32) {
    let h = (20.0 * scale).round().max(16.0) as i32;
    let pad_x = (8.0 * scale).round() as i32;
    let dot_sz = (6.0 * scale).round().max(4.0) as i32;
    let dot_gap = (5.0 * scale).round() as i32;
    let lpx = 10.5;
    let tw = text.measure_width(label, lpx, scale, FontRole::UiBold);
    let (_, _, lh) = text.line_metrics(lpx, scale, FontRole::UiBold);
    let w = pad_x * 2 + tw + if dot.is_some() { dot_sz + dot_gap } else { 0 };
    let rad = ModernTokens::radius_px(pal.tok.r_pill, w, h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    fill_rounded_rect(surf, x, y, w, h, rad, bg);
    let bdr = mix_rgb(bg, dot.unwrap_or(fg), 0.28);
    stroke_rounded_rect(surf, x, y, w, h, rad, bw, bdr);

    let mut tx = x + pad_x;
    if let Some(dc) = dot {
        fill_rounded_rect(surf, tx, y + (h - dot_sz) / 2, dot_sz, dot_sz, dot_sz / 2, dc);
        tx += dot_sz + dot_gap;
    }
    draw_text_line(
        surf,
        text,
        tx,
        y + (h - lh) / 2,
        tw + (4.0 * scale).round() as i32,
        label,
        (lpx, scale, FontRole::UiBold, fg),
    );
    (w, h)
}

#[allow(clippy::too_many_arguments)]
pub fn draw_tinted_card(
    surf: &mut ShmSurface,
    r: Rect,
    bg: (u8, u8, u8),
    border: (u8, u8, u8),
    accent_bar: (u8, u8, u8),
    scale: f32,
    tok: &ModernTokens,
) {
    let rad = ModernTokens::radius_px(tok.r_card, r.w, r.h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, border);
    let bar_w = ((tok.accent_bar_w as f32) * scale).round().max(3.0) as i32;
    let bar_pad = (8.0 * scale).round() as i32;
    let bar_h = (r.h - bar_pad * 2).max(bar_w);
    fill_rounded_rect(
        surf,
        r.x + (6.0 * scale).round() as i32,
        r.y + (r.h - bar_h) / 2,
        bar_w,
        bar_h,
        bar_w / 2,
        accent_bar,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn draw_toggle_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    on: bool,
    hovered: bool,
    enabled: bool,
    scale: f32,
    pal: &Palette,
) {
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, scale);
    let bg = if !enabled {
        pal.tok.card2
    } else if hovered {
        pal.hover
    } else {
        pal.tok.card
    };
    let bdr = if hovered && enabled {
        pal.button_border_hover
    } else if on {
        mix_rgb(pal.tok.border, pal.accent, if pal.light { 0.45 } else { 0.55 })
    } else {
        pal.tok.border
    };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bdr);

    let sw_w = (32.0 * scale).round() as i32;
    let sw_h = (16.0 * scale).round() as i32;
    let pad_x = (10.0 * scale).round() as i32;
    let sw_x = r.x + r.w - pad_x - sw_w;
    let sw_y = r.y + (r.h - sw_h) / 2;
    draw_toggle_switch(surf, sw_x, sw_y, sw_w, sw_h, on, &pal.tok);

    let (_, _, lh) = text.line_metrics(11.5, scale, FontRole::UiBold);
    let fg = if !enabled {
        pal.disabled_text
    } else if on {
        pal.text
    } else {
        pal.text_dim
    };
    let max_lbl_w = (sw_x - r.x - pad_x - (6.0 * scale).round() as i32).max(16);
    draw_text_line(
        surf,
        text,
        r.x + pad_x,
        r.y + (r.h - lh) / 2,
        max_lbl_w,
        label,
        (11.5, scale, FontRole::UiBold, fg),
    );
}

#[allow(clippy::too_many_arguments)]
pub fn draw_text_input(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    value: &str,
    placeholder: &str,
    focused: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) {
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_input, r.w, r.h, scale);
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.field);
    let (bdr_col, bdr_w) = if focused {
        (pal.accent, (2.0 * scale).round().max(2.0) as i32)
    } else if hovered {
        (pal.button_border_hover, bw)
    } else {
        (pal.field_border, bw)
    };
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bdr_w, bdr_col);

    let pad = (10.0 * scale).round() as i32;
    let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let ty = r.y + (r.h - lh) / 2;
    let inner_w = (r.w - pad * 2).max(8);
    if value.is_empty() && !placeholder.is_empty() {
        draw_text_line(
            surf,
            text,
            r.x + pad,
            ty,
            inner_w,
            placeholder,
            (12.0, scale, FontRole::UiRegular, pal.text_dim),
        );
    } else if !value.is_empty() {
        draw_text_line(
            surf,
            text,
            r.x + pad,
            ty,
            inner_w,
            value,
            (12.0, scale, FontRole::UiRegular, pal.text),
        );
    }
    if focused {
        let tw = text.measure_width(value, 12.0, scale, FontRole::UiRegular);
        let cx = (r.x + pad + tw).min(r.x + r.w - pad);
        let ch = (r.h - (10.0 * scale).round() as i32).max(lh);
        surf.fill_rect(cx, r.y + (r.h - ch) / 2, bw.max(1), ch, pal.accent);
    }
}

pub fn draw_chevron(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    sz: i32,
    down: bool,
    rgb: (u8, u8, u8),
) {
    let h = (sz / 2).max(3);
    if down {
        for row in 0..h {
            let span = (h - row) * 2 - 1;
            surf.fill_rect(cx - span / 2, cy - h / 2 + row, span, 1, rgb);
        }
    } else {
        for col in 0..h {
            let span = (h - col) * 2 - 1;
            surf.fill_rect(cx - h / 2 + col, cy - span / 2, 1, span, rgb);
        }
    }
}

pub fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    lpx: f32,
    scale: f32,
    role: FontRole,
    max_lines: usize,
) -> Vec<String> {
    if max_w <= 4 || s.is_empty() || max_lines == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if text.measure_width(&cand, lpx, scale, role) <= max_w {
            cur = cand;
        } else {
            if !cur.is_empty() {
                lines.push(cur);
                if lines.len() >= max_lines {
                    let last = lines.pop().unwrap();
                    lines.push(text.elide_right(&format!("{last} {word}"), max_w, lpx, scale, role));
                    return lines;
                }
            }
            cur = word.to_string();
        }
    }
    if !cur.is_empty() {
        if lines.len() + 1 == max_lines {
            lines.push(text.elide_right(&cur, max_w, lpx, scale, role));
        } else {
            lines.push(cur);
        }
    }
    lines
}

/// Sleep until X input, a quit signal or `timeout_ms` (-1 = no timeout). Returns `true`
/// when the modal loop must end: SIGTERM / SIGINT / SIGHUP arrived or the X connection
/// is gone (a dead connection would otherwise spin the loop at full speed).
#[must_use]
fn wait_x11_event(conn: &RustConnection, timeout_ms: i32) -> bool {
    if crate::ui::quit_requested() {
        return true;
    }
    !crate::ui::wait_for_input(conn, &[], timeout_ms) || crate::ui::quit_requested()
}

/// Non-blocking receive that turns a worker which died without answering into an error,
/// so the dialog never waits (and polls) forever.
fn try_recv_or_lost<T>(rx: &mpsc::Receiver<Result<T, String>>) -> Option<Result<T, String>> {
    match rx.try_recv() {
        Ok(res) => Some(res),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => {
            Some(Err(i18n::tr("The background read stopped unexpectedly.").to_string()))
        }
    }
}

pub(crate) fn localize_status(raw: &str) -> String {
    if i18n::current_locale() == "en" {
        return raw.to_string();
    }
    let tr = i18n::tr_dyn(raw);
    if tr != raw {
        return tr.into_owned();
    }
    if let Some((head, tail)) = raw.split_once(", ") {
        if tail.ends_with(" in queue") {
            if let Some(num) = tail.split_whitespace().next() {
                return format!(
                    "{}, {} · {num}",
                    localize_status(head),
                    i18n::tr("Documents")
                );
            }
        }
    }
    if let Some(mounts) = raw.strip_prefix("Opened at ") {
        return format!("{} {mounts}", i18n::tr("Opened at"));
    }
    if let Some(rest) = raw.strip_prefix("Low battery (") {
        return format!("{} ({rest}", i18n::tr("Battery"));
    }
    if let Some((num, _)) = raw.split_once(" paused document") {
        return format!("{}: {num}", i18n::tr("Paused documents"));
    }
    if let Some((pct, _)) = raw.split_once('%') {
        if let Ok(n) = pct.trim().parse::<u8>() {
            return format!("{}: {n}%", i18n::tr("Battery"));
        }
    }
    tr.into_owned()
}

/// Remaining wait until the next periodic Bluetooth poll (never 0, never negative).
fn ms_until(period: Duration, elapsed: Duration) -> i32 {
    (period.saturating_sub(elapsed).as_millis().min(i32::MAX as u128) as i32).max(1)
}

/// Character for the Add a printer wizard's address / name fields: decoded in the active
/// layout group (so a Ukrainian layout no longer types the Latin letter of the same key),
/// then kept only when it is printable ASCII, the only text a print queue address or name
/// can hold.
fn keycode_to_ascii(conn: &RustConnection, keycode: u8, state: KeyButMask) -> Option<char> {
    crate::ui::keycode_to_char(conn, keycode, state).filter(ascii_field_char)
}

fn ascii_field_char(ch: &char) -> bool {
    ch.is_ascii_graphic() || *ch == ' '
}

fn spawn_transient_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    title: &str,
    w: u32,
    h: u32,
) -> Result<window_geom::ZeroFlickerWindow, String> {
    let screen = &conn.setup().roots[screen_num];
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;
    let (px, py) = if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(conn, screen.root, parent) {
        (ox + (ow as i32 - w as i32) / 2, oy + (oh as i32 - h as i32) / 2)
    } else {
        ((scr_w - w as i32) / 2, (scr_h - h as i32) / 2)
    };
    let (x, y, cw, ch) = window_geom::clamp_to_workarea(conn, screen_num, px, py, w, h, 320, 220);
    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let win = window_geom::create_zero_flicker_window(
        conn, screen_num, x, y, cw, ch, 320, 220, None, ev_mask,
    )?;
    window_geom::set_window_title(conn, win.window, title);
    window_geom::set_wm_class(conn, win.window, dbus_ops::APP, dbus_ops::APP);
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win.window,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );
    Ok(win)
}

pub enum DialogOutcome {
    Closed,
    RefreshNeeded(Option<String>),
    OpenDevmgr(Option<String>),
    OpenPrefs(Box<Tile>),
}

// =========================================================================
// 1. Properties Dialog (General + Hardware tabs)
// =========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_properties_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    tile: &Tile,
    text: &mut TextEngine,
    pics: &mut Pictures,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> DialogOutcome {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let title = if i18n::current_locale() == "en" {
        format!("{} Properties", tile.name)
    } else {
        format!("{} — {}", tile.name, i18n::tr("Properties"))
    };
    let has_hw = !tile.functions.is_empty() || tile.devpath.is_some() || tile.kind == "computer";
    let Ok(win) = spawn_transient_dialog(conn, screen_num, parent, &title, s(460) as u32, s(460) as u32) else {
        return DialogOutcome::Closed;
    };
    let mut surf = ShmSurface::new(conn);
    let mut w = s(460) as u32;
    let mut h = s(460) as u32;
    let mut tab = 0usize;
    let mut hx = -1i32;
    let mut hy = -1i32;
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut outcome = DialogOutcome::Closed;

    let mut rows: Vec<(String, String)> = vec![(
        i18n::tr("Category").into(),
        i18n::tr_dyn(tile.category()).into_owned(),
    )];
    let mut seen: std::collections::HashSet<String> = ["Category".into()].into_iter().collect();
    for (k, v) in &tile.details {
        if !v.is_empty() && seen.insert(k.clone()) {
            rows.push((i18n::tr_dyn(k).into_owned(), localize_status(v)));
        }
    }
    if !tile.status.is_empty() && seen.insert("Status".into()) {
        rows.push((i18n::tr("Status").into(), localize_status(&tile.status)));
    }

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 pics: &mut Pictures,
                 w: u32,
                 h: u32,
                 tab: usize,
                 hx: i32,
                 hy: i32|
     -> (Rect, Option<Rect>, Option<Rect>, Option<Rect>, Rect) {
        surf.ensure_size(conn, w, h);
        surf.clear(pal.window);
        let pad = s(14);
        let bdr = s(1).max(1);

        // Code C segmented pill tab strip
        let tab_h = s(30);
        let tab0_lbl = i18n::tr("General");
        let tab1_lbl = i18n::tr("Hardware");
        let tab0_w = text.measure_width(tab0_lbl, 12.0, scale, FontRole::UiBold).max(s(64)) + s(28);
        let tab1_w = text.measure_width(tab1_lbl, 12.0, scale, FontRole::UiBold).max(s(72)) + s(28);
        let tab0 = Rect::new(pad, pad, tab0_w, tab_h);
        let tab1 = if has_hw {
            Some(Rect::new(pad + tab0.w + s(6), pad, tab1_w, tab_h))
        } else {
            None
        };
        let seg_w = if let Some(t1) = tab1 {
            t1.x + t1.w - pad + s(4)
        } else {
            tab0.w + s(4)
        };
        let seg = Rect::new(pad - s(2), pad - s(2), seg_w, tab_h + s(4));
        let seg_rad = ModernTokens::radius_px(pal.tok.r_pill, seg.w, seg.h, scale);
        fill_rounded_rect(surf, seg.x, seg.y, seg.w, seg.h, seg_rad, pal.bar_bg);
        stroke_rounded_rect(surf, seg.x, seg.y, seg.w, seg.h, seg_rad, bdr, pal.bar_line);

        for (idx, tr_opt, lbl) in [(0, Some(tab0), tab0_lbl), (1, tab1, tab1_lbl)] {
            if let Some(tr) = tr_opt {
                let active = tab == idx;
                let tr_rad = ModernTokens::radius_px(pal.tok.r_pill, tr.w, tr.h, scale);
                if active {
                    fill_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, tr_rad, pal.tile_sel);
                    let abdr = mix_rgb(pal.bar_line, pal.accent, 0.55);
                    stroke_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, tr_rad, bdr, abdr);
                } else if tr.contains(hx, hy) {
                    fill_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, tr_rad, pal.hover);
                }
                let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
                let fg = if active { pal.text } else { pal.text_dim };
                let tw = text.measure_width(lbl, 12.0, scale, role);
                let (_, _, lh) = text.line_metrics(12.0, scale, role);
                draw_text_line(
                    surf, text, tr.x + (tr.w - tw) / 2, tr.y + (tr.h - lh) / 2,
                    tr.w - 4, lbl, (12.0, scale, role, fg),
                );
            }
        }

        // Elevated Code C body card
        let body = Rect::new(
            pad,
            pad + tab_h + s(12),
            w as i32 - 2 * pad,
            h as i32 - pad - tab_h - s(64),
        );
        draw_card(surf, body.x, body.y, body.w, body.h, scale, &pal.tok);

        let mut prefs_btn = None;
        let mut devmgr_btn = None;
        if tab == 0 {
            let well_sz = s(56);
            let well_r = ModernTokens::radius_px(pal.tok.r_tile, well_sz, well_sz, scale);
            fill_rounded_rect(surf, body.x + pad, body.y + pad, well_sz, well_sz, well_r, pal.tok.card2);
            stroke_rounded_rect(surf, body.x + pad, body.y + pad, well_sz, well_sz, well_r, bdr, pal.bar_line);
            let icon_sz = s(40) as u32;
            let pm = pics.get(tile.slot(), icon_sz, tile.default, !tile.problem.is_empty(), pal.text);
            let ioff = (well_sz - icon_sz as i32) / 2;
            surf.blit_icon(body.x + pad + ioff, body.y + pad + ioff, &pm);

            let title_x = body.x + pad + well_sz + s(12);
            let title_w = (body.w - well_sz - 3 * pad).max(s(60));
            draw_text_line(
                surf, text, title_x, body.y + pad + s(4),
                title_w, &tile.name, (15.0, scale, FontRole::UiBold, pal.text),
            );
            let badge_y = body.y + pad + s(28);
            let mut bx = title_x;
            if tile.default {
                let (bw, _) = draw_pill_badge(
                    surf, text, bx, badge_y, i18n::tr("Default printer"),
                    pal.pill_ok_bg, pal.pill_ok_fg, Some(pal.tok.success), scale, pal,
                );
                bx += bw + s(6);
            }
            if !tile.problem.is_empty() {
                draw_pill_badge(
                    surf, text, bx, badge_y, i18n::tr("Attention"),
                    pal.pill_warn_bg, pal.pill_warn_fg, Some(pal.tok.warning), scale, pal,
                );
            } else if !tile.default {
                draw_pill_badge(
                    surf, text, bx, badge_y, i18n::tr_dyn(tile.category()).as_ref(),
                    pal.pill_muted_bg, pal.pill_muted_fg, None, scale, pal,
                );
            }

            let sep_y = body.y + pad + well_sz + s(12);
            surf.fill_rect(body.x + pad, sep_y, body.w - 2 * pad, bdr, pal.bar_line);

            let mut y = sep_y + s(12);
            let max_key_w = rows
                .iter()
                .map(|(k, _)| text.measure_width(&format!("{k}:"), 12.0, scale, FontRole::UiRegular))
                .max()
                .unwrap_or(0)
                + s(6);
            let key_w = max_key_w.clamp(s(100), (body.w * 42) / 100);
            let val_x = body.x + pad + key_w + s(8);
            let val_w = body.w - 2 * pad - key_w - s(8);
            let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            for (k, v) in &rows {
                if y + lh > body.y + body.h - s(48) {
                    break;
                }
                draw_text_line(surf, text, body.x + pad, y, key_w, &format!("{k}:"), (12.0, scale, FontRole::UiRegular, pal.label_dim));
                let wrapped = wrap_lines(text, v, val_w, 12.0, scale, FontRole::UiRegular, 2);
                for (li, line) in wrapped.iter().enumerate() {
                    draw_text_line(surf, text, val_x, y + li as i32 * (lh + s(2)), val_w, line, (12.0, scale, FontRole::UiRegular, pal.text));
                }
                y += (wrapped.len().max(1) as i32) * (lh + s(2)) + s(6);
            }
            if tile.actions.iter().any(|a| a == "prefs") {
                let plbl = i18n::tr("Printing preferences...");
                let pw = (text.measure_width(plbl, 12.0, scale, FontRole::UiRegular) + s(28))
                    .max(s(180))
                    .min(body.w - 2 * pad);
                let pb = Rect::new(body.x + pad, (y + s(8)).min(body.y + body.h - s(40)), pw, s(30));
                draw_button(surf, text, pb, plbl, scale, pal, pb.contains(hx, hy), true, ButtonStyle::Secondary);
                prefs_btn = Some(pb);
            }
        } else {
            let mut y = body.y + pad;
            draw_text_line(surf, text, body.x + pad, y, body.w - 2 * pad, i18n::tr("Device functions"), (12.5, scale, FontRole::UiBold, pal.text));
            y += s(24);
            let tbl = Rect::new(body.x + pad, y, body.w - 2 * pad, s(166));
            let tbl_r = ModernTokens::radius_px(pal.tok.r_input, tbl.w, tbl.h, scale);
            fill_rounded_rect(surf, tbl.x, tbl.y, tbl.w, tbl.h, tbl_r, pal.field);
            let hdr_h = s(26);
            fill_rounded_rect(surf, tbl.x + bdr, tbl.y + bdr, tbl.w - 2 * bdr, hdr_h, (tbl_r - 1).max(0), pal.bar_bg);
            surf.fill_rect(tbl.x + bdr, tbl.y + hdr_h, tbl.w - 2 * bdr, bdr, pal.bar_line);
            stroke_rounded_rect(surf, tbl.x, tbl.y, tbl.w, tbl.h, tbl_r, bdr, pal.bar_line);
            let col2 = tbl.x + (tbl.w * 56) / 100;
            let (_, _, hlh) = text.line_metrics(11.5, scale, FontRole::UiBold);
            draw_text_line(surf, text, tbl.x + s(10), tbl.y + (hdr_h - hlh) / 2, col2 - tbl.x - s(14), i18n::tr("Name"), (11.5, scale, FontRole::UiBold, pal.text_dim));
            draw_text_line(surf, text, col2 + s(8), tbl.y + (hdr_h - hlh) / 2, tbl.x + tbl.w - col2 - s(14), i18n::tr("Type"), (11.5, scale, FontRole::UiBold, pal.text_dim));
            let mut ry = tbl.y + hdr_h + s(5);
            let row_h = s(24);
            let funcs: Vec<(String, String)> = if tile.functions.is_empty() {
                vec![(tile.category().to_string(), tile.name.clone())]
            } else {
                tile.functions.clone()
            };
            for (cat, fname) in &funcs {
                if ry + row_h > tbl.y + tbl.h - s(2) {
                    break;
                }
                draw_text_line(surf, text, tbl.x + s(10), ry + s(3), col2 - tbl.x - s(14), fname, (11.5, scale, FontRole::UiRegular, pal.text));
                draw_text_line(surf, text, col2 + s(8), ry + s(3), tbl.x + tbl.w - col2 - s(14), i18n::tr_dyn(cat).as_ref(), (11.5, scale, FontRole::UiRegular, pal.text_dim));
                ry += row_h;
            }
            y = tbl.y + tbl.h + s(14);
            let st_lbl = i18n::tr("Status:");
            let loc_lbl = i18n::tr("Location:");
            let hw_kw = text
                .measure_width(st_lbl, 12.0, scale, FontRole::UiRegular)
                .max(text.measure_width(loc_lbl, 12.0, scale, FontRole::UiRegular))
                + s(6);
            let hw_kw = hw_kw.clamp(s(74), (body.w * 35) / 100);
            let hw_vx = body.x + pad + hw_kw + s(6);
            let hw_vw = (body.w - 2 * pad - hw_kw - s(6)).max(s(80));
            draw_text_line(surf, text, body.x + pad, y, hw_kw, st_lbl, (12.0, scale, FontRole::UiRegular, pal.label_dim));
            draw_text_line(surf, text, hw_vx, y, hw_vw, &localize_status(&tile.status), (12.0, scale, FontRole::UiRegular, pal.text));
            y += s(22);
            if let Some(ref dp) = tile.devpath {
                draw_text_line(surf, text, body.x + pad, y, hw_kw, loc_lbl, (12.0, scale, FontRole::UiRegular, pal.label_dim));
                draw_text_line(surf, text, hw_vx, y, hw_vw, dp, (11.0, scale, FontRole::UiRegular, pal.text));
            }
            let dlabel = i18n::tr(if tile.devpath.is_some() {
                "Device Manager properties"
            } else {
                "Open Device Manager"
            });
            let dw = (text.measure_width(dlabel, 12.0, scale, FontRole::UiRegular) + s(28))
                .max(s(196))
                .min(body.w - 2 * pad);
            let db = Rect::new(body.x + body.w - pad - dw, body.y + body.h - pad - s(30), dw, s(30));
            draw_button(surf, text, db, dlabel, scale, pal, db.contains(hx, hy), true, ButtonStyle::Secondary);
            devmgr_btn = Some(db);
        }

        let ok_lbl = i18n::tr("OK");
        let ok_w = (text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold) + s(32)).max(s(88));
        let ok_btn = Rect::new(w as i32 - pad - ok_w, h as i32 - pad - s(30), ok_w, s(30));
        draw_button(surf, text, ok_btn, ok_lbl, scale, pal, ok_btn.contains(hx, hy), true, ButtonStyle::Primary);
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        (tab0, tab1, prefs_btn, devmgr_btn, ok_btn)
    };

    let mut rects = paint(&mut surf, text, pics, w, h, tab, hx, hy);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let _ = surf.present(conn, win.window, win.gc, win.depth);

    let mut done = false;
    while !done {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == win.window {
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    } else if e.window == parent {
                        repaint_parent();
                    }
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as u32 != w || e.height as u32 != h {
                        w = e.width as u32;
                        h = e.height as u32;
                        rects = paint(&mut surf, text, pics, w, h, tab, hx, hy);
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hx = e.event_x as i32;
                    hy = e.event_y as i32;
                    let on_ptr = rects.0.contains(hx, hy)
                        || rects.1.map(|r| r.contains(hx, hy)).unwrap_or(false)
                        || rects.2.map(|r| r.contains(hx, hy)).unwrap_or(false)
                        || rects.3.map(|r| r.contains(hx, hy)).unwrap_or(false)
                        || rects.4.contains(hx, hy);
                    cursors.set(conn, win.window, if on_ptr { CursorKind::Pointer } else { CursorKind::Arrow });
                    rects = paint(&mut surf, text, pics, w, h, tab, hx, hy);
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let px = e.event_x as i32;
                    let py = e.event_y as i32;
                    if rects.0.contains(px, py) {
                        tab = 0;
                        rects = paint(&mut surf, text, pics, w, h, tab, hx, hy);
                    } else if rects.1.map(|r| r.contains(px, py)).unwrap_or(false) {
                        tab = 1;
                        rects = paint(&mut surf, text, pics, w, h, tab, hx, hy);
                    } else if rects.2.map(|r| r.contains(px, py)).unwrap_or(false) {
                        outcome = DialogOutcome::OpenPrefs(Box::new(tile.clone()));
                        done = true;
                    } else if rects.3.map(|r| r.contains(px, py)).unwrap_or(false) {
                        outcome = DialogOutcome::OpenDevmgr(tile.devpath.clone());
                        done = true;
                    } else if rects.4.contains(px, py) {
                        done = true;
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    if pkeys.is_keycode(e.detail, XK_ESCAPE) || pkeys.is_keycode(e.detail, XK_RETURN) {
                        done = true;
                    } else if pkeys.is_keycode(e.detail, XK_TAB) && has_hw {
                        tab = 1 - tab;
                        rects = paint(&mut surf, text, pics, w, h, tab, hx, hy);
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete_window =>
                {
                    done = true;
                }
                _ => {}
            }
        }
        if !done && wait_x11_event(conn, -1) {
            done = true;
        }
    }

    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
    outcome
}

// =========================================================================
// 2. Troubleshoot Dialog (Read-only checks)
// =========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_troubleshoot(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    tile: &Tile,
    page: Option<&Page>,
    text: &mut TextEngine,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let title = format!("{}: {}", i18n::tr("Troubleshoot"), tile.name);
    let Ok(win) = spawn_transient_dialog(conn, screen_num, parent, &title, s(560) as u32, s(380) as u32) else {
        return;
    };
    let results = troubleshoot::checks(tile, page);
    let bad: Vec<_> = results.iter().filter(|r| !r.ok).collect();
    let summary = if bad.is_empty() {
        i18n::tr("No problems were found.").to_string()
    } else if i18n::current_locale() == "en" {
        format!(
            "Found {} problem{}. {}",
            bad.len(),
            if bad.len() == 1 { "" } else { "s" },
            bad[0].answer
        )
    } else {
        format!(
            "{}: {} — {}",
            i18n::tr("Problems"),
            bad.len(),
            localize_status(&bad[0].answer)
        )
    };

    let has_problems = !bad.is_empty();
    let mut surf = ShmSurface::new(conn);
    let mut w = s(560) as u32;
    let mut h = s(380) as u32;
    let mut hx = -1i32;
    let mut hy = -1i32;
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(conn);

    let paint = |surf: &mut ShmSurface, text: &mut TextEngine, w: u32, h: u32, hx: i32, hy: i32| -> Rect {
        surf.ensure_size(conn, w, h);
        surf.clear(pal.window);
        let pad = s(14);
        let bdr = s(1).max(1);
        draw_text_line(
            surf, text, pad, pad, w as i32 - 2 * pad,
            i18n::tr("These checks only look; they change nothing."),
            (12.0, scale, FontRole::UiRegular, pal.text_dim),
        );
        let tbl = Rect::new(pad, pad + s(24), w as i32 - 2 * pad, h as i32 - pad - s(134));
        draw_card(surf, tbl.x, tbl.y, tbl.w, tbl.h, scale, &pal.tok);
        let hdr_h = s(28);
        let tbl_r = ModernTokens::radius_px(pal.tok.r_card, tbl.w, tbl.h, scale);
        fill_rounded_rect(surf, tbl.x + bdr, tbl.y + bdr, tbl.w - 2 * bdr, hdr_h, (tbl_r - 1).max(0), pal.bar_bg);
        surf.fill_rect(tbl.x + bdr, tbl.y + hdr_h, tbl.w - 2 * bdr, bdr, pal.bar_line);

        let ok_lbl = i18n::tr("OK");
        let issue_lbl = i18n::tr("Issue");
        let max_badge_w = text
            .measure_width(ok_lbl, 10.5, scale, FontRole::UiBold)
            .max(text.measure_width(issue_lbl, 10.5, scale, FontRole::UiBold))
            + s(30);
        let max_chk_w = results
            .iter()
            .map(|r| text.measure_width(i18n::tr_dyn(&r.check).as_ref(), 11.5, scale, FontRole::UiRegular))
            .max()
            .unwrap_or(0);
        let col1_w = (s(10) + max_badge_w + s(8) + max_chk_w + s(12)).clamp(s(190), (tbl.w * 46) / 100);
        let col2 = tbl.x + col1_w;
        let (_, _, hlh) = text.line_metrics(11.5, scale, FontRole::UiBold);
        draw_text_line(surf, text, tbl.x + s(12), tbl.y + (hdr_h - hlh) / 2, col2 - tbl.x - s(16), i18n::tr("Check"), (11.5, scale, FontRole::UiBold, pal.text_dim));
        draw_text_line(surf, text, col2 + s(8), tbl.y + (hdr_h - hlh) / 2, tbl.x + tbl.w - col2 - s(16), i18n::tr("Answer"), (11.5, scale, FontRole::UiBold, pal.text_dim));

        let mut ry = tbl.y + hdr_h + s(8);
        let (_, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        for r in &results {
            if ry + lh > tbl.y + tbl.h - s(6) {
                break;
            }
            let (lbl, pbg, pfg, pdot) = if r.ok {
                (ok_lbl, pal.pill_ok_bg, pal.pill_ok_fg, pal.tok.success)
            } else {
                (issue_lbl, pal.pill_danger_bg, pal.pill_danger_fg, pal.tok.danger)
            };
            let (pw, ph) = draw_pill_badge(
                surf, text, tbl.x + s(10), ry - s(2), lbl, pbg, pfg, Some(pdot), scale, pal,
            );
            let chk_x = tbl.x + s(10) + pw + s(8);
            draw_text_line(
                surf, text, chk_x, ry + (ph - lh) / 2 - s(2),
                (col2 - chk_x - s(8)).max(s(24)), i18n::tr_dyn(&r.check).as_ref(), (11.5, scale, FontRole::UiRegular, pal.text),
            );
            let ans_tr = localize_status(&r.answer);
            let lines = wrap_lines(text, &ans_tr, tbl.x + tbl.w - col2 - s(16), 11.5, scale, FontRole::UiRegular, 2);
            for (li, l) in lines.iter().enumerate() {
                draw_text_line(
                    surf, text, col2 + s(8), ry + li as i32 * (lh + s(2)),
                    tbl.x + tbl.w - col2 - s(16), l, (11.5, scale, FontRole::UiRegular, pal.text),
                );
            }
            let row_step = ((lines.len().max(1) as i32) * (lh + s(2))).max(ph);
            ry += row_step + s(8);
        }

        let sum_r = Rect::new(pad, tbl.y + tbl.h + s(10), w as i32 - 2 * pad, s(48));
        let (sbg, sbdr, sbar) = if has_problems {
            (pal.banner, pal.banner_line, pal.tok.warning)
        } else {
            (
                pal.pill_ok_bg,
                mix_rgb(pal.bar_line, pal.tok.success, 0.50),
                pal.tok.success,
            )
        };
        draw_tinted_card(surf, sum_r, sbg, sbdr, sbar, scale, &pal.tok);
        let slines = wrap_lines(text, &summary, sum_r.w - s(28), 11.5, scale, FontRole::UiRegular, 2);
        let sy0 = sum_r.y + (sum_r.h - slines.len() as i32 * (lh + s(2))) / 2;
        for (li, l) in slines.iter().enumerate() {
            draw_text_line(
                surf, text, sum_r.x + s(18), sy0 + li as i32 * (lh + s(2)),
                sum_r.w - s(28), l, (11.5, scale, FontRole::UiRegular, pal.text),
            );
        }

        let close_lbl = i18n::tr("Close");
        let close_w = (text.measure_width(close_lbl, 12.0, scale, FontRole::UiBold) + s(32)).max(s(92));
        let close_btn = Rect::new(w as i32 - pad - close_w, h as i32 - pad - s(30), close_w, s(30));
        draw_button(surf, text, close_btn, close_lbl, scale, pal, close_btn.contains(hx, hy), true, ButtonStyle::Primary);
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        close_btn
    };

    let mut close_btn = paint(&mut surf, text, w, h, hx, hy);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let _ = surf.present(conn, win.window, win.gc, win.depth);

    let mut done = false;
    while !done {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == win.window {
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    } else if e.window == parent {
                        repaint_parent();
                    }
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as u32 != w || e.height as u32 != h {
                        w = e.width as u32;
                        h = e.height as u32;
                        close_btn = paint(&mut surf, text, w, h, hx, hy);
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hx = e.event_x as i32;
                    hy = e.event_y as i32;
                    cursors.set(conn, win.window, if close_btn.contains(hx, hy) { CursorKind::Pointer } else { CursorKind::Arrow });
                    close_btn = paint(&mut surf, text, w, h, hx, hy);
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    if close_btn.contains(e.event_x as i32, e.event_y as i32) {
                        done = true;
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    if pkeys.is_keycode(e.detail, XK_ESCAPE) || pkeys.is_keycode(e.detail, XK_RETURN) {
                        done = true;
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete_window =>
                {
                    done = true;
                }
                _ => {}
            }
        }
        if !done && wait_x11_event(conn, -1) {
            done = true;
        }
    }

    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
}

// =========================================================================
// 3. Print Queue Window ("See what's printing")
// =========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_queue(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    initial_tile: &Tile,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    pics: &mut Pictures,
    scale: f32,
    light: bool,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> DialogOutcome {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let mut tile = initial_tile.clone();
    let Some(q0) = tile.tile_ref.queue.clone() else {
        return DialogOutcome::Closed;
    };
    let qname = q0.name.clone();
    let mut w = s(720) as u32;
    let mut h = s(300) as u32;
    let paused_suf = format!(" — {}", i18n::tr("Paused"));
    let title = format!("{}{}", tile.name, if q0.state == 5 { paused_suf.as_str() } else { "" });
    let Ok(win) = spawn_transient_dialog(conn, screen_num, parent, &title, w, h) else {
        return DialogOutcome::Closed;
    };
    let mut surf = ShmSurface::new(conn);
    let mut selected: Option<usize> = None;
    let mut hx = -1i32;
    let mut hy = -1i32;
    let mut status_msg = String::new();
    let mut changed = false;
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut outcome = DialogOutcome::Closed;

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 tile: &Tile,
                 selected: Option<usize>,
                 status_msg: &str,
                 w: u32,
                 h: u32,
                 hx: i32,
                 hy: i32|
     -> (Rect, Rect, Rect, Vec<Rect>) {
        surf.ensure_size(conn, w, h);
        surf.clear(pal.window);
        let bdr = s(1).max(1);
        let pad = s(10);
        let mb_h = s(32);
        surf.fill_rect(0, 0, w as i32, mb_h, pal.bar_bg);
        surf.fill_rect(0, mb_h - bdr, w as i32, bdr, pal.bar_line);

        let p_lbl = i18n::tr("Printer");
        let d_lbl = i18n::tr("Document");
        let pw_btn = (text.measure_width(p_lbl, 12.0, scale, FontRole::UiRegular) + s(24)).max(s(68));
        let dw_btn = (text.measure_width(d_lbl, 12.0, scale, FontRole::UiRegular) + s(24)).max(s(86));
        let m_printer = Rect::new(s(8), s(4), pw_btn, mb_h - s(8));
        let m_doc = Rect::new(m_printer.x + m_printer.w + s(4), s(4), dw_btn, mb_h - s(8));
        for (mr, lbl) in [(m_printer, p_lbl), (m_doc, d_lbl)] {
            if mr.contains(hx, hy) {
                let rad = ModernTokens::radius_px(pal.tok.r_pill, mr.w, mr.h, scale);
                fill_rounded_rect(surf, mr.x, mr.y, mr.w, mr.h, rad, pal.hover);
                stroke_rounded_rect(surf, mr.x, mr.y, mr.w, mr.h, rad, bdr, pal.button_border_hover);
            }
            let tw = text.measure_width(lbl, 12.0, scale, FontRole::UiRegular);
            let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            draw_text_line(surf, text, mr.x + (mr.w - tw) / 2, mr.y + (mr.h - lh) / 2, mr.w - 4, lbl, (12.0, scale, FontRole::UiRegular, pal.text));
        }

        let paused_q = tile.tile_ref.queue.as_ref().map(|q| q.state == 5).unwrap_or(false);
        let jobs = tile.tile_ref.queue.as_ref().map(|q| q.jobs.as_slice()).unwrap_or(&[]);
        let (qlbl, qbg, qfg, qdot) = if paused_q {
            (i18n::tr("Paused"), pal.pill_warn_bg, pal.pill_warn_fg, pal.tok.warning)
        } else if jobs.iter().any(|j| j.printing) {
            (i18n::tr("Printing"), pal.pill_accent_bg, pal.pill_accent_fg, pal.accent)
        } else {
            (i18n::tr("Ready"), pal.pill_ok_bg, pal.pill_ok_fg, pal.tok.success)
        };
        let qw_est = text.measure_width(qlbl, 10.5, scale, FontRole::UiBold) + s(28);
        let qph = s(20);
        draw_pill_badge(
            surf, text, (w as i32 - s(10) - qw_est).max(m_doc.x + m_doc.w + s(8)), (mb_h - qph) / 2,
            qlbl, qbg, qfg, Some(qdot), scale, pal,
        );

        let sb_h = s(26);
        let tbl = Rect::new(pad, mb_h + pad, w as i32 - 2 * pad, (h as i32 - mb_h - sb_h - 2 * pad).max(s(60)));
        draw_card(surf, tbl.x, tbl.y, tbl.w, tbl.h, scale, &pal.tok);
        let hdr_h = s(28);
        let tbl_r = ModernTokens::radius_px(pal.tok.r_card, tbl.w, tbl.h, scale);
        fill_rounded_rect(surf, tbl.x + bdr, tbl.y + bdr, tbl.w - 2 * bdr, hdr_h, (tbl_r - 1).max(0), pal.bar_bg);
        surf.fill_rect(tbl.x + bdr, tbl.y + hdr_h, tbl.w - 2 * bdr, bdr, pal.bar_line);

        let inner_w = tbl.w - 2 * bdr;
        let x0 = tbl.x + bdr;
        let cols = [
            (x0, (inner_w * 32) / 100, i18n::tr("Document Name")),
            (x0 + (inner_w * 32) / 100, (inner_w * 17) / 100, i18n::tr("Status")),
            (x0 + (inner_w * 49) / 100, (inner_w * 14) / 100, i18n::tr("Owner")),
            (x0 + (inner_w * 63) / 100, (inner_w * 13) / 100, i18n::tr("Size")),
            (x0 + (inner_w * 76) / 100, inner_w - (inner_w * 76) / 100, i18n::tr("Submitted")),
        ];
        let (_, _, hlh) = text.line_metrics(11.5, scale, FontRole::UiBold);
        for (cx, cw, lbl) in cols {
            draw_text_line(surf, text, cx + s(10), tbl.y + (hdr_h - hlh) / 2, cw - s(14), lbl, (11.5, scale, FontRole::UiBold, pal.text_dim));
        }

        let mut row_rects = Vec::new();
        let row_h = s(28);
        let (_, _, rlh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        if jobs.is_empty() {
            let empty_msg = i18n::tr("No documents in the print queue.");
            let ew = text.measure_width(empty_msg, 12.0, scale, FontRole::UiRegular);
            draw_text_line(
                surf, text, tbl.x + (tbl.w - ew) / 2, tbl.y + hdr_h + (tbl.h - hdr_h - rlh) / 2,
                tbl.w - s(24), empty_msg, (12.0, scale, FontRole::UiRegular, pal.text_dim),
            );
        } else {
            for (idx, j) in jobs.iter().enumerate() {
                let ry = tbl.y + hdr_h + s(4) + idx as i32 * row_h;
                if ry + row_h > tbl.y + tbl.h - s(4) {
                    break;
                }
                let rr = Rect::new(tbl.x + s(6), ry, tbl.w - s(12), row_h - s(2));
                let rrad = ModernTokens::radius_px(pal.tok.r_input, rr.w, rr.h, scale);
                let is_sel = selected == Some(idx);
                if is_sel {
                    fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, rrad, pal.tile_sel);
                    let abw = ((pal.tok.accent_bar_w as f32) * scale).round().max(3.0) as i32;
                    let abh = (rr.h - s(8)).max(abw);
                    fill_rounded_rect(surf, rr.x + s(2), rr.y + (rr.h - abh) / 2, abw, abh, abw / 2, pal.accent);
                } else if rr.contains(hx, hy) {
                    fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, rrad, pal.tile_hover);
                }
                let title_txt = if j.title.is_empty() { &j.id } else { &j.title };
                let ty = rr.y + (rr.h - rlh) / 2;
                draw_text_line(surf, text, cols[0].0 + s(10), ty, cols[0].1 - s(14), title_txt, (11.5, scale, FontRole::UiRegular, pal.text));
                if j.held {
                    draw_pill_badge(surf, text, cols[1].0 + s(6), rr.y + (rr.h - s(20)) / 2, i18n::tr("Paused"), pal.pill_warn_bg, pal.pill_warn_fg, Some(pal.tok.warning), scale, pal);
                } else if j.printing {
                    draw_pill_badge(surf, text, cols[1].0 + s(6), rr.y + (rr.h - s(20)) / 2, i18n::tr("Printing"), pal.pill_accent_bg, pal.pill_accent_fg, Some(pal.accent), scale, pal);
                }
                draw_text_line(surf, text, cols[2].0 + s(10), ty, cols[2].1 - s(14), &j.user, (11.5, scale, FontRole::UiRegular, pal.text));
                draw_text_line(surf, text, cols[3].0 + s(10), ty, cols[3].1 - s(14), &format_size(j.size), (11.5, scale, FontRole::UiRegular, pal.text_dim));
                draw_text_line(surf, text, cols[4].0 + s(10), ty, cols[4].1 - s(14), &j.date, (11.5, scale, FontRole::UiRegular, pal.text_dim));
                row_rects.push(rr);
            }
        }

        // Status bar
        let sb_y = h as i32 - sb_h;
        surf.fill_rect(0, sb_y, w as i32, sb_h, pal.bar_bg);
        surf.fill_rect(0, sb_y, w as i32, bdr, pal.bar_line);
        let msg = if status_msg.is_empty() {
            if jobs.is_empty() {
                i18n::tr("No documents in the print queue.").to_string()
            } else if i18n::current_locale() == "en" {
                format!("{} document(s) in queue", jobs.len())
            } else {
                format!("{}: {}", i18n::tr("Documents"), jobs.len())
            }
        } else {
            localize_status(status_msg)
        };
        draw_text_line(surf, text, s(12), sb_y + (sb_h - rlh) / 2, w as i32 - s(24), &msg, (11.5, scale, FontRole::UiRegular, pal.text_dim));

        let _ = surf.present(conn, win.window, win.gc, win.depth);
        (m_printer, m_doc, tbl, row_rects)
    };

    let reload_tile = |tile: &mut Tile, qname: &str, win_id: Window| -> bool {
        let p = Page::read_live();
        if let Some(updated) = p.by_id(&format!("printer:{qname}")) {
            *tile = updated.clone();
            let paused = tile.tile_ref.queue.as_ref().map(|q| q.state == 5).unwrap_or(false);
            let suf = format!(" — {}", i18n::tr("Paused"));
            let tstr = format!("{}{}", tile.name, if paused { suf.as_str() } else { "" });
            window_geom::set_window_title(conn, win_id, &tstr);
            true
        } else {
            false
        }
    };

    let mut rects = paint(&mut surf, text, &tile, selected, &status_msg, w, h, hx, hy);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let _ = surf.present(conn, win.window, win.gc, win.depth);

    let mut done = false;
    while !done {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == win.window {
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    } else if e.window == parent {
                        repaint_parent();
                    }
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as u32 != w || e.height as u32 != h {
                        w = e.width as u32;
                        h = e.height as u32;
                        rects = paint(&mut surf, text, &tile, selected, &status_msg, w, h, hx, hy);
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hx = e.event_x as i32;
                    hy = e.event_y as i32;
                    let on_ptr = rects.0.contains(hx, hy) || rects.1.contains(hx, hy);
                    cursors.set(conn, win.window, if on_ptr { CursorKind::Pointer } else { CursorKind::Arrow });
                    rects = paint(&mut surf, text, &tile, selected, &status_msg, w, h, hx, hy);
                }
                Event::ButtonPress(e) if e.event == win.window => {
                    let px = e.event_x as i32;
                    let py = e.event_y as i32;
                    let (root_x, root_y) = (e.root_x as i32, e.root_y as i32);

                    if e.detail == 1 && (rects.0.contains(px, py) || rects.1.contains(px, py)) {
                        let mut active_menu = if rects.0.contains(px, py) { 0usize } else { 1usize };
                        let win_pos = conn
                            .translate_coordinates(win.window, win.root, 0, 0)
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .map(|r| (r.dst_x as i32, r.dst_y as i32))
                            .unwrap_or((0, 0));
                        let mb_rects = [
                            (win_pos.0 + rects.0.x, win_pos.1 + rects.0.y, rects.0.w, rects.0.h),
                            (win_pos.0 + rects.1.x, win_pos.1 + rects.1.y, rects.1.w, rects.1.h),
                        ];
                        loop {
                            let paused = tile.tile_ref.queue.as_ref().map(|q| q.state == 5).unwrap_or(false);
                            let jobs = tile.tile_ref.queue.as_ref().map(|q| q.jobs.as_slice()).unwrap_or(&[]);
                            let sel_job = selected.and_then(|i| jobs.get(i));
                            let items = if active_menu == 0 {
                                vec![
                                    MenuItem::action("set_default", i18n::tr("Set As Default Printer"))
                                        .with_enabled(!tile.default)
                                        .with_mark(if tile.default { MenuMark::Check } else { MenuMark::None }),
                                    MenuItem::action("prefs", i18n::tr("Printing Preferences...")),
                                    MenuItem::Separator,
                                    MenuItem::action("pause_printer", i18n::tr("Pause Printing"))
                                        .with_mark(if paused { MenuMark::Check } else { MenuMark::None }),
                                    MenuItem::action("cancel_all", i18n::tr("Cancel All Documents"))
                                        .with_enabled(!jobs.is_empty()),
                                    MenuItem::Separator,
                                    MenuItem::action("properties", i18n::tr("Properties")),
                                    MenuItem::Separator,
                                    MenuItem::action("close", i18n::tr("Close")),
                                ]
                            } else {
                                vec![
                                    MenuItem::action("hold", i18n::tr("Pause"))
                                        .with_enabled(sel_job.map(|j| !j.held).unwrap_or(false)),
                                    MenuItem::action("release", i18n::tr("Resume"))
                                        .with_enabled(sel_job.map(|j| j.held).unwrap_or(false)),
                                    MenuItem::action("restart", i18n::tr("Restart"))
                                        .with_enabled(sel_job.is_some()),
                                    MenuItem::Separator,
                                    MenuItem::action("cancel", i18n::tr("Cancel"))
                                        .with_enabled(sel_job.is_some()),
                                ]
                            };
                            let ax = mb_rects[active_menu].0;
                            let ay = mb_rects[active_menu].1 + mb_rects[active_menu].3;
                            let mut re_expose = || {
                                let _ = surf.present(conn, win.window, win.gc, win.depth);
                            };
                            match show_menubar_menu_with_expose(
                                conn, screen_num, text, icons, &items, ax, ay, scale,
                                None, Some(light), Some(&mut re_expose), &mb_rects, active_menu,
                            ) {
                                MenuOutcome::SwitchMenu(next) => {
                                    active_menu = next;
                                    continue;
                                }
                                MenuOutcome::Picked(cmd) => {
                                    let job_ref = sel_job.cloned();
                                    match cmd.as_str() {
                                        "close" => done = true,
                                        "prefs" => {
                                            let mut re = || { let _ = surf.present(conn, win.window, win.gc, win.depth); };
                                            show_prefs(conn, screen_num, win.window, &tile, text, scale, pal, &mut re);
                                            let _ = reload_tile(&mut tile, &qname, win.window);
                                            changed = true;
                                        }
                                        "properties" => {
                                            let mut re = || { let _ = surf.present(conn, win.window, win.gc, win.depth); };
                                            let _ = show_properties_modal(conn, screen_num, win.window, &tile, text, pics, scale, pal, &mut re);
                                        }
                                        "set_default" => {
                                            match actions::perform(PerformAction::SetDefault(tile.clone())) {
                                                Ok(m) => { status_msg = m; changed = true; let _ = reload_tile(&mut tile, &qname, win.window); }
                                                Err(e) => status_msg = e,
                                            }
                                        }
                                        "pause_printer" => {
                                            let act = if paused {
                                                PerformAction::ResumePrinter { name: qname.clone() }
                                            } else {
                                                PerformAction::PausePrinter { name: qname.clone() }
                                            };
                                            match actions::perform(act) {
                                                Ok(_) => { status_msg.clear(); changed = true; let _ = reload_tile(&mut tile, &qname, win.window); }
                                                Err(e) => status_msg = e,
                                            }
                                        }
                                        "cancel_all" => {
                                            let mut re = || { let _ = surf.present(conn, win.window, win.gc, win.depth); };
                                            let body = if i18n::current_locale() == "en" {
                                                format!("Are you sure you want to cancel all documents of {}?", tile.name)
                                            } else {
                                                format!("{} ({})", i18n::tr("Cancel all documents?"), tile.name)
                                            };
                                            if dialogs::show_confirm_dialog(conn, screen_num, win.window, text, scale, light, &ConfirmOpts {
                                                title: i18n::tr("Printers"), heading: i18n::tr("Cancel all documents?"), body: &body,
                                                confirm_label: i18n::tr("Yes"), cancel_label: i18n::tr("No"), danger: true,
                                            }, &mut re) {
                                                match actions::perform(PerformAction::CancelAll { name: qname.clone() }) {
                                                    Ok(_) => { selected = None; status_msg.clear(); changed = true; let _ = reload_tile(&mut tile, &qname, win.window); }
                                                    Err(e) => status_msg = e,
                                                }
                                            }
                                        }
                                        "hold" | "release" | "restart" | "cancel" => {
                                            if let Some(j) = job_ref {
                                                let ok_go = if cmd == "cancel" {
                                                    let mut re = || { let _ = surf.present(conn, win.window, win.gc, win.depth); };
                                                    let jn = if j.title.is_empty() { &j.id } else { &j.title };
                                                    let body = if i18n::current_locale() == "en" {
                                                        format!("Are you sure you want to cancel the document {jn}?")
                                                    } else {
                                                        format!("{} ({jn})", i18n::tr("Cancel document?"))
                                                    };
                                                    dialogs::show_confirm_dialog(conn, screen_num, win.window, text, scale, light, &ConfirmOpts {
                                                        title: i18n::tr("Printers"), heading: i18n::tr("Cancel document?"), body: &body,
                                                        confirm_label: i18n::tr("Yes"), cancel_label: i18n::tr("No"), danger: true,
                                                    }, &mut re)
                                                } else {
                                                    true
                                                };
                                                if ok_go {
                                                    let act = match cmd.as_str() {
                                                        "hold" => PerformAction::HoldJob { job: j.id },
                                                        "release" => PerformAction::ReleaseJob { job: j.id },
                                                        "restart" => PerformAction::RestartJob { job: j.id },
                                                        _ => PerformAction::CancelJob { job: j.id },
                                                    };
                                                    match actions::perform(act) {
                                                        Ok(_) => { status_msg.clear(); changed = true; let _ = reload_tile(&mut tile, &qname, win.window); }
                                                        Err(e) => status_msg = e,
                                                    }
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                    rects = paint(&mut surf, text, &tile, selected, &status_msg, w, h, hx, hy);
                                    break;
                                }
                                MenuOutcome::Closed => break,
                            }
                        }
                    } else if e.detail == 1 {
                        selected = rects.3.iter().position(|r| r.contains(px, py));
                        rects = paint(&mut surf, text, &tile, selected, &status_msg, w, h, hx, hy);
                    } else if e.detail == 3 {
                        if let Some(idx) = rects.3.iter().position(|r| r.contains(px, py)) {
                            selected = Some(idx);
                            rects = paint(&mut surf, text, &tile, selected, &status_msg, w, h, hx, hy);
                            let job = tile.tile_ref.queue.as_ref().and_then(|q| q.jobs.get(idx)).cloned();
                            if let Some(j) = job {
                                let items = vec![
                                    MenuItem::action("hold", i18n::tr("Pause")).with_enabled(!j.held),
                                    MenuItem::action("release", i18n::tr("Resume")).with_enabled(j.held),
                                    MenuItem::action("restart", i18n::tr("Restart")),
                                    MenuItem::Separator,
                                    MenuItem::action("cancel", i18n::tr("Cancel")),
                                ];
                                let mut re = || { let _ = surf.present(conn, win.window, win.gc, win.depth); };
                                if let Some(cmd) = show_context_menu_with_expose(
                                    conn, screen_num, text, icons, &items, root_x, root_y,
                                    scale, None, Some(light), Some(&mut re),
                                ) {
                                    let act = match cmd.as_str() {
                                        "hold" => Some(PerformAction::HoldJob { job: j.id }),
                                        "release" => Some(PerformAction::ReleaseJob { job: j.id }),
                                        "restart" => Some(PerformAction::RestartJob { job: j.id }),
                                        "cancel" => Some(PerformAction::CancelJob { job: j.id }),
                                        _ => None,
                                    };
                                    if let Some(a) = act {
                                        match actions::perform(a) {
                                            Ok(_) => { changed = true; let _ = reload_tile(&mut tile, &qname, win.window); }
                                            Err(err) => status_msg = err,
                                        }
                                        rects = paint(&mut surf, text, &tile, selected, &status_msg, w, h, hx, hy);
                                    }
                                }
                            }
                        }
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    if pkeys.is_keycode(e.detail, XK_ESCAPE) {
                        done = true;
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete_window =>
                {
                    done = true;
                }
                _ => {}
            }
        }
        if !done && wait_x11_event(conn, -1) {
            done = true;
        }
    }

    if changed {
        outcome = DialogOutcome::RefreshNeeded(None);
    }
    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
    outcome
}

// =========================================================================
// 4. Printing Preferences Dialog (lpoptions -l)
// =========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_prefs(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    tile: &Tile,
    text: &mut TextEngine,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> DialogOutcome {
    let Some(q) = tile.tile_ref.queue.as_ref() else {
        return DialogOutcome::Closed;
    };
    let qname = q.name.clone();
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let title = format!("{} — {}", tile.name, i18n::tr("Printing preferences"));
    let mut w = s(460) as u32;
    let mut h = s(380) as u32;
    let Ok(win) = spawn_transient_dialog(conn, screen_num, parent, &title, w, h) else {
        return DialogOutcome::Closed;
    };
    let mut surf = ShmSurface::new(conn);
    let mut hx = -1i32;
    let mut hy = -1i32;
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(conn);

    let (tx, rx) = mpsc::channel::<Result<Vec<DriverOption>, String>>();
    let qn_bg = qname.clone();
    thread::spawn(move || {
        let _ = tx.send(cups::options(&qn_bg));
    });

    let mut opts: Vec<DriverOption> = Vec::new();
    let mut chosen: Vec<usize> = Vec::new();
    let mut note = i18n::tr("Reading the printer's options...").to_string();
    let mut loaded = false;
    let mut scroll = 0usize;
    let mut outcome = DialogOutcome::Closed;

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 opts: &[DriverOption],
                 chosen: &[usize],
                 note: &str,
                 loaded: bool,
                 scroll: usize,
                 w: u32,
                 h: u32,
                 hx: i32,
                 hy: i32|
     -> (Vec<(usize, Rect)>, Rect, Rect) {
        surf.ensure_size(conn, w, h);
        surf.clear(pal.window);
        let pad = s(14);
        let bdr = s(1).max(1);
        let card = Rect::new(pad, pad, w as i32 - 2 * pad, (h as i32 - pad - s(90)).max(s(80)));
        draw_card(surf, card.x, card.y, card.w, card.h, scale, &pal.tok);

        let mut y = card.y + s(12);
        let mut combo_rects = Vec::new();
        let row_h = s(36);
        let max_y = card.y + card.h - s(8);
        let max_lbl_w = opts
            .iter()
            .map(|o| text.measure_width(&format!("{}:", i18n::tr_dyn(&o.label)), 12.0, scale, FontRole::UiRegular))
            .max()
            .unwrap_or(0)
            + s(6);
        let lbl_w = max_lbl_w.clamp(s(140), (card.w * 45) / 100);
        let box_x = card.x + s(14) + lbl_w + s(8);
        let box_w = (card.x + card.w - box_x - s(14)).max(s(80));
        let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let (_, _, clh) = text.line_metrics(11.5, scale, FontRole::UiRegular);

        for (i, o) in opts.iter().enumerate().skip(scroll) {
            if y + row_h > max_y {
                break;
            }
            draw_text_line(
                surf, text, card.x + s(14), y + (s(28) - lh) / 2, lbl_w, &format!("{}:", i18n::tr_dyn(&o.label)),
                (12.0, scale, FontRole::UiRegular, pal.text),
            );
            let cr = Rect::new(box_x, y, box_w, s(28));
            let crad = ModernTokens::radius_px(pal.tok.r_input, cr.w, cr.h, scale);
            let hov = cr.contains(hx, hy);
            fill_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, crad, if hov { pal.hover } else { pal.field });
            stroke_rounded_rect(
                surf, cr.x, cr.y, cr.w, cr.h, crad, bdr,
                if hov { pal.button_border_hover } else { pal.field_border },
            );
            let cur_txt = o.choices.get(chosen[i]).map(String::as_str).unwrap_or("");
            draw_text_line(surf, text, cr.x + s(10), cr.y + (cr.h - clh) / 2, cr.w - s(28), i18n::tr_dyn(cur_txt).as_ref(), (11.5, scale, FontRole::UiRegular, pal.text));
            draw_chevron(surf, cr.x + cr.w - s(12), cr.y + cr.h / 2, s(7), true, pal.text_dim);
            combo_rects.push((i, cr));
            y += row_h;
        }

        draw_text_line(
            surf, text, pad, card.y + card.h + s(10), w as i32 - 2 * pad, note,
            (11.5, scale, FontRole::UiRegular, pal.text_dim),
        );
        let cancel_lbl = i18n::tr("Cancel");
        let ok_lbl = i18n::tr("OK");
        let cancel_w = (text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + s(28)).max(s(88));
        let ok_w = (text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold) + s(28)).max(s(88));
        let cancel_btn = Rect::new(w as i32 - pad - cancel_w, h as i32 - pad - s(30), cancel_w, s(30));
        let ok_btn = Rect::new(cancel_btn.x - s(8) - ok_w, cancel_btn.y, ok_w, s(30));
        draw_button(surf, text, ok_btn, ok_lbl, scale, pal, ok_btn.contains(hx, hy), loaded && !opts.is_empty(), ButtonStyle::Primary);
        draw_button(surf, text, cancel_btn, cancel_lbl, scale, pal, cancel_btn.contains(hx, hy), true, ButtonStyle::Secondary);
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        (combo_rects, ok_btn, cancel_btn)
    };

    let mut rects = paint(&mut surf, text, &opts, &chosen, &note, loaded, scroll, w, h, hx, hy);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let _ = surf.present(conn, win.window, win.gc, win.depth);

    let mut done = false;
    while !done {
        if !loaded {
            if let Some(res) = try_recv_or_lost(&rx) {
                loaded = true;
                match res {
                    Ok(v) if !v.is_empty() => {
                        chosen = v
                            .iter()
                            .map(|o| {
                                o.current
                                    .as_deref()
                                    .and_then(|c| o.choices.iter().position(|x| x == c))
                                    .unwrap_or(0)
                            })
                            .collect();
                        opts = v;
                        note = i18n::tr("These choices are yours alone (other users keep theirs).").to_string();
                    }
                    Ok(_) => note = i18n::tr("This printer has no options to choose.").to_string(),
                    Err(e) => note = e,
                }
                rects = paint(&mut surf, text, &opts, &chosen, &note, loaded, scroll, w, h, hx, hy);
            }
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == win.window {
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    } else if e.window == parent {
                        repaint_parent();
                    }
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as u32 != w || e.height as u32 != h {
                        w = e.width as u32;
                        h = e.height as u32;
                        rects = paint(&mut surf, text, &opts, &chosen, &note, loaded, scroll, w, h, hx, hy);
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hx = e.event_x as i32;
                    hy = e.event_y as i32;
                    let on_ptr = rects.0.iter().any(|(_, r)| r.contains(hx, hy))
                        || rects.1.contains(hx, hy)
                        || rects.2.contains(hx, hy);
                    cursors.set(conn, win.window, if on_ptr { CursorKind::Pointer } else { CursorKind::Arrow });
                    rects = paint(&mut surf, text, &opts, &chosen, &note, loaded, scroll, w, h, hx, hy);
                }
                Event::ButtonPress(e) if e.event == win.window => {
                    if WheelCoalescer::dir_from_button(e.detail).is_some() && !opts.is_empty() {
                        if e.detail == 4 {
                            scroll = scroll.saturating_sub(1);
                        } else if e.detail == 5 && scroll + 1 < opts.len() {
                            scroll += 1;
                        }
                        rects = paint(&mut surf, text, &opts, &chosen, &note, loaded, scroll, w, h, hx, hy);
                    }
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let px = e.event_x as i32;
                    let py = e.event_y as i32;
                    if let Some((idx, _)) = rects.0.iter().find(|(_, r)| r.contains(px, py)) {
                        let n = opts[*idx].choices.len();
                        if n > 0 {
                            chosen[*idx] = (chosen[*idx] + 1) % n;
                            rects = paint(&mut surf, text, &opts, &chosen, &note, loaded, scroll, w, h, hx, hy);
                        }
                    } else if rects.1.contains(px, py) && loaded && !opts.is_empty() {
                        let mut changed_opts = Vec::new();
                        for (i, o) in opts.iter().enumerate() {
                            if let Some(val) = o.choices.get(chosen[i]) {
                                if o.current.as_deref() != Some(val.as_str()) {
                                    changed_opts.push(format!("{}={val}", o.key));
                                }
                            }
                        }
                        if !changed_opts.is_empty() {
                            match actions::perform(PerformAction::SetOptions {
                                name: qname.clone(),
                                options: changed_opts,
                            }) {
                                Ok(_) => {
                                    outcome = DialogOutcome::RefreshNeeded(None);
                                    done = true;
                                }
                                Err(err) => {
                                    note = err;
                                    rects = paint(&mut surf, text, &opts, &chosen, &note, loaded, scroll, w, h, hx, hy);
                                }
                            }
                        } else {
                            done = true;
                        }
                    } else if rects.2.contains(px, py) {
                        done = true;
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    if pkeys.is_keycode(e.detail, XK_ESCAPE) {
                        done = true;
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete_window =>
                {
                    done = true;
                }
                _ => {}
            }
        }
        if !done && wait_x11_event(conn, if loaded { -1 } else { 25 }) {
            done = true;
        }
    }

    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
    outcome
}

// =========================================================================
// 5. Add a device Dialog (Bluetooth via BlueZ)
// =========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_add_device(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    page: Option<&Page>,
    text: &mut TextEngine,
    pics: &mut Pictures,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> DialogOutcome {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let mut w = s(560) as u32;
    let mut h = s(380) as u32;
    let Ok(win) = spawn_transient_dialog(conn, screen_num, parent, i18n::tr("Add a device"), w, h) else {
        return DialogOutcome::Closed;
    };
    let mut surf = ShmSurface::new(conn);
    let mut hx = -1i32;
    let mut hy = -1i32;
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut outcome = DialogOutcome::Closed;

    let mut bt_state_code = String::new();
    let mut state_text = i18n::tr("Reading Bluetooth...").to_string();
    let mut adapter: Option<String> = None;
    let mut searching = false;
    let mut working = false;
    let mut devices: Vec<BtDevice> = Vec::new();
    let mut selected: Option<usize> = None;
    let page_bt_no_adapter = page.map(|p| p.bt.state == "no-adapter").unwrap_or(false);

    let poll_bt = |bt_state_code: &mut String,
                   state_text: &mut String,
                   adapter: &mut Option<String>,
                   searching: &mut bool,
                   devices: &mut Vec<BtDevice>,
                   selected: &mut Option<usize>| {
        let st = dbus_ops::bluez_state();
        let mut s_code = st.state.clone();
        if s_code == "no-service" && page_bt_no_adapter {
            s_code = "no-adapter".to_string();
        }
        *bt_state_code = s_code.clone();
        *adapter = st.adapters.first().map(|a| a.path.clone());
        if s_code == "on" {
            if !*searching {
                *searching = true;
                if let Some(ref ap) = adapter {
                    let ap_c = ap.clone();
                    thread::spawn(move || {
                        let _ = dbus_ops::bluez_start_search(&ap_c);
                    });
                }
            }
            *state_text = i18n::tr("Searching for Bluetooth devices. Make sure your device is turned on and can be found (often a button on it starts pairing).").to_string();
        } else {
            *state_text = match s_code.as_str() {
                "off" => i18n::tr("Bluetooth is off. Turn it on to look for devices.").to_string(),
                "no-adapter" => i18n::tr("This PC has no Bluetooth adapter, so no wireless device can be added. Plug in a Bluetooth adapter and try again.").to_string(),
                "no-service" => i18n::tr("The Bluetooth service (BlueZ) is not running on this PC.").to_string(),
                _ => format!("{}: {}", i18n::tr("Bluetooth cannot be read"), st.why),
            };
        }
        let keep_path = selected.and_then(|i| devices.get(i)).map(|d| d.path.clone());
        *devices = st.found().into_iter().cloned().collect();
        *selected = keep_path.and_then(|kp| devices.iter().position(|d| d.path == kp));
    };

    poll_bt(
        &mut bt_state_code,
        &mut state_text,
        &mut adapter,
        &mut searching,
        &mut devices,
        &mut selected,
    );
    let mut last_poll = Instant::now();

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 pics: &mut Pictures,
                 bt_code: &str,
                 st_txt: &str,
                 devices: &[BtDevice],
                 selected: Option<usize>,
                 working: bool,
                 w: u32,
                 h: u32,
                 hx: i32,
                 hy: i32|
     -> (Vec<Rect>, Option<Rect>, Rect, Rect) {
        surf.ensure_size(conn, w, h);
        surf.clear(pal.window);
        let pad = s(14);
        let bdr = s(1).max(1);

        let (blbl, bbg, bfg, bdot) = match bt_code {
            "on" => (i18n::tr("Bluetooth On"), pal.pill_ok_bg, pal.pill_ok_fg, Some(pal.tok.success)),
            "off" => (i18n::tr("Bluetooth Off"), pal.pill_warn_bg, pal.pill_warn_fg, Some(pal.tok.warning)),
            _ => (i18n::tr("Unavailable"), pal.pill_muted_bg, pal.pill_muted_fg, None),
        };
        let bpw = text.measure_width(blbl, 10.5, scale, FontRole::UiBold) + s(30);
        let heading = i18n::tr("Choose a device to add to this PC");
        draw_text_line(
            surf, text, pad, pad, (w as i32 - 2 * pad - bpw - s(10)).max(s(80)),
            heading, (15.0, scale, FontRole::UiBold, pal.text),
        );
        draw_pill_badge(
            surf, text, w as i32 - pad - bpw, pad + s(1), blbl, bbg, bfg, bdot, scale, pal,
        );

        let (_, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let slines = wrap_lines(text, st_txt, w as i32 - 2 * pad, 11.5, scale, FontRole::UiRegular, 3);
        let mut y = pad + s(30);
        for l in &slines {
            draw_text_line(surf, text, pad, y, w as i32 - 2 * pad, l, (11.5, scale, FontRole::UiRegular, pal.text_dim));
            y += lh + s(2);
        }

        let lst = Rect::new(pad, y + s(8), w as i32 - 2 * pad, (h as i32 - (y + s(8)) - s(58)).max(s(80)));
        draw_card(surf, lst.x, lst.y, lst.w, lst.h, scale, &pal.tok);

        let mut row_rects = Vec::new();
        let row_h = s(52);
        if devices.is_empty() && bt_code == "on" {
            let scan_txt = i18n::tr("Scanning for nearby Bluetooth devices...");
            let sw = text.measure_width(scan_txt, 12.0, scale, FontRole::UiRegular);
            draw_text_line(
                surf, text, lst.x + (lst.w - sw) / 2, lst.y + (lst.h - lh) / 2,
                lst.w - s(24), scan_txt, (12.0, scale, FontRole::UiRegular, pal.text_dim),
            );
        }
        for (i, d) in devices.iter().enumerate() {
            let ry = lst.y + s(6) + i as i32 * row_h;
            if ry + row_h > lst.y + lst.h - s(4) {
                break;
            }
            let rr = Rect::new(lst.x + s(6), ry, lst.w - s(12), row_h - s(4));
            let rrad = ModernTokens::radius_px(pal.tok.r_input, rr.w, rr.h, scale);
            if selected == Some(i) {
                fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, rrad, pal.tile_sel);
                stroke_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, rrad, bdr, pal.accent);
                let abw = ((pal.tok.accent_bar_w as f32) * scale).round().max(3.0) as i32;
                let abh = (rr.h - s(12)).max(abw);
                fill_rounded_rect(surf, rr.x + s(3), rr.y + (rr.h - abh) / 2, abw, abh, abw / 2, pal.accent);
            } else if rr.contains(hx, hy) {
                fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, rrad, pal.tile_hover);
            }
            let (cat, slot, _) = kind_info(&d.kind);
            let well_sz = s(36);
            let well_r = ModernTokens::radius_px(pal.tok.r_tile, well_sz, well_sz, scale);
            let wx = rr.x + s(12);
            let wy = rr.y + (rr.h - well_sz) / 2;
            fill_rounded_rect(surf, wx, wy, well_sz, well_sz, well_r, pal.tok.card2);
            let pm = pics.get(slot, s(24) as u32, false, false, pal.text);
            surf.blit_icon(wx + (well_sz - s(24)) / 2, wy + (well_sz - s(24)) / 2, &pm);
            draw_text_line(surf, text, wx + well_sz + s(10), rr.y + s(7), rr.w - well_sz - s(30), &d.name, (12.0, scale, FontRole::UiBold, pal.text));
            let sub_bt = if d.address.is_empty() {
                i18n::tr(cat).to_string()
            } else {
                format!("{}  ·  {}", i18n::tr(cat), d.address)
            };
            draw_text_line(surf, text, wx + well_sz + s(10), rr.y + s(25), rr.w - well_sz - s(30), &sub_bt, (11.0, scale, FontRole::UiRegular, pal.text_dim));
            row_rects.push(rr);
        }

        let btn_y = h as i32 - pad - s(30);
        let p_lbl = i18n::tr("Turn on Bluetooth");
        let p_w = (text.measure_width(p_lbl, 11.5, scale, FontRole::UiBold) + s(58)).max(s(178));
        let power_btn = if bt_code == "off" {
            let pb = Rect::new(pad, btn_y, p_w, s(30));
            draw_toggle_pill(surf, text, pb, p_lbl, false, pb.contains(hx, hy), !working, scale, pal);
            Some(pb)
        } else {
            None
        };
        let cancel_lbl = i18n::tr("Cancel");
        let next_lbl = i18n::tr("Next");
        let cancel_w = (text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + s(28)).max(s(88));
        let next_w = (text.measure_width(next_lbl, 12.0, scale, FontRole::UiBold) + s(28)).max(s(88));
        let cancel_btn = Rect::new(w as i32 - pad - cancel_w, btn_y, cancel_w, s(30));
        let next_btn = Rect::new(cancel_btn.x - s(8) - next_w, btn_y, next_w, s(30));
        draw_button(surf, text, next_btn, next_lbl, scale, pal, next_btn.contains(hx, hy), selected.is_some() && !working, ButtonStyle::Primary);
        draw_button(surf, text, cancel_btn, cancel_lbl, scale, pal, cancel_btn.contains(hx, hy), true, ButtonStyle::Secondary);
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        (row_rects, power_btn, next_btn, cancel_btn)
    };

    let mut rects = paint(&mut surf, text, pics, &bt_state_code, &state_text, &devices, selected, working, w, h, hx, hy);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let _ = surf.present(conn, win.window, win.gc, win.depth);

    let mut done = false;
    while !done {
        if bt_state_code == "on" && !working && last_poll.elapsed() >= Duration::from_secs(1) {
            poll_bt(
                &mut bt_state_code,
                &mut state_text,
                &mut adapter,
                &mut searching,
                &mut devices,
                &mut selected,
            );
            last_poll = Instant::now();
            rects = paint(&mut surf, text, pics, &bt_state_code, &state_text, &devices, selected, working, w, h, hx, hy);
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == win.window {
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    } else if e.window == parent {
                        repaint_parent();
                    }
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as u32 != w || e.height as u32 != h {
                        w = e.width as u32;
                        h = e.height as u32;
                        rects = paint(&mut surf, text, pics, &bt_state_code, &state_text, &devices, selected, working, w, h, hx, hy);
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hx = e.event_x as i32;
                    hy = e.event_y as i32;
                    let on_ptr = rects.1.map(|r| r.contains(hx, hy)).unwrap_or(false)
                        || rects.2.contains(hx, hy)
                        || rects.3.contains(hx, hy);
                    cursors.set(conn, win.window, if on_ptr { CursorKind::Pointer } else { CursorKind::Arrow });
                    rects = paint(&mut surf, text, pics, &bt_state_code, &state_text, &devices, selected, working, w, h, hx, hy);
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let px = e.event_x as i32;
                    let py = e.event_y as i32;
                    if let Some(idx) = rects.0.iter().position(|r| r.contains(px, py)) {
                        selected = Some(idx);
                        rects = paint(&mut surf, text, pics, &bt_state_code, &state_text, &devices, selected, working, w, h, hx, hy);
                    } else if rects.1.map(|r| r.contains(px, py)).unwrap_or(false) && !working {
                        if let Some(ref ap) = adapter {
                            match actions::perform(PerformAction::PowerOn { adapter: ap.clone() }) {
                                Ok(_) => {
                                    poll_bt(&mut bt_state_code, &mut state_text, &mut adapter, &mut searching, &mut devices, &mut selected);
                                    last_poll = Instant::now();
                                }
                                Err(err) => state_text = err,
                            }
                            rects = paint(&mut surf, text, pics, &bt_state_code, &state_text, &devices, selected, working, w, h, hx, hy);
                        }
                    } else if rects.2.contains(px, py) && !working {
                        if let Some(d) = selected.and_then(|i| devices.get(i)).cloned() {
                            let heading = if i18n::current_locale() == "en" {
                                format!("Pair {}?", d.name)
                            } else {
                                format!("{}: {}?", i18n::tr("Add a device"), d.name)
                            };
                            let body = if i18n::current_locale() == "en" {
                                format!(
                                    "Connect and pair Bluetooth device {} ({})?",
                                    d.name,
                                    if d.address.is_empty() { "unknown MAC" } else { d.address.as_str() }
                                )
                            } else {
                                format!("{} ({})", d.name, d.address)
                            };
                            let mut rep_pair = || {
                                let _ = surf.present(conn, win.window, win.gc, win.depth);
                            };
                            if !dialogs::show_confirm_dialog(
                                conn,
                                screen_num,
                                win.window,
                                text,
                                scale,
                                pal.light,
                                &ConfirmOpts {
                                    title: i18n::tr("Add a device"),
                                    heading: &heading,
                                    body: &body,
                                    confirm_label: i18n::tr("Yes"),
                                    cancel_label: i18n::tr("No"),
                                    danger: false,
                                },
                                &mut rep_pair,
                            ) {
                                continue;
                            }
                            working = true;
                            state_text = if i18n::current_locale() == "en" {
                                format!("Connecting to {}...", d.name)
                            } else {
                                format!("{}: {}...", i18n::tr("Connecting"), d.name)
                            };
                            rects = paint(&mut surf, text, pics, &bt_state_code, &state_text, &devices, selected, working, w, h, hx, hy);
                            match actions::perform(PerformAction::Pair { device: d.path }) {
                                Ok(msg) => {
                                    outcome = DialogOutcome::RefreshNeeded(Some(msg));
                                    done = true;
                                }
                                Err(err) => {
                                    working = false;
                                    state_text = format!("{}: {err}", d.name);
                                    rects = paint(&mut surf, text, pics, &bt_state_code, &state_text, &devices, selected, working, w, h, hx, hy);
                                }
                            }
                        }
                    } else if rects.3.contains(px, py) {
                        done = true;
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    if pkeys.is_keycode(e.detail, XK_ESCAPE) {
                        done = true;
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete_window =>
                {
                    done = true;
                }
                _ => {}
            }
        }
        // Sleep until the next 1 s Bluetooth poll only while it runs; otherwise until input.
        let t = if bt_state_code == "on" && !working {
            ms_until(Duration::from_secs(1), last_poll.elapsed())
        } else {
            -1
        };
        if !done && wait_x11_event(conn, t) {
            done = true;
        }
    }

    if searching {
        if let Some(ref ap) = adapter {
            let ap_c = ap.clone();
            thread::spawn(move || dbus_ops::bluez_stop_search(&ap_c));
        }
    }
    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
    outcome
}

// =========================================================================
// 6. Add a printer Dialog (3-page CUPS wizard)
// =========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_add_printer(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    page: Option<&Page>,
    usb_tile: Option<&Tile>,
    text: &mut TextEngine,
    pics: &mut Pictures,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> DialogOutcome {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let mut w = s(580) as u32;
    let mut h = s(420) as u32;
    let Ok(win) = spawn_transient_dialog(conn, screen_num, parent, i18n::tr("Add a printer"), w, h) else {
        return DialogOutcome::Closed;
    };
    let mut surf = ShmSurface::new(conn);
    let mut hx = -1i32;
    let mut hy = -1i32;
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut outcome = DialogOutcome::Closed;

    let svc = page
        .map(|p| p.printing.service.clone())
        .unwrap_or_else(|| "unreadable".to_string());
    let mut zc: Vec<DiscoveredPrinter> = page
        .map(|p| {
            p.tiles
                .iter()
                .filter_map(|t| t.tile_ref.found.as_ref())
                .map(|f| DiscoveredPrinter {
                    uri: f.uri.clone(),
                    info: f.name.clone(),
                    make: f.model.clone(),
                    scheme: "dnssd".to_string(),
                    class: String::new(),
                })
                .collect()
        })
        .unwrap_or_default();

    let (tx, rx) = mpsc::channel::<Result<Vec<DiscoveredPrinter>, String>>();
    let mut devs: Vec<DiscoveredPrinter> = Vec::new();
    let mut state_txt = i18n::tr("Searching for printers...").to_string();
    let mut loaded = false;

    if svc == "on" {
        let zc_clone = zc.clone();
        thread::spawn(move || {
            let mut all = zc_clone;
            match cups::discover() {
                Ok(mut d) => {
                    all.append(&mut d);
                    let _ = tx.send(Ok(all));
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
            }
        });
    } else if svc == "off" {
        loaded = true;
        devs = std::mem::take(&mut zc);
        state_txt = if devs.is_empty() {
            format!(
                "{} {}",
                i18n::tr("No printers were found."),
                i18n::tr("Printing is off")
            )
        } else if i18n::current_locale() == "en" {
            format!(
                "Found {} printer{}. Printing is off: adding a printer turns it on.",
                devs.len(),
                if devs.len() == 1 { "" } else { "s" }
            )
        } else {
            format!(
                "{}: {} ({}) — {}",
                i18n::tr("Found"),
                devs.len(),
                i18n::tr("Printers"),
                i18n::tr("Printing is off")
            )
        };
    } else {
        loaded = true;
        state_txt = i18n::tr(cups::service_text(&svc)).to_string();
    }

    let mut wizard_page = 0usize; // 0 = list, 1 = manual uri, 2 = name
    let mut selected: Option<usize> = None;
    let mut uri_input = String::new();
    let mut name_input = String::new();
    let mut choice_uri = String::new();
    let mut error_note = String::new();
    let usb_found_uri = usb_tile
        .and_then(|t| t.tile_ref.found.as_ref())
        .map(|f| f.uri.clone());

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 pics: &mut Pictures,
                 wp: usize,
                 st_txt: &str,
                 devs: &[DiscoveredPrinter],
                 selected: Option<usize>,
                 uri_in: &str,
                 name_in: &str,
                 err_note: &str,
                 w: u32,
                 h: u32,
                 hx: i32,
                 hy: i32|
     -> (Vec<Rect>, Option<Rect>, Option<Rect>, Rect, Rect) {
        surf.ensure_size(conn, w, h);
        surf.clear(pal.window);
        let pad = s(14);
        let bdr = s(1).max(1);
        let mut row_rects = Vec::new();
        let mut manual_btn = None;

        // Top wizard step indicator pill
        let step_lbl = i18n::tr(match wp {
            0 => "Step 1 of 3",
            1 => "Step 2 of 3",
            _ => "Step 3 of 3",
        });
        let spw = text.measure_width(step_lbl, 10.5, scale, FontRole::UiBold) + s(20);
        draw_pill_badge(
            surf, text, w as i32 - pad - spw, pad + s(1), step_lbl,
            pal.pill_accent_bg, pal.pill_accent_fg, None, scale, pal,
        );

        if wp == 0 {
            draw_text_line(surf, text, pad, pad, w as i32 - 2 * pad - spw - s(8), i18n::tr("Select a printer to add to this PC"), (15.0, scale, FontRole::UiBold, pal.text));
            let st_lines = wrap_lines(text, st_txt, w as i32 - 2 * pad, 11.5, scale, FontRole::UiRegular, 2);
            let (_, _, slh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
            let mut sy = pad + s(28);
            for l in &st_lines {
                draw_text_line(surf, text, pad, sy, w as i32 - 2 * pad, l, (11.5, scale, FontRole::UiRegular, pal.text_dim));
                sy += slh + s(2);
            }
            let lst_y = (sy + s(6)).max(pad + s(54));
            let lst = Rect::new(pad, lst_y, w as i32 - 2 * pad, (h as i32 - lst_y - s(88)).max(s(80)));
            draw_card(surf, lst.x, lst.y, lst.w, lst.h, scale, &pal.tok);
            let row_h = s(50);
            for (i, d) in devs.iter().enumerate() {
                let ry = lst.y + s(6) + i as i32 * row_h;
                if ry + row_h > lst.y + lst.h - s(4) {
                    break;
                }
                let rr = Rect::new(lst.x + s(6), ry, lst.w - s(12), row_h - s(4));
                let rrad = ModernTokens::radius_px(pal.tok.r_input, rr.w, rr.h, scale);
                if selected == Some(i) {
                    fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, rrad, pal.tile_sel);
                    stroke_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, rrad, bdr, pal.accent);
                    let abw = ((pal.tok.accent_bar_w as f32) * scale).round().max(3.0) as i32;
                    let abh = (rr.h - s(12)).max(abw);
                    fill_rounded_rect(surf, rr.x + s(3), rr.y + (rr.h - abh) / 2, abw, abh, abw / 2, pal.accent);
                } else if rr.contains(hx, hy) {
                    fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, rrad, pal.tile_hover);
                }
                let well_sz = s(36);
                let well_r = ModernTokens::radius_px(pal.tok.r_tile, well_sz, well_sz, scale);
                let wx = rr.x + s(12);
                let wy = rr.y + (rr.h - well_sz) / 2;
                fill_rounded_rect(surf, wx, wy, well_sz, well_sz, well_r, pal.tok.card2);
                let pm = pics.get("devices.printer", s(24) as u32, false, false, pal.text);
                surf.blit_icon(wx + (well_sz - s(24)) / 2, wy + (well_sz - s(24)) / 2, &pm);
                let title_l = if !d.info.is_empty() { &d.info } else if !d.make.is_empty() { &d.make } else { &d.uri };
                draw_text_line(surf, text, wx + well_sz + s(10), rr.y + s(6), rr.w - well_sz - s(30), title_l, (12.0, scale, FontRole::UiBold, pal.text));
                draw_text_line(surf, text, wx + well_sz + s(10), rr.y + s(24), rr.w - well_sz - s(30), &d.uri, (10.5, scale, FontRole::UiRegular, pal.text_dim));
                row_rects.push(rr);
            }
            let mb_lbl = i18n::tr("The printer that I want isn't listed");
            let mb_w = (text.measure_width(mb_lbl, 11.5, scale, FontRole::UiBold) + s(20))
                .max(s(258))
                .min(w as i32 - 2 * pad);
            let mb = Rect::new(pad, lst.y + lst.h + s(8), mb_w, s(26));
            let can_manual = svc == "on" || svc == "off";
            if can_manual && mb.contains(hx, hy) {
                let mrad = ModernTokens::radius_px(pal.tok.r_pill, mb.w, mb.h, scale);
                fill_rounded_rect(surf, mb.x, mb.y, mb.w, mb.h, mrad, pal.pill_accent_bg);
            }
            let mcol = if can_manual { pal.link } else { pal.text_dim };
            let (_, _, mlh) = text.line_metrics(11.5, scale, FontRole::UiBold);
            draw_text_line(surf, text, mb.x + s(8), mb.y + (mb.h - mlh) / 2, mb.w - s(16), mb_lbl, (11.5, scale, FontRole::UiBold, mcol));
            manual_btn = Some(mb);
        } else if wp == 1 {
            draw_text_line(surf, text, pad, pad, w as i32 - 2 * pad - spw - s(8), i18n::tr("Enter a printer address"), (15.0, scale, FontRole::UiBold, pal.text));
            let card = Rect::new(pad, pad + s(34), w as i32 - 2 * pad, (h as i32 - pad - s(92)).max(s(120)));
            draw_card(surf, card.x, card.y, card.w, card.h, scale, &pal.tok);
            let lines = wrap_lines(
                text,
                i18n::tr("Type the printer's address (it must understand driverless printing, as almost every network printer made since 2012 does):"),
                card.w - s(28), 12.0, scale, FontRole::UiRegular, 4,
            );
            let mut y = card.y + s(16);
            let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            for l in &lines {
                draw_text_line(surf, text, card.x + s(14), y, card.w - s(28), l, (12.0, scale, FontRole::UiRegular, pal.text_dim));
                y += lh + s(3);
            }
            y += s(16);
            let addr_lbl = i18n::tr("Address:");
            let alw = (text.measure_width(addr_lbl, 12.0, scale, FontRole::UiBold) + s(4))
                .clamp(s(74), (card.w * 35) / 100);
            draw_text_line(surf, text, card.x + s(14), y + (s(32) - lh) / 2, alw, addr_lbl, (12.0, scale, FontRole::UiBold, pal.text));
            let inp_x = card.x + s(14) + alw + s(8);
            let inp = Rect::new(inp_x, y, (card.x + card.w - inp_x - s(14)).max(s(120)), s(32));
            draw_text_input(
                surf, text, inp, uri_in, "ipp://192.0.2.10/ipp/print", true, inp.contains(hx, hy), scale, pal,
            );
        } else {
            draw_text_line(surf, text, pad, pad, w as i32 - 2 * pad - spw - s(8), i18n::tr("Type a printer name"), (15.0, scale, FontRole::UiBold, pal.text));
            let card = Rect::new(pad, pad + s(34), w as i32 - 2 * pad, (h as i32 - pad - s(92)).max(s(120)));
            draw_card(surf, card.x, card.y, card.w, card.h, scale, &pal.tok);
            let y = card.y + s(24);
            let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let p_lbl = i18n::tr("Printer name:");
            let plw = (text.measure_width(p_lbl, 12.0, scale, FontRole::UiBold) + s(4))
                .clamp(s(96), (card.w * 40) / 100);
            draw_text_line(surf, text, card.x + s(14), y + (s(32) - lh) / 2, plw, p_lbl, (12.0, scale, FontRole::UiBold, pal.text));
            let inp_x = card.x + s(14) + plw + s(8);
            let inp = Rect::new(inp_x, y, (card.x + card.w - inp_x - s(14)).max(s(120)), s(32));
            draw_text_input(
                surf, text, inp, name_in, "Office_Printer", true, inp.contains(hx, hy), scale, pal,
            );
            if !err_note.is_empty() {
                let err_r = Rect::new(card.x + s(14), y + s(48), card.w - s(28), s(44));
                let ebdr = mix_rgb(pal.bar_line, pal.tok.danger, 0.55);
                draw_tinted_card(surf, err_r, pal.pill_danger_bg, ebdr, pal.tok.danger, scale, &pal.tok);
                let elines = wrap_lines(text, err_note, err_r.w - s(28), 11.5, scale, FontRole::UiRegular, 2);
                let (_, _, elh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
                let ey0 = err_r.y + (err_r.h - elines.len() as i32 * (elh + s(2))) / 2;
                for (li, l) in elines.iter().enumerate() {
                    draw_text_line(surf, text, err_r.x + s(18), ey0 + li as i32 * (elh + s(2)), err_r.w - s(28), l, (11.5, scale, FontRole::UiRegular, pal.pill_danger_fg));
                }
            }
        }

        let btn_y = h as i32 - pad - s(30);
        let cancel_lbl = i18n::tr("Cancel");
        let next_lbl = i18n::tr(if wp == 2 { "Add" } else { "Next" });
        let back_lbl = i18n::tr("Back");
        let cancel_w = (text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + s(28)).max(s(88));
        let next_w = (text.measure_width(next_lbl, 12.0, scale, FontRole::UiBold) + s(28)).max(s(88));
        let back_w = (text.measure_width(back_lbl, 12.0, scale, FontRole::UiRegular) + s(28)).max(s(88));
        let cancel_btn = Rect::new(w as i32 - pad - cancel_w, btn_y, cancel_w, s(30));
        let next_btn = Rect::new(cancel_btn.x - s(8) - next_w, btn_y, next_w, s(30));
        let back_btn = if wp > 0 {
            let bb = Rect::new(next_btn.x - s(8) - back_w, btn_y, back_w, s(30));
            draw_button(surf, text, bb, back_lbl, scale, pal, bb.contains(hx, hy), true, ButtonStyle::Secondary);
            Some(bb)
        } else {
            None
        };
        let next_ok = match wp {
            0 => selected.is_some(),
            1 => uri_in.contains("://"),
            _ => !name_in.trim().is_empty(),
        };
        draw_button(surf, text, next_btn, next_lbl, scale, pal, next_btn.contains(hx, hy), next_ok, ButtonStyle::Primary);
        draw_button(surf, text, cancel_btn, cancel_lbl, scale, pal, cancel_btn.contains(hx, hy), true, ButtonStyle::Secondary);
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        (row_rects, manual_btn, back_btn, next_btn, cancel_btn)
    };

    let mut rects = paint(&mut surf, text, pics, wizard_page, &state_txt, &devs, selected, &uri_input, &name_input, &error_note, w, h, hx, hy);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let _ = surf.present(conn, win.window, win.gc, win.depth);

    let mut done = false;
    while !done {
        if !loaded {
            if let Some(res) = try_recv_or_lost(&rx) {
                loaded = true;
                match res {
                    Ok(raw) => {
                        let mut seen = std::collections::HashSet::new();
                        devs.clear();
                        for d in raw {
                            let k = if !d.info.is_empty() {
                                d.info.to_ascii_lowercase()
                            } else if !d.make.is_empty() {
                                d.make.to_ascii_lowercase()
                            } else {
                                d.uri.to_ascii_lowercase()
                            };
                            if !seen.contains(&k) && !seen.contains(&d.uri) {
                                seen.insert(k);
                                seen.insert(d.uri.clone());
                                devs.push(d);
                            }
                        }
                        if let Some(ref want_uri) = usb_found_uri {
                            selected = devs.iter().position(|d| &d.uri == want_uri);
                        }
                        state_txt = if devs.is_empty() {
                            i18n::tr("No printers were found.").to_string()
                        } else if i18n::current_locale() == "en" {
                            format!("Found {} printer{}.", devs.len(), if devs.len() == 1 { "" } else { "s" })
                        } else {
                            format!("{}: {} ({})", i18n::tr("Found"), devs.len(), i18n::tr("Printers"))
                        };
                    }
                    Err(e) => state_txt = format!("{}: {e}", i18n::tr("Failure")),
                }
                rects = paint(&mut surf, text, pics, wizard_page, &state_txt, &devs, selected, &uri_input, &name_input, &error_note, w, h, hx, hy);
            }
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == win.window {
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    } else if e.window == parent {
                        repaint_parent();
                    }
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as u32 != w || e.height as u32 != h {
                        w = e.width as u32;
                        h = e.height as u32;
                        rects = paint(&mut surf, text, pics, wizard_page, &state_txt, &devs, selected, &uri_input, &name_input, &error_note, w, h, hx, hy);
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hx = e.event_x as i32;
                    hy = e.event_y as i32;
                    let on_ptr = rects.1.map(|r| r.contains(hx, hy)).unwrap_or(false)
                        || rects.2.map(|r| r.contains(hx, hy)).unwrap_or(false)
                        || rects.3.contains(hx, hy)
                        || rects.4.contains(hx, hy);
                    cursors.set(conn, win.window, if on_ptr { CursorKind::Pointer } else { CursorKind::Arrow });
                    rects = paint(&mut surf, text, pics, wizard_page, &state_txt, &devs, selected, &uri_input, &name_input, &error_note, w, h, hx, hy);
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let px = e.event_x as i32;
                    let py = e.event_y as i32;
                    if wizard_page == 0 {
                        if let Some(idx) = rects.0.iter().position(|r| r.contains(px, py)) {
                            selected = Some(idx);
                            rects = paint(&mut surf, text, pics, wizard_page, &state_txt, &devs, selected, &uri_input, &name_input, &error_note, w, h, hx, hy);
                        } else if rects.1.map(|r| r.contains(px, py)).unwrap_or(false) && (svc == "on" || svc == "off") {
                            wizard_page = 1;
                            rects = paint(&mut surf, text, pics, wizard_page, &state_txt, &devs, selected, &uri_input, &name_input, &error_note, w, h, hx, hy);
                        }
                    }
                    if rects.2.map(|r| r.contains(px, py)).unwrap_or(false) {
                        wizard_page = 0;
                        error_note.clear();
                        rects = paint(&mut surf, text, pics, wizard_page, &state_txt, &devs, selected, &uri_input, &name_input, &error_note, w, h, hx, hy);
                    } else if rects.3.contains(px, py) {
                        if wizard_page == 0 {
                            if let Some(d) = selected.and_then(|i| devs.get(i)) {
                                choice_uri = d.uri.clone();
                                let base = if !d.info.is_empty() { &d.info } else if !d.make.is_empty() { &d.make } else { "Printer" };
                                name_input = cups::queue_name(base);
                                wizard_page = 2;
                                error_note.clear();
                            }
                        } else if wizard_page == 1 && uri_input.contains("://") {
                            choice_uri = uri_input.trim().to_string();
                            let host = choice_uri
                                .split_once("://")
                                .map(|(_, r)| r.split('/').next().unwrap_or(""))
                                .unwrap_or("");
                            name_input = cups::queue_name(&format!("Printer_{host}"));
                            wizard_page = 2;
                            error_note.clear();
                        } else if wizard_page == 2 && !name_input.trim().is_empty() {
                            let qn = cups::queue_name(&name_input);
                            match actions::perform(PerformAction::AddPrinter {
                                name: qn,
                                uri: choice_uri.clone(),
                            }) {
                                Ok(msg) => {
                                    outcome = DialogOutcome::RefreshNeeded(Some(msg));
                                    done = true;
                                }
                                Err(err) => {
                                    error_note = err;
                                }
                            }
                        }
                        if !done {
                            rects = paint(&mut surf, text, pics, wizard_page, &state_txt, &devs, selected, &uri_input, &name_input, &error_note, w, h, hx, hy);
                        }
                    } else if rects.4.contains(px, py) {
                        done = true;
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    if pkeys.is_keycode(e.detail, XK_ESCAPE) {
                        done = true;
                    } else if wizard_page == 1 || wizard_page == 2 {
                        let target = if wizard_page == 1 { &mut uri_input } else { &mut name_input };
                        if pkeys.is_keycode(e.detail, XK_BACKSPACE) {
                            target.pop();
                            rects = paint(&mut surf, text, pics, wizard_page, &state_txt, &devs, selected, &uri_input, &name_input, &error_note, w, h, hx, hy);
                        } else if let Some(ch) = keycode_to_ascii(conn, e.detail, e.state) {
                            target.push(ch);
                            rects = paint(&mut surf, text, pics, wizard_page, &state_txt, &devs, selected, &uri_input, &name_input, &error_note, w, h, hx, hy);
                        }
                    } else if wizard_page == 0 && !devs.is_empty() {
                        if pkeys.is_keycode(e.detail, XK_DOWN) {
                            selected = Some(selected.map(|i| (i + 1).min(devs.len() - 1)).unwrap_or(0));
                            rects = paint(&mut surf, text, pics, wizard_page, &state_txt, &devs, selected, &uri_input, &name_input, &error_note, w, h, hx, hy);
                        } else if pkeys.is_keycode(e.detail, XK_UP) {
                            selected = Some(selected.map(|i| i.saturating_sub(1)).unwrap_or(0));
                            rects = paint(&mut surf, text, pics, wizard_page, &state_txt, &devs, selected, &uri_input, &name_input, &error_note, w, h, hx, hy);
                        }
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete_window =>
                {
                    done = true;
                }
                _ => {}
            }
        }
        if !done && wait_x11_event(conn, if loaded { -1 } else { 25 }) {
            done = true;
        }
    }

    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
    outcome
}

#[cfg(test)]
mod tests {
    use super::{ms_until, try_recv_or_lost};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn dead_worker_ends_the_wait_instead_of_polling_forever() {
        let (tx, rx) = mpsc::channel::<Result<u8, String>>();
        assert!(try_recv_or_lost(&rx).is_none());
        tx.send(Ok(7)).unwrap();
        assert_eq!(try_recv_or_lost(&rx), Some(Ok(7)));
        drop(tx);
        assert!(matches!(try_recv_or_lost(&rx), Some(Err(_))));
    }

    #[test]
    fn bt_poll_wait_is_never_zero_or_negative() {
        let sec = Duration::from_secs(1);
        assert_eq!(ms_until(sec, Duration::ZERO), 1000);
        assert_eq!(ms_until(sec, Duration::from_millis(400)), 600);
        assert_eq!(ms_until(sec, Duration::from_secs(5)), 1);
    }

    use super::*;

    #[test]
    fn printer_fields_keep_ascii_and_drop_cyrillic() {
        for ch in ['a', 'Z', '0', ':', '/', '.', '_', '-', ' '] {
            assert!(ascii_field_char(&ch), "{ch:?}");
        }
        for ch in ['в', 'ї', 'Ґ', '№', '\t'] {
            assert!(!ascii_field_char(&ch), "{ch:?}");
        }
    }
}
