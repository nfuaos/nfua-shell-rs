//! Zero-flicker MIT-SHM override-redirect popups for `nfua-taskbar-rs`:
//! - `TooltipPopup`: crisp 200% HiDPI hover tooltips (including R25 `"Window hidden — process still running"`).
//! - `WindowPreviewPopup`: live hover window thumbnail strip with XComposite frame redirection,
//!   thumbnail caching (ZERO recursive self-capture!), paint-before-map, and stable hover.
//! - `TrayOverflowPopup`: 3-column grid of hidden SNI tray icons with interactive drag-to-hide /
//!   drag-to-show / reorder support and zero-flicker in-place updates.
//! - `ClockFlyoutPopup`: native Solar Clock details flyout & System Clock + Calendar grid.
//!
//! Every popup uses `BackPixmap::NONE`, paints into its offscreen `ShmSurface` BEFORE mapping,
//! never unmaps/remaps while visible, and releases SHM + trims heap on hide.

use std::collections::HashMap;

use x11rb::connection::Connection;
use x11rb::protocol::composite::{self, ConnectionExt as CompositeExt, Redirect};
use x11rb::protocol::shape::{ConnectionExt as ShapeExt, SK, SO};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ClipOrdering, ConfigureWindowAux, ConnectionExt, EventMask,
    ImageFormat, MapState, Rectangle, StackMode, Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, fill_rounded_rect_alpha, mix_rgb, stroke_rounded_rect,
    ModernTokens,
};
use nfua_common_rs::shm_surface::{self, create_popup_window, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget, UiStyle};

use crate::audio_route::mixer_pactl;
use crate::battery::DeviceBattery;
use crate::bt_stereo;
use crate::calendar::{add_days_ymd, weekday_mon0, CalOccurrence, CalendarStore};
use crate::config::BarEdge;
use crate::glyphs::{
    blit_straight_rgba_alpha, draw_rounded_tile, draw_text_centered_hv, draw_text_centered_v,
    scale_rgba, IconRgba, Rgb,
};
use crate::routing::{self, Routes};
use crate::solar::{draw_compact_solar_sky, format_hhmm, format_span, SolarState};

// ---------------------------------------------------------------------------
// Palette helper matching Python style.css / style-light.css + colors.flyout
// ---------------------------------------------------------------------------

struct PopupColors {
    bg: Rgb,
    border: Rgb,
    hover: Rgb,
    active: Rgb,
    text: Rgb,
    dim: Rgb,
    accent: Rgb,
    close_hover: Rgb,
    thumb_bg: Rgb,
}

/// Extra events of the click-opened flyouts (clock, volume, battery, drives, tray overflow): they
/// take the keyboard focus while open, so Escape reaches them and a click into another app
/// (focus moving away) closes them.
pub fn flyout_key_events() -> EventMask {
    EventMask::KEY_PRESS | EventMask::FOCUS_CHANGE
}

fn popup_colors(mode: ThemeMode, flyout_override: Option<Rgb>, accent: Rgb) -> PopupColors {
    if mode == ThemeMode::Dark {
        let bg = flyout_override.unwrap_or((0x2b, 0x2b, 0x2b));
        let safe_accent = theme::ensure_visible_on_bg(accent, bg, 3.5);
        PopupColors {
            bg,
            border: (0x5a, 0x5a, 0x5a),
            hover: (0x41, 0x41, 0x41),
            active: (0x3a, 0x3a, 0x3a),
            text: (0xff, 0xff, 0xff),
            dim: (0xa8, 0xa8, 0xa8),
            accent: safe_accent,
            close_hover: (0xc4, 0x2b, 0x1c),
            thumb_bg: (0x1a, 0x1a, 0x1a),
        }
    } else {
        let bg = flyout_override.unwrap_or((0xf2, 0xf2, 0xf2));
        let safe_accent = theme::ensure_visible_on_bg(accent, bg, 3.5);
        PopupColors {
            bg,
            border: (0x76, 0x76, 0x76),
            hover: (0xd0, 0xd0, 0xd0),
            active: (0xbc, 0xd9, 0xf1),
            text: (0x00, 0x00, 0x00),
            dim: (0x57, 0x57, 0x57),
            accent: safe_accent,
            close_hover: (0xc4, 0x2b, 0x1c),
            thumb_bg: (0xe2, 0xe2, 0xe2),
        }
    }
}

/// Resolve Code C — Soft Fluent `ModernTokens` for shell flyouts, honoring
/// `ModernTokens::current(ThemeTarget::Shell)` and any explicit mode/accent overrides.
fn modern_tokens_for(mode: ThemeMode, accent: Rgb) -> ModernTokens {
    let cur = ModernTokens::current(ThemeTarget::Shell);
    let want_light = mode == ThemeMode::Light;
    let want_hex = crate::palette::rgb_to_hex(accent);
    let snap = theme::current_theme();
    if cur.is_light == want_light && snap.accent.eq_ignore_ascii_case(&want_hex) {
        cur
    } else {
        ModernTokens::from_mode_accent(want_light, &want_hex)
    }
}

/// Apply or clear an X11 SHAPE rounded-corner bounding mask (works without a compositor).
fn apply_popup_shape(conn: &RustConnection, win: Window, w: i32, h: i32, radius_px: i32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius_px.clamp(0, (w / 2).min(h / 2));
    if r <= 0 {
        let full = [Rectangle {
            x: 0,
            y: 0,
            width: w as u16,
            height: h as u16,
        }];
        let _ = conn.shape_rectangles(
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::YX_BANDED,
            win,
            0,
            0,
            &full,
        );
        return;
    }
    let mut rects: Vec<Rectangle> = Vec::with_capacity((r as usize) * 2 + 1);
    let rf = r as f32;
    for row in 0..r {
        let dy = rf - (row as f32 + 0.5);
        let dx = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).floor().max(0.0) as i32;
        let x = dx.min(w - 1);
        let rw = (w - 2 * x).max(1);
        rects.push(Rectangle {
            x: x as i16,
            y: row as i16,
            width: rw as u16,
            height: 1,
        });
    }
    if h > 2 * r {
        rects.push(Rectangle {
            x: 0,
            y: r as i16,
            width: w as u16,
            height: (h - 2 * r) as u16,
        });
    }
    for i in 0..r {
        let row = h - r + i;
        let dy = i as f32 + 0.5;
        let dx = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).floor().max(0.0) as i32;
        let x = dx.min(w - 1);
        let rw = (w - 2 * x).max(1);
        rects.push(Rectangle {
            x: x as i16,
            y: row as i16,
            width: rw as u16,
            height: 1,
        });
    }
    let _ = conn.shape_rectangles(
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::YX_BANDED,
        win,
        0,
        0,
        &rects,
    );
}

/// Draw a Code C — Soft Fluent floating flyout outer card (`tok.r_window` = 14 lpx)
/// with `tok.card` surface, `tok.border_strong` border, and a subtle top specular hairline on dark.
/// Returns the resolved physical corner radius in pixels (for X11 SHAPE sync).
#[allow(clippy::too_many_arguments)]
fn draw_modern_flyout_frame(
    surf: &mut ShmSurface,
    w: i32,
    h: i32,
    scale: f32,
    tok: &ModernTokens,
    bg_override: Option<Rgb>,
    border_override: Option<Rgb>,
    border_w: i32,
) -> i32 {
    let r = ModernTokens::radius_px(tok.r_window, w, h, scale);
    let bg = bg_override.unwrap_or(tok.card);
    let border = border_override.unwrap_or(tok.border_strong);
    let bw = border_w.max(1);
    surf.clear(tok.canvas);
    fill_rounded_rect(surf, 0, 0, w, h, r, bg);
    stroke_rounded_rect(surf, 0, 0, w, h, r, bw, border);
    if !tok.is_light && w > r * 2 + 4 {
        let spec = mix_rgb(bg, (255, 255, 255), 0.08);
        let sh = (1.0 * scale).round().max(1.0) as i32;
        surf.fill_rect(r, bw, w - r * 2, sh, spec);
    }
    r
}

/// Draw a nested `12 lpx` (`r_card`) Code C elevated section card (`tok.card2` + `tok.border`)
/// via shared `modern_ui::draw_card`.
fn draw_modern_section_card(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
    tok: &ModernTokens,
) {
    let mut inner = *tok;
    inner.card = tok.card2;
    draw_card(surf, x, y, w, h, scale, &inner);
}

/// Draw a Code C full-pill slider track with a circular white-ringed accent thumb.
#[allow(clippy::too_many_arguments)]
fn draw_modern_slider(
    surf: &mut ShmSurface,
    tx: i32,
    row_y: i32,
    tw: i32,
    row_h: i32,
    frac: f32,
    scale: f32,
    tok: &ModernTokens,
    compact: bool,
) {
    let p = |l: f32| (l * scale).round() as i32;
    let track_h = p(if compact { 5.0 } else { 6.0 }).max(4);
    let track_y = row_y + (row_h - track_h) / 2;
    let track_r = track_h / 2;
    let track_bg = if tok.is_light {
        tok.border_strong
    } else {
        mix_rgb(tok.card2, tok.border_strong, 0.75)
    };
    fill_rounded_rect(surf, tx, track_y, tw, track_h, track_r, track_bg);
    let fill_w = ((tw as f32) * frac.clamp(0.0, 1.0)).round() as i32;
    if fill_w > 0 {
        fill_rounded_rect(
            surf,
            tx,
            track_y,
            fill_w.max(track_h).min(tw),
            track_h,
            track_r,
            tok.accent,
        );
    }
    let outer_d = p(if compact { 14.0 } else { 18.0 }).max(12);
    let ring = p(2.0).max(2);
    let cx = (tx + fill_w).clamp(tx + outer_d / 2, tx + tw - outer_d / 2);
    let ox = cx - outer_d / 2;
    let oy = row_y + (row_h - outer_d) / 2;
    fill_rounded_rect(surf, ox, oy, outer_d, outer_d, outer_d / 2, (255, 255, 255));
    if tok.is_light {
        stroke_rounded_rect(
            surf,
            ox,
            oy,
            outer_d,
            outer_d,
            outer_d / 2,
            p(1.0).max(1),
            tok.border_strong,
        );
    }
    let inner_d = (outer_d - ring * 2).max(4);
    fill_rounded_rect(
        surf,
        ox + ring,
        oy + ring,
        inner_d,
        inner_d,
        inner_d / 2,
        tok.accent,
    );
}

/// Blit straight RGBA pixels clipped anti-aliased inside a rounded rectangle frame.
#[allow(clippy::too_many_arguments)]
fn blit_rgba_clipped_rounded(
    surf: &mut ShmSurface,
    dx: i32,
    dy: i32,
    img: &IconRgba,
    clip_x: i32,
    clip_y: i32,
    clip_w: i32,
    clip_h: i32,
    radius: i32,
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let r = radius.clamp(0, (clip_w.min(clip_h) / 2).max(0));
    let rf = r as f32;
    let cx_l = clip_x as f32 + rf;
    let cx_r = (clip_x + clip_w) as f32 - rf;
    let cy_t = clip_y as f32 + rf;
    let cy_b = (clip_y + clip_h) as f32 - rf;
    let dst = surf.pixels_mut();
    for iy in 0..img.h as i32 {
        let py = dy + iy;
        if py < clip_y || py >= clip_y + clip_h || py < 0 || py >= sh {
            continue;
        }
        let fy = py as f32 + 0.5;
        let cdy = if fy < cy_t {
            cy_t - fy
        } else if fy > cy_b {
            fy - cy_b
        } else {
            0.0
        };
        for ix in 0..img.w as i32 {
            let px = dx + ix;
            if px < clip_x || px >= clip_x + clip_w || px < 0 || px >= sw {
                continue;
            }
            let cov = if cdy == 0.0 || r == 0 {
                1.0
            } else {
                let fx = px as f32 + 0.5;
                let cdx = if fx < cx_l {
                    cx_l - fx
                } else if fx > cx_r {
                    fx - cx_r
                } else {
                    0.0
                };
                if cdx == 0.0 {
                    1.0
                } else {
                    let d = (cdx * cdx + cdy * cdy).sqrt();
                    (rf + 0.5 - d).clamp(0.0, 1.0)
                }
            };
            if cov <= 0.001 {
                continue;
            }
            let soff = ((iy as u32 * img.w + ix as u32) as usize) * 4;
            let raw_a = img.rgba[soff + 3] as f32 / 255.0;
            let a = (raw_a * cov).clamp(0.0, 1.0);
            if a <= 0.001 {
                continue;
            }
            let doff = ((py * sw + px) as usize) * 4;
            if a >= 0.999 {
                dst[doff] = img.rgba[soff + 2];
                dst[doff + 1] = img.rgba[soff + 1];
                dst[doff + 2] = img.rgba[soff];
                dst[doff + 3] = 255;
            } else {
                let inv = 1.0 - a;
                dst[doff] = ((img.rgba[soff + 2] as f32) * a + (dst[doff] as f32) * inv)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                dst[doff + 1] = ((img.rgba[soff + 1] as f32) * a + (dst[doff + 1] as f32) * inv)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                dst[doff + 2] = ((img.rgba[soff] as f32) * a + (dst[doff + 2] as f32) * inv)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn anchor_popup_pos_styled(
    anchor_root: [i32; 4],
    pop_w: i32,
    pop_h: i32,
    edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    classic_gap: i32,
    scale: f32,
    ui_style: UiStyle,
) -> (i32, i32) {
    let (gap, margin) = if ui_style.is_modern() {
        let m = (6.0 * scale).round().max(6.0) as i32;
        (m, m)
    } else {
        (classic_gap, 4)
    };
    let [ax, ay, aw, ah] = anchor_root;
    let (raw_x, raw_y) = match edge {
        BarEdge::Bottom => (ax + (aw - pop_w) / 2, ay - pop_h - gap),
        BarEdge::Top => (ax + (aw - pop_w) / 2, ay + ah + gap),
        BarEdge::Left => (ax + aw + gap, ay + (ah - pop_h) / 2),
        BarEdge::Right => (ax - pop_w - gap, ay + (ah - pop_h) / 2),
    };
    let x = raw_x.clamp(margin, (scr_w - pop_w - margin).max(margin));
    let y = raw_y.clamp(margin, (scr_h - pop_h - margin).max(margin));
    (x, y)
}

/// Box area-averaged downscale from BGRX X11 image data to straight RGBA.
/// Prevents aliased jagged text in hover thumbnails.
fn box_downscale_bgrx_to_rgba(raw: &[u8], sw: u32, sh: u32, tw: u32, th: u32) -> IconRgba {
    let mut rgba = vec![0u8; (tw as usize) * (th as usize) * 4];
    let sx_f = sw as f32 / tw as f32;
    let sy_f = sh as f32 / th as f32;
    for dy in 0..th {
        let y0 = ((dy as f32) * sy_f).floor() as u32;
        let y1 = (((dy + 1) as f32) * sy_f).ceil().clamp((y0 + 1) as f32, sh as f32) as u32;
        // Cap samples per pixel to keep 4K downscale sub-millisecond
        let y_step = ((y1 - y0) / 4).max(1);
        for dx in 0..tw {
            let x0 = ((dx as f32) * sx_f).floor() as u32;
            let x1 = (((dx + 1) as f32) * sx_f).ceil().clamp((x0 + 1) as f32, sw as f32) as u32;
            let x_step = ((x1 - x0) / 4).max(1);
            let mut r_sum = 0u32;
            let mut g_sum = 0u32;
            let mut b_sum = 0u32;
            let mut cnt = 0u32;
            let mut sy = y0;
            while sy < y1 {
                let row = (sy * sw) as usize;
                let mut sx = x0;
                while sx < x1 {
                    let soff = (row + sx as usize) * 4;
                    b_sum += raw[soff] as u32;
                    g_sum += raw[soff + 1] as u32;
                    r_sum += raw[soff + 2] as u32;
                    cnt += 1;
                    sx += x_step;
                }
                sy += y_step;
            }
            let doff = ((dy * tw + dx) as usize) * 4;
            if cnt > 0 {
                rgba[doff] = (r_sum / cnt) as u8;
                rgba[doff + 1] = (g_sum / cnt) as u8;
                rgba[doff + 2] = (b_sum / cnt) as u8;
            }
            rgba[doff + 3] = 255;
        }
    }
    IconRgba { w: tw, h: th, rgba }
}

/// Walk `XQueryTree` upward to find the top-level WM frame (direct child of root),
/// matching Python `thumbs.py` `frame_of()` 1:1.
fn frame_of(conn: &RustConnection, root: Window, xid: Window) -> Option<Window> {
    let mut w = xid;
    for _ in 0..10 {
        let rep = conn.query_tree(w).ok()?.reply().ok()?;
        if rep.parent == 0 || rep.parent == root || rep.parent == rep.root {
            return Some(w);
        }
        w = rep.parent;
    }
    Some(xid)
}

// ---------------------------------------------------------------------------
// 1. TooltipPopup (Exact R25 + Shell Button Hover Tooltips)
// ---------------------------------------------------------------------------

pub struct TooltipPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub text: String,
    pub rect: [i32; 4],
    shaped_radius: i32,
    last_style: UiStyle,
}

impl TooltipPopup {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            text: String::new(),
            rect: [0; 4],
            shaped_radius: 0,
            last_style: UiStyle::Classic,
        }
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        text: &str,
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        if text.is_empty() {
            self.hide(conn);
            return;
        }
        let modern = ui_style.is_modern();
        let p = |l: f32| (l * scale).round() as i32;
        let pad_x = p(if modern { 10.0 } else { 8.0 });
        let pad_y = p(if modern { 6.0 } else { 5.0 });
        let font_lpx = 12.0f32;
        let lines: Vec<&str> = text.lines().collect();
        let (max_tw, lh) = if let Some(ref mut eng) = engine {
            let mut mw = 0i32;
            for ln in &lines {
                mw = mw.max(eng.measure_width(ln, font_lpx, scale, FontRole::UiRegular));
            }
            let (_a, _d, h) = eng.line_metrics(font_lpx, scale, FontRole::UiRegular);
            (mw, h.max(p(15.0)))
        } else {
            (p(160.0), p(16.0))
        };
        let line_gap = p(2.0);
        let w = (max_tw + pad_x * 2).max(p(40.0));
        let h = (lines.len() as i32 * lh
            + (lines.len().saturating_sub(1) as i32) * line_gap
            + pad_y * 2)
            .max(p(24.0));

        let scr = &conn.setup().roots[screen_num];
        let (x, y) = anchor_popup_pos_styled(
            anchor_root,
            w,
            h,
            edge,
            scr.width_in_pixels as i32,
            scr.height_in_pixels as i32,
            p(4.0),
            scale,
            ui_style,
        );

        let same = self.visible()
            && self.text == text
            && self.rect == [x, y, w, h]
            && self.last_style == ui_style;
        if same {
            return;
        }
        let was_mapped = self.visible();
        let old_rect = self.rect;
        self.text = text.to_string();
        self.rect = [x, y, w, h];
        self.last_style = ui_style;

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE,
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        let Some((win, gc)) = self.win else { return };
        let Some(ref mut surf) = self.surf else { return };
        surf.ensure_size(conn, w as u32, h as u32);

        let bdr = p(1.0).max(1);
        let (shape_r, text_col) = if modern {
            let tok = modern_tokens_for(mode, accent);
            let r = draw_modern_flyout_frame(surf, w, h, scale, &tok, flyout_bg, None, bdr);
            (r, tok.text)
        } else {
            let pal = popup_colors(mode, flyout_bg, accent);
            surf.clear(pal.bg);
            surf.stroke_rect(0, 0, w, h, bdr, pal.border);
            (0, pal.text)
        };

        let mut cy = pad_y;
        for ln in &lines {
            draw_text_centered_v(
                surf,
                engine,
                pad_x,
                cy,
                lh,
                w - pad_x,
                ln,
                font_lpx,
                scale,
                FontRole::UiRegular,
                text_col,
            );
            cy += lh + line_gap;
        }

        // Configure, shape & map AFTER pixels are ready, then present atomically!
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .width(w as u32)
                .height(h as u32)
                .stack_mode(StackMode::ABOVE),
        );
        if (shape_r > 0 || self.shaped_radius > 0)
            && (!was_mapped || old_rect[2] != w || old_rect[3] != h || shape_r != self.shaped_radius)
        {
            apply_popup_shape(conn, win, w, h, shape_r);
            self.shaped_radius = shape_r;
        }
        if !was_mapped {
            let _ = conn.map_window(win);
        }
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.text.clear();
        self.rect = [0; 4];
        self.shaped_radius = 0;
    }
}

// ---------------------------------------------------------------------------
// 2. WindowPreviewPopup (Zero-Flicker, XComposite Frame Redirect, Zero Self-Capture!)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct PreviewCard {
    pub xid: Window,
    pub title: String,
    pub active: bool,
    pub icon: Option<IconRgba>,
    pub thumb: Option<IconRgba>,
    pub card_rect: [i32; 4],
    pub close_rect: [i32; 4],
}

pub enum PreviewHit {
    Activate(Window),
    Close(Window),
    None,
}

pub struct WindowPreviewPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub group_id: String,
    pub rect: [i32; 4],
    pub cards: Vec<PreviewCard>,
    hover_card: Option<usize>,
    hover_close: Option<usize>,
    /// Map of client XID -> redirected top-level frame window (unredirected on hide!).
    redirected_frames: HashMap<Window, Window>,
    /// Last clean thumbnail per client XID (used for minimized windows & avoiding self-capture).
    thumb_cache: HashMap<Window, IconRgba>,
    composite_ok: bool,
    anchor_root: [i32; 4],
    anchor_edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    shaped_radius: i32,
    last_style: UiStyle,
}

impl WindowPreviewPopup {
    pub fn new(conn: &RustConnection) -> Self {
        let composite_ok = composite::query_version(conn, 0, 4)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        Self {
            win: None,
            surf: None,
            group_id: String::new(),
            rect: [0; 4],
            cards: Vec::new(),
            hover_card: None,
            hover_close: None,
            redirected_frames: HashMap::new(),
            thumb_cache: HashMap::new(),
            composite_ok,
            anchor_root: [0; 4],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 1080,
            shaped_radius: 0,
            last_style: UiStyle::Classic,
        }
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    pub fn forget_window(&mut self, conn: &RustConnection, xid: Window) {
        if let Some(frame) = self.redirected_frames.remove(&xid) {
            let _ = conn.composite_unredirect_window(frame, Redirect::AUTOMATIC);
        }
        self.thumb_cache.remove(&xid);
    }

    /// Capture a clean thumbnail of `xid`:
    /// - Redirects the TOP-LEVEL WM frame via XComposite `AUTOMATIC` and reads its off-screen
    ///   named pixmap so overlapping popups (including our own preview!) are NEVER captured!
    /// - If XComposite off-screen pixmap is unavailable, ONLY reads the window when our preview
    ///   popup is NOT currently mapped (otherwise returns cached thumbnail -> ZERO self-capture!).
    fn capture_thumb(
        &mut self,
        conn: &RustConnection,
        root: Window,
        xid: Window,
        max_w: u32,
        max_h: u32,
        popup_currently_mapped: bool,
    ) -> Option<IconRgba> {
        let frame = self
            .redirected_frames
            .get(&xid)
            .copied()
            .or_else(|| frame_of(conn, root, xid))
            .unwrap_or(xid);

        let attr = conn.get_window_attributes(frame).ok()?.reply().ok()?;
        if attr.map_state != MapState::VIEWABLE {
            // Minimized / unmapped: return last cached clean thumbnail!
            return self.thumb_cache.get(&xid).cloned();
        }
        let geom = conn.get_geometry(frame).ok()?.reply().ok()?;
        let sw = geom.width as u32;
        let sh = geom.height as u32;
        if sw < 8 || sh < 8 || sw > 8192 || sh > 8192 {
            return self.thumb_cache.get(&xid).cloned();
        }

        let mut named_pm = None;
        if self.composite_ok {
            if !self.redirected_frames.contains_key(&xid) {
                if conn.composite_redirect_window(frame, Redirect::AUTOMATIC).is_ok() {
                    let _ = conn.sync();
                    self.redirected_frames.insert(xid, frame);
                }
            }
            if let Ok(pm) = conn.generate_id() {
                if conn.composite_name_window_pixmap(frame, pm).is_ok() {
                    let _ = conn.sync();
                    named_pm = Some(pm);
                }
            }
        }

        // CRITICAL ANTI-SELF-CAPTURE GUARD:
        // If we do NOT have an isolated off-screen XComposite pixmap AND our preview popup is
        // already mapped on screen, NEVER run get_image over the live framebuffer!
        if named_pm.is_none() && popup_currently_mapped {
            return self.thumb_cache.get(&xid).cloned();
        }

        let drawable = named_pm.unwrap_or(frame);
        let img_reply = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                drawable,
                0,
                0,
                geom.width,
                geom.height,
                u32::MAX,
            )
            .ok()
            .and_then(|c| c.reply().ok());
        if let Some(pm) = named_pm {
            let _ = conn.free_pixmap(pm);
        }
        let Some(reply) = img_reply else {
            return self.thumb_cache.get(&xid).cloned();
        };
        let raw = &reply.data;
        if raw.len() < (sw as usize) * (sh as usize) * 4 {
            return self.thumb_cache.get(&xid).cloned();
        }

        let k = (max_w as f32 / sw as f32)
            .min(max_h as f32 / sh as f32)
            .min(1.0);
        let tw = ((sw as f32 * k).round() as u32).max(1);
        let th = ((sh as f32 * k).round() as u32).max(1);

        let thumb = box_downscale_bgrx_to_rgba(raw, sw, sh, tw, th);
        self.thumb_cache.insert(xid, thumb.clone());
        Some(thumb)
    }

    fn recompute_card_layout(&mut self, scale: f32, with_previews: bool, ui_style: UiStyle) {
        let p = |l: f32| (l * scale).round() as i32;
        let modern = ui_style.is_modern();
        let thumb_w = p(200.0);
        let thumb_h = p(120.0);
        let hdr_h = p(28.0);
        let pad = p(8.0);
        let card_w = if with_previews { thumb_w + pad * 2 } else { p(240.0) };
        let card_h = if with_previews {
            hdr_h + thumb_h + pad
        } else {
            p(32.0)
        };
        let shown = self.cards.len();
        let outer = if modern { p(6.0) } else { p(1.0) };
        let card_gap = if modern { p(6.0) } else { 0 };
        let total_w = if with_previews {
            shown as i32 * card_w + outer * 2 + (shown as i32 - 1).max(0) * card_gap
        } else {
            card_w + outer * 2
        };
        let total_h = if with_previews {
            card_h + outer * 2
        } else {
            shown as i32 * card_h + outer * 2 + (shown as i32 - 1).max(0) * card_gap
        };
        let (x, y) = anchor_popup_pos_styled(
            self.anchor_root,
            total_w,
            total_h,
            self.anchor_edge,
            self.scr_w,
            self.scr_h,
            0,
            scale,
            ui_style,
        );
        self.rect = [x, y, total_w, total_h];
        let close_sz = p(22.0);
        let close_inset = if modern { p(4.0) } else { p(3.0) };
        for (i, c) in self.cards.iter_mut().enumerate() {
            let (cx, cy) = if with_previews {
                (outer + i as i32 * (card_w + card_gap), outer)
            } else {
                (outer, outer + i as i32 * (card_h + card_gap))
            };
            c.card_rect = [cx, cy, card_w, card_h];
            c.close_rect = [
                cx + card_w - close_sz - close_inset,
                cy + (hdr_h - close_sz) / 2,
                close_sz,
                close_sz,
            ];
        }
        self.last_style = ui_style;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        group_id: &str,
        items: &[(Window, String, bool, Option<IconRgba>)],
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        with_previews: bool,
        xdnd_aware_atom: Option<x11rb::protocol::xproto::Atom>,
        ui_style: UiStyle,
    ) {
        if items.is_empty() {
            self.hide(conn);
            return;
        }
        let p = |l: f32| (l * scale).round() as i32;
        let thumb_w = p(200.0);
        let thumb_h = p(120.0);
        let max_cards = 6usize;
        let shown = items.len().min(max_cards);

        let scr = &conn.setup().roots[screen_num];
        let root = scr.root;
        self.anchor_root = anchor_root;
        self.anchor_edge = edge;
        self.scr_w = scr.width_in_pixels as i32;
        self.scr_h = scr.height_in_pixels as i32;

        let was_mapped = self.visible();
        let same_group = was_mapped && self.group_id == group_id;

        // Capture thumbnails BEFORE mapping the popup!
        let mut cards = Vec::with_capacity(shown);
        for (xid, title, active, icon) in items.iter().take(shown) {
            let thumb = if with_previews {
                self.capture_thumb(conn, root, *xid, thumb_w as u32, thumb_h as u32, was_mapped)
            } else {
                None
            };
            cards.push(PreviewCard {
                xid: *xid,
                title: title.clone(),
                active: *active,
                icon: icon.clone(),
                thumb,
                card_rect: [0; 4],
                close_rect: [0; 4],
            });
        }

        let old_rect = self.rect;
        self.group_id = group_id.to_string();
        self.cards = cards;
        self.recompute_card_layout(scale, with_previews, ui_style);
        let [x, y, total_w, total_h] = self.rect;
        if !same_group {
            self.hover_card = None;
            self.hover_close = None;
        }

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                total_w as u16,
                total_h as u16,
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::ENTER_WINDOW
                    | EventMask::LEAVE_WINDOW,
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            if let Some(aware) = xdnd_aware_atom {
                let _ = conn.change_property32(
                    x11rb::protocol::xproto::PropMode::REPLACE,
                    win,
                    aware,
                    x11rb::protocol::xproto::AtomEnum::ATOM,
                    &[5u32],
                );
            }
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        // Paint offscreen buffer BEFORE mapping/presenting so zero blank flash ever occurs!
        let shape_r = self.render_pixels(
            conn,
            engine,
            scale,
            mode,
            flyout_bg,
            accent,
            with_previews,
            ui_style,
        );

        if let Some((win, gc)) = self.win {
            if !was_mapped || old_rect != self.rect {
                let _ = conn.configure_window(
                    win,
                    &ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(total_w as u32)
                        .height(total_h as u32)
                        .stack_mode(StackMode::ABOVE),
                );
            }
            if (shape_r > 0 || self.shaped_radius > 0)
                && (!was_mapped || old_rect[2] != total_w || old_rect[3] != total_h || shape_r != self.shaped_radius)
            {
                apply_popup_shape(conn, win, total_w, total_h, shape_r);
                self.shaped_radius = shape_r;
            }
            if !was_mapped {
                let _ = conn.map_window(win);
            }
            if let Some(ref surf) = self.surf {
                let _ = surf.present(conn, win, gc, depth);
            }
            let _ = conn.flush();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pixels(
        &mut self,
        conn: &RustConnection,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        with_previews: bool,
        ui_style: UiStyle,
    ) -> i32 {
        let Some(ref mut surf) = self.surf else { return 0 };
        let w = self.rect[2];
        let h = self.rect[3];
        surf.ensure_size(conn, w.max(1) as u32, h.max(1) as u32);

        let p = |l: f32| (l * scale).round() as i32;
        let bdr = p(1.0).max(1);
        let ico_sz = p(16.0);
        let hdr_h = p(28.0);
        let pad = p(8.0);

        if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            let shape_r = draw_modern_flyout_frame(surf, w, h, scale, &tok, flyout_bg, None, bdr);
            let thumb_bg = if tok.is_light { tok.sidebar } else { tok.canvas };

            for (i, c) in self.cards.iter().enumerate() {
                let [cx, cy, cw, ch] = c.card_rect;
                let cr = ModernTokens::radius_px(tok.r_tile, cw, ch, scale);
                let (bg, rim) = if self.hover_card == Some(i) {
                    (tok.hover, tok.border_strong)
                } else if c.active {
                    (tok.accent_soft, tok.accent)
                } else {
                    (tok.card2, tok.border)
                };
                fill_rounded_rect(surf, cx, cy, cw, ch, cr, bg);
                stroke_rounded_rect(surf, cx, cy, cw, ch, cr, bdr, rim);

                // Header: 16px icon + title + circular close X
                let ix = cx + pad;
                let iy = cy + (hdr_h - ico_sz) / 2;
                if let Some(ref ic) = c.icon {
                    let small = scale_rgba(&ic.rgba, ic.w, ic.h, ico_sz.max(8) as u32);
                    blit_straight_rgba_alpha(surf, ix, iy, &small, 1.0);
                }
                let tx = ix + ico_sz + p(6.0);
                let max_tx = c.close_rect[0] - p(4.0);
                draw_text_centered_v(
                    surf,
                    engine,
                    tx,
                    cy,
                    hdr_h,
                    max_tx,
                    &c.title,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    tok.text,
                );

                // Circular hover close button
                let [clx, cly, clw, clh] = c.close_rect;
                let cl_r = clw.min(clh) / 2;
                let close_hot = self.hover_close == Some(i);
                if close_hot {
                    fill_rounded_rect(surf, clx, cly, clw, clh, cl_r, tok.danger);
                } else if self.hover_card == Some(i) {
                    fill_rounded_rect(
                        surf,
                        clx,
                        cly,
                        clw,
                        clh,
                        cl_r,
                        mix_rgb(bg, tok.text, 0.08),
                    );
                }
                let close_ink = if close_hot {
                    (255, 255, 255)
                } else if self.hover_card == Some(i) {
                    tok.text
                } else {
                    tok.muted
                };
                draw_text_centered_hv(
                    surf,
                    engine,
                    clx,
                    cly,
                    clw,
                    clh,
                    "×",
                    13.0,
                    scale,
                    FontRole::UiRegular,
                    close_ink,
                );

                // 10 lpx rounded thumbnail frame
                if with_previews {
                    let th_x = cx + pad;
                    let th_y = cy + hdr_h;
                    let th_w = cw - pad * 2;
                    let th_h = ch - hdr_h - pad;
                    let th_r = ModernTokens::radius_px(tok.r_tile, th_w, th_h, scale);
                    fill_rounded_rect(surf, th_x, th_y, th_w, th_h, th_r, thumb_bg);
                    if let Some(ref th) = c.thumb {
                        let bx = th_x + (th_w - th.w as i32) / 2;
                        let by = th_y + (th_h - th.h as i32) / 2;
                        blit_rgba_clipped_rounded(
                            surf, bx, by, th, th_x, th_y, th_w, th_h, th_r,
                        );
                    } else if let Some(ref ic) = c.icon {
                        let big = scale_rgba(&ic.rgba, ic.w, ic.h, p(48.0).max(16) as u32);
                        let bx = th_x + (th_w - big.w as i32) / 2;
                        let by = th_y + (th_h - big.h as i32) / 2;
                        blit_straight_rgba_alpha(surf, bx, by, &big, 1.0);
                    }
                    stroke_rounded_rect(surf, th_x, th_y, th_w, th_h, th_r, bdr, tok.border);
                }
            }
            return shape_r;
        }

        // Classic mode — 100% pixel-identical
        let pal = popup_colors(mode, flyout_bg, accent);
        surf.clear(pal.bg);
        surf.stroke_rect(0, 0, w, h, bdr, pal.border);

        for (i, c) in self.cards.iter().enumerate() {
            let [cx, cy, cw, ch] = c.card_rect;
            let bg = if self.hover_card == Some(i) {
                pal.hover
            } else if c.active {
                pal.active
            } else {
                pal.bg
            };
            surf.fill_rect(cx, cy, cw, ch, bg);

            // Header: 16px icon + title + close X
            let ix = cx + pad;
            let iy = cy + (hdr_h - ico_sz) / 2;
            if let Some(ref ic) = c.icon {
                let small = scale_rgba(&ic.rgba, ic.w, ic.h, ico_sz.max(8) as u32);
                blit_straight_rgba_alpha(surf, ix, iy, &small, 1.0);
            }
            let tx = ix + ico_sz + p(6.0);
            let max_tx = c.close_rect[0] - p(4.0);
            draw_text_centered_v(
                surf,
                engine,
                tx,
                cy,
                hdr_h,
                max_tx,
                &c.title,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text,
            );

            // Close button
            let [clx, cly, clw, clh] = c.close_rect;
            let close_hot = self.hover_close == Some(i);
            if close_hot {
                surf.fill_rect(clx, cly, clw, clh, pal.close_hover);
            }
            let close_ink = if close_hot { (255, 255, 255) } else { pal.text };
            draw_text_centered_hv(
                surf,
                engine,
                clx,
                cly,
                clw,
                clh,
                "×",
                13.0,
                scale,
                FontRole::UiRegular,
                close_ink,
            );

            if with_previews {
                let th_x = cx + pad;
                let th_y = cy + hdr_h;
                let th_w = cw - pad * 2;
                let th_h = ch - hdr_h - pad;
                surf.fill_rect(th_x, th_y, th_w, th_h, pal.thumb_bg);
                if let Some(ref th) = c.thumb {
                    let bx = th_x + (th_w - th.w as i32) / 2;
                    let by = th_y + (th_h - th.h as i32) / 2;
                    blit_straight_rgba_alpha(surf, bx, by, th, 1.0);
                } else if let Some(ref ic) = c.icon {
                    let big = scale_rgba(&ic.rgba, ic.w, ic.h, p(48.0).max(16) as u32);
                    let bx = th_x + (th_w - big.w as i32) / 2;
                    let by = th_y + (th_h - big.h as i32) / 2;
                    blit_straight_rgba_alpha(surf, bx, by, &big, 1.0);
                }
            }
        }
        0
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        with_previews: bool,
        ui_style: UiStyle,
    ) {
        let Some((win, gc)) = self.win else { return };
        let old_rect = self.rect;
        if self.last_style != ui_style {
            self.recompute_card_layout(scale, with_previews, ui_style);
        }
        let shape_r = self.render_pixels(
            conn,
            engine,
            scale,
            mode,
            flyout_bg,
            accent,
            with_previews,
            ui_style,
        );
        if self.rect != old_rect {
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(self.rect[0])
                    .y(self.rect[1])
                    .width(self.rect[2] as u32)
                    .height(self.rect[3] as u32)
                    .stack_mode(StackMode::ABOVE),
            );
        }
        if (shape_r > 0 || self.shaped_radius > 0)
            && (old_rect[2] != self.rect[2] || old_rect[3] != self.rect[3] || shape_r != self.shaped_radius)
        {
            apply_popup_shape(conn, win, self.rect[2], self.rect[3], shape_r);
            self.shaped_radius = shape_r;
        }
        if let Some(ref surf) = self.surf {
            let _ = surf.present(conn, win, gc, depth);
        }
        let _ = conn.flush();
    }

    pub fn handle_motion(&mut self, mx: i32, my: i32) -> bool {
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        let hc = self.cards.iter().position(|c| hit(c.card_rect));
        let hcl = self.cards.iter().position(|c| hit(c.close_rect));
        if hc != self.hover_card || hcl != self.hover_close {
            self.hover_card = hc;
            self.hover_close = hcl;
            return true;
        }
        false
    }

    pub fn card_window_at_root(&self, rx: i32, ry: i32) -> Option<Window> {
        if !self.visible() {
            return None;
        }
        let lx = rx - self.rect[0];
        let ly = ry - self.rect[1];
        for c in &self.cards {
            let r = c.card_rect;
            if lx >= r[0] && lx < r[0] + r[2] && ly >= r[1] && ly < r[1] + r[3] {
                return Some(c.xid);
            }
        }
        None
    }

    pub fn handle_click(&self, mx: i32, my: i32, button: u8) -> PreviewHit {
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        for c in &self.cards {
            if hit(c.close_rect) && (button == 1 || button == 2) {
                return PreviewHit::Close(c.xid);
            }
            if hit(c.card_rect) {
                return if button == 2 {
                    PreviewHit::Close(c.xid)
                } else if button == 1 {
                    PreviewHit::Activate(c.xid)
                } else {
                    PreviewHit::None
                };
            }
        }
        PreviewHit::None
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        for (_xid, frame) in self.redirected_frames.drain() {
            let _ = conn.composite_unredirect_window(frame, Redirect::AUTOMATIC);
        }
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.cards.clear();
        self.group_id.clear();
        self.hover_card = None;
        self.hover_close = None;
        self.rect = [0; 4];
        self.shaped_radius = 0;
    }
}

// ---------------------------------------------------------------------------
// 3. TrayOverflowPopup (3-Column Grid of Hidden SNI Icons + Zero-Flicker + Drag-Drop)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Clone)]
pub struct OverflowSlot {
    pub id: String,
    pub bus: String,
    pub path: String,
    pub title: String,
    pub icon: Option<IconRgba>,
    pub rect: [i32; 4],
}

pub struct TrayOverflowPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub rect: [i32; 4],
    pub slots: Vec<OverflowSlot>,
    hover_idx: Option<usize>,
    pub drop_highlight: bool,
    pub dragging_id: Option<String>,
    pub show_extra_drop_slot: bool,
    pub drop_slot_idx: Option<usize>,
    anchor_root: [i32; 4],
    anchor_edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    shaped_radius: i32,
    last_style: UiStyle,
}

impl TrayOverflowPopup {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            rect: [0; 4],
            slots: Vec::new(),
            hover_idx: None,
            drop_highlight: false,
            dragging_id: None,
            show_extra_drop_slot: false,
            drop_slot_idx: None,
            anchor_root: [0; 4],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 1080,
            shaped_radius: 0,
            last_style: UiStyle::Classic,
        }
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    pub fn contains_root(&self, rx: i32, ry: i32) -> bool {
        if !self.visible() {
            return false;
        }
        let [x, y, w, h] = self.rect;
        rx >= x && rx < x + w && ry >= y && ry < y + h
    }

    fn recompute_slot_layout(&mut self, scale: f32, ui_style: UiStyle) {
        let p = |l: f32| (l * scale).round() as i32;
        let pad = if ui_style.is_modern() { p(8.0) } else { p(6.0) };
        let cell = p(36.0);
        let cols = 3i32;
        let (w, h) = if self.slots.is_empty() && !self.show_extra_drop_slot {
            (p(176.0), p(48.0))
        } else {
            let extra = if self.show_extra_drop_slot { 1 } else { 0 };
            let n = (self.slots.len() + extra) as i32;
            let c_used = n.min(cols).max(1);
            let rows = ((n + cols - 1) / cols).max(1);
            for (idx, slot) in self.slots.iter_mut().enumerate() {
                let r = (idx as i32) / cols;
                let c = (idx as i32) % cols;
                slot.rect = [pad + c * cell, pad + r * cell, cell, cell];
            }
            (c_used * cell + pad * 2, rows * cell + pad * 2)
        };
        let (x, y) = anchor_popup_pos_styled(
            self.anchor_root,
            w,
            h,
            self.anchor_edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        self.rect = [x, y, w, h];
        self.last_style = ui_style;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        items: Vec<(String, String, String, String, Option<IconRgba>)>,
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let scr = &conn.setup().roots[screen_num];
        self.anchor_root = anchor_root;
        self.anchor_edge = edge;
        self.scr_w = scr.width_in_pixels as i32;
        self.scr_h = scr.height_in_pixels as i32;

        let was_mapped = self.visible();
        let old_rect = self.rect;
        self.slots = items
            .into_iter()
            .map(|(id, bus, path, title, icon)| OverflowSlot {
                id,
                bus,
                path,
                title,
                icon,
                rect: [0; 4],
            })
            .collect();
        self.recompute_slot_layout(scale, ui_style);
        let [x, y, w, h] = self.rect;
        if let Some(hi) = self.hover_idx {
            if hi >= self.slots.len() {
                self.hover_idx = None;
            }
        }

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::ENTER_WINDOW
                    | EventMask::LEAVE_WINDOW
                    | flyout_key_events(),
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        // Paint BEFORE mapping so zero uninitialized flash ever occurs!
        let shape_r = self.render_pixels(conn, engine, scale, mode, flyout_bg, accent, ui_style);

        if let Some((win, gc)) = self.win {
            if !was_mapped || old_rect != self.rect {
                let _ = conn.configure_window(
                    win,
                    &ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(w as u32)
                        .height(h as u32)
                        .stack_mode(StackMode::ABOVE),
                );
            }
            if (shape_r > 0 || self.shaped_radius > 0)
                && (!was_mapped || old_rect[2] != w || old_rect[3] != h || shape_r != self.shaped_radius)
            {
                apply_popup_shape(conn, win, w, h, shape_r);
                self.shaped_radius = shape_r;
            }
            if !was_mapped {
                let _ = conn.map_window(win);
            }
            if let Some(ref surf) = self.surf {
                let _ = surf.present(conn, win, gc, depth);
            }
            let _ = conn.flush();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pixels(
        &mut self,
        conn: &RustConnection,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) -> i32 {
        let Some(ref mut surf) = self.surf else { return 0 };
        let w = self.rect[2];
        let h = self.rect[3];
        surf.ensure_size(conn, w.max(1) as u32, h.max(1) as u32);

        let p = |l: f32| (l * scale).round() as i32;
        let bdr = if self.drop_highlight {
            p(2.0).max(2)
        } else {
            p(1.0).max(1)
        };

        if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            let bdr_override = if self.drop_highlight {
                Some(tok.accent)
            } else {
                None
            };
            let shape_r =
                draw_modern_flyout_frame(surf, w, h, scale, &tok, flyout_bg, bdr_override, bdr);
            let thin = p(1.0).max(1);

            if self.slots.is_empty() && !self.show_extra_drop_slot {
                let msg = if self.drop_highlight {
                    "Drop icon here to hide"
                } else {
                    "No hidden icons"
                };
                draw_text_centered_hv(
                    surf,
                    engine,
                    0,
                    0,
                    w,
                    h,
                    msg,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    if self.drop_highlight { tok.accent } else { tok.text },
                );
            } else {
                let ico_sz = p(16.0).max(16) as u32;
                for (i, slot) in self.slots.iter().enumerate() {
                    let [sx, sy, sw, sh] = slot.rect;
                    let being_dragged = self
                        .dragging_id
                        .as_deref()
                        .is_some_and(|d| d == slot.id);
                    if self.hover_idx == Some(i) {
                        let tx = sx + p(2.0);
                        let ty = sy + p(2.0);
                        let tw = (sw - p(4.0)).max(8);
                        let th = (sh - p(4.0)).max(8);
                        let tr = ModernTokens::radius_px(tok.r_tile, tw, th, scale);
                        fill_rounded_rect(surf, tx, ty, tw, th, tr, tok.hover);
                        stroke_rounded_rect(surf, tx, ty, tw, th, tr, thin, tok.border);
                    }
                    if self.drop_highlight && self.drop_slot_idx == Some(i) && !being_dragged {
                        let bw = p(3.0).max(2);
                        let bh = (sh - p(8.0)).max(6);
                        fill_rounded_rect(
                            surf,
                            sx + p(1.0),
                            sy + p(4.0),
                            bw,
                            bh,
                            bw / 2,
                            tok.accent,
                        );
                    }
                    if let Some(ref ic) = slot.icon {
                        let scaled = if ic.w == ico_sz && ic.h == ico_sz {
                            ic.clone()
                        } else {
                            scale_rgba(&ic.rgba, ic.w, ic.h, ico_sz)
                        };
                        let ix = sx + (sw - scaled.w as i32) / 2;
                        let iy = sy + (sh - scaled.h as i32) / 2;
                        blit_straight_rgba_alpha(
                            surf,
                            ix,
                            iy,
                            &scaled,
                            if being_dragged { 0.25 } else { 1.0 },
                        );
                    }
                }
                if self.show_extra_drop_slot {
                    let pad = p(8.0);
                    let cell = p(36.0);
                    let idx = self.slots.len() as i32;
                    let r = idx / 3;
                    let c = idx % 3;
                    let sx = pad + c * cell + p(2.0);
                    let sy = pad + r * cell + p(2.0);
                    let sw = (cell - p(4.0)).max(8);
                    let sh = (cell - p(4.0)).max(8);
                    let dr = ModernTokens::radius_px(tok.r_tile, sw, sh, scale);
                    let fill = if self.drop_highlight {
                        mix_rgb(tok.card, tok.accent, 0.28)
                    } else {
                        tok.card2
                    };
                    let rim = if self.drop_highlight {
                        tok.accent
                    } else {
                        tok.border_strong
                    };
                    if self.drop_highlight {
                        let halo = p(2.0).max(2);
                        fill_rounded_rect_alpha(
                            surf,
                            sx - halo,
                            sy - halo,
                            sw + halo * 2,
                            sh + halo * 2,
                            (dr + halo).min((sw + halo * 2) / 2),
                            tok.accent,
                            0.22,
                        );
                    }
                    fill_rounded_rect(surf, sx, sy, sw, sh, dr, fill);
                    stroke_rounded_rect(surf, sx, sy, sw, sh, dr, p(1.5).max(1), rim);
                    let cx = sx + sw / 2;
                    let cy = sy + sh / 2;
                    let arm = p(5.0).max(3);
                    let t = p(2.0).max(2);
                    fill_rounded_rect(surf, cx - arm, cy - t / 2, arm * 2 + 1, t, t / 2, rim);
                    fill_rounded_rect(surf, cx - t / 2, cy - arm, t, arm * 2 + 1, t / 2, rim);
                }
            }
            return shape_r;
        }

        // Classic mode — 100% pixel-identical
        let pal = popup_colors(mode, flyout_bg, accent);
        let bdr_col = if self.drop_highlight {
            pal.accent
        } else {
            pal.border
        };
        surf.clear(pal.bg);
        surf.stroke_rect(0, 0, w, h, bdr, bdr_col);

        if self.slots.is_empty() && !self.show_extra_drop_slot {
            let msg = if self.drop_highlight {
                "Drop icon here to hide"
            } else {
                "No hidden icons"
            };
            draw_text_centered_hv(
                surf,
                engine,
                0,
                0,
                w,
                h,
                msg,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        } else {
            let ico_sz = p(16.0).max(16) as u32;
            for (i, slot) in self.slots.iter().enumerate() {
                let [sx, sy, sw, sh] = slot.rect;
                let being_dragged = self
                    .dragging_id
                    .as_deref()
                    .is_some_and(|d| d == slot.id);
                if self.hover_idx == Some(i) {
                    surf.fill_rect(sx, sy, sw, sh, pal.hover);
                }
                if self.drop_highlight && self.drop_slot_idx == Some(i) && !being_dragged {
                    let b = p(2.0).max(2);
                    surf.fill_rect(sx + p(1.0), sy + p(3.0), b, (sh - p(6.0)).max(4), pal.accent);
                }
                if let Some(ref ic) = slot.icon {
                    let scaled = if ic.w == ico_sz && ic.h == ico_sz {
                        ic.clone()
                    } else {
                        scale_rgba(&ic.rgba, ic.w, ic.h, ico_sz)
                    };
                    let ix = sx + (sw - scaled.w as i32) / 2;
                    let iy = sy + (sh - scaled.h as i32) / 2;
                    blit_straight_rgba_alpha(
                        surf,
                        ix,
                        iy,
                        &scaled,
                        if being_dragged { 0.25 } else { 1.0 },
                    );
                }
            }
            if self.show_extra_drop_slot {
                let pad = p(6.0);
                let cell = p(36.0);
                let idx = self.slots.len() as i32;
                let r = idx / 3;
                let c = idx % 3;
                let sx = pad + c * cell + p(2.0);
                let sy = pad + r * cell + p(2.0);
                let sw = (cell - p(4.0)).max(8);
                let sh = (cell - p(4.0)).max(8);
                let fill = if self.drop_highlight {
                    crate::palette::blend_over(pal.bg, pal.accent, 0.28)
                } else {
                    crate::palette::blend_over(pal.bg, pal.text, 0.08)
                };
                let rim = if self.drop_highlight {
                    pal.accent
                } else {
                    pal.border
                };
                surf.fill_rect(sx, sy, sw, sh, fill);
                surf.stroke_rect(sx, sy, sw, sh, p(1.5).max(1), rim);
                let cx = sx + sw / 2;
                let cy = sy + sh / 2;
                let arm = p(5.0).max(3);
                let t = p(1.5).max(1);
                surf.fill_rect(cx - arm, cy - t / 2, arm * 2 + 1, t, rim);
                surf.fill_rect(cx - t / 2, cy - arm, t, arm * 2 + 1, rim);
            }
        }
        0
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let Some((win, gc)) = self.win else { return };
        let old_rect = self.rect;
        if self.last_style != ui_style {
            self.recompute_slot_layout(scale, ui_style);
        }
        let shape_r = self.render_pixels(conn, engine, scale, mode, flyout_bg, accent, ui_style);
        if self.rect != old_rect {
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(self.rect[0])
                    .y(self.rect[1])
                    .width(self.rect[2] as u32)
                    .height(self.rect[3] as u32)
                    .stack_mode(StackMode::ABOVE),
            );
        }
        if (shape_r > 0 || self.shaped_radius > 0)
            && (old_rect[2] != self.rect[2] || old_rect[3] != self.rect[3] || shape_r != self.shaped_radius)
        {
            apply_popup_shape(conn, win, self.rect[2], self.rect[3], shape_r);
            self.shaped_radius = shape_r;
        }
        if let Some(ref surf) = self.surf {
            let _ = surf.present(conn, win, gc, depth);
        }
        let _ = conn.flush();
    }

    pub fn handle_motion(&mut self, mx: i32, my: i32) -> bool {
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        let nh = self.slots.iter().position(|s| hit(s.rect));
        if nh != self.hover_idx {
            self.hover_idx = nh;
            return true;
        }
        false
    }

    pub fn hit_slot(&self, mx: i32, my: i32) -> Option<&OverflowSlot> {
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        self.slots.iter().find(|s| hit(s.rect))
    }

    pub fn hit_slot_index_root(&self, rx: i32, ry: i32) -> Option<usize> {
        if !self.contains_root(rx, ry) {
            return None;
        }
        let lx = rx - self.rect[0];
        let ly = ry - self.rect[1];
        self.slots.iter().position(|s| {
            let r = s.rect;
            lx >= r[0] && lx < r[0] + r[2] && ly >= r[1] && ly < r[1] + r[3]
        })
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.slots.clear();
        self.hover_idx = None;
        self.drop_highlight = false;
        self.dragging_id = None;
        self.show_extra_drop_slot = false;
        self.drop_slot_idx = None;
        self.rect = [0; 4];
        self.shaped_radius = 0;
    }
}

/// Crisp floating icon card following the pointer during tray icon drag-and-drop
/// (visual parity with GTK `drag_set_icon_gicon` in Python `tray.py`).
pub struct TrayDragGhost {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    size: i32,
    shaped_radius: i32,
}

impl TrayDragGhost {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            size: 0,
            shaped_radius: 0,
        }
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        icon: Option<&IconRgba>,
        rx: i32,
        ry: i32,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let p = |l: f32| (l * scale).round() as i32;
        let sz = p(32.0).max(28);
        let off = p(12.0).max(10);
        let scr = &conn.setup().roots[screen_num];
        let x = (rx + off).clamp(0, (scr.width_in_pixels as i32 - sz).max(0));
        let y = (ry + off).clamp(0, (scr.height_in_pixels as i32 - sz).max(0));
        self.size = sz;

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                sz as u16,
                sz as u16,
                EventMask::NO_EVENT,
            ) else {
                return;
            };
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        let mut shape_r = 0;
        if let Some(ref mut surf) = self.surf {
            surf.ensure_size(conn, sz as u32, sz as u32);
            if ui_style.is_modern() {
                let tok = modern_tokens_for(mode, accent);
                let r = ModernTokens::radius_px(tok.r_tile, sz, sz, scale);
                let bg = flyout_bg.unwrap_or(tok.card);
                surf.clear(tok.canvas);
                fill_rounded_rect(surf, 0, 0, sz, sz, r, bg);
                stroke_rounded_rect(surf, 0, 0, sz, sz, r, p(1.5).max(1), tok.accent);
                shape_r = r;
            } else {
                let pal = popup_colors(mode, flyout_bg, accent);
                surf.clear(pal.bg);
                surf.stroke_rect(0, 0, sz, sz, p(1.5).max(1), pal.accent);
            }
            if let Some(ic) = icon {
                let ico_sz = p(18.0).max(16) as u32;
                let scaled = if ic.w == ico_sz && ic.h == ico_sz {
                    ic.clone()
                } else {
                    scale_rgba(&ic.rgba, ic.w, ic.h, ico_sz)
                };
                blit_straight_rgba_alpha(
                    surf,
                    (sz - scaled.w as i32) / 2,
                    (sz - scaled.h as i32) / 2,
                    &scaled,
                    1.0,
                );
            }
        }
        if let Some((win, gc)) = self.win {
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(x)
                    .y(y)
                    .width(sz as u32)
                    .height(sz as u32)
                    .stack_mode(StackMode::ABOVE),
            );
            if (shape_r > 0 || self.shaped_radius > 0) && shape_r != self.shaped_radius {
                apply_popup_shape(conn, win, sz, sz, shape_r);
                self.shaped_radius = shape_r;
            }
            let _ = conn.map_window(win);
            if let Some(ref surf) = self.surf {
                let _ = surf.present(conn, win, gc, depth);
            }
            let _ = conn.flush();
        }
    }

    pub fn move_to(&self, conn: &RustConnection, screen_num: usize, rx: i32, ry: i32, scale: f32) {
        let Some((win, _)) = self.win else { return };
        let off = (12.0 * scale).round().max(10.0) as i32;
        let scr = &conn.setup().roots[screen_num];
        let x = (rx + off).clamp(0, (scr.width_in_pixels as i32 - self.size).max(0));
        let y = (ry + off).clamp(0, (scr.height_in_pixels as i32 - self.size).max(0));
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .stack_mode(StackMode::ABOVE),
        );
        let _ = conn.flush();
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
        }
        self.shaped_radius = 0;
    }
}

// ---------------------------------------------------------------------------
// 4. ClockFlyoutPopup (Zero-Flicker Solar Clock Details OR System Clock & Calendar)
// ---------------------------------------------------------------------------

pub enum ClockFlyoutHit {
    PrevMonth,
    NextMonth,
    GoToday,
    SelectDay(i32, i32, i32),
    OpenClockApp,
    OpenCalendars,
    OpenDateSettings,
    None,
}

pub struct ClockFlyoutPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub rect: [i32; 4],
    pub solar_mode: bool,
    pub view_year: i32,
    pub view_month: i32, // 1..=12
    pub selected_ymd: (i32, i32, i32),
    anchor_root: [i32; 4],
    anchor_edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    last_second: u64,
    date_link_rect: [i32; 4],
    prev_rect: [i32; 4],
    next_rect: [i32; 4],
    day_rects: [([i32; 4], (i32, i32, i32)); 42],
    connect_link_rect: [i32; 4],
    open_clock_rect: [i32; 4],
    calendars_rect: [i32; 4],
    settings_rect: [i32; 4],
    hover_btn: u8, // 0=none, 1=prev, 2=next, 3=open_clock, 4=calendars, 5=settings, 6=date_link, 7=connect_link
    hover_day: Option<usize>,
    shaped_radius: i32,
}

impl ClockFlyoutPopup {
    pub fn new() -> Self {
        let (y, m, d) = today_ymd();
        Self {
            win: None,
            surf: None,
            rect: [0; 4],
            solar_mode: false,
            view_year: y,
            view_month: m,
            selected_ymd: (y, m, d),
            anchor_root: [0; 4],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 1080,
            last_second: 0,
            date_link_rect: [0; 4],
            prev_rect: [0; 4],
            next_rect: [0; 4],
            day_rects: [([0; 4], (0, 0, 0)); 42],
            connect_link_rect: [0; 4],
            open_clock_rect: [0; 4],
            calendars_rect: [0; 4],
            settings_rect: [0; 4],
            hover_btn: 0,
            hover_day: None,
            shaped_radius: 0,
        }
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    pub fn step_month(&mut self, delta: i32) {
        let total = self.view_year * 12 + (self.view_month - 1) + delta;
        self.view_year = total.div_euclid(12);
        self.view_month = total.rem_euclid(12) + 1;
    }

    pub fn select_day(&mut self, y: i32, m: i32, d: i32) {
        self.selected_ymd = (y, m, d);
        self.view_year = y;
        self.view_month = m;
    }

    pub fn go_today(&mut self) {
        let (ty, tm, td) = today_ymd();
        self.selected_ymd = (ty, tm, td);
        self.view_year = ty;
        self.view_month = tm;
    }

    pub fn clear_hover(&mut self) -> bool {
        if self.hover_btn != 0 || self.hover_day.is_some() {
            self.hover_btn = 0;
            self.hover_day = None;
            return true;
        }
        false
    }

    pub fn tick_needs_repaint(&self) -> bool {
        let now_sec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        now_sec != self.last_second
    }

    fn compute_size(
        &self,
        calendar: Option<&mut CalendarStore>,
        scale: f32,
        ui_style: UiStyle,
    ) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        if self.solar_mode {
            return if ui_style.is_modern() {
                (p(328.0), p(326.0))
            } else {
                (p(320.0), p(318.0))
            };
        }
        let ev_count = calendar
            .map(|c| c.occurrences_on(self.selected_ymd).len())
            .unwrap_or(0);
        let shown = ev_count.min(4);
        if ui_style.is_modern() {
            let agenda_body_h = if shown == 0 {
                52.0
            } else {
                (shown as f32) * 46.0 + if ev_count > 4 { 20.0 } else { 0.0 }
            };
            let total_h = 318.0 + 24.0 + agenda_body_h + 10.0 + 44.0;
            return (p(328.0), p(total_h));
        }
        let agenda_body_h = if shown == 0 {
            46.0
        } else {
            ((shown as f32) * 38.0 + if ev_count > 4 { 18.0 } else { 0.0 }).max(46.0)
        };
        let total_h = 318.0 + 24.0 + agenda_body_h + 8.0 + 36.0;
        (p(328.0), p(total_h))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        solar_state: Option<&SolarState>,
        mut calendar: Option<&mut CalendarStore>,
        week_start: i32,
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let p = |l: f32| (l * scale).round() as i32;
        let was_mapped = self.visible();
        let old_rect = self.rect;
        self.solar_mode = solar_state.is_some();
        if !was_mapped {
            let (ty, tm, td) = today_ymd();
            self.view_year = ty;
            self.view_month = tm;
            self.selected_ymd = (ty, tm, td);
            self.hover_btn = 0;
            self.hover_day = None;
        }
        let scr = &conn.setup().roots[screen_num];
        self.anchor_root = anchor_root;
        self.anchor_edge = edge;
        self.scr_w = scr.width_in_pixels as i32;
        self.scr_h = scr.height_in_pixels as i32;

        let (w, h) = self.compute_size(calendar.as_deref_mut(), scale, ui_style);
        let (x, y) = anchor_popup_pos_styled(
            anchor_root,
            w,
            h,
            edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        self.rect = [x, y, w, h];

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::LEAVE_WINDOW
                    | flyout_key_events(),
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        let shape_r = self.render_pixels(
            conn,
            engine,
            solar_state,
            calendar,
            week_start,
            scale,
            mode,
            flyout_bg,
            accent,
            ui_style,
        );

        if let Some((win, gc)) = self.win {
            if !was_mapped || old_rect != self.rect {
                let _ = conn.configure_window(
                    win,
                    &ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(w as u32)
                        .height(h as u32)
                        .stack_mode(StackMode::ABOVE),
                );
            }
            if (shape_r > 0 || self.shaped_radius > 0)
                && (!was_mapped || old_rect[2] != w || old_rect[3] != h || shape_r != self.shaped_radius)
            {
                apply_popup_shape(conn, win, w, h, shape_r);
                self.shaped_radius = shape_r;
            }
            if !was_mapped {
                let _ = conn.map_window(win);
            }
            if let Some(ref surf) = self.surf {
                let _ = surf.present(conn, win, gc, depth);
            }
            let _ = conn.flush();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pixels(
        &mut self,
        conn: &RustConnection,
        engine: &mut Option<TextEngine>,
        solar_state: Option<&SolarState>,
        mut calendar: Option<&mut CalendarStore>,
        week_start: i32,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) -> i32 {
        let Some(ref mut surf) = self.surf else { return 0 };
        self.last_second = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let w = self.rect[2];
        let h = self.rect[3];
        surf.ensure_size(conn, w.max(1) as u32, h.max(1) as u32);
        let p = |l: f32| (l * scale).round() as i32;
        let bdr = p(1.0).max(1);
        let modern = ui_style.is_modern();

        if let Some(st) = solar_state {
            // Dark-atmospheric Solar flyout (matches solar.py lines 78-89!)
            let bg = (0x11, 0x18, 0x27);
            let edge_c = (0x28, 0x36, 0x4e);
            let card_bg = (0x18, 0x22, 0x35);
            let card_edge = (0x26, 0x34, 0x4a);
            let text_hi = (0xf8, 0xfa, 0xfc);
            let text_dim = (0x94, 0xa3, 0xb8);
            let title_c = (0x88, 0x99, 0xb4);
            let amber = (0xf2, 0xb2, 0x5c);
            let blue = (0x8c, 0xbc, 0xf2);

            let shape_r = if modern {
                let tok = modern_tokens_for(ThemeMode::Dark, accent);
                draw_modern_flyout_frame(surf, w, h, scale, &tok, Some(bg), Some(edge_c), bdr)
            } else {
                surf.clear(bg);
                surf.stroke_rect(0, 0, w, h, bdr, edge_c);
                0
            };

            let pad = p(14.0);
            // Top sky arc preview canvas
            let sky_h = p(76.0);
            let sky_w = w - pad * 2;
            if modern {
                let r_sky = ModernTokens::radius_px(12, sky_w, sky_h, scale);
                fill_rounded_rect(surf, pad, pad, sky_w, sky_h, r_sky, (0x16, 0x22, 0x3a));
                stroke_rounded_rect(surf, pad, pad, sky_w, sky_h, r_sky, bdr, card_edge);
            } else {
                draw_rounded_tile(surf, pad, pad, sky_w, sky_h, p(6.0) as f32, (0x16, 0x22, 0x3a), Some(card_edge));
            }
            draw_compact_solar_sky(surf, pad + p(12.0), pad + p(8.0), sky_w - p(24.0), sky_h - p(16.0), st, false);

            // Time + elevation row
            let mut y = pad + sky_h + p(10.0);
            let now_hm = format_hhmm(Some(st.now));
            draw_text_centered_v(surf, engine, pad, y, p(26.0), w / 2, &now_hm, 20.0, scale, FontRole::UiBold, text_hi);
            let elev_s = format!("Sun {:+.1}°", st.elevation);
            draw_text_centered_v(surf, engine, w / 2, y, p(26.0), w - pad, &elev_s, 11.5, scale, FontRole::UiRegular, text_dim);
            y += p(30.0);

            // Progress header + bar
            let prog_lbl = format!(
                "{} · {}%",
                if st.day { "Daylight" } else { "Night" },
                (st.phase * 100.0).round() as i32
            );
            let rem_lbl = format!(
                "{} to {}",
                st.until_nice(st.next_event_epoch()),
                if st.rise_next { "sunrise" } else { "sunset" }
            );
            draw_text_centered_v(surf, engine, pad, y, p(16.0), w / 2 + p(12.0), &prog_lbl, 11.0, scale, FontRole::UiRegular, text_dim);
            draw_text_centered_v(surf, engine, w / 2 + p(10.0), y, p(16.0), w - pad, &rem_lbl, 11.0, scale, FontRole::UiRegular, if st.day { amber } else { blue });
            y += p(20.0);
            let bar_h = p(6.0).max(4);
            let fill_w = ((sky_w as f64) * st.phase.clamp(0.0, 1.0)).round() as i32;
            if modern {
                fill_rounded_rect(surf, pad, y, sky_w, bar_h, bar_h / 2, (0x24, 0x31, 0x48));
                fill_rounded_rect(
                    surf,
                    pad,
                    y,
                    fill_w.max(bar_h).min(sky_w),
                    bar_h,
                    bar_h / 2,
                    if st.day { amber } else { blue },
                );
            } else {
                surf.fill_rect(pad, y, sky_w, bar_h, (0x24, 0x31, 0x48));
                surf.fill_rect(pad, y, fill_w.max(2), bar_h, if st.day { amber } else { blue });
            }
            y += bar_h + p(12.0);

            // 2x2 stat cards
            let gap = p(8.0);
            let cw = (sky_w - gap) / 2;
            let ch = p(56.0);
            let cards = [
                ("SUNRISE", format_hhmm(st.next_rise), format!("in {}", st.until_nice(st.next_rise)), blue),
                ("SUNSET", format_hhmm(st.next_set), format!("in {}", st.until_nice(st.next_set)), amber),
                ("DAYLIGHT", format_span(st.daylight_sec), format!("Noon {}", format_hhmm(Some(st.solar_noon))), text_dim),
                ("MOON", st.moon_name().to_string(), format!("{}% lit", st.moon_lit), blue),
            ];
            for (idx, (hdr, val, sub, sub_col)) in cards.iter().enumerate() {
                let col = (idx % 2) as i32;
                let row = (idx / 2) as i32;
                let cx = pad + col * (cw + gap);
                let cy = y + row * (ch + gap);
                if modern {
                    let rc = ModernTokens::radius_px(12, cw, ch, scale);
                    fill_rounded_rect(surf, cx, cy, cw, ch, rc, card_bg);
                    stroke_rounded_rect(surf, cx, cy, cw, ch, rc, bdr, card_edge);
                } else {
                    draw_rounded_tile(surf, cx, cy, cw, ch, p(4.0) as f32, card_bg, Some(card_edge));
                }
                draw_text_centered_v(surf, engine, cx + p(8.0), cy + p(4.0), p(14.0), cx + cw - p(6.0), hdr, 9.5, scale, FontRole::UiBold, title_c);
                draw_text_centered_v(surf, engine, cx + p(8.0), cy + p(19.0), p(18.0), cx + cw - p(6.0), val, 12.5, scale, FontRole::UiBold, text_hi);
                draw_text_centered_v(surf, engine, cx + p(8.0), cy + p(37.0), p(15.0), cx + cw - p(6.0), sub, 10.5, scale, FontRole::UiRegular, *sub_col);
            }
            self.date_link_rect = [0; 4];
            self.prev_rect = [0; 4];
            self.next_rect = [0; 4];
            self.day_rects = [([0; 4], (0, 0, 0)); 42];
            self.connect_link_rect = [0; 4];
            self.open_clock_rect = [0; 4];
            self.calendars_rect = [0; 4];
            self.settings_rect = [0; 4];
            return shape_r;
        }

        // Standard System Clock + Monthly Calendar + Agenda Flyout
        let tok_opt = if modern {
            Some(modern_tokens_for(mode, accent))
        } else {
            None
        };
        let pal = popup_colors(mode, flyout_bg, accent);
        let (shape_r, col_text, col_dim, col_accent, col_accent_ink, col_border, col_hover, col_active) =
            if let Some(tok) = tok_opt {
                let r = draw_modern_flyout_frame(surf, w, h, scale, &tok, flyout_bg, None, bdr);
                (
                    r,
                    tok.text,
                    tok.muted,
                    tok.accent,
                    tok.accent_ink,
                    tok.border,
                    tok.hover,
                    tok.accent_soft,
                )
            } else {
                surf.clear(pal.bg);
                surf.stroke_rect(0, 0, w, h, bdr, pal.border);
                (
                    0,
                    pal.text,
                    pal.dim,
                    pal.accent,
                    theme::contrast_ink(pal.accent),
                    pal.border,
                    pal.hover,
                    pal.active,
                )
            };

        let pad = p(14.0);
        let (now_y, now_m, now_d) = today_ymd();
        let (time_s, full_date) = today_time_and_full_date();

        // Big live clock header (clicking date link jumps back to today)
        draw_text_centered_v(surf, engine, pad, p(8.0), p(30.0), w - pad, &time_s, 24.0, scale, FontRole::UiRegular, col_text);
        let dl_r = [pad, p(38.0), w - pad * 2, p(20.0)];
        self.date_link_rect = dl_r;
        if self.hover_btn == 6 {
            if let Some(tok) = tok_opt {
                let hr = ModernTokens::radius_px(tok.r_tile, dl_r[2], dl_r[3], scale);
                fill_rounded_rect(surf, dl_r[0] - p(4.0), dl_r[1], dl_r[2] + p(8.0), dl_r[3], hr, col_hover);
            } else {
                surf.fill_rect(dl_r[0], dl_r[1], dl_r[2], dl_r[3], col_hover);
            }
        }
        draw_text_centered_v(surf, engine, dl_r[0], dl_r[1], dl_r[3], dl_r[0] + dl_r[2], &full_date, 11.5, scale, FontRole::UiRegular, col_accent);
        if modern {
            surf.fill_rect(pad, p(63.0), w - pad * 2, bdr, col_border);
        } else {
            surf.fill_rect(bdr, p(63.0), w - bdr * 2, bdr, col_border);
        }

        // Month header + < > arrows
        let hdr_y = p(69.0);
        let hdr_h = p(26.0);
        let month_label = format!("{} {}", month_name(self.view_month), self.view_year);
        draw_text_centered_v(surf, engine, pad, hdr_y, hdr_h, w - p(76.0), &month_label, 12.5, scale, FontRole::UiBold, col_text);

        let btn_sz = p(24.0);
        let next_r = [w - pad - btn_sz, hdr_y + (hdr_h - btn_sz) / 2, btn_sz, btn_sz];
        let prev_r = [next_r[0] - btn_sz - p(4.0), next_r[1], btn_sz, btn_sz];
        self.prev_rect = prev_r;
        self.next_rect = next_r;
        if let Some(tok) = tok_opt {
            for (code, br) in [(1u8, prev_r), (2u8, next_r)] {
                let nr = ModernTokens::radius_px(tok.r_pill, br[2], br[3], scale);
                let fill = if self.hover_btn == code { tok.hover } else { tok.card2 };
                fill_rounded_rect(surf, br[0], br[1], br[2], br[3], nr, fill);
                stroke_rounded_rect(surf, br[0], br[1], br[2], br[3], nr, bdr, tok.border);
            }
        } else {
            if self.hover_btn == 1 {
                surf.fill_rect(prev_r[0], prev_r[1], prev_r[2], prev_r[3], col_hover);
            }
            if self.hover_btn == 2 {
                surf.fill_rect(next_r[0], next_r[1], next_r[2], next_r[3], col_hover);
            }
        }
        draw_text_centered_hv(surf, engine, prev_r[0], prev_r[1], prev_r[2], prev_r[3], "▲", 10.0, scale, FontRole::UiRegular, col_text);
        draw_text_centered_hv(surf, engine, next_r[0], next_r[1], next_r[2], next_r[3], "▼", 10.0, scale, FontRole::UiRegular, col_text);

        // Weekday headers
        let ws = week_start.rem_euclid(7) as usize;
        let wd_names = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];
        let grid_w = w - pad * 2;
        let cell_w = grid_w / 7;
        let grid_x0 = (w - cell_w * 7) / 2;
        let cell_h = p(32.0);
        let wd_y = p(97.0);
        for c in 0..7 {
            let lbl = wd_names[(ws + c) % 7];
            draw_text_centered_hv(
                surf,
                engine,
                grid_x0 + c as i32 * cell_w,
                wd_y,
                cell_w,
                p(18.0),
                lbl,
                10.5,
                scale,
                FontRole::UiRegular,
                col_dim,
            );
        }

        // Compute 6x7 day grid dates + pre-fetch cached event dots & selected-day agenda
        let first_wd_mon0 = weekday_mon0(self.view_year, self.view_month, 1) as i32;
        let lead = (first_wd_mon0 - ws as i32).rem_euclid(7);
        let first_ymd = add_days_ymd((self.view_year, self.view_month, 1), -(lead as i64));
        let last_ymd = add_days_ymd(first_ymd, 41);

        let mut cell_dots: Vec<Vec<Rgb>> = vec![Vec::new(); 42];
        let mut selected_events: Vec<CalOccurrence> = Vec::new();
        let mut has_feeds = false;
        let mut cal_status = String::new();

        if let Some(cal) = calendar.as_deref_mut() {
            has_feeds = cal.feed_count() > 0;
            cal_status = cal.status_text();
            {
                let occs_map = cal.occurrences_between(first_ymd, last_ymd);
                for slot in 0..42usize {
                    let ymd = add_days_ymd(first_ymd, slot as i64);
                    if let Some(list) = occs_map.get(&ymd) {
                        let mut dots = Vec::with_capacity(3);
                        for o in list {
                            if dots.len() >= 3 {
                                break;
                            }
                            if !dots.contains(&o.color) {
                                dots.push(o.color);
                            }
                        }
                        for o in list {
                            if dots.len() >= 3 {
                                break;
                            }
                            if dots.len() < list.len().min(3) {
                                dots.push(o.color);
                            }
                        }
                        cell_dots[slot] = dots;
                    }
                }
                if self.selected_ymd >= first_ymd && self.selected_ymd <= last_ymd {
                    if let Some(list) = occs_map.get(&self.selected_ymd) {
                        selected_events = list.clone();
                    }
                }
            }
            if self.selected_ymd < first_ymd || self.selected_ymd > last_ymd {
                selected_events = cal.occurrences_on(self.selected_ymd);
            }
        }

        // 6x7 clickable day grid with accent today badge, crisp selected ring, and colored dots
        let grid_y = p(117.0);
        let sel_bdr = p(2.0).max(2);
        let dot_r = p(2.0).max(2);
        for slot in 0..42i32 {
            let r = slot / 7;
            let c = slot % 7;
            let cx = grid_x0 + c * cell_w;
            let cy = grid_y + r * cell_h;
            let ymd = add_days_ymd(first_ymd, slot as i64);
            self.day_rects[slot as usize] = ([cx, cy, cell_w, cell_h], ymd);

            let in_month = ymd.0 == self.view_year && ymd.1 == self.view_month;
            let is_today = ymd == (now_y, now_m, now_d);
            let is_selected = ymd == self.selected_ymd;
            let is_hovered = self.hover_day == Some(slot as usize);

            if let Some(tok) = tok_opt {
                let ix = cx + p(3.0);
                let iy = cy + p(1.0);
                let iw = (cell_w - p(6.0)).max(12);
                let ih = (cell_h - p(2.0)).max(12);
                let pill_r = ModernTokens::radius_px(tok.r_pill, iw, ih, scale);
                if is_today {
                    fill_rounded_rect(surf, ix, iy, iw, ih, pill_r, col_accent);
                    if is_selected {
                        stroke_rounded_rect(
                            surf,
                            ix + bdr,
                            iy + bdr,
                            (iw - bdr * 2).max(4),
                            (ih - bdr * 2).max(4),
                            (pill_r - bdr).max(1),
                            bdr,
                            col_accent_ink,
                        );
                    }
                } else if is_selected {
                    fill_rounded_rect(
                        surf,
                        ix,
                        iy,
                        iw,
                        ih,
                        pill_r,
                        if is_hovered { col_hover } else { col_active },
                    );
                    stroke_rounded_rect(surf, ix, iy, iw, ih, pill_r, sel_bdr, col_accent);
                } else if is_hovered {
                    fill_rounded_rect(surf, ix, iy, iw, ih, pill_r, col_hover);
                    stroke_rounded_rect(surf, ix, iy, iw, ih, pill_r, bdr, col_border);
                }
            } else {
                let ix = cx + p(2.0);
                let iy = cy + p(1.0);
                let iw = cell_w - p(4.0);
                let ih = cell_h - p(2.0);
                if is_today {
                    surf.fill_rect(ix, iy, iw, ih, col_accent);
                    if is_selected {
                        surf.stroke_rect(ix, iy, iw, ih, bdr, col_accent_ink);
                    }
                } else if is_selected {
                    surf.fill_rect(ix, iy, iw, ih, if is_hovered { col_hover } else { col_active });
                    surf.stroke_rect(ix, iy, iw, ih, sel_bdr, col_accent);
                } else if is_hovered {
                    surf.fill_rect(ix, iy, iw, ih, col_hover);
                }
            }

            let col = if is_today {
                col_accent_ink
            } else if in_month {
                col_text
            } else {
                col_dim
            };
            let role = if is_today || is_selected {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let s = ymd.2.to_string();
            draw_text_centered_hv(surf, engine, cx, cy + p(2.0), cell_w, p(19.0), &s, 11.0, scale, role, col);

            // Colored event dots underneath the day number (up to 3)
            let dots = &cell_dots[slot as usize];
            if !dots.is_empty() {
                let step = dot_r * 2 + p(3.0);
                let total_w = (dots.len() as i32 - 1) * step;
                let start_x = cx + cell_w / 2 - total_w / 2;
                let dot_y = cy + cell_h - p(6.0);
                for (di, &dcol) in dots.iter().enumerate() {
                    let eff_col = if is_today && rgb_dist(dcol, col_accent) < 110 {
                        col_accent_ink
                    } else {
                        dcol
                    };
                    draw_event_dot(surf, start_x + (di as i32) * step, dot_y, dot_r, eff_col);
                }
            }
        }

        // Divider above Agenda section
        let ag_div_y = p(314.0);
        if modern {
            surf.fill_rect(pad, ag_div_y, w - pad * 2, bdr, col_border);
        } else {
            surf.fill_rect(bdr, ag_div_y, w - bdr * 2, bdr, col_border);
        }

        // Selected day heading + status
        let ag_y = p(320.0);
        let day_heading = format_selected_day_heading(self.selected_ymd, now_y);
        let status_max = if cal_status.is_empty() {
            w - pad
        } else {
            w - pad - p(96.0)
        };
        draw_text_centered_v(
            surf,
            engine,
            pad,
            ag_y,
            p(22.0),
            status_max,
            &day_heading,
            12.0,
            scale,
            FontRole::UiBold,
            col_text,
        );
        if !cal_status.is_empty() {
            draw_text_centered_v(
                surf,
                engine,
                w - pad - p(92.0),
                ag_y,
                p(22.0),
                w - pad,
                &cal_status,
                9.5,
                scale,
                FontRole::UiRegular,
                col_dim,
            );
        }

        // Agenda event rows (up to 4) or empty state + connect hint
        let ev_y = ag_y + p(24.0);
        self.connect_link_rect = [0; 4];
        if selected_events.is_empty() {
            if let Some(tok) = tok_opt {
                let empty_h = p(48.0);
                draw_modern_section_card(surf, pad, ev_y, w - pad * 2, empty_h, scale, &tok);
                let in_x = pad + p(10.0);
                draw_text_centered_v(
                    surf,
                    engine,
                    in_x,
                    ev_y + p(4.0),
                    p(18.0),
                    w - pad - p(10.0),
                    "No events",
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    col_dim,
                );
                if !has_feeds {
                    let link_r = [pad + p(6.0), ev_y + p(23.0), w - pad * 2 - p(12.0), p(20.0)];
                    self.connect_link_rect = link_r;
                    if self.hover_btn == 7 {
                        let lr = ModernTokens::radius_px(tok.r_pill, link_r[2], link_r[3], scale);
                        fill_rounded_rect(surf, link_r[0], link_r[1], link_r[2], link_r[3], lr, col_hover);
                    }
                    draw_text_centered_v(
                        surf,
                        engine,
                        in_x,
                        link_r[1],
                        link_r[3],
                        link_r[0] + link_r[2] - p(4.0),
                        "Connect an online calendar (iCal)",
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        col_accent,
                    );
                }
            } else {
                draw_text_centered_v(
                    surf,
                    engine,
                    pad,
                    ev_y,
                    p(18.0),
                    w - pad,
                    "No events",
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    col_dim,
                );
                if !has_feeds {
                    let link_r = [pad, ev_y + p(20.0), w - pad * 2, p(20.0)];
                    self.connect_link_rect = link_r;
                    if self.hover_btn == 7 {
                        surf.fill_rect(link_r[0], link_r[1], link_r[2], link_r[3], col_hover);
                    }
                    draw_text_centered_v(
                        surf,
                        engine,
                        link_r[0],
                        link_r[1],
                        link_r[3],
                        link_r[0] + link_r[2],
                        "Connect an online calendar (iCal)",
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        col_accent,
                    );
                }
            }
        } else if let Some(tok) = tok_opt {
            // Modern: sleek 12 lpx rounded Agenda event cards (tok.card2 + tok.border)
            let row_h = p(40.0);
            let row_gap = p(6.0);
            let card_w = w - pad * 2;
            let bar_w = p(4.0).max(3);
            let text_x = pad + p(10.0) + bar_w + p(8.0);
            for (i, occ) in selected_events.iter().take(4).enumerate() {
                let ry = ev_y + (i as i32) * (row_h + row_gap);
                draw_modern_section_card(surf, pad, ry, card_w, row_h, scale, &tok);
                let bh = (row_h - p(14.0)).max(8);
                fill_rounded_rect(surf, pad + p(9.0), ry + p(7.0), bar_w, bh, bar_w / 2, occ.color);
                let title_line = occ.title.lines().next().unwrap_or(&occ.title);
                draw_text_centered_v(
                    surf,
                    engine,
                    text_x,
                    ry + p(3.0),
                    p(18.0),
                    pad + card_w - p(8.0),
                    title_line,
                    11.0,
                    scale,
                    FontRole::UiBold,
                    col_text,
                );
                let when_s = format_occurrence_when(occ, self.selected_ymd);
                let loc_line = occ.location.lines().next().unwrap_or("").trim();
                let sub = if loc_line.is_empty() {
                    when_s
                } else {
                    format!("{when_s}  ·  {loc_line}")
                };
                draw_text_centered_v(
                    surf,
                    engine,
                    text_x,
                    ry + p(20.0),
                    p(16.0),
                    pad + card_w - p(8.0),
                    &sub,
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    col_dim,
                );
            }
            if selected_events.len() > 4 {
                let more_y = ev_y + 4 * (row_h + row_gap);
                let more_s = format!("+ {} more", selected_events.len() - 4);
                draw_text_centered_v(
                    surf,
                    engine,
                    pad + p(4.0),
                    more_y,
                    p(16.0),
                    w - pad,
                    &more_s,
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    col_dim,
                );
            }
        } else {
            let row_h = p(34.0);
            let row_gap = p(4.0);
            let bar_w = p(3.0).max(3);
            let text_x = pad + bar_w + p(8.0);
            for (i, occ) in selected_events.iter().take(4).enumerate() {
                let ry = ev_y + (i as i32) * (row_h + row_gap);
                surf.fill_rect(pad, ry + p(2.0), bar_w, row_h - p(4.0), occ.color);
                let title_line = occ.title.lines().next().unwrap_or(&occ.title);
                draw_text_centered_v(
                    surf,
                    engine,
                    text_x,
                    ry,
                    p(18.0),
                    w - pad,
                    title_line,
                    11.0,
                    scale,
                    FontRole::UiBold,
                    col_text,
                );
                let when_s = format_occurrence_when(occ, self.selected_ymd);
                let loc_line = occ.location.lines().next().unwrap_or("").trim();
                let sub = if loc_line.is_empty() {
                    when_s
                } else {
                    format!("{when_s}  ·  {loc_line}")
                };
                draw_text_centered_v(
                    surf,
                    engine,
                    text_x,
                    ry + p(17.0),
                    p(16.0),
                    w - pad,
                    &sub,
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    col_dim,
                );
            }
            if selected_events.len() > 4 {
                let more_y = ev_y + 4 * (row_h + row_gap);
                let more_s = format!("+ {} more", selected_events.len() - 4);
                draw_text_centered_v(
                    surf,
                    engine,
                    pad,
                    more_y,
                    p(16.0),
                    w - pad,
                    &more_s,
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    col_dim,
                );
            }
        }

        // Footer buttons: Open Clock · Calendars... · Date & time
        if let Some(tok) = tok_opt {
            let foot_y = h - p(44.0);
            surf.fill_rect(pad, foot_y, w - pad * 2, bdr, col_border);
            let pill_y = foot_y + p(8.0);
            let pill_h = p(28.0);
            let open_r = [pad, pill_y, p(92.0), pill_h];
            let cal_r = [pad + p(98.0), pill_y, p(100.0), pill_h];
            let set_r = [w - pad - p(96.0), pill_y, p(96.0), pill_h];
            self.open_clock_rect = open_r;
            self.calendars_rect = cal_r;
            self.settings_rect = set_r;
            for (code, br, label) in [
                (3u8, open_r, "Open Clock"),
                (4u8, cal_r, "Calendars..."),
                (5u8, set_r, "Date & time"),
            ] {
                let pr = ModernTokens::radius_px(tok.r_pill, br[2], br[3], scale);
                let hot = self.hover_btn == code;
                let fill = if hot { tok.hover } else { tok.card2 };
                let rim = if hot { tok.accent } else { tok.border };
                fill_rounded_rect(surf, br[0], br[1], br[2], br[3], pr, fill);
                stroke_rounded_rect(surf, br[0], br[1], br[2], br[3], pr, bdr, rim);
                draw_text_centered_hv(
                    surf,
                    engine,
                    br[0],
                    br[1],
                    br[2],
                    br[3],
                    label,
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    col_accent,
                );
            }
        } else {
            let foot_y = h - p(36.0);
            surf.fill_rect(bdr, foot_y, w - bdr * 2, bdr, col_border);
            let open_r = [pad, foot_y + p(4.0), p(92.0), p(28.0)];
            let cal_r = [pad + p(96.0), foot_y + p(4.0), p(104.0), p(28.0)];
            let set_r = [w - pad - p(96.0), foot_y + p(4.0), p(96.0), p(28.0)];
            self.open_clock_rect = open_r;
            self.calendars_rect = cal_r;
            self.settings_rect = set_r;
            if self.hover_btn == 3 {
                surf.fill_rect(open_r[0], open_r[1], open_r[2], open_r[3], col_hover);
            }
            if self.hover_btn == 4 {
                surf.fill_rect(cal_r[0], cal_r[1], cal_r[2], cal_r[3], col_hover);
            }
            if self.hover_btn == 5 {
                surf.fill_rect(set_r[0], set_r[1], set_r[2], set_r[3], col_hover);
            }
            draw_text_centered_hv(surf, engine, open_r[0], open_r[1], open_r[2], open_r[3], "Open Clock", 11.0, scale, FontRole::UiRegular, col_accent);
            draw_text_centered_hv(surf, engine, cal_r[0], cal_r[1], cal_r[2], cal_r[3], "Calendars...", 11.0, scale, FontRole::UiRegular, col_accent);
            draw_text_centered_hv(surf, engine, set_r[0], set_r[1], set_r[2], set_r[3], "Date & time", 11.0, scale, FontRole::UiRegular, col_accent);
        }
        shape_r
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        solar_state: Option<&SolarState>,
        mut calendar: Option<&mut CalendarStore>,
        week_start: i32,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let Some((win, gc)) = self.win else { return };
        self.solar_mode = solar_state.is_some();
        let old_rect = self.rect;
        let (w, h) = self.compute_size(calendar.as_deref_mut(), scale, ui_style);
        let p = |l: f32| (l * scale).round() as i32;
        let (x, y) = anchor_popup_pos_styled(
            self.anchor_root,
            w,
            h,
            self.anchor_edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        self.rect = [x, y, w, h];
        let shape_r = self.render_pixels(
            conn,
            engine,
            solar_state,
            calendar,
            week_start,
            scale,
            mode,
            flyout_bg,
            accent,
            ui_style,
        );
        if self.rect != old_rect {
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(self.rect[0])
                    .y(self.rect[1])
                    .width(self.rect[2] as u32)
                    .height(self.rect[3] as u32)
                    .stack_mode(StackMode::ABOVE),
            );
        }
        if (shape_r > 0 || self.shaped_radius > 0)
            && (old_rect[2] != self.rect[2] || old_rect[3] != self.rect[3] || shape_r != self.shaped_radius)
        {
            apply_popup_shape(conn, win, self.rect[2], self.rect[3], shape_r);
            self.shaped_radius = shape_r;
        }
        if let Some(ref surf) = self.surf {
            let _ = surf.present(conn, win, gc, depth);
        }
        let _ = conn.flush();
    }

    pub fn handle_motion(&mut self, mx: i32, my: i32) -> bool {
        let hit = |r: [i32; 4]| r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        let nb = if hit(self.prev_rect) {
            1
        } else if hit(self.next_rect) {
            2
        } else if hit(self.open_clock_rect) {
            3
        } else if hit(self.calendars_rect) {
            4
        } else if hit(self.settings_rect) {
            5
        } else if hit(self.date_link_rect) {
            6
        } else if hit(self.connect_link_rect) {
            7
        } else {
            0
        };
        let nd = if nb == 0 && !self.solar_mode {
            self.day_rects.iter().position(|(r, _)| hit(*r))
        } else {
            None
        };
        if nb != self.hover_btn || nd != self.hover_day {
            self.hover_btn = nb;
            self.hover_day = nd;
            return true;
        }
        false
    }

    pub fn handle_click(&self, mx: i32, my: i32) -> ClockFlyoutHit {
        let hit = |r: [i32; 4]| r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        if hit(self.prev_rect) {
            ClockFlyoutHit::PrevMonth
        } else if hit(self.next_rect) {
            ClockFlyoutHit::NextMonth
        } else if hit(self.date_link_rect) {
            ClockFlyoutHit::GoToday
        } else if hit(self.open_clock_rect) {
            ClockFlyoutHit::OpenClockApp
        } else if hit(self.calendars_rect) || hit(self.connect_link_rect) {
            ClockFlyoutHit::OpenCalendars
        } else if hit(self.settings_rect) {
            ClockFlyoutHit::OpenDateSettings
        } else if !self.solar_mode {
            for (r, ymd) in &self.day_rects {
                if hit(*r) {
                    return ClockFlyoutHit::SelectDay(ymd.0, ymd.1, ymd.2);
                }
            }
            ClockFlyoutHit::None
        } else {
            ClockFlyoutHit::None
        }
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.rect = [0; 4];
        self.hover_btn = 0;
        self.hover_day = None;
        self.shaped_radius = 0;
    }
}

fn rgb_dist(a: Rgb, b: Rgb) -> i32 {
    (i32::from(a.0) - i32::from(b.0)).abs()
        + (i32::from(a.1) - i32::from(b.1)).abs()
        + (i32::from(a.2) - i32::from(b.2)).abs()
}

fn draw_event_dot(surf: &mut ShmSurface, cx: i32, cy: i32, radius: i32, rgb: Rgb) {
    let r = radius.max(2);
    let r2 = r * r;
    for dy in -r..=r {
        for dx in -r..=r {
            if dx * dx + dy * dy <= r2 {
                surf.fill_rect(cx + dx, cy + dy, 1, 1, rgb);
            }
        }
    }
}

fn format_selected_day_heading(ymd: (i32, i32, i32), now_year: i32) -> String {
    let wds = [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    let wd = wds[usize::from(weekday_mon0(ymd.0, ymd.1, ymd.2)).min(6)];
    if ymd.0 == now_year {
        format!("{wd}, {} {}", month_name(ymd.1), ymd.2)
    } else {
        format!("{wd}, {} {}, {}", month_name(ymd.1), ymd.2, ymd.0)
    }
}

fn format_occurrence_when(occ: &CalOccurrence, day: (i32, i32, i32)) -> String {
    if occ.all_day {
        return "All day".to_string();
    }
    let a = if occ.start.ymd() == day {
        format!("{:02}:{:02}", occ.start.hour, occ.start.minute)
    } else {
        "…".to_string()
    };
    let b = if occ.end.ymd() == day {
        format!("{:02}:{:02}", occ.end.hour, occ.end.minute)
    } else {
        "…".to_string()
    };
    if occ.end == occ.start {
        a
    } else {
        format!("{a} – {b}")
    }
}

pub fn today_ymd() -> (i32, i32, i32) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    (tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

fn today_time_and_full_date() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    let wds = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    let wd = wds[tm.tm_wday.clamp(0, 6) as usize];
    let time_s = format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
    let date_s = format!(
        "{wd}, {} {}, {}",
        month_name(tm.tm_mon + 1),
        tm.tm_mday,
        tm.tm_year + 1900
    );
    (time_s, date_s)
}

fn month_name(m: i32) -> &'static str {
    match m {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "January",
    }
}

// ---------------------------------------------------------------------------
// 5. VolumeFlyoutPopup (Master + Output Device Switcher + Per-App Sound Bars!)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AudioSinkEntry {
    pub index: i64,
    pub name: String,
    pub desc: String,
    pub is_default: bool,
}

#[derive(Clone)]
pub struct AudioAppStream {
    pub index: i64,
    /// App key of the remembered output routes.
    pub key: String,
    pub name: String,
    pub binary: String,
    pub icon_name: String,
    pub pid: u32,
    pub level: u8,
    pub muted: bool,
    /// Index of the output it plays on now.
    pub sink: Option<i64>,
    /// Remembered output, also while that one is unplugged.
    pub route: Option<String>,
    /// The app's own icon, set by the taskbar after `refresh_mixer`.
    pub icon: Option<IconRgba>,
    row_rect: [i32; 4],
    mute_rect: [i32; 4],
    track_rect: [i32; 4],
    output_rect: [i32; 4],
}

/// App rows the flyout shows at most.
const MAX_APP_ROWS: usize = 6;

fn parse_mixer(
    sinks: &serde_json::Value,
    inputs: &serde_json::Value,
    def_sink: &str,
    routes: &Routes,
) -> (Vec<AudioSinkEntry>, Vec<AudioAppStream>) {
    let text = |v: &serde_json::Value, k: &str| {
        v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
    };
    let sinks = sinks
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let name = text(s, "name");
            let desc = Some(text(s, "description"))
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| name.clone());
            (!name.is_empty()).then(|| AudioSinkEntry {
                index: s.get("index").and_then(|v| v.as_i64()).unwrap_or(-1),
                is_default: name == def_sink,
                name,
                desc,
            })
        })
        .collect();
    let streams = inputs
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_APP_ROWS)
        .filter_map(|si| {
            let key = routing::stream_key(si);
            let level = si
                .get("volume")
                .and_then(|v| v.as_object())
                .into_iter()
                .flat_map(|chans| chans.values())
                .filter_map(|ch| {
                    let pct = ch.get("value_percent")?.as_str()?;
                    pct.trim().trim_end_matches('%').parse::<u32>().ok()
                })
                .max()
                .unwrap_or(100)
                .min(100) as u8;
            let name = ["application.name", "media.name", "node.name"]
                .iter()
                .map(|n| routing::prop(si, n))
                .find(|s| !s.is_empty())
                .unwrap_or("Application")
                .to_string();
            Some(AudioAppStream {
                index: si.get("index")?.as_i64()?,
                name,
                binary: routing::prop(si, "application.process.binary").to_string(),
                icon_name: routing::prop(si, "application.icon_name").to_string(),
                pid: routing::prop(si, "application.process.id").parse().unwrap_or(0),
                level,
                muted: si.get("mute").and_then(|v| v.as_bool()).unwrap_or(false),
                sink: si.get("sink").and_then(|v| v.as_i64()),
                route: routes.get(&key).cloned(),
                key,
                icon: None,
                row_rect: [0; 4],
                mute_rect: [0; 4],
                track_rect: [0; 4],
                output_rect: [0; 4],
            })
        })
        .collect();
    (sinks, streams)
}

fn query_pactl_mixer() -> (Vec<AudioSinkEntry>, Vec<AudioAppStream>) {
    let Some(pactl) = mixer_pactl() else {
        return (Vec::new(), Vec::new());
    };
    let def_sink = routing::run(&pactl, &["get-default-sink"])
        .map(|o| String::from_utf8_lossy(&o).trim().to_string())
        .unwrap_or_default();
    let list = |what: &str| routing::list(&pactl, what).unwrap_or_default();
    parse_mixer(
        &list("sinks"),
        &list("sink-inputs"),
        &def_sink,
        &routing::load(&routing::routes_path()),
    )
}

fn spawn_pactl(args: &[&str]) {
    let Some(pactl) = mixer_pactl() else {
        return;
    };
    let mut cmd = std::process::Command::new(pactl);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
}

fn in_px_rect(r: [i32; 4], mx: i32, my: i32) -> bool {
    r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3]
}

/// Output list of one app, drawn over the flyout.
struct OutputMenu {
    stream: usize,
    scroll: usize,
    rect: [i32; 4],
    /// Visible rows: rectangle + option (0 = default output, n = `sinks[n - 1]`).
    rows: Vec<([i32; 4], usize)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VolumeHover {
    None,
    Mute,
    Mixer,
    Header,
    BtStereoLock,
    StreamMute(usize),
    Output(usize),
    Option(usize),
}

/// Colours the app rows and the output list need from either look.
struct MixerInk {
    modern: bool,
    bg: Rgb,
    border: Rgb,
    hover: Rgb,
    text: Rgb,
    dim: Rgb,
    accent: Rgb,
    danger: Rgb,
}

/// Compact `Output name ▾` selector, right-aligned in `r`.
fn draw_output_selector(
    surf: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    r: [i32; 4],
    label: &str,
    scale: f32,
    ink: &MixerInk,
    hot: bool,
) {
    let p = |l: f32| (l * scale).round() as i32;
    if hot {
        let rad = if ink.modern { r[3] / 2 } else { 0 };
        fill_rounded_rect(surf, r[0], r[1], r[2], r[3], rad, ink.hover);
    }
    let col = if hot { ink.text } else { ink.dim };
    let half = p(3.0).max(3);
    let tip_x = r[0] + r[2] - p(6.0) - half;
    let ty = r[1] + (r[3] - half) / 2;
    for i in 0..half {
        surf.fill_rect(tip_x - half + 1 + i, ty + i, (half - i) * 2 - 1, 1, col);
    }
    let right = tip_x - half - p(4.0);
    let left = r[0] + p(6.0);
    let width = engine.as_mut().map_or(0, |e| {
        let shown = e.elide_right(label, (right - left).max(12), 10.0, scale, FontRole::UiRegular);
        e.measure_width(&shown, 10.0, scale, FontRole::UiRegular)
    });
    draw_text_centered_v(
        surf,
        engine,
        (right - width).max(left),
        r[1],
        r[3],
        right + 1,
        label,
        10.0,
        scale,
        FontRole::UiRegular,
        col,
    );
}

pub enum VolumeFlyoutHit {
    ToggleMute,
    SetLevel(u8),
    SwitchSink,
    ToggleBtStereoLock,
    StreamChanged,
    OpenMixer,
    None,
}

pub struct VolumeFlyoutPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub rect: [i32; 4],
    header_rect: [i32; 4],
    mute_rect: [i32; 4],
    track_rect: [i32; 4],
    dev_bat_rect: [i32; 4],
    bt_lock_rect: [i32; 4],
    mixer_rect: [i32; 4],
    pub sinks: Vec<AudioSinkEntry>,
    pub streams: Vec<AudioAppStream>,
    pub device_batteries: Vec<DeviceBattery>,
    pub bt_stereo_lock: bool,
    pub dragging_slider: bool,
    pub dragging_stream: Option<usize>,
    hover: VolumeHover,
    menu: Option<OutputMenu>,
    sep_y: i32,
    anchor_root: [i32; 4],
    anchor_edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    shaped_radius: i32,
}

impl VolumeFlyoutPopup {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            rect: [0; 4],
            header_rect: [0; 4],
            mute_rect: [0; 4],
            track_rect: [0; 4],
            dev_bat_rect: [0; 4],
            bt_lock_rect: [0; 4],
            mixer_rect: [0; 4],
            sinks: Vec::new(),
            streams: Vec::new(),
            device_batteries: Vec::new(),
            bt_stereo_lock: false,
            dragging_slider: false,
            dragging_stream: None,
            hover: VolumeHover::None,
            menu: None,
            sep_y: 0,
            anchor_root: [0; 4],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 1080,
            shaped_radius: 0,
        }
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    pub fn has_bluetooth_sink(&self) -> bool {
        self.sinks
            .iter()
            .any(|s| bt_stereo::is_bluetooth_sink_name(&s.name, &s.desc))
    }

    pub fn set_device_batteries(&mut self, devs: Vec<DeviceBattery>) {
        self.device_batteries = devs;
    }

    pub fn refresh_mixer(&mut self) {
        let (sinks, streams) = query_pactl_mixer();
        self.sinks = sinks;
        self.streams = streams;
        self.bt_stereo_lock = bt_stereo::bt_stereo_lock_enabled(&bt_stereo::default_config_dir());
        self.menu = None;
        self.dragging_stream = None;
    }

    pub fn active_sink_label(&self) -> String {
        if let Some(s) = self.sinks.iter().find(|s| s.is_default).or_else(|| self.sinks.first()) {
            if self.sinks.len() > 1 {
                format!("{}  ▾", s.desc)
            } else {
                s.desc.clone()
            }
        } else {
            "Speakers (Default Output)".to_string()
        }
    }

    fn extra_bottom_heights(&self, scale: f32, ui_style: UiStyle) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        let modern = ui_style.is_modern();
        let bt_h = if self.has_bluetooth_sink() {
            p(if modern { 34.0 } else { 28.0 })
        } else {
            0
        };
        let bat_rows = self.device_batteries.len().min(3) as i32;
        let bat_h = if bat_rows > 0 {
            p(10.0) + bat_rows * p(18.0)
        } else {
            0
        };
        (bat_h, bt_h)
    }

    fn compute_size(&self, scale: f32, ui_style: UiStyle) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        let (bat_h, bt_h) = self.extra_bottom_heights(scale, ui_style);
        let extra_bottom = bat_h + bt_h;
        if ui_style.is_modern() {
            let w = p(340.0);
            let h = if self.streams.is_empty() {
                p(130.0) + extra_bottom
            } else {
                p(170.0) + (self.streams.len() as i32) * p(48.0) + extra_bottom
            };
            return (w, h);
        }
        let w = p(330.0);
        let extra_h = if self.streams.is_empty() {
            0
        } else {
            p(26.0) + (self.streams.len() as i32) * p(46.0)
        };
        (w, p(108.0) + extra_h + extra_bottom)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        level: u8,
        muted: bool,
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let p = |l: f32| (l * scale).round() as i32;
        let scr = &conn.setup().roots[screen_num];
        self.anchor_root = anchor_root;
        self.anchor_edge = edge;
        self.scr_w = scr.width_in_pixels as i32;
        self.scr_h = scr.height_in_pixels as i32;
        let (w, h) = self.compute_size(scale, ui_style);
        let (x, y) = anchor_popup_pos_styled(
            anchor_root,
            w,
            h,
            edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        let was_mapped = self.visible();
        let old_rect = self.rect;
        self.rect = [x, y, w, h];

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::LEAVE_WINDOW
                    | flyout_key_events(),
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        let shape_r = self.render_pixels(conn, engine, level, muted, scale, mode, flyout_bg, accent, ui_style);

        if let Some((win, gc)) = self.win {
            if !was_mapped || old_rect != self.rect {
                let _ = conn.configure_window(
                    win,
                    &ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(w as u32)
                        .height(h as u32)
                        .stack_mode(StackMode::ABOVE),
                );
            }
            if (shape_r > 0 || self.shaped_radius > 0)
                && (!was_mapped || old_rect[2] != w || old_rect[3] != h || shape_r != self.shaped_radius)
            {
                apply_popup_shape(conn, win, w, h, shape_r);
                self.shaped_radius = shape_r;
            }
            if !was_mapped {
                let _ = conn.map_window(win);
            }
            if let Some(ref surf) = self.surf {
                let _ = surf.present(conn, win, gc, depth);
            }
            let _ = conn.flush();
        }
    }

    /// Every rectangle of the flyout, top to bottom: apps, separator, output device + master
    /// slider, footer. Drawing and hit-testing both read these, so they cannot drift apart.
    fn layout(&mut self, w: i32, h: i32, scale: f32, ui_style: UiStyle) {
        let p = |l: f32| (l * scale).round() as i32;
        let modern = ui_style.is_modern();
        let pad = p(14.0);
        let pct_w = p(38.0);
        let n = self.streams.len() as i32;

        // The master block keeps its place above the optional BT/device rows + footer.
        let (bat_h, bt_h) = self.extra_bottom_heights(scale, ui_style);
        let extra_bottom = bat_h + bt_h;
        let footer_h = p(if modern { 42.0 } else { 32.0 });
        let top = h - p(if modern { 130.0 } else { 108.0 }) - extra_bottom;
        let (hdr, row_y, row_h, mute_w, gap) = if modern {
            let hdr = [pad, top + p(10.0), w - pad * 2, p(30.0)];
            (hdr, top + p(48.0), p(32.0), p(32.0), (p(10.0), p(8.0)))
        } else {
            let hdr = [pad - p(4.0), top + p(6.0), w - (pad - p(4.0)) * 2, p(24.0)];
            (hdr, top + p(36.0), p(28.0), p(30.0), (p(8.0), p(6.0)))
        };
        self.header_rect = hdr;
        self.mute_rect = [pad, row_y, mute_w, row_h];
        let tr_x = pad + mute_w + gap.0;
        self.track_rect = [tr_x, row_y, (w - pad - pct_w - tr_x - gap.1).max(p(40.0)), row_h];
        self.dev_bat_rect = if bat_h > 0 {
            [pad, h - footer_h - bt_h - bat_h + p(2.0), w - pad * 2, (bat_h - p(4.0)).max(p(16.0))]
        } else {
            [0; 4]
        };
        self.bt_lock_rect = if bt_h > 0 {
            [pad, h - footer_h - bt_h + p(2.0), w - pad * 2, (bt_h - p(6.0)).max(p(20.0))]
        } else {
            [0; 4]
        };
        self.mixer_rect = if modern {
            [pad, h - p(42.0) + p(6.0), w - pad * 2, p(28.0)]
        } else {
            [pad, h - p(32.0) + p(3.0), w - pad * 2, p(26.0)]
        };

        // App rows
        let (in_x, in_r, mut ay, step) = if modern {
            (pad + p(10.0), w - pad - p(10.0), p(36.0), p(48.0))
        } else {
            (pad, w - pad, p(24.0), p(46.0))
        };
        for st in &mut self.streams {
            st.row_rect = [in_x, ay, in_r - in_x, step];
            let out_w = p(128.0);
            st.output_rect = [in_r - out_w, ay - p(1.0), out_w, p(17.0)];
            let sy = ay + p(17.0);
            st.mute_rect = [in_x, sy, p(26.0), p(24.0)];
            let stx = in_x + p(26.0) + p(8.0);
            st.track_rect = [stx, sy, (in_r - pct_w - stx - p(6.0)).max(p(40.0)), p(24.0)];
            ay += step;
        }
        self.sep_y = match (n, modern) {
            (0, _) => 0,
            (_, true) => top + p(6.0),
            (_, false) => top,
        };

        // Output list: under its selector, moved up as far as it needs to stay inside.
        let options = self.sinks.len() + 1;
        if let Some(mut menu) = self.menu.take() {
            if let Some(st) = self.streams.get(menu.stream) {
                let item_h = p(26.0);
                let frame = p(1.0).max(1);
                let edge = p(8.0);
                let fit = (((h - edge * 2 - frame * 2) / item_h).max(1) as usize).min(options);
                menu.scroll = menu.scroll.min(options - fit);
                let mw = p(250.0).min(w - edge * 2);
                let mh = fit as i32 * item_h + frame * 2;
                let [ox, oy, ow, oh] = st.output_rect;
                let mx = (ox + ow - mw).max(edge);
                let my = (oy + oh + p(2.0)).min(h - edge - mh).max(edge);
                menu.rect = [mx, my, mw, mh];
                menu.rows = (0..fit)
                    .map(|i| {
                        let y = my + frame + i as i32 * item_h;
                        ([mx + frame, y, mw - frame * 2, item_h], menu.scroll + i)
                    })
                    .collect();
                self.menu = Some(menu);
            }
        }
    }

    /// Where an app plays: its remembered output while that exists, the output it was moved to by
    /// hand, else the default one.
    fn output_label(&self, st: &AudioAppStream) -> String {
        let by_route = self.sinks.iter().find(|s| st.route.as_ref() == Some(&s.name));
        let by_hand = self.sinks.iter().find(|s| st.sink == Some(s.index) && !s.is_default);
        by_route
            .or(by_hand)
            .map_or_else(|| "Default".to_string(), |s| s.desc.clone())
    }

    /// Name line (with the output selector) and icon of every app row.
    fn draw_app_rows(
        &self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        scale: f32,
        ink: &MixerInk,
    ) {
        let p = |l: f32| (l * scale).round() as i32;
        for (i, st) in self.streams.iter().enumerate() {
            let [rx, ry, _, _] = st.row_rect;
            draw_text_centered_v(
                surf,
                engine,
                rx,
                ry,
                p(16.0),
                st.output_rect[0] - p(6.0),
                &st.name,
                10.5,
                scale,
                FontRole::UiRegular,
                ink.text,
            );
            let open = self.menu.as_ref().is_some_and(|m| m.stream == i);
            draw_output_selector(
                surf,
                engine,
                st.output_rect,
                &self.output_label(st),
                scale,
                ink,
                open || self.hover == VolumeHover::Output(i),
            );

            let [mx, my, mw, mh] = st.mute_rect;
            if self.hover == VolumeHover::StreamMute(i) {
                let rad = if ink.modern { p(6.0) } else { 0 };
                fill_rounded_rect(surf, mx, my, mw, mh, rad, ink.hover);
            }
            if let Some(ic) = &st.icon {
                let ix = mx + (mw - ic.w as i32) / 2;
                let iy = my + (mh - ic.h as i32) / 2;
                blit_straight_rgba_alpha(surf, ix, iy, ic, if st.muted { 0.35 } else { 1.0 });
                if st.muted {
                    crate::glyphs::draw_mute_slash(surf, ix, iy, ic.w as i32, ink.danger, ink.bg);
                }
            } else {
                crate::glyphs::draw_speaker_glyph(
                    surf,
                    mx + mw / 2,
                    my + mh / 2,
                    p(16.0),
                    (crate::glyphs::glyph_height(scale) * 4) / 5,
                    st.level,
                    st.muted,
                    if st.muted { ink.danger } else { ink.text },
                );
            }
        }
    }

    fn draw_output_menu(
        &self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        scale: f32,
        ink: &MixerInk,
    ) {
        let Some(menu) = &self.menu else { return };
        let Some(st) = self.streams.get(menu.stream) else { return };
        let p = |l: f32| (l * scale).round() as i32;
        let [x, y, w, h] = menu.rect;
        surf.fill_rect(x, y, w, h, ink.bg);
        let remembered = self.sinks.iter().position(|s| st.route.as_ref() == Some(&s.name));
        let current = remembered.map_or(0, |i| i + 1);
        for &(r, opt) in &menu.rows {
            if self.hover == VolumeHover::Option(opt) {
                surf.fill_rect(r[0], r[1], r[2], r[3], ink.hover);
            }
            if opt == current {
                surf.fill_rect(r[0], r[1] + p(5.0), p(3.0).max(2), r[3] - p(10.0), ink.accent);
            }
            let label = match opt.checked_sub(1).and_then(|i| self.sinks.get(i)) {
                Some(s) => s.desc.as_str(),
                None => "Default",
            };
            draw_text_centered_v(
                surf,
                engine,
                r[0] + p(10.0),
                r[1],
                r[3],
                r[0] + r[2] - p(8.0),
                label,
                11.0,
                scale,
                if opt == current { FontRole::UiBold } else { FontRole::UiRegular },
                ink.text,
            );
        }
        surf.stroke_rect(x, y, w, h, p(1.0).max(1), ink.border);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pixels(
        &mut self,
        conn: &RustConnection,
        engine: &mut Option<TextEngine>,
        level: u8,
        muted: bool,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) -> i32 {
        let Some(mut surf) = self.surf.take() else { return 0 };
        surf.ensure_size(conn, self.rect[2].max(1) as u32, self.rect[3].max(1) as u32);
        let shape_r = self.draw(&mut surf, engine, level, muted, scale, mode, flyout_bg, accent, ui_style);
        self.surf = Some(surf);
        shape_r
    }

    /// Lay out and draw the whole flyout at `self.rect`'s size; returns the corner radius.
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        level: u8,
        muted: bool,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) -> i32 {
        let [_, _, w, h] = self.rect;
        self.layout(w, h, scale, ui_style);
        let sink_lbl = self.active_sink_label();
        let multi_sink = self.sinks.len() > 1;
        let p = |l: f32| (l * scale).round() as i32;
        let bdr = p(1.0).max(1);
        let pad = p(14.0);
        let pct_w = p(38.0);
        let gh = crate::glyphs::glyph_height(scale);

        if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            let shape_r = draw_modern_flyout_frame(surf, w, h, scale, &tok, flyout_bg, None, bdr);

            // 1. Pill device switcher header
            let hdr_r = self.header_rect;
            let hdr_rad = ModernTokens::radius_px(tok.r_pill, hdr_r[2], hdr_r[3], scale);
            let hdr_hot = self.hover == VolumeHover::Header;
            fill_rounded_rect(
                surf,
                hdr_r[0],
                hdr_r[1],
                hdr_r[2],
                hdr_r[3],
                hdr_rad,
                if hdr_hot { tok.hover } else { tok.card2 },
            );
            stroke_rounded_rect(
                surf,
                hdr_r[0],
                hdr_r[1],
                hdr_r[2],
                hdr_r[3],
                hdr_rad,
                bdr,
                if hdr_hot { tok.accent } else { tok.border },
            );
            draw_text_centered_v(
                surf,
                engine,
                hdr_r[0] + p(12.0),
                hdr_r[1],
                hdr_r[3],
                hdr_r[0] + hdr_r[2] - p(12.0),
                &sink_lbl,
                11.5,
                scale,
                FontRole::UiBold,
                tok.text,
            );

            // 2. Master slider row: Circular mute pill + Full-pill slider + Percentage
            let mute_r = self.mute_rect;
            let mute_rad = ModernTokens::radius_px(tok.r_pill, mute_r[2], mute_r[3], scale);
            let mute_hot = self.hover == VolumeHover::Mute;
            if mute_hot || muted {
                let mbg = if mute_hot { tok.hover } else { tok.card2 };
                let mbd = if muted { tok.danger } else { tok.border };
                fill_rounded_rect(surf, mute_r[0], mute_r[1], mute_r[2], mute_r[3], mute_rad, mbg);
                stroke_rounded_rect(surf, mute_r[0], mute_r[1], mute_r[2], mute_r[3], mute_rad, bdr, mbd);
            }
            crate::glyphs::draw_speaker_glyph(
                surf,
                mute_r[0] + mute_r[2] / 2,
                mute_r[1] + mute_r[3] / 2,
                p(20.0),
                gh,
                level,
                muted,
                if muted { tok.danger } else { tok.text },
            );

            let [tr_x, row_y, tr_w, row_h] = self.track_rect;
            let eff_lvl = if muted { 0 } else { level.min(100) };
            draw_modern_slider(
                surf,
                tr_x,
                row_y,
                tr_w,
                row_h,
                eff_lvl as f32 / 100.0,
                scale,
                &tok,
                false,
            );

            let pct_str = if muted { "0%".to_string() } else { format!("{level}") };
            draw_text_centered_hv(
                surf,
                engine,
                w - pad - pct_w,
                row_y,
                pct_w,
                row_h,
                &pct_str,
                13.0,
                scale,
                FontRole::UiBold,
                tok.text,
            );

            // 3. Per-app mixer section card at the top, separator under it
            let ink = MixerInk {
                modern: true,
                bg: tok.card2,
                border: tok.border_strong,
                hover: tok.hover,
                text: tok.text,
                dim: tok.muted,
                accent: tok.accent,
                danger: tok.danger,
            };
            if !self.streams.is_empty() {
                let card_h = p(26.0) + (self.streams.len() as i32) * p(48.0) + p(6.0);
                draw_modern_section_card(surf, pad, p(10.0), w - pad * 2, card_h, scale, &tok);
                let in_r = w - pad - p(10.0);
                draw_text_centered_v(
                    surf,
                    engine,
                    pad + p(10.0),
                    p(16.0),
                    p(16.0),
                    in_r,
                    "Apps",
                    10.0,
                    scale,
                    FontRole::UiBold,
                    tok.muted,
                );
                self.draw_app_rows(surf, engine, scale, &ink);
                for st in &self.streams {
                    let [stx, sy, stw, sh] = st.track_rect;
                    let slvl = if st.muted { 0 } else { st.level };
                    draw_modern_slider(surf, stx, sy, stw, sh, slvl as f32 / 100.0, scale, &tok, true);
                    draw_text_centered_hv(
                        surf,
                        engine,
                        in_r - pct_w,
                        sy,
                        pct_w,
                        sh,
                        &if st.muted { "0%".to_string() } else { st.level.to_string() },
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        tok.text,
                    );
                }
                surf.fill_rect(pad, self.sep_y, w - pad * 2, bdr, tok.border);
            }

            // 3b. Connected Bluetooth / controller peripheral batteries strip
            if self.dev_bat_rect[3] > 0 && !self.device_batteries.is_empty() {
                let br = self.dev_bat_rect;
                let br_rad = ModernTokens::radius_px(tok.r_card, br[2], br[3], scale);
                fill_rounded_rect(surf, br[0], br[1], br[2], br[3], br_rad, tok.card2);
                stroke_rounded_rect(surf, br[0], br[1], br[2], br[3], br_rad, bdr, tok.border);
                let line_h = p(18.0);
                let mut ly = br[1] + p(3.0);
                for dev in self.device_batteries.iter().take(3) {
                    let line = dev.display_line();
                    draw_text_centered_v(
                        surf,
                        engine,
                        br[0] + p(10.0),
                        ly,
                        line_h,
                        br[0] + br[2] - p(10.0),
                        &line,
                        10.0,
                        scale,
                        FontRole::UiRegular,
                        tok.muted,
                    );
                    ly += line_h;
                }
            }

            // 3c. Compact Bluetooth A2DP Stereo Lock toggle row (when BT sink is present)
            if self.bt_lock_rect[3] > 0 {
                let tr = self.bt_lock_rect;
                let tr_rad = ModernTokens::radius_px(tok.r_pill, tr[2], tr[3], scale);
                let tr_hot = self.hover == VolumeHover::BtStereoLock;
                fill_rounded_rect(
                    surf,
                    tr[0],
                    tr[1],
                    tr[2],
                    tr[3],
                    tr_rad,
                    if tr_hot { tok.hover } else { tok.card2 },
                );
                stroke_rounded_rect(
                    surf,
                    tr[0],
                    tr[1],
                    tr[2],
                    tr[3],
                    tr_rad,
                    bdr,
                    if tr_hot || self.bt_stereo_lock { tok.accent } else { tok.border },
                );
                let pill_w = p(36.0);
                let pill_h = p(18.0);
                let pill_x = tr[0] + tr[2] - p(8.0) - pill_w;
                let pill_y = tr[1] + (tr[3] - pill_h) / 2;
                let pill_bg = if self.bt_stereo_lock {
                    tok.accent
                } else {
                    mix_rgb(tok.card2, tok.border_strong, 0.7)
                };
                fill_rounded_rect(surf, pill_x, pill_y, pill_w, pill_h, pill_h / 2, pill_bg);
                let knob = (pill_h - p(4.0)).max(6);
                let knob_x = if self.bt_stereo_lock {
                    pill_x + pill_w - knob - p(2.0)
                } else {
                    pill_x + p(2.0)
                };
                fill_rounded_rect(
                    surf,
                    knob_x,
                    pill_y + (pill_h - knob) / 2,
                    knob,
                    knob,
                    knob / 2,
                    (255, 255, 255),
                );
                draw_text_centered_v(
                    surf,
                    engine,
                    tr[0] + p(10.0),
                    tr[1],
                    tr[3],
                    pill_x - p(6.0),
                    "Keep BT Stereo (A2DP)",
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    tok.text,
                );
            }

            // 4. Pill "Audio Center / Open Sound settings" footer link
            let mix_r = self.mixer_rect;
            let mix_rad = ModernTokens::radius_px(tok.r_pill, mix_r[2], mix_r[3], scale);
            let mix_hot = self.hover == VolumeHover::Mixer;
            fill_rounded_rect(
                surf,
                mix_r[0],
                mix_r[1],
                mix_r[2],
                mix_r[3],
                mix_rad,
                if mix_hot { tok.hover } else { tok.card2 },
            );
            stroke_rounded_rect(
                surf,
                mix_r[0],
                mix_r[1],
                mix_r[2],
                mix_r[3],
                mix_rad,
                bdr,
                if mix_hot { tok.accent } else { tok.border },
            );
            draw_text_centered_hv(
                surf,
                engine,
                mix_r[0],
                mix_r[1],
                mix_r[2],
                mix_r[3],
                "Audio Center / Open Sound settings",
                11.0,
                scale,
                FontRole::UiRegular,
                tok.accent,
            );
            self.draw_output_menu(surf, engine, scale, &ink);
            return shape_r;
        }

        // Classic mode
        let pal = popup_colors(mode, flyout_bg, accent);
        surf.clear(pal.bg);
        surf.stroke_rect(0, 0, w, h, bdr, pal.border);

        // Header row (clickable to switch output sink when multiple sinks exist!)
        let hdr_r = self.header_rect;
        if self.hover == VolumeHover::Header && multi_sink {
            surf.fill_rect(hdr_r[0], hdr_r[1], hdr_r[2], hdr_r[3], pal.hover);
        }
        draw_text_centered_v(
            surf,
            engine,
            pad,
            hdr_r[1],
            hdr_r[3],
            w - pad,
            &sink_lbl,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text,
        );

        // Master slider row: Mute button + Slider track + Percentage
        let mute_r = self.mute_rect;
        if self.hover == VolumeHover::Mute {
            surf.fill_rect(mute_r[0], mute_r[1], mute_r[2], mute_r[3], pal.hover);
        }
        crate::glyphs::draw_speaker_glyph(
            surf,
            mute_r[0] + mute_r[2] / 2,
            mute_r[1] + mute_r[3] / 2,
            p(20.0),
            gh,
            level,
            muted,
            pal.text,
        );

        let [tr_x, row_y, tr_w, row_h] = self.track_rect;

        let line_h = p(3.0).max(2);
        let line_y = row_y + (row_h - line_h) / 2;
        surf.fill_rect(tr_x, line_y, tr_w, line_h, pal.border);
        let eff_lvl = if muted { 0 } else { level.min(100) };
        let fill_w = ((tr_w as f32) * (eff_lvl as f32 / 100.0)).round() as i32;
        if fill_w > 0 {
            surf.fill_rect(tr_x, line_y, fill_w, line_h, pal.accent);
        }
        let kw = p(8.0).max(6);
        let kh = p(18.0).max(12);
        let kx = (tr_x + fill_w - kw / 2).clamp(tr_x, tr_x + tr_w - kw);
        let ky = row_y + (row_h - kh) / 2;
        draw_rounded_tile(surf, kx, ky, kw, kh, p(3.0) as f32, pal.accent, None);

        let pct_str = if muted { "0%".to_string() } else { format!("{level}") };
        draw_text_centered_hv(
            surf,
            engine,
            w - pad - pct_w,
            row_y,
            pct_w,
            row_h,
            &pct_str,
            13.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );

        // Per-app volume mixer rows at the top, separator under them
        let ink = MixerInk {
            modern: false,
            bg: pal.bg,
            border: pal.border,
            hover: pal.hover,
            text: pal.text,
            dim: pal.dim,
            accent: pal.accent,
            danger: theme::ensure_visible_on_bg((0xe8, 0x11, 0x23), pal.bg, 3.0),
        };
        if !self.streams.is_empty() {
            draw_text_centered_v(
                surf,
                engine,
                pad,
                p(6.0),
                p(16.0),
                w - pad,
                "Apps",
                10.0,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
            self.draw_app_rows(surf, engine, scale, &ink);
            for st in &self.streams {
                let [stx, sy, stw, sh] = st.track_rect;
                let sly = sy + (sh - line_h) / 2;
                surf.fill_rect(stx, sly, stw, line_h, pal.border);
                let slvl = if st.muted { 0 } else { st.level };
                let sfw = ((stw as f32) * (slvl as f32 / 100.0)).round() as i32;
                if sfw > 0 {
                    surf.fill_rect(stx, sly, sfw, line_h, pal.accent);
                }
                let skw = p(7.0).max(5);
                let skh = p(14.0).max(10);
                let skx = (stx + sfw - skw / 2).clamp(stx, stx + stw - skw);
                let sky = sy + (sh - skh) / 2;
                draw_rounded_tile(surf, skx, sky, skw, skh, p(3.0) as f32, pal.accent, None);
                draw_text_centered_hv(
                    surf,
                    engine,
                    w - pad - pct_w,
                    sy,
                    pct_w,
                    sh,
                    &if st.muted { "0%".to_string() } else { st.level.to_string() },
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            surf.fill_rect(pad, self.sep_y, w - pad * 2, bdr, pal.border);
        }

        // Connected peripheral batteries strip (Classic)
        if self.dev_bat_rect[3] > 0 && !self.device_batteries.is_empty() {
            let br = self.dev_bat_rect;
            surf.fill_rect(pad, br[1] - p(2.0), w - pad * 2, bdr, pal.border);
            let line_h = p(18.0);
            let mut ly = br[1] + p(2.0);
            for dev in self.device_batteries.iter().take(3) {
                let line = dev.display_line();
                draw_text_centered_v(
                    surf,
                    engine,
                    br[0] + p(2.0),
                    ly,
                    line_h,
                    br[0] + br[2] - p(2.0),
                    &line,
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
                ly += line_h;
            }
        }

        // Compact Bluetooth A2DP Stereo Lock toggle row (Classic)
        if self.bt_lock_rect[3] > 0 {
            let tr = self.bt_lock_rect;
            if self.hover == VolumeHover::BtStereoLock {
                surf.fill_rect(tr[0], tr[1], tr[2], tr[3], pal.hover);
            }
            let badge = if self.bt_stereo_lock { "ON" } else { "OFF" };
            let badge_w = p(36.0);
            let badge_x = tr[0] + tr[2] - badge_w;
            draw_text_centered_v(
                surf,
                engine,
                tr[0] + p(4.0),
                tr[1],
                tr[3],
                badge_x - p(4.0),
                "Keep BT Stereo (A2DP)",
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            draw_text_centered_hv(
                surf,
                engine,
                badge_x,
                tr[1],
                badge_w,
                tr[3],
                badge,
                10.0,
                scale,
                FontRole::UiBold,
                if self.bt_stereo_lock { pal.accent } else { pal.dim },
            );
        }

        // Footer: Open Volume mixer / Sound settings link
        let foot_y = h - p(32.0);
        surf.fill_rect(bdr, foot_y, w - bdr * 2, bdr, pal.border);
        let mix_r = self.mixer_rect;
        if self.hover == VolumeHover::Mixer {
            surf.fill_rect(mix_r[0], mix_r[1], mix_r[2], mix_r[3], pal.hover);
        }
        draw_text_centered_v(
            surf,
            engine,
            mix_r[0] + p(4.0),
            mix_r[1],
            mix_r[3],
            mix_r[0] + mix_r[2],
            "Open Sound settings",
            11.0,
            scale,
            FontRole::UiRegular,
            pal.accent,
        );
        self.draw_output_menu(surf, engine, scale, &ink);
        0
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        level: u8,
        muted: bool,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let Some((win, gc)) = self.win else { return };
        let old_rect = self.rect;
        let (w, h) = self.compute_size(scale, ui_style);
        let p = |l: f32| (l * scale).round() as i32;
        let (x, y) = anchor_popup_pos_styled(
            self.anchor_root,
            w,
            h,
            self.anchor_edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        self.rect = [x, y, w, h];
        let shape_r = self.render_pixels(conn, engine, level, muted, scale, mode, flyout_bg, accent, ui_style);
        if self.rect != old_rect {
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(self.rect[0])
                    .y(self.rect[1])
                    .width(self.rect[2] as u32)
                    .height(self.rect[3] as u32)
                    .stack_mode(StackMode::ABOVE),
            );
        }
        if (shape_r > 0 || self.shaped_radius > 0)
            && (old_rect[2] != self.rect[2] || old_rect[3] != self.rect[3] || shape_r != self.shaped_radius)
        {
            apply_popup_shape(conn, win, self.rect[2], self.rect[3], shape_r);
            self.shaped_radius = shape_r;
        }
        if let Some(ref surf) = self.surf {
            let _ = surf.present(conn, win, gc, depth);
        }
        let _ = conn.flush();
    }

    fn level_in_rect(rect: [i32; 4], mx: i32) -> u8 {
        let [tx, _, tw, _] = rect;
        if tw <= 0 {
            return 0;
        }
        let frac = ((mx - tx) as f32 / tw as f32).clamp(0.0, 1.0);
        (frac * 100.0).round() as u8
    }

    pub fn level_for_x(&self, mx: i32) -> u8 {
        Self::level_in_rect(self.track_rect, mx)
    }

    fn set_stream_level(&mut self, i: usize, level: u8) -> bool {
        let Some(st) = self.streams.get_mut(i) else {
            return false;
        };
        if st.level == level && !st.muted {
            return false;
        }
        st.level = level;
        st.muted = false;
        let idx = st.index.to_string();
        spawn_pactl(&["set-sink-input-mute", &idx, "0"]);
        spawn_pactl(&["set-sink-input-volume", &idx, &format!("{level}%")]);
        true
    }

    /// Play the app of row `i` on option `opt` (0 = default output, forgets the route) from now on.
    fn choose_output(&mut self, i: usize, opt: usize) {
        let Some(key) = self.streams.get(i).map(|st| st.key.clone()) else {
            return;
        };
        let picked = opt.checked_sub(1).and_then(|n| self.sinks.get(n));
        let name = picked.map(|s| s.name.clone());
        let on_sink = picked
            .or_else(|| self.sinks.iter().find(|s| s.is_default))
            .map(|s| s.index);
        for st in self.streams.iter_mut().filter(|st| st.key == key) {
            st.route = name.clone();
            st.sink = on_sink;
        }
        if let Some(pactl) = mixer_pactl() {
            if let Err(e) = routing::remember(&routing::routes_path(), &key, name.as_deref()) {
                eprintln!("nfua-taskbar: the output of {key} was not saved: {e}");
            }
            let target = name.as_deref().unwrap_or(routing::DEFAULT_SINK);
            if let Err(e) = routing::move_app(&pactl, &key, target) {
                eprintln!("nfua-taskbar: {key} stays on its output: {e}");
            }
        }
    }

    fn hover_at(&self, mx: i32, my: i32) -> VolumeHover {
        let hit = |r: [i32; 4]| in_px_rect(r, mx, my);
        if let Some(menu) = &self.menu {
            if let Some(&(_, opt)) = menu.rows.iter().find(|(r, _)| hit(*r)) {
                return VolumeHover::Option(opt);
            }
            return VolumeHover::None;
        }
        for (i, st) in self.streams.iter().enumerate() {
            if hit(st.output_rect) {
                return VolumeHover::Output(i);
            }
            if hit(st.mute_rect) {
                return VolumeHover::StreamMute(i);
            }
        }
        if hit(self.mute_rect) {
            VolumeHover::Mute
        } else if self.has_bluetooth_sink() && hit(self.bt_lock_rect) {
            VolumeHover::BtStereoLock
        } else if hit(self.mixer_rect) {
            VolumeHover::Mixer
        } else if hit(self.header_rect) && self.sinks.len() > 1 {
            VolumeHover::Header
        } else {
            VolumeHover::None
        }
    }

    pub fn handle_motion(&mut self, mx: i32, my: i32) -> (bool, Option<u8>) {
        if self.dragging_slider {
            return (true, Some(self.level_for_x(mx)));
        }
        if let Some(si) = self.dragging_stream {
            let Some(st) = self.streams.get(si) else {
                return (false, None);
            };
            let lvl = Self::level_in_rect(st.track_rect, mx);
            return (self.set_stream_level(si, lvl), None);
        }
        let next = self.hover_at(mx, my);
        let changed = next != self.hover;
        self.hover = next;
        (changed, None)
    }

    /// Wheel over the open output list scrolls it, over an app row changes that app's volume.
    /// `false`: anywhere else, the master volume is meant.
    pub fn handle_wheel(&mut self, mx: i32, my: i32, dir: i32, step: i32) -> bool {
        let options = self.sinks.len() + 1;
        if let Some(menu) = &mut self.menu {
            let last = options.saturating_sub(menu.rows.len());
            menu.scroll = if dir > 0 {
                menu.scroll.saturating_sub(1)
            } else {
                (menu.scroll + 1).min(last)
            };
            return true;
        }
        let Some(i) = self.streams.iter().position(|st| in_px_rect(st.row_rect, mx, my)) else {
            return false;
        };
        let next = (self.streams[i].level as i32 + dir * step).clamp(0, 100) as u8;
        self.set_stream_level(i, next);
        true
    }

    pub fn handle_click(&mut self, mx: i32, my: i32) -> VolumeFlyoutHit {
        let hit = |r: [i32; 4]| in_px_rect(r, mx, my);
        // An open output list takes every click: a row picks it, anything else closes the list.
        if let Some(menu) = self.menu.take() {
            if let Some(&(_, opt)) = menu.rows.iter().find(|(r, _)| hit(*r)) {
                self.choose_output(menu.stream, opt);
            }
            self.hover = self.hover_at(mx, my);
            return VolumeFlyoutHit::StreamChanged;
        }
        if hit(self.header_rect) && self.sinks.len() > 1 {
            let cur = self.sinks.iter().position(|s| s.is_default).unwrap_or(0);
            let next = (cur + 1) % self.sinks.len();
            for (i, s) in self.sinks.iter_mut().enumerate() {
                s.is_default = i == next;
            }
            // Streams on the default output follow it.
            let (old_idx, new_idx) = (self.sinks[cur].index, self.sinks[next].index);
            for st in self.streams.iter_mut().filter(|st| st.sink == Some(old_idx)) {
                st.sink = Some(new_idx);
            }
            let sink_name = self.sinks[next].name.clone();
            spawn_pactl(&["set-default-sink", &sink_name]);
            return VolumeFlyoutHit::SwitchSink;
        }
        if hit(self.mute_rect) {
            return VolumeFlyoutHit::ToggleMute;
        }
        if hit(self.track_rect) {
            self.dragging_slider = true;
            return VolumeFlyoutHit::SetLevel(self.level_for_x(mx));
        }
        for i in 0..self.streams.len() {
            let st = &mut self.streams[i];
            if hit(st.output_rect) {
                self.menu = Some(OutputMenu {
                    stream: i,
                    scroll: 0,
                    rect: [0; 4],
                    rows: Vec::new(),
                });
                self.hover = VolumeHover::None;
                return VolumeFlyoutHit::StreamChanged;
            }
            if hit(st.mute_rect) {
                st.muted = !st.muted;
                let m = if st.muted { "1" } else { "0" };
                spawn_pactl(&["set-sink-input-mute", &st.index.to_string(), m]);
                return VolumeFlyoutHit::StreamChanged;
            }
            if hit(st.track_rect) {
                let lvl = Self::level_in_rect(st.track_rect, mx);
                self.dragging_stream = Some(i);
                self.set_stream_level(i, lvl);
                return VolumeFlyoutHit::StreamChanged;
            }
        }
        if self.has_bluetooth_sink() && hit(self.bt_lock_rect) {
            self.bt_stereo_lock = !self.bt_stereo_lock;
            return VolumeFlyoutHit::ToggleBtStereoLock;
        }
        if hit(self.mixer_rect) {
            VolumeFlyoutHit::OpenMixer
        } else {
            VolumeFlyoutHit::None
        }
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.dragging_slider = false;
        self.dragging_stream = None;
        self.hover = VolumeHover::None;
        self.menu = None;
        self.rect = [0; 4];
        self.shaped_radius = 0;
    }
}

// ---------------------------------------------------------------------------
// 6. BatteryFlyoutPopup (Zero-Flicker Laptop Battery + Power Mode + Brightness)
// ---------------------------------------------------------------------------

pub enum BatteryFlyoutHit {
    SetProfile(&'static str),
    SetBrightness(u8),
    OpenSettings,
    None,
}

pub struct BatteryFlyoutPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub rect: [i32; 4],
    mode_rects: [[i32; 4]; 3],
    bright_track: [i32; 4],
    settings_rect: [i32; 4],
    pub active_profile: String,
    pub brightness: Option<u8>,
    pub dragging_bright: bool,
    hover_item: u8, // 0=none, 1..=3=mode, 4=settings
    anchor_root: [i32; 4],
    anchor_edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    shaped_radius: i32,
}

impl BatteryFlyoutPopup {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            rect: [0; 4],
            mode_rects: [[0; 4]; 3],
            bright_track: [0; 4],
            settings_rect: [0; 4],
            active_profile: "balanced".into(),
            brightness: None,
            dragging_bright: false,
            hover_item: 0,
            anchor_root: [0; 4],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 1080,
            shaped_radius: 0,
        }
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    fn compute_size(&self, scale: f32, ui_style: UiStyle) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        if ui_style.is_modern() {
            let w = p(324.0);
            let h = if self.brightness.is_some() { p(252.0) } else { p(192.0) };
            return (w, h);
        }
        let w = p(312.0);
        let h = if self.brightness.is_some() { p(236.0) } else { p(176.0) };
        (w, h)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        info: &crate::battery::BatteryInfo,
        profile: &str,
        brightness: Option<u8>,
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        self.active_profile = profile.to_string();
        self.brightness = brightness;
        let p = |l: f32| (l * scale).round() as i32;
        let scr = &conn.setup().roots[screen_num];
        self.anchor_root = anchor_root;
        self.anchor_edge = edge;
        self.scr_w = scr.width_in_pixels as i32;
        self.scr_h = scr.height_in_pixels as i32;
        let (w, h) = self.compute_size(scale, ui_style);
        let (x, y) = anchor_popup_pos_styled(
            anchor_root,
            w,
            h,
            edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        let was_mapped = self.visible();
        let old_rect = self.rect;
        self.rect = [x, y, w, h];

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::LEAVE_WINDOW
                    | flyout_key_events(),
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        let shape_r = self.render_pixels(conn, engine, info, scale, mode, flyout_bg, accent, ui_style);

        if let Some((win, gc)) = self.win {
            if !was_mapped || old_rect != self.rect {
                let _ = conn.configure_window(
                    win,
                    &ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(w as u32)
                        .height(h as u32)
                        .stack_mode(StackMode::ABOVE),
                );
            }
            if (shape_r > 0 || self.shaped_radius > 0)
                && (!was_mapped || old_rect[2] != w || old_rect[3] != h || shape_r != self.shaped_radius)
            {
                apply_popup_shape(conn, win, w, h, shape_r);
                self.shaped_radius = shape_r;
            }
            if !was_mapped {
                let _ = conn.map_window(win);
            }
            if let Some(ref surf) = self.surf {
                let _ = surf.present(conn, win, gc, depth);
            }
            let _ = conn.flush();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pixels(
        &mut self,
        conn: &RustConnection,
        engine: &mut Option<TextEngine>,
        info: &crate::battery::BatteryInfo,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) -> i32 {
        let Some(ref mut surf) = self.surf else { return 0 };
        let w = self.rect[2];
        let h = self.rect[3];
        surf.ensure_size(conn, w.max(1) as u32, h.max(1) as u32);
        let p = |l: f32| (l * scale).round() as i32;
        let bdr = p(1.0).max(1);
        let pad = p(14.0);

        if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            let shape_r = draw_modern_flyout_frame(surf, w, h, scale, &tok, flyout_bg, None, bdr);

            // Header: Big percentage + battery glyph + description + rounded battery bar
            let pct_str = format!("{}%", info.percent);
            crate::battery::draw_battery_glyph(
                surf,
                pad + p(14.0),
                p(27.0),
                scale * 1.25,
                info,
                tok.text,
                !tok.is_light,
            );
            draw_text_centered_v(
                surf,
                engine,
                pad + p(38.0),
                p(10.0),
                p(32.0),
                w - pad,
                &pct_str,
                22.0,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            draw_text_centered_v(
                surf,
                engine,
                pad,
                p(42.0),
                p(18.0),
                w - pad,
                &info.describe(),
                11.0,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );

            // Full-pill battery charge bar
            let bar_y = p(64.0);
            let bar_h = p(8.0).max(6);
            let bar_w = w - pad * 2;
            let bar_r = bar_h / 2;
            fill_rounded_rect(surf, pad, bar_y, bar_w, bar_h, bar_r, tok.card2);
            stroke_rounded_rect(surf, pad, bar_y, bar_w, bar_h, bar_r, bdr, tok.border);
            let charge_col = if !info.plugged && info.percent <= 10 {
                tok.danger
            } else if !info.plugged && info.percent <= 20 {
                tok.warning
            } else if info.state == crate::battery::ChargeState::Charging
                || info.state == crate::battery::ChargeState::Full
            {
                tok.success
            } else if info.plugged {
                tok.accent
            } else {
                tok.accent
            };
            let fill_w = ((bar_w as f32) * (info.percent.min(100) as f32 / 100.0)).round() as i32;
            if fill_w > 0 {
                fill_rounded_rect(
                    surf,
                    pad,
                    bar_y,
                    fill_w.max(bar_h).min(bar_w),
                    bar_h,
                    bar_r,
                    charge_col,
                );
            }

            // Power mode segmented pills inside rounded track
            draw_text_centered_v(
                surf,
                engine,
                pad,
                p(82.0),
                p(18.0),
                w - pad,
                "Power mode",
                11.0,
                scale,
                FontRole::UiBold,
                tok.muted,
            );
            let modes = [
                ("power-saver", "Power saver"),
                ("balanced", "Balanced"),
                ("performance", "Performance"),
            ];
            let my = p(104.0);
            let mh = p(34.0);
            let track_w = w - pad * 2;
            let track_r = ModernTokens::radius_px(tok.r_pill, track_w, mh, scale);
            fill_rounded_rect(surf, pad, my, track_w, mh, track_r, tok.card2);
            stroke_rounded_rect(surf, pad, my, track_w, mh, track_r, bdr, tok.border);

            let seg_pad = p(3.0).max(2);
            let seg_gap = p(3.0);
            let inner_w = track_w - seg_pad * 2;
            let mw = (inner_w - seg_gap * 2) / 3;
            let seg_h = (mh - seg_pad * 2).max(16);
            let seg_y = my + seg_pad;
            for (i, (id, lbl)) in modes.iter().enumerate() {
                let rx = pad + seg_pad + i as i32 * (mw + seg_gap);
                let sw = if i == 2 {
                    (pad + track_w - seg_pad - rx).max(mw)
                } else {
                    mw
                };
                let r = [rx, seg_y, sw, seg_h];
                self.mode_rects[i] = r;
                let active = self.active_profile == *id;
                let hot = self.hover_item == (i as u8 + 1);
                let pr = ModernTokens::radius_px(tok.r_pill, sw, seg_h, scale);
                if active {
                    fill_rounded_rect(surf, rx, seg_y, sw, seg_h, pr, tok.accent);
                } else if hot {
                    fill_rounded_rect(surf, rx, seg_y, sw, seg_h, pr, tok.hover);
                }
                let fg = if active {
                    tok.accent_ink
                } else if hot {
                    tok.text
                } else {
                    tok.muted
                };
                let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
                draw_text_centered_hv(surf, engine, rx, seg_y, sw, seg_h, lbl, 10.0, scale, role, fg);
            }

            // Optional screen brightness slider when laptop backlight exists
            if let Some(br) = self.brightness {
                let by = p(148.0);
                draw_text_centered_v(
                    surf,
                    engine,
                    pad,
                    by,
                    p(18.0),
                    w - pad,
                    "Screen brightness",
                    11.0,
                    scale,
                    FontRole::UiBold,
                    tok.muted,
                );
                let row_y = by + p(20.0);
                let row_h = p(28.0);
                let pct_w = p(38.0);
                let tr_w = (w - pad * 2 - pct_w - p(8.0)).max(p(40.0));
                self.bright_track = [pad, row_y, tr_w, row_h];
                draw_modern_slider(
                    surf,
                    pad,
                    row_y,
                    tr_w,
                    row_h,
                    br.min(100) as f32 / 100.0,
                    scale,
                    &tok,
                    false,
                );
                let bs = format!("{br}%");
                draw_text_centered_hv(
                    surf,
                    engine,
                    w - pad - pct_w,
                    row_y,
                    pct_w,
                    row_h,
                    &bs,
                    11.5,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
            } else {
                self.bright_track = [0; 4];
            }

            // Pill footer button
            let foot_y = h - p(42.0);
            let set_r = [pad, foot_y + p(6.0), w - pad * 2, p(28.0)];
            self.settings_rect = set_r;
            let set_rad = ModernTokens::radius_px(tok.r_pill, set_r[2], set_r[3], scale);
            let set_hot = self.hover_item == 4;
            fill_rounded_rect(
                surf,
                set_r[0],
                set_r[1],
                set_r[2],
                set_r[3],
                set_rad,
                if set_hot { tok.hover } else { tok.card2 },
            );
            stroke_rounded_rect(
                surf,
                set_r[0],
                set_r[1],
                set_r[2],
                set_r[3],
                set_rad,
                bdr,
                if set_hot { tok.accent } else { tok.border },
            );
            draw_text_centered_hv(
                surf,
                engine,
                set_r[0],
                set_r[1],
                set_r[2],
                set_r[3],
                "Battery settings",
                11.0,
                scale,
                FontRole::UiRegular,
                tok.accent,
            );
            return shape_r;
        }

        // Classic mode — 100% pixel-identical
        let pal = popup_colors(mode, flyout_bg, accent);
        surf.clear(pal.bg);
        surf.stroke_rect(0, 0, w, h, bdr, pal.border);

        // Header: Big percentage + battery glyph + description
        let pct_str = format!("{}%", info.percent);
        crate::battery::draw_battery_glyph(
            surf,
            pad + p(14.0),
            p(28.0),
            scale * 1.25,
            info,
            pal.text,
            mode == ThemeMode::Dark,
        );
        draw_text_centered_v(
            surf,
            engine,
            pad + p(38.0),
            p(10.0),
            p(34.0),
            w - pad,
            &pct_str,
            22.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        draw_text_centered_v(
            surf,
            engine,
            pad,
            p(44.0),
            p(18.0),
            w - pad,
            &info.describe(),
            11.0,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        surf.fill_rect(bdr, p(68.0), w - bdr * 2, bdr, pal.border);

        // Power mode selector (Power saver / Balanced / Performance)
        draw_text_centered_v(
            surf,
            engine,
            pad,
            p(74.0),
            p(18.0),
            w - pad,
            "Power mode",
            11.0,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        let modes = [
            ("power-saver", "Power saver"),
            ("balanced", "Balanced"),
            ("performance", "Performance"),
        ];
        let gap = p(6.0);
        let mw = (w - pad * 2 - gap * 2) / 3;
        let my = p(96.0);
        let mh = p(30.0);
        for (i, (id, lbl)) in modes.iter().enumerate() {
            let rx = pad + i as i32 * (mw + gap);
            let r = [rx, my, mw, mh];
            self.mode_rects[i] = r;
            let active = self.active_profile == *id;
            let bg = if active {
                pal.accent
            } else if self.hover_item == (i as u8 + 1) {
                pal.hover
            } else {
                pal.active
            };
            let fg = if active { theme::contrast_ink(pal.accent) } else { pal.text };
            draw_rounded_tile(surf, rx, my, mw, mh, p(3.0) as f32, bg, None);
            draw_text_centered_hv(surf, engine, rx, my, mw, mh, lbl, 10.5, scale, FontRole::UiRegular, fg);
        }

        // Optional screen brightness slider when laptop backlight exists
        if let Some(br) = self.brightness {
            let by = p(136.0);
            draw_text_centered_v(
                surf,
                engine,
                pad,
                by,
                p(18.0),
                w - pad,
                "Screen brightness",
                11.0,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
            let row_y = by + p(20.0);
            let row_h = p(26.0);
            let pct_w = p(38.0);
            let tr_w = (w - pad * 2 - pct_w - p(6.0)).max(p(40.0));
            self.bright_track = [pad, row_y, tr_w, row_h];
            let lh = p(3.0).max(2);
            let ly = row_y + (row_h - lh) / 2;
            surf.fill_rect(pad, ly, tr_w, lh, pal.border);
            let fill_w = ((tr_w as f32) * (br.min(100) as f32 / 100.0)).round() as i32;
            if fill_w > 0 {
                surf.fill_rect(pad, ly, fill_w, lh, pal.accent);
            }
            let kw = p(8.0).max(6);
            let kh = p(16.0).max(12);
            let kx = (pad + fill_w - kw / 2).clamp(pad, pad + tr_w - kw);
            let ky = row_y + (row_h - kh) / 2;
            draw_rounded_tile(surf, kx, ky, kw, kh, p(3.0) as f32, pal.accent, None);
            let bs = format!("{br}%");
            draw_text_centered_hv(surf, engine, w - pad - pct_w, row_y, pct_w, row_h, &bs, 11.5, scale, FontRole::UiRegular, pal.text);
        } else {
            self.bright_track = [0; 4];
        }

        // Footer link
        let foot_y = h - p(34.0);
        surf.fill_rect(bdr, foot_y, w - bdr * 2, bdr, pal.border);
        let set_r = [pad, foot_y + p(3.0), w - pad * 2, p(28.0)];
        self.settings_rect = set_r;
        if self.hover_item == 4 {
            surf.fill_rect(set_r[0], set_r[1], set_r[2], set_r[3], pal.hover);
        }
        draw_text_centered_v(
            surf,
            engine,
            set_r[0] + p(4.0),
            set_r[1],
            set_r[3],
            set_r[0] + set_r[2],
            "Battery settings",
            11.5,
            scale,
            FontRole::UiRegular,
            pal.accent,
        );
        0
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        info: &crate::battery::BatteryInfo,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let Some((win, gc)) = self.win else { return };
        let old_rect = self.rect;
        let (w, h) = self.compute_size(scale, ui_style);
        let p = |l: f32| (l * scale).round() as i32;
        let (x, y) = anchor_popup_pos_styled(
            self.anchor_root,
            w,
            h,
            self.anchor_edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        self.rect = [x, y, w, h];
        let shape_r = self.render_pixels(conn, engine, info, scale, mode, flyout_bg, accent, ui_style);
        if self.rect != old_rect {
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(self.rect[0])
                    .y(self.rect[1])
                    .width(self.rect[2] as u32)
                    .height(self.rect[3] as u32)
                    .stack_mode(StackMode::ABOVE),
            );
        }
        if (shape_r > 0 || self.shaped_radius > 0)
            && (old_rect[2] != self.rect[2] || old_rect[3] != self.rect[3] || shape_r != self.shaped_radius)
        {
            apply_popup_shape(conn, win, self.rect[2], self.rect[3], shape_r);
            self.shaped_radius = shape_r;
        }
        if let Some(ref surf) = self.surf {
            let _ = surf.present(conn, win, gc, depth);
        }
        let _ = conn.flush();
    }

    pub fn brightness_for_x(&self, mx: i32) -> u8 {
        let [tx, _, tw, _] = self.bright_track;
        if tw <= 0 {
            return 50;
        }
        let frac = ((mx - tx) as f32 / tw as f32).clamp(0.0, 1.0);
        (frac * 100.0).round() as u8
    }

    pub fn handle_motion(&mut self, mx: i32, my: i32) -> (bool, Option<u8>) {
        if self.dragging_bright && self.bright_track[2] > 0 {
            let b = self.brightness_for_x(mx);
            self.brightness = Some(b);
            return (true, Some(b));
        }
        let hit = |r: [i32; 4]| r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        let nh = if hit(self.mode_rects[0]) {
            1
        } else if hit(self.mode_rects[1]) {
            2
        } else if hit(self.mode_rects[2]) {
            3
        } else if hit(self.settings_rect) {
            4
        } else {
            0
        };
        if nh != self.hover_item {
            self.hover_item = nh;
            return (true, None);
        }
        (false, None)
    }

    pub fn handle_click(&mut self, mx: i32, my: i32) -> BatteryFlyoutHit {
        let hit = |r: [i32; 4]| r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        if hit(self.mode_rects[0]) {
            self.active_profile = "power-saver".into();
            BatteryFlyoutHit::SetProfile("power-saver")
        } else if hit(self.mode_rects[1]) {
            self.active_profile = "balanced".into();
            BatteryFlyoutHit::SetProfile("balanced")
        } else if hit(self.mode_rects[2]) {
            self.active_profile = "performance".into();
            BatteryFlyoutHit::SetProfile("performance")
        } else if hit(self.bright_track) {
            self.dragging_bright = true;
            let b = self.brightness_for_x(mx);
            self.brightness = Some(b);
            BatteryFlyoutHit::SetBrightness(b)
        } else if hit(self.settings_rect) {
            BatteryFlyoutHit::OpenSettings
        } else {
            BatteryFlyoutHit::None
        }
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.dragging_bright = false;
        self.hover_item = 0;
        self.rect = [0; 4];
        self.shaped_radius = 0;
    }
}

// ---------------------------------------------------------------------------
// 7. Removable Drives / Safely Remove Hardware Flyout (`drives.py` parity)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrivesFlyoutHit {
    None,
    Eject(usize),
}

pub struct DrivesFlyoutPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub rect: [i32; 4],
    pub drives: Vec<crate::drives::RemovableDrive>,
    eject_rects: Vec<[i32; 4]>,
    hover_idx: Option<usize>,
    anchor_root: [i32; 4],
    anchor_edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    shaped_radius: i32,
}

impl DrivesFlyoutPopup {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            rect: [0; 4],
            drives: Vec::new(),
            eject_rects: Vec::new(),
            hover_idx: None,
            anchor_root: [0; 4],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 1080,
            shaped_radius: 0,
        }
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    fn compute_size(&self, scale: f32) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        let w = p(336.0);
        let header_h = p(38.0);
        let row_h = p(60.0);
        let rows = self.drives.len().max(1) as i32;
        let h = (header_h + rows * row_h + p(14.0)).min(p(420.0));
        (w, h)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        drives: Vec<crate::drives::RemovableDrive>,
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        self.drives = drives;
        let p = |l: f32| (l * scale).round() as i32;
        let scr = &conn.setup().roots[screen_num];
        self.anchor_root = anchor_root;
        self.anchor_edge = edge;
        self.scr_w = scr.width_in_pixels as i32;
        self.scr_h = scr.height_in_pixels as i32;
        let (w, h) = self.compute_size(scale);
        let (x, y) = anchor_popup_pos_styled(
            anchor_root,
            w,
            h,
            edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        let was_mapped = self.visible();
        let old_rect = self.rect;
        self.rect = [x, y, w, h];

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::LEAVE_WINDOW
                    | flyout_key_events(),
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        let shape_r = self.render_pixels(conn, engine, scale, mode, flyout_bg, accent, ui_style);
        if let Some((win, gc)) = self.win {
            if !was_mapped || old_rect != self.rect {
                let _ = conn.configure_window(
                    win,
                    &ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(w as u32)
                        .height(h as u32)
                        .stack_mode(StackMode::ABOVE),
                );
            }
            if (shape_r > 0 || self.shaped_radius > 0)
                && (!was_mapped || old_rect[2] != w || old_rect[3] != h || shape_r != self.shaped_radius)
            {
                apply_popup_shape(conn, win, w, h, shape_r);
                self.shaped_radius = shape_r;
            }
            if !was_mapped {
                let _ = conn.map_window(win);
            }
            if let Some(ref surf) = self.surf {
                let _ = surf.present(conn, win, gc, depth);
            }
            let _ = conn.flush();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        if !self.visible() {
            return;
        }
        let _ = self.render_pixels(conn, engine, scale, mode, flyout_bg, accent, ui_style);
        if let Some((win, gc)) = self.win {
            if let Some(ref surf) = self.surf {
                let _ = surf.present(conn, win, gc, depth);
            }
            let _ = conn.flush();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pixels(
        &mut self,
        conn: &RustConnection,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) -> i32 {
        let w = self.rect[2].max(1);
        let h = self.rect[3].max(1);
        let Some(ref mut surf) = self.surf else {
            return 0;
        };
        surf.ensure_size(conn, w as u32, h as u32);
        let p = |l: f32| (l * scale).round() as i32;
        let dark = mode == ThemeMode::Dark;
        let is_modern = ui_style.is_modern();
        let bg = flyout_bg.unwrap_or(if dark { (0x1f, 0x1f, 0x1f) } else { (0xf3, 0xf3, 0xf3) });
        let border = if dark { (0x3a, 0x3a, 0x3a) } else { (0xcc, 0xcc, 0xcc) };
        let fg = if dark { (0xff, 0xff, 0xff) } else { (0x11, 0x11, 0x11) };
        let sub = if dark { (0xaa, 0xaa, 0xaa) } else { (0x55, 0x55, 0x55) };
        let card_bg = if dark { (0x29, 0x29, 0x29) } else { (0xff, 0xff, 0xff) };
        let btn_bg = if dark { (0x38, 0x38, 0x38) } else { (0xe4, 0xe4, 0xe4) };
        let btn_hover = theme::ensure_visible_on_bg(accent, card_bg, 3.5);

        let bdr = p(1.0).max(1);
        let shape_r = if is_modern {
            let tok = modern_tokens_for(mode, accent);
            draw_modern_flyout_frame(surf, w, h, scale, &tok, flyout_bg, None, bdr)
        } else {
            surf.fill_rect(0, 0, w, h, bg);
            surf.stroke_rect(0, 0, w, h, bdr, border);
            0
        };

        let pad = p(14.0);
        draw_text_centered_v(
            surf,
            engine,
            pad,
            p(4.0),
            p(32.0),
            w - pad,
            "Safely Remove Hardware",
            12.0,
            scale,
            FontRole::UiBold,
            fg,
        );
        surf.fill_rect(pad, p(37.0), w - pad * 2, bdr, border);

        self.eject_rects.clear();
        if self.drives.is_empty() {
            draw_text_centered_v(
                surf,
                engine,
                pad,
                p(44.0),
                p(40.0),
                w - pad,
                "No removable drives connected",
                11.0,
                scale,
                FontRole::UiRegular,
                sub,
            );
            return shape_r;
        }

        let row_h = p(54.0);
        let gap = p(6.0);
        let mut cy = p(44.0);
        for (idx, d) in self.drives.iter().enumerate() {
            let rx = pad;
            let rw = w - pad * 2;
            if is_modern {
                draw_rounded_tile(surf, rx, cy, rw, row_h, p(6.0) as f32, card_bg, Some(border));
            } else {
                surf.fill_rect(rx, cy, rw, row_h, card_bg);
                surf.stroke_rect(rx, cy, rw, row_h, bdr, border);
            }

            let btn_w = p(68.0);
            let btn_h = p(28.0);
            let bx = rx + rw - btn_w - p(10.0);
            let by = cy + (row_h - btn_h) / 2;
            let btn_rect = [bx, by, btn_w, btn_h];
            self.eject_rects.push(btn_rect);

            let hovered = self.hover_idx == Some(idx);
            let bfill = if hovered { btn_hover } else { btn_bg };
            let bfg = if hovered { theme::contrast_ink(bfill) } else { fg };
            if is_modern {
                draw_rounded_tile(surf, bx, by, btn_w, btn_h, p(4.0) as f32, bfill, None);
            } else {
                surf.fill_rect(bx, by, btn_w, btn_h, bfill);
            }
            draw_text_centered_hv(
                surf,
                engine,
                bx,
                by,
                btn_w,
                btn_h,
                "Eject",
                11.0,
                scale,
                FontRole::UiRegular,
                bfg,
            );

            let title = d.title();
            let parts_desc = d.places();

            let tx = rx + p(10.0);
            let tmax = bx - p(8.0);
            draw_text_centered_v(
                surf,
                engine,
                tx,
                cy + p(4.0),
                p(24.0),
                tmax,
                &title,
                11.5,
                scale,
                FontRole::UiRegular,
                fg,
            );
            draw_text_centered_v(
                surf,
                engine,
                tx,
                cy + p(27.0),
                p(22.0),
                tmax,
                &parts_desc,
                10.0,
                scale,
                FontRole::UiRegular,
                sub,
            );
            cy += row_h + gap;
        }
        shape_r
    }

    pub fn handle_motion(&mut self, mx: i32, my: i32) -> bool {
        let hit = self.eject_rects.iter().position(|r| {
            r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3]
        });
        if hit != self.hover_idx {
            self.hover_idx = hit;
            return true;
        }
        false
    }

    pub fn handle_click(&self, mx: i32, my: i32) -> DrivesFlyoutHit {
        if let Some(idx) = self.eject_rects.iter().position(|r| {
            r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3]
        }) {
            DrivesFlyoutHit::Eject(idx)
        } else {
            DrivesFlyoutHit::None
        }
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.hover_idx = None;
        self.eject_rects.clear();
        self.rect = [0; 4];
        self.shaped_radius = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dual_mode_floating_inset_anchor_positions() {
        // Bottom taskbar at y=2080 on 3840x2160 (200% HiDPI, scale=2.0)
        let anchor = [3600, 2080, 156, 80];
        let (cx, cy) = anchor_popup_pos_styled(
            anchor,
            656,
            800,
            BarEdge::Bottom,
            3840,
            2160,
            4,
            2.0,
            UiStyle::Classic,
        );
        // Classic: 4px screen edge clamp, classic_gap = 4px
        assert_eq!(cx, 3840 - 656 - 4);
        assert_eq!(cy, 2080 - 800 - 4);

        let (mx, my) = anchor_popup_pos_styled(
            anchor,
            656,
            800,
            BarEdge::Bottom,
            3840,
            2160,
            4,
            2.0,
            UiStyle::Modern,
        );
        // Modern: 6 lpx * 2.0 = 12px floating gap from taskbar & screen edge
        assert_eq!(mx, 3840 - 656 - 12);
        assert_eq!(my, 2080 - 800 - 12);
    }

    #[test]
    fn test_modern_tokens_radii_and_flyout_sizes() {
        let dark = modern_tokens_for(ThemeMode::Dark, (0x00, 0x00, 0x00));
        assert_eq!(dark.r_window, 14);
        assert_eq!(dark.r_card, 12);
        assert_eq!(dark.r_tile, 10);
        assert_eq!(dark.r_pill, 999);
        // Near-black accent auto-lifts on dark surface
        assert_eq!(dark.accent, (76, 194, 255));

        let light = modern_tokens_for(ThemeMode::Light, (0x00, 0x78, 0xd7));
        assert!(light.is_light);
        assert_eq!(light.card, (0xff, 0xff, 0xff));

        let clk = ClockFlyoutPopup::new();
        assert_eq!(clk.compute_size(None, 1.0, UiStyle::Classic), (328, 432));
        assert_eq!(clk.compute_size(None, 1.0, UiStyle::Modern), (328, 448));

        let vol = VolumeFlyoutPopup::new();
        assert_eq!(vol.compute_size(1.0, UiStyle::Classic), (330, 108));
        assert_eq!(vol.compute_size(1.0, UiStyle::Modern), (340, 130));

        let bat = BatteryFlyoutPopup::new();
        assert_eq!(bat.compute_size(1.0, UiStyle::Classic), (312, 176));
        assert_eq!(bat.compute_size(1.0, UiStyle::Modern), (324, 192));
    }

    // ---- volume flyout ----

    fn sample_mixer(apps: usize) -> VolumeFlyoutPopup {
        let sinks = serde_json::json!([
            {"index": 1, "name": "out.speakers", "description": "Speakers"},
            {"index": 2, "name": "out.headphones", "description": "Headphones"},
            {"index": 3, "name": "out.display", "description": "Display Audio Digital Stereo Output"},
        ]);
        let inputs: Vec<serde_json::Value> = (0..apps)
            .map(|i| {
                // Rows 0 and 2 belong to the same app.
                let app = ["browser", "voice-app", "browser", "player", "game", "radio"][i % 6];
                serde_json::json!({
                    "index": 40 + i, "sink": 1, "mute": i == 1,
                    "volume": {"front-left": {"value_percent": format!("{}%", 80 - i)},
                               "front-right": {"value_percent": "20%"}},
                    "properties": {
                        "application.name": format!("Sample {app}"),
                        "application.process.binary": app,
                        "application.process.id": "4242",
                        "application.icon_name": "sample-icon",
                    },
                })
            })
            .collect();
        let routes = Routes::from([("voice-app".to_string(), "out.headphones".to_string())]);
        let (sinks, streams) = parse_mixer(&sinks, &inputs.into(), "out.speakers", &routes);
        let mut vol = VolumeFlyoutPopup::new();
        vol.sinks = sinks;
        vol.streams = streams;
        vol
    }

    fn lay(vol: &mut VolumeFlyoutPopup, scale: f32, style: UiStyle) -> (i32, i32) {
        let (w, h) = vol.compute_size(scale, style);
        vol.rect = [0, 0, w, h];
        vol.layout(w, h, scale, style);
        (w, h)
    }

    fn mid(r: [i32; 4]) -> (i32, i32) {
        (r[0] + r[2] / 2, r[1] + r[3] / 2)
    }

    #[test]
    fn test_parse_mixer_streams_and_routes() {
        let vol = sample_mixer(9);
        assert_eq!((vol.sinks.len(), vol.streams.len()), (3, MAX_APP_ROWS));
        let st = &vol.streams[1];
        assert_eq!((st.index, st.key.as_str(), st.name.as_str()), (41, "voice-app", "Sample voice-app"));
        assert_eq!((st.level, st.muted, st.pid, st.sink), (79, true, 4242, Some(1)));
        assert_eq!(st.route.as_deref(), Some("out.headphones"));
        assert_eq!(vol.output_label(st), "Headphones");
        assert_eq!(vol.output_label(&vol.streams[0]), "Default");
        let mut gone = st.clone();
        gone.route = Some("out.unplugged".into());
        assert_eq!(vol.output_label(&gone), "Default");
        gone.sink = Some(3);
        assert!(vol.output_label(&gone).starts_with("Display Audio"));
        let null = serde_json::Value::Null;
        let (s, i) = parse_mixer(&null, &null, "", &Routes::new());
        assert!(s.is_empty() && i.is_empty());
    }

    #[test]
    fn test_volume_flyout_apps_on_top_master_above_footer() {
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for scale in [1.0, 1.25, 1.5, 2.0] {
                for apps in [0usize, 1, 3, 6] {
                    let mut vol = sample_mixer(apps);
                    let (w, h) = lay(&mut vol, scale, style);
                    let ctx = format!("{style:?} {scale} {apps}");
                    let mut y = 0;
                    for st in &vol.streams {
                        assert!(st.output_rect[1] >= y, "{ctx}");
                        assert!(st.output_rect[1] + st.output_rect[3] <= st.mute_rect[1], "{ctx}");
                        assert!(st.mute_rect[0] + st.mute_rect[2] < st.track_rect[0], "{ctx}");
                        y = st.track_rect[1] + st.track_rect[3];
                    }
                    if apps > 0 {
                        assert!(y < vol.sep_y && vol.sep_y < vol.header_rect[1], "{ctx}");
                    }
                    assert!(y < vol.header_rect[1], "{ctx}");
                    assert!(vol.header_rect[1] + vol.header_rect[3] <= vol.track_rect[1], "{ctx}");
                    assert!(vol.track_rect[1] + vol.track_rect[3] <= vol.mixer_rect[1], "{ctx}");
                    assert!(vol.mixer_rect[1] + vol.mixer_rect[3] <= h, "{ctx}");
                    assert!(vol.mixer_rect[0] + vol.mixer_rect[2] <= w, "{ctx}");

                    // The master block sits where it sits without apps, counted from the bottom.
                    let mut bare = sample_mixer(0);
                    let (_, bh) = lay(&mut bare, scale, style);
                    assert_eq!(h - vol.track_rect[1], bh - bare.track_rect[1], "{ctx}");
                    assert_eq!(h - vol.mixer_rect[1], bh - bare.mixer_rect[1], "{ctx}");
                }
            }
        }
    }

    #[test]
    fn test_volume_flyout_hits_follow_the_layout() {
        for style in [UiStyle::Classic, UiStyle::Modern] {
            let mut vol = sample_mixer(3);
            lay(&mut vol, 2.0, style);

            let (x, y) = mid(vol.mute_rect);
            assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::ToggleMute));
            assert_eq!(vol.hover_at(x, y), VolumeHover::Mute);
            let (x, y) = mid(vol.mixer_rect);
            assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::OpenMixer));
            let (x, y) = mid(vol.track_rect);
            assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::SetLevel(50)));
            assert_eq!(vol.handle_motion(vol.track_rect[0] + vol.track_rect[2], 0).1, Some(100));
            vol.dragging_slider = false;
            assert!(!vol.handle_wheel(x, y, 1, 5), "wheel on the master row means the master");

            let (x, y) = mid(vol.header_rect);
            assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::SwitchSink));
            assert!(vol.sinks[1].is_default);

            for i in 0..3 {
                let (x, y) = mid(vol.streams[i].mute_rect);
                let was = vol.streams[i].muted;
                assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::StreamChanged));
                assert_eq!(vol.streams[i].muted, !was);
                assert_eq!(vol.hover_at(x, y), VolumeHover::StreamMute(i));

                let (x, y) = mid(vol.streams[i].track_rect);
                vol.handle_click(x, y);
                assert_eq!((vol.dragging_stream, vol.streams[i].level), (Some(i), 50));
                assert!(vol.handle_motion(0, 0).0);
                assert_eq!(vol.streams[i].level, 0);
                vol.dragging_stream = None;
                assert!(vol.handle_wheel(x, y, 1, 5));
                assert_eq!(vol.streams[i].level, 5);
            }
        }
    }

    #[test]
    fn test_volume_flyout_output_list_picks_for_every_stream_of_the_app() {
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for (apps, scale) in [(1usize, 1.0), (3, 2.0)] {
                let mut vol = sample_mixer(apps);
                let (w, h) = lay(&mut vol, scale, style);
                let (x, y) = mid(vol.streams[0].output_rect);
                assert_eq!(vol.hover_at(x, y), VolumeHover::Output(0));
                vol.handle_click(x, y);
                lay(&mut vol, scale, style);
                let menu = vol.menu.as_ref().expect("list open");
                assert_eq!(menu.rows.len(), 4);
                let [mx, my, mw, mh] = menu.rect;
                assert!(mx >= 0 && my >= 0 && mx + mw <= w && my + mh <= h);

                let (x, y) = mid(menu.rows[2].0);
                assert_eq!(vol.hover_at(x, y), VolumeHover::Option(2));
                assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::StreamChanged));
                assert!(vol.menu.is_none());
                for st in vol.streams.iter().filter(|s| s.key == "browser") {
                    assert_eq!((st.route.as_deref(), st.sink), (Some("out.headphones"), Some(2)));
                }

                // Back to the default output
                let (x, y) = mid(vol.streams[0].output_rect);
                vol.handle_click(x, y);
                lay(&mut vol, scale, style);
                let (x, y) = mid(vol.menu.as_ref().unwrap().rows[0].0);
                vol.handle_click(x, y);
                assert_eq!((vol.streams[0].route.clone(), vol.streams[0].sink), (None, Some(1)));

                // A click beside the open list only closes it
                let (x, y) = mid(vol.streams[0].output_rect);
                vol.handle_click(x, y);
                lay(&mut vol, scale, style);
                assert!(matches!(vol.handle_click(0, 0), VolumeFlyoutHit::StreamChanged));
                assert!(vol.menu.is_none());
            }
        }
    }

    #[test]
    fn test_volume_flyout_long_output_list_scrolls() {
        let mut vol = sample_mixer(1);
        for i in 4..24 {
            vol.sinks.push(AudioSinkEntry {
                index: i,
                name: format!("out.{i}"),
                desc: format!("Output {i}"),
                is_default: false,
            });
        }
        lay(&mut vol, 1.0, UiStyle::Classic);
        let (x, y) = mid(vol.streams[0].output_rect);
        vol.handle_click(x, y);
        let (_, h) = lay(&mut vol, 1.0, UiStyle::Classic);
        for _ in 0..60 {
            assert!(vol.handle_wheel(x, y, -1, 5));
            lay(&mut vol, 1.0, UiStyle::Classic);
        }
        let menu = vol.menu.as_ref().unwrap();
        assert_eq!(menu.rows.last().unwrap().1, vol.sinks.len());
        assert!(menu.rect[1] + menu.rect[3] <= h);
        assert_eq!(vol.streams[0].level, 80, "the wheel over the list must not change the volume");
    }

    #[test]
    fn test_volume_flyout_draws_app_icon_and_mute_mark() {
        let render = |style: UiStyle, mode: ThemeMode, muted: bool, open: bool| {
            let mut vol = sample_mixer(3);
            for st in &mut vol.streams {
                st.muted = muted;
                st.icon = Some(IconRgba { w: 40, h: 40, rgba: [0, 200, 80, 255].repeat(1600) });
            }
            let (w, h) = vol.compute_size(2.0, style);
            vol.rect = [0, 0, w, h];
            if open {
                vol.menu = Some(OutputMenu { stream: 0, scroll: 0, rect: [0; 4], rows: Vec::new() });
            }
            let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
            let mut eng = TextEngine::new(None);
            vol.draw(&mut surf, &mut eng, 65, false, 2.0, mode, None, (0x00, 0x78, 0xd7), style);
            // Look at the pictures with NFUA_TEST_SHOTS=<folder>.
            if let Some(dir) = std::env::var_os("NFUA_TEST_SHOTS") {
                let f = format!("volume-{style:?}-{mode:?}-muted{muted}-open{open}.png");
                surf.save_png(&std::path::Path::new(&dir).join(f)).unwrap();
            }
            let [x, y, mw, mh] = vol.streams[0].mute_rect;
            let px = |x: i32, y: i32| {
                let o = ((y * w + x) * 4) as usize;
                let b = &surf.pixels()[o..o + 3];
                (b[2], b[1], b[0])
            };
            (px(x + mw / 2, y + mh / 2), px(x + mw / 2 + 12, y + mh / 2 - 12))
        };
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                let green = (0, 200, 80);
                assert_eq!(render(style, mode, false, false), (green, green));
                let (slash, dimmed) = render(style, mode, true, false);
                assert!(slash.0 > 180 && slash.1 < 120, "red slash, got {slash:?}");
                assert_ne!(dimmed, green);
                render(style, mode, false, true);
            }
        }
    }

    #[test]
    fn test_volume_flyout_bt_stereo_lock_and_device_batteries_layout_and_click() {
        for style in [UiStyle::Classic, UiStyle::Modern] {
            let mut vol = sample_mixer(1);
            // Without BT sink or device batteries, extra rows stay hidden.
            let (_, base_h) = lay(&mut vol, 2.0, style);
            assert!(!vol.has_bluetooth_sink());
            assert_eq!(vol.bt_lock_rect, [0; 4]);
            assert_eq!(vol.dev_bat_rect, [0; 4]);

            // Add Bluetooth sink + DualSense controller battery.
            vol.sinks.push(AudioSinkEntry {
                index: 9,
                name: "bluez_output.AA_BB_CC.a2dp-sink".into(),
                desc: "WH-1000XM5".into(),
                is_default: false,
            });
            vol.set_device_batteries(vec![DeviceBattery {
                name: "DualSense Wireless Controller".into(),
                percent: 85,
                status: "Discharging".into(),
            }]);

            let (w, h) = lay(&mut vol, 2.0, style);
            assert!(vol.has_bluetooth_sink());
            assert!(h > base_h, "flyout must expand cleanly for BT lock + peripheral battery");
            assert!(vol.dev_bat_rect[3] > 0);
            assert!(vol.bt_lock_rect[3] > 0);
            assert!(vol.track_rect[1] + vol.track_rect[3] <= vol.dev_bat_rect[1]);
            assert!(vol.dev_bat_rect[1] + vol.dev_bat_rect[3] <= vol.bt_lock_rect[1] + 4);
            assert!(vol.bt_lock_rect[1] + vol.bt_lock_rect[3] <= vol.mixer_rect[1]);

            let (bx, by) = mid(vol.bt_lock_rect);
            assert_eq!(vol.hover_at(bx, by), VolumeHover::BtStereoLock);
            assert!(!vol.bt_stereo_lock);
            assert!(matches!(vol.handle_click(bx, by), VolumeFlyoutHit::ToggleBtStereoLock));
            assert!(vol.bt_stereo_lock);

            // Render both Dark & Light modes cleanly without panic.
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                let mut eng = TextEngine::new(None);
                vol.draw(&mut surf, &mut eng, 70, false, 2.0, mode, None, (0x00, 0x78, 0xd7), style);
            }
        }
    }
}
