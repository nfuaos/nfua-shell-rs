//! Native 200% HiDPI zero-flicker modal dialogs for Backup and Restore:
//! - `show_location_dialog`: pick a mounted drive or enter/browse a folder path
//! - `show_type_dialog`: Plain folders (recommended) vs Encrypted, with a password
//! - `show_password_dialog`: new or existing restic repository password (matches `password-dark.png`)
//! - `show_folder_input_dialog`: folder path prompt (for Add a folder / Restore to folder)
//! - `show_info_dialog`: single-OK alert/information modal

use std::path::Path;

use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN, XK_SPACE, XK_TAB,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, InputFocus, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::drives;
use crate::fmt_util::fmt_size;
use nfua_common_rs::xkb::{keysym_to_char, CoreKeymap};
use crate::secret::Secret;
use crate::settings;
use crate::theme::Palette;
use crate::ui::{
    draw_button, draw_checkbox, draw_radio, draw_text_input, draw_text_top, draw_text_vcenter,
    fill_rounded_rect, fill_rounded_rect_bordered, wrap_lines, Rect,
};

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;

fn px(v: f32, scale: f32) -> i32 {
    (v * scale).round() as i32
}

fn px1(scale: f32) -> i32 {
    scale.round().max(1.0) as i32
}

fn create_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    w: u32,
    h: u32,
    title: &str,
) -> Option<window_geom::ZeroFlickerWindow> {
    let screen = &conn.setup().roots[screen_num];
    let (px_orig, py_orig, pw, ph) =
        window_geom::query_outer_geometry(conn, screen.root, parent).unwrap_or((160, 120, 1800, 1280));
    let cx = px_orig + ((pw as i32 - w as i32) / 2);
    let cy = py_orig + ((ph as i32 - h as i32) / 2);
    let (x, y, cw, ch) = window_geom::clamp_to_workarea(conn, screen_num, cx, cy, w, h, w, h);
    let win = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        cw,
        ch,
        cw,
        ch,
        Some((cw, ch)),
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    )
    .ok()?;
    window_geom::set_window_title(conn, win.window, title);
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win.window,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );
    Some(win)
}

/// Give the dialog the keyboard once it is viewable (its first Expose). Without this the focus
/// stayed on the main window whenever the window manager did not focus new transients (or
/// there was none), so Enter / Esc / typing never reached the dialog.
fn take_focus(conn: &RustConnection, window: Window) -> bool {
    let _ = conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    true
}

/// Character typed by a key press in a dialog's text field, following the active keyboard
/// layout (Ukrainian included); nothing while Ctrl is held.
fn typed_char(tkeys: &CoreKeymap, detail: u8, state: KeyButMask) -> Option<char> {
    if state.contains(KeyButMask::CONTROL) {
        return None;
    }
    keysym_to_char(tkeys.lookup(detail, u16::from(state)))
}

// =========================================================================
// 1. LocationDialog ("Choose where to save backups")
// =========================================================================

pub fn show_location_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<String> {
    let w = px(540.0, scale) as u32;
    let b1 = px1(scale);
    let pad = px(16.0, scale);
    let btn_h = px(26.0, scale);
    let ok_lbl = i18n::t(MsgKey::Ok);
    let cancel_lbl = i18n::t(MsgKey::Cancel);
    let ok_w = (text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold) + px(24.0, scale))
        .max(px(84.0, scale));
    let cancel_w =
        (text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + px(24.0, scale))
            .max(px(84.0, scale));
    let strip_h = px(46.0, scale);

    let intro = i18n::tr("Save backups on a drive or in a folder. A drive other than the one your files are on keeps them safe when that drive fails.");
    let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let intro_lines = wrap_lines(text, intro, 12.0, scale, FontRole::UiRegular, w as i32 - pad * 2);
    let list_y = pad + intro_lines.len() as i32 * (lh + px(2.0, scale)) + px(10.0, scale);
    let list_r = Rect::new(pad, list_y, w as i32 - pad * 2, px(155.0, scale));
    let lbl_y = list_r.y + list_r.h + px(10.0, scale);
    let input_r = Rect::new(pad, lbl_y + lh + px(6.0, scale), w as i32 - pad * 2, px(26.0, scale));
    let h = (input_r.y + input_r.h + px(14.0, scale) + strip_h).max(px(360.0, scale)) as u32;

    let win = create_modal(
        conn,
        screen_num,
        parent,
        w,
        h,
        i18n::tr("Choose where to save backups"),
    )?;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let phys = PhysicalKeys::from_connection(conn);
    let tkeys = CoreKeymap::from_connection(conn);

    let cands = drives::candidate_drives(&settings::home());
    let mut selected: Option<usize> = if cands.is_empty() { None } else { Some(0) };
    let mut manual_path = String::new();
    let mut manual_focused = cands.is_empty();
    let mut hover_idx: Option<usize> = None;
    let mut hover_ok = false;
    let mut hover_cancel = false;

    let cancel_r = Rect::new(w as i32 - pad - cancel_w, h as i32 - strip_h + (strip_h - btn_h) / 2, cancel_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(8.0, scale) - ok_w, cancel_r.y, ok_w, btn_h);

    let render_fn = |surf: &mut ShmSurface,
                     text: &mut TextEngine,
                     selected: Option<usize>,
                     manual_path: &str,
                     manual_focused: bool,
                     hover_idx: Option<usize>,
                     hover_ok: bool,
                     hover_cancel: bool| {
        surf.clear(pal.dialog_bg);
        let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let mut iy = pad;
        for ln in &intro_lines {
            draw_text_top(surf, text, ln, pad, iy, 12.0, scale, FontRole::UiRegular, pal.text);
            iy += lh + px(2.0, scale);
        }

        // Drive list
        fill_rounded_rect_bordered(surf, list_r, pal.radius(7.0, scale), pal.list, pal.list_border, b1);
        let row_h = px(26.0, scale);
        if cands.is_empty() {
            let msg = i18n::tr("No other drive found. Connect a USB drive, or type a folder path below.");
            for (li, ln) in wrap_lines(text, msg, 12.0, scale, FontRole::UiRegular, list_r.w - px(20.0, scale))
                .iter()
                .enumerate()
            {
                draw_text_top(
                    surf,
                    text,
                    ln,
                    list_r.x + px(10.0, scale),
                    list_r.y + px(10.0, scale) + (li as i32) * (lh + px(2.0, scale)),
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
        } else {
            let free_lbl = if i18n::current_locale() == "en" {
                "free".to_string()
            } else {
                i18n::tr("Free").to_lowercase()
            };
            for (i, (name, mount, kind, free)) in cands.iter().enumerate() {
                let ry = list_r.y + px(4.0, scale) + (i as i32) * row_h;
                if ry + row_h > list_r.y + list_r.h - px(4.0, scale) {
                    break;
                }
                let rr = Rect::new(list_r.x + px(4.0, scale), ry, list_r.w - px(8.0, scale), row_h - px(2.0, scale));
                if selected == Some(i) {
                    fill_rounded_rect_bordered(surf, rr, pal.radius(5.0, scale), pal.selected, pal.accent_border, b1);
                } else if hover_idx == Some(i) {
                    fill_rounded_rect(surf, rr, pal.radius(5.0, scale), pal.hover_list);
                }
                let kind_disp = if kind == "network" {
                    i18n::t(MsgKey::Network)
                } else {
                    kind.as_str()
                };
                let free_s = free
                    .map(|f| format!("   {} {free_lbl}", fmt_size(f)))
                    .unwrap_or_default();
                let line = format!("{name}   ({mount}, {kind_disp}){free_s}");
                let shown = text.elide_right(&line, rr.w - px(12.0, scale), 12.0, scale, FontRole::UiRegular);
                draw_text_vcenter(surf, text, &shown, rr.x + px(6.0, scale), rr.y, rr.h, 12.0, scale, FontRole::UiRegular, pal.text);
            }
        }

        draw_text_top(
            surf,
            text,
            i18n::tr("Or enter a folder path:"),
            pad,
            lbl_y,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        draw_text_input(surf, text, pal, scale, b1, input_r, manual_path, false, manual_focused);

        // Bottom strip
        let sy = h as i32 - strip_h;
        surf.fill_rect(0, sy, w as i32, strip_h, pal.dialog_strip);
        surf.fill_rect(0, sy, w as i32, b1, pal.dialog_strip_line);
        draw_button(surf, text, pal, scale, b1, ok_r, ok_lbl, true, true, hover_ok, false);
        draw_button(surf, text, pal, scale, b1, cancel_r, cancel_lbl, false, true, hover_cancel, false);
    };

    render_fn(&mut surf, text, selected, &manual_path, manual_focused, hover_idx, hover_ok, hover_cancel);
    let _ = conn.map_window(win.window);
    let mut focused = false;
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut result: Option<String> = None;
    let mut done = false;
    while !done {
        let Ok(ev) = conn.wait_for_event() else {
            break;
        };
        let mut need_paint = false;
        match ev {
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                if !focused {
                    focused = take_focus(conn, win.window);
                }
                need_paint = true;
            }
            Event::ClientMessage(cm) if cm.window == win.window => {
                if cm.data.as_data32()[0] == win.wm_delete_window {
                    done = true;
                }
            }
            Event::MotionNotify(m) if m.event == win.window => {
                let (mx, my) = (m.event_x as i32, m.event_y as i32);
                let new_ok = ok_r.contains(mx, my);
                let new_cancel = cancel_r.contains(mx, my);
                let row_h = px(26.0, scale);
                let new_hov = if list_r.contains(mx, my) && !cands.is_empty() {
                    let rel_y = my - list_r.y - px(4.0, scale);
                    if rel_y >= 0 {
                        let idx = (rel_y / row_h) as usize;
                        (idx < cands.len()).then_some(idx)
                    } else {
                        None
                    }
                } else {
                    None
                };
                if new_ok != hover_ok || new_cancel != hover_cancel || new_hov != hover_idx {
                    hover_ok = new_ok;
                    hover_cancel = new_cancel;
                    hover_idx = new_hov;
                    need_paint = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == win.window && bp.detail == 1 => {
                let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                if ok_r.contains(mx, my) {
                    if !manual_path.trim().is_empty() {
                        result = Some(manual_path.trim().to_string());
                        done = true;
                    } else if let Some(i) = selected {
                        if let Some((_, mnt, _, _)) = cands.get(i) {
                            result = Some(mnt.clone());
                            done = true;
                        }
                    }
                } else if cancel_r.contains(mx, my) {
                    done = true;
                } else if input_r.contains(mx, my) {
                    manual_focused = true;
                    need_paint = true;
                } else if list_r.contains(mx, my) && !cands.is_empty() {
                    let row_h = px(26.0, scale);
                    let rel_y = my - list_r.y - px(4.0, scale);
                    if rel_y >= 0 {
                        let idx = (rel_y / row_h) as usize;
                        if idx < cands.len() {
                            selected = Some(idx);
                            manual_focused = false;
                            need_paint = true;
                        }
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let shift = kp.state.contains(KeyButMask::SHIFT);
                let sym = phys.shifted_keysym(kp.detail, shift);
                if phys.is_keycode(kp.detail, XK_ESCAPE) {
                    done = true;
                } else if phys.is_keycode(kp.detail, XK_RETURN) || sym == XK_KP_ENTER {
                    if !manual_path.trim().is_empty() {
                        result = Some(manual_path.trim().to_string());
                        done = true;
                    } else if let Some(i) = selected {
                        if let Some((_, mnt, _, _)) = cands.get(i) {
                            result = Some(mnt.clone());
                            done = true;
                        }
                    }
                } else if manual_focused {
                    if sym == XK_BACKSPACE {
                        manual_path.pop();
                        need_paint = true;
                    } else if let Some(ch) = typed_char(&tkeys, kp.detail, kp.state) {
                        manual_path.push(ch);
                        need_paint = true;
                    }
                }
            }
            _ => {}
        }
        if need_paint && !done {
            render_fn(&mut surf, text, selected, &manual_path, manual_focused, hover_idx, hover_ok, hover_cancel);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_parent_expose();
    result
}

// =========================================================================
// 2. TypeDialog ("Backup type")
// =========================================================================

pub fn show_type_dialog(
    x11: (&RustConnection, usize, Window),
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    current_kind: &str,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<String> {
    let (conn, screen_num, parent) = x11;
    let w = px(500.0, scale) as u32;
    let b1 = px1(scale);
    let pad = px(18.0, scale);
    let btn_h = px(26.0, scale);
    let ok_lbl = i18n::t(MsgKey::Ok);
    let cancel_lbl = i18n::t(MsgKey::Cancel);
    let ok_w = (text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold) + px(24.0, scale))
        .max(px(84.0, scale));
    let cancel_w =
        (text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + px(24.0, scale))
            .max(px(84.0, scale));
    let strip_h = px(46.0, scale);

    let max_w = w as i32 - pad * 2;
    let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let l1_lbl = i18n::tr("Plain folders (recommended)");
    let d1 = i18n::tr("Every backup is a normal folder on the drive: any computer and any file manager can open it. Anyone who has the drive can read your files.");
    let l2_lbl = i18n::tr("Encrypted, with a password");
    let d2 = i18n::tr("Your files are locked with a password (restic). Nobody can read them without it, and neither can you: there is no way to get a lost password back.");
    let note = i18n::tr("Backups of the other type stay on the drive; this window shows the type chosen here.");

    let d1_lines = wrap_lines(text, d1, 12.0, scale, FontRole::UiRegular, max_w - px(20.0, scale));
    let d2_lines = wrap_lines(text, d2, 12.0, scale, FontRole::UiRegular, max_w - px(20.0, scale));
    let note_lines = wrap_lines(text, note, 12.0, scale, FontRole::UiRegular, max_w);

    let radio_h = px(22.0, scale);
    let r_plain = Rect::new(pad, pad, max_w, radio_h);
    let d1_y = r_plain.y + r_plain.h + px(4.0, scale);
    let r_enc_y = d1_y + d1_lines.len() as i32 * (lh + px(2.0, scale)) + px(12.0, scale);
    let r_enc = Rect::new(pad, r_enc_y, max_w, radio_h);
    let d2_y = r_enc.y + r_enc.h + px(4.0, scale);
    let note_y = d2_y + d2_lines.len() as i32 * (lh + px(2.0, scale)) + px(10.0, scale);
    let bot_y = note_y + note_lines.len() as i32 * (lh + px(2.0, scale)) + px(14.0, scale);
    let h = (bot_y + strip_h).max(px(280.0, scale)) as u32;

    let win = create_modal(conn, screen_num, parent, w, h, i18n::tr("Backup type"))?;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let phys = PhysicalKeys::from_connection(conn);

    let mut encrypted = current_kind == "encrypted";
    let mut hover_ok = false;
    let mut hover_cancel = false;
    let mut hover_plain = false;
    let mut hover_enc = false;

    let cancel_r = Rect::new(w as i32 - pad - cancel_w, h as i32 - strip_h + (strip_h - btn_h) / 2, cancel_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(8.0, scale) - ok_w, cancel_r.y, ok_w, btn_h);

    let render_fn = |surf: &mut ShmSurface,
                     text: &mut TextEngine,
                     encrypted: bool,
                     hover_plain: bool,
                     hover_enc: bool,
                     hover_ok: bool,
                     hover_cancel: bool| {
        surf.clear(pal.dialog_bg);
        draw_radio(surf, text, pal, scale, b1, r_plain, l1_lbl, !encrypted, true, hover_plain);
        let mut y = d1_y;
        for ln in &d1_lines {
            draw_text_top(surf, text, ln, pad + px(20.0, scale), y, 12.0, scale, FontRole::UiRegular, pal.text_dim);
            y += lh + px(2.0, scale);
        }

        draw_radio(surf, text, pal, scale, b1, r_enc, l2_lbl, encrypted, true, hover_enc);
        y = d2_y;
        for ln in &d2_lines {
            draw_text_top(surf, text, ln, pad + px(20.0, scale), y, 12.0, scale, FontRole::UiRegular, pal.text_dim);
            y += lh + px(2.0, scale);
        }

        y = note_y;
        for ln in &note_lines {
            draw_text_top(surf, text, ln, pad, y, 12.0, scale, FontRole::UiRegular, pal.text_dim);
            y += lh + px(2.0, scale);
        }

        let sy = h as i32 - strip_h;
        surf.fill_rect(0, sy, w as i32, strip_h, pal.dialog_strip);
        surf.fill_rect(0, sy, w as i32, b1, pal.dialog_strip_line);
        draw_button(surf, text, pal, scale, b1, ok_r, ok_lbl, true, true, hover_ok, false);
        draw_button(surf, text, pal, scale, b1, cancel_r, cancel_lbl, false, true, hover_cancel, false);
    };

    render_fn(&mut surf, text, encrypted, hover_plain, hover_enc, hover_ok, hover_cancel);
    let _ = conn.map_window(win.window);
    let mut focused = false;
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut result: Option<String> = None;
    let mut done = false;
    while !done {
        let Ok(ev) = conn.wait_for_event() else {
            break;
        };
        let mut need_paint = false;
        match ev {
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                if !focused {
                    focused = take_focus(conn, win.window);
                }
                need_paint = true;
            }
            Event::ClientMessage(cm) if cm.window == win.window => {
                if cm.data.as_data32()[0] == win.wm_delete_window {
                    done = true;
                }
            }
            Event::MotionNotify(m) if m.event == win.window => {
                let (mx, my) = (m.event_x as i32, m.event_y as i32);
                let np = r_plain.contains(mx, my);
                let ne = r_enc.contains(mx, my);
                let nok = ok_r.contains(mx, my);
                let ncan = cancel_r.contains(mx, my);
                if np != hover_plain || ne != hover_enc || nok != hover_ok || ncan != hover_cancel {
                    hover_plain = np;
                    hover_enc = ne;
                    hover_ok = nok;
                    hover_cancel = ncan;
                    need_paint = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == win.window && bp.detail == 1 => {
                let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                if r_plain.contains(mx, my) {
                    encrypted = false;
                    need_paint = true;
                } else if r_enc.contains(mx, my) {
                    encrypted = true;
                    need_paint = true;
                } else if ok_r.contains(mx, my) {
                    result = Some(if encrypted { "encrypted" } else { "folders" }.to_string());
                    done = true;
                } else if cancel_r.contains(mx, my) {
                    done = true;
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let sym = phys.group0_keysym(kp.detail);
                if phys.is_keycode(kp.detail, XK_ESCAPE) {
                    done = true;
                } else if phys.is_keycode(kp.detail, XK_RETURN) || sym == XK_KP_ENTER {
                    result = Some(if encrypted { "encrypted" } else { "folders" }.to_string());
                    done = true;
                }
            }
            _ => {}
        }
        if need_paint && !done {
            render_fn(&mut surf, text, encrypted, hover_plain, hover_enc, hover_ok, hover_cancel);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_parent_expose();
    result
}

// =========================================================================
// 3. PasswordDialog ("Password of the encrypted backup")
// =========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_password_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    is_new: bool,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<Secret> {
    let w = px(480.0, scale) as u32;
    let b1 = px1(scale);
    let pad = px(16.0, scale);
    let btn_h = px(26.0, scale);
    let ok_lbl = i18n::t(MsgKey::Ok);
    let cancel_lbl = i18n::t(MsgKey::Cancel);
    let ok_w = (text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold) + px(24.0, scale))
        .max(px(84.0, scale));
    let cancel_w =
        (text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + px(24.0, scale))
            .max(px(84.0, scale));
    let strip_h = px(44.0, scale);
    let field_h = px(26.0, scale);

    let warn_head = i18n::tr("If you lose this password, these backups cannot be restored.");
    let body = if is_new {
        i18n::tr("Choose a password for the encrypted backups on this drive. It is kept in your keyring, so backups run without asking; write it down somewhere safe as well: you need it to restore on a new computer.")
    } else {
        i18n::tr("There is an encrypted backup on this drive already. Type its password; it is then kept in your keyring.")
    };
    let pw_lbl = i18n::tr("Password:");
    let again_lbl = i18n::tr("Again:");
    let show_lbl = i18n::tr("Show the password");
    let lbl_w = text
        .measure_width(pw_lbl, 12.0, scale, FontRole::UiRegular)
        .max(text.measure_width(again_lbl, 12.0, scale, FontRole::UiRegular))
        + px(14.0, scale);

    let max_w = w as i32 - pad * 2;
    let (_, _, lh2) = text.line_metrics(14.0, scale, FontRole::UiBold);
    let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let head_lines = wrap_lines(text, warn_head, 14.0, scale, FontRole::UiBold, max_w);
    let body_lines = wrap_lines(text, body, 12.0, scale, FontRole::UiRegular, max_w);
    let f1_y = pad
        + head_lines.len() as i32 * (lh2 + px(2.0, scale))
        + px(6.0, scale)
        + body_lines.len() as i32 * (lh + px(2.0, scale))
        + px(12.0, scale);
    let f1_r = Rect::new(pad + lbl_w, f1_y, max_w - lbl_w, field_h);
    let f2_y = f1_y + field_h + px(8.0, scale);
    let f2_r = Rect::new(pad + lbl_w, f2_y, max_w - lbl_w, field_h);
    let chk_y = if is_new {
        f2_y + field_h + px(10.0, scale)
    } else {
        f1_y + field_h + px(10.0, scale)
    };
    let chk_r = Rect::new(pad, chk_y, max_w, px(20.0, scale));
    let min_h = if is_new { px(290.0, scale) } else { px(250.0, scale) };
    let h = (chk_r.y + chk_r.h + lh + px(20.0, scale) + strip_h).max(min_h) as u32;

    let win = create_modal(
        conn,
        screen_num,
        parent,
        w,
        h,
        i18n::tr("Password of the encrypted backup"),
    )?;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let phys = PhysicalKeys::from_connection(conn);
    let tkeys = CoreKeymap::from_connection(conn);

    // Typed passwords live in wipe-on-drop buffers (no stale copies when they grow).
    let mut pw1 = Secret::new();
    let mut pw2 = Secret::new();
    let mut focus_field: usize = 0; // 0=pw1, 1=pw2
    let mut show_pw = false;
    let mut err_msg = String::new();
    let mut hover_ok = false;
    let mut hover_cancel = false;

    let cancel_r = Rect::new(w as i32 - pad - cancel_w, h as i32 - strip_h + (strip_h - btn_h) / 2, cancel_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(8.0, scale) - ok_w, cancel_r.y, ok_w, btn_h);

    let render_fn = |surf: &mut ShmSurface,
                     text: &mut TextEngine,
                     pw1: &str,
                     pw2: &str,
                     focus_field: usize,
                     show_pw: bool,
                     err_msg: &str,
                     hover_ok: bool,
                     hover_cancel: bool| {
        surf.clear(pal.dialog_bg);
        let mut y = pad;
        for ln in &head_lines {
            draw_text_top(surf, text, ln, pad, y, 14.0, scale, FontRole::UiBold, pal.warn);
            y += lh2 + px(2.0, scale);
        }
        y += px(4.0, scale);
        for ln in &body_lines {
            draw_text_top(surf, text, ln, pad, y, 12.0, scale, FontRole::UiRegular, pal.text);
            y += lh + px(2.0, scale);
        }

        draw_text_vcenter(surf, text, pw_lbl, pad, f1_r.y, f1_r.h, 12.0, scale, FontRole::UiRegular, pal.text);
        draw_text_input(surf, text, pal, scale, b1, f1_r, pw1, !show_pw, focus_field == 0);

        if is_new {
            draw_text_vcenter(surf, text, again_lbl, pad, f2_r.y, f2_r.h, 12.0, scale, FontRole::UiRegular, pal.text);
            draw_text_input(surf, text, pal, scale, b1, f2_r, pw2, !show_pw, focus_field == 1);
        }

        draw_checkbox(surf, text, pal, scale, b1, chk_r, show_lbl, show_pw, true, false);

        if !err_msg.is_empty() {
            draw_text_top(surf, text, err_msg, pad, chk_r.y + chk_r.h + px(6.0, scale), 12.0, scale, FontRole::UiRegular, pal.warn);
        }

        let sy = h as i32 - strip_h;
        surf.fill_rect(0, sy, w as i32, strip_h, pal.dialog_strip);
        surf.fill_rect(0, sy, w as i32, b1, pal.dialog_strip_line);
        draw_button(surf, text, pal, scale, b1, ok_r, ok_lbl, true, true, hover_ok, false);
        draw_button(surf, text, pal, scale, b1, cancel_r, cancel_lbl, false, true, hover_cancel, false);
    };

    render_fn(&mut surf, text, pw1.as_str(), pw2.as_str(), focus_field, show_pw, &err_msg, hover_ok, hover_cancel);
    let _ = conn.map_window(win.window);
    let mut focused = false;
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut result: Option<Secret> = None;
    let mut done = false;
    while !done {
        let Ok(ev) = conn.wait_for_event() else {
            break;
        };
        let mut need_paint = false;
        let try_accept = |pw1: &Secret, pw2: &Secret, err_msg: &mut String| -> Option<Secret> {
            if pw1.is_empty() {
                *err_msg = i18n::tr("Type a password.").to_string();
                return None;
            }
            if is_new && pw1.char_count() < 8 {
                *err_msg = i18n::tr("Use at least 8 characters.").to_string();
                return None;
            }
            if is_new && pw1 != pw2 {
                *err_msg = i18n::tr("The two passwords are not the same.").to_string();
                return None;
            }
            Some(pw1.clone())
        };
        match ev {
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                if !focused {
                    focused = take_focus(conn, win.window);
                }
                need_paint = true;
            }
            Event::ClientMessage(cm) if cm.window == win.window => {
                if cm.data.as_data32()[0] == win.wm_delete_window {
                    done = true;
                }
            }
            Event::MotionNotify(m) if m.event == win.window => {
                let (mx, my) = (m.event_x as i32, m.event_y as i32);
                let nok = ok_r.contains(mx, my);
                let ncan = cancel_r.contains(mx, my);
                if nok != hover_ok || ncan != hover_cancel {
                    hover_ok = nok;
                    hover_cancel = ncan;
                    need_paint = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == win.window && bp.detail == 1 => {
                let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                if ok_r.contains(mx, my) {
                    if let Some(p) = try_accept(&pw1, &pw2, &mut err_msg) {
                        result = Some(p);
                        done = true;
                    } else {
                        need_paint = true;
                    }
                } else if cancel_r.contains(mx, my) {
                    done = true;
                } else if f1_r.contains(mx, my) {
                    focus_field = 0;
                    need_paint = true;
                } else if is_new && f2_r.contains(mx, my) {
                    focus_field = 1;
                    need_paint = true;
                } else if chk_r.contains(mx, my) {
                    show_pw = !show_pw;
                    need_paint = true;
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let shift = kp.state.contains(KeyButMask::SHIFT);
                let sym = phys.shifted_keysym(kp.detail, shift);
                if phys.is_keycode(kp.detail, XK_ESCAPE) {
                    done = true;
                } else if phys.is_keycode(kp.detail, XK_TAB) && is_new {
                    focus_field = 1 - focus_field;
                    need_paint = true;
                } else if phys.is_keycode(kp.detail, XK_RETURN) || sym == XK_KP_ENTER {
                    if let Some(p) = try_accept(&pw1, &pw2, &mut err_msg) {
                        result = Some(p);
                        done = true;
                    } else {
                        need_paint = true;
                    }
                } else if sym == XK_BACKSPACE {
                    if focus_field == 0 {
                        pw1.pop();
                    } else {
                        pw2.pop();
                    }
                    need_paint = true;
                } else if let Some(ch) = typed_char(&tkeys, kp.detail, kp.state) {
                    if focus_field == 0 {
                        pw1.push(ch);
                    } else {
                        pw2.push(ch);
                    }
                    need_paint = true;
                }
            }
            _ => {}
        }
        if need_paint && !done {
            render_fn(&mut surf, text, pw1.as_str(), pw2.as_str(), focus_field, show_pw, &err_msg, hover_ok, hover_cancel);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_parent_expose();
    result
}

// =========================================================================
// 4. Folder Path Input Dialog
// =========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_folder_input_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    title: &str,
    initial: &str,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<String> {
    let w = px(480.0, scale) as u32;
    let h = px(155.0, scale) as u32;
    let win = create_modal(conn, screen_num, parent, w, h, title)?;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let phys = PhysicalKeys::from_connection(conn);
    let tkeys = CoreKeymap::from_connection(conn);

    let mut path_str = initial.to_string();
    let mut err_msg = String::new();
    let mut hover_ok = false;
    let mut hover_cancel = false;

    let b1 = px1(scale);
    let pad = px(16.0, scale);
    let btn_h = px(26.0, scale);
    let ok_lbl = i18n::t(MsgKey::Ok);
    let cancel_lbl = i18n::t(MsgKey::Cancel);
    let ok_w = (text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold) + px(24.0, scale))
        .max(px(84.0, scale));
    let cancel_w =
        (text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + px(24.0, scale))
            .max(px(84.0, scale));
    let strip_h = px(44.0, scale);
    let input_r = Rect::new(pad, px(44.0, scale), w as i32 - pad * 2, px(26.0, scale));
    let cancel_r = Rect::new(w as i32 - pad - cancel_w, h as i32 - strip_h + (strip_h - btn_h) / 2, cancel_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(8.0, scale) - ok_w, cancel_r.y, ok_w, btn_h);

    let render_fn = |surf: &mut ShmSurface,
                     text: &mut TextEngine,
                     path_str: &str,
                     err_msg: &str,
                     hover_ok: bool,
                     hover_cancel: bool| {
        surf.clear(pal.dialog_bg);
        draw_text_top(surf, text, title, pad, pad, 12.0, scale, FontRole::UiBold, pal.heading);
        draw_text_input(surf, text, pal, scale, b1, input_r, path_str, false, true);
        if !err_msg.is_empty() {
            draw_text_top(surf, text, err_msg, pad, input_r.y + input_r.h + px(6.0, scale), 12.0, scale, FontRole::UiRegular, pal.warn);
        }
        let sy = h as i32 - strip_h;
        surf.fill_rect(0, sy, w as i32, strip_h, pal.dialog_strip);
        surf.fill_rect(0, sy, w as i32, b1, pal.dialog_strip_line);
        draw_button(surf, text, pal, scale, b1, ok_r, ok_lbl, true, true, hover_ok, false);
        draw_button(surf, text, pal, scale, b1, cancel_r, cancel_lbl, false, true, hover_cancel, false);
    };

    render_fn(&mut surf, text, &path_str, &err_msg, hover_ok, hover_cancel);
    let _ = conn.map_window(win.window);
    let mut focused = false;
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut result: Option<String> = None;
    let mut done = false;
    while !done {
        let Ok(ev) = conn.wait_for_event() else {
            break;
        };
        let mut need_paint = false;
        match ev {
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                if !focused {
                    focused = take_focus(conn, win.window);
                }
                need_paint = true;
            }
            Event::ClientMessage(cm) if cm.window == win.window => {
                if cm.data.as_data32()[0] == win.wm_delete_window {
                    done = true;
                }
            }
            Event::MotionNotify(m) if m.event == win.window => {
                let (mx, my) = (m.event_x as i32, m.event_y as i32);
                let nok = ok_r.contains(mx, my);
                let ncan = cancel_r.contains(mx, my);
                if nok != hover_ok || ncan != hover_cancel {
                    hover_ok = nok;
                    hover_cancel = ncan;
                    need_paint = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == win.window && bp.detail == 1 => {
                let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                if ok_r.contains(mx, my) {
                    let trimmed = path_str.trim();
                    if !trimmed.is_empty() && Path::new(&settings::expand_user(trimmed)).is_dir() {
                        result = Some(trimmed.to_string());
                        done = true;
                    } else {
                        err_msg = i18n::tr("Enter an existing folder path.").to_string();
                        need_paint = true;
                    }
                } else if cancel_r.contains(mx, my) {
                    done = true;
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let shift = kp.state.contains(KeyButMask::SHIFT);
                let sym = phys.shifted_keysym(kp.detail, shift);
                if phys.is_keycode(kp.detail, XK_ESCAPE) {
                    done = true;
                } else if phys.is_keycode(kp.detail, XK_RETURN) || sym == XK_KP_ENTER {
                    let trimmed = path_str.trim();
                    if !trimmed.is_empty() && Path::new(&settings::expand_user(trimmed)).is_dir() {
                        result = Some(trimmed.to_string());
                        done = true;
                    } else {
                        err_msg = i18n::tr("Enter an existing folder path.").to_string();
                        need_paint = true;
                    }
                } else if sym == XK_BACKSPACE {
                    path_str.pop();
                    need_paint = true;
                } else if let Some(ch) = typed_char(&tkeys, kp.detail, kp.state) {
                    path_str.push(ch);
                    need_paint = true;
                }
            }
            _ => {}
        }
        if need_paint && !done {
            render_fn(&mut surf, text, &path_str, &err_msg, hover_ok, hover_cancel);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_parent_expose();
    result
}

// =========================================================================
// 5. Single-OK Info/Warning Message Dialog
// =========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_message_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    title: &str,
    message: &str,
    is_warning: bool,
    on_parent_expose: &mut dyn FnMut(),
) {
    let w = px(440.0, scale) as u32;
    let pad = px(18.0, scale);
    let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let lines = wrap_lines(text, message, 12.0, scale, FontRole::UiRegular, w as i32 - pad * 2);
    let strip_h = px(46.0, scale);
    let body_h = (lines.len() as i32 * (lh + px(3.0, scale)) + pad * 2).max(px(80.0, scale));
    let h = (body_h + strip_h).min(px(420.0, scale)) as u32;

    let Some(win) = create_modal(conn, screen_num, parent, w, h, title) else {
        return;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let phys = PhysicalKeys::from_connection(conn);

    let b1 = px1(scale);
    let btn_h = px(26.0, scale);
    let ok_lbl = i18n::t(MsgKey::Ok);
    let btn_w = (text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold) + px(24.0, scale))
        .max(px(84.0, scale));
    let ok_r = Rect::new(
        w as i32 - pad - btn_w,
        h as i32 - strip_h + (strip_h - btn_h) / 2,
        btn_w,
        btn_h,
    );
    let mut hover_ok = false;

    let render_fn = |surf: &mut ShmSurface, text: &mut TextEngine, hover_ok: bool| {
        surf.clear(pal.dialog_bg);
        let mut y = pad;
        let col = if is_warning { pal.warn } else { pal.text };
        for ln in &lines {
            draw_text_top(surf, text, ln, pad, y, 12.0, scale, FontRole::UiRegular, col);
            y += lh + px(3.0, scale);
        }
        let sy = h as i32 - strip_h;
        surf.fill_rect(0, sy, w as i32, strip_h, pal.dialog_strip);
        surf.fill_rect(0, sy, w as i32, b1, pal.dialog_strip_line);
        draw_button(surf, text, pal, scale, b1, ok_r, ok_lbl, true, true, hover_ok, false);
    };

    render_fn(&mut surf, text, hover_ok);
    let _ = conn.map_window(win.window);
    let mut focused = false;
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut done = false;
    while !done {
        let Ok(ev) = conn.wait_for_event() else {
            break;
        };
        let mut need_paint = false;
        match ev {
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                if !focused {
                    focused = take_focus(conn, win.window);
                }
                need_paint = true;
            }
            Event::ClientMessage(cm) if cm.window == win.window => {
                if cm.data.as_data32()[0] == win.wm_delete_window {
                    done = true;
                }
            }
            Event::MotionNotify(m) if m.event == win.window => {
                let nok = ok_r.contains(m.event_x as i32, m.event_y as i32);
                if nok != hover_ok {
                    hover_ok = nok;
                    need_paint = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == win.window && bp.detail == 1 => {
                if ok_r.contains(bp.event_x as i32, bp.event_y as i32) {
                    done = true;
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let sym = phys.group0_keysym(kp.detail);
                if phys.is_keycode(kp.detail, XK_ESCAPE)
                    || phys.is_keycode(kp.detail, XK_RETURN)
                    || phys.is_keycode(kp.detail, XK_SPACE)
                    || sym == XK_KP_ENTER
                {
                    done = true;
                }
            }
            _ => {}
        }
        if need_paint && !done {
            render_fn(&mut surf, text, hover_ok);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_parent_expose();
}

// =========================================================================
// 6. Portable OS Profile File Path Dialog
// =========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_profile_path_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    title: &str,
    subtitle: &str,
    initial: &str,
    ok_label: &str,
    must_exist: bool,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<String> {
    let w = px(540.0, scale) as u32;
    let b1 = px1(scale);
    let pad = px(16.0, scale);
    let btn_h = px(28.0, scale);
    let cancel_lbl = i18n::t(MsgKey::Cancel);
    let ok_w = (text.measure_width(ok_label, 12.0, scale, FontRole::UiBold) + px(24.0, scale))
        .max(px(96.0, scale));
    let cancel_w =
        (text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + px(24.0, scale))
            .max(px(96.0, scale));
    let strip_h = px(46.0, scale);
    let (_, _, sub_lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let sub_lines = wrap_lines(text, subtitle, 11.5, scale, FontRole::UiRegular, w as i32 - pad * 2);
    let input_y = pad + px(22.0, scale) + sub_lines.len() as i32 * (sub_lh + px(2.0, scale)) + px(12.0, scale);
    let input_r = Rect::new(pad, input_y, w as i32 - pad * 2, px(28.0, scale));
    let h = (input_r.y + input_r.h + px(34.0, scale) + strip_h).max(px(185.0, scale)) as u32;

    let win = create_modal(conn, screen_num, parent, w, h, title)?;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let phys = PhysicalKeys::from_connection(conn);
    let tkeys = CoreKeymap::from_connection(conn);

    let mut path_str = initial.to_string();
    let mut err_msg = String::new();
    let mut hover_ok = false;
    let mut hover_cancel = false;

    let cancel_r = Rect::new(
        w as i32 - pad - cancel_w,
        h as i32 - strip_h + (strip_h - btn_h) / 2,
        cancel_w,
        btn_h,
    );
    let ok_r = Rect::new(cancel_r.x - px(8.0, scale) - ok_w, cancel_r.y, ok_w, btn_h);

    let validate = |raw: &str| -> Result<String, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(i18n::tr("Enter a file path.").to_string());
        }
        let expanded = settings::expand_user(trimmed);
        if expanded.is_dir() {
            return Err(i18n::tr("Choose a file path, not a folder.").to_string());
        }
        if must_exist && !expanded.is_file() {
            return Err(i18n::tr("Profile file does not exist.").to_string());
        }
        Ok(trimmed.to_string())
    };

    let render_fn = |surf: &mut ShmSurface,
                     text: &mut TextEngine,
                     path_str: &str,
                     err_msg: &str,
                     hover_ok: bool,
                     hover_cancel: bool| {
        surf.clear(pal.dialog_bg);
        draw_text_top(surf, text, title, pad, pad, 13.0, scale, FontRole::UiBold, pal.heading);
        let mut sy_txt = pad + px(22.0, scale);
        for ln in &sub_lines {
            draw_text_top(surf, text, ln, pad, sy_txt, 11.5, scale, FontRole::UiRegular, pal.text_dim);
            sy_txt += sub_lh + px(2.0, scale);
        }
        draw_text_input(surf, text, pal, scale, b1, input_r, path_str, false, true);
        if !err_msg.is_empty() {
            draw_text_top(
                surf,
                text,
                err_msg,
                pad,
                input_r.y + input_r.h + px(8.0, scale),
                11.5,
                scale,
                FontRole::UiRegular,
                pal.warn,
            );
        }
        let sy = h as i32 - strip_h;
        surf.fill_rect(0, sy, w as i32, strip_h, pal.dialog_strip);
        surf.fill_rect(0, sy, w as i32, b1, pal.dialog_strip_line);
        draw_button(surf, text, pal, scale, b1, ok_r, ok_label, true, true, hover_ok, false);
        draw_button(surf, text, pal, scale, b1, cancel_r, cancel_lbl, false, true, hover_cancel, false);
    };

    render_fn(&mut surf, text, &path_str, &err_msg, hover_ok, hover_cancel);
    let _ = conn.map_window(win.window);
    let mut focused = false;
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut result: Option<String> = None;
    let mut done = false;
    while !done {
        let Ok(ev) = conn.wait_for_event() else {
            break;
        };
        let mut need_paint = false;
        match ev {
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                if !focused {
                    focused = take_focus(conn, win.window);
                }
                need_paint = true;
            }
            Event::ClientMessage(cm) if cm.window == win.window => {
                if cm.data.as_data32()[0] == win.wm_delete_window {
                    done = true;
                }
            }
            Event::MotionNotify(m) if m.event == win.window => {
                let (mx, my) = (m.event_x as i32, m.event_y as i32);
                let nok = ok_r.contains(mx, my);
                let ncan = cancel_r.contains(mx, my);
                if nok != hover_ok || ncan != hover_cancel {
                    hover_ok = nok;
                    hover_cancel = ncan;
                    need_paint = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == win.window && bp.detail == 1 => {
                let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                if ok_r.contains(mx, my) {
                    match validate(&path_str) {
                        Ok(valid) => {
                            result = Some(valid);
                            done = true;
                        }
                        Err(why) => {
                            err_msg = why;
                            need_paint = true;
                        }
                    }
                } else if cancel_r.contains(mx, my) {
                    done = true;
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let shift = kp.state.contains(KeyButMask::SHIFT);
                let sym = phys.shifted_keysym(kp.detail, shift);
                if phys.is_keycode(kp.detail, XK_ESCAPE) {
                    done = true;
                } else if phys.is_keycode(kp.detail, XK_RETURN) || sym == XK_KP_ENTER {
                    match validate(&path_str) {
                        Ok(valid) => {
                            result = Some(valid);
                            done = true;
                        }
                        Err(why) => {
                            err_msg = why;
                            need_paint = true;
                        }
                    }
                } else if sym == XK_BACKSPACE {
                    path_str.pop();
                    err_msg.clear();
                    need_paint = true;
                } else if let Some(ch) = typed_char(&tkeys, kp.detail, kp.state) {
                    path_str.push(ch);
                    err_msg.clear();
                    need_paint = true;
                }
            }
            _ => {}
        }
        if need_paint && !done {
            render_fn(&mut surf, text, &path_str, &err_msg, hover_ok, hover_cancel);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_parent_expose();
    result
}
