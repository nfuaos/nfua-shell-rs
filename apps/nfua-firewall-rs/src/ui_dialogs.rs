//! Native HiDPI zero-flicker modal dialogs for `nfua-firewall-rs` modernized with
//! **C6 — Titanium Neon** (`nfua_common_rs::modern_ui::{ModernTokens, fill_rounded_rect,
//! stroke_rounded_rect, draw_card, draw_toggle_switch, mix_rgb}`):
//! Info/Warning message, Monospace Ruleset viewer, App Details, Network Profile selector,
//! Firewall Properties, Turn-on Plan, Rule Properties / New Rule (with quick port presets),
//! and Add an App.

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::icons::{draw_checkbox_clipped, draw_radio_clipped, FirewallIcons};
use crate::model::{
    check_addresses, check_name, check_ports, lan_profile_for, listening_apps, program_ports,
    summarize_proto_ports, AllowPortSpec, AllowedAppRow, FirewallState, FwRule, ListeningApp,
    PlanItem, LOG_LEVELS,
};
use crate::theme::{px, Palette};
use crate::ui_draw::{
    button_width, draw_badge_pill_clipped, draw_button, draw_card_clipped,
    draw_toggle_modern_clipped, draw_text_centered_y_clipped, draw_text_elided_cy_clipped,
    draw_text_top_clipped, draw_vscrollbar_clipped, draw_wrapped_clipped,
    fill_rounded_rect_clipped, measure_wrapped_height, stroke_rounded_rect_clipped, UiRect,
};

fn create_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    title: &str,
    logical_w: i32,
    logical_h: i32,
    scale: f32,
) -> Result<
    (
        window_geom::ZeroFlickerWindow,
        u32,
        u32,
        x11rb::protocol::xproto::Atom,
        x11rb::protocol::xproto::Atom,
    ),
    String,
> {
    let w = px(logical_w, scale).max(320) as u32;
    let h = px(logical_h, scale).max(160) as u32;
    let screen = &conn.setup().roots[screen_num];
    let sw = screen.width_in_pixels as i32;
    let sh = screen.height_in_pixels as i32;
    let (x, y, cw, ch) = window_geom::clamp_client_to_workarea(
        conn,
        screen_num,
        (sw - w as i32) / 2,
        (sh - h as i32) / 2,
        w,
        h,
        320,
        160,
    );
    let win = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        cw,
        ch,
        320,
        160,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    )?;
    window_geom::set_window_title(conn, win.window, title);
    window_geom::set_wm_class(conn, win.window, "nfua-firewall", "nfua-firewall");
    if parent != 0 {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win.window,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[parent],
        );
    }
    let wm_proto = conn
        .intern_atom(false, b"WM_PROTOCOLS")
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?
        .atom;
    let wm_del = conn
        .intern_atom(false, b"WM_DELETE_WINDOW")
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?
        .atom;
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win.window,
        wm_proto,
        AtomEnum::ATOM,
        &[wm_del],
    );
    Ok((win, cw, ch, wm_proto, wm_del))
}

fn is_close_event(ev: &Event, win: Window, wm_proto: u32, wm_del: u32) -> bool {
    match ev {
        Event::ClientMessage(cm) if cm.window == win && cm.type_ == wm_proto => {
            cm.data.as_data32()[0] == wm_del
        }
        Event::DestroyNotify(dn) if dn.window == win => true,
        _ => false,
    }
}

fn keycode_to_char(conn: &RustConnection, keycode: u8, shift: bool) -> Option<char> {
    let setup = conn.setup();
    let min_kc = setup.min_keycode;
    if keycode < min_kc {
        return None;
    }
    let reply = conn
        .get_keyboard_mapping(keycode, 1)
        .ok()?
        .reply()
        .ok()?;
    let per = reply.keysyms_per_keycode as usize;
    if per == 0 || reply.keysyms.is_empty() {
        return None;
    }
    let sym = if shift && per > 1 && reply.keysyms[1] != 0 {
        reply.keysyms[1]
    } else {
        reply.keysyms[0]
    };
    if (0x20..=0x7e).contains(&sym) {
        char::from_u32(sym)
    } else {
        None
    }
}

fn keycode_keysym(conn: &RustConnection, keycode: u8) -> u32 {
    let setup = conn.setup();
    if keycode < setup.min_keycode {
        return 0;
    }
    conn.get_keyboard_mapping(keycode, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.keysyms.first().copied())
        .unwrap_or(0)
}

/// Simple modal message dialog (info / warning / error) styled in C6 — Titanium Neon.
#[allow(clippy::too_many_arguments)]
pub fn show_message_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    title: &str,
    body: &str,
    icon_name: &str,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) {
    let measured_h = {
        let est_tw = px(480 - 16 * 2 - 28 - 28 - 14, scale).max(120);
        let th = measure_wrapped_height(text, body, est_tw, 12.0, scale, FontRole::UiRegular);
        let logical_body = ((th as f32) / scale.max(0.5)).ceil() as i32;
        (logical_body + 16 * 2 + 28 + 56 + 20).clamp(210, 520)
    };
    let Ok((win, cw, ch, wm_proto, wm_del)) =
        create_modal(conn, screen_num, parent, title, 480, measured_h, scale)
    else {
        return;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut hover = (-1, -1);
    let mut ok_rect = UiRect::default();

    let mut draw = |surf: &mut ShmSurface, w: i32, h: i32, hover: (i32, i32), ok_rect: &mut UiRect| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        let pad = px(16, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let card_r = UiRect::new(pad, pad, (w - pad * 2).max(40), (h - strip_h - pad * 2).max(40));
        draw_card(surf, card_r.x, card_r.y, card_r.w, card_r.h, scale, &pal.tok);

        let inner_pad = px(14, scale);
        let ic_sz = px(28, scale);
        let body_clip = UiRect::new(
            card_r.x + inner_pad,
            card_r.y + inner_pad,
            (card_r.w - inner_pad * 2).max(0),
            (card_r.h - inner_pad * 2).max(0),
        );
        icons.blit_clipped(
            surf,
            card_r.x + inner_pad,
            card_r.y + inner_pad,
            body_clip,
            icon_name,
            ic_sz as u32,
            pal,
        );
        let tx = card_r.x + inner_pad + ic_sz + px(14, scale);
        draw_wrapped_clipped(
            surf,
            text,
            tx,
            card_r.y + inner_pad,
            (card_r.right() - inner_pad - tx).max(80),
            body_clip,
            body,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
            false,
        );

        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bw = button_width(text, "OK", false, scale);
        let bh = px(30, scale);
        *ok_rect = UiRect::new(w - pad - bw, h - strip_h + (strip_h - bh) / 2, bw, bh);
        draw_button(
            surf,
            text,
            icons,
            *ok_rect,
            "OK",
            None,
            true,
            ok_rect.contains(hover.0, hover.1),
            true,
            scale,
            pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(&mut surf, w, h, hover, &mut ok_rect);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();

    loop {
        let Ok(ev) = conn.wait_for_event() else { break };
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                draw(&mut surf, w, h, hover, &mut ok_rect);
            }
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                w = cn.width as i32;
                h = cn.height as i32;
                draw(&mut surf, w, h, hover, &mut ok_rect);
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                cursors.set(
                    conn,
                    win.window,
                    if ok_rect.contains(hover.0, hover.1) {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                draw(&mut surf, w, h, hover, &mut ok_rect);
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                if ok_rect.contains(b.event_x as i32, b.event_y as i32) {
                    break;
                }
            }
            Event::KeyPress(k) if k.event == win.window => {
                let sym = keycode_keysym(conn, k.detail);
                if matches!(sym, 0xff1b | 0xff0d | 0x0020) {
                    break;
                }
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
}

/// Monospace scrollable ruleset viewer with Copy button (`ClipboardManager`).
#[allow(clippy::too_many_arguments)]
pub fn show_text_view_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    clipboard: &mut ClipboardManager,
    title: &str,
    content: &str,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) {
    let Ok((win, cw, ch, wm_proto, wm_del)) =
        create_modal(conn, screen_num, parent, title, 760, 520, scale)
    else {
        return;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let lines: Vec<&str> = content.lines().collect();
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut scroll_y = 0i32;
    let mut hover = (-1, -1);
    let mut copy_rect = UiRect::default();
    let mut close_rect = UiRect::default();
    let mut copied = false;

    let mut draw = |surf: &mut ShmSurface,
                    w: i32,
                    h: i32,
                    scroll_y: &mut i32,
                    hover: (i32, i32),
                    copy_r: &mut UiRect,
                    close_r: &mut UiRect,
                    copied: bool| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        let pad = px(14, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let sb_w = px(14, scale);
        let box_r = UiRect::new(
            pad,
            pad,
            (w - pad * 2).max(20),
            (h - strip_h - pad * 2).max(20),
        );
        let rad = ModernTokens::radius_px(pal.tok.r_card, box_r.w, box_r.h, scale);
        fill_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, rad, pal.tok.card);

        let row_h = px(19, scale);
        let inner_pad = px(8, scale);
        let inner_y = box_r.y + inner_pad;
        let inner_h = (box_r.h - inner_pad * 2).max(0);
        let total_h = (lines.len() as i32) * row_h + px(8, scale);
        let max_s = (total_h - inner_h).max(0);
        *scroll_y = (*scroll_y).clamp(0, max_s);
        let vscroll_w = if max_s > 0 { sb_w } else { 0 };
        let text_clip = UiRect::new(
            box_r.x + inner_pad,
            inner_y,
            (box_r.w - inner_pad * 2 - vscroll_w).max(0),
            inner_h,
        );

        for (i, line) in lines.iter().enumerate() {
            let ry = inner_y + (i as i32) * row_h - *scroll_y;
            if ry + row_h <= text_clip.y || ry >= text_clip.bottom() {
                continue;
            }
            draw_text_elided_cy_clipped(
                surf,
                text,
                text_clip.x + px(4, scale),
                ry,
                row_h,
                (text_clip.w - px(8, scale)).max(0),
                text_clip,
                line,
                11.5,
                scale,
                FontRole::Mono,
                pal.field_text,
            );
        }
        if max_s > 0 {
            let sb_r = UiRect::new(box_r.right() - sb_w - px(4, scale), inner_y, sb_w, inner_h);
            draw_vscrollbar_clipped(
                surf,
                sb_r,
                sb_r,
                total_h,
                inner_h,
                *scroll_y,
                sb_r.contains(hover.0, hover.1),
                pal,
            );
        }
        stroke_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, rad, line_t, pal.tok.border);

        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = h - strip_h + (strip_h - bh) / 2;
        let close_w = button_width(text, "Close", false, scale);
        let copy_lbl = if copied { "Copied" } else { "Copy All" };
        let copy_w = button_width(text, copy_lbl, false, scale);
        *close_r = UiRect::new(w - pad - close_w, by, close_w, bh);
        *copy_r = UiRect::new(close_r.x - px(8, scale) - copy_w, by, copy_w, bh);
        draw_button(
            surf,
            text,
            icons,
            *copy_r,
            copy_lbl,
            None,
            true,
            copy_r.contains(hover.0, hover.1),
            false,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            icons,
            *close_r,
            "Close",
            None,
            true,
            close_r.contains(hover.0, hover.1),
            true,
            scale,
            pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(
        &mut surf,
        w,
        h,
        &mut scroll_y,
        hover,
        &mut copy_rect,
        &mut close_rect,
        copied,
    );
    let _ = conn.map_window(win.window);
    let _ = conn.flush();

    loop {
        let Ok(ev) = conn.wait_for_event() else { break };
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::SelectionRequest(req) => {
                clipboard.handle_selection_request(conn, &req);
            }
            Event::SelectionClear(ev) => {
                clipboard.handle_selection_clear(&ev);
            }
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                draw(
                    &mut surf,
                    w,
                    h,
                    &mut scroll_y,
                    hover,
                    &mut copy_rect,
                    &mut close_rect,
                    copied,
                );
            }
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                w = cn.width as i32;
                h = cn.height as i32;
                draw(
                    &mut surf,
                    w,
                    h,
                    &mut scroll_y,
                    hover,
                    &mut copy_rect,
                    &mut close_rect,
                    copied,
                );
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                let ptr = copy_rect.contains(hover.0, hover.1) || close_rect.contains(hover.0, hover.1);
                cursors.set(
                    conn,
                    win.window,
                    if ptr {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                draw(
                    &mut surf,
                    w,
                    h,
                    &mut scroll_y,
                    hover,
                    &mut copy_rect,
                    &mut close_rect,
                    copied,
                );
            }
            Event::ButtonPress(b) if b.event == win.window => {
                if let Some(dir) = WheelCoalescer::dir_from_button(b.detail) {
                    scroll_y -= dir * px(18, scale);
                    draw(
                        &mut surf,
                        w,
                        h,
                        &mut scroll_y,
                        hover,
                        &mut copy_rect,
                        &mut close_rect,
                        copied,
                    );
                }
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                if close_rect.contains(mx, my) {
                    break;
                }
                if copy_rect.contains(mx, my) {
                    clipboard.set_text(conn, parent, content.to_string());
                    copied = true;
                    draw(
                        &mut surf,
                        w,
                        h,
                        &mut scroll_y,
                        hover,
                        &mut copy_rect,
                        &mut close_rect,
                        copied,
                    );
                }
            }
            Event::KeyPress(k) if k.event == win.window => {
                let sym = keycode_keysym(conn, k.detail);
                if sym == 0xff1b {
                    break;
                }
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
}

/// App details dialog for Allowed apps page.
#[allow(clippy::too_many_arguments)]
pub fn show_app_details_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    app_row: &AllowedAppRow,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) {
    let mut lines = vec![
        format!("Name: {}", app_row.name),
        format!(
            "Ports: {}",
            if app_row.ports.is_empty() {
                "Any".into()
            } else {
                app_row.ports.replace('|', ", ")
            }
        ),
    ];
    if !app_row.description.is_empty() {
        lines.push(format!("Description: {}", app_row.description));
    }
    if !app_row.file.is_empty() {
        lines.push(format!("Profile file: /etc/ufw/applications.d/{}", app_row.file));
    }
    if app_row.lan_only {
        lines.push("Scope: Local network only (subnet of connected interfaces)".into());
    }
    if let Some(ref prog) = app_row.program {
        if !prog.is_empty() {
            lines.push(format!("Program: {prog}"));
        }
    }
    let body = lines.join("\n\n");
    show_message_dialog(
        conn,
        screen_num,
        parent,
        text,
        icons,
        &format!("{} Details", app_row.name),
        &body,
        "info",
        scale,
        pal,
        repaint_parent,
    );
}

/// Network category dialog (Private vs Public for a clicked network interface).
#[allow(clippy::too_many_arguments)]
pub fn show_network_category_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    iface: &str,
    current_cat: &str,
    gate: Option<&str>,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> Option<String> {
    let Ok((win, cw, ch, wm_proto, wm_del)) = create_modal(
        conn,
        screen_num,
        parent,
        &format!("Network Profile \u{2014} {iface}"),
        460,
        276,
        scale,
    ) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut chosen_private = current_cat == "private";
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut hover = (-1, -1);
    let mut priv_r = UiRect::default();
    let mut pub_r = UiRect::default();
    let mut ok_r = UiRect::default();
    let mut cancel_r = UiRect::default();
    let mut accepted = false;
    let can_edit = gate.is_none();

    let mut draw = |surf: &mut ShmSurface,
                    w: i32,
                    h: i32,
                    chosen_private: bool,
                    hover: (i32, i32),
                    priv_r: &mut UiRect,
                    pub_r: &mut UiRect,
                    ok_r: &mut UiRect,
                    cancel_r: &mut UiRect| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        let pad = px(16, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let body_clip = UiRect::new(0, 0, w, (h - strip_h).max(0));
        let mut cy = pad;
        let head = format!("Network profile for {iface}");
        cy += draw_wrapped_clipped(
            surf,
            text,
            pad,
            cy,
            (w - pad * 2).max(80),
            body_clip,
            &head,
            15.0,
            scale,
            FontRole::UiBold,
            pal.text,
            false,
        ) + px(12, scale);

        let ctl = px(16, scale);
        let card_pad = px(12, scale);
        let card_w = (w - pad * 2).max(80);
        let card_h = px(66, scale);
        let rad = ModernTokens::radius_px(pal.tok.r_card, card_w, card_h, scale);

        for (is_priv, title_s, desc_s) in [
            (
                true,
                "Private Network",
                "Home or work network where you trust other devices",
            ),
            (
                false,
                "Public Network",
                "Stricter profile — LAN-only apps and discovery stay closed",
            ),
        ] {
            let selected = chosen_private == is_priv;
            let cr = UiRect::new(pad, cy, card_w, card_h);
            let bg = if selected { pal.tok.accent_soft } else { pal.tok.card };
            let bcol = if selected { pal.tok.accent } else { pal.tok.border };
            let bw = if selected { px(2, scale).max(2) } else { line_t };
            fill_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, rad, bg);
            stroke_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, rad, bw, bcol);
            draw_radio_clipped(
                surf,
                cr.x + card_pad,
                cr.y + (card_h - ctl) / 2,
                ctl,
                body_clip,
                selected,
                can_edit,
                pal,
            );
            let tx = cr.x + card_pad + ctl + px(12, scale);
            let tw = (cr.right() - card_pad - tx).max(60);
            draw_text_top_clipped(
                surf,
                text,
                tx,
                cr.y + px(12, scale),
                body_clip,
                title_s,
                13.0,
                scale,
                FontRole::UiBold,
                pal.tok.text,
            );
            draw_wrapped_clipped(
                surf,
                text,
                tx,
                cr.y + px(33, scale),
                tw,
                body_clip,
                desc_s,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.tok.muted,
                false,
            );
            if is_priv {
                *priv_r = cr.intersect(body_clip);
            } else {
                *pub_r = cr.intersect(body_clip);
            }
            cy += card_h + px(10, scale);
        }

        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = h - strip_h + (strip_h - bh) / 2;
        let cw = button_width(text, "Cancel", false, scale);
        let ow = button_width(text, "Save", true, scale);
        *cancel_r = UiRect::new(w - pad - cw, by, cw, bh);
        *ok_r = UiRect::new(cancel_r.x - px(8, scale) - ow, by, ow, bh);
        draw_button(
            surf,
            text,
            icons,
            *ok_r,
            "Save",
            Some("shield_uac"),
            can_edit,
            can_edit && ok_r.contains(hover.0, hover.1),
            true,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            icons,
            *cancel_r,
            "Cancel",
            None,
            true,
            cancel_r.contains(hover.0, hover.1),
            false,
            scale,
            pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(
        &mut surf,
        w,
        h,
        chosen_private,
        hover,
        &mut priv_r,
        &mut pub_r,
        &mut ok_r,
        &mut cancel_r,
    );
    let _ = conn.map_window(win.window);
    let _ = conn.flush();

    loop {
        let Ok(ev) = conn.wait_for_event() else { break };
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                draw(
                    &mut surf,
                    w,
                    h,
                    chosen_private,
                    hover,
                    &mut priv_r,
                    &mut pub_r,
                    &mut ok_r,
                    &mut cancel_r,
                );
            }
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                w = cn.width as i32;
                h = cn.height as i32;
                draw(
                    &mut surf,
                    w,
                    h,
                    chosen_private,
                    hover,
                    &mut priv_r,
                    &mut pub_r,
                    &mut ok_r,
                    &mut cancel_r,
                );
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                let ptr = cancel_r.contains(hover.0, hover.1)
                    || (can_edit
                        && (ok_r.contains(hover.0, hover.1)
                            || priv_r.contains(hover.0, hover.1)
                            || pub_r.contains(hover.0, hover.1)));
                cursors.set(
                    conn,
                    win.window,
                    if ptr {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                draw(
                    &mut surf,
                    w,
                    h,
                    chosen_private,
                    hover,
                    &mut priv_r,
                    &mut pub_r,
                    &mut ok_r,
                    &mut cancel_r,
                );
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                if cancel_r.contains(mx, my) {
                    break;
                }
                if can_edit && priv_r.contains(mx, my) {
                    chosen_private = true;
                    draw(
                        &mut surf,
                        w,
                        h,
                        chosen_private,
                        hover,
                        &mut priv_r,
                        &mut pub_r,
                        &mut ok_r,
                        &mut cancel_r,
                    );
                } else if can_edit && pub_r.contains(mx, my) {
                    chosen_private = false;
                    draw(
                        &mut surf,
                        w,
                        h,
                        chosen_private,
                        hover,
                        &mut priv_r,
                        &mut pub_r,
                        &mut ok_r,
                        &mut cancel_r,
                    );
                } else if can_edit && ok_r.contains(mx, my) {
                    accepted = true;
                    break;
                }
            }
            Event::KeyPress(k) if k.event == win.window => {
                let sym = keycode_keysym(conn, k.detail);
                if sym == 0xff1b {
                    break;
                }
                if sym == 0xff0d && can_edit {
                    accepted = true;
                    break;
                }
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
    if accepted {
        Some(if chosen_private {
            "private".into()
        } else {
            "public".into()
        })
    } else {
        None
    }
}

/// Turn on NFUA Firewall dialog showing proposed allow rules + exact `ufw` commands.
#[allow(clippy::too_many_arguments)]
pub fn show_turn_on_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    plan: &[PlanItem],
    gate: Option<&str>,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> Option<Vec<Value>> {
    let Ok((win, cw, ch, wm_proto, wm_del)) =
        create_modal(conn, screen_num, parent, "Turn on NFUA Firewall", 680, 500, scale)
    else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut chosen: HashSet<String> = plan
        .iter()
        .filter(|p| p.on && !p.exists)
        .map(|p| p.key.clone())
        .collect();
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut scroll_y = 0i32;
    let mut hover = (-1, -1);
    let mut item_rects: Vec<(UiRect, String)> = Vec::new();
    let mut ok_r = UiRect::default();
    let mut cancel_r = UiRect::default();
    let mut accepted = false;
    let can_edit = gate.is_none();

    let mut draw = |surf: &mut ShmSurface,
                    w: i32,
                    h: i32,
                    scroll_y: &mut i32,
                    chosen: &HashSet<String>,
                    hover: (i32, i32),
                    item_rects: &mut Vec<(UiRect, String)>,
                    ok_r: &mut UiRect,
                    cancel_r: &mut UiRect| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        item_rects.clear();
        let pad = px(16, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let sb_w = px(14, scale);
        let body_h = (h - strip_h).max(0);
        let inner_w = (w - pad * 2 - sb_w).max(80);
        let body_clip = UiRect::new(0, 0, (w - sb_w).max(0), body_h);
        let start_y = pad - *scroll_y;
        let mut cy = start_y;

        cy += draw_wrapped_clipped(
            surf,
            text,
            pad,
            cy,
            inner_w,
            body_clip,
            "Proposed Allow Rules Before Enabling",
            15.5,
            scale,
            FontRole::UiBold,
            pal.tok.text,
            false,
        ) + px(6, scale);
        cy += draw_wrapped_clipped(
            surf,
            text,
            pad,
            cy,
            inner_w,
            body_clip,
            "Selected rules are added first, then ufw is enabled (one administrator prompt). Loopback, outgoing connections, and replies are always allowed.",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.tok.muted,
            false,
        ) + px(12, scale);

        let cb_sz = px(16, scale);
        let cpad = px(12, scale);
        if plan.is_empty() {
            let empty_r = UiRect::new(pad, cy, inner_w, px(56, scale));
            draw_card_clipped(surf, empty_r, body_clip, scale, &pal.tok);
            draw_wrapped_clipped(
                surf,
                text,
                pad + cpad,
                cy + cpad,
                (inner_w - cpad * 2).max(40),
                body_clip,
                "No additional allow rules proposed. Turning on will block new unsolicited incoming connections.",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.tok.text,
                false,
            );
            cy += empty_r.h + px(10, scale);
        } else {
            for p in plan {
                let checked = chosen.contains(&p.key) || p.exists;
                let tx = pad + cpad + cb_sz + px(10, scale);
                let tw = (inner_w - cpad * 2 - cb_sz - px(10, scale)).max(80);
                let th = measure_wrapped_height(text, &p.title, tw, 12.5, scale, FontRole::UiBold);
                let wh = measure_wrapped_height(text, &p.why, tw, 11.5, scale, FontRole::UiRegular);
                let cmd_s = p.commands.join("\n");
                let ch_h = measure_wrapped_height(text, &cmd_s, tw - px(14, scale), 11.0, scale, FontRole::Mono);
                let cmd_box_h = ch_h + px(10, scale);
                let row_h = cpad + th + px(4, scale) + wh + px(6, scale) + cmd_box_h + cpad;
                let row_r = UiRect::new(pad, cy, inner_w, row_h);
                let row_vis = row_r.intersect(body_clip);
                if !row_vis.is_empty() {
                    draw_card_clipped(surf, row_r, body_clip, scale, &pal.tok);
                    draw_checkbox_clipped(
                        surf,
                        pad + cpad,
                        cy + cpad + px(1, scale),
                        cb_sz,
                        body_clip,
                        checked,
                        can_edit && !p.exists,
                        pal,
                    );
                    let mut iy = cy + cpad;
                    iy += draw_wrapped_clipped(
                        surf, text, tx, iy, tw, body_clip, &p.title, 12.5, scale, FontRole::UiBold,
                        pal.tok.text, false,
                    ) + px(4, scale);
                    iy += draw_wrapped_clipped(
                        surf, text, tx, iy, tw, body_clip, &p.why, 11.5, scale, FontRole::UiRegular,
                        pal.tok.muted, false,
                    ) + px(6, scale);
                    let cmd_r = UiRect::new(tx, iy, tw, cmd_box_h);
                    let cmd_rad = ModernTokens::radius_px(pal.tok.r_input, cmd_r.w, cmd_r.h, scale);
                    fill_rounded_rect_clipped(surf, cmd_r, cmd_rad, body_clip, pal.tok.card2);
                    stroke_rounded_rect_clipped(surf, cmd_r, cmd_rad, line_t, body_clip, pal.tok.border);
                    draw_wrapped_clipped(
                        surf,
                        text,
                        tx + px(8, scale),
                        iy + px(5, scale),
                        (tw - px(16, scale)).max(40),
                        body_clip,
                        &cmd_s,
                        11.0,
                        scale,
                        FontRole::Mono,
                        pal.tok.muted,
                        false,
                    );
                    if can_edit && !p.exists {
                        item_rects.push((row_vis, p.key.clone()));
                    }
                }
                cy += row_h + px(8, scale);
            }
        }

        let content_h = (cy - start_y) + pad * 2;
        let max_s = (content_h - body_h).max(0);
        *scroll_y = (*scroll_y).clamp(0, max_s);
        if max_s > 0 {
            let sb_r = UiRect::new(w - sb_w, 0, sb_w, body_h);
            draw_vscrollbar_clipped(
                surf,
                sb_r,
                sb_r,
                content_h,
                body_h,
                *scroll_y,
                sb_r.contains(hover.0, hover.1),
                pal,
            );
        }

        surf.fill_rect(0, body_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, body_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = body_h + (strip_h - bh) / 2;
        let cw = button_width(text, "Cancel", false, scale);
        let ow = button_width(text, "Turn On Firewall", true, scale);
        *cancel_r = UiRect::new(w - pad - cw, by, cw, bh);
        *ok_r = UiRect::new(cancel_r.x - px(8, scale) - ow, by, ow, bh);
        draw_button(
            surf,
            text,
            icons,
            *ok_r,
            "Turn On Firewall",
            Some("shield_uac"),
            can_edit,
            can_edit && ok_r.contains(hover.0, hover.1),
            true,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            icons,
            *cancel_r,
            "Cancel",
            None,
            true,
            cancel_r.contains(hover.0, hover.1),
            false,
            scale,
            pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(
        &mut surf,
        w,
        h,
        &mut scroll_y,
        &chosen,
        hover,
        &mut item_rects,
        &mut ok_r,
        &mut cancel_r,
    );
    let _ = conn.map_window(win.window);
    let _ = conn.flush();

    loop {
        let Ok(ev) = conn.wait_for_event() else { break };
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                draw(
                    &mut surf,
                    w,
                    h,
                    &mut scroll_y,
                    &chosen,
                    hover,
                    &mut item_rects,
                    &mut ok_r,
                    &mut cancel_r,
                );
            }
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                w = cn.width as i32;
                h = cn.height as i32;
                draw(
                    &mut surf,
                    w,
                    h,
                    &mut scroll_y,
                    &chosen,
                    hover,
                    &mut item_rects,
                    &mut ok_r,
                    &mut cancel_r,
                );
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                let ptr = cancel_r.contains(hover.0, hover.1)
                    || (can_edit && ok_r.contains(hover.0, hover.1))
                    || item_rects.iter().any(|(r, _)| r.contains(hover.0, hover.1));
                cursors.set(
                    conn,
                    win.window,
                    if ptr {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                draw(
                    &mut surf,
                    w,
                    h,
                    &mut scroll_y,
                    &chosen,
                    hover,
                    &mut item_rects,
                    &mut ok_r,
                    &mut cancel_r,
                );
            }
            Event::ButtonPress(b) if b.event == win.window => {
                if let Some(dir) = WheelCoalescer::dir_from_button(b.detail) {
                    scroll_y -= dir * px(18, scale);
                    draw(
                        &mut surf,
                        w,
                        h,
                        &mut scroll_y,
                        &chosen,
                        hover,
                        &mut item_rects,
                        &mut ok_r,
                        &mut cancel_r,
                    );
                }
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                if cancel_r.contains(mx, my) {
                    break;
                }
                if can_edit && ok_r.contains(mx, my) {
                    accepted = true;
                    break;
                }
                if let Some((_, key)) = item_rects.iter().find(|(r, _)| r.contains(mx, my)).cloned() {
                    if chosen.contains(&key) {
                        chosen.remove(&key);
                    } else {
                        chosen.insert(key);
                    }
                    draw(
                        &mut surf,
                        w,
                        h,
                        &mut scroll_y,
                        &chosen,
                        hover,
                        &mut item_rects,
                        &mut ok_r,
                        &mut cancel_r,
                    );
                }
            }
            Event::KeyPress(k) if k.event == win.window => {
                let sym = keycode_keysym(conn, k.detail);
                if sym == 0xff1b {
                    break;
                }
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();

    if accepted {
        let mut out = Vec::new();
        for p in plan {
            if chosen.contains(&p.key) && !p.exists {
                out.push(p.fields.clone());
                if let Some(ref also) = p.also {
                    out.push(also.clone());
                }
            }
        }
        Some(out)
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub struct FwPropertiesResult {
    pub enabled: bool,
    pub block_private: bool,
    pub block_public: bool,
    pub logging: String,
}

/// NFUA Firewall Properties modal (modernized with `draw_card`, `draw_toggle_switch`, and pill chips).
#[allow(clippy::too_many_arguments)]
pub fn show_fw_properties_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    state: &FirewallState,
    gate: Option<&str>,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> Option<FwPropertiesResult> {
    let Ok((win, cw, ch, wm_proto, wm_del)) = create_modal(
        conn,
        screen_num,
        parent,
        "NFUA Firewall Properties",
        520,
        396,
        scale,
    ) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut res = FwPropertiesResult {
        enabled: state.enabled,
        block_private: state.block_all.private,
        block_public: state.block_all.public,
        logging: state.logging.clone(),
    };
    let can_edit = gate.is_none();
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut hover = (-1, -1);
    let mut accepted = false;
    let mut rects: Vec<(UiRect, &'static str)> = Vec::new();

    let mut draw = |surf: &mut ShmSurface,
                    w: i32,
                    h: i32,
                    res: &FwPropertiesResult,
                    hover: (i32, i32),
                    rects: &mut Vec<(UiRect, &'static str)>| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        rects.clear();
        let pad = px(16, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let body_clip = UiRect::new(0, 0, w, (h - strip_h).max(0));
        let card_w = (w - pad * 2).max(120);
        let cpad = px(14, scale);
        let sw_w = px(44, scale);
        let sw_h = px(22, scale);
        let mut cy = pad;

        // Card 1: Firewall State
        let c1_h = px(68, scale);
        let c1_r = UiRect::new(pad, cy, card_w, c1_h);
        draw_card(surf, c1_r.x, c1_r.y, c1_r.w, c1_r.h, scale, &pal.tok);
        draw_text_top_clipped(
            surf,
            text,
            c1_r.x + cpad,
            c1_r.y + px(14, scale),
            body_clip,
            "Firewall Protection",
            13.5,
            scale,
            FontRole::UiBold,
            pal.tok.text,
        );
        let sub_state = if res.enabled {
            "Active across Private & Public profiles"
        } else {
            "Off (manual mode — incoming traffic unfiltered)"
        };
        draw_text_top_clipped(
            surf,
            text,
            c1_r.x + cpad,
            c1_r.y + px(36, scale),
            body_clip,
            sub_state,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.tok.muted,
        );
        let sw_r = UiRect::new(
            c1_r.right() - cpad - sw_w,
            c1_r.y + (c1_h - sw_h) / 2,
            sw_w,
            sw_h,
        );
        if can_edit && !sw_r.contains(hover.0, hover.1) && sw_r.intersect(body_clip) == sw_r {
            draw_toggle_switch(surf, sw_r.x, sw_r.y, sw_r.w, sw_r.h, res.enabled, &pal.tok);
        } else {
            draw_toggle_modern_clipped(
                surf,
                sw_r,
                body_clip,
                res.enabled,
                can_edit,
                can_edit && sw_r.contains(hover.0, hover.1),
                false,
                &pal.tok,
            );
        }
        if can_edit {
            rects.push((sw_r.intersect(body_clip), "fw_toggle"));
        }
        cy += c1_h + px(12, scale);

        // Card 2: Strict Incoming Blocking
        let c2_h = px(114, scale);
        let c2_r = UiRect::new(pad, cy, card_w, c2_h);
        draw_card(surf, c2_r.x, c2_r.y, c2_r.w, c2_r.h, scale, &pal.tok);
        draw_text_top_clipped(
            surf,
            text,
            c2_r.x + cpad,
            c2_r.y + px(12, scale),
            body_clip,
            "Block All Incoming Connections",
            13.0,
            scale,
            FontRole::UiBold,
            pal.tok.text,
        );
        let row_h = px(34, scale);
        for (idx, (lbl, val, tag)) in [
            ("Private profile: block all incoming (ignore allowed apps)", res.block_private, "block_priv"),
            ("Public profile: block all incoming (ignore allowed apps)", res.block_public, "block_pub"),
        ]
        .iter()
        .enumerate()
        {
            let ry = c2_r.y + px(38, scale) + idx as i32 * row_h;
            let tx = c2_r.x + cpad;
            let t_sw_r = UiRect::new(c2_r.right() - cpad - sw_w, ry + (row_h - sw_h) / 2, sw_w, sw_h);
            draw_text_elided_cy_clipped(
                surf,
                text,
                tx,
                ry,
                row_h,
                (t_sw_r.x - tx - px(10, scale)).max(40),
                body_clip,
                lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                if res.enabled { pal.tok.text } else { pal.disabled_text },
            );
            let en = can_edit && res.enabled;
            draw_toggle_modern_clipped(
                surf,
                t_sw_r,
                body_clip,
                *val,
                en,
                en && t_sw_r.contains(hover.0, hover.1),
                false,
                &pal.tok,
            );
            if en {
                rects.push((t_sw_r.intersect(body_clip), *tag));
            }
        }
        cy += c2_h + px(12, scale);

        // Card 3: Kernel Logging Level
        let c3_h = px(90, scale);
        let c3_r = UiRect::new(pad, cy, card_w, c3_h);
        draw_card(surf, c3_r.x, c3_r.y, c3_r.w, c3_r.h, scale, &pal.tok);
        draw_text_top_clipped(
            surf,
            text,
            c3_r.x + cpad,
            c3_r.y + px(12, scale),
            body_clip,
            "Logging Level (ufw logging)",
            13.0,
            scale,
            FontRole::UiBold,
            pal.tok.text,
        );
        let gap = px(8, scale);
        let pill_w = ((card_w - cpad * 2 - gap * 4) / 5).max(px(48, scale));
        let pill_h = px(30, scale);
        let py = c3_r.y + px(44, scale);
        for (i, &lvl) in LOG_LEVELS.iter().enumerate() {
            let rx = c3_r.x + cpad + i as i32 * (pill_w + gap);
            let r = UiRect::new(rx, py, pill_w, pill_h);
            let r_clip = r.intersect(body_clip);
            let active = res.logging == lvl;
            let hov = can_edit && r_clip.contains(hover.0, hover.1);
            let (bg, bcol, fg) = if active {
                (pal.tok.accent, Some(pal.tok.accent), pal.tok.accent_ink)
            } else if hov {
                (pal.tok.hover, Some(pal.tok.border_strong), pal.tok.text)
            } else {
                (pal.tok.card2, Some(pal.tok.border), pal.tok.muted)
            };
            draw_badge_pill_clipped(surf, text, r, body_clip, lvl, bg, bcol, fg, 12.0, active, scale);
            if can_edit && !r_clip.is_empty() {
                let tag = match i {
                    0 => "log_off",
                    1 => "log_low",
                    2 => "log_medium",
                    3 => "log_high",
                    _ => "log_full",
                };
                rects.push((r_clip, tag));
            }
        }

        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = h - strip_h + (strip_h - bh) / 2;
        let cw = button_width(text, "Cancel", false, scale);
        let ow = button_width(text, "Save Changes", true, scale);
        let cancel_r = UiRect::new(w - pad - cw, by, cw, bh);
        let ok_r = UiRect::new(cancel_r.x - px(8, scale) - ow, by, ow, bh);
        draw_button(
            surf,
            text,
            icons,
            ok_r,
            "Save Changes",
            Some("shield_uac"),
            can_edit,
            can_edit && ok_r.contains(hover.0, hover.1),
            true,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            icons,
            cancel_r,
            "Cancel",
            None,
            true,
            cancel_r.contains(hover.0, hover.1),
            false,
            scale,
            pal,
        );
        if can_edit {
            rects.push((ok_r, "ok"));
        }
        rects.push((cancel_r, "cancel"));
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(&mut surf, w, h, &res, hover, &mut rects);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();

    loop {
        let Ok(ev) = conn.wait_for_event() else { break };
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                draw(&mut surf, w, h, &res, hover, &mut rects);
            }
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                w = cn.width as i32;
                h = cn.height as i32;
                draw(&mut surf, w, h, &res, hover, &mut rects);
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                let ptr = rects.iter().any(|(r, _)| r.contains(hover.0, hover.1));
                cursors.set(
                    conn,
                    win.window,
                    if ptr {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                draw(&mut surf, w, h, &res, hover, &mut rects);
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                if let Some((_, tag)) = rects.iter().rev().find(|(r, _)| r.contains(mx, my)) {
                    match *tag {
                        "cancel" => break,
                        "ok" => {
                            accepted = true;
                            break;
                        }
                        "fw_toggle" => res.enabled = !res.enabled,
                        "block_priv" => res.block_private = !res.block_private,
                        "block_pub" => res.block_public = !res.block_public,
                        "log_off" => res.logging = "off".into(),
                        "log_low" => res.logging = "low".into(),
                        "log_medium" => res.logging = "medium".into(),
                        "log_high" => res.logging = "high".into(),
                        "log_full" => res.logging = "full".into(),
                        _ => {}
                    }
                    draw(&mut surf, w, h, &res, hover, &mut rects);
                }
            }
            Event::KeyPress(k) if k.event == win.window => {
                let sym = keycode_keysym(conn, k.detail);
                if sym == 0xff1b {
                    break;
                }
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
    if accepted {
        Some(res)
    } else {
        None
    }
}

/// Interactive Rule Properties / New Rule dialog (and Add an App when `allow_prefill` is passed).
/// Single-page C6 — Titanium Neon dialog with `12 lpx` cards, quick common-port presets
/// (`SSH 22`, `HTTP 80`, `HTTPS 443`, `Samba 445`, `Custom`), segmented `Allow | Deny | Reject | Limit`
/// and `TCP | UDP | Both` pills, `draw_toggle_switch` Enabled toggle, and clear inline validation.
#[allow(clippy::too_many_arguments)]
pub fn show_rule_editor_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    state: &FirewallState,
    existing: Option<&FwRule>,
    default_dir: &str,
    allow_prefill: Option<&AllowPortSpec>,
    gate: Option<&str>,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> Option<Value> {
    let lan_hit = allow_prefill.and_then(|sp| lan_profile_for(state, &sp.proto, &sp.port));
    let is_readonly = existing
        .map(|r| {
            r.origin == "builtin"
                || r.route
                || r.id.starts_with("block-all-")
                || r.id.starts_with("killswitch-")
        })
        .unwrap_or(false)
        || gate.is_some();

    let title = if allow_prefill.is_some() {
        "Allow an App or Port".to_string()
    } else if let Some(r) = existing {
        format!("{} — Rule Properties", r.name)
    } else if default_dir == "out" {
        "New Outbound Rule".to_string()
    } else {
        "New Inbound Rule".to_string()
    };

    let Ok((win, cw, ch, wm_proto, wm_del)) =
        create_modal(conn, screen_num, parent, &title, 580, 540, scale)
    else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);

    // Editable fields
    let mut name = if let Some(p) = lan_hit {
        if p.title.is_empty() {
            p.name.clone()
        } else {
            p.title.clone()
        }
    } else if let Some(sp) = allow_prefill {
        if sp.name.is_empty() {
            format!("Port {}", sp.port)
        } else {
            sp.name.clone()
        }
    } else if let Some(r) = existing {
        r.name.clone()
    } else {
        String::new()
    };
    let mut ports = if let Some(p) = lan_hit {
        p.ports.replace('|', ", ")
    } else if let Some(sp) = allow_prefill {
        sp.port.replace(':', "-")
    } else if let Some(r) = existing {
        r.local_ports.replace(':', "-")
    } else {
        String::new()
    };
    let mut remote_addrs = existing
        .map(|r| r.remote_addresses.join(", "))
        .unwrap_or_default();
    let mut group = if allow_prefill.is_some() {
        "Allowed apps".to_string()
    } else {
        existing.map(|r| r.group.clone()).unwrap_or_default()
    };
    let mut action = existing
        .map(|r| r.action.clone())
        .unwrap_or_else(|| "allow".into());
    let mut proto = if let Some(sp) = allow_prefill {
        sp.proto.clone()
    } else {
        existing
            .map(|r| r.protocol.clone())
            .unwrap_or_else(|| "tcp".into())
    };
    let mut prof_priv = if allow_prefill.is_some() {
        true
    } else {
        existing
            .map(|r| r.profiles.iter().any(|p| p == "private"))
            .unwrap_or(true)
    };
    let mut prof_pub = if allow_prefill.is_some() {
        false
    } else {
        existing
            .map(|r| r.profiles.iter().any(|p| p == "public"))
            .unwrap_or(true)
    };
    let mut enabled = existing.map(|r| r.enabled).unwrap_or(true);
    let mut focus_field: usize = 0; // 0=name, 1=ports, 2=remote_addrs, 3=group
    let mut err_msg = String::new();
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut hover = (-1, -1);
    let mut rects: Vec<(UiRect, &'static str)> = Vec::new();
    let mut accepted = false;
    let ports_locked =
        lan_hit.is_some() || existing.map(|r| !r.app.is_empty()).unwrap_or(false);

    #[allow(clippy::too_many_arguments)]
    let mut draw = |surf: &mut ShmSurface,
                    w: i32,
                    h: i32,
                    name: &str,
                    ports: &str,
                    remote_addrs: &str,
                    group: &str,
                    action: &str,
                    proto: &str,
                    prof_priv: bool,
                    prof_pub: bool,
                    enabled: bool,
                    focus: usize,
                    err_msg: &str,
                    hover: (i32, i32),
                    rects: &mut Vec<(UiRect, &'static str)>| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        rects.clear();
        let pad = px(16, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let body_clip = UiRect::new(0, 0, w, (h - strip_h).max(0));
        let card_w = (w - pad * 2).max(160);
        let cpad = px(14, scale);
        let lbl_w = px(120, scale);
        let fld_x = pad + cpad + lbl_w;
        let fld_w = (pad + card_w - cpad - fld_x).max(120);
        let fld_h = px(30, scale);
        let mut cy = pad;

        // Optional info/read-only notice banner
        if let Some(lp) = lan_hit {
            let note = format!(
                "Local network only profile ({}): ports are fixed to {}.",
                lp.name,
                lp.ports.replace('|', ", ")
            );
            let nh = measure_wrapped_height(text, &note, card_w - cpad * 2, 11.5, scale, FontRole::UiRegular) + px(16, scale);
            let nr = UiRect::new(pad, cy, card_w, nh);
            let nrad = ModernTokens::radius_px(pal.tok.r_input, nr.w, nr.h, scale);
            fill_rounded_rect(surf, nr.x, nr.y, nr.w, nr.h, nrad, pal.tok.accent_soft);
            stroke_rounded_rect(surf, nr.x, nr.y, nr.w, nr.h, nrad, line_t, pal.tok.accent);
            draw_wrapped_clipped(
                surf, text, nr.x + cpad, nr.y + px(8, scale), (card_w - cpad * 2).max(60),
                body_clip, &note, 11.5, scale, FontRole::UiRegular, pal.tok.text, false,
            );
            cy += nh + px(10, scale);
        } else if is_readonly {
            let note = if gate.is_some() {
                "Read-only automation session: changes are disabled."
            } else {
                "Built-in or system-managed rule (read-only)."
            };
            let nh = px(32, scale);
            let nr = UiRect::new(pad, cy, card_w, nh);
            let nrad = ModernTokens::radius_px(pal.tok.r_input, nr.w, nr.h, scale);
            fill_rounded_rect(surf, nr.x, nr.y, nr.w, nr.h, nrad, pal.cp_warn_bg);
            stroke_rounded_rect(surf, nr.x, nr.y, nr.w, nr.h, nrad, line_t, pal.cp_warn_line);
            draw_text_elided_cy_clipped(
                surf, text, nr.x + cpad, nr.y, nr.h, (nr.w - cpad * 2).max(40), body_clip,
                note, 11.5, scale, FontRole::UiRegular, pal.tok.text,
            );
            cy += nh + px(10, scale);
        }

        // Card 1: Rule Details + Quick Common-Port Presets
        let show_presets = !is_readonly && !ports_locked;
        let preset_h = if show_presets { px(26, scale) + px(10, scale) } else { 0 };
        let c1_h = cpad + (fld_h + px(10, scale)) * 4 + preset_h + px(4, scale);
        let c1_r = UiRect::new(pad, cy, card_w, c1_h);
        draw_card(surf, c1_r.x, c1_r.y, c1_r.w, c1_r.h, scale, &pal.tok);
        let mut iy = cy + cpad;

        let fields: [(&str, &str, usize, bool, &'static str); 4] = [
            ("Rule Name", name, 0, !is_readonly && lan_hit.is_none(), "f_name"),
            ("Local Ports", ports, 1, !is_readonly && !ports_locked, "f_ports"),
            ("Remote Addr", remote_addrs, 2, !is_readonly && lan_hit.is_none(), "f_remote"),
            ("Group", group, 3, !is_readonly && lan_hit.is_none(), "f_group"),
        ];
        for (lbl, val, idx, editable, tag) in fields {
            draw_text_centered_y_clipped(
                surf,
                text,
                pad + cpad,
                iy,
                fld_h,
                UiRect::new(pad + cpad, iy, (lbl_w - px(8, scale)).max(0), fld_h).intersect(body_clip),
                lbl,
                12.0,
                scale,
                FontRole::UiBold,
                pal.tok.muted,
            );
            let r = UiRect::new(fld_x, iy, fld_w, fld_h);
            let r_clip = r.intersect(body_clip);
            let irad = ModernTokens::radius_px(pal.tok.r_input, r.w, r.h, scale);
            let is_foc = editable && focus == idx;
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, irad, pal.field);
            stroke_rounded_rect(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                irad,
                if is_foc { px(2, scale).max(2) } else { line_t },
                if is_foc { pal.field_border_focus } else { pal.field_border },
            );
            let display = if is_foc {
                format!("{val}|")
            } else if val.is_empty() && (idx == 1 || idx == 2) {
                "Any".to_string()
            } else if val.is_empty() && idx == 0 {
                "e.g. Web Server, SSH...".to_string()
            } else {
                val.to_string()
            };
            let fg = if !editable {
                pal.disabled_text
            } else if val.is_empty() && !is_foc {
                pal.tok.muted
            } else {
                pal.field_text
            };
            draw_text_elided_cy_clipped(
                surf,
                text,
                r.x + px(10, scale),
                r.y,
                r.h,
                (r.w - px(20, scale)).max(0),
                r_clip,
                &display,
                12.0,
                scale,
                FontRole::UiRegular,
                fg,
            );
            if editable && !r_clip.is_empty() {
                rects.push((r_clip, tag));
            }
            iy += fld_h + px(10, scale);

            // Quick Common-Port Presets directly under Local Ports
            if idx == 1 && show_presets {
                let ph = px(24, scale);
                draw_text_centered_y_clipped(
                    surf,
                    text,
                    pad + cpad,
                    iy,
                    ph,
                    UiRect::new(pad + cpad, iy, (lbl_w - px(8, scale)).max(0), ph).intersect(body_clip),
                    "Presets",
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.muted,
                );
                let mut px_cur = fld_x;
                for &(plbl, pport, ptag) in &[
                    ("SSH 22", "22", "pre_ssh"),
                    ("HTTP 80", "80", "pre_http"),
                    ("HTTPS 443", "443", "pre_https"),
                    ("Samba 445", "445", "pre_samba"),
                    ("Custom", "", "pre_custom"),
                ] {
                    let pw = text.measure_width(plbl, 11.0, scale, FontRole::UiBold) + px(16, scale);
                    if px_cur + pw > fld_x + fld_w + px(4, scale) {
                        break;
                    }
                    let pr = UiRect::new(px_cur, iy, pw, ph);
                    let active = !pport.is_empty() && ports.trim() == pport && proto == "tcp";
                    let phov = pr.intersect(body_clip).contains(hover.0, hover.1);
                    let (bg, bcol, fg) = if active {
                        (pal.tok.accent_soft, Some(pal.tok.accent), pal.tok.accent)
                    } else if phov {
                        (pal.tok.hover, Some(pal.tok.border_strong), pal.tok.text)
                    } else {
                        (pal.tok.card2, Some(pal.tok.border), pal.tok.muted)
                    };
                    draw_badge_pill_clipped(surf, text, pr, body_clip, plbl, bg, bcol, fg, 11.0, active, scale);
                    rects.push((pr.intersect(body_clip), ptag));
                    px_cur += pw + px(6, scale);
                }
                iy += ph + px(10, scale);
            }
        }
        cy += c1_h + px(12, scale);

        // Card 2: Action, Protocol & Profiles / Enabled
        let row_sp = px(38, scale);
        let c2_h = cpad * 2 + row_sp * 3 - px(6, scale);
        let c2_r = UiRect::new(pad, cy, card_w, c2_h);
        draw_card(surf, c2_r.x, c2_r.y, c2_r.w, c2_r.h, scale, &pal.tok);
        let mut py = cy + cpad;
        let pill_h = px(28, scale);

        // Action segmented pills (Allow | Deny | Reject | Limit)
        draw_text_centered_y_clipped(
            surf, text, pad + cpad, py, pill_h,
            UiRect::new(pad + cpad, py, (lbl_w - px(8, scale)).max(0), pill_h).intersect(body_clip),
            "Action", 12.0, scale, FontRole::UiBold, pal.tok.muted,
        );
        let act_en = !is_readonly && allow_prefill.is_none();
        let act_items: &[(&str, &str, &'static str, (u8, u8, u8))] = &[
            ("allow", "Allow", "a_allow", pal.tok.success),
            ("deny", "Deny", "a_deny", pal.tok.danger),
            ("reject", "Reject", "a_reject", pal.tok.danger),
            ("limit", "Limit", "a_limit", pal.tok.warning),
        ];
        let act_gap = px(6, scale);
        let act_w = ((fld_w - act_gap * 3) / 4).max(px(62, scale));
        for (i, &(a_val, a_lbl, tag, sem_col)) in act_items.iter().enumerate() {
            let r = UiRect::new(fld_x + i as i32 * (act_w + act_gap), py, act_w, pill_h);
            let r_clip = r.intersect(body_clip);
            let active = action == a_val;
            let hov = act_en && r_clip.contains(hover.0, hover.1);
            let (bg, bcol, fg) = if active {
                (
                    mix_rgb(pal.tok.card, sem_col, if pal.is_light { 0.16 } else { 0.26 }),
                    Some(sem_col),
                    sem_col,
                )
            } else if hov {
                (pal.tok.hover, Some(pal.tok.border_strong), pal.tok.text)
            } else {
                (
                    pal.tok.card2,
                    Some(pal.tok.border),
                    if act_en { pal.tok.muted } else { pal.disabled_text },
                )
            };
            draw_badge_pill_clipped(surf, text, r, body_clip, a_lbl, bg, bcol, fg, 12.0, active, scale);
            if act_en && !r_clip.is_empty() {
                rects.push((r_clip, tag));
            }
        }
        py += row_sp;

        // Protocol segmented pills (TCP | UDP | Both)
        draw_text_centered_y_clipped(
            surf, text, pad + cpad, py, pill_h,
            UiRect::new(pad + cpad, py, (lbl_w - px(8, scale)).max(0), pill_h).intersect(body_clip),
            "Protocol", 12.0, scale, FontRole::UiBold, pal.tok.muted,
        );
        let proto_en = !is_readonly && !ports_locked;
        let proto_w = ((fld_w - act_gap * 2) / 3).min(px(108, scale)).max(px(66, scale));
        for (i, &(p_val, p_lbl, tag)) in [
            ("tcp", "TCP", "p_tcp"),
            ("udp", "UDP", "p_udp"),
            ("any", "Both", "p_any"),
        ]
        .iter()
        .enumerate()
        {
            let r = UiRect::new(fld_x + i as i32 * (proto_w + act_gap), py, proto_w, pill_h);
            let r_clip = r.intersect(body_clip);
            let active = proto == p_val;
            let hov = proto_en && r_clip.contains(hover.0, hover.1);
            let (bg, bcol, fg) = if active {
                (pal.tok.accent, Some(pal.tok.accent), pal.tok.accent_ink)
            } else if hov {
                (pal.tok.hover, Some(pal.tok.border_strong), pal.tok.text)
            } else {
                (
                    pal.tok.card2,
                    Some(pal.tok.border),
                    if proto_en { pal.tok.muted } else { pal.disabled_text },
                )
            };
            draw_badge_pill_clipped(surf, text, r, body_clip, p_lbl, bg, bcol, fg, 12.0, active, scale);
            if proto_en && !r_clip.is_empty() {
                rects.push((r_clip, tag));
            }
        }
        py += row_sp;

        // Profiles + Enabled toggle switch
        draw_text_centered_y_clipped(
            surf, text, pad + cpad, py, pill_h,
            UiRect::new(pad + cpad, py, (lbl_w - px(8, scale)).max(0), pill_h).intersect(body_clip),
            "Profiles", 12.0, scale, FontRole::UiBold, pal.tok.muted,
        );
        let ctl = px(15, scale);
        let pr1 = UiRect::new(fld_x, py, px(92, scale), pill_h);
        draw_checkbox_clipped(surf, pr1.x, py + (pill_h - ctl) / 2, ctl, body_clip, prof_priv, !is_readonly, pal);
        draw_text_centered_y_clipped(
            surf, text, pr1.x + ctl + px(7, scale), py, pill_h, pr1.intersect(body_clip),
            "Private", 12.0, scale, FontRole::UiRegular, pal.tok.text,
        );
        let pr2 = UiRect::new(fld_x + px(100, scale), py, px(88, scale), pill_h);
        draw_checkbox_clipped(surf, pr2.x, py + (pill_h - ctl) / 2, ctl, body_clip, prof_pub, !is_readonly, pal);
        draw_text_centered_y_clipped(
            surf, text, pr2.x + ctl + px(7, scale), py, pill_h, pr2.intersect(body_clip),
            "Public", 12.0, scale, FontRole::UiRegular, pal.tok.text,
        );

        let sw_w = px(42, scale);
        let sw_h = px(22, scale);
        let en_lbl_w = text.measure_width("Enabled", 12.0, scale, FontRole::UiBold);
        let sw_x = fld_x + fld_w - sw_w;
        let sw_r = UiRect::new(sw_x, py + (pill_h - sw_h) / 2, sw_w, sw_h);
        draw_text_centered_y_clipped(
            surf,
            text,
            sw_x - en_lbl_w - px(10, scale),
            py,
            pill_h,
            body_clip,
            "Enabled",
            12.0,
            scale,
            FontRole::UiBold,
            pal.tok.muted,
        );
        if !is_readonly && !sw_r.contains(hover.0, hover.1) && sw_r.intersect(body_clip) == sw_r {
            draw_toggle_switch(surf, sw_r.x, sw_r.y, sw_r.w, sw_r.h, enabled, &pal.tok);
        } else {
            draw_toggle_modern_clipped(
                surf,
                sw_r,
                body_clip,
                enabled,
                !is_readonly,
                !is_readonly && sw_r.contains(hover.0, hover.1),
                false,
                &pal.tok,
            );
        }
        if !is_readonly {
            rects.push((pr1.intersect(body_clip), "prof_priv"));
            rects.push((pr2.intersect(body_clip), "prof_pub"));
            rects.push((sw_r.intersect(body_clip), "enabled"));
        }
        cy += c2_h + px(10, scale);

        // Clear inline validation banner
        if !err_msg.is_empty() {
            let eh = measure_wrapped_height(text, err_msg, (card_w - cpad * 2).max(80), 11.5, scale, FontRole::UiBold)
                + px(14, scale);
            let er = UiRect::new(pad, cy, card_w, eh);
            let erad = ModernTokens::radius_px(pal.tok.r_input, er.w, er.h, scale);
            let ebg = mix_rgb(pal.tok.card, pal.tok.danger, if pal.is_light { 0.12 } else { 0.22 });
            fill_rounded_rect_clipped(surf, er, erad, body_clip, ebg);
            stroke_rounded_rect_clipped(surf, er, erad, line_t, body_clip, pal.tok.danger);
            draw_wrapped_clipped(
                surf,
                text,
                er.x + cpad,
                er.y + px(7, scale),
                (card_w - cpad * 2).max(60),
                body_clip,
                err_msg,
                11.5,
                scale,
                FontRole::UiBold,
                if pal.is_light { pal.tok.danger } else { (255, 190, 190) },
                false,
            );
        }

        // Bottom footer strip
        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = h - strip_h + (strip_h - bh) / 2;
        let cancel_lbl = if is_readonly { "Close" } else { "Cancel" };
        let cw = button_width(text, cancel_lbl, false, scale);
        let cancel_r = UiRect::new(w - pad - cw, by, cw, bh);
        if !is_readonly {
            let ok_lbl = if allow_prefill.is_some() {
                "Add Rule"
            } else if existing.is_some() {
                "Save Rule"
            } else {
                "Create Rule"
            };
            let ow = button_width(text, ok_lbl, true, scale);
            let ok_r = UiRect::new(cancel_r.x - px(8, scale) - ow, by, ow, bh);
            draw_button(
                surf,
                text,
                icons,
                ok_r,
                ok_lbl,
                Some("shield_uac"),
                true,
                ok_r.contains(hover.0, hover.1),
                true,
                scale,
                pal,
            );
            rects.push((ok_r, "ok"));
        }
        draw_button(
            surf,
            text,
            icons,
            cancel_r,
            cancel_lbl,
            None,
            true,
            cancel_r.contains(hover.0, hover.1),
            is_readonly,
            scale,
            pal,
        );
        rects.push((cancel_r, "cancel"));
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(
        &mut surf,
        w,
        h,
        &name,
        &ports,
        &remote_addrs,
        &group,
        &action,
        &proto,
        prof_priv,
        prof_pub,
        enabled,
        focus_field,
        &err_msg,
        hover,
        &mut rects,
    );
    let _ = conn.map_window(win.window);
    let _ = conn.flush();

    let try_accept = |name: &str,
                      ports: &str,
                      remote_addrs: &str,
                      prof_priv: bool,
                      prof_pub: bool,
                      err_msg: &mut String|
     -> bool {
        if lan_hit.is_none() {
            if let Err(e) = check_name(name) {
                *err_msg = e;
                return false;
            }
            if !ports_locked {
                if let Err(e) = check_ports(ports) {
                    *err_msg = e;
                    return false;
                }
            }
            if let Err(e) = check_addresses(remote_addrs) {
                *err_msg = e;
                return false;
            }
        }
        if !prof_priv && !prof_pub {
            *err_msg = "Select at least one network profile (Private or Public).".into();
            return false;
        }
        err_msg.clear();
        true
    };

    loop {
        let Ok(ev) = conn.wait_for_event() else { break };
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                draw(
                    &mut surf,
                    w,
                    h,
                    &name,
                    &ports,
                    &remote_addrs,
                    &group,
                    &action,
                    &proto,
                    prof_priv,
                    prof_pub,
                    enabled,
                    focus_field,
                    &err_msg,
                    hover,
                    &mut rects,
                );
            }
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                w = cn.width as i32;
                h = cn.height as i32;
                draw(
                    &mut surf,
                    w,
                    h,
                    &name,
                    &ports,
                    &remote_addrs,
                    &group,
                    &action,
                    &proto,
                    prof_priv,
                    prof_pub,
                    enabled,
                    focus_field,
                    &err_msg,
                    hover,
                    &mut rects,
                );
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                let ck = match rects
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(hover.0, hover.1))
                    .map(|(_, t)| *t)
                {
                    Some("f_name" | "f_ports" | "f_remote" | "f_group") => CursorKind::Text,
                    Some(_) => CursorKind::Pointer,
                    None => CursorKind::Arrow,
                };
                cursors.set(conn, win.window, ck);
                draw(
                    &mut surf,
                    w,
                    h,
                    &name,
                    &ports,
                    &remote_addrs,
                    &group,
                    &action,
                    &proto,
                    prof_priv,
                    prof_pub,
                    enabled,
                    focus_field,
                    &err_msg,
                    hover,
                    &mut rects,
                );
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                if let Some((_, tag)) = rects.iter().rev().find(|(r, _)| r.contains(mx, my)) {
                    let apply_preset = |name: &mut String,
                                        ports: &mut String,
                                        proto: &mut String,
                                        p_name: &str,
                                        p_port: &str| {
                        *ports = p_port.into();
                        *proto = "tcp".into();
                        let cur = name.trim();
                        if cur.is_empty() || matches!(cur, "SSH" | "HTTP" | "HTTPS" | "Samba") {
                            *name = p_name.into();
                        }
                    };
                    match *tag {
                        "cancel" => break,
                        "ok" => {
                            if try_accept(&name, &ports, &remote_addrs, prof_priv, prof_pub, &mut err_msg) {
                                accepted = true;
                                break;
                            }
                        }
                        "f_name" => focus_field = 0,
                        "f_ports" => focus_field = 1,
                        "f_remote" => focus_field = 2,
                        "f_group" => focus_field = 3,
                        "pre_ssh" => apply_preset(&mut name, &mut ports, &mut proto, "SSH", "22"),
                        "pre_http" => apply_preset(&mut name, &mut ports, &mut proto, "HTTP", "80"),
                        "pre_https" => apply_preset(&mut name, &mut ports, &mut proto, "HTTPS", "443"),
                        "pre_samba" => apply_preset(&mut name, &mut ports, &mut proto, "Samba", "445"),
                        "pre_custom" => {
                            focus_field = 1;
                        }
                        "p_tcp" => proto = "tcp".into(),
                        "p_udp" => proto = "udp".into(),
                        "p_any" => proto = "any".into(),
                        "a_allow" => action = "allow".into(),
                        "a_deny" => action = "deny".into(),
                        "a_reject" => action = "reject".into(),
                        "a_limit" => action = "limit".into(),
                        "prof_priv" => prof_priv = !prof_priv,
                        "prof_pub" => prof_pub = !prof_pub,
                        "enabled" => enabled = !enabled,
                        _ => {}
                    }
                    draw(
                        &mut surf,
                        w,
                        h,
                        &name,
                        &ports,
                        &remote_addrs,
                        &group,
                        &action,
                        &proto,
                        prof_priv,
                        prof_pub,
                        enabled,
                        focus_field,
                        &err_msg,
                        hover,
                        &mut rects,
                    );
                }
            }
            Event::KeyPress(k) if k.event == win.window => {
                let sym = keycode_keysym(conn, k.detail);
                if sym == 0xff1b {
                    break;
                }
                if sym == 0xff09 {
                    focus_field = (focus_field + 1) % 4;
                } else if sym == 0xff0d && !is_readonly {
                    if try_accept(&name, &ports, &remote_addrs, prof_priv, prof_pub, &mut err_msg) {
                        accepted = true;
                        break;
                    }
                } else if !is_readonly {
                    let target: Option<&mut String> = match focus_field {
                        0 if lan_hit.is_none() => Some(&mut name),
                        1 if !ports_locked => Some(&mut ports),
                        2 if lan_hit.is_none() => Some(&mut remote_addrs),
                        3 if lan_hit.is_none() => Some(&mut group),
                        _ => None,
                    };
                    if let Some(buf) = target {
                        if sym == 0xff08 {
                            buf.pop();
                        } else {
                            let shift = u16::from(k.state) & 1 != 0;
                            if let Some(ch) = keycode_to_char(conn, k.detail, shift) {
                                if buf.len() < 80 {
                                    buf.push(ch);
                                }
                            }
                        }
                    }
                }
                draw(
                    &mut surf,
                    w,
                    h,
                    &name,
                    &ports,
                    &remote_addrs,
                    &group,
                    &action,
                    &proto,
                    prof_priv,
                    prof_pub,
                    enabled,
                    focus_field,
                    &err_msg,
                    hover,
                    &mut rects,
                );
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();

    if !accepted {
        return None;
    }
    if let Some(lp) = lan_hit {
        return Some(json!({
            "app_key": format!("app:{}", lp.name),
            "name": name,
            "private": prof_priv,
            "public": prof_pub,
        }));
    }
    let mut profs = Vec::new();
    if prof_priv {
        profs.push("private");
    }
    if prof_pub {
        profs.push("public");
    }
    let clean_ports = if ports_locked {
        String::new()
    } else {
        check_ports(&ports).unwrap_or_default()
    };
    let mut obj = json!({
        "name": name.trim(),
        "group": group.trim(),
        "direction": existing.map(|r| r.direction.as_str()).unwrap_or(default_dir),
        "action": action,
        "protocol": if ports_locked { "any" } else { proto.as_str() },
        "local_ports": clean_ports,
        "remote_addresses": remote_addrs.trim(),
        "profiles": profs,
        "enabled": enabled,
    });
    if let Some(r) = existing {
        if !r.app.is_empty() {
            obj["app"] = json!(r.app);
        }
        if !r.program.is_empty() {
            obj["program"] = json!(r.program);
        }
    } else if let Some(sp) = allow_prefill {
        if !sp.program.is_empty() {
            obj["program"] = json!(sp.program);
        }
    }
    Some(obj)
}

fn browse_for_program() -> Option<String> {
    if let Ok(out) = Command::new("nfua-filedialog")
        .args([
            "--open",
            "--title",
            "Browse for an app",
            "--dir",
            "/usr/bin",
            "--filter",
            "All files|*",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(p);
            }
        }
        return None;
    }
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            "--title=Browse for an app",
            "--filename=/usr/bin/",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(p);
            }
        }
    }
    None
}

/// C6 — Titanium Neon "Add an app" modal: pick from currently listening apps or browse an
/// executable, auto-detect listening ports, choose Protocol & Private/Public network types.
#[allow(clippy::too_many_arguments)]
pub fn show_add_app_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    state: &FirewallState,
    prefill: Option<&AllowPortSpec>,
    gate: Option<&str>,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> Option<Value> {
    let lan_hit = prefill.and_then(|sp| lan_profile_for(state, &sp.proto, &sp.port).cloned());
    let apps: Vec<ListeningApp> = listening_apps();

    let mut path_str = prefill.map(|s| s.program.clone()).unwrap_or_default();
    let mut name_str = prefill.map(|s| s.name.clone()).unwrap_or_default();
    let mut proto = prefill
        .map(|s| s.proto.clone())
        .unwrap_or_else(|| "any".into());
    let mut ports_str = prefill
        .map(|s| s.port.replace(':', "-"))
        .unwrap_or_default();
    let mut prof_priv = true;
    let mut prof_pub = false;
    let mut selected_app: Option<usize> = None;
    let mut list_scroll = 0i32;
    let mut focus_field: usize = 0; // 0=path, 1=name, 2=ports
    let mut err_msg = String::new();
    let is_locked = lan_hit.is_some();

    let Ok((win, cw, ch, wm_proto, wm_del)) =
        create_modal(conn, screen_num, parent, "Add an app", 560, 520, scale)
    else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut hover = (-1, -1);
    let mut rects: Vec<(UiRect, String)> = Vec::new();
    let mut list_box = UiRect::default();
    let mut accepted = false;

    let mut draw = |surf: &mut ShmSurface,
                    w: i32,
                    h: i32,
                    path_str: &str,
                    name_str: &str,
                    proto: &str,
                    ports_str: &str,
                    prof_priv: bool,
                    prof_pub: bool,
                    selected_app: Option<usize>,
                    list_scroll: i32,
                    focus_field: usize,
                    err_msg: &str,
                    hover: (i32, i32),
                    rects: &mut Vec<(UiRect, String)>,
                    list_box: &mut UiRect| {
        rects.clear();
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        let pad = px(16, scale);
        let cpad = px(14, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let card_w = (w - pad * 2).max(160);
        let body_clip = UiRect::new(0, 0, w, (h - strip_h).max(40));
        let mut cy = pad;

        if let Some(lp) = lan_hit.as_ref() {
            let note = format!(
                "Local network only: \u{201c}{}\u{201d} is allowed only from local subnets of the chosen network types.",
                lp.title
            );
            let nh = measure_wrapped_height(text, &note, (card_w - cpad * 2).max(80), 11.5, scale, FontRole::UiRegular)
                + px(16, scale);
            let nr = UiRect::new(pad, cy, card_w, nh);
            draw_card_clipped(surf, nr, body_clip, scale, &pal.tok);
            draw_wrapped_clipped(
                surf, text, nr.x + cpad, nr.y + px(8, scale), (card_w - cpad * 2).max(80),
                body_clip, &note, 11.5, scale, FontRole::UiRegular, pal.tok.accent, false,
            );
            cy += nh + px(10, scale);
        }

        // Card 1: Currently listening apps
        let row_h = px(28, scale);
        let list_h = px(116, scale);
        let c1_h = px(34, scale) + list_h + cpad;
        let c1 = UiRect::new(pad, cy, card_w, c1_h);
        draw_card_clipped(surf, c1, body_clip, scale, &pal.tok);
        draw_text_top_clipped(
            surf, text, c1.x + cpad, c1.y + px(10, scale), body_clip,
            "Apps listening on the network now", 12.0, scale, FontRole::UiBold, pal.tok.text,
        );
        let lb = UiRect::new(c1.x + cpad, c1.y + px(32, scale), (card_w - cpad * 2).max(80), list_h);
        *list_box = lb;
        let lrad = ModernTokens::radius_px(pal.tok.r_input, lb.w, lb.h, scale);
        fill_rounded_rect_clipped(surf, lb, lrad, body_clip, pal.tok.card2);
        stroke_rounded_rect_clipped(surf, lb, lrad, line_t, body_clip, pal.tok.border);

        if apps.is_empty() {
            draw_text_centered_y_clipped(
                surf, text, lb.x + px(10, scale), lb.y, lb.h, lb.intersect(body_clip),
                "(none of your programs is listening on the network right now)",
                11.5, scale, FontRole::UiRegular, pal.tok.muted,
            );
        } else {
            let clip_l = lb.intersect(body_clip);
            let mut ry = lb.y - list_scroll;
            for (idx, app) in apps.iter().enumerate() {
                let rr = UiRect::new(lb.x + px(2, scale), ry, (lb.w - px(14, scale)).max(40), row_h);
                if rr.bottom() > clip_l.y && rr.y < clip_l.bottom() {
                    let is_sel = selected_app == Some(idx);
                    let is_hov = !is_locked && rr.intersect(clip_l).contains(hover.0, hover.1);
                    if is_sel {
                        fill_rounded_rect_clipped(surf, rr, px(4, scale), clip_l, pal.tok.accent_soft);
                    } else if is_hov {
                        fill_rounded_rect_clipped(surf, rr, px(4, scale), clip_l, pal.tok.card);
                    }
                    let line = format!("{}  ({})", app.name, app.summary);
                    draw_text_elided_cy_clipped(
                        surf, text, rr.x + px(8, scale), rr.y, rr.h,
                        (rr.w - px(16, scale)).max(20), clip_l, &line,
                        11.5, scale, if is_sel { FontRole::UiBold } else { FontRole::UiRegular },
                        if is_sel { pal.tok.accent } else { pal.tok.text },
                    );
                    if !is_locked {
                        rects.push((rr.intersect(clip_l), format!("app:{idx}")));
                    }
                }
                ry += row_h;
            }
            let total_h = apps.len() as i32 * row_h;
            if total_h > lb.h {
                let sb = UiRect::new(lb.right() - px(10, scale), lb.y + px(2, scale), px(8, scale), lb.h - px(4, scale));
                draw_vscrollbar_clipped(surf, sb, clip_l, total_h, lb.h, list_scroll, sb.contains(hover.0, hover.1), pal);
            }
        }
        cy += c1_h + px(10, scale);

        // Card 2: App path, Name, Protocol, Ports, Network types
        let lbl_w = px(92, scale);
        let fld_x = pad + cpad + lbl_w;
        let fld_w = (card_w - cpad * 2 - lbl_w).max(120);
        let inp_h = px(28, scale);
        let row_sp = px(36, scale);
        let c2_h = cpad * 2 + row_sp * 5 + px(22, scale);
        let c2 = UiRect::new(pad, cy, card_w, c2_h);
        draw_card_clipped(surf, c2, body_clip, scale, &pal.tok);

        let mut py = c2.y + cpad;
        let browse_w = button_width(text, "Browse...", false, scale);
        let path_w = (fld_w - browse_w - px(8, scale)).max(80);
        let draw_input = |surf: &mut ShmSurface,
                          text: &mut TextEngine,
                          label: &str,
                          val: &str,
                          placeholder: &str,
                          y: i32,
                          iw: i32,
                          focused: bool,
                          tag: &str,
                          rects: &mut Vec<(UiRect, String)>| {
            draw_text_centered_y_clipped(
                surf, text, pad + cpad, y, inp_h,
                UiRect::new(pad + cpad, y, (lbl_w - px(8, scale)).max(0), inp_h).intersect(body_clip),
                label, 12.0, scale, FontRole::UiBold, pal.tok.muted,
            );
            let ir = UiRect::new(fld_x, y, iw, inp_h);
            let rad = ModernTokens::radius_px(pal.tok.r_input, ir.w, ir.h, scale);
            fill_rounded_rect_clipped(surf, ir, rad, body_clip, pal.tok.card2);
            stroke_rounded_rect_clipped(
                surf, ir, rad, line_t, body_clip,
                if focused && !is_locked { pal.tok.accent } else { pal.tok.border },
            );
            let disp = if val.is_empty() && !focused { placeholder } else { val };
            let col = if val.is_empty() && !focused { pal.tok.muted } else { pal.tok.text };
            let shown = if focused && !is_locked { format!("{val}|") } else { disp.to_string() };
            draw_text_elided_cy_clipped(
                surf, text, ir.x + px(8, scale), ir.y, ir.h, (ir.w - px(16, scale)).max(20),
                ir.intersect(body_clip), &shown, 12.0, scale, FontRole::UiRegular, col,
            );
            if !is_locked {
                rects.push((ir.intersect(body_clip), tag.to_string()));
            }
        };

        draw_input(surf, text, "Path", path_str, "/usr/bin/app (optional)", py, path_w, focus_field == 0, "field:0", rects);
        let br_r = UiRect::new(fld_x + path_w + px(8, scale), py, browse_w, inp_h);
        draw_button(
            surf, text, icons, br_r, "Browse...", None, !is_locked,
            !is_locked && br_r.contains(hover.0, hover.1), false, scale, pal,
        );
        if !is_locked {
            rects.push((br_r.intersect(body_clip), "browse".into()));
        }
        py += row_sp;

        draw_input(surf, text, "Name", name_str, "Rule display name", py, fld_w, focus_field == 1, "field:1", rects);
        py += row_sp;

        // Protocol pills
        draw_text_centered_y_clipped(
            surf, text, pad + cpad, py, inp_h,
            UiRect::new(pad + cpad, py, (lbl_w - px(8, scale)).max(0), inp_h).intersect(body_clip),
            "Protocol", 12.0, scale, FontRole::UiBold, pal.tok.muted,
        );
        let p_opts = [("any", "TCP and UDP"), ("tcp", "TCP"), ("udp", "UDP")];
        let mut px_cur = fld_x;
        for (pk, plbl) in p_opts {
            let pw = text.measure_width(plbl, 11.5, scale, FontRole::UiBold) + px(22, scale);
            let pr = UiRect::new(px_cur, py, pw, inp_h);
            let active = proto == pk;
            let hov = !is_locked && pr.contains(hover.0, hover.1);
            let rad = ModernTokens::radius_px(pal.tok.r_input, pr.w, pr.h, scale);
            let bg = if active {
                pal.tok.accent_soft
            } else if hov {
                pal.tok.card2
            } else {
                pal.tok.card
            };
            let brd = if active { pal.tok.accent } else { pal.tok.border };
            fill_rounded_rect_clipped(surf, pr, rad, body_clip, bg);
            stroke_rounded_rect_clipped(surf, pr, rad, line_t, body_clip, brd);
            draw_text_centered_y_clipped(
                surf, text, pr.x + px(11, scale), pr.y, pr.h, pr.intersect(body_clip),
                plbl, 11.5, scale, FontRole::UiBold,
                if active { pal.tok.accent } else { pal.tok.text },
            );
            if !is_locked {
                rects.push((pr.intersect(body_clip), format!("proto:{pk}")));
            }
            px_cur += pw + px(8, scale);
        }
        py += row_sp;

        draw_input(surf, text, "Ports", ports_str, "e.g. 51413 or 27031-27036", py, fld_w, focus_field == 2, "field:2", rects);
        py += row_sp;

        // Network types checkboxes
        draw_text_centered_y_clipped(
            surf, text, pad + cpad, py, inp_h,
            UiRect::new(pad + cpad, py, (lbl_w - px(8, scale)).max(0), inp_h).intersect(body_clip),
            "Networks", 12.0, scale, FontRole::UiBold, pal.tok.muted,
        );
        let ctl = px(15, scale);
        let pr1 = UiRect::new(fld_x, py, px(108, scale), inp_h);
        draw_checkbox_clipped(surf, pr1.x, py + (inp_h - ctl) / 2, ctl, body_clip, prof_priv, true, pal);
        draw_text_centered_y_clipped(
            surf, text, pr1.x + ctl + px(7, scale), py, inp_h, pr1.intersect(body_clip),
            "Private", 12.0, scale, FontRole::UiRegular, pal.tok.text,
        );
        let pr2 = UiRect::new(fld_x + px(116, scale), py, px(108, scale), inp_h);
        draw_checkbox_clipped(surf, pr2.x, py + (inp_h - ctl) / 2, ctl, body_clip, prof_pub, true, pal);
        draw_text_centered_y_clipped(
            surf, text, pr2.x + ctl + px(7, scale), py, inp_h, pr2.intersect(body_clip),
            "Public", 12.0, scale, FontRole::UiRegular, pal.tok.text,
        );
        rects.push((pr1.intersect(body_clip), "prof_priv".into()));
        rects.push((pr2.intersect(body_clip), "prof_pub".into()));
        py += row_sp;

        draw_text_elided_cy_clipped(
            surf, text, pad + cpad, py, px(20, scale), (card_w - cpad * 2).max(80),
            body_clip, "ufw filters by port: running apps have their listening ports filled in automatically.",
            11.0, scale, FontRole::UiRegular, pal.tok.muted,
        );
        cy += c2_h + px(8, scale);

        if !err_msg.is_empty() {
            let eh = measure_wrapped_height(text, err_msg, (card_w - cpad * 2).max(80), 11.5, scale, FontRole::UiBold)
                + px(12, scale);
            let er = UiRect::new(pad, cy, card_w, eh);
            let erad = ModernTokens::radius_px(pal.tok.r_input, er.w, er.h, scale);
            let ebg = mix_rgb(pal.tok.card, pal.tok.danger, if pal.is_light { 0.12 } else { 0.22 });
            fill_rounded_rect_clipped(surf, er, erad, body_clip, ebg);
            stroke_rounded_rect_clipped(surf, er, erad, line_t, body_clip, pal.tok.danger);
            draw_wrapped_clipped(
                surf, text, er.x + cpad, er.y + px(6, scale), (card_w - cpad * 2).max(60),
                body_clip, err_msg, 11.5, scale, FontRole::UiBold,
                if pal.is_light { pal.tok.danger } else { (255, 190, 190) }, false,
            );
        }

        // Bottom strip
        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = h - strip_h + (strip_h - bh) / 2;
        let cw_b = button_width(text, "Cancel", false, scale);
        let cancel_r = UiRect::new(w - pad - cw_b, by, cw_b, bh);
        let ok_enabled = gate.is_none();
        let ow = button_width(text, "Add", true, scale);
        let ok_r = UiRect::new(cancel_r.x - px(8, scale) - ow, by, ow, bh);
        draw_button(
            surf, text, icons, ok_r, "Add", Some("shield_uac"), ok_enabled,
            ok_enabled && ok_r.contains(hover.0, hover.1), true, scale, pal,
        );
        draw_button(
            surf, text, icons, cancel_r, "Cancel", None, true,
            cancel_r.contains(hover.0, hover.1), false, scale, pal,
        );
        if ok_enabled {
            rects.push((ok_r, "ok".into()));
        }
        rects.push((cancel_r, "cancel".into()));
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(
        &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
        prof_priv, prof_pub, selected_app, list_scroll, focus_field,
        &err_msg, hover, &mut rects, &mut list_box,
    );
    let _ = conn.map_window(win.window);
    let _ = conn.flush();

    let try_accept = |path_str: &str,
                      name_str: &str,
                      ports_str: &str,
                      prof_priv: bool,
                      prof_pub: bool,
                      err_msg: &mut String|
     -> bool {
        if !prof_priv && !prof_pub {
            *err_msg = "Choose at least one network type (Private or Public).".into();
            return false;
        }
        if lan_hit.is_some() {
            return true;
        }
        let eff_name = if name_str.trim().is_empty() {
            Path::new(path_str.trim())
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
        } else {
            name_str.trim()
        };
        if let Err(e) = check_name(eff_name) {
            *err_msg = e;
            return false;
        }
        if ports_str.trim().is_empty() {
            *err_msg = "Which ports does it use? ufw allows ports, not programs.".into();
            return false;
        }
        if let Err(e) = check_ports(ports_str) {
            *err_msg = e;
            return false;
        }
        true
    };

    loop {
        let Ok(ev) = conn.wait_for_event() else { break };
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == win.window => {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            Event::Expose(_) => repaint_parent(),
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                let nw = cn.width as i32;
                let nh = cn.height as i32;
                if nw != w || nh != h {
                    w = nw;
                    h = nh;
                    draw(
                        &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                        prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                        &err_msg, hover, &mut rects, &mut list_box,
                    );
                }
            }
            Event::MotionNotify(mn) if mn.event == win.window => {
                hover = (mn.event_x as i32, mn.event_y as i32);
                let hit = rects.iter().find(|(r, _)| r.contains(hover.0, hover.1));
                let kind = match hit.map(|(_, t)| t.as_str()) {
                    Some(t) if t.starts_with("field:") => CursorKind::Text,
                    Some(_) => CursorKind::Pointer,
                    None => CursorKind::Arrow,
                };
                cursors.set(conn, win.window, kind);
                draw(
                    &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                    prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                    &err_msg, hover, &mut rects, &mut list_box,
                );
            }
            Event::ButtonPress(bp) if bp.event == win.window => {
                let (bx, by) = (bp.event_x as i32, bp.event_y as i32);
                if bp.detail == 4 || bp.detail == 5 {
                    if list_box.contains(bx, by) {
                        let d = if bp.detail == 4 { -1 } else { 1 };
                        let step = d * px(28, scale);
                        let max_s = (apps.len() as i32 * px(28, scale) - list_box.h).max(0);
                        list_scroll = (list_scroll + step).clamp(0, max_s);
                        draw(
                            &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                            prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                            &err_msg, hover, &mut rects, &mut list_box,
                        );
                    }
                    continue;
                }
                if bp.detail != 1 {
                    continue;
                }
                let hit = rects
                    .iter()
                    .find(|(r, _)| r.contains(bx, by))
                    .map(|(_, t)| t.clone());
                if let Some(tag) = hit {
                    if tag == "cancel" {
                        break;
                    } else if tag == "ok" {
                        if try_accept(&path_str, &name_str, &ports_str, prof_priv, prof_pub, &mut err_msg) {
                            accepted = true;
                            break;
                        }
                    } else if tag == "prof_priv" {
                        prof_priv = !prof_priv;
                        err_msg.clear();
                    } else if tag == "prof_pub" {
                        prof_pub = !prof_pub;
                        err_msg.clear();
                    } else if tag == "browse" {
                        if let Some(picked) = browse_for_program() {
                            path_str = picked.clone();
                            if name_str.trim().is_empty() {
                                if let Some(b) = Path::new(&picked).file_name().and_then(|s| s.to_str()) {
                                    name_str = b.to_string();
                                }
                            }
                            let (pr, pts) = program_ports(&picked);
                            if !pts.is_empty() {
                                proto = pr;
                                ports_str = pts;
                            }
                            err_msg.clear();
                        }
                    } else if let Some(rest) = tag.strip_prefix("proto:") {
                        proto = rest.to_string();
                        err_msg.clear();
                    } else if let Some(rest) = tag.strip_prefix("field:") {
                        if let Ok(fi) = rest.parse::<usize>() {
                            focus_field = fi;
                        }
                    } else if let Some(rest) = tag.strip_prefix("app:") {
                        if let Ok(idx) = rest.parse::<usize>() {
                            if let Some(app) = apps.get(idx) {
                                selected_app = Some(idx);
                                path_str = app.exe.clone();
                                name_str = app.name.clone();
                                let (pr, pts) = summarize_proto_ports(&app.ports);
                                proto = pr;
                                ports_str = pts;
                                err_msg.clear();
                            }
                        }
                    }
                    draw(
                        &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                        prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                        &err_msg, hover, &mut rects, &mut list_box,
                    );
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let sym = keycode_keysym(conn, kp.detail);
                let shift = (u16::from(kp.state) & 1) != 0;
                if sym == 0xff1b {
                    break;
                } else if sym == 0xff0d {
                    if gate.is_none()
                        && try_accept(&path_str, &name_str, &ports_str, prof_priv, prof_pub, &mut err_msg)
                    {
                        accepted = true;
                        break;
                    }
                } else if sym == 0xff09 {
                    focus_field = (focus_field + 1) % 3;
                } else if !is_locked {
                    let target = match focus_field {
                        0 => &mut path_str,
                        1 => &mut name_str,
                        _ => &mut ports_str,
                    };
                    if sym == 0xff08 {
                        target.pop();
                        err_msg.clear();
                    } else if let Some(ch) = keycode_to_char(conn, kp.detail, shift) {
                        target.push(ch);
                        err_msg.clear();
                    }
                }
                draw(
                    &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                    prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                    &err_msg, hover, &mut rects, &mut list_box,
                );
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();

    if !accepted {
        return None;
    }
    if let Some(lp) = lan_hit {
        return Some(json!({
            "app_key": format!("app:{}", lp.name),
            "name": lp.title,
            "private": prof_priv,
            "public": prof_pub,
        }));
    }
    let eff_name = if name_str.trim().is_empty() {
        Path::new(path_str.trim())
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("App")
            .to_string()
    } else {
        name_str.trim().to_string()
    };
    let mut profs = Vec::new();
    if prof_priv {
        profs.push("private");
    }
    if prof_pub {
        profs.push("public");
    }
    let clean_ports = check_ports(&ports_str).unwrap_or_default();
    let mut obj = json!({
        "name": eff_name,
        "group": "Allowed apps",
        "direction": "in",
        "action": "allow",
        "protocol": proto,
        "local_ports": clean_ports,
        "remote_addresses": "",
        "profiles": profs,
        "enabled": true,
    });
    if !path_str.trim().is_empty() {
        obj["program"] = json!(path_str.trim());
    }
    Some(obj)
}
