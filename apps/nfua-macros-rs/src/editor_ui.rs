//! Native 200% HiDPI X11 modal dialogs for NFUA Macros & Snippets:
//! - `MacroDialog` (1:1 with `nfua_macros/editor.py::MacroDialog`)
//! - `SnippetDialog` (1:1 with `nfua_macros/editor.py::SnippetDialog`)
//! - `StepDialog` (1:1 with `nfua_macros/editor.py::StepDialog`)
//! - `TextPromptDialog` (Add/Edit Phrase, Import/Export file path)
//! - `InfoDialog` (Check Conflicts summary / alerts)

use crate::conflicts::{self, KeybinderBinding};
use crate::model::{self, MacroRule, MacroStep, Rule, Scope, SnippetRule, TEMPLATE_VARS};
use crate::theme_ui::Palette;
use crate::widgets::{
    self, draw_button, draw_checkbox, draw_combo, draw_group_box, draw_panel_card,
    draw_rounded_box, draw_text, draw_toggle, draw_vscrollbar, sc, BtnStyle, TextInput, UiRect,
    UI_LPX,
};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, UnsavedChoice};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::modern_ui::{fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::json;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

/// Logical width of the Add / Edit Macro Step dialog: wide enough for the full localized `Insert:` chip row.
const STEP_DIALOG_W: i32 = 660;
/// Logical width of the snippet editor dialog: wide enough for localized `Insert:` + chips.
const SNIPPET_DIALOG_W: i32 = 660;

fn tr_up_label() -> &'static str {
    if i18n::current_locale() == "en" {
        "Up"
    } else {
        let p = i18n::tr("Move Up");
        if p != "Move Up" {
            p
        } else {
            i18n::tr("Move up")
        }
    }
}

fn tr_down_label() -> &'static str {
    if i18n::current_locale() == "en" {
        "Down"
    } else {
        let p = i18n::tr("Move Down");
        if p != "Move Down" {
            p
        } else {
            i18n::tr("Move down")
        }
    }
}

fn display_step(step: &MacroStep) -> String {
    let raw = model::describe_step(step);
    if i18n::current_locale() == "en" {
        return raw;
    }
    match step {
        MacroStep::Delay { ms } => format!("DELAY  {ms} {}", i18n::tr("ms")),
        MacroStep::Run {
            command,
            to_clipboard: true,
            ..
        } => format!("RUN    {command}{}", i18n::tr(" -> clipboard")),
        _ => raw,
    }
}

fn btn_width(text_eng: &mut TextEngine, label: &str, min_lpx: f32, scale: f32) -> i32 {
    let tw = text_eng.measure_width(label, UI_LPX, scale, FontRole::UiRegular);
    let min_px = sc(min_lpx, scale);
    (tw + sc(widgets::BTN_PAD_LPX * 2.0 + 6.0, scale)).max(min_px)
}

fn wrap_info_lines(
    text_eng: &mut TextEngine,
    lines: &[String],
    max_w: i32,
    lpx: f32,
    scale: f32,
) -> Vec<String> {
    let mut out = Vec::new();
    for raw in lines {
        if raw.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in raw.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if !cur.is_empty() && text_eng.measure_width(&cand, lpx, scale, FontRole::UiRegular) > max_w {
                out.push(cur);
                cur = word.to_string();
            } else {
                cur = cand;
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

fn modal_events() -> EventMask {
    EventMask::EXPOSURE
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::STRUCTURE_NOTIFY
}

fn open_modal_window(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    title: &str,
    log_w: i32,
    log_h: i32,
    scale: f32,
) -> Result<(Window, u32, u8, u32, u32, u32), String> {
    let w = sc(log_w as f32, scale).max(200) as u32;
    let h = sc(log_h as f32, scale).max(140) as u32;
    let root = conn.setup().roots[screen_num].root;
    let (px, py, pw, ph) =
        window_geom::query_outer_geometry(conn, root, parent).unwrap_or((160, 120, 1040, 700));
    let x = px + (pw as i32 - w as i32) / 2;
    let y = py + (ph as i32 - h as i32) / 2;
    let (cx, cy, cw, ch) = window_geom::clamp_to_workarea(conn, screen_num, x, y, w, h, w, h);
    let zwin = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        cx,
        cy,
        cw,
        ch,
        cw,
        ch,
        Some((cw, ch)),
        modal_events(),
    )?;
    window_geom::set_window_title(conn, zwin.window, title);
    window_geom::set_wm_class(conn, zwin.window, model::APP, model::APP);
    let _ = conn.change_property32(
        PropMode::REPLACE,
        zwin.window,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );
    let wm_type = conn
        .intern_atom(false, b"_NET_WM_WINDOW_TYPE")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    let dlg_atom = conn
        .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DIALOG")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    if wm_type != 0 && dlg_atom != 0 {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            zwin.window,
            wm_type,
            AtomEnum::ATOM,
            &[dlg_atom],
        );
    }
    Ok((zwin.window, zwin.gc, zwin.depth, zwin.wm_delete_window, cw, ch))
}

fn screen_anchor_for_rect(conn: &RustConnection, root: Window, win: Window, r: UiRect) -> (i32, i32) {
    if let Ok(cookie) = conn.translate_coordinates(win, root, r.x as i16, (r.y + r.h) as i16) {
        if let Ok(rep) = cookie.reply() {
            return (rep.dst_x as i32, rep.dst_y as i32);
        }
    }
    (r.x, r.y + r.h)
}

fn scope_mode_label(mode: &str) -> &'static str {
    i18n::tr(match mode {
        "include" => "Only in matching windows (include)",
        "exclude" => "Except in matching windows (exclude)",
        _ => "Global (all windows)",
    })
}

fn boundary_label(b: &str) -> &'static str {
    i18n::tr(match b {
        "immediate" => "Immediate (expand as soon as typed)",
        _ => "End character (space, punctuation, Enter, Tab)",
    })
}

fn send_mode_label(s: &str) -> &'static str {
    i18n::tr(match s {
        "type" => "Type characters via XTest",
        _ => "Paste via clipboard (fast)",
    })
}

fn expansion_mode_label(e: &str) -> &'static str {
    i18n::tr(match e {
        "rotate" => "Rotating phrase list",
        _ => "Single template text",
    })
}

fn step_type_label(t: &str) -> &'static str {
    i18n::tr(match t {
        "key" => "Send Key Combo",
        "delay" => "Wait / Delay (10–10000 ms)",
        "focus_or_launch" => "Focus Window or Launch Command",
        "run" => "Run Command (no shell)",
        _ => "Paste Text (with template variables)",
    })
}

/// Shared X11 / theme / font context passed to modal dialogs.
pub struct ModalHost<'a> {
    pub conn: &'a RustConnection,
    pub screen_num: usize,
    pub parent: Window,
    pub text_eng: &'a mut TextEngine,
    pub pal: &'a Palette,
    pub scale: f32,
}

/// Simple native modal text prompt (Add/Edit Phrase, Import/Export file path).
pub fn show_text_prompt(
    host: ModalHost<'_>,
    clip: &mut ClipboardManager,
    title: &str,
    prompt: &str,
    initial: &str,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<String> {
    let ModalHost {
        conn,
        screen_num,
        parent,
        text_eng,
        pal,
        scale,
    } = host;
    let Ok((win, gc, depth, wm_delete, w, h)) =
        open_modal_window(conn, screen_num, parent, title, 480, 158, scale)
    else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let keys = PhysicalKeys::from_connection(conn);
    crate::keymap::reload(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut input = TextInput::single("", false);
    input.set_text(initial);
    let mut mouse = (-1i32, -1i32);
    let mut result: Option<String> = None;

    let compute_layout = |text_eng: &mut TextEngine, w: i32, h: i32| {
        let pad = sc(16.0, scale);
        let row_h = sc(30.0, scale);
        let field_r = UiRect::new(pad, sc(44.0, scale), w - pad * 2, row_h);
        let ok_w = btn_width(text_eng, i18n::tr("OK"), 88.0, scale);
        let cancel_w = btn_width(text_eng, i18n::tr("Cancel"), 88.0, scale);
        let btn_h = sc(30.0, scale);
        let btn_y = h - pad - btn_h;
        let cancel_r = UiRect::new(w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let ok_r = UiRect::new(cancel_r.x - sc(8.0, scale) - ok_w, btn_y, ok_w, btn_h);
        (field_r, ok_r, cancel_r)
    };

    let render = |surf: &mut ShmSurface,
                  text_eng: &mut TextEngine,
                  input: &mut TextInput,
                  mouse: (i32, i32)| {
        let (field_r, ok_r, cancel_r) = compute_layout(text_eng, w as i32, h as i32);
        surf.clear(pal.window);
        let (asc, _, _) = text_eng.line_metrics(UI_LPX, scale, FontRole::UiBold);
        let shown_p =
            text_eng.elide_right(prompt, w as i32 - sc(32.0, scale), UI_LPX, scale, FontRole::UiBold);
        draw_text(
            surf,
            text_eng,
            &shown_p,
            sc(16.0, scale),
            sc(16.0, scale) + asc,
            UI_LPX,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        input.draw(
            surf,
            text_eng,
            pal,
            field_r,
            (true, field_r.contains(mouse.0, mouse.1)),
            scale,
        );
        draw_button(
            surf,
            text_eng,
            pal,
            ok_r,
            i18n::tr("OK"),
            BtnStyle::Primary,
            ok_r.contains(mouse.0, mouse.1),
            false,
            true,
            scale,
        );
        draw_button(
            surf,
            text_eng,
            pal,
            cancel_r,
            i18n::tr("Cancel"),
            BtnStyle::Normal,
            cancel_r.contains(mouse.0, mouse.1),
            false,
            true,
            scale,
        );
        let _ = surf.present(conn, win, gc, depth);
    };

    render(&mut surf, text_eng, &mut input, mouse);
    let _ = conn.map_window(win);
    let _ = surf.present(conn, win, gc, depth);

    while let Ok(ev) = conn.wait_for_event() {
        match ev {
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::Expose(e) if e.window == win && e.count == 0 => {
                render(&mut surf, text_eng, &mut input, mouse);
            }
            Event::SelectionRequest(req) => { let _ = clip.handle_selection_request(conn, &req); }
            Event::SelectionClear(sc_ev) => clip.handle_selection_clear(&sc_ev),
            Event::ClientMessage(cm)
                if cm.window == win && cm.data.as_data32()[0] == wm_delete =>
            {
                break;
            }
            Event::MotionNotify(m) if m.event == win => {
                mouse = (m.event_x as i32, m.event_y as i32);
                let (field_r, ok_r, cancel_r) = compute_layout(text_eng, w as i32, h as i32);
                let kind = if field_r.contains(mouse.0, mouse.1) {
                    CursorKind::Text
                } else if ok_r.contains(mouse.0, mouse.1) || cancel_r.contains(mouse.0, mouse.1) {
                    CursorKind::Pointer
                } else {
                    CursorKind::Arrow
                };
                cursors.set(conn, win, kind);
                render(&mut surf, text_eng, &mut input, mouse);
            }
            Event::ButtonPress(bp) if bp.event == win && bp.detail == 1 => {
                let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                let (field_r, ok_r, cancel_r) = compute_layout(text_eng, w as i32, h as i32);
                if ok_r.contains(mx, my) {
                    result = Some(input.text.clone());
                    break;
                } else if cancel_r.contains(mx, my) {
                    break;
                } else if field_r.contains(mx, my) {
                    input.handle_click(field_r, mx, my, text_eng, scale);
                    render(&mut surf, text_eng, &mut input, mouse);
                }
            }
            Event::KeyPress(kp) if kp.event == win => {
                let base = keys.group0_keysym(kp.detail);
                if base == XK_ESCAPE {
                    break;
                }
                if base == XK_RETURN || base == 0xff8d {
                    result = Some(input.text.clone());
                    break;
                }
                let (used, _) = input.handle_key(&kp, &keys, conn, win, clip);
                if used {
                    render(&mut surf, text_eng, &mut input, mouse);
                }
            }
            _ => {}
        }
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
    result
}

/// Clean modal alert/info dialog with single OK button.
pub fn show_info_dialog(
    host: ModalHost<'_>,
    title: &str,
    message: &str,
    danger: bool,
    on_parent_expose: &mut dyn FnMut(),
) {
    let ModalHost {
        conn,
        screen_num,
        parent,
        text_eng,
        pal,
        scale,
    } = host;
    let raw_lines: Vec<String> = message.lines().map(ToString::to_string).collect();
    let max_text_w = sc(540.0 - 60.0, scale).max(80);
    let lines = wrap_info_lines(text_eng, &raw_lines, max_text_w, UI_LPX, scale);
    let vis_lines = lines.len().clamp(1, 18) as i32;
    let log_h = (108 + vis_lines * 20).clamp(164, 496);
    let Ok((win, gc, depth, wm_delete, w, h)) =
        open_modal_window(conn, screen_num, parent, title, 540, log_h, scale)
    else {
        return;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let keys = PhysicalKeys::from_connection(conn);
    crate::keymap::reload(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut mouse = (-1i32, -1i32);

    let ok_w = btn_width(text_eng, i18n::tr("OK"), 88.0, scale);
    let ok_r = UiRect::new(
        w as i32 - sc(16.0, scale) - ok_w,
        h as i32 - sc(14.0, scale) - sc(30.0, scale),
        ok_w,
        sc(30.0, scale),
    );

    let render = |surf: &mut ShmSurface, text_eng: &mut TextEngine, mouse: (i32, i32)| {
        surf.clear(pal.window);
        let (asc, _, lh) = text_eng.line_metrics(UI_LPX, scale, FontRole::UiRegular);
        let pad = sc(16.0, scale);
        let b1 = sc(1.0, scale).max(1);
        let card_r = UiRect::new(
            pad,
            pad,
            w as i32 - pad * 2,
            (ok_r.y - pad - sc(12.0, scale)).max(sc(56.0, scale)),
        );
        if danger {
            draw_rounded_box(
                surf,
                card_r,
                pal.pill_err_bg,
                mix_rgb(pal.tok.border, pal.tok.danger, 0.55),
                b1,
                pal.tok.r_card,
                scale,
            );
        } else {
            draw_panel_card(surf, card_r, scale, pal);
        }

        let in_pad = sc(14.0, scale);
        let max_w = (card_r.w - in_pad * 2).max(40);
        let mut y = card_r.y + in_pad;
        let fg = if danger { pal.conflict } else { pal.text };
        for (i, line) in lines.iter().take(18).enumerate() {
            let role = if i == 0 && danger {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let shown = text_eng.elide_right(line, max_w, UI_LPX, scale, role);
            let col = if i == 0 { fg } else { pal.text };
            draw_text(
                surf,
                text_eng,
                &shown,
                card_r.x + in_pad,
                y + asc,
                UI_LPX,
                scale,
                role,
                col,
            );
            y += lh + sc(3.0, scale);
        }
        draw_button(
            surf,
            text_eng,
            pal,
            ok_r,
            i18n::tr("OK"),
            BtnStyle::Primary,
            ok_r.contains(mouse.0, mouse.1),
            false,
            true,
            scale,
        );
        let _ = surf.present(conn, win, gc, depth);
    };

    render(&mut surf, text_eng, mouse);
    let _ = conn.map_window(win);
    let _ = surf.present(conn, win, gc, depth);

    while let Ok(ev) = conn.wait_for_event() {
        match ev {
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::Expose(e) if e.window == win && e.count == 0 => {
                render(&mut surf, text_eng, mouse);
            }
            Event::ClientMessage(cm)
                if cm.window == win && cm.data.as_data32()[0] == wm_delete =>
            {
                break;
            }
            Event::MotionNotify(m) if m.event == win => {
                mouse = (m.event_x as i32, m.event_y as i32);
                cursors.set(
                    conn,
                    win,
                    if ok_r.contains(mouse.0, mouse.1) {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                render(&mut surf, text_eng, mouse);
            }
            Event::ButtonPress(bp) if bp.event == win && bp.detail == 1 => {
                if ok_r.contains(bp.event_x as i32, bp.event_y as i32) {
                    break;
                }
            }
            Event::KeyPress(kp) if kp.event == win => {
                let base = keys.group0_keysym(kp.detail);
                if base == XK_ESCAPE || base == XK_RETURN || base == 0xff8d {
                    break;
                }
            }
            _ => {}
        }
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
}

/// Add or edit one ordered macro step (1:1 with `editor.py::StepDialog`).
pub fn show_step_dialog(
    host: ModalHost<'_>,
    icons: &mut IconLoader,
    clip: &mut ClipboardManager,
    initial: Option<&MacroStep>,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<MacroStep> {
    let ModalHost {
        conn,
        screen_num,
        parent,
        text_eng,
        pal,
        scale,
    } = host;
    let title = i18n::tr(if initial.is_some() {
        "Edit Macro Step"
    } else {
        "Add Macro Step"
    });
    let Ok((win, gc, depth, wm_delete, w, h)) =
        open_modal_window(conn, screen_num, parent, title, STEP_DIALOG_W, 328, scale)
    else {
        return None;
    };
    let root = conn.setup().roots[screen_num].root;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let keys = PhysicalKeys::from_connection(conn);
    crate::keymap::reload(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut wheel = WheelCoalescer::new();

    let mut step_type = initial.map(MacroStep::kind_str).unwrap_or("paste").to_string();
    let mut paste_edit = TextInput::multi(
        i18n::tr("Text to paste (supports {date}, {time}, {clipboard}...)"),
        false,
    );
    let mut key_edit = TextInput::single(i18n::tr("e.g. Ctrl+Shift+V, Alt+Tab, Return"), true);
    let mut delay_ms: i64 = 150;
    let mut fol_class = TextInput::single(i18n::tr("Target WM_CLASS (optional, e.g. code)"), false);
    let mut fol_title = TextInput::single(i18n::tr("Target title substring/glob (optional)"), false);
    let mut fol_cmd = TextInput::single(i18n::tr("Fallback launch command if not open (optional)"), false);
    let mut run_cmd = TextInput::single(i18n::tr("Command executable and args (parsed without shell)"), false);
    let mut run_timeout_tenths: i64 = 50; // 5.0 s
    let mut run_clip = false;
    let mut error_msg = String::new();
    let mut focus = 0usize; // 0 = first field on page, 1 = second, 2 = third
    let mut mouse = (-1i32, -1i32);

    if let Some(st) = initial {
        match st {
            MacroStep::Paste { text } => paste_edit.set_text(text),
            MacroStep::Key { combo } => key_edit.set_text(combo),
            MacroStep::Delay { ms } => delay_ms = *ms as i64,
            MacroStep::FocusOrLaunch {
                wm_class,
                title,
                command,
            } => {
                fol_class.set_text(wm_class);
                fol_title.set_text(title);
                fol_cmd.set_text(command);
            }
            MacroStep::Run {
                command,
                to_clipboard,
                timeout_s,
            } => {
                run_cmd.set_text(command);
                run_clip = *to_clipboard;
                run_timeout_tenths = (*timeout_s * 10.0).round() as i64;
            }
        }
    }

    struct StepLayout {
        type_combo: UiRect,
        page_card: UiRect,
        paste_box: UiRect,
        chips: Vec<(String, UiRect)>,
        key_box: UiRect,
        delay_minus: UiRect,
        delay_val: UiRect,
        delay_plus: UiRect,
        fol_class_r: UiRect,
        fol_title_r: UiRect,
        fol_cmd_r: UiRect,
        run_cmd_r: UiRect,
        run_to_minus: UiRect,
        run_to_val: UiRect,
        run_to_plus: UiRect,
        run_clip_r: UiRect,
        ok_r: UiRect,
        cancel_r: UiRect,
        err_y: i32,
    }

    let build_layout = |text_eng: &mut TextEngine| -> StepLayout {
        let pad = sc(14.0, scale);
        let lbl_w = (text_eng.measure_width(i18n::tr("Step Type:"), UI_LPX, scale, FontRole::UiRegular)
            + sc(14.0, scale))
        .max(sc(92.0, scale));
        let row_h = sc(30.0, scale);
        let fx = pad + lbl_w;
        let fw = w as i32 - fx - pad;
        let type_combo = UiRect::new(fx, pad, fw, row_h);

        let card_y = pad + row_h + sc(12.0, scale);
        let ok_w = btn_width(text_eng, i18n::tr("OK"), 88.0, scale);
        let cancel_w = btn_width(text_eng, i18n::tr("Cancel"), 88.0, scale);
        let btn_h = sc(30.0, scale);
        let btn_y = h as i32 - pad - btn_h;
        let err_y = btn_y - sc(22.0, scale);
        let card_h = (err_y - card_y - sc(8.0, scale)).max(sc(160.0, scale));
        let page_card = UiRect::new(pad, card_y, w as i32 - pad * 2, card_h);

        let inner_pad = sc(12.0, scale);
        let page_y = card_y + inner_pad;
        let inner_x = page_card.x + inner_pad;
        let inner_w = (page_card.w - inner_pad * 2).max(120);
        let inner_lbl_w = [
            i18n::tr("Key Combo:"),
            i18n::tr("Delay:"),
            "WM_CLASS:",
            i18n::tr("Title:"),
            i18n::tr("Command:"),
            i18n::tr("Timeout:"),
        ]
        .iter()
        .map(|s| text_eng.measure_width(s, UI_LPX, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0)
            + sc(14.0, scale);
        let ifx = inner_x + inner_lbl_w.max(sc(86.0, scale));
        let ifw = (page_card.x + page_card.w - inner_pad - ifx).max(120);

        let paste_box = UiRect::new(inner_x, page_y, inner_w, sc(124.0, scale));
        let chip_y = paste_box.y + paste_box.h + sc(10.0, scale);
        let chips = widgets::chip_row(text_eng, TEMPLATE_VARS, inner_x, chip_y, scale);

        let key_box = UiRect::new(ifx, page_y, ifw, row_h);

        let spin_btn = sc(32.0, scale);
        let spin_w = sc(120.0, scale);
        let delay_minus = UiRect::new(ifx, page_y, spin_btn, row_h);
        let delay_val = UiRect::new(ifx + spin_btn + sc(6.0, scale), page_y, spin_w, row_h);
        let delay_plus = UiRect::new(
            delay_val.x + delay_val.w + sc(6.0, scale),
            page_y,
            spin_btn,
            row_h,
        );

        let gap = sc(10.0, scale);
        let fol_class_r = UiRect::new(ifx, page_y, ifw, row_h);
        let fol_title_r = UiRect::new(ifx, page_y + row_h + gap, ifw, row_h);
        let fol_cmd_r = UiRect::new(ifx, page_y + (row_h + gap) * 2, ifw, row_h);

        let run_cmd_r = UiRect::new(ifx, page_y, ifw, row_h);
        let to_y = page_y + row_h + gap;
        let run_to_minus = UiRect::new(ifx, to_y, spin_btn, row_h);
        let run_to_val = UiRect::new(ifx + spin_btn + sc(6.0, scale), to_y, spin_w, row_h);
        let run_to_plus = UiRect::new(
            run_to_val.x + run_to_val.w + sc(6.0, scale),
            to_y,
            spin_btn,
            row_h,
        );
        let cb_sz = sc(16.0, scale);
        let clip_w = (cb_sz
            + sc(12.0, scale)
            + text_eng.measure_width(
                i18n::tr("Copy stdout to clipboard"),
                UI_LPX,
                scale,
                FontRole::UiRegular,
            ))
        .max(sc(220.0, scale))
        .min((page_card.x + page_card.w - inner_pad - ifx).max(sc(140.0, scale)));
        let run_clip_r = UiRect::new(ifx, to_y + row_h + gap, clip_w, sc(24.0, scale));

        let cancel_r = UiRect::new(w as i32 - pad - cancel_w, btn_y, cancel_w, btn_h);
        let ok_r = UiRect::new(cancel_r.x - sc(8.0, scale) - ok_w, btn_y, ok_w, btn_h);

        StepLayout {
            type_combo,
            page_card,
            paste_box,
            chips,
            key_box,
            delay_minus,
            delay_val,
            delay_plus,
            fol_class_r,
            fol_title_r,
            fol_cmd_r,
            run_cmd_r,
            run_to_minus,
            run_to_val,
            run_to_plus,
            run_clip_r,
            ok_r,
            cancel_r,
            err_y,
        }
    };

    let paint = |surf: &mut ShmSurface,
                 text_eng: &mut TextEngine,
                 step_type: &str,
                 paste_edit: &mut TextInput,
                 key_edit: &mut TextInput,
                 delay_ms: i64,
                 fol_class: &mut TextInput,
                 fol_title: &mut TextInput,
                 fol_cmd: &mut TextInput,
                 run_cmd: &mut TextInput,
                 run_timeout_tenths: i64,
                 run_clip: bool,
                 error_msg: &str,
                 focus: usize,
                 mouse: (i32, i32)| {
        let lay = build_layout(text_eng);
        surf.clear(pal.window);
        let pad = sc(14.0, scale);
        let inner_x = lay.page_card.x + sc(12.0, scale);
        let b1 = sc(1.0, scale).max(1);
        let (asc, _, lh) = text_eng.line_metrics(UI_LPX, scale, FontRole::UiRegular);
        let row_label =
            |surf: &mut ShmSurface, text_eng: &mut TextEngine, lx: i32, y: i32, rh: i32, lbl: &str| {
                draw_text(
                    surf,
                    text_eng,
                    lbl,
                    lx,
                    y + (rh - lh) / 2 + asc,
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            };

        row_label(
            surf,
            text_eng,
            pad,
            lay.type_combo.y,
            lay.type_combo.h,
            i18n::tr("Step Type:"),
        );
        draw_combo(
            surf,
            text_eng,
            pal,
            lay.type_combo,
            step_type_label(step_type),
            lay.type_combo.contains(mouse.0, mouse.1),
            false,
            true,
            scale,
        );

        // Elevated Code C card for the active step configuration page
        draw_panel_card(surf, lay.page_card, scale, pal);

        match step_type {
            "paste" => {
                paste_edit.draw(
                    surf,
                    text_eng,
                    pal,
                    lay.paste_box,
                    (true, lay.paste_box.contains(mouse.0, mouse.1)),
                    scale,
                );
                let chip_y = lay.paste_box.y + lay.paste_box.h + sc(10.0, scale);
                row_label(surf, text_eng, inner_x, chip_y, sc(26.0, scale), i18n::tr("Insert:"));
                for (v, cr) in &lay.chips {
                    let lbl = format!("{{{v}}}");
                    draw_button(
                        surf,
                        text_eng,
                        pal,
                        *cr,
                        &lbl,
                        BtnStyle::Chip,
                        cr.contains(mouse.0, mouse.1),
                        false,
                        true,
                        scale,
                    );
                }
            }
            "key" => {
                row_label(
                    surf,
                    text_eng,
                    inner_x,
                    lay.key_box.y,
                    lay.key_box.h,
                    i18n::tr("Key Combo:"),
                );
                key_edit.draw(
                    surf,
                    text_eng,
                    pal,
                    lay.key_box,
                    (true, lay.key_box.contains(mouse.0, mouse.1)),
                    scale,
                );
            }
            "delay" => {
                row_label(
                    surf,
                    text_eng,
                    inner_x,
                    lay.delay_val.y,
                    lay.delay_val.h,
                    i18n::tr("Delay:"),
                );
                draw_button(
                    surf,
                    text_eng,
                    pal,
                    lay.delay_minus,
                    "-",
                    BtnStyle::Normal,
                    lay.delay_minus.contains(mouse.0, mouse.1),
                    false,
                    true,
                    scale,
                );
                draw_rounded_box(
                    surf,
                    lay.delay_val,
                    pal.field,
                    pal.field_border,
                    b1,
                    pal.tok.r_input,
                    scale,
                );
                let txt = format!("{delay_ms} {}", i18n::tr("ms"));
                let tw = text_eng.measure_width(&txt, UI_LPX, scale, FontRole::Mono);
                draw_text(
                    surf,
                    text_eng,
                    &txt,
                    lay.delay_val.x + (lay.delay_val.w - tw) / 2,
                    lay.delay_val.y + (lay.delay_val.h - lh) / 2 + asc,
                    UI_LPX,
                    scale,
                    FontRole::Mono,
                    pal.field_text,
                );
                draw_button(
                    surf,
                    text_eng,
                    pal,
                    lay.delay_plus,
                    "+",
                    BtnStyle::Normal,
                    lay.delay_plus.contains(mouse.0, mouse.1),
                    false,
                    true,
                    scale,
                );
            }
            "focus_or_launch" => {
                row_label(surf, text_eng, inner_x, lay.fol_class_r.y, lay.fol_class_r.h, "WM_CLASS:");
                fol_class.draw(surf, text_eng, pal, lay.fol_class_r, (focus == 0, lay.fol_class_r.contains(mouse.0, mouse.1)), scale);
                row_label(surf, text_eng, inner_x, lay.fol_title_r.y, lay.fol_title_r.h, i18n::tr("Title:"));
                fol_title.draw(surf, text_eng, pal, lay.fol_title_r, (focus == 1, lay.fol_title_r.contains(mouse.0, mouse.1)), scale);
                row_label(surf, text_eng, inner_x, lay.fol_cmd_r.y, lay.fol_cmd_r.h, i18n::tr("Command:"));
                fol_cmd.draw(surf, text_eng, pal, lay.fol_cmd_r, (focus == 2, lay.fol_cmd_r.contains(mouse.0, mouse.1)), scale);
            }
            _ => {
                row_label(surf, text_eng, inner_x, lay.run_cmd_r.y, lay.run_cmd_r.h, i18n::tr("Command:"));
                run_cmd.draw(surf, text_eng, pal, lay.run_cmd_r, (true, lay.run_cmd_r.contains(mouse.0, mouse.1)), scale);
                row_label(surf, text_eng, inner_x, lay.run_to_val.y, lay.run_to_val.h, i18n::tr("Timeout:"));
                draw_button(
                    surf,
                    text_eng,
                    pal,
                    lay.run_to_minus,
                    "-",
                    BtnStyle::Normal,
                    lay.run_to_minus.contains(mouse.0, mouse.1),
                    false,
                    true,
                    scale,
                );
                draw_rounded_box(
                    surf,
                    lay.run_to_val,
                    pal.field,
                    pal.field_border,
                    b1,
                    pal.tok.r_input,
                    scale,
                );
                let txt = format!("{:.1} {}", run_timeout_tenths as f64 / 10.0, i18n::tr("s"));
                let tw = text_eng.measure_width(&txt, UI_LPX, scale, FontRole::Mono);
                draw_text(
                    surf,
                    text_eng,
                    &txt,
                    lay.run_to_val.x + (lay.run_to_val.w - tw) / 2,
                    lay.run_to_val.y + (lay.run_to_val.h - lh) / 2 + asc,
                    UI_LPX,
                    scale,
                    FontRole::Mono,
                    pal.field_text,
                );
                draw_button(
                    surf,
                    text_eng,
                    pal,
                    lay.run_to_plus,
                    "+",
                    BtnStyle::Normal,
                    lay.run_to_plus.contains(mouse.0, mouse.1),
                    false,
                    true,
                    scale,
                );
                let cb_sz = sc(16.0, scale);
                draw_checkbox(
                    surf,
                    pal,
                    lay.run_clip_r.x,
                    lay.run_clip_r.y + (lay.run_clip_r.h - cb_sz) / 2,
                    cb_sz,
                    run_clip,
                    lay.run_clip_r.contains(mouse.0, mouse.1),
                    true,
                    scale,
                );
                let clip_tx = lay.run_clip_r.x + cb_sz + sc(8.0, scale);
                let clip_avail = (lay.page_card.x + lay.page_card.w - sc(12.0, scale) - clip_tx).max(20);
                let clip_lbl = text_eng.elide_right(
                    i18n::tr("Copy stdout to clipboard"),
                    clip_avail,
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                );
                draw_text(
                    surf,
                    text_eng,
                    &clip_lbl,
                    clip_tx,
                    lay.run_clip_r.y + (lay.run_clip_r.h - lh) / 2 + asc,
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        }

        if !error_msg.is_empty() {
            let err_s = text_eng.elide_right(
                error_msg,
                w as i32 - pad * 2,
                UI_LPX,
                scale,
                FontRole::UiBold,
            );
            draw_text(
                surf,
                text_eng,
                &err_s,
                pad,
                lay.err_y + asc,
                UI_LPX,
                scale,
                FontRole::UiBold,
                pal.conflict,
            );
        }

        draw_button(
            surf,
            text_eng,
            pal,
            lay.ok_r,
            i18n::tr("OK"),
            BtnStyle::Primary,
            lay.ok_r.contains(mouse.0, mouse.1),
            false,
            true,
            scale,
        );
        draw_button(
            surf,
            text_eng,
            pal,
            lay.cancel_r,
            i18n::tr("Cancel"),
            BtnStyle::Normal,
            lay.cancel_r.contains(mouse.0, mouse.1),
            false,
            true,
            scale,
        );
        let _ = surf.present(conn, win, gc, depth);
    };

    paint(
        &mut surf,
        text_eng,
        &step_type,
        &mut paste_edit,
        &mut key_edit,
        delay_ms,
        &mut fol_class,
        &mut fol_title,
        &mut fol_cmd,
        &mut run_cmd,
        run_timeout_tenths,
        run_clip,
        &error_msg,
        focus,
        mouse,
    );
    let _ = conn.map_window(win);
    let _ = surf.present(conn, win, gc, depth);

    let mut result: Option<MacroStep> = None;

    let mut pending_ev: Option<Event> = None;
    let mut coalesce = crate::ui::PaintCoalescer::default();
    while let Some(ev) = crate::ui::next_event(conn, &mut pending_ev) {
        let mut dirty = false;
        match ev {
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::Expose(e) if e.window == win && e.count == 0 => dirty = true,
            Event::SelectionRequest(req) => { let _ = clip.handle_selection_request(conn, &req); }
            Event::SelectionClear(sc_ev) => clip.handle_selection_clear(&sc_ev),
            Event::ClientMessage(cm)
                if cm.window == win && cm.data.as_data32()[0] == wm_delete =>
            {
                break;
            }
            Event::MotionNotify(m) if m.event == win => {
                mouse = (m.event_x as i32, m.event_y as i32);
                let lay = build_layout(text_eng);
                let on_text = match step_type.as_str() {
                    "paste" => lay.paste_box.contains(mouse.0, mouse.1),
                    "key" => lay.key_box.contains(mouse.0, mouse.1),
                    "focus_or_launch" => {
                        lay.fol_class_r.contains(mouse.0, mouse.1)
                            || lay.fol_title_r.contains(mouse.0, mouse.1)
                            || lay.fol_cmd_r.contains(mouse.0, mouse.1)
                    }
                    "run" => lay.run_cmd_r.contains(mouse.0, mouse.1),
                    _ => false,
                };
                let kind = if on_text {
                    CursorKind::Text
                } else if lay.type_combo.contains(mouse.0, mouse.1)
                    || lay.ok_r.contains(mouse.0, mouse.1)
                    || lay.cancel_r.contains(mouse.0, mouse.1)
                {
                    CursorKind::Pointer
                } else {
                    CursorKind::Arrow
                };
                cursors.set(conn, win, kind);
                dirty = true;
            }
            Event::ButtonPress(bp) if bp.event == win => {
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    if wheel.accept(dir, bp.time) {
                        let delta = if dir < 0 { 1 } else { -1 };
                        if step_type == "delay" {
                            delay_ms = (delay_ms + delta * 10)
                                .clamp(model::DELAY_MIN_MS as i64, model::DELAY_MAX_MS as i64);
                            dirty = true;
                        } else if step_type == "run" {
                            run_timeout_tenths = (run_timeout_tenths + delta * 5).clamp(5, 300);
                            dirty = true;
                        }
                    }
                } else if bp.detail == 1 {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    let lay = build_layout(text_eng);
                    if lay.cancel_r.contains(mx, my) {
                        break;
                    } else if lay.ok_r.contains(mx, my) {
                        let raw = match step_type.as_str() {
                            "paste" => json!({"type": "paste", "text": paste_edit.text}),
                            "key" => json!({"type": "key", "combo": key_edit.text}),
                            "delay" => json!({"type": "delay", "ms": delay_ms}),
                            "focus_or_launch" => json!({
                                "type": "focus_or_launch",
                                "wm_class": fol_class.text,
                                "title": fol_title.text,
                                "command": fol_cmd.text,
                            }),
                            _ => json!({
                                "type": "run",
                                "command": run_cmd.text,
                                "to_clipboard": run_clip,
                                "timeout_s": run_timeout_tenths as f64 / 10.0,
                            }),
                        };
                        match model::normalize_step_value(&raw) {
                            Ok(st) => {
                                result = Some(st);
                                break;
                            }
                            Err(e) => {
                                error_msg = e.0;
                                dirty = true;
                            }
                        }
                    } else if lay.type_combo.contains(mx, my) {
                        let (ax, ay) = screen_anchor_for_rect(conn, root, win, lay.type_combo);
                        let items = vec![
                            MenuItem::action("paste", step_type_label("paste")).with_mark(
                                if step_type == "paste" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("key", step_type_label("key")).with_mark(
                                if step_type == "key" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("delay", step_type_label("delay")).with_mark(
                                if step_type == "delay" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("focus_or_launch", step_type_label("focus_or_launch"))
                                .with_mark(if step_type == "focus_or_launch" {
                                    MenuMark::Radio
                                } else {
                                    MenuMark::None
                                }),
                            MenuItem::action("run", step_type_label("run")).with_mark(
                                if step_type == "run" { MenuMark::Radio } else { MenuMark::None },
                            ),
                        ];
                        let mut re_expose = || {
                            on_parent_expose();
                            let _ = surf.present(conn, win, gc, depth);
                        };
                        if let Some(id) = show_context_menu_with_expose(
                            conn,
                            screen_num,
                            text_eng,
                            icons,
                            &items,
                            ax,
                            ay,
                            scale,
                            None,
                            Some(pal.light),
                            Some(&mut re_expose),
                        ) {
                            step_type = id;
                            error_msg.clear();
                            focus = 0;
                        }
                        dirty = true;
                    } else {
                        match step_type.as_str() {
                            "paste" => {
                                if lay.paste_box.contains(mx, my) {
                                    paste_edit.handle_click(lay.paste_box, mx, my, text_eng, scale);
                                    dirty = true;
                                }
                                for (v, cr) in &lay.chips {
                                    if cr.contains(mx, my) {
                                        paste_edit.insert_str(&format!("{{{v}}}"));
                                        dirty = true;
                                    }
                                }
                            }
                            "key" => {
                                if lay.key_box.contains(mx, my) {
                                    key_edit.handle_click(lay.key_box, mx, my, text_eng, scale);
                                    dirty = true;
                                }
                            }
                            "delay" => {
                                if lay.delay_minus.contains(mx, my) {
                                    delay_ms = (delay_ms - 10)
                                        .clamp(model::DELAY_MIN_MS as i64, model::DELAY_MAX_MS as i64);
                                    dirty = true;
                                } else if lay.delay_plus.contains(mx, my) {
                                    delay_ms = (delay_ms + 10)
                                        .clamp(model::DELAY_MIN_MS as i64, model::DELAY_MAX_MS as i64);
                                    dirty = true;
                                }
                            }
                            "focus_or_launch" => {
                                if lay.fol_class_r.contains(mx, my) {
                                    focus = 0;
                                    fol_class.handle_click(lay.fol_class_r, mx, my, text_eng, scale);
                                    dirty = true;
                                } else if lay.fol_title_r.contains(mx, my) {
                                    focus = 1;
                                    fol_title.handle_click(lay.fol_title_r, mx, my, text_eng, scale);
                                    dirty = true;
                                } else if lay.fol_cmd_r.contains(mx, my) {
                                    focus = 2;
                                    fol_cmd.handle_click(lay.fol_cmd_r, mx, my, text_eng, scale);
                                    dirty = true;
                                }
                            }
                            _ => {
                                if lay.run_cmd_r.contains(mx, my) {
                                    run_cmd.handle_click(lay.run_cmd_r, mx, my, text_eng, scale);
                                    dirty = true;
                                } else if lay.run_to_minus.contains(mx, my) {
                                    run_timeout_tenths = (run_timeout_tenths - 5).clamp(5, 300);
                                    dirty = true;
                                } else if lay.run_to_plus.contains(mx, my) {
                                    run_timeout_tenths = (run_timeout_tenths + 5).clamp(5, 300);
                                    dirty = true;
                                } else if lay.run_clip_r.contains(mx, my) {
                                    run_clip = !run_clip;
                                    dirty = true;
                                }
                            }
                        }
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == win => {
                let base = keys.group0_keysym(kp.detail);
                if base == XK_ESCAPE {
                    break;
                }
                if base == XK_TAB && step_type == "focus_or_launch" {
                    focus = (focus + 1) % 3;
                    dirty = true;
                } else if (base == XK_UP || base == XK_DOWN) && step_type == "delay" {
                    let d = if base == XK_UP { 10 } else { -10 };
                    delay_ms = (delay_ms + d)
                        .clamp(model::DELAY_MIN_MS as i64, model::DELAY_MAX_MS as i64);
                    dirty = true;
                } else {
                    let target: Option<&mut TextInput> = match step_type.as_str() {
                        "paste" => Some(&mut paste_edit),
                        "key" => Some(&mut key_edit),
                        "focus_or_launch" => Some(match focus {
                            0 => &mut fol_class,
                            1 => &mut fol_title,
                            _ => &mut fol_cmd,
                        }),
                        "run" => Some(&mut run_cmd),
                        _ => None,
                    };
                    if let Some(inp) = target {
                        let (used, _) = inp.handle_key(&kp, &keys, conn, win, clip);
                        if used {
                            error_msg.clear();
                            dirty = true;
                        }
                    }
                }
            }
            _ => {}
        }
        if coalesce.settle(conn, dirty, &mut pending_ev) {
            paint(
                &mut surf,
                text_eng,
                &step_type,
                &mut paste_edit,
                &mut key_edit,
                delay_ms,
                &mut fol_class,
                &mut fol_title,
                &mut fol_cmd,
                &mut run_cmd,
                run_timeout_tenths,
                run_clip,
                &error_msg,
                focus,
                mouse,
            );
        }
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
    result
}

/// Complete state of `MacroDialog` (separated so it can also be rendered offline / for shots).
pub struct MacroDialogState {
    pub rule_id: String,
    pub name_edit: TextInput,
    pub enabled: bool,
    pub hotkey_edit: TextInput,
    pub steps: Vec<MacroStep>,
    pub selected_step: Option<usize>,
    pub steps_scroll: usize,
    pub steps_sb: Option<VScrollbar>,
    pub steps_sb_drag: Option<i32>,
    pub scope_mode: String,
    pub scope_class: TextInput,
    pub scope_title: TextInput,
    pub conflict_text: String,
    pub conflict_is_err: bool,
    pub error_msg: String,
    pub focus: usize, // 0=name, 1=hotkey, 2=scope_class, 3=scope_title
    pub dirty_edits: bool,
    other_rules: Vec<Rule>,
    kb_bindings: Vec<KeybinderBinding>,
}

impl MacroDialogState {
    pub fn new(
        rule: Option<&MacroRule>,
        other_rules: &[Rule],
        kb_bindings: &[KeybinderBinding],
    ) -> Self {
        let rid = rule
            .map(|r| r.id.clone())
            .unwrap_or_else(|| model::new_id("macro"));
        let others: Vec<Rule> = other_rules
            .iter()
            .filter(|r| r.id() != rid)
            .cloned()
            .collect();
        let mut name_edit =
            TextInput::single(i18n::tr("Friendly name (e.g. Paste Formatted Stamp)"), false);
        let mut hotkey_edit =
            TextInput::single(i18n::tr("Modifier required: e.g. Ctrl+Alt+M, Super+Shift+K"), true);
        let mut scope_class =
            TextInput::single(i18n::tr("e.g. code, alacritty, *editor* (comma-separated)"), false);
        let mut scope_title =
            TextInput::single(i18n::tr("e.g. *Terminal*, Inbox* (comma-separated)"), false);
        let mut enabled = true;
        let mut steps = Vec::new();
        let mut scope_mode = "global".to_string();

        if let Some(r) = rule {
            name_edit.set_text(&r.name);
            enabled = r.enabled;
            hotkey_edit.set_text(&r.hotkey);
            steps = r.steps.clone();
            scope_mode = r.scope.mode.clone();
            scope_class.set_text(r.scope.wm_class.join(", "));
            scope_title.set_text(r.scope.title.join(", "));
        }
        let scoped = scope_mode != "global";
        scope_class.enabled = scoped;
        scope_title.enabled = scoped;

        let mut st = Self {
            rule_id: rid,
            name_edit,
            enabled,
            hotkey_edit,
            steps,
            selected_step: None,
            steps_scroll: 0,
            steps_sb: None,
            steps_sb_drag: None,
            scope_mode,
            scope_class,
            scope_title,
            conflict_text: String::new(),
            conflict_is_err: false,
            error_msg: String::new(),
            focus: 0,
            dirty_edits: false,
            other_rules: others,
            kb_bindings: kb_bindings.to_vec(),
        };
        st.update_hotkey_status();
        st
    }

    pub fn update_hotkey_status(&mut self) {
        let raw = self.hotkey_edit.text.trim().to_string();
        if raw.is_empty() {
            self.conflict_text.clear();
            self.conflict_is_err = false;
            return;
        }
        let norm = match model::normalize_hotkey(&raw, true) {
            Ok(n) => n,
            Err(e) => {
                self.conflict_is_err = true;
                self.conflict_text = if i18n::current_locale() == "en" {
                    format!("Invalid hotkey: {e}")
                } else {
                    format!("{}: {}", i18n::tr("Invalid"), i18n::tr_dyn(&e.0))
                };
                return;
            }
        };
        let probe = Rule::Macro(MacroRule {
            id: self.rule_id.clone(),
            kind: "macro".into(),
            name: if self.name_edit.text.trim().is_empty() {
                norm.clone()
            } else {
                self.name_edit.text.trim().to_string()
            },
            enabled: self.enabled,
            hotkey: norm.clone(),
            steps: vec![MacroStep::Delay { ms: 10 }],
            scope: Scope::default(),
        });
        let mut all = self.other_rules.clone();
        all.push(probe);
        let rep = conflicts::check_conflicts(&all, Some(&self.kb_bindings));
        if let Some(hits) = rep.by_rule.get(&self.rule_id) {
            self.conflict_is_err = true;
            let msgs: Vec<&str> = hits.iter().map(|h| h.message.as_str()).collect();
            self.conflict_text = if i18n::current_locale() == "en" {
                format!("Conflict ({norm}): {}", msgs.join("; "))
            } else {
                format!("{} ({norm}): {}", i18n::tr("Conflict"), msgs.join("; "))
            };
        } else {
            self.conflict_is_err = false;
            self.conflict_text = if i18n::current_locale() == "en" {
                format!("Valid hotkey: {norm} (no conflicts)")
            } else {
                format!("{norm} — {}", i18n::tr("No conflicts."))
            };
        }
    }

    pub fn build_validated(&self) -> Result<MacroRule, String> {
        let scope = model::normalize_scope_parts(
            &self.scope_mode,
            &self.scope_class.text,
            &self.scope_title.text,
        )
        .map_err(|e| e.0)?;
        let raw = json!({
            "id": self.rule_id,
            "kind": "macro",
            "name": self.name_edit.text,
            "enabled": self.enabled,
            "hotkey": self.hotkey_edit.text,
            "steps": self.steps,
            "scope": scope,
        });
        model::normalize_macro_value(&raw).map_err(|e| e.0)
    }
}

struct MacroLayout {
    name_r: UiRect,
    enabled_r: UiRect,
    hotkey_r: UiRect,
    conflict_y: i32,
    steps_group: UiRect,
    steps_list: UiRect,
    step_row_h: i32,
    step_btns: [UiRect; 5], // Add, Edit, Up, Down, Delete
    scope_group: UiRect,
    scope_combo: UiRect,
    scope_class_r: UiRect,
    scope_title_r: UiRect,
    err_y: i32,
    save_r: UiRect,
    cancel_r: UiRect,
}

fn macro_layout(w: i32, h: i32, text_eng: &mut TextEngine, scale: f32) -> MacroLayout {
    let pad = sc(14.0, scale);
    let lbl_w = [i18n::tr("Name:"), i18n::tr("Hotkey:")]
        .iter()
        .map(|s| text_eng.measure_width(s, UI_LPX, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0)
        + sc(12.0, scale);
    let lbl_w = lbl_w.max(sc(58.0, scale));
    let row_h = sc(28.0, scale);
    let gap = sc(8.0, scale);
    let fx = pad + lbl_w;
    let fw = w - fx - pad;

    let name_r = UiRect::new(fx, pad, fw, row_h);
    let tog_w = sc(32.0, scale);
    let en_w = (tog_w
        + sc(12.0, scale)
        + text_eng.measure_width(i18n::tr("Enabled"), UI_LPX, scale, FontRole::UiRegular))
    .max(sc(126.0, scale));
    let enabled_r = UiRect::new(fx, name_r.y + row_h + sc(6.0, scale), en_w, sc(22.0, scale));
    let hotkey_r = UiRect::new(fx, enabled_r.y + enabled_r.h + sc(6.0, scale), fw, row_h);
    let conflict_y = hotkey_r.y + row_h + sc(8.0, scale);

    let steps_y = conflict_y + sc(22.0, scale);
    let steps_h = sc(226.0, scale);
    let steps_group = UiRect::new(pad, steps_y, w - pad * 2, steps_h);
    let inner_pad = sc(10.0, scale);
    let list_y = steps_y + sc(30.0, scale);
    let btn_h = sc(28.0, scale);
    let list_h = steps_h - sc(30.0, scale) - btn_h - sc(20.0, scale);
    let steps_list = UiRect::new(pad + inner_pad, list_y, w - (pad + inner_pad) * 2, list_h);
    let step_row_h = sc(26.0, scale);
    let sbtn_y = list_y + list_h + sc(10.0, scale);
    let sbtn_labels = [
        i18n::tr("Add…"),
        i18n::tr("Edit…"),
        tr_up_label(),
        tr_down_label(),
        i18n::tr("Delete"),
    ];
    let sbtn_gap = sc(6.0, scale);
    let max_row_w = (steps_group.w - inner_pad * 2).max(120);
    let mut sbtn_ws: Vec<i32> = sbtn_labels
        .iter()
        .map(|l| btn_width(text_eng, l, 76.0, scale))
        .collect();
    let total_w: i32 = sbtn_ws.iter().sum::<i32>() + sbtn_gap * 4;
    if total_w > max_row_w {
        let avail_btns = (max_row_w - sbtn_gap * 4).max(100);
        let sum_btns: i32 = sbtn_ws.iter().sum::<i32>().max(1);
        for wref in &mut sbtn_ws {
            *wref = ((*wref as i64 * avail_btns as i64) / sum_btns as i64) as i32;
        }
    }
    let mut step_btns = [UiRect::default(); 5];
    let mut bx = pad + inner_pad;
    for (i, slot) in step_btns.iter_mut().enumerate() {
        *slot = UiRect::new(bx, sbtn_y, sbtn_ws[i], btn_h);
        bx += sbtn_ws[i] + sbtn_gap;
    }

    let scope_y = steps_group.y + steps_group.h + sc(10.0, scale);
    let scope_h = sc(138.0, scale);
    let scope_group = UiRect::new(pad, scope_y, w - pad * 2, scope_h);
    let slbl_w = [i18n::tr("Scope:"), "WM_CLASS:", i18n::tr("Window Title:")]
        .iter()
        .map(|s| text_eng.measure_width(s, UI_LPX, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0)
        + sc(12.0, scale);
    let slbl_w = slbl_w.max(sc(90.0, scale));
    let sfx = pad + inner_pad + slbl_w;
    let sfw = w - pad - inner_pad - sfx;
    let scope_combo = UiRect::new(sfx, scope_y + sc(30.0, scale), sfw, row_h);
    let scope_class_r = UiRect::new(sfx, scope_combo.y + row_h + gap, sfw, row_h);
    let scope_title_r = UiRect::new(sfx, scope_class_r.y + row_h + gap, sfw, row_h);

    let save_w = btn_width(text_eng, i18n::tr("Save"), 88.0, scale);
    let cancel_w = btn_width(text_eng, i18n::tr("Cancel"), 88.0, scale);
    let b_h = sc(30.0, scale);
    let b_y = h - pad - b_h;
    let cancel_r = UiRect::new(w - pad - cancel_w, b_y, cancel_w, b_h);
    let save_r = UiRect::new(cancel_r.x - sc(8.0, scale) - save_w, b_y, save_w, b_h);
    let err_y = scope_group.y + scope_group.h + sc(6.0, scale);

    MacroLayout {
        name_r,
        enabled_r,
        hotkey_r,
        conflict_y,
        steps_group,
        steps_list,
        step_row_h,
        step_btns,
        scope_group,
        scope_combo,
        scope_class_r,
        scope_title_r,
        err_y,
        save_r,
        cancel_r,
    }
}

/// Deterministic renderer for `MacroDialog` (used live and for 200% HiDPI proof PNGs).
pub fn render_macro_dialog_into(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: &Palette,
    st: &mut MacroDialogState,
    mouse: (i32, i32),
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let lay = macro_layout(w, h, text_eng, scale);
    let pad = sc(14.0, scale);
    let b1 = sc(1.0, scale).max(1);
    let (asc, _, lh) = text_eng.line_metrics(UI_LPX, scale, FontRole::UiRegular);

    surf.clear(pal.window);

    // Name row
    draw_text(
        surf,
        text_eng,
        i18n::tr("Name:"),
        pad,
        lay.name_r.y + (lay.name_r.h - lh) / 2 + asc,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    st.name_edit.draw(
        surf,
        text_eng,
        pal,
        lay.name_r,
        (st.focus == 0, lay.name_r.contains(mouse.0, mouse.1)),
        scale,
    );

    // Enabled Code C pill toggle switch
    let tog_w = sc(32.0, scale);
    let tog_h = sc(18.0, scale);
    draw_toggle(
        surf,
        pal,
        lay.enabled_r.x,
        lay.enabled_r.y + (lay.enabled_r.h - tog_h) / 2,
        tog_w,
        tog_h,
        st.enabled,
        lay.enabled_r.contains(mouse.0, mouse.1),
        scale,
    );
    draw_text(
        surf,
        text_eng,
        i18n::tr("Enabled"),
        lay.enabled_r.x + tog_w + sc(8.0, scale),
        lay.enabled_r.y + (lay.enabled_r.h - lh) / 2 + asc,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    // Hotkey row
    draw_text(
        surf,
        text_eng,
        i18n::tr("Hotkey:"),
        pad,
        lay.hotkey_r.y + (lay.hotkey_r.h - lh) / 2 + asc,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    st.hotkey_edit.draw(
        surf,
        text_eng,
        pal,
        lay.hotkey_r,
        (st.focus == 1, lay.hotkey_r.contains(mouse.0, mouse.1)),
        scale,
    );

    // Conflict / validation status line with circular indicator dot
    if !st.conflict_text.is_empty() {
        let col = if st.conflict_is_err { pal.conflict } else { pal.ok };
        let dot_col = if st.conflict_is_err { pal.tok.danger } else { pal.tok.success };
        let dot_sz = sc(7.0, scale).max(5);
        fill_rounded_rect(
            surf,
            pad,
            lay.conflict_y + (lh - dot_sz) / 2,
            dot_sz,
            dot_sz,
            dot_sz / 2,
            dot_col,
        );
        let msg_x = pad + dot_sz + sc(7.0, scale);
        let shown = text_eng.elide_right(
            &st.conflict_text,
            (w - msg_x - pad).max(40),
            UI_LPX,
            scale,
            FontRole::UiBold,
        );
        draw_text(
            surf,
            text_eng,
            &shown,
            msg_x,
            lay.conflict_y + asc,
            UI_LPX,
            scale,
            FontRole::UiBold,
            col,
        );
    }

    // Ordered Steps elevated card
    draw_group_box(surf, text_eng, pal, lay.steps_group, i18n::tr("Ordered Steps"), scale);
    draw_rounded_box(surf, lay.steps_list, pal.bar, pal.line, b1, pal.tok.r_input, scale);

    let list_pad = sc(4.0, scale);
    let vis = ((lay.steps_list.h - list_pad * 2) / lay.step_row_h.max(1)).max(1) as usize;
    let max_scroll = st.steps.len().saturating_sub(vis);
    st.steps_scroll = st.steps_scroll.min(max_scroll);
    let sb_w = if st.steps.len() > vis { sc(14.0, scale) } else { 0 };
    let (masc, _, mlh) = text_eng.line_metrics(UI_LPX, scale, FontRole::Mono);

    for (idx, step) in st
        .steps
        .iter()
        .enumerate()
        .skip(st.steps_scroll)
        .take(vis)
    {
        let row_i = idx - st.steps_scroll;
        let ry = lay.steps_list.y + list_pad + row_i as i32 * lay.step_row_h;
        let row_r = UiRect::new(
            lay.steps_list.x + list_pad,
            ry + sc(1.0, scale),
            (lay.steps_list.w - list_pad * 2 - sb_w).max(20),
            (lay.step_row_h - sc(2.0, scale)).max(12),
        );
        let row_rad = ModernTokens::radius_px(6, row_r.w, row_r.h, scale);
        let is_sel = st.selected_step == Some(idx);
        if is_sel {
            fill_rounded_rect(surf, row_r.x, row_r.y, row_r.w, row_r.h, row_rad, pal.selected);
            let sel_bdr = mix_rgb(pal.tok.border, pal.accent, if pal.light { 0.30 } else { 0.45 });
            stroke_rounded_rect(surf, row_r.x, row_r.y, row_r.w, row_r.h, row_rad, b1, sel_bdr);
            let bar_w = sc(3.0, scale).max(2);
            let bar_h = (row_r.h - sc(8.0, scale)).max(sc(8.0, scale));
            fill_rounded_rect(
                surf,
                row_r.x + sc(2.0, scale),
                row_r.y + (row_r.h - bar_h) / 2,
                bar_w,
                bar_h,
                bar_w / 2,
                pal.accent,
            );
        } else if row_r.contains(mouse.0, mouse.1) {
            fill_rounded_rect(
                surf,
                row_r.x,
                row_r.y,
                row_r.w,
                row_r.h,
                row_rad,
                pal.hover_list,
            );
        }
        let line = format!("{}. {}", idx + 1, display_step(step));
        let shown = text_eng.elide_right(
            &line,
            (row_r.w - sc(16.0, scale)).max(12),
            UI_LPX,
            scale,
            FontRole::Mono,
        );
        let fg = if is_sel { pal.selected_text } else { pal.text };
        draw_text(
            surf,
            text_eng,
            &shown,
            row_r.x + sc(10.0, scale),
            row_r.y + (row_r.h - mlh) / 2 + masc,
            UI_LPX,
            scale,
            FontRole::Mono,
            fg,
        );
    }
    st.steps_sb = if sb_w > 0 {
        let track = UiRect::new(
            lay.steps_list.x + lay.steps_list.w - sb_w - list_pad,
            lay.steps_list.y + list_pad,
            sb_w,
            (lay.steps_list.h - list_pad * 2).max(8),
        );
        let active = st.steps_sb_drag.is_some();
        let hov = st.steps_sb.is_some_and(|sb| sb.hit_track(mouse.0, mouse.1))
            || track.contains(mouse.0, mouse.1);
        draw_vscrollbar(
            surf,
            pal,
            track,
            st.steps.len(),
            vis,
            st.steps_scroll,
            scale,
            hov,
            active,
        )
    } else {
        None
    };

    let sbtn_labels = [
        i18n::tr("Add…"),
        i18n::tr("Edit…"),
        tr_up_label(),
        tr_down_label(),
        i18n::tr("Delete"),
    ];
    for (i, r) in lay.step_btns.iter().enumerate() {
        let enabled = i == 0 || st.selected_step.is_some();
        let style = match i {
            0 => BtnStyle::Primary,
            4 => BtnStyle::Danger,
            _ => BtnStyle::Normal,
        };
        draw_button(
            surf,
            text_eng,
            pal,
            *r,
            sbtn_labels[i],
            style,
            r.contains(mouse.0, mouse.1),
            false,
            enabled,
            scale,
        );
    }

    // Scope elevated card
    draw_group_box(surf, text_eng, pal, lay.scope_group, i18n::tr("When window matches"), scale);
    let sx = lay.scope_group.x + sc(10.0, scale);
    draw_text(
        surf,
        text_eng,
        i18n::tr("Scope:"),
        sx,
        lay.scope_combo.y + (lay.scope_combo.h - lh) / 2 + asc,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    draw_combo(
        surf,
        text_eng,
        pal,
        lay.scope_combo,
        scope_mode_label(&st.scope_mode),
        lay.scope_combo.contains(mouse.0, mouse.1),
        false,
        true,
        scale,
    );
    draw_text(
        surf,
        text_eng,
        "WM_CLASS:",
        sx,
        lay.scope_class_r.y + (lay.scope_class_r.h - lh) / 2 + asc,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    st.scope_class.draw(
        surf,
        text_eng,
        pal,
        lay.scope_class_r,
        (st.focus == 2, lay.scope_class_r.contains(mouse.0, mouse.1)),
        scale,
    );
    draw_text(
        surf,
        text_eng,
        i18n::tr("Window Title:"),
        sx,
        lay.scope_title_r.y + (lay.scope_title_r.h - lh) / 2 + asc,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    st.scope_title.draw(
        surf,
        text_eng,
        pal,
        lay.scope_title_r,
        (st.focus == 3, lay.scope_title_r.contains(mouse.0, mouse.1)),
        scale,
    );

    if !st.error_msg.is_empty() {
        let es = text_eng.elide_right(&st.error_msg, w - pad * 2, UI_LPX, scale, FontRole::UiBold);
        draw_text(
            surf,
            text_eng,
            &es,
            pad,
            lay.err_y + asc,
            UI_LPX,
            scale,
            FontRole::UiBold,
            pal.conflict,
        );
    }

    draw_button(
        surf,
        text_eng,
        pal,
        lay.save_r,
        i18n::tr("Save"),
        BtnStyle::Primary,
        lay.save_r.contains(mouse.0, mouse.1),
        false,
        true,
        scale,
    );
    draw_button(
        surf,
        text_eng,
        pal,
        lay.cancel_r,
        i18n::tr("Cancel"),
        BtnStyle::Normal,
        lay.cancel_r.contains(mouse.0, mouse.1),
        false,
        true,
        scale,
    );
}

/// Interactive `MacroDialog` modal matching `editor.py::MacroDialog` 1:1.
#[allow(clippy::too_many_arguments)]
pub fn show_macro_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text_eng: &mut TextEngine,
    icons: &mut IconLoader,
    pal: &Palette,
    scale: f32,
    clip: &mut ClipboardManager,
    rule: Option<&MacroRule>,
    other_rules: &[Rule],
    kb_bindings: &[KeybinderBinding],
    on_parent_expose: &mut dyn FnMut(),
) -> Option<MacroRule> {
    let title = i18n::tr(if rule.is_some() {
        "Edit Macro"
    } else {
        "New Macro"
    });
    let Ok((win, gc, depth, wm_delete, w, h)) =
        open_modal_window(conn, screen_num, parent, title, 640, 572, scale)
    else {
        return None;
    };
    let root = conn.setup().roots[screen_num].root;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let keys = PhysicalKeys::from_connection(conn);
    crate::keymap::reload(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut st = MacroDialogState::new(rule, other_rules, kb_bindings);
    let mut mouse = (-1i32, -1i32);
    let mut last_click: Option<(Instant, usize)> = None;
    let mut result: Option<MacroRule> = None;

    render_macro_dialog_into(&mut surf, text_eng, pal, &mut st, mouse, scale);
    let _ = conn.map_window(win);
    let _ = surf.present(conn, win, gc, depth);

    let confirm_close = |st: &MacroDialogState,
                         surf: &ShmSurface,
                         text_eng: &mut TextEngine,
                         on_parent_expose: &mut dyn FnMut()|
     -> UnsavedChoice {
        if !st.dirty_edits {
            return UnsavedChoice::DontSave;
        }
        let doc_name = if st.name_edit.text.trim().is_empty() {
            i18n::tr("Macro")
        } else {
            st.name_edit.text.trim()
        };
        let mut rep = || {
            on_parent_expose();
            let _ = surf.present(conn, win, gc, depth);
        };
        dialogs::show_unsaved_changes_dialog(
            conn,
            screen_num,
            win,
            text_eng,
            scale,
            pal.light,
            doc_name,
            &mut rep,
        )
    };

    let mut pending_ev: Option<Event> = None;
    let mut coalesce = crate::ui::PaintCoalescer::default();
    while let Some(ev) = crate::ui::next_event(conn, &mut pending_ev) {
        let mut dirty = false;
        match ev {
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::Expose(e) if e.window == win && e.count == 0 => dirty = true,
            Event::SelectionRequest(req) => { let _ = clip.handle_selection_request(conn, &req); }
            Event::SelectionClear(sc_ev) => clip.handle_selection_clear(&sc_ev),
            Event::ClientMessage(cm)
                if cm.window == win && cm.data.as_data32()[0] == wm_delete =>
            {
                match confirm_close(&st, &surf, text_eng, on_parent_expose) {
                    UnsavedChoice::Save => match st.build_validated() {
                        Ok(r) => {
                            result = Some(r);
                            break;
                        }
                        Err(e) => {
                            st.error_msg = e;
                            dirty = true;
                        }
                    },
                    UnsavedChoice::DontSave => break,
                    UnsavedChoice::Cancel => dirty = true,
                }
            }
            Event::ButtonRelease(br) if br.event == win && br.detail == 1 => {
                if st.steps_sb_drag.take().is_some() {
                    dirty = true;
                }
            }
            Event::MotionNotify(m) if m.event == win => {
                mouse = (m.event_x as i32, m.event_y as i32);
                if let (Some(grab), Some(sb)) = (st.steps_sb_drag, st.steps_sb) {
                    let ns = sb.drag_scroll(mouse.1, grab).max(0) as usize;
                    if ns != st.steps_scroll {
                        st.steps_scroll = ns;
                        dirty = true;
                    }
                } else {
                    let lay = macro_layout(w as i32, h as i32, text_eng, scale);
                    let kind = if lay.name_r.contains(mouse.0, mouse.1)
                        || lay.hotkey_r.contains(mouse.0, mouse.1)
                        || (st.scope_class.enabled && lay.scope_class_r.contains(mouse.0, mouse.1))
                        || (st.scope_title.enabled && lay.scope_title_r.contains(mouse.0, mouse.1))
                    {
                        CursorKind::Text
                    } else if lay.enabled_r.contains(mouse.0, mouse.1)
                        || lay.scope_combo.contains(mouse.0, mouse.1)
                        || lay.save_r.contains(mouse.0, mouse.1)
                        || lay.cancel_r.contains(mouse.0, mouse.1)
                        || lay.step_btns.iter().any(|r| r.contains(mouse.0, mouse.1))
                    {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    };
                    cursors.set(conn, win, kind);
                    dirty = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == win => {
                let lay = macro_layout(w as i32, h as i32, text_eng, scale);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    if dir < 0 {
                        st.steps_scroll = st.steps_scroll.saturating_add(1);
                    } else {
                        st.steps_scroll = st.steps_scroll.saturating_sub(1);
                    }
                    dirty = true;
                } else if bp.detail == 1 {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if let Some((grab, jump)) = st.steps_sb.and_then(|sb| sb.on_press(mx, my)) {
                        st.steps_sb_drag = Some(grab);
                        if let Some(ns) = jump {
                            st.steps_scroll = ns.max(0) as usize;
                        }
                        dirty = true;
                    } else if lay.cancel_r.contains(mx, my) {
                        break;
                    } else if lay.save_r.contains(mx, my) {
                        match st.build_validated() {
                            Ok(r) => {
                                result = Some(r);
                                break;
                            }
                            Err(e) => {
                                st.error_msg = e;
                                dirty = true;
                            }
                        }
                    } else if lay.name_r.contains(mx, my) {
                        st.focus = 0;
                        st.name_edit.handle_click(lay.name_r, mx, my, text_eng, scale);
                        dirty = true;
                    } else if lay.enabled_r.contains(mx, my) {
                        st.enabled = !st.enabled;
                        st.dirty_edits = true;
                        st.update_hotkey_status();
                        dirty = true;
                    } else if lay.hotkey_r.contains(mx, my) {
                        st.focus = 1;
                        st.hotkey_edit.handle_click(lay.hotkey_r, mx, my, text_eng, scale);
                        dirty = true;
                    } else if lay.scope_class_r.contains(mx, my) && st.scope_class.enabled {
                        st.focus = 2;
                        st.scope_class
                            .handle_click(lay.scope_class_r, mx, my, text_eng, scale);
                        dirty = true;
                    } else if lay.scope_title_r.contains(mx, my) && st.scope_title.enabled {
                        st.focus = 3;
                        st.scope_title
                            .handle_click(lay.scope_title_r, mx, my, text_eng, scale);
                        dirty = true;
                    } else if lay.scope_combo.contains(mx, my) {
                        let (ax, ay) = screen_anchor_for_rect(conn, root, win, lay.scope_combo);
                        let items = vec![
                            MenuItem::action("global", scope_mode_label("global")).with_mark(
                                if st.scope_mode == "global" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("include", scope_mode_label("include")).with_mark(
                                if st.scope_mode == "include" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("exclude", scope_mode_label("exclude")).with_mark(
                                if st.scope_mode == "exclude" { MenuMark::Radio } else { MenuMark::None },
                            ),
                        ];
                        let mut rep = || {
                            on_parent_expose();
                            let _ = surf.present(conn, win, gc, depth);
                        };
                        if let Some(id) = show_context_menu_with_expose(
                            conn,
                            screen_num,
                            text_eng,
                            icons,
                            &items,
                            ax,
                            ay,
                            scale,
                            None,
                            Some(pal.light),
                            Some(&mut rep),
                        ) {
                            st.scope_mode = id;
                            let en = st.scope_mode != "global";
                            st.scope_class.enabled = en;
                            st.scope_title.enabled = en;
                            st.dirty_edits = true;
                        }
                        dirty = true;
                    } else if lay.steps_list.contains(mx, my) {
                        let rel = my - lay.steps_list.y - sc(4.0, scale);
                        let row = (rel / lay.step_row_h.max(1)).max(0) as usize + st.steps_scroll;
                        if row < st.steps.len() {
                            let dbl = last_click
                                .map(|(t, r)| r == row && t.elapsed() < Duration::from_millis(400))
                                .unwrap_or(false);
                            st.selected_step = Some(row);
                            last_click = Some((Instant::now(), row));
                            if dbl {
                                let existing = st.steps[row].clone();
                                let mut rep = || {
                                    on_parent_expose();
                                    let _ = surf.present(conn, win, gc, depth);
                                };
                                if let Some(updated) = show_step_dialog(
                                    ModalHost { conn, screen_num, parent: win, text_eng, pal, scale },
                                    icons,
                                    clip,
                                    Some(&existing),
                                    &mut rep,
                                ) {
                                    st.steps[row] = updated;
                                    st.dirty_edits = true;
                                }
                            }
                            dirty = true;
                        }
                    } else if lay.step_btns[0].contains(mx, my) {
                        // Add step
                        let mut rep = || {
                            on_parent_expose();
                            let _ = surf.present(conn, win, gc, depth);
                        };
                        if let Some(new_st) = show_step_dialog(
                            ModalHost { conn, screen_num, parent: win, text_eng, pal, scale },
                            icons,
                            clip,
                            None,
                            &mut rep,
                        ) {
                            st.steps.push(new_st);
                            st.selected_step = Some(st.steps.len() - 1);
                            st.dirty_edits = true;
                        }
                        dirty = true;
                    } else if lay.step_btns[1].contains(mx, my) {
                        // Edit step
                        if let Some(row) = st.selected_step {
                            if row < st.steps.len() {
                                let existing = st.steps[row].clone();
                                let mut rep = || {
                                    on_parent_expose();
                                    let _ = surf.present(conn, win, gc, depth);
                                };
                                if let Some(updated) = show_step_dialog(
                                    ModalHost { conn, screen_num, parent: win, text_eng, pal, scale },
                                    icons,
                                    clip,
                                    Some(&existing),
                                    &mut rep,
                                ) {
                                    st.steps[row] = updated;
                                    st.dirty_edits = true;
                                }
                                dirty = true;
                            }
                        }
                    } else if lay.step_btns[2].contains(mx, my) {
                        // Up
                        if let Some(row) = st.selected_step {
                            if row > 0 && row < st.steps.len() {
                                st.steps.swap(row, row - 1);
                                st.selected_step = Some(row - 1);
                                st.dirty_edits = true;
                                dirty = true;
                            }
                        }
                    } else if lay.step_btns[3].contains(mx, my) {
                        // Down
                        if let Some(row) = st.selected_step {
                            if row + 1 < st.steps.len() {
                                st.steps.swap(row, row + 1);
                                st.selected_step = Some(row + 1);
                                st.dirty_edits = true;
                                dirty = true;
                            }
                        }
                    } else if lay.step_btns[4].contains(mx, my) {
                        // Delete
                        if let Some(row) = st.selected_step {
                            if row < st.steps.len() {
                                st.steps.remove(row);
                                st.selected_step = if st.steps.is_empty() {
                                    None
                                } else {
                                    Some(row.min(st.steps.len() - 1))
                                };
                                st.dirty_edits = true;
                                dirty = true;
                            }
                        }
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == win => {
                let base = keys.group0_keysym(kp.detail);
                if base == XK_ESCAPE {
                    match confirm_close(&st, &surf, text_eng, on_parent_expose) {
                        UnsavedChoice::Save => match st.build_validated() {
                            Ok(r) => {
                                result = Some(r);
                                break;
                            }
                            Err(e) => {
                                st.error_msg = e;
                                dirty = true;
                            }
                        },
                        UnsavedChoice::DontSave => break,
                        UnsavedChoice::Cancel => dirty = true,
                    }
                } else if base == XK_TAB {
                    let count = if st.scope_class.enabled { 4 } else { 2 };
                    st.focus = (st.focus + 1) % count;
                    dirty = true;
                } else {
                    let target = match st.focus {
                        0 => &mut st.name_edit,
                        1 => &mut st.hotkey_edit,
                        2 => &mut st.scope_class,
                        _ => &mut st.scope_title,
                    };
                    let (used, changed) = target.handle_key(&kp, &keys, conn, win, clip);
                    if changed {
                        st.dirty_edits = true;
                        st.error_msg.clear();
                        if st.focus == 1 || st.focus == 0 {
                            st.update_hotkey_status();
                        }
                    }
                    if used {
                        dirty = true;
                    }
                }
            }
            _ => {}
        }
        if coalesce.settle(conn, dirty, &mut pending_ev) {
            render_macro_dialog_into(&mut surf, text_eng, pal, &mut st, mouse, scale);
            let _ = surf.present(conn, win, gc, depth);
        }
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
    result
}

/// Complete state of `SnippetDialog` (1:1 with `editor.py::SnippetDialog`).
pub struct SnippetDialogState {
    pub rule_id: String,
    pub rotate_index: usize,
    pub name_edit: TextInput,
    pub enabled: bool,
    pub trigger_edit: TextInput,
    pub boundary: String,
    pub case_sensitive: bool,
    pub delete_trigger: bool,
    pub send_mode: String,
    pub expansion_mode: String,
    pub template_edit: TextInput,
    pub phrases: Vec<String>,
    pub selected_phrase: Option<usize>,
    pub phrases_scroll: usize,
    pub phrases_sb: Option<VScrollbar>,
    pub phrases_sb_drag: Option<i32>,
    pub scope_mode: String,
    pub scope_class: TextInput,
    pub scope_title: TextInput,
    pub conflict_text: String,
    pub conflict_is_err: bool,
    pub error_msg: String,
    pub focus: usize, // 0=name, 1=trigger, 2=template, 3=scope_class, 4=scope_title
    pub dirty_edits: bool,
    other_rules: Vec<Rule>,
    kb_bindings: Vec<KeybinderBinding>,
}

impl SnippetDialogState {
    pub fn new(
        rule: Option<&SnippetRule>,
        other_rules: &[Rule],
        kb_bindings: &[KeybinderBinding],
    ) -> Self {
        let rid = rule
            .map(|r| r.id.clone())
            .unwrap_or_else(|| model::new_id("snip"));
        let others: Vec<Rule> = other_rules
            .iter()
            .filter(|r| r.id() != rid)
            .cloned()
            .collect();
        let mut name_edit = TextInput::single(i18n::tr("Friendly name (e.g. Work Email)"), false);
        let mut trigger_edit = TextInput::single(i18n::tr("e.g. ;mail, ;sig, ;date"), true);
        let mut template_edit = TextInput::multi(
            i18n::tr("Expanded text (supports {date}, {time}, {datetime}, {iso_date}, {weekday}, {clipboard})"),
            false,
        );
        let mut scope_class =
            TextInput::single(i18n::tr("e.g. code, alacritty, *editor* (comma-separated)"), false);
        let mut scope_title =
            TextInput::single(i18n::tr("e.g. *Terminal*, Inbox* (comma-separated)"), false);

        let mut enabled = true;
        let mut boundary = "endchar".to_string();
        let mut case_sensitive = true;
        let mut delete_trigger = true;
        let mut send_mode = "paste".to_string();
        let mut expansion_mode = "text".to_string();
        let mut phrases = Vec::new();
        let mut rotate_index = 0usize;
        let mut scope_mode = "global".to_string();

        if let Some(r) = rule {
            name_edit.set_text(&r.name);
            enabled = r.enabled;
            trigger_edit.set_text(&r.trigger);
            boundary = r.boundary.clone();
            case_sensitive = r.case_sensitive;
            delete_trigger = r.delete_trigger;
            send_mode = r.send_mode.clone();
            expansion_mode = r.expansion_mode.clone();
            template_edit.set_text(&r.template);
            phrases = r.phrases.clone();
            rotate_index = r.rotate_index;
            scope_mode = r.scope.mode.clone();
            scope_class.set_text(r.scope.wm_class.join(", "));
            scope_title.set_text(r.scope.title.join(", "));
        }
        let scoped = scope_mode != "global";
        scope_class.enabled = scoped;
        scope_title.enabled = scoped;

        let mut st = Self {
            rule_id: rid,
            rotate_index,
            name_edit,
            enabled,
            trigger_edit,
            boundary,
            case_sensitive,
            delete_trigger,
            send_mode,
            expansion_mode,
            template_edit,
            phrases,
            selected_phrase: None,
            phrases_scroll: 0,
            phrases_sb: None,
            phrases_sb_drag: None,
            scope_mode,
            scope_class,
            scope_title,
            conflict_text: String::new(),
            conflict_is_err: false,
            error_msg: String::new(),
            focus: 0,
            dirty_edits: false,
            other_rules: others,
            kb_bindings: kb_bindings.to_vec(),
        };
        st.update_conflict_banner();
        st
    }

    pub fn update_conflict_banner(&mut self) {
        let trig = self.trigger_edit.text.trim().to_string();
        if trig.is_empty() {
            self.conflict_text.clear();
            self.conflict_is_err = false;
            return;
        }
        let probe = Rule::Snippet(SnippetRule {
            id: self.rule_id.clone(),
            kind: "snippet".into(),
            name: if self.name_edit.text.trim().is_empty() {
                trig.clone()
            } else {
                self.name_edit.text.trim().to_string()
            },
            enabled: self.enabled,
            trigger: trig,
            boundary: self.boundary.clone(),
            case_sensitive: self.case_sensitive,
            delete_trigger: self.delete_trigger,
            send_mode: self.send_mode.clone(),
            expansion_mode: "text".into(),
            template: "x".into(),
            phrases: Vec::new(),
            rotate_index: 0,
            scope: Scope::default(),
        });
        let mut all = self.other_rules.clone();
        all.push(probe);
        let rep = conflicts::check_conflicts(&all, Some(&self.kb_bindings));
        if let Some(hits) = rep.by_rule.get(&self.rule_id) {
            self.conflict_is_err = true;
            let msgs: Vec<&str> = hits.iter().map(|h| h.message.as_str()).collect();
            self.conflict_text = format!("{}: {}", i18n::tr("Conflict"), msgs.join("; "));
        } else {
            self.conflict_is_err = false;
            self.conflict_text = i18n::tr("No trigger conflicts detected").to_string();
        }
    }

    pub fn build_validated(&self) -> Result<SnippetRule, String> {
        let scope = model::normalize_scope_parts(
            &self.scope_mode,
            &self.scope_class.text,
            &self.scope_title.text,
        )
        .map_err(|e| e.0)?;
        let raw = json!({
            "id": self.rule_id,
            "kind": "snippet",
            "name": self.name_edit.text,
            "enabled": self.enabled,
            "trigger": self.trigger_edit.text,
            "boundary": self.boundary,
            "case_sensitive": self.case_sensitive,
            "delete_trigger": self.delete_trigger,
            "send_mode": self.send_mode,
            "expansion_mode": self.expansion_mode,
            "template": self.template_edit.text,
            "phrases": self.phrases,
            "rotate_index": self.rotate_index,
            "scope": scope,
        });
        model::normalize_snippet_value(&raw).map_err(|e| e.0)
    }
}

struct SnipLayout {
    name_r: UiRect,
    enabled_r: UiRect,
    trigger_r: UiRect,
    boundary_r: UiRect,
    case_r: UiRect,
    delete_r: UiRect,
    send_r: UiRect,
    exp_r: UiRect,
    template_r: UiRect,
    chips: Vec<(String, UiRect)>,
    phrases_list: UiRect,
    phrase_row_h: i32,
    phrase_btns: [UiRect; 5],
    scope_group: UiRect,
    scope_combo: UiRect,
    scope_class_r: UiRect,
    scope_title_r: UiRect,
    conflict_y: i32,
    err_y: i32,
    save_r: UiRect,
    cancel_r: UiRect,
}

fn snip_layout(w: i32, h: i32, text_eng: &mut TextEngine, scale: f32) -> SnipLayout {
    let pad = sc(14.0, scale);
    let lbl_w = [
        i18n::tr("Name:"),
        i18n::tr("Trigger:"),
        i18n::tr("Boundary:"),
        i18n::tr("Options:"),
        i18n::tr("Send Mode:"),
        i18n::tr("Expansion:"),
    ]
    .iter()
    .map(|s| text_eng.measure_width(s, UI_LPX, scale, FontRole::UiRegular))
    .max()
    .unwrap_or(0)
        + sc(12.0, scale);
    let lbl_w = lbl_w.max(sc(78.0, scale));
    let row_h = sc(28.0, scale);
    let gap = sc(6.0, scale);
    let fx = pad + lbl_w;
    let fw = w - fx - pad;

    let name_r = UiRect::new(fx, pad, fw, row_h);
    let tog_w = sc(32.0, scale);
    let en_w = (tog_w
        + sc(12.0, scale)
        + text_eng.measure_width(i18n::tr("Enabled"), UI_LPX, scale, FontRole::UiRegular))
    .max(sc(126.0, scale));
    let enabled_r = UiRect::new(fx, name_r.y + row_h + sc(6.0, scale), en_w, sc(22.0, scale));
    let trigger_r = UiRect::new(fx, enabled_r.y + enabled_r.h + sc(6.0, scale), fw, row_h);
    let boundary_r = UiRect::new(fx, trigger_r.y + row_h + gap, fw, row_h);
    let opt_y = boundary_r.y + row_h + gap;
    let cb_sz = sc(16.0, scale);
    let case_w = (cb_sz
        + sc(12.0, scale)
        + text_eng.measure_width(i18n::tr("Case sensitive"), UI_LPX, scale, FontRole::UiRegular))
    .max(sc(128.0, scale));
    let del_w = (cb_sz
        + sc(12.0, scale)
        + text_eng.measure_width(
            i18n::tr("Delete trigger before inserting"),
            UI_LPX,
            scale,
            FontRole::UiRegular,
        ))
    .max(sc(190.0, scale));
    let case_r = UiRect::new(fx, opt_y, case_w.min(fw), sc(22.0, scale));
    let wrap_opts = fx + case_r.w + sc(12.0, scale) + del_w > w - pad;
    let delete_r = if wrap_opts {
        UiRect::new(fx, opt_y + sc(24.0, scale), del_w.min(fw), sc(22.0, scale))
    } else {
        UiRect::new(
            fx + case_r.w + sc(12.0, scale),
            opt_y,
            del_w.min((w - pad - (fx + case_r.w + sc(12.0, scale))).max(sc(80.0, scale))),
            sc(22.0, scale),
        )
    };
    let after_opt_y = delete_r.y + delete_r.h + sc(4.0, scale);
    let send_r = UiRect::new(fx, after_opt_y, fw, row_h);
    let exp_r = UiRect::new(fx, send_r.y + row_h + gap, fw, row_h);

    let stack_y = exp_r.y + row_h + sc(8.0, scale);
    let chip_h = sc(26.0, scale);
    let scope_h = sc(136.0, scale);
    let save_w = btn_width(text_eng, i18n::tr("Save"), 88.0, scale);
    let cancel_w = btn_width(text_eng, i18n::tr("Cancel"), 88.0, scale);
    let b_h = sc(30.0, scale);
    let b_y = h - pad - b_h;
    let cancel_r = UiRect::new(w - pad - cancel_w, b_y, cancel_w, b_h);
    let save_r = UiRect::new(cancel_r.x - sc(8.0, scale) - save_w, b_y, save_w, b_h);

    let err_y = b_y - sc(22.0, scale);
    let conflict_y = err_y - sc(18.0, scale);
    let scope_y = (conflict_y - sc(8.0, scale) - scope_h).max(stack_y + sc(76.0, scale) + sc(18.0, scale) + chip_h);
    let stack_h = (scope_y - sc(10.0, scale) - chip_h - sc(8.0, scale) - stack_y).clamp(sc(68.0, scale), sc(96.0, scale));

    let template_r = UiRect::new(pad, stack_y, w - pad * 2, stack_h);
    let chip_y = template_r.y + template_r.h + sc(8.0, scale);
    let chips = widgets::chip_row(text_eng, TEMPLATE_VARS, pad, chip_y, scale);

    let phrases_list = UiRect::new(pad, stack_y, w - pad * 2, stack_h);
    let phrase_row_h = sc(24.0, scale);
    let pbtn_labels = [
        i18n::tr("Add…"),
        i18n::tr("Edit…"),
        tr_up_label(),
        tr_down_label(),
        i18n::tr("Remove"),
    ];
    let pbtn_gap = sc(6.0, scale);
    let max_prow_w = (w - pad * 2).max(120);
    let mut pbtn_ws: Vec<i32> = pbtn_labels
        .iter()
        .map(|l| btn_width(text_eng, l, 76.0, scale))
        .collect();
    let total_pw: i32 = pbtn_ws.iter().sum::<i32>() + pbtn_gap * 4;
    if total_pw > max_prow_w {
        let avail_pbtns = (max_prow_w - pbtn_gap * 4).max(100);
        let sum_pbtns: i32 = pbtn_ws.iter().sum::<i32>().max(1);
        for wref in &mut pbtn_ws {
            *wref = ((*wref as i64 * avail_pbtns as i64) / sum_pbtns as i64) as i32;
        }
    }
    let mut phrase_btns = [UiRect::default(); 5];
    let mut pbx = pad;
    for (i, slot) in phrase_btns.iter_mut().enumerate() {
        *slot = UiRect::new(pbx, chip_y, pbtn_ws[i], chip_h);
        pbx += pbtn_ws[i] + pbtn_gap;
    }

    let scope_group = UiRect::new(pad, scope_y, w - pad * 2, scope_h);
    let inner_pad = sc(10.0, scale);
    let slbl_w = [i18n::tr("Scope:"), "WM_CLASS:", i18n::tr("Window Title:")]
        .iter()
        .map(|s| text_eng.measure_width(s, UI_LPX, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0)
        + sc(12.0, scale);
    let slbl_w = slbl_w.max(sc(90.0, scale));
    let sfx = pad + inner_pad + slbl_w;
    let sfw = w - pad - inner_pad - sfx;
    let scope_combo = UiRect::new(sfx, scope_y + sc(30.0, scale), sfw, row_h);
    let scope_class_r = UiRect::new(sfx, scope_combo.y + row_h + gap, sfw, row_h);
    let scope_title_r = UiRect::new(sfx, scope_class_r.y + row_h + gap, sfw, row_h);

    SnipLayout {
        name_r,
        enabled_r,
        trigger_r,
        boundary_r,
        case_r,
        delete_r,
        send_r,
        exp_r,
        template_r,
        chips,
        phrases_list,
        phrase_row_h,
        phrase_btns,
        scope_group,
        scope_combo,
        scope_class_r,
        scope_title_r,
        conflict_y,
        err_y,
        save_r,
        cancel_r,
    }
}

pub fn render_snippet_dialog_into(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: &Palette,
    st: &mut SnippetDialogState,
    mouse: (i32, i32),
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let lay = snip_layout(w, h, text_eng, scale);
    let pad = sc(14.0, scale);
    let b1 = sc(1.0, scale).max(1);
    let (asc, _, lh) = text_eng.line_metrics(UI_LPX, scale, FontRole::UiRegular);
    let cb_sz = sc(16.0, scale);
    let tog_w = sc(32.0, scale);
    let tog_h = sc(18.0, scale);

    surf.clear(pal.window);

    let lbl = |surf: &mut ShmSurface, text_eng: &mut TextEngine, y: i32, rh: i32, s: &str| {
        draw_text(
            surf,
            text_eng,
            s,
            pad,
            y + (rh - lh) / 2 + asc,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    };

    lbl(surf, text_eng, lay.name_r.y, lay.name_r.h, i18n::tr("Name:"));
    st.name_edit.draw(surf, text_eng, pal, lay.name_r, (st.focus == 0, lay.name_r.contains(mouse.0, mouse.1)), scale);

    draw_toggle(
        surf,
        pal,
        lay.enabled_r.x,
        lay.enabled_r.y + (lay.enabled_r.h - tog_h) / 2,
        tog_w,
        tog_h,
        st.enabled,
        lay.enabled_r.contains(mouse.0, mouse.1),
        scale,
    );
    draw_text(
        surf,
        text_eng,
        i18n::tr("Enabled"),
        lay.enabled_r.x + tog_w + sc(8.0, scale),
        lay.enabled_r.y + (lay.enabled_r.h - lh) / 2 + asc,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    lbl(surf, text_eng, lay.trigger_r.y, lay.trigger_r.h, i18n::tr("Trigger:"));
    st.trigger_edit.draw(surf, text_eng, pal, lay.trigger_r, (st.focus == 1, lay.trigger_r.contains(mouse.0, mouse.1)), scale);

    lbl(surf, text_eng, lay.boundary_r.y, lay.boundary_r.h, i18n::tr("Boundary:"));
    draw_combo(surf, text_eng, pal, lay.boundary_r, boundary_label(&st.boundary), lay.boundary_r.contains(mouse.0, mouse.1), false, true, scale);

    lbl(surf, text_eng, lay.case_r.y, lay.case_r.h, i18n::tr("Options:"));
    draw_checkbox(surf, pal, lay.case_r.x, lay.case_r.y + (lay.case_r.h - cb_sz) / 2, cb_sz, st.case_sensitive, lay.case_r.contains(mouse.0, mouse.1), true, scale);
    let case_tx = lay.case_r.x + cb_sz + sc(8.0, scale);
    let case_shown = text_eng.elide_right(i18n::tr("Case sensitive"), (lay.case_r.x + lay.case_r.w - case_tx).max(16), UI_LPX, scale, FontRole::UiRegular);
    draw_text(surf, text_eng, &case_shown, case_tx, lay.case_r.y + (lay.case_r.h - lh) / 2 + asc, UI_LPX, scale, FontRole::UiRegular, pal.text);

    draw_checkbox(surf, pal, lay.delete_r.x, lay.delete_r.y + (lay.delete_r.h - cb_sz) / 2, cb_sz, st.delete_trigger, lay.delete_r.contains(mouse.0, mouse.1), true, scale);
    let del_tx = lay.delete_r.x + cb_sz + sc(8.0, scale);
    let del_shown = text_eng.elide_right(i18n::tr("Delete trigger before inserting"), (lay.delete_r.x + lay.delete_r.w - del_tx).max(16), UI_LPX, scale, FontRole::UiRegular);
    draw_text(surf, text_eng, &del_shown, del_tx, lay.delete_r.y + (lay.delete_r.h - lh) / 2 + asc, UI_LPX, scale, FontRole::UiRegular, pal.text);

    lbl(surf, text_eng, lay.send_r.y, lay.send_r.h, i18n::tr("Send Mode:"));
    draw_combo(surf, text_eng, pal, lay.send_r, send_mode_label(&st.send_mode), lay.send_r.contains(mouse.0, mouse.1), false, true, scale);

    lbl(surf, text_eng, lay.exp_r.y, lay.exp_r.h, i18n::tr("Expansion:"));
    draw_combo(surf, text_eng, pal, lay.exp_r, expansion_mode_label(&st.expansion_mode), lay.exp_r.contains(mouse.0, mouse.1), false, true, scale);

    if st.expansion_mode == "rotate" {
        draw_rounded_box(surf, lay.phrases_list, pal.bar, pal.line, b1, pal.tok.r_input, scale);
        let list_pad = sc(4.0, scale);
        let vis = ((lay.phrases_list.h - list_pad * 2) / lay.phrase_row_h.max(1)).max(1) as usize;
        st.phrases_scroll = st.phrases_scroll.min(st.phrases.len().saturating_sub(vis));
        let sb_w = if st.phrases.len() > vis { sc(14.0, scale) } else { 0 };
        for (idx, ph) in st.phrases.iter().enumerate().skip(st.phrases_scroll).take(vis) {
            let ry = lay.phrases_list.y + list_pad + (idx - st.phrases_scroll) as i32 * lay.phrase_row_h;
            let row_r = UiRect::new(
                lay.phrases_list.x + list_pad,
                ry + sc(1.0, scale),
                (lay.phrases_list.w - list_pad * 2 - sb_w).max(20),
                (lay.phrase_row_h - sc(2.0, scale)).max(12),
            );
            let row_rad = ModernTokens::radius_px(6, row_r.w, row_r.h, scale);
            let is_sel = st.selected_phrase == Some(idx);
            if is_sel {
                fill_rounded_rect(surf, row_r.x, row_r.y, row_r.w, row_r.h, row_rad, pal.selected);
                let sel_bdr = mix_rgb(pal.tok.border, pal.accent, if pal.light { 0.30 } else { 0.45 });
                stroke_rounded_rect(surf, row_r.x, row_r.y, row_r.w, row_r.h, row_rad, b1, sel_bdr);
                let bar_w = sc(3.0, scale).max(2);
                let bar_h = (row_r.h - sc(8.0, scale)).max(sc(8.0, scale));
                fill_rounded_rect(
                    surf,
                    row_r.x + sc(2.0, scale),
                    row_r.y + (row_r.h - bar_h) / 2,
                    bar_w,
                    bar_h,
                    bar_w / 2,
                    pal.accent,
                );
            } else if row_r.contains(mouse.0, mouse.1) {
                fill_rounded_rect(
                    surf,
                    row_r.x,
                    row_r.y,
                    row_r.w,
                    row_r.h,
                    row_rad,
                    pal.hover_list,
                );
            }
            let shown = text_eng.elide_right(ph, (row_r.w - sc(16.0, scale)).max(12), UI_LPX, scale, FontRole::UiRegular);
            draw_text(
                surf,
                text_eng,
                &shown,
                row_r.x + sc(10.0, scale),
                row_r.y + (row_r.h - lh) / 2 + asc,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                if is_sel { pal.selected_text } else { pal.text },
            );
        }
        st.phrases_sb = if sb_w > 0 {
            let track = UiRect::new(
                lay.phrases_list.x + lay.phrases_list.w - sb_w - list_pad,
                lay.phrases_list.y + list_pad,
                sb_w,
                (lay.phrases_list.h - list_pad * 2).max(8),
            );
            let active = st.phrases_sb_drag.is_some();
            let hov = st.phrases_sb.is_some_and(|sb| sb.hit_track(mouse.0, mouse.1))
                || track.contains(mouse.0, mouse.1);
            draw_vscrollbar(
                surf,
                pal,
                track,
                st.phrases.len(),
                vis,
                st.phrases_scroll,
                scale,
                hov,
                active,
            )
        } else {
            None
        };
        let plabels = [
            i18n::tr("Add…"),
            i18n::tr("Edit…"),
            tr_up_label(),
            tr_down_label(),
            i18n::tr("Remove"),
        ];
        for (i, r) in lay.phrase_btns.iter().enumerate() {
            let en = i == 0 || st.selected_phrase.is_some();
            let style = match i {
                0 => BtnStyle::Primary,
                4 => BtnStyle::Danger,
                _ => BtnStyle::Normal,
            };
            draw_button(surf, text_eng, pal, *r, plabels[i], style, r.contains(mouse.0, mouse.1), false, en, scale);
        }
    } else {
        st.template_edit.draw(surf, text_eng, pal, lay.template_r, (st.focus == 2, lay.template_r.contains(mouse.0, mouse.1)), scale);
        if let Some((_, first_cr)) = lay.chips.first() {
            lbl(surf, text_eng, first_cr.y, first_cr.h, i18n::tr("Insert:"));
        }
        for (v, cr) in &lay.chips {
            let tok = format!("{{{v}}}");
            draw_button(surf, text_eng, pal, *cr, &tok, BtnStyle::Chip, cr.contains(mouse.0, mouse.1), false, true, scale);
        }
    }

    draw_group_box(surf, text_eng, pal, lay.scope_group, i18n::tr("When window matches"), scale);
    let sx = lay.scope_group.x + sc(10.0, scale);
    draw_text(surf, text_eng, i18n::tr("Scope:"), sx, lay.scope_combo.y + (lay.scope_combo.h - lh) / 2 + asc, UI_LPX, scale, FontRole::UiRegular, pal.text);
    draw_combo(surf, text_eng, pal, lay.scope_combo, scope_mode_label(&st.scope_mode), lay.scope_combo.contains(mouse.0, mouse.1), false, true, scale);
    draw_text(surf, text_eng, "WM_CLASS:", sx, lay.scope_class_r.y + (lay.scope_class_r.h - lh) / 2 + asc, UI_LPX, scale, FontRole::UiRegular, pal.text);
    st.scope_class.draw(surf, text_eng, pal, lay.scope_class_r, (st.focus == 3, lay.scope_class_r.contains(mouse.0, mouse.1)), scale);
    draw_text(surf, text_eng, i18n::tr("Window Title:"), sx, lay.scope_title_r.y + (lay.scope_title_r.h - lh) / 2 + asc, UI_LPX, scale, FontRole::UiRegular, pal.text);
    st.scope_title.draw(surf, text_eng, pal, lay.scope_title_r, (st.focus == 4, lay.scope_title_r.contains(mouse.0, mouse.1)), scale);

    if !st.conflict_text.is_empty() {
        let col = if st.conflict_is_err { pal.conflict } else { pal.ok };
        let dot_col = if st.conflict_is_err { pal.tok.danger } else { pal.tok.success };
        let dot_sz = sc(7.0, scale).max(5);
        fill_rounded_rect(
            surf,
            pad,
            lay.conflict_y + (lh - dot_sz) / 2,
            dot_sz,
            dot_sz,
            dot_sz / 2,
            dot_col,
        );
        let msg_x = pad + dot_sz + sc(7.0, scale);
        let shown = text_eng.elide_right(&st.conflict_text, (w - msg_x - pad).max(40), UI_LPX, scale, FontRole::UiBold);
        draw_text(surf, text_eng, &shown, msg_x, lay.conflict_y + asc, UI_LPX, scale, FontRole::UiBold, col);
    }
    if !st.error_msg.is_empty() {
        let shown = text_eng.elide_right(&st.error_msg, w - pad * 2, UI_LPX, scale, FontRole::UiBold);
        draw_text(surf, text_eng, &shown, pad, lay.err_y + asc, UI_LPX, scale, FontRole::UiBold, pal.conflict);
    }

    draw_button(surf, text_eng, pal, lay.save_r, i18n::tr("Save"), BtnStyle::Primary, lay.save_r.contains(mouse.0, mouse.1), false, true, scale);
    draw_button(surf, text_eng, pal, lay.cancel_r, i18n::tr("Cancel"), BtnStyle::Normal, lay.cancel_r.contains(mouse.0, mouse.1), false, true, scale);
}

/// Interactive `SnippetDialog` modal matching `editor.py::SnippetDialog` 1:1.
#[allow(clippy::too_many_arguments)]
pub fn show_snippet_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text_eng: &mut TextEngine,
    icons: &mut IconLoader,
    pal: &Palette,
    scale: f32,
    clip: &mut ClipboardManager,
    rule: Option<&SnippetRule>,
    other_rules: &[Rule],
    kb_bindings: &[KeybinderBinding],
    on_parent_expose: &mut dyn FnMut(),
) -> Option<SnippetRule> {
    let title = i18n::tr(if rule.is_some() {
        "Edit Snippet"
    } else {
        "New Snippet"
    });
    let Ok((win, gc, depth, wm_delete, w, h)) =
        open_modal_window(conn, screen_num, parent, title, SNIPPET_DIALOG_W, 640, scale)
    else {
        return None;
    };
    let root = conn.setup().roots[screen_num].root;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let keys = PhysicalKeys::from_connection(conn);
    crate::keymap::reload(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut st = SnippetDialogState::new(rule, other_rules, kb_bindings);
    let mut mouse = (-1i32, -1i32);
    let mut result: Option<SnippetRule> = None;

    render_snippet_dialog_into(&mut surf, text_eng, pal, &mut st, mouse, scale);
    let _ = conn.map_window(win);
    let _ = surf.present(conn, win, gc, depth);

    let confirm_close = |st: &SnippetDialogState,
                         surf: &ShmSurface,
                         text_eng: &mut TextEngine,
                         on_parent_expose: &mut dyn FnMut()|
     -> UnsavedChoice {
        if !st.dirty_edits {
            return UnsavedChoice::DontSave;
        }
        let doc_name = if st.name_edit.text.trim().is_empty() {
            i18n::tr("Snippet")
        } else {
            st.name_edit.text.trim()
        };
        let mut rep = || {
            on_parent_expose();
            let _ = surf.present(conn, win, gc, depth);
        };
        dialogs::show_unsaved_changes_dialog(
            conn,
            screen_num,
            win,
            text_eng,
            scale,
            pal.light,
            doc_name,
            &mut rep,
        )
    };

    let mut pending_ev: Option<Event> = None;
    let mut coalesce = crate::ui::PaintCoalescer::default();
    while let Some(ev) = crate::ui::next_event(conn, &mut pending_ev) {
        let mut dirty = false;
        match ev {
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::Expose(e) if e.window == win && e.count == 0 => dirty = true,
            Event::SelectionRequest(req) => { let _ = clip.handle_selection_request(conn, &req); }
            Event::SelectionClear(sc_ev) => clip.handle_selection_clear(&sc_ev),
            Event::ClientMessage(cm)
                if cm.window == win && cm.data.as_data32()[0] == wm_delete =>
            {
                match confirm_close(&st, &surf, text_eng, on_parent_expose) {
                    UnsavedChoice::Save => match st.build_validated() {
                        Ok(r) => {
                            result = Some(r);
                            break;
                        }
                        Err(e) => {
                            st.error_msg = e;
                            dirty = true;
                        }
                    },
                    UnsavedChoice::DontSave => break,
                    UnsavedChoice::Cancel => dirty = true,
                }
            }
            Event::ButtonRelease(br) if br.event == win && br.detail == 1 => {
                if st.phrases_sb_drag.take().is_some() {
                    dirty = true;
                }
            }
            Event::MotionNotify(m) if m.event == win => {
                mouse = (m.event_x as i32, m.event_y as i32);
                if let (Some(grab), Some(sb)) = (st.phrases_sb_drag, st.phrases_sb) {
                    let ns = sb.drag_scroll(mouse.1, grab).max(0) as usize;
                    if ns != st.phrases_scroll {
                        st.phrases_scroll = ns;
                        dirty = true;
                    }
                } else {
                    let lay = snip_layout(w as i32, h as i32, text_eng, scale);
                    let on_text = lay.name_r.contains(mouse.0, mouse.1)
                        || lay.trigger_r.contains(mouse.0, mouse.1)
                        || (st.expansion_mode == "text" && lay.template_r.contains(mouse.0, mouse.1))
                        || (st.scope_class.enabled && lay.scope_class_r.contains(mouse.0, mouse.1))
                        || (st.scope_title.enabled && lay.scope_title_r.contains(mouse.0, mouse.1));
                    let kind = if on_text {
                        CursorKind::Text
                    } else if lay.save_r.contains(mouse.0, mouse.1)
                        || lay.cancel_r.contains(mouse.0, mouse.1)
                        || lay.enabled_r.contains(mouse.0, mouse.1)
                        || lay.case_r.contains(mouse.0, mouse.1)
                        || lay.delete_r.contains(mouse.0, mouse.1)
                        || lay.boundary_r.contains(mouse.0, mouse.1)
                        || lay.send_r.contains(mouse.0, mouse.1)
                        || lay.exp_r.contains(mouse.0, mouse.1)
                        || lay.scope_combo.contains(mouse.0, mouse.1)
                        || (st.expansion_mode == "text"
                            && lay.chips.iter().any(|(_, cr)| cr.contains(mouse.0, mouse.1)))
                        || (st.expansion_mode == "rotate"
                            && lay.phrase_btns.iter().any(|r| r.contains(mouse.0, mouse.1)))
                    {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    };
                    cursors.set(conn, win, kind);
                    dirty = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == win => {
                let lay = snip_layout(w as i32, h as i32, text_eng, scale);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    if st.expansion_mode == "rotate" {
                        if dir < 0 {
                            st.phrases_scroll = st.phrases_scroll.saturating_add(1);
                        } else {
                            st.phrases_scroll = st.phrases_scroll.saturating_sub(1);
                        }
                        dirty = true;
                    }
                } else if bp.detail == 1 {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if st.expansion_mode == "rotate"
                        && st.phrases_sb.is_some_and(|sb| sb.hit_track(mx, my))
                    {
                        if let Some((grab, jump)) = st.phrases_sb.and_then(|sb| sb.on_press(mx, my)) {
                            st.phrases_sb_drag = Some(grab);
                            if let Some(ns) = jump {
                                st.phrases_scroll = ns.max(0) as usize;
                            }
                            dirty = true;
                        }
                    } else if lay.cancel_r.contains(mx, my) {
                        break;
                    } else if lay.save_r.contains(mx, my) {
                        match st.build_validated() {
                            Ok(r) => {
                                result = Some(r);
                                break;
                            }
                            Err(e) => {
                                st.error_msg = e;
                                dirty = true;
                            }
                        }
                    } else if lay.name_r.contains(mx, my) {
                        st.focus = 0;
                        st.name_edit.handle_click(lay.name_r, mx, my, text_eng, scale);
                        dirty = true;
                    } else if lay.enabled_r.contains(mx, my) {
                        st.enabled = !st.enabled;
                        st.dirty_edits = true;
                        st.update_conflict_banner();
                        dirty = true;
                    } else if lay.trigger_r.contains(mx, my) {
                        st.focus = 1;
                        st.trigger_edit.handle_click(lay.trigger_r, mx, my, text_eng, scale);
                        dirty = true;
                    } else if lay.case_r.contains(mx, my) {
                        st.case_sensitive = !st.case_sensitive;
                        st.dirty_edits = true;
                        st.update_conflict_banner();
                        dirty = true;
                    } else if lay.delete_r.contains(mx, my) {
                        st.delete_trigger = !st.delete_trigger;
                        st.dirty_edits = true;
                        dirty = true;
                    } else if lay.boundary_r.contains(mx, my) {
                        let (ax, ay) = screen_anchor_for_rect(conn, root, win, lay.boundary_r);
                        let items = vec![
                            MenuItem::action("endchar", boundary_label("endchar")).with_mark(
                                if st.boundary == "endchar" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("immediate", boundary_label("immediate")).with_mark(
                                if st.boundary == "immediate" { MenuMark::Radio } else { MenuMark::None },
                            ),
                        ];
                        let mut rep = || {
                            on_parent_expose();
                            let _ = surf.present(conn, win, gc, depth);
                        };
                        if let Some(id) = show_context_menu_with_expose(
                            conn, screen_num, text_eng, icons, &items, ax, ay, scale, None, Some(pal.light), Some(&mut rep),
                        ) {
                            st.boundary = id;
                            st.dirty_edits = true;
                            st.update_conflict_banner();
                        }
                        dirty = true;
                    } else if lay.send_r.contains(mx, my) {
                        let (ax, ay) = screen_anchor_for_rect(conn, root, win, lay.send_r);
                        let items = vec![
                            MenuItem::action("paste", send_mode_label("paste")).with_mark(
                                if st.send_mode == "paste" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("type", send_mode_label("type")).with_mark(
                                if st.send_mode == "type" { MenuMark::Radio } else { MenuMark::None },
                            ),
                        ];
                        let mut rep = || {
                            on_parent_expose();
                            let _ = surf.present(conn, win, gc, depth);
                        };
                        if let Some(id) = show_context_menu_with_expose(
                            conn, screen_num, text_eng, icons, &items, ax, ay, scale, None, Some(pal.light), Some(&mut rep),
                        ) {
                            st.send_mode = id;
                            st.dirty_edits = true;
                        }
                        dirty = true;
                    } else if lay.exp_r.contains(mx, my) {
                        let (ax, ay) = screen_anchor_for_rect(conn, root, win, lay.exp_r);
                        let items = vec![
                            MenuItem::action("text", expansion_mode_label("text")).with_mark(
                                if st.expansion_mode == "text" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("rotate", expansion_mode_label("rotate")).with_mark(
                                if st.expansion_mode == "rotate" { MenuMark::Radio } else { MenuMark::None },
                            ),
                        ];
                        let mut rep = || {
                            on_parent_expose();
                            let _ = surf.present(conn, win, gc, depth);
                        };
                        if let Some(id) = show_context_menu_with_expose(
                            conn, screen_num, text_eng, icons, &items, ax, ay, scale, None, Some(pal.light), Some(&mut rep),
                        ) {
                            st.expansion_mode = id;
                            st.dirty_edits = true;
                        }
                        dirty = true;
                    } else if lay.scope_combo.contains(mx, my) {
                        let (ax, ay) = screen_anchor_for_rect(conn, root, win, lay.scope_combo);
                        let items = vec![
                            MenuItem::action("global", scope_mode_label("global")).with_mark(
                                if st.scope_mode == "global" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("include", scope_mode_label("include")).with_mark(
                                if st.scope_mode == "include" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("exclude", scope_mode_label("exclude")).with_mark(
                                if st.scope_mode == "exclude" { MenuMark::Radio } else { MenuMark::None },
                            ),
                        ];
                        let mut rep = || {
                            on_parent_expose();
                            let _ = surf.present(conn, win, gc, depth);
                        };
                        if let Some(id) = show_context_menu_with_expose(
                            conn, screen_num, text_eng, icons, &items, ax, ay, scale, None, Some(pal.light), Some(&mut rep),
                        ) {
                            st.scope_mode = id;
                            let en = st.scope_mode != "global";
                            st.scope_class.enabled = en;
                            st.scope_title.enabled = en;
                            st.dirty_edits = true;
                        }
                        dirty = true;
                    } else if lay.scope_class_r.contains(mx, my) && st.scope_class.enabled {
                        st.focus = 3;
                        st.scope_class.handle_click(lay.scope_class_r, mx, my, text_eng, scale);
                        dirty = true;
                    } else if lay.scope_title_r.contains(mx, my) && st.scope_title.enabled {
                        st.focus = 4;
                        st.scope_title.handle_click(lay.scope_title_r, mx, my, text_eng, scale);
                        dirty = true;
                    } else if st.expansion_mode == "text" {
                        if lay.template_r.contains(mx, my) {
                            st.focus = 2;
                            st.template_edit.handle_click(lay.template_r, mx, my, text_eng, scale);
                            dirty = true;
                        }
                        for (v, cr) in &lay.chips {
                            if cr.contains(mx, my) {
                                st.focus = 2;
                                st.template_edit.insert_str(&format!("{{{v}}}"));
                                st.dirty_edits = true;
                                dirty = true;
                            }
                        }
                    } else {
                        if lay.phrases_list.contains(mx, my) {
                            let rel = my - lay.phrases_list.y - sc(4.0, scale);
                            let row = (rel / lay.phrase_row_h.max(1)).max(0) as usize + st.phrases_scroll;
                            if row < st.phrases.len() {
                                st.selected_phrase = Some(row);
                                dirty = true;
                            }
                        } else if lay.phrase_btns[0].contains(mx, my) {
                            let mut rep = || {
                                on_parent_expose();
                                let _ = surf.present(conn, win, gc, depth);
                            };
                            if let Some(txt) = show_text_prompt(
                                ModalHost { conn, screen_num, parent: win, text_eng, pal, scale },
                                clip,
                                i18n::tr("Add Phrase"),
                                i18n::tr("Phrase (supports {date}, {time}, {clipboard}):"),
                                "",
                                &mut rep,
                            ) {
                                if !txt.trim().is_empty() {
                                    st.phrases.push(txt);
                                    st.selected_phrase = Some(st.phrases.len() - 1);
                                    st.dirty_edits = true;
                                }
                            }
                            dirty = true;
                        } else if lay.phrase_btns[1].contains(mx, my) {
                            if let Some(row) = st.selected_phrase {
                                if row < st.phrases.len() {
                                    let cur = st.phrases[row].clone();
                                    let mut rep = || {
                                        on_parent_expose();
                                        let _ = surf.present(conn, win, gc, depth);
                                    };
                                    if let Some(txt) = show_text_prompt(
                                        ModalHost { conn, screen_num, parent: win, text_eng, pal, scale },
                                        clip,
                                        i18n::tr("Edit Phrase"),
                                        i18n::tr("Phrase:"),
                                        &cur,
                                        &mut rep,
                                    ) {
                                        if !txt.trim().is_empty() {
                                            st.phrases[row] = txt;
                                            st.dirty_edits = true;
                                        }
                                    }
                                    dirty = true;
                                }
                            }
                        } else if lay.phrase_btns[2].contains(mx, my) {
                            if let Some(row) = st.selected_phrase {
                                if row > 0 && row < st.phrases.len() {
                                    st.phrases.swap(row, row - 1);
                                    st.selected_phrase = Some(row - 1);
                                    st.dirty_edits = true;
                                    dirty = true;
                                }
                            }
                        } else if lay.phrase_btns[3].contains(mx, my) {
                            if let Some(row) = st.selected_phrase {
                                if row + 1 < st.phrases.len() {
                                    st.phrases.swap(row, row + 1);
                                    st.selected_phrase = Some(row + 1);
                                    st.dirty_edits = true;
                                    dirty = true;
                                }
                            }
                        } else if lay.phrase_btns[4].contains(mx, my) {
                            if let Some(row) = st.selected_phrase {
                                if row < st.phrases.len() {
                                    st.phrases.remove(row);
                                    st.selected_phrase = if st.phrases.is_empty() {
                                        None
                                    } else {
                                        Some(row.min(st.phrases.len() - 1))
                                    };
                                    st.dirty_edits = true;
                                    dirty = true;
                                }
                            }
                        }
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == win => {
                let base = keys.group0_keysym(kp.detail);
                if base == XK_ESCAPE {
                    match confirm_close(&st, &surf, text_eng, on_parent_expose) {
                        UnsavedChoice::Save => match st.build_validated() {
                            Ok(r) => {
                                result = Some(r);
                                break;
                            }
                            Err(e) => {
                                st.error_msg = e;
                                dirty = true;
                            }
                        },
                        UnsavedChoice::DontSave => break,
                        UnsavedChoice::Cancel => dirty = true,
                    }
                } else if base == XK_TAB {
                    let count = if st.scope_class.enabled { 5 } else { 3 };
                    st.focus = (st.focus + 1) % count;
                    dirty = true;
                } else {
                    let target = match st.focus {
                        0 => &mut st.name_edit,
                        1 => &mut st.trigger_edit,
                        2 => &mut st.template_edit,
                        3 => &mut st.scope_class,
                        _ => &mut st.scope_title,
                    };
                    let (used, changed) = target.handle_key(&kp, &keys, conn, win, clip);
                    if changed {
                        st.dirty_edits = true;
                        st.error_msg.clear();
                        if st.focus == 1 || st.focus == 0 {
                            st.update_conflict_banner();
                        }
                    }
                    if used {
                        dirty = true;
                    }
                }
            }
            _ => {}
        }
        if coalesce.settle(conn, dirty, &mut pending_ev) {
            render_snippet_dialog_into(&mut surf, text_eng, pal, &mut st, mouse, scale);
            let _ = surf.present(conn, win, gc, depth);
        }
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
    result
}

#[cfg(test)]
mod chip_layout_tests {
    use super::*;

    fn engine() -> TextEngine {
        TextEngine::new(None).expect("text engine (fonts) available")
    }

    #[test]
    fn chips_show_full_labels_without_ellipsis() {
        let mut eng = engine();
        for scale in [1.0f32, 2.0] {
            for &v in TEMPLATE_VARS {
                let tok = format!("{{{v}}}");
                let cw = widgets::chip_width(&mut eng, v, scale);
                let avail = cw - sc(widgets::BTN_PAD_LPX, scale) * 2;
                let shown = eng.elide_right(&tok, avail, widgets::CHIP_LPX, scale, FontRole::Mono);
                assert_eq!(shown, tok, "chip {tok} elided at scale {scale}");
            }
        }
    }

    #[test]
    fn snippet_dialog_chip_row_fits_inside_template_box() {
        let _i18n_guard = crate::TEST_I18N_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = i18n::current_locale();
        let mut eng = engine();
        for loc in ["en", "uk", "de"] {
            let _ = i18n::set_active_locale(loc);
            for scale in [1.0f32, 2.0] {
                let w = sc(SNIPPET_DIALOG_W as f32, scale);
                let lay = snip_layout(w, sc(640.0, scale), &mut eng, scale);
                let (_, last) = lay.chips.last().unwrap();
                assert!(
                    last.x + last.w <= lay.template_r.x + lay.template_r.w,
                    "locale {loc} scale {scale}"
                );
                assert!(lay.save_r.x + lay.save_r.w < lay.cancel_r.x);
                assert!(lay.conflict_y > lay.scope_group.y + lay.scope_group.h);
            }
        }
        let _ = i18n::set_active_locale(prev);
    }

    #[test]
    fn step_dialog_chip_row_fits_inside_page_card() {
        let _i18n_guard = crate::TEST_I18N_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = i18n::current_locale();
        let mut eng = engine();
        for loc in ["en", "uk", "de"] {
            let _ = i18n::set_active_locale(loc);
            for scale in [1.0f32, 2.0] {
                // Same geometry as the step dialog: 14 px outer pad + 12 px card padding per side.
                let inner_x = sc(14.0, scale) + sc(12.0, scale);
                let inner_right = sc(STEP_DIALOG_W as f32, scale) - inner_x;
                let chips = widgets::chip_row(&mut eng, TEMPLATE_VARS, inner_x, 0, scale);
                let (_, last) = chips.last().unwrap();
                assert!(
                    last.x + last.w <= inner_right,
                    "locale {loc} scale {scale}: {} > {inner_right}",
                    last.x + last.w
                );
                let mlay = macro_layout(sc(640.0, scale), sc(572.0, scale), &mut eng, scale);
                assert!(mlay.step_btns[4].x + mlay.step_btns[4].w <= mlay.steps_group.x + mlay.steps_group.w);
                assert!(mlay.save_r.x + mlay.save_r.w < mlay.cancel_r.x);
            }
        }
        let _ = i18n::set_active_locale(prev);
    }
}
