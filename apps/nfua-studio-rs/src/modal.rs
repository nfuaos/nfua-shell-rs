//! Native HiDPI zero-flicker modal text input prompt & external file picker helper.

use crate::draw;
use crate::theme::Palette;
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::i18n;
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

// X11 keysym -> typed character comes from the shared table (Latin-1, Unicode keysyms and the
// Ukrainian letters of the legacy Cyrillic block) instead of a private copy.
use nfua_common_rs::xkb::keysym_to_char;

/// Pick the keysym of the active XKB group (bits 13-14 of the key state) out of one keycode's
/// column list; keys without symbols in that group fall back to the first group.
fn char_from_columns(syms: &[u32], state: u16) -> Option<char> {
    let shift = state & 1 != 0;
    let caps = state & 2 != 0;
    let col = |i: usize| syms.get(i).copied().unwrap_or(0);
    // Only layout groups 1-2 have a fixed place in the core keymap (columns 0-1 / 2-3);
    // columns 4+ are extra levels of group 1, not further groups.
    let group = if nfua_common_rs::xkb::active_group(state) == 1 { 2 } else { 0 };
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
    let mut st = u16::from(state);
    // A plain core-protocol client is not told the active layout group in the event state
    // (bits 13-14 stay 0), so a second layout (us,ua) would still type Latin letters: ask XKB.
    if needs_group_query(&rep.keysyms, st) {
        if let Some(g) = query_xkb_group(conn) {
            st = with_group(st, g);
        }
    }
    char_from_columns(&rep.keysyms, st)
}

/// True when the event carries no layout group but the key has symbols in a second group.
fn needs_group_query(syms: &[u32], state: u16) -> bool {
    (state >> 13) & 3 == 0 && syms.get(2).copied().unwrap_or(0) != 0
}

/// `state` with the XKB layout group placed in bits 13-14.
fn with_group(state: u16, group: u8) -> u16 {
    (state & !(3 << 13)) | (u16::from(group & 3) << 13)
}

/// Raw 32-byte XKB reply (only a few bytes are read).
struct RawReply([u8; 32]);

impl x11rb::x11_utils::TryParse for RawReply {
    fn try_parse(value: &[u8]) -> Result<(Self, &[u8]), x11rb::errors::ParseError> {
        if value.len() < 32 {
            return Err(x11rb::errors::ParseError::InsufficientData);
        }
        let mut b = [0u8; 32];
        b.copy_from_slice(&value[..32]);
        Ok((Self(b), &value[32..]))
    }
}

/// Send an 8-byte XKB request (major, minor, length 2, two u16 fields in client byte order).
fn xkb_request(conn: &RustConnection, op: u8, minor: u8, a: u16, b: u16) -> Option<[u8; 32]> {
    use x11rb::connection::RequestConnection;
    let len = 2u16.to_ne_bytes();
    let (a, b) = (a.to_ne_bytes(), b.to_ne_bytes());
    let req = [op, minor, len[0], len[1], a[0], a[1], b[0], b[1]];
    let cookie = conn
        .send_request_with_reply::<RawReply>(&[std::io::IoSlice::new(&req)], Vec::new())
        .ok()?;
    cookie.reply().ok().map(|r| r.0)
}

/// Active layout group from XKB `GetState` (reply byte 12), after a one-time `UseExtension`.
fn query_xkb_group(conn: &RustConnection) -> Option<u8> {
    use std::sync::OnceLock;
    use x11rb::connection::RequestConnection;
    static OPCODE: OnceLock<Option<u8>> = OnceLock::new();
    let op = (*OPCODE.get_or_init(|| {
        let op = conn.extension_information("XKEYBOARD").ok()??.major_opcode;
        // UseExtension 1.0; reply byte 1 = supported.
        let rep = xkb_request(conn, op, 0, 1, 0)?;
        (rep[1] != 0).then_some(op)
    }))?;
    // GetState on the core keyboard (XkbUseCoreKbd = 0x100).
    let rep = xkb_request(conn, op, 4, 0x0100, 0)?;
    Some(rep[12] & 3)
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
    window_geom::set_window_title(conn, win.window, title);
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
    let ok_lbl = i18n::tr("Confirm");
    let cancel_lbl = i18n::tr("Cancel");
    let max_btn_w = ((ww as i32 - pad * 2 - sc(10)) / 2).max(sc(92));
    let btn_w = (text
        .measure_width(ok_lbl, 11.5, scale, FontRole::UiBold)
        .max(text.measure_width(cancel_lbl, 11.5, scale, FontRole::UiRegular))
        + sc(28))
    .clamp(sc(92), max_btn_w);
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
            (0usize, ok_r, ok_lbl, true),
            (1usize, cancel_r, cancel_lbl, false),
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
    window_geom::raise_and_activate(conn, screen.root, win.window);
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
        // Shared Ukrainian-only table: legacy keysyms of letters outside the Ukrainian
        // alphabet type nothing.
        assert_eq!(keysym_to_char(0x06ff), None);
        assert_eq!(keysym_to_char(0x06a3), None);
        assert_eq!(char_from_columns(&[0x73, 0x53, 0x06d9, 0x06f9], with_group(0, 1)), None);
    }

    /// Regression: core KeyPress events never carry the XKB group, so with `us,ua` and the
    /// Ukrainian layout active every key still typed Latin. The group is now asked from XKB
    /// and folded into the state before the column lookup.
    #[test]
    fn missing_event_group_is_filled_from_xkb() {
        let key_g = [0x67, 0x47, 0x06d0, 0x06f0]; // g / G / п / П
        assert!(needs_group_query(&key_g, 0));
        assert!(needs_group_query(&key_g, 1)); // Shift held
        assert!(!needs_group_query(&key_g, 1 << 13)); // event already carries the group
        assert!(!needs_group_query(&[0x35, 0x25, 0, 0], 0)); // no second layout on this key
        assert_eq!(char_from_columns(&key_g, with_group(0, 1)), Some('п'));
        assert_eq!(char_from_columns(&key_g, with_group(1, 1)), Some('П'));
        assert_eq!(char_from_columns(&key_g, with_group(0, 0)), Some('g'));
        // Ukrainian-only letters: ї / є / ґ
        assert_eq!(char_from_columns(&[0x5d, 0x7d, 0x06a7, 0x06b7], with_group(0, 1)), Some('ї'));
        assert_eq!(char_from_columns(&[0x27, 0x22, 0x06a4, 0x06b4], with_group(1, 1)), Some('Є'));
        assert_eq!(char_from_columns(&[0x60, 0x7e, 0x06ad, 0x06bd], with_group(0, 1)), Some('ґ'));
    }

    #[test]
    fn extra_group1_levels_are_not_read_as_another_layout() {
        // Columns 4/5 hold extra levels of group 1, never a third layout.
        let key = [0x61, 0x41, 0x06c6, 0x06e6, 0x00e6, 0x00c6];
        assert_eq!(char_from_columns(&key, with_group(0, 2)), Some('a'));
        assert_eq!(with_group(0xffff, 1) >> 13 & 3, 1);
    }
}
