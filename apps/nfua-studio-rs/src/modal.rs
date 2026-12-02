//! Native HiDPI zero-flicker modal text input prompt & external file picker helper.

use crate::draw;
use crate::theme::Palette;
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::shm_surface::{PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom;
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;

/// X11 keysym to the character it types (Latin-1, Unicode keysyms, Ukrainian / Cyrillic block).
fn keysym_to_char(sym: u32) -> Option<char> {
    const CYRILLIC: &str = "юабцдефгхийклмнопярстужвьызшэщчъЮАБЦДЕФГХИЙКЛМНОПЯРСТУЖВЬЫЗШЭЩЧЪ";
    match sym {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(sym),
        0x0100_0100..=0x0110_ffff => char::from_u32(sym - 0x0100_0000),
        0x06c0..=0x06ff => CYRILLIC.chars().nth((sym - 0x06c0) as usize),
        0x06a3 => Some('ё'),
        0x06a4 => Some('є'),
        0x06a6 => Some('і'),
        0x06a7 => Some('ї'),
        0x06ad => Some('ґ'),
        0x06b3 => Some('Ё'),
        0x06b4 => Some('Є'),
        0x06b6 => Some('І'),
        0x06b7 => Some('Ї'),
        0x06bd => Some('Ґ'),
        _ => None,
    }
}

/// Pick the keysym of the active XKB group (bits 13-14 of the key state) out of one keycode's
/// column list; keys without symbols in that group fall back to the first group.
fn char_from_columns(syms: &[u32], state: u16) -> Option<char> {
    let shift = state & 1 != 0;
    let caps = state & 2 != 0;
    let col = |i: usize| syms.get(i).copied().unwrap_or(0);
    let group = usize::from((state >> 13) & 3) * 2;
    let base = if col(group) != 0 || col(group + 1) != 0 { group } else { 0 };
    let sym = if shift && col(base + 1) != 0 { col(base + 1) } else { col(base) };
    let ch = keysym_to_char(sym)?;
    if caps && ch.is_alphabetic() {
        if shift { ch.to_lowercase().next() } else { ch.to_uppercase().next() }
    } else {
        Some(ch)
    }
}

/// Character typed by a `KeyPress` in the active keyboard layout (US, Ukrainian, ...).
pub fn typed_char(conn: &RustConnection, keycode: u8, state: KeyButMask) -> Option<char> {
    if keycode < conn.setup().min_keycode {
        return None;
    }
    let rep = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    char_from_columns(&rep.keysyms, u16::from(state))
}

/// Open a native HiDPI modal text-entry dialog. Returns `Some(text)` on OK/Enter, `None` on Cancel/Esc.
#[allow(clippy::too_many_arguments)]
pub fn ask_text<F: FnMut()>(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    pal: &Palette,
    scale: f32,
    title: &str,
    label: &str,
    initial: &str,
    on_parent_expose: &mut F,
) -> Option<String> {
    let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
    let b1 = (1.0 * scale).round().max(1.0) as i32;
    let dw = sc(440) as u32;
    let dh = sc(176) as u32;

    let screen = &conn.setup().roots[screen_num];
    let (px, py) = window_geom::query_outer_geometry(conn, screen.root, parent)
        .map(|(x, y, w, h)| (x + (w as i32 - dw as i32) / 2, y + (h as i32 - dh as i32) / 2))
        .unwrap_or((sc(200), sc(200)));
    let (wx, wy, ww, wh) =
        window_geom::clamp_client_to_workarea(conn, screen_num, px, py, dw, dh, dw, dh);

    let win = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        ww,
        wh,
        Some((ww, wh)),
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    )
    .ok()?;
    let _ = window_geom::set_window_title(conn, win.window, title);
    let _ = conn.change_property(
        x11rb::protocol::xproto::PropMode::REPLACE,
        win.window,
        x11rb::protocol::xproto::AtomEnum::WM_TRANSIENT_FOR,
        x11rb::protocol::xproto::AtomEnum::WINDOW,
        32,
        1,
        &parent.to_ne_bytes(),
    );

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, ww, wh);
    let keys = PhysicalKeys::from_connection(conn);
    let mut buf = initial.to_string();
    let mut hover_btn: Option<usize> = None;

    let pad = sc(20);
    let btn_h = sc(32);
    let btn_w = sc(92);
    let cancel_r = (ww as i32 - pad - btn_w * 2 - sc(10), wh as i32 - pad - btn_h, btn_w, btn_h);
    let ok_r = (ww as i32 - pad - btn_w, wh as i32 - pad - btn_h, btn_w, btn_h);

    let paint = |surf: &mut ShmSurface, text: &mut TextEngine, buf: &str, hov: Option<usize>| {
        surf.clear(pal.panel);
        surf.stroke_rect(0, 0, ww as i32, wh as i32, b1, pal.border);

        // Title heading
        let t_el = text.elide_right(title, ww as i32 - pad * 2, 13.5, scale, FontRole::UiBold);
        crate::theme::draw_txt(
            surf,
            text,
            pad,
            sc(16),
            &t_el,
            13.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );

        // Prompt label
        let (_, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let l_el = text.elide_right(label, ww as i32 - pad * 2, 11.5, scale, FontRole::UiRegular);
        crate::theme::draw_txt(
            surf,
            text,
            pad,
            sc(42),
            &l_el,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );

        // Modern rounded input field with accent focus ring
        let fx = pad;
        let fy = sc(68);
        let fw = ww as i32 - pad * 2;
        let fh = sc(34);
        let fr = sc(7);
        draw::fill_rounded_rect(surf, fx, fy, fw, fh, fr, pal.field);
        draw::stroke_rounded_rect(surf, fx, fy, fw, fh, fr, (b1 * 2).max(2), pal.field_border_focus);
        let el = text.elide_right(buf, fw - sc(20), 12.0, scale, FontRole::UiRegular);
        let (_, _, flh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        crate::theme::draw_txt(
            surf,
            text,
            fx + sc(10),
            fy + (fh - flh) / 2,
            &el,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.field_text,
        );
        let cw = text.measure_width(&el, 12.0, scale, FontRole::UiRegular);
        surf.fill_rect(fx + sc(10) + cw + 1, fy + sc(7), b1.max(2), fh - sc(14), pal.accent);

        // Subtle divider above footer buttons
        surf.fill_rect(pad, wh as i32 - pad - btn_h - sc(14), ww as i32 - pad * 2, b1, pal.line);

        // Secondary Cancel pill & Primary Accent OK pill
        let buttons = [
            (0usize, ok_r, "Confirm", true),
            (1usize, cancel_r, "Cancel", false),
        ];
        for (idx, (rx, ry, rw, rh), lbl, primary) in buttons {
            let hovered = hov == Some(idx);
            let bg = if primary {
                if hovered { pal.accent_hover } else { pal.accent }
            } else if hovered {
                pal.button_hover
            } else {
                pal.button
            };
            let fg = if primary { pal.accent_ink } else { pal.text };
            draw::fill_pill(surf, rx, ry, rw, rh, bg);
            if !primary {
                draw::stroke_pill(surf, rx, ry, rw, rh, b1, pal.border);
            }
            let role = if primary { FontRole::UiBold } else { FontRole::UiRegular };
            let tw = text.measure_width(lbl, 11.5, scale, role);
            crate::theme::draw_txt(
                surf,
                text,
                rx + (rw - tw) / 2,
                ry + (rh - lh) / 2,
                lbl,
                11.5,
                scale,
                role,
                fg,
            );
        }
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    paint(&mut surf, text, &buf, hover_btn);
    let _ = conn.map_window(win.window);
    let _ = window_geom::raise_and_activate(conn, screen.root, win.window);
    let _ = conn.flush();

    let xfd = conn.stream().as_raw_fd();
    let mut result: Option<Option<String>> = None;

    while result.is_none() {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == win.window && e.count == 0 {
                        paint(&mut surf, text, &buf, hover_btn);
                    } else if e.window == parent && e.count == 0 {
                        on_parent_expose();
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == win.window && cm.data.as_data32()[0] == win.wm_delete_window {
                        result = Some(None);
                    }
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(ev) => {
                    clip.handle_selection_clear(&ev);
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let next = if mx >= ok_r.0 && mx < ok_r.0 + ok_r.2 && my >= ok_r.1 && my < ok_r.1 + ok_r.3 {
                        Some(0)
                    } else if mx >= cancel_r.0 && mx < cancel_r.0 + cancel_r.2 && my >= cancel_r.1 && my < cancel_r.1 + cancel_r.3 {
                        Some(1)
                    } else {
                        None
                    };
                    if next != hover_btn {
                        hover_btn = next;
                        paint(&mut surf, text, &buf, hover_btn);
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if mx >= ok_r.0 && mx < ok_r.0 + ok_r.2 && my >= ok_r.1 && my < ok_r.1 + ok_r.3 {
                        let t = buf.trim().to_string();
                        result = Some(if t.is_empty() { None } else { Some(t) });
                    } else if mx >= cancel_r.0 && mx < cancel_r.0 + cancel_r.2 && my >= cancel_r.1 && my < cancel_r.1 + cancel_r.3 {
                        result = Some(None);
                    }
                }
                Event::KeyPress(k) if k.event == win.window => {
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let sym = keys.shifted_keysym(k.detail, shift);
                    let base = keys.group0_keysym(k.detail);
                    if sym == XK_ESCAPE {
                        result = Some(None);
                    } else if sym == XK_RETURN || sym == XK_KP_ENTER {
                        let t = buf.trim().to_string();
                        result = Some(if t.is_empty() { None } else { Some(t) });
                    } else if sym == XK_BACKSPACE {
                        buf.pop();
                        paint(&mut surf, text, &buf, hover_btn);
                    } else if ctrl && base == b'v' as u32 {
                        if let Some(pasted) =
                            clip.read_text(conn, win.window, false, Duration::from_millis(150))
                        {
                            let clean: String =
                                pasted.chars().filter(|c| *c != '\n' && *c != '\r').collect();
                            buf.push_str(&clean);
                            paint(&mut surf, text, &buf, hover_btn);
                        }
                    } else if ctrl && base == b'c' as u32 {
                        clip.set_text(conn, win.window, buf.clone());
                    } else if ctrl && base == b'u' as u32 {
                        buf.clear();
                        paint(&mut surf, text, &buf, hover_btn);
                    } else if !ctrl && !k.state.contains(KeyButMask::MOD1) {
                        if let Some(ch) = typed_char(conn, k.detail, k.state) {
                            buf.push(ch);
                            paint(&mut surf, text, &buf, hover_btn);
                        }
                    }
                }
                _ => {}
            }
        }
        if result.is_some() {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut pfd, 1, 50);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    on_parent_expose();
    result.flatten()
}

/// Try native file/folder picker (`zenity` / `kdialog`), returning `Some(path)` if chosen.
pub fn system_file_picker(mode: &str, title: &str, default_name: Option<&str>) -> Option<String> {
    if let Some(zen) = crate::apply::find_command("zenity") {
        let mut cmd = Command::new(zen);
        cmd.arg("--file-selection").arg(format!("--title={title}"));
        match mode {
            "folder" => {
                cmd.arg("--directory");
            }
            "save" => {
                cmd.arg("--save").arg("--confirm-overwrite");
                if let Some(n) = default_name {
                    cmd.arg(format!("--filename={n}"));
                }
            }
            _ => {}
        }
        if let Ok(out) = cmd.stdin(Stdio::null()).stderr(Stdio::null()).output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return Some(s);
                }
            }
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_text_follows_the_active_layout() {
        // keycode columns: US lower / upper, Ukrainian lower / upper
        let key_s = [0x73, 0x53, 0x06a6, 0x06b6];
        assert_eq!(char_from_columns(&key_s, 0), Some('s'));
        assert_eq!(char_from_columns(&key_s, 1), Some('S'));
        assert_eq!(char_from_columns(&key_s, 1 << 13), Some('і'));
        assert_eq!(char_from_columns(&key_s, (1 << 13) | 1), Some('І'));
        assert_eq!(char_from_columns(&key_s, (1 << 13) | 2), Some('І'));
        // A key with no Ukrainian column falls back to the first group
        assert_eq!(char_from_columns(&[0x35, 0x25, 0, 0], 1 << 13), Some('5'));
        // Return / Tab never type text
        assert_eq!(char_from_columns(&[0xff0d, 0, 0, 0], 0), None);
        assert_eq!(keysym_to_char(0x06c1), Some('а'));
        assert_eq!(keysym_to_char(0x06ff), Some('Ъ'));
    }
}
