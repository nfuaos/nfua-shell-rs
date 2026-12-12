//! Native HiDPI X11 modals for `nfua-programs-rs`:
//! - Uninstall / Repair confirmation modal with optional **"Also delete settings / user data
//!   (purge)"** checkbox.
//! - Non-blocking live **Progress modal** streaming stdout/stderr lines from the background
//!   worker thread with an animated progress bar, expandable `Show details` / `Hide details`
//!   scrollable output log, and `Cancel` / `Close` button.
//! - Post-uninstall **Leftover packages** prompt to review and optionally remove newly orphaned
//!   packages / unused runtimes.

use crate::theme::Palette;
use crate::uninstall::{ExecEvent, LeftoverCheck};
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{fill_rounded_rect, stroke_rounded_rect};
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_SPACE, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::contrast_ink;
use nfua_common_rs::window_geom::{self, ZeroFlickerWindow};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_KP_ENTER: u32 = 0xff8d;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

#[derive(Debug, Clone, Copy, Default)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

fn px(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

fn is_wm_delete(w: &ZeroFlickerWindow, cm: &ClientMessageEvent) -> bool {
    cm.window == w.window
        && cm.type_ == w.wm_protocols
        && cm.data.as_data32()[0] == w.wm_delete_window
}

fn spawn_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    w: u32,
    h: u32,
    title: &str,
) -> Result<ZeroFlickerWindow, String> {
    let screen = &conn.setup().roots[screen_num];
    let (mx, my) = if let Some((px0, py0, pw, ph)) =
        window_geom::query_outer_geometry(conn, screen.root, parent)
    {
        (
            px0 + (pw as i32 - w as i32) / 2,
            py0 + (ph as i32 - h as i32) / 2,
        )
    } else {
        (
            (screen.width_in_pixels as i32 - w as i32) / 2,
            (screen.height_in_pixels as i32 - h as i32) / 2,
        )
    };
    let ev_mask = EventMask::EXPOSURE
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::KEY_PRESS
        | EventMask::STRUCTURE_NOTIFY;
    let zwin = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        mx.max(0),
        my.max(0),
        w,
        h,
        w,
        h.min(180),
        None,
        ev_mask,
    )?;
    let _ = conn.change_property8(
        PropMode::REPLACE,
        zwin.window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    );
    if let (Ok(net_wm_name), Ok(utf8)) = (
        conn.intern_atom(false, b"_NET_WM_NAME"),
        conn.intern_atom(false, b"UTF8_STRING"),
    ) {
        if let (Ok(nr), Ok(ur)) = (net_wm_name.reply(), utf8.reply()) {
            let _ = conn.change_property8(
                PropMode::REPLACE,
                zwin.window,
                nr.atom,
                ur.atom,
                title.as_bytes(),
            );
        }
    }
    let _ = conn.change_property32(
        PropMode::REPLACE,
        zwin.window,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );
    Ok(zwin)
}

fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    role: FontRole,
    lpx: f32,
    scale: f32,
) -> Vec<String> {
    let mut out = Vec::new();
    for para in s.split('\n') {
        if para.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text.measure_width(&cand, lpx, scale, role) <= max_w || cur.is_empty() {
                cur = cand;
            } else {
                out.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn draw_text_top(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    y_top: i32,
    max_x: i32,
    role: FontRole,
    lpx: f32,
    scale: f32,
    rgb: (u8, u8, u8),
) {
    let (asc, _, _) = text.line_metrics(lpx, scale, role);
    surf.draw_text(text, x, y_top + asc, max_x, s, lpx, scale, role, rgb);
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    primary: bool,
    danger: bool,
    hovered: bool,
    enabled: bool,
    scale: f32,
    pal: &Palette,
) {
    let bdr_px = px(1, scale).max(1);
    let rad = pal.radius(pal.tok.r_pill, r.w, r.h, scale);
    let (bg, fg, bdr_opt) = if !enabled {
        (pal.tok.card2, pal.disabled_text, Some(pal.line))
    } else if danger && primary {
        let base = if hovered { pal.danger_hover } else { pal.danger };
        (base, contrast_ink(base), None)
    } else if primary {
        let base = if hovered { pal.accent_hover } else { pal.accent };
        (base, contrast_ink(base), None)
    } else {
        let bg = if hovered { pal.cmd_hover } else { pal.tok.card2 };
        let bdr = if hovered { pal.border } else { pal.line };
        (bg, pal.text, Some(bdr))
    };

    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if let Some(bdr) = bdr_opt {
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bdr_px, bdr);
    }
    let role = if primary {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let tw = text.measure_width(label, 12.0, scale, role);
    let (asc, _, lh) = text.line_metrics(12.0, scale, role);
    let tx = r.x + (r.w - tw) / 2;
    let ty = r.y + (r.h - lh) / 2 + asc;
    surf.draw_text(text, tx, ty, r.x + r.w - px(4, scale), label, 12.0, scale, role, fg);
}

fn draw_checkbox(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    checked: bool,
    scale: f32,
    pal: &Palette,
) {
    let bdr = px(1, scale).max(1);
    let rad = pal.radius(5, sz, sz, scale);
    if checked {
        fill_rounded_rect(surf, x, y, sz, sz, rad, pal.accent);
        let ink = contrast_ink(pal.accent);
        // Crisp checkmark
        let t = px(2, scale).max(2);
        let cx0 = x + sz / 4;
        let cy0 = y + sz / 2;
        let mid_x = x + sz * 42 / 100;
        let mid_y = y + sz * 72 / 100;
        let end_x = x + sz * 78 / 100;
        let end_y = y + sz * 28 / 100;
        let steps1 = (mid_x - cx0).max(1);
        for i in 0..=steps1 {
            let px0 = cx0 + i;
            let py0 = cy0 + (mid_y - cy0) * i / steps1;
            surf.fill_rect(px0, py0, t, t, ink);
        }
        let steps2 = (end_x - mid_x).max(1);
        for i in 0..=steps2 {
            let px0 = mid_x + i;
            let py0 = mid_y + (end_y - mid_y) * i / steps2;
            surf.fill_rect(px0, py0, t, t, ink);
        }
    } else {
        fill_rounded_rect(surf, x, y, sz, sz, rad, pal.list_bg);
        stroke_rounded_rect(surf, x, y, sz, sz, rad, bdr, pal.border);
    }
}

fn poll_event(conn: &RustConnection, timeout_ms: i32) -> Option<Event> {
    if let Ok(Some(ev)) = conn.poll_for_event() {
        return Some(ev);
    }
    let mut pfd = libc::pollfd {
        fd: conn.stream().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe {
        libc::poll(&mut pfd, 1, timeout_ms);
    }
    conn.poll_for_event().ok().flatten()
}

/// Show the Uninstall/Repair confirmation modal with an optional purge checkbox.
/// Returns `Some(purge)` if confirmed, or `None` if canceled/closed.
#[allow(clippy::too_many_arguments)]
pub fn show_uninstall_confirm_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    title: &str,
    heading: &str,
    body: &str,
    confirm_label: &str,
    purge_label: Option<&str>,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<bool> {
    let w = px(520, scale) as u32;
    let pad = px(18, scale);
    let iw = w as i32 - pad * 2;
    let head_lines = wrap_lines(text, heading, iw, FontRole::UiBold, 14.0, scale);
    let body_lines = wrap_lines(text, body, iw, FontRole::UiRegular, 12.0, scale);
    let head_lh = text.line_metrics(14.0, scale, FontRole::UiBold).2;
    let body_lh = text.line_metrics(12.0, scale, FontRole::UiRegular).2;
    let max_body_lines = 14usize;
    let shown_body_lines = body_lines.len().min(max_body_lines);
    let chk_h = if purge_label.is_some() {
        px(32, scale)
    } else {
        0
    };
    let strip_h = px(52, scale);
    let content_h = pad
        + (head_lines.len() as i32) * (head_lh + px(2, scale))
        + px(10, scale)
        + (shown_body_lines as i32) * (body_lh + px(3, scale))
        + px(12, scale)
        + chk_h
        + pad
        + strip_h;
    let h = content_h.clamp(px(210, scale), px(540, scale)) as u32;

    let Ok(zwin) = spawn_modal(conn, screen_num, parent, w, h, title) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut purge_checked = false;
    let mut body_scroll = 0usize;
    let mut hover_ok = false;
    let mut hover_cancel = false;

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 purge_checked: bool,
                 body_scroll: usize,
                 hover_ok: bool,
                 hover_cancel: bool|
     -> (Option<Rect>, Rect, Rect) {
        let wi = surf.width() as i32;
        let hi = surf.height() as i32;
        surf.clear(pal.window);

        let mut y = pad;
        for l in &head_lines {
            draw_text_top(
                surf,
                text,
                l,
                pad,
                y,
                wi - pad,
                FontRole::UiBold,
                14.0,
                scale,
                pal.title_text,
            );
            y += head_lh + px(2, scale);
        }
        y += px(8, scale);

        let visible_body = body_lines.len().min(max_body_lines);
        for l in body_lines.iter().skip(body_scroll).take(visible_body) {
            draw_text_top(
                surf,
                text,
                l,
                pad,
                y,
                wi - pad,
                FontRole::UiRegular,
                12.0,
                scale,
                pal.text,
            );
            y += body_lh + px(3, scale);
        }

        let chk_rect = if let Some(lbl) = purge_label {
            y += px(8, scale);
            let csz = px(15, scale);
            let cy = y + (body_lh - csz).max(0) / 2;
            draw_checkbox(surf, pad, cy, csz, purge_checked, scale, pal);
            draw_text_top(
                surf,
                text,
                lbl,
                pad + csz + px(8, scale),
                y,
                wi - pad,
                FontRole::UiRegular,
                12.0,
                scale,
                pal.text,
            );
            Some(Rect::new(pad, y - px(3, scale), iw, body_lh.max(csz) + px(6, scale)))
        } else {
            None
        };

        let bsy = hi - strip_h;
        surf.fill_rect(0, bsy, wi, strip_h, pal.pane);
        surf.fill_rect(0, bsy, wi, px(1, scale).max(1), pal.line);

        let cancel_lbl = i18n::tr("Cancel");
        let ok_w = px(98, scale)
            .max(text.measure_width(confirm_label, 12.0, scale, FontRole::UiBold) + px(28, scale));
        let cancel_w = px(98, scale)
            .max(text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + px(28, scale));
        let bh = px(30, scale);
        let by = bsy + (strip_h - bh) / 2;
        let cancel_r = Rect::new(wi - pad - cancel_w, by, cancel_w, bh);
        let ok_r = Rect::new(cancel_r.x - px(10, scale) - ok_w, by, ok_w, bh);
        draw_button(
            surf,
            text,
            ok_r,
            confirm_label,
            true,
            true,
            hover_ok,
            true,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            cancel_r,
            cancel_lbl,
            false,
            false,
            hover_cancel,
            true,
            scale,
            pal,
        );
        (chk_rect, ok_r, cancel_r)
    };

    let (mut chk_rect, mut ok_r, mut cancel_r) = paint(
        &mut surf,
        text,
        purge_checked,
        body_scroll,
        hover_ok,
        hover_cancel,
    );
    let _ = conn.map_window(zwin.window);
    let _ = surf.present(conn, zwin.window, zwin.gc, zwin.depth);
    let _ = conn.flush();

    let mut result = None;
    loop {
        let Some(ev) = poll_event(conn, 50) else {
            continue;
        };
        let mut dirty = false;
        match ev {
            Event::Expose(e) if e.window == zwin.window => {
                let _ = surf.present(conn, zwin.window, zwin.gc, zwin.depth);
                let _ = conn.flush();
            }
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::ClientMessage(cm) if is_wm_delete(&zwin, &cm) => break,
            Event::MotionNotify(m) if m.event == zwin.window => {
                let (mx, my) = (m.event_x as i32, m.event_y as i32);
                let ho = ok_r.contains(mx, my);
                let hc = cancel_r.contains(mx, my);
                if ho != hover_ok || hc != hover_cancel {
                    hover_ok = ho;
                    hover_cancel = hc;
                    dirty = true;
                }
            }
            Event::ButtonPress(b) if b.event == zwin.window => {
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                if b.detail == 1 {
                    if cancel_r.contains(mx, my) {
                        break;
                    } else if ok_r.contains(mx, my) {
                        result = Some(purge_checked);
                        break;
                    } else if chk_rect.is_some_and(|r| r.contains(mx, my)) {
                        purge_checked = !purge_checked;
                        dirty = true;
                    }
                } else if b.detail == 4 && body_scroll > 0 {
                    body_scroll = body_scroll.saturating_sub(2);
                    dirty = true;
                } else if b.detail == 5 && body_lines.len() > max_body_lines {
                    body_scroll = (body_scroll + 2).min(body_lines.len() - max_body_lines);
                    dirty = true;
                }
            }
            Event::KeyPress(k) if k.event == zwin.window => {
                let shift = k.state.contains(KeyButMask::SHIFT);
                let ks = pkeys.shifted_keysym(k.detail, shift);
                if ks == XK_ESCAPE {
                    break;
                } else if ks == XK_SPACE && purge_label.is_some() {
                    purge_checked = !purge_checked;
                    dirty = true;
                } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                    result = Some(purge_checked);
                    break;
                }
            }
            _ => {}
        }
        if dirty {
            (chk_rect, ok_r, cancel_r) = paint(
                &mut surf,
                text,
                purge_checked,
                body_scroll,
                hover_ok,
                hover_cancel,
            );
            let _ = surf.present(conn, zwin.window, zwin.gc, zwin.depth);
            let _ = conn.flush();
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(zwin.window);
    let _ = conn.free_gc(zwin.gc);
    let _ = conn.flush();
    on_parent_expose();
    result
}

/// Show a non-blocking live Progress modal streaming lines from a background worker thread.
/// Supports expandable `Show details` / `Hide details` live output log and `Cancel` / `Close`.
#[allow(clippy::too_many_arguments)]
pub fn show_progress_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    title: &str,
    initial_heading: &str,
    rx: mpsc::Receiver<ExecEvent>,
    cancel_flag: Arc<AtomicBool>,
    on_parent_expose: &mut dyn FnMut(),
) -> (bool, String) {
    let w = px(560, scale) as u32;
    let h_collapsed = px(200, scale) as u32;
    let h_expanded = px(430, scale) as u32;

    let mut expanded = false;
    let mut cur_h = h_collapsed;
    let Ok(zwin) = spawn_modal(conn, screen_num, parent, w, cur_h, title) else {
        // Fallback: drain worker without UI
        let mut res = (false, i18n::tr("Could not open progress window.").to_string());
        for ev in rx {
            if let ExecEvent::Finished(ok, msg) = ev {
                res = (ok, msg);
            }
        }
        return res;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, cur_h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut heading = initial_heading.to_string();
    let mut status = i18n::tr("Starting...").to_string();
    let mut log_lines: Vec<String> = Vec::new();
    let mut log_scroll: usize = 0;
    let mut auto_follow = true;
    let mut finished: Option<(bool, String)> = None;
    let mut cancel_requested = false;
    let mut hover_toggle = false;
    let mut hover_btn = false;
    let start_time = Instant::now();

    let resize_modal = |conn: &RustConnection, surf: &mut ShmSurface, new_h: u32| {
        let _ = conn.configure_window(
            zwin.window,
            &x11rb::protocol::xproto::ConfigureWindowAux::new().height(new_h),
        );
        surf.ensure_size(conn, w, new_h);
    };

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 heading: &str,
                 status: &str,
                 log_lines: &[String],
                 log_scroll: usize,
                 expanded: bool,
                 finished: &Option<(bool, String)>,
                 cancel_requested: bool,
                 hover_toggle: bool,
                 hover_btn: bool,
                 elapsed_ms: u64|
     -> (Rect, Rect, Option<Rect>, usize) {
        let wi = surf.width() as i32;
        let hi = surf.height() as i32;
        let pad = px(18, scale);
        let iw = wi - pad * 2;
        let strip_h = px(52, scale);
        let bdr = px(1, scale).max(1);
        surf.clear(pal.window);

        let mut y = pad;
        let head_elided = text.elide_right(heading, iw, 14.0, scale, FontRole::UiBold);
        let head_lh = text.line_metrics(14.0, scale, FontRole::UiBold).2;
        draw_text_top(
            surf,
            text,
            &head_elided,
            pad,
            y,
            wi - pad,
            FontRole::UiBold,
            14.0,
            scale,
            pal.title_text,
        );
        y += head_lh + px(6, scale);

        let stat_lh = text.line_metrics(12.0, scale, FontRole::UiRegular).2;
        let stat_elided = text.elide_right(status, iw, 12.0, scale, FontRole::UiRegular);
        let stat_col = match finished {
            Some((false, _)) => pal.warn,
            _ => pal.text_dim,
        };
        draw_text_top(
            surf,
            text,
            &stat_elided,
            pad,
            y,
            wi - pad,
            FontRole::UiRegular,
            12.0,
            scale,
            stat_col,
        );
        y += stat_lh + px(12, scale);

        // Progress bar
        let bar_h = px(10, scale);
        let bar_rad = pal.radius(pal.tok.r_pill, iw, bar_h, scale);
        fill_rounded_rect(surf, pad, y, iw, bar_h, bar_rad, pal.tok.card2);
        stroke_rounded_rect(surf, pad, y, iw, bar_h, bar_rad, bdr, pal.line);
        match finished {
            Some((true, _)) => {
                fill_rounded_rect(
                    surf,
                    pad + bdr,
                    y + bdr,
                    (iw - 2 * bdr).max(0),
                    (bar_h - 2 * bdr).max(0),
                    bar_rad,
                    pal.tok.success,
                );
            }
            Some((false, _)) => {
                fill_rounded_rect(
                    surf,
                    pad + bdr,
                    y + bdr,
                    (iw - 2 * bdr).max(0),
                    (bar_h - 2 * bdr).max(0),
                    bar_rad,
                    pal.danger,
                );
            }
            None => {
                // Smooth animated indeterminate indicator
                let inner_w = (iw - 2 * bdr).max(1);
                let seg_w = (inner_w / 3).max(px(40, scale));
                let travel = inner_w + seg_w;
                let pos = ((elapsed_ms / 14) % (travel as u64)) as i32 - seg_w;
                let x0 = (pad + bdr + pos).max(pad + bdr);
                let x1 = (pad + bdr + pos + seg_w).min(pad + iw - bdr);
                if x1 > x0 {
                    let seg_h = (bar_h - 2 * bdr).max(0);
                    let seg_rad = pal.radius(pal.tok.r_pill, x1 - x0, seg_h, scale);
                    fill_rounded_rect(surf, x0, y + bdr, x1 - x0, seg_h, seg_rad, pal.accent);
                }
            }
        }
        y += bar_h + px(12, scale);

        // Toggle details button
        let toggle_lbl = if i18n::current_locale() == "en" {
            if expanded {
                format!("Hide details ({} lines)", log_lines.len())
            } else {
                format!("Show details ({} lines)", log_lines.len())
            }
        } else if expanded {
            format!("{} ({})", i18n::tr("Hide details"), log_lines.len())
        } else {
            format!("{} ({})", i18n::tr("More details"), log_lines.len())
        };
        let toggle_w = text.measure_width(&toggle_lbl, 11.5, scale, FontRole::UiRegular) + px(18, scale);
        let toggle_h = px(26, scale);
        let toggle_r = Rect::new(pad, y, toggle_w, toggle_h);
        draw_button(
            surf,
            text,
            toggle_r,
            &toggle_lbl,
            false,
            false,
            hover_toggle,
            true,
            scale,
            pal,
        );
        y += toggle_h + px(10, scale);

        let mut log_rect = None;
        let mut visible_rows = 1usize;
        if expanded {
            let log_h = (hi - strip_h - pad - y).max(px(60, scale));
            let lr = Rect::new(pad, y, iw, log_h);
            let lrad = pal.radius(pal.tok.r_input, lr.w, lr.h, scale);
            fill_rounded_rect(surf, lr.x, lr.y, lr.w, lr.h, lrad, pal.list_bg);
            stroke_rounded_rect(surf, lr.x, lr.y, lr.w, lr.h, lrad, bdr, pal.line);
            let mono_lh = text.line_metrics(11.0, scale, FontRole::Mono).2 + px(2, scale);
            visible_rows = ((lr.h - px(10, scale)) / mono_lh.max(1)).max(1) as usize;
            let mut ly = lr.y + px(5, scale);
            for line in log_lines.iter().skip(log_scroll).take(visible_rows) {
                let elided = text.elide_right(
                    line,
                    lr.w - px(12, scale),
                    11.0,
                    scale,
                    FontRole::Mono,
                );
                draw_text_top(
                    surf,
                    text,
                    &elided,
                    lr.x + px(6, scale),
                    ly,
                    lr.x + lr.w - px(6, scale),
                    FontRole::Mono,
                    11.0,
                    scale,
                    pal.text,
                );
                ly += mono_lh;
            }
            log_rect = Some(lr);
        }

        // Bottom strip
        let bsy = hi - strip_h;
        surf.fill_rect(0, bsy, wi, strip_h, pal.pane);
        surf.fill_rect(0, bsy, wi, bdr, pal.line);
        let (btn_lbl, btn_enabled, btn_primary) = if finished.is_some() {
            (i18n::tr("Close"), true, true)
        } else if cancel_requested {
            (i18n::tr("Cancelling..."), false, false)
        } else {
            (i18n::tr("Cancel"), true, false)
        };
        let role = if btn_primary { FontRole::UiBold } else { FontRole::UiRegular };
        let bw = px(96, scale).max(text.measure_width(btn_lbl, 12.0, scale, role) + px(28, scale));
        let bh = px(30, scale);
        let by = bsy + (strip_h - bh) / 2;
        let btn_r = Rect::new(wi - pad - bw, by, bw, bh);
        draw_button(
            surf,
            text,
            btn_r,
            btn_lbl,
            btn_primary,
            false,
            hover_btn,
            btn_enabled,
            scale,
            pal,
        );
        (toggle_r, btn_r, log_rect, visible_rows)
    };

    let (mut toggle_r, mut btn_r, mut _log_rect, mut visible_rows) = paint(
        &mut surf,
        text,
        &heading,
        &status,
        &log_lines,
        log_scroll,
        expanded,
        &finished,
        cancel_requested,
        hover_toggle,
        hover_btn,
        0,
    );
    let _ = conn.map_window(zwin.window);
    let _ = surf.present(conn, zwin.window, zwin.gc, zwin.depth);
    let _ = conn.flush();

    let mut last_anim = Instant::now();
    loop {
        let mut dirty = false;

        // Drain all available worker messages without blocking
        loop {
            match rx.try_recv() {
                Ok(ExecEvent::StepStarted(s)) => {
                    status = s;
                    dirty = true;
                }
                Ok(ExecEvent::OutputLine(line)) => {
                    log_lines.push(line);
                    if auto_follow {
                        log_scroll = log_lines.len().saturating_sub(visible_rows);
                    }
                    dirty = true;
                }
                Ok(ExecEvent::Finished(ok, msg)) => {
                    heading = msg.clone();
                    status = if i18n::current_locale() == "en" {
                        if ok { "Finished.".to_string() } else { "Stopped.".to_string() }
                    } else if ok {
                        format!("{}.", i18n::tr("Finished"))
                    } else {
                        format!("{}.", i18n::tr("Stopped"))
                    };
                    if !ok && !expanded && !log_lines.is_empty() {
                        expanded = true;
                        cur_h = h_expanded;
                        resize_modal(conn, &mut surf, cur_h);
                    }
                    finished = Some((ok, msg));
                    dirty = true;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if finished.is_none() {
                        finished = Some((
                            false,
                            i18n::tr("Background operation ended unexpectedly.").to_string(),
                        ));
                        status = if i18n::current_locale() == "en" {
                            "Stopped.".to_string()
                        } else {
                            format!("{}.", i18n::tr("Stopped"))
                        };
                        dirty = true;
                    }
                    break;
                }
            }
        }

        if finished.is_none() && last_anim.elapsed() >= Duration::from_millis(35) {
            last_anim = Instant::now();
            dirty = true;
        }

        if dirty {
            if auto_follow {
                log_scroll = log_lines.len().saturating_sub(visible_rows);
            }
            (toggle_r, btn_r, _log_rect, visible_rows) = paint(
                &mut surf,
                text,
                &heading,
                &status,
                &log_lines,
                log_scroll,
                expanded,
                &finished,
                cancel_requested,
                hover_toggle,
                hover_btn,
                start_time.elapsed().as_millis() as u64,
            );
            let _ = surf.present(conn, zwin.window, zwin.gc, zwin.depth);
            let _ = conn.flush();
        }

        let timeout = if finished.is_none() { 30 } else { 80 };
        let Some(ev) = poll_event(conn, timeout) else {
            continue;
        };
        let mut ev_dirty = false;
        match ev {
            Event::Expose(e) if e.window == zwin.window => {
                let _ = surf.present(conn, zwin.window, zwin.gc, zwin.depth);
                let _ = conn.flush();
            }
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::ClientMessage(cm) if is_wm_delete(&zwin, &cm) => {
                if finished.is_some() {
                    break;
                } else if !cancel_requested {
                    cancel_requested = true;
                    cancel_flag.store(true, Ordering::Relaxed);
                    status = i18n::tr("Cancelling...").to_string();
                    ev_dirty = true;
                }
            }
            Event::MotionNotify(m) if m.event == zwin.window => {
                let (mx, my) = (m.event_x as i32, m.event_y as i32);
                let ht = toggle_r.contains(mx, my);
                let hb = btn_r.contains(mx, my);
                if ht != hover_toggle || hb != hover_btn {
                    hover_toggle = ht;
                    hover_btn = hb;
                    ev_dirty = true;
                }
            }
            Event::ButtonPress(b) if b.event == zwin.window => {
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                if b.detail == 1 {
                    if toggle_r.contains(mx, my) {
                        expanded = !expanded;
                        cur_h = if expanded { h_expanded } else { h_collapsed };
                        resize_modal(conn, &mut surf, cur_h);
                        ev_dirty = true;
                    } else if btn_r.contains(mx, my) {
                        if finished.is_some() {
                            break;
                        } else if !cancel_requested {
                            cancel_requested = true;
                            cancel_flag.store(true, Ordering::Relaxed);
                            status = i18n::tr("Cancelling...").to_string();
                            ev_dirty = true;
                        }
                    }
                } else if b.detail == 4 && expanded {
                    auto_follow = false;
                    log_scroll = log_scroll.saturating_sub(3);
                    ev_dirty = true;
                } else if b.detail == 5 && expanded {
                    let max_sc = log_lines.len().saturating_sub(visible_rows);
                    log_scroll = (log_scroll + 3).min(max_sc);
                    if log_scroll >= max_sc {
                        auto_follow = true;
                    }
                    ev_dirty = true;
                }
            }
            Event::KeyPress(k) if k.event == zwin.window => {
                let shift = k.state.contains(KeyButMask::SHIFT);
                let ks = pkeys.shifted_keysym(k.detail, shift);
                if (ks == XK_ESCAPE || ks == XK_RETURN || ks == XK_KP_ENTER) && finished.is_some() {
                    break;
                } else if ks == XK_UP && expanded {
                    auto_follow = false;
                    log_scroll = log_scroll.saturating_sub(1);
                    ev_dirty = true;
                } else if ks == XK_DOWN && expanded {
                    let max_sc = log_lines.len().saturating_sub(visible_rows);
                    log_scroll = (log_scroll + 1).min(max_sc);
                    ev_dirty = true;
                } else if ks == XK_PAGE_UP && expanded {
                    auto_follow = false;
                    log_scroll = log_scroll.saturating_sub(visible_rows);
                    ev_dirty = true;
                } else if ks == XK_PAGE_DOWN && expanded {
                    let max_sc = log_lines.len().saturating_sub(visible_rows);
                    log_scroll = (log_scroll + visible_rows).min(max_sc);
                    ev_dirty = true;
                }
            }
            _ => {}
        }
        if ev_dirty {
            (toggle_r, btn_r, _log_rect, visible_rows) = paint(
                &mut surf,
                text,
                &heading,
                &status,
                &log_lines,
                log_scroll,
                expanded,
                &finished,
                cancel_requested,
                hover_toggle,
                hover_btn,
                start_time.elapsed().as_millis() as u64,
            );
            let _ = surf.present(conn, zwin.window, zwin.gc, zwin.depth);
            let _ = conn.flush();
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(zwin.window);
    let _ = conn.free_gc(zwin.gc);
    let _ = conn.flush();
    on_parent_expose();
    finished.unwrap_or((false, i18n::tr("Operation cancelled.").to_string()))
}

/// Show a post-uninstall prompt listing newly orphaned leftover packages/runtimes and asking
/// whether to remove them. Returns `true` if the user chooses to remove them.
#[allow(clippy::too_many_arguments)]
pub fn show_leftovers_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    title: &str,
    leftovers: &LeftoverCheck,
    on_parent_expose: &mut dyn FnMut(),
) -> bool {
    let noun = if leftovers.kind == "flatpak" {
        if leftovers.packages.len() == 1 {
            i18n::tr("unused runtime")
        } else {
            i18n::tr("unused runtimes")
        }
    } else if leftovers.packages.len() == 1 {
        i18n::tr("leftover package")
    } else {
        i18n::tr("leftover packages")
    };
    let is_en = i18n::current_locale() == "en";
    let heading = if is_en {
        format!("{} {noun} no longer needed", leftovers.packages.len())
    } else {
        format!("{}: {}", leftovers.packages.len(), noun)
    };
    let mut body = if is_en {
        format!("The following {noun} are no longer required by any installed program:\n\n")
    } else {
        format!("{noun}:\n\n")
    };
    for p in leftovers.packages.iter().take(24) {
        body.push_str(&format!("  • {p}\n"));
    }
    if leftovers.packages.len() > 24 {
        if is_en {
            body.push_str(&format!("  ... and {} more\n", leftovers.packages.len() - 24));
        } else {
            body.push_str(&format!(
                "  ... +{}\n",
                i18n::format_items_count(i18n::current_locale(), leftovers.packages.len() - 24)
            ));
        }
    }
    body.push_str(i18n::tr("\nDo you want to remove them now?"));

    show_uninstall_confirm_dialog(
        conn,
        screen_num,
        parent,
        text,
        pal,
        scale,
        title,
        &heading,
        &body,
        i18n::tr("Remove"),
        None,
        on_parent_expose,
    )
    .is_some()
}
