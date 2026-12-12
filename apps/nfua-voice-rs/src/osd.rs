//! Native X11 MIT-SHM Voice Commands status pill HUD mirroring `nfua-voice/osd.py`.
//!
//! Reads one command per line from stdin:
//!   `listening`, `working`, `ok TEXT`, `fail TEXT`, `ask TEXT`, `hide`, `quit`
//!
//! Compositor-off safe: uses 24-bit TrueColor MIT-SHM + X11 `SHAPE` rounded-rect clip
//! (6 px logical radius), never takes focus, drops SHM pixels when hidden, and honors
//! EOF-after-result timer semantics (stays visible until its result timer finishes).

use crate::wire;
use nfua_common_rs::shm_surface::{self, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme;
use nfua_common_rs::x11::{self, Rect};
use std::io::{self, BufRead};
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt, SK, SO};
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, EventMask, Rectangle, StackMode,
};
use x11rb::rust_connection::RustConnection;

const PILL_BG: (u8, u8, u8) = (28, 28, 28);
const PILL_BORDER: (u8, u8, u8) = (69, 69, 69);
const TEXT_FG: (u8, u8, u8) = (255, 255, 255);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillState {
    Listening,
    Working,
    Ok,
    Fail,
    Ask,
}

impl PillState {
    pub fn from_word(w: &str) -> Option<Self> {
        match w {
            "listening" => Some(Self::Listening),
            "working" => Some(Self::Working),
            "ok" => Some(Self::Ok),
            "fail" => Some(Self::Fail),
            "ask" => Some(Self::Ask),
            _ => None,
        }
    }

    pub fn color(self) -> (u8, u8, u8) {
        match self {
            Self::Listening => (0xE8, 0x11, 0x23),
            Self::Working => (0x4C, 0xC2, 0xFF),
            Self::Ok => (0x6C, 0xCB, 0x5F),
            Self::Fail => (0xFF, 0xB9, 0x00),
            Self::Ask => (0x4C, 0xC2, 0xFF),
        }
    }

    pub fn default_text(self) -> &'static str {
        match self {
            Self::Listening => "Listening…  say a command  (Menu: done)",
            Self::Working => "Working…",
            Self::Ok | Self::Fail | Self::Ask => "",
        }
    }

    pub fn hide_ms(self) -> u64 {
        match self {
            Self::Listening | Self::Working => 0,
            Self::Ok => 3000,
            Self::Fail => 4000,
            Self::Ask => 8000,
        }
    }
}

fn truncate_pill_text(text: &str) -> String {
    if text.chars().count() > 90 {
        let mut s: String = text.chars().take(89).collect();
        s.push('…');
        s
    } else {
        text.to_string()
    }
}

/// Apply an X11 `SHAPE` rounded-rect clip mask so uncomposited X11 never shows black corners.
fn apply_rounded_shape(conn: &RustConnection, win: u32, w: u32, h: u32, radius: i32) {
    let r = radius.min((w as i32) / 2).min((h as i32) / 2).max(0);
    if r == 0 {
        let rect = Rectangle {
            x: 0,
            y: 0,
            width: w as u16,
            height: h as u16,
        };
        let _ = conn.shape_rectangles(SO::SET, SK::BOUNDING, x11rb::protocol::xproto::ClipOrdering::UNSORTED, win, 0, 0, &[rect]);
        return;
    }
    let mut rects = Vec::with_capacity(h as usize);
    let rf = r as f32;
    for y in 0..h as i32 {
        let inset = if y < r {
            let dy = rf - (y as f32 + 0.5);
            (rf - (rf * rf - dy * dy).max(0.0).sqrt()).ceil() as i32
        } else if y >= (h as i32) - r {
            let dy = (y as f32 + 0.5) - ((h as f32) - rf);
            (rf - (rf * rf - dy * dy).max(0.0).sqrt()).ceil() as i32
        } else {
            0
        };
        let x0 = inset.max(0);
        let rw = (w as i32 - 2 * x0).max(1);
        rects.push(Rectangle {
            x: x0 as i16,
            y: y as i16,
            width: rw as u16,
            height: 1,
        });
    }
    let _ = conn.shape_rectangles(
        SO::SET,
        SK::BOUNDING,
        x11rb::protocol::xproto::ClipOrdering::YX_BANDED,
        win,
        0,
        0,
        &rects,
    );
}

/// Draw rounded pill background + crisp border into `surf`.
fn draw_rounded_pill_box(
    surf: &mut ShmSurface,
    rect: (i32, i32, i32, i32),
    radius: i32,
    border: i32,
    bg: (u8, u8, u8),
    border_col: (u8, u8, u8),
) {
    let (x0, y0, w, h) = rect;
    let r = radius.min(w / 2).min(h / 2).max(0);
    let rf = r as f32;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();

    for ly in 0..h {
        let py = y0 + ly;
        if py < 0 || py >= bh {
            continue;
        }
        for lx in 0..w {
            let px = x0 + lx;
            if px < 0 || px >= bw {
                continue;
            }
            // Signed distance from rounded-rect outer edge
            let cx = if lx < r {
                rf - (lx as f32 + 0.5)
            } else if lx >= w - r {
                (lx as f32 + 0.5) - (w as f32 - rf)
            } else {
                0.0
            };
            let cy = if ly < r {
                rf - (ly as f32 + 0.5)
            } else if ly >= h - r {
                (ly as f32 + 0.5) - (h as f32 - rf)
            } else {
                0.0
            };
            let dist = if cx > 0.0 && cy > 0.0 {
                (cx * cx + cy * cy).sqrt() - rf
            } else {
                let edge_x = (lx as f32).min((w - 1 - lx) as f32);
                let edge_y = (ly as f32).min((h - 1 - ly) as f32);
                -edge_x.min(edge_y) - 0.5
            };
            if dist > 0.0 {
                continue;
            }
            let col = if dist >= -(border as f32) {
                border_col
            } else {
                bg
            };
            let off = ((py as usize) * stride + px as usize) * 4;
            buf[off] = col.2;
            buf[off + 1] = col.1;
            buf[off + 2] = col.0;
            buf[off + 3] = 255;
        }
    }
}

fn fill_circle(surf: &mut ShmSurface, cx: f32, cy: f32, radius: f32, rgb: (u8, u8, u8)) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let x0 = (cx - radius - 1.0).floor() as i32;
    let x1 = (cx + radius + 1.0).ceil() as i32;
    let y0 = (cy - radius - 1.0).floor() as i32;
    let y1 = (cy + radius + 1.0).ceil() as i32;
    let buf = surf.pixels_mut();
    for py in y0.max(0)..=y1.min(bh - 1) {
        for px in x0.max(0)..=x1.min(bw - 1) {
            let dx = px as f32 + 0.5 - cx;
            let dy = py as f32 + 0.5 - cy;
            let d = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let off = ((py as usize) * stride + px as usize) * 4;
            let au = (cov * 255.0).round() as u32;
            let inv = 255 - au;
            buf[off] = ((rgb.2 as u32 * au + buf[off] as u32 * inv + 127) / 255) as u8;
            buf[off + 1] = ((rgb.1 as u32 * au + buf[off + 1] as u32 * inv + 127) / 255) as u8;
            buf[off + 2] = ((rgb.0 as u32 * au + buf[off + 2] as u32 * inv + 127) / 255) as u8;
            buf[off + 3] = 255;
        }
    }
}

fn draw_thick_line(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
    rgb: (u8, u8, u8),
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let half = thickness * 0.5;
    let min_x = x0.min(x1) - half - 1.0;
    let max_x = x0.max(x1) + half + 1.0;
    let min_y = y0.min(y1) - half - 1.0;
    let max_y = y0.max(y1) + half + 1.0;
    let vx = x1 - x0;
    let vy = y1 - y0;
    let len2 = (vx * vx + vy * vy).max(1e-6);
    let buf = surf.pixels_mut();
    for py in (min_y.floor() as i32).max(0)..=(max_y.ceil() as i32).min(bh - 1) {
        for px in (min_x.floor() as i32).max(0)..=(max_x.ceil() as i32).min(bw - 1) {
            let fx = px as f32 + 0.5;
            let fy = py as f32 + 0.5;
            let t = (((fx - x0) * vx + (fy - y0) * vy) / len2).clamp(0.0, 1.0);
            let cx = x0 + t * vx;
            let cy = y0 + t * vy;
            let d = ((fx - cx) * (fx - cx) + (fy - cy) * (fy - cy)).sqrt();
            let cov = (half + 0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let off = ((py as usize) * stride + px as usize) * 4;
            let au = (cov * 255.0).round() as u32;
            let inv = 255 - au;
            buf[off] = ((rgb.2 as u32 * au + buf[off] as u32 * inv + 127) / 255) as u8;
            buf[off + 1] = ((rgb.1 as u32 * au + buf[off + 1] as u32 * inv + 127) / 255) as u8;
            buf[off + 2] = ((rgb.0 as u32 * au + buf[off + 2] as u32 * inv + 127) / 255) as u8;
            buf[off + 3] = 255;
        }
    }
}

/// Draw crisp vector state glyph inside `(ix, iy, icon_sz, icon_sz)` matching `osd.py` marks.
fn draw_state_icon(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    state: PillState,
    ix: i32,
    iy: i32,
    icon_sz: i32,
    scale: f32,
) {
    let col = state.color();
    let cx = ix as f32 + icon_sz as f32 * 0.5;
    let cy = iy as f32 + icon_sz as f32 * 0.5;
    let stroke = (1.6 * scale).max(1.5);

    match state {
        PillState::Listening => {
            // Crisp solid red dot (U+25CF)
            fill_circle(surf, cx, cy, 4.5 * scale, col);
        }
        PillState::Ok => {
            // Crisp green check mark (U+2713)
            let p0 = (ix as f32 + icon_sz as f32 * 0.18, iy as f32 + icon_sz as f32 * 0.54);
            let p1 = (ix as f32 + icon_sz as f32 * 0.42, iy as f32 + icon_sz as f32 * 0.78);
            let p2 = (ix as f32 + icon_sz as f32 * 0.84, iy as f32 + icon_sz as f32 * 0.24);
            draw_thick_line(surf, p0.0, p0.1, p1.0, p1.1, stroke, col);
            draw_thick_line(surf, p1.0, p1.1, p2.0, p2.1, stroke, col);
        }
        PillState::Fail => {
            // Crisp amber warning triangle (U+26A0) with exclamation mark
            let top = (cx, iy as f32 + icon_sz as f32 * 0.14);
            let bl = (ix as f32 + icon_sz as f32 * 0.10, iy as f32 + icon_sz as f32 * 0.86);
            let br = (ix as f32 + icon_sz as f32 * 0.90, iy as f32 + icon_sz as f32 * 0.86);
            draw_thick_line(surf, top.0, top.1, br.0, br.1, stroke * 0.85, col);
            draw_thick_line(surf, br.0, br.1, bl.0, bl.1, stroke * 0.85, col);
            draw_thick_line(surf, bl.0, bl.1, top.0, top.1, stroke * 0.85, col);
            draw_thick_line(
                surf,
                cx,
                iy as f32 + icon_sz as f32 * 0.37,
                cx,
                iy as f32 + icon_sz as f32 * 0.62,
                stroke * 0.85,
                col,
            );
            fill_circle(surf, cx, iy as f32 + icon_sz as f32 * 0.74, 0.9 * scale, col);
        }
        PillState::Working => {
            // Crisp blue hourglass
            let l = ix as f32 + icon_sz as f32 * 0.22;
            let r = ix as f32 + icon_sz as f32 * 0.78;
            let t = iy as f32 + icon_sz as f32 * 0.14;
            let b = iy as f32 + icon_sz as f32 * 0.86;
            draw_thick_line(surf, l, t, r, t, stroke * 0.9, col);
            draw_thick_line(surf, l, b, r, b, stroke * 0.9, col);
            draw_thick_line(surf, l, t, r, b, stroke * 0.8, col);
            draw_thick_line(surf, r, t, l, b, stroke * 0.8, col);
        }
        PillState::Ask => {
            let lay = text_eng.layout_line("?", 13.5, scale, FontRole::UiBold);
            let gx = ix + (icon_sz - lay.width_phys) / 2;
            let gy = iy + (icon_sz + lay.ascent_phys - lay.descent_phys) / 2;
            surf.draw_text(
                text_eng,
                gx,
                gy,
                ix + icon_sz + 4,
                "?",
                13.5,
                scale,
                FontRole::UiBold,
                col,
            );
        }
    }
}

/// Compute exact physical `(width, height)` for a pill frame.
pub fn measure_pill(text_eng: &mut TextEngine, label: &str, scale: f32) -> (u32, u32) {
    let pad_l = (14.0 * scale).round() as i32;
    let pad_r = (16.0 * scale).round() as i32;
    let pad_y = (8.0 * scale).round() as i32;
    let icon_sz = (16.0 * scale).round() as i32;
    let gap = (8.0 * scale).round() as i32;
    let lay = text_eng.layout_line(label, 13.3, scale, FontRole::UiRegular);
    let content_h = lay.line_height_phys.max(icon_sz);
    let w = (pad_l + icon_sz + gap + lay.width_phys + pad_r).max((80.0 * scale) as i32) as u32;
    let h = (pad_y * 2 + content_h).max((32.0 * scale) as i32) as u32;
    (w, h)
}

/// Paint one pill into `surf` at `origin` `(ox, oy)` with `size` `(w, h)`.
pub fn paint_pill_at(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    state: PillState,
    text: &str,
    origin: (i32, i32),
    size: (u32, u32),
    scale: f32,
) {
    let (ox, oy) = origin;
    let (w, h) = size;
    let radius = (6.0 * scale).round() as i32;
    let border = (1.0 * scale).round().max(1.0) as i32;
    draw_rounded_pill_box(
        surf,
        (ox, oy, w as i32, h as i32),
        radius,
        border,
        PILL_BG,
        PILL_BORDER,
    );

    let pad_l = (14.0 * scale).round() as i32;
    let icon_sz = (16.0 * scale).round() as i32;
    let gap = (8.0 * scale).round() as i32;
    let ix = ox + pad_l;
    let iy = oy + (h as i32 - icon_sz) / 2;
    draw_state_icon(surf, text_eng, state, ix, iy, icon_sz, scale);

    let label = if text.is_empty() {
        crate::i18n::pill_default_text(state).to_string()
    } else {
        truncate_pill_text(text)
    };
    let lay = text_eng.layout_line(&label, 13.3, scale, FontRole::UiRegular);
    let tx = ix + icon_sz + gap;
    let baseline = oy + (h as i32 + lay.ascent_phys - lay.descent_phys) / 2;
    surf.draw_text(
        text_eng,
        tx,
        baseline,
        ox + w as i32 - (8.0 * scale).round() as i32,
        &label,
        13.3,
        scale,
        FontRole::UiRegular,
        TEXT_FG,
    );
}

enum StdinMsg {
    Line(String),
    Eof,
    /// The pill needs a repaint (X `Expose`).
    Expose,
    /// The X server went away: nothing left to show.
    XGone,
}

/// Run the live X11 status pill reading state commands from stdin (exact match to `osd.py`).
pub fn run_osd() -> i32 {
    crate::i18n::reload();
    shm_surface::configure_glibc_allocator();
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("nfua-voice --osd: cannot connect to X11 display");
        return 1;
    };
    // Shared with the X event thread (RustConnection is thread-safe).
    let conn_arc = Arc::new(conn);
    let conn: &RustConnection = &conn_arc;
    let scale = shm_surface::detect_scale_strict(Some(conn), screen_num);
    let snap = theme::current_theme();
    let font_override = wire::env_var("FONT");
    let mut text_eng = match TextEngine::new(font_override.as_deref()) {
        Some(e) => e,
        None => {
            eprintln!("nfua-voice --osd: text engine unavailable");
            return 1;
        }
    };
    text_eng.set_mode(TextMode::from(snap.font_smoothing));

    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let full_rect = Rect {
        x: 0,
        y: 0,
        width: screen.width_in_pixels as i32,
        height: screen.height_in_pixels as i32,
    };

    let Ok((win, gc)) = shm_surface::create_popup_window(
        conn,
        screen_num,
        0,
        0,
        200,
        40,
        EventMask::EXPOSURE,
    ) else {
        return 1;
    };
    let has_shape = shape::query_version(conn)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();

    let mut surf = ShmSurface::new(conn);
    let (tx, rx) = mpsc::channel::<StdinMsg>();
    let stdin_tx = tx.clone();
    thread::spawn(move || {
        let tx = stdin_tx;
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if tx.send(StdinMsg::Line(l)).is_err() {
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(StdinMsg::Eof);
    });

    let mut visible = false;
    let mut cur_state: Option<(PillState, String)> = None;
    let mut hide_at: Option<Instant> = None;
    let mut stdin_eof = false;

    // X events arrive on their own thread, so the main loop can block until the next
    // message or the hide deadline: zero wakeups while the pill is idle.
    {
        let xc = Arc::clone(&conn_arc);
        let xtx = tx.clone();
        thread::spawn(move || loop {
            match xc.wait_for_event() {
                Ok(x11rb::protocol::Event::Expose(_)) => {
                    if xtx.send(StdinMsg::Expose).is_err() {
                        return;
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    let _ = xtx.send(StdinMsg::XGone);
                    return;
                }
            }
        });
    }
    drop(tx);

    loop {
        // 1. Hide timer, then sleep until the next message or the hide deadline.
        let msg = match hide_at {
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    hide_at = None;
                    visible = false;
                    let _ = conn.unmap_window(win);
                    let _ = conn.flush();
                    surf.release(conn);
                    shm_surface::trim_heap();
                    if stdin_eof {
                        break;
                    }
                    continue;
                }
                rx.recv_timeout(deadline - now)
            }
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };

        match msg {
            Ok(StdinMsg::XGone) => break,
            Ok(StdinMsg::Expose) => {
                if visible {
                    let _ = surf.present(conn, win, gc, depth);
                }
            }
            Ok(StdinMsg::Eof) => {
                stdin_eof = true;
                if !(visible && hide_at.is_some()) {
                    break;
                }
            }
            Ok(StdinMsg::Line(raw)) => {
                crate::i18n::reload();
                let line = raw.trim();
                if line == "quit" {
                    break;
                }
                let (word, rest) = match line.split_once(' ') {
                    Some((w, r)) => (w, r.trim()),
                    None => (line, ""),
                };
                hide_at = None;
                let Some(state) = PillState::from_word(word) else {
                    if visible {
                        visible = false;
                        let _ = conn.unmap_window(win);
                        let _ = conn.flush();
                        surf.release(conn);
                    }
                    continue;
                };
                let label = if rest.is_empty() {
                    crate::i18n::pill_default_text(state).to_string()
                } else {
                    truncate_pill_text(&crate::i18n::translate_osd_label(rest))
                };
                let (pw, ph) = measure_pill(&mut text_eng, &label, scale);
                let wa = x11::workarea(conn, root, full_rect);
                let px = wa.x + (wa.width - pw as i32) / 2;
                let py = wa.y + (14.0 * scale).round() as i32;

                let _ = conn.configure_window(
                    win,
                    &ConfigureWindowAux::new()
                        .x(px)
                        .y(py)
                        .width(pw)
                        .height(ph)
                        .stack_mode(StackMode::ABOVE),
                );
                if has_shape {
                    apply_rounded_shape(conn, win, pw, ph, (6.0 * scale).round() as i32);
                }
                surf.ensure_size(conn, pw, ph);
                surf.clear(PILL_BG);
                paint_pill_at(&mut surf, &mut text_eng, state, &label, (0, 0), (pw, ph), scale);
                if !visible {
                    let _ = conn.map_window(win);
                    visible = true;
                }
                let _ = surf.present(conn, win, gc, depth);
                cur_state = Some((state, label));
                let ms = state.hide_ms();
                if ms > 0 {
                    hide_at = Some(Instant::now() + Duration::from_millis(ms));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stdin_eof = true;
                if !(visible && hide_at.is_some()) {
                    break;
                }
            }
        }
    }

    let _ = cur_state;
    surf.release(conn);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    0
}

/// Render a 200% HiDPI proof PNG of the 5 pill states stacked cleanly (matching `shots/pill-states.png`).
pub fn render_pill_proof_sheet(out_path: &Path) -> Result<(), String> {
    crate::i18n::reload();
    let (conn, screen_num) =
        RustConnection::connect(None).map_err(|e| format!("X11 connect: {e}"))?;
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let snap = theme::current_theme();
    let mut text_eng = TextEngine::new(wire::env_var("FONT").as_deref())
        .ok_or_else(|| "text engine unavailable".to_string())?;
    text_eng.set_mode(TextMode::from(snap.font_smoothing));

    let samples: &[(PillState, &str)] = &[
        (PillState::Listening, ""),
        (PillState::Working, ""),
        (PillState::Ok, "\"Open Paint\"  Opening Paint"),
        (PillState::Fail, "\"Close Notepad\"  Notepad isn't open"),
        (
            PillState::Ask,
            "\"Next trek\"  Did you mean \"Next track\"? Press Menu to run it",
        ),
    ];

    let labels: Vec<String> = samples
        .iter()
        .map(|&(st, txt)| {
            if txt.is_empty() {
                crate::i18n::pill_default_text(st).to_string()
            } else {
                truncate_pill_text(&crate::i18n::translate_osd_label(txt))
            }
        })
        .collect();

    let mut sizes = Vec::new();
    let mut max_w = 0u32;
    let gap_y = (16.0 * scale).round() as u32;
    let margin = (24.0 * scale).round() as u32;
    let mut total_h = margin * 2;
    for (i, label) in labels.iter().enumerate() {
        let (pw, ph) = measure_pill(&mut text_eng, label, scale);
        max_w = max_w.max(pw);
        total_h += ph;
        if i + 1 < samples.len() {
            total_h += gap_y;
        }
        sizes.push((pw, ph));
    }
    let total_w = max_w + margin * 2;

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, total_w, total_h);
    // Neutral dark backdrop so rounded borders stand out cleanly
    surf.clear((12, 12, 14));

    let mut y = margin as i32;
    for (i, &(st, _)) in samples.iter().enumerate() {
        let (pw, ph) = sizes[i];
        let x = ((total_w - pw) / 2) as i32;
        paint_pill_at(&mut surf, &mut text_eng, st, &labels[i], (x, y), (pw, ph), scale);
        y += ph as i32 + gap_y as i32;
    }
    surf.save_png(out_path)?;
    surf.release(&conn);
    Ok(())
}
