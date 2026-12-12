//! Native zero-flicker popups & modal dialogs for Sticky Notes styled with
//! NFUA OS Modern Design Code (`C6 — Titanium Neon` + Code C Plush Shapes):
//! - Floating rounded pill Colour Picker popover with circular colour dots & active white ring
//! - Confirm Delete modal dialog with full-pill action buttons
//! - Help / About dialog with strict 90° sharp NFUA 3×3 logo & rounded shortcuts card

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::{
    self, create_popup_window, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::x11::{KeyboardGrabGuard, PointerGrabGuard};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BackPixmap, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gravity, InputFocus,
    WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::store::{COLOURS, DISPLAY_NAME, VERSION};
use crate::theme_look::{draw_disc, draw_ring, list_palette, note_strip_body, swatch_edge, Rgb};
use crate::x11_util::{
    self, set_fixed_dialog_hints, set_window_title, set_wm_class, set_wm_protocols, X11Atoms,
};

/// Show the floating rounded pill 6-colour picker popover anchored at `(anchor_x, anchor_y)` with RAII grabs.
/// Returns `Some("yellow" | ...)` if the user picked a colour, or `None` on cancel.
#[allow(clippy::too_many_arguments)]
pub fn show_colour_popup(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    pkeys: &PhysicalKeys,
    scale: f32,
    light: bool,
    accent: Rgb,
    current_colour: &str,
    anchor_x: i32,
    anchor_y: i32,
) -> Option<String> {
    let _ = text;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let scr = &conn.setup().roots[screen_num];
    let root = scr.root;
    let depth = scr.root_depth;
    let pal = list_palette(light, accent);
    let tok = pal.tok;

    let pad_x = s(10);
    let pad_y = s(8);
    let slot = s(30);
    let w = pad_x * 2 + slot * (COLOURS.len() as i32);
    let h = pad_y * 2 + slot;

    let mut px = anchor_x;
    let mut py = anchor_y;
    let sw = scr.width_in_pixels as i32;
    let sh = scr.height_in_pixels as i32;
    if px + w > sw - s(4) {
        px = (sw - w - s(4)).max(0);
    }
    if py + h > sh - s(4) {
        py = (sh - h - s(4)).max(0);
    }

    let (win, gc) = create_popup_window(
        conn,
        screen_num,
        px as i16,
        py as i16,
        w as u16,
        h as u16,
        EventMask::EXPOSURE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::KEY_PRESS
            | EventMask::LEAVE_WINDOW,
    )
    .ok()?;

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);

    let mut hovered: Option<usize> = COLOURS.iter().position(|&c| c == current_colour);
    let bdr = s(1).max(1);
    let r_pill = ModernTokens::radius_px(tok.r_pill, w, h, scale);

    let draw_popup = |surf: &mut ShmSurface, hov: Option<usize>| {
        surf.clear(tok.canvas);
        fill_rounded_rect(surf, 0, 0, w, h, r_pill, tok.card);
        stroke_rounded_rect(surf, 0, 0, w, h, r_pill, bdr, tok.border_strong);

        let dot_r = (9.0 * scale).max(5.0);
        let hov_r = (13.5 * scale).max(8.0);
        let cy = (h as f32) * 0.5;

        for (i, &col) in COLOURS.iter().enumerate() {
            let cx = (pad_x + (i as i32) * slot) as f32 + (slot as f32) * 0.5;
            let is_hov = hov == Some(i);
            let is_active = col == current_colour;

            if is_hov {
                draw_disc(surf, cx, cy, hov_r, tok.hover);
            }

            let (strip, _) = note_strip_body(col, light);
            draw_disc(surf, cx, cy, dot_r, strip);

            if is_active {
                if light {
                    // Outer subtle dark halo + crisp white ring so active state pops on white cards
                    draw_ring(
                        surf,
                        cx,
                        cy,
                        dot_r + (3.1 * scale),
                        (1.2 * scale).max(1.0),
                        tok.text,
                    );
                    draw_ring(
                        surf,
                        cx,
                        cy,
                        dot_r + (1.7 * scale),
                        (2.0 * scale).max(1.6),
                        (255, 255, 255),
                    );
                } else {
                    // Crisp white active ring with clean separation on Titanium Neon dark card
                    draw_ring(
                        surf,
                        cx,
                        cy,
                        dot_r + (2.4 * scale),
                        (2.0 * scale).max(1.8),
                        (255, 255, 255),
                    );
                }
            } else {
                let ring = swatch_edge(col, light);
                draw_ring(surf, cx, cy, dot_r, (1.0 * scale).max(1.0), ring);
            }
        }
    };

    draw_popup(&mut surf, hovered);
    let _ = conn.map_window(win);
    let _ = surf.present(conn, win, gc, depth);
    let _ = conn.flush();

    // Compile-time leak-proof RAII grabs
    let _pgrab = PointerGrabGuard::acquire(
        conn,
        win,
        true,
        EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
    );
    let _kgrab = KeyboardGrabGuard::acquire(conn, win, true);
    let _ = conn.flush();

    let xfd = conn.stream().as_raw_fd();
    let mut picked: Option<String> = None;
    let mut done = false;
    const COLOUR_POPUP_TIMEOUT: Duration = Duration::from_secs(20);
    let deadline = Instant::now() + COLOUR_POPUP_TIMEOUT;

    // An event x11rb already read while drawing (reply requests) is handed back by the wait.
    let mut pending: Option<Event> = None;
    while !done && Instant::now() < deadline {
        let mut need = false;
        while let Some(ev) = pending.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            match ev {
                Event::Expose(_) => need = true,
                Event::MotionNotify(mn) => {
                    let rx = mn.root_x as i32 - px;
                    let ry = mn.root_y as i32 - py;
                    let nh = if rx >= pad_x && rx < w - pad_x && ry >= 0 && ry < h {
                        let idx = ((rx - pad_x) / slot) as usize;
                        (idx < COLOURS.len()).then_some(idx)
                    } else {
                        None
                    };
                    if nh != hovered {
                        hovered = nh;
                        need = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    let rx = bp.root_x as i32 - px;
                    let ry = bp.root_y as i32 - py;
                    if rx >= pad_x && rx < w - pad_x && ry >= 0 && ry < h {
                        let idx = ((rx - pad_x) / slot) as usize;
                        if let Some(&col) = COLOURS.get(idx) {
                            picked = Some(col.to_string());
                        }
                    }
                    done = true;
                }
                Event::KeyPress(kp) => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    if sym == XK_ESCAPE {
                        done = true;
                    } else if sym == XK_LEFT || sym == XK_UP {
                        let cur = hovered.unwrap_or(0);
                        hovered = Some(if cur == 0 {
                            COLOURS.len() - 1
                        } else {
                            cur - 1
                        });
                        need = true;
                    } else if sym == XK_RIGHT || sym == XK_DOWN {
                        let cur = hovered.map(|i| (i + 1) % COLOURS.len()).unwrap_or(0);
                        hovered = Some(cur);
                        need = true;
                    } else if sym == XK_RETURN {
                        if let Some(i) = hovered {
                            picked = Some(COLOURS[i].to_string());
                        }
                        done = true;
                    }
                }
                _ => {}
            }
        }
        if need && !done {
            draw_popup(&mut surf, hovered);
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        }
        if !done && Instant::now() < deadline {
            match crate::wait_x_or_signal_until(conn, xfd, Some(deadline)) {
                Ok(ev) => pending = ev,
                Err(()) => done = true,
            }
            if crate::stop_requested() || Instant::now() >= deadline {
                done = true;
            }
        }
    }

    drop(_kgrab);
    drop(_pgrab);
    surf.release(conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    let _ = root;
    shm_surface::trim_heap();
    picked
}

/// Crisp HiDPI modal confirmation dialog (`Delete` / `Cancel`). Returns `true` if confirmed.
#[allow(clippy::too_many_arguments)]
pub fn show_confirm_dialog(
    conn: &RustConnection,
    screen_num: usize,
    atoms: &X11Atoms,
    text: &mut TextEngine,
    pkeys: &PhysicalKeys,
    scale: f32,
    light: bool,
    accent: Rgb,
    title: &str,
    message: &str,
    confirm_label: &str,
    danger: bool,
) -> bool {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let scr = &conn.setup().roots[screen_num];
    let root = scr.root;
    let depth = scr.root_depth;
    let pal = list_palette(light, accent);
    let tok = pal.tok;

    let pad = s(16);
    let max_msg_w = message
        .lines()
        .map(|line| text.measure_width(line, 12.0, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let w = s(432)
        .max(max_msg_w + pad * 2 + s(36))
        .min((scr.width_in_pixels as i32 - s(24)).max(s(320)));
    let h = s(180);
    let x = ((scr.width_in_pixels as i32) - w) / 2;
    let y = ((scr.height_in_pixels as i32) - h) / 2;

    let Ok(win) = conn.generate_id() else {
        return false;
    };
    let Ok(gc) = conn.generate_id() else {
        return false;
    };
    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .event_mask(
            EventMask::EXPOSURE
                | EventMask::BUTTON_PRESS
                | EventMask::POINTER_MOTION
                | EventMask::KEY_PRESS,
        );
    if conn
        .create_window(
            depth,
            win,
            root,
            x as i16,
            y as i16,
            w as u16,
            h as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            scr.root_visual,
            &aux,
        )
        .is_err()
    {
        return false;
    }
    let _ = conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0));
    set_window_title(conn, win, atoms, title);
    set_wm_class(conn, win, "nfua-sticky", "nfua-sticky");
    set_wm_protocols(conn, win, atoms);
    set_fixed_dialog_hints(conn, win, x, y, w, h);

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);

    let cancel_lbl = i18n::tr("Cancel");
    let strip_h = s(58);
    let ok_tw = text.measure_width(confirm_label, 12.0, scale, FontRole::UiBold);
    let cancel_tw = text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular);
    let btn_w = s(112).max(ok_tw.max(cancel_tw) + s(28));
    let btn_h = s(32);
    let cancel_rect = (
        w - s(18) - btn_w,
        h - strip_h + (strip_h - btn_h) / 2,
        btn_w,
        btn_h,
    );
    let ok_rect = (cancel_rect.0 - s(10) - btn_w, cancel_rect.1, btn_w, btn_h);
    let bdr = s(1).max(1);

    let mut hov_btn: Option<u8> = None; // 1 = ok, 2 = cancel

    let draw_dlg = |surf: &mut ShmSurface, text: &mut TextEngine, hov: Option<u8>| {
        surf.fill_rect(0, 0, w, h, tok.canvas);

        // Rounded message card
        let card_h = (h - strip_h - pad * 2).max(40);
        draw_card(surf, pad, pad, w - pad * 2, card_h, scale, &tok);

        let (asc, desc, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let mut ty = pad + s(18) + asc;
        for line in message.lines() {
            surf.draw_text(
                text,
                pad + s(16),
                ty,
                w - pad - s(16),
                line,
                12.0,
                scale,
                FontRole::UiRegular,
                tok.text,
            );
            ty += lh + s(5);
        }

        // Elevated bottom action bar
        surf.fill_rect(0, h - strip_h, w, strip_h, tok.sidebar);
        surf.fill_rect(0, h - strip_h, w, bdr, tok.border);

        // Full-pill Confirm button
        let r_ok = ModernTokens::radius_px(tok.r_pill, ok_rect.2, ok_rect.3, scale);
        let ok_bg = if danger {
            if hov == Some(1) {
                mix_rgb(tok.danger, (255, 255, 255), 0.14)
            } else {
                tok.danger
            }
        } else if hov == Some(1) {
            pal.accent_hover
        } else {
            pal.accent_text_bg
        };
        let ok_fg = if danger {
            (255, 255, 255)
        } else {
            pal.accent_text
        };
        fill_rounded_rect(surf, ok_rect.0, ok_rect.1, ok_rect.2, ok_rect.3, r_ok, ok_bg);
        let (b_asc, b_desc, _) = text.line_metrics(12.0, scale, FontRole::UiBold);
        let ok_tw = text.measure_width(confirm_label, 12.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            ok_rect.0 + (ok_rect.2 - ok_tw) / 2,
            ok_rect.1 + (ok_rect.3 + b_asc - b_desc) / 2,
            ok_rect.0 + ok_rect.2,
            confirm_label,
            12.0,
            scale,
            FontRole::UiBold,
            ok_fg,
        );

        // Full-pill Cancel button
        let r_c = ModernTokens::radius_px(tok.r_pill, cancel_rect.2, cancel_rect.3, scale);
        let c_bg = if hov == Some(2) {
            pal.button_hover
        } else {
            pal.button
        };
        fill_rounded_rect(
            surf,
            cancel_rect.0,
            cancel_rect.1,
            cancel_rect.2,
            cancel_rect.3,
            r_c,
            c_bg,
        );
        stroke_rounded_rect(
            surf,
            cancel_rect.0,
            cancel_rect.1,
            cancel_rect.2,
            cancel_rect.3,
            r_c,
            bdr,
            pal.button_border,
        );
        let c_tw = text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            cancel_rect.0 + (cancel_rect.2 - c_tw) / 2,
            cancel_rect.1 + (cancel_rect.3 + asc - desc) / 2,
            cancel_rect.0 + cancel_rect.2,
            cancel_lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            tok.text,
        );
    };

    draw_dlg(&mut surf, text, hov_btn);
    let _ = conn.map_window(win);
    let _ = surf.present(conn, win, gc, depth);
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let xfd = conn.stream().as_raw_fd();
    let mut confirmed = false;
    let mut done = false;
    let in_rect = |r: (i32, i32, i32, i32), px: i32, py: i32| {
        px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3
    };

    // An event x11rb already read while drawing (reply requests) is handed back by the wait.
    let mut pending: Option<Event> = None;
    while !done {
        let mut need = false;
        while let Some(ev) = pending.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            match ev {
                Event::Expose(e) if e.window == win => need = true,
                Event::ClientMessage(cm) if cm.window == win => {
                    if cm.type_ == atoms.wm_protocols
                        && cm.data.as_data32()[0] == atoms.wm_delete_window
                    {
                        done = true;
                    }
                }
                Event::MotionNotify(mn) if mn.event == win => {
                    let (mx, my) = (mn.event_x as i32, mn.event_y as i32);
                    let nh = if in_rect(ok_rect, mx, my) {
                        Some(1)
                    } else if in_rect(cancel_rect, mx, my) {
                        Some(2)
                    } else {
                        None
                    };
                    if nh != hov_btn {
                        hov_btn = nh;
                        need = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if in_rect(ok_rect, mx, my) {
                        confirmed = true;
                        done = true;
                    } else if in_rect(cancel_rect, mx, my) {
                        confirmed = false;
                        done = true;
                    }
                }
                Event::KeyPress(kp) if kp.event == win => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    if sym == XK_ESCAPE || sym == b'n' as u32 || sym == b'N' as u32 {
                        confirmed = false;
                        done = true;
                    } else if sym == XK_RETURN || sym == b'y' as u32 || sym == b'Y' as u32 {
                        confirmed = true;
                        done = true;
                    }
                }
                _ => {}
            }
        }
        if need && !done {
            draw_dlg(&mut surf, text, hov_btn);
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        }
        if !done {
            match crate::wait_x_or_signal(conn, xfd) {
                Ok(ev) => pending = ev,
                Err(()) => done = true,
            }
            if crate::stop_requested() {
                done = true;
            }
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    confirmed
}

/// Full Help / About Sticky Notes dialog with strict 90° sharp NFUA 3×3 emblem & shortcut card.
#[allow(clippy::too_many_arguments)]
pub fn show_about_dialog(
    conn: &RustConnection,
    screen_num: usize,
    atoms: &X11Atoms,
    text: &mut TextEngine,
    pkeys: &PhysicalKeys,
    scale: f32,
    light: bool,
    accent: Rgb,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let scr = &conn.setup().roots[screen_num];
    let root = scr.root;
    let depth = scr.root_depth;
    let pal = list_palette(light, accent);
    let tok = pal.tok;

    let shortcuts: &[(&str, &str)] = &[
        ("Ctrl+N", i18n::tr("New note")),
        ("Ctrl+H", i18n::tr("Open Notes list")),
        ("Ctrl+B / I / U / T", i18n::tr("Bold / Italic / Underline / Strikethrough")),
        ("Ctrl+Shift+L", i18n::tr("Toggle bullet list")),
        ("Ctrl+Z / Ctrl+Y", i18n::tr("Undo / Redo")),
        ("Ctrl+Shift+C", i18n::tr("Copy entire note (plain text)")),
        ("Ctrl+Shift+V", i18n::tr("Paste as plain text")),
        ("Ctrl+D", i18n::tr("Delete note (kept 7 days)")),
        ("Ctrl+W", i18n::tr("Close note (stays in Notes list)")),
        ("F1", i18n::tr("About & Keyboard Shortcuts")),
    ];
    let title_disp = i18n::tr(DISPLAY_NAME);
    let sub_disp = if i18n::current_locale() == "en" {
        format!("Version {VERSION} · Atomic JSON auto-save · 6 colours · Dark & Light")
    } else {
        format!(
            "{} {VERSION} · {} & {}",
            i18n::tr("Version"),
            i18n::tr("Dark"),
            i18n::tr("Light")
        )
    };
    let max_desc_w = shortcuts
        .iter()
        .map(|(_, d)| text.measure_width(d, 11.0, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let max_sub_w = text.measure_width(&sub_disp, 11.0, scale, FontRole::UiRegular);
    let w = s(492)
        .max(s(180 + 36 + 14) + max_desc_w)
        .max(s(96) + max_sub_w)
        .min((scr.width_in_pixels as i32 - s(24)).max(s(360)));
    let h = s(440);
    let x = ((scr.width_in_pixels as i32) - w) / 2;
    let y = ((scr.height_in_pixels as i32) - h) / 2;

    let Ok(win) = conn.generate_id() else {
        return;
    };
    let Ok(gc) = conn.generate_id() else {
        return;
    };
    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .event_mask(
            EventMask::EXPOSURE
                | EventMask::BUTTON_PRESS
                | EventMask::POINTER_MOTION
                | EventMask::KEY_PRESS,
        );
    if conn
        .create_window(
            depth,
            win,
            root,
            x as i16,
            y as i16,
            w as u16,
            h as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            scr.root_visual,
            &aux,
        )
        .is_err()
    {
        return;
    }
    let _ = conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0));
    set_window_title(conn, win, atoms, i18n::tr("About Sticky Notes"));
    set_wm_class(conn, win, "nfua-sticky", "nfua-sticky");
    set_wm_protocols(conn, win, atoms);
    set_fixed_dialog_hints(conn, win, x, y, w, h);

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);

    let ok_lbl = i18n::tr("OK");
    let ok_tw = text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold);
    let strip_h = s(56);
    let btn_w = s(98).max(ok_tw + s(32));
    let btn_h = s(32);
    let ok_rect = (
        w - s(18) - btn_w,
        h - strip_h + (strip_h - btn_h) / 2,
        btn_w,
        btn_h,
    );
    let bdr = s(1).max(1);
    let mut hov_ok = false;

    let draw_about = |surf: &mut ShmSurface, text: &mut TextEngine, hov: bool| {
        surf.fill_rect(0, 0, w, h, tok.canvas);

        // Strict 90° sharp-corner NFUA 3×3 emblem (Iron Rule #1)
        surf.draw_nfua_logo_3x3(s(22), s(20), s(40));

        let (ta, _, _) = text.line_metrics(15.0, scale, FontRole::UiBold);
        let (sa, sd, slh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            s(76),
            s(22) + ta,
            w - s(20),
            &format!("{title_disp} — NFUA OS"),
            15.0,
            scale,
            FontRole::UiBold,
            tok.text,
        );
        surf.draw_text(
            text,
            s(76),
            s(46) + sa,
            w - s(20),
            &sub_disp,
            11.0,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );

        // Elevated 12 lpx rounded shortcuts card
        let card_x = s(18);
        let card_y = s(78);
        let card_w = w - s(36);
        let card_h = (h - strip_h - card_y - s(14)).max(80);
        draw_card(surf, card_x, card_y, card_w, card_h, scale, &tok);

        let (ha, _, _) = text.line_metrics(12.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            card_x + s(16),
            card_y + s(14) + ha,
            card_x + card_w - s(16),
            i18n::tr("Keyboard Shortcuts"),
            12.0,
            scale,
            FontRole::UiBold,
            tok.text,
        );
        surf.fill_rect(
            card_x + s(16),
            card_y + s(38),
            card_w - s(32),
            bdr,
            tok.border,
        );

        let mut ry = card_y + s(48) + sa;
        for (k, desc) in shortcuts {
            surf.draw_text(
                text,
                card_x + s(16),
                ry,
                card_x + s(172),
                k,
                11.0,
                scale,
                FontRole::UiBold,
                tok.accent,
            );
            surf.draw_text(
                text,
                card_x + s(180),
                ry,
                card_x + card_w - s(14),
                desc,
                11.0,
                scale,
                FontRole::UiRegular,
                tok.text,
            );
            ry += slh + s(5);
        }

        // Elevated bottom action bar
        surf.fill_rect(0, h - strip_h, w, strip_h, tok.sidebar);
        surf.fill_rect(0, h - strip_h, w, bdr, tok.border);

        let r_ok = ModernTokens::radius_px(tok.r_pill, ok_rect.2, ok_rect.3, scale);
        let bg = if hov {
            pal.accent_hover
        } else {
            pal.accent_text_bg
        };
        fill_rounded_rect(surf, ok_rect.0, ok_rect.1, ok_rect.2, ok_rect.3, r_ok, bg);
        let tw = text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            ok_rect.0 + (ok_rect.2 - tw) / 2,
            ok_rect.1 + (ok_rect.3 + sa - sd) / 2,
            ok_rect.0 + ok_rect.2,
            ok_lbl,
            12.0,
            scale,
            FontRole::UiBold,
            pal.accent_text,
        );
    };

    draw_about(&mut surf, text, hov_ok);
    let _ = conn.map_window(win);
    let _ = surf.present(conn, win, gc, depth);
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let xfd = conn.stream().as_raw_fd();
    let mut done = false;
    // An event x11rb already read while drawing (reply requests) is handed back by the wait.
    let mut pending: Option<Event> = None;
    while !done {
        let mut need = false;
        while let Some(ev) = pending.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            match ev {
                Event::Expose(e) if e.window == win => need = true,
                Event::ClientMessage(cm) if cm.window == win => {
                    if cm.type_ == atoms.wm_protocols
                        && cm.data.as_data32()[0] == atoms.wm_delete_window
                    {
                        done = true;
                    }
                }
                Event::MotionNotify(mn) if mn.event == win => {
                    let (mx, my) = (mn.event_x as i32, mn.event_y as i32);
                    let nh = mx >= ok_rect.0
                        && mx < ok_rect.0 + ok_rect.2
                        && my >= ok_rect.1
                        && my < ok_rect.1 + ok_rect.3;
                    if nh != hov_ok {
                        hov_ok = nh;
                        need = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if mx >= ok_rect.0
                        && mx < ok_rect.0 + ok_rect.2
                        && my >= ok_rect.1
                        && my < ok_rect.1 + ok_rect.3
                    {
                        done = true;
                    }
                }
                Event::KeyPress(kp) if kp.event == win => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    if sym == XK_ESCAPE || sym == XK_RETURN {
                        done = true;
                    }
                }
                _ => {}
            }
        }
        if need && !done {
            draw_about(&mut surf, text, hov_ok);
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        }
        if !done {
            match crate::wait_x_or_signal(conn, xfd) {
                Ok(ev) => pending = ev,
                Err(()) => done = true,
            }
            if crate::stop_requested() {
                done = true;
            }
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    let _ = x11_util::workarea(conn, screen_num, atoms);
}
