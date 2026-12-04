//! Native zero-flicker 200% HiDPI modal dialogs for Event Viewer:
//! - `show_about` (wraps `nfua_common_rs::dialogs::show_about_dialog` with strict 90° NFUA logo)
//! - `show_event_properties` (General/Details + Copy + Prev/Next stepping)
//! - `show_log_properties` (Log path, disk size, file count, modified/oldest, event count, max use)
//! - `show_filter_dialog` (Time range, Critical/Error/Warning/Info checkboxes, Event IDs, Keywords, Clear/OK/Cancel)


use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::icons;
use crate::journal::{self, FilterState, LogKind, TimeRange, CRITICAL, ERROR, INFORMATION, WARNING};
use crate::palette::{Palette, Rgb};
use crate::ui::{AppState, DetailsTab, DetailsView, Rect, UI_LPX, MONO_LPX};

const XK_BACKSPACE: u32 = 0xff08;

#[inline]
/// Character typed into a dialog field. Free-text fields (`layout_aware`) follow the active
/// XKB layout (Ukrainian, Caps Lock, AltGr); Event ID / unit fields keep the layout-independent
/// printable ASCII keysym so `1,3,5-99` types the same on every layout.
fn field_char(conn: &RustConnection, k: &x11rb::protocol::xproto::KeyPressEvent, ks: u32, layout_aware: bool) -> Option<char> {
    if u16::from(k.state) & u16::from(x11rb::protocol::xproto::KeyButMask::CONTROL) != 0 {
        return None;
    }
    if layout_aware {
        crate::typing::typed_char(conn, k.detail, k.state)
    } else if (0x20..=0x7e).contains(&ks) {
        char::from_u32(ks)
    } else {
        None
    }
}

/// Block until the X connection is readable or `timeout_ms` passes (replaces a fixed sleep:
/// input wakes the dialog at once, and an idle dialog wakes only a few times per second).
fn wait_x(conn: &RustConnection, timeout_ms: i32) {
    use std::os::fd::AsRawFd;
    let mut pfd = libc::pollfd { fd: conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd on the stack.
    unsafe {
        libc::poll(&mut pfd, 1, timeout_ms);
    }
}

/// Upper bound of one idle dialog wait.
const MODAL_IDLE_WAIT_MS: i32 = 250;

fn spx(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

#[allow(clippy::too_many_arguments)]
fn draw_text_vc(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    y: i32,
    h: i32,
    max_x: i32,
    lpx: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) {
    if max_x <= x || s.is_empty() {
        return;
    }
    let (asc, desc, _) = text.line_metrics(lpx, scale, role);
    let baseline = y + (h + asc - desc) / 2;
    let elided = text.elide_right(s, max_x - x, lpx, scale, role);
    let bw = surf.width();
    let bh = surf.height();
    text.draw_line_bgra(
        surf.pixels_mut(),
        bw,
        bh,
        x,
        baseline,
        max_x,
        &elided,
        lpx,
        scale,
        role,
        col,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_btn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    lbl: &str,
    scale: f32,
    pal: &Palette,
    primary: bool,
    hovered: bool,
) {
    let px1 = spx(1, scale).max(1);
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, scale);
    let (bg, bdr, fg, role) = if primary {
        let fill = if hovered {
            if pal.tok.is_light {
                mix_rgb(pal.accent, (0, 0, 0), 0.10)
            } else {
                mix_rgb(pal.accent, (255, 255, 255), 0.14)
            }
        } else {
            pal.accent
        };
        (fill, fill, pal.on_accent, FontRole::UiBold)
    } else {
        let fill = if hovered { pal.button_hover } else { pal.button };
        let stroke = if hovered {
            pal.button_hover_border
        } else {
            pal.button_border
        };
        (fill, stroke, pal.text, FontRole::UiRegular)
    };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if !primary {
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, px1, bdr);
    }
    let tw = text.measure_width(lbl, UI_LPX, scale, role);
    let tx = r.x + ((r.w - tw) / 2).max(spx(6, scale));
    draw_text_vc(
        surf,
        text,
        lbl,
        tx,
        r.y,
        r.h,
        r.x + r.w - spx(6, scale),
        UI_LPX,
        scale,
        role,
        fg,
    );
}

fn create_centered_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    title: &str,
    w: u32,
    h: u32,
) -> Option<window_geom::ZeroFlickerWindow> {
    let scr = &conn.setup().roots[screen_num];
    let root = scr.root;
    let (px, py, pw, ph) = window_geom::query_outer_geometry(conn, root, parent)
        .unwrap_or((100, 100, scr.width_in_pixels as u32, scr.height_in_pixels as u32));
    let x = px + (pw as i32 - w as i32) / 2;
    let y = py + (ph as i32 - h as i32) / 2;
    let (cx, cy, cw, ch) = window_geom::clamp_to_workarea(conn, screen_num, x, y, w, h, w, h);
    let win = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        cx,
        cy,
        cw,
        ch,
        cw,
        ch,
        None,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::STRUCTURE_NOTIFY,
    )
    .ok()?;
    window_geom::set_window_title(conn, win.window, title);
    window_geom::set_wm_class(conn, win.window, "nfua-eventviewer", "nfua-eventviewer");
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win.window,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );
    let _ = conn.flush();
    Some(win)
}

/// Show native About Event Viewer modal via `nfua_common_rs::dialogs::show_about_dialog`
/// (strict 90° sharp NFUA 3×3 emblem, full shortcuts & features list).
pub fn show_about(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    repaint_parent: &mut dyn FnMut(),
) {
    let info = AboutInfo {
        app_name: "Event Viewer",
        version: "1.0.0",
        summary: "Views system, application, security, setup, kernel, crash, and NFUA Shell logs from the systemd journal and saved log files.",
        bullets: &[
            "Built-in logs, per-unit logs, NFUA Shell logs, and saved JSON or journal files",
            "Live filtering by severity, time range, boot, source, event ID, and search query",
            "Non-blocking background journal streaming with instant column sorting",
            "Copy event details or message, and export all or selected events to CSV / TXT",
        ],
        shortcuts: &[
            ("Ctrl+L", "Filter current log"),
            ("Ctrl+F", "Focus live search box"),
            ("F3", "Find next match"),
            ("F5", "Refresh current log"),
            ("Enter", "Open selected event properties"),
            ("Alt+Enter", "Open log properties"),
            ("Ctrl+C", "Copy event details as text"),
            ("Ctrl+S", "Save / export events"),
            ("Alt+Left / Right", "Back / Forward in log history"),
            ("F1", "About Event Viewer"),
        ],
        footer: "NFUA OS Native Rust Event Viewer",
    };
    dialogs::show_about_dialog(
        conn,
        screen_num,
        parent,
        text,
        scale,
        light,
        &info,
        repaint_parent,
    );
}

/// Show Log Properties modal (Alt+Enter / Actions > Properties).
pub fn show_log_properties(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    state: &AppState,
    text: &mut TextEngine,
    repaint_parent: &mut dyn FnMut(),
) {
    let Some(spec) = state.current_spec() else { return };
    let sc = state.scale;
    let pal = Palette::for_mode(state.light, &state.accent_hex);
    let ds = journal::journal_disk_stats(spec);

    let title = format!("Log Properties - {} (Type: Administrative)", spec.name);
    let w = spx(660, sc) as u32;
    let h = spx(380, sc) as u32;
    let Some(win) = create_centered_modal(conn, screen_num, parent, &title, w, h) else {
        return;
    };

    let mut rows: Vec<(&str, String)> = vec![
        ("Full Name:", spec.full_path.clone()),
        ("Log path:", ds.location),
        ("Read from:", ds.source_desc),
        (
            "Log size:",
            format!(
                "{}{}",
                journal::format_bytes(ds.bytes),
                if ds.files > 0 {
                    format!(" in {} files", ds.files)
                } else {
                    String::new()
                }
            ),
        ),
        (
            "Modified:",
            if ds.newest_sec > 0 {
                journal::format_time(ds.newest_sec * 1_000_000)
            } else {
                "-".into()
            },
        ),
        (
            "Oldest file:",
            if ds.oldest_sec > 0 {
                journal::format_time(ds.oldest_sec * 1_000_000)
            } else {
                "-".into()
            },
        ),
        (
            "Number of events:",
            format!(
                "{}{}",
                journal::format_number(state.store.events.len() as u64),
                if state.store.history_done {
                    ""
                } else {
                    " (still loading)"
                }
            ),
        ),
    ];
    if let (Some(first), Some(last)) = (state.store.events.first(), state.store.events.last()) {
        let lo = first.rt_usec.min(last.rt_usec);
        let hi = first.rt_usec.max(last.rt_usec);
        rows.push((
            "Time span:",
            format!("{} - {}", journal::format_time(lo), journal::format_time(hi)),
        ));
    }
    if !matches!(spec.kind, LogKind::Setup | LogKind::Crashes) {
        rows.push(("Maximum log size:", journal::journald_max_use()));
        rows.push((
            "When full:",
            "Overwrite events as needed (oldest events first, by journald)".into(),
        ));
    }

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut hover_close = false;

    let close_r = Rect::new(
        w as i32 - spx(98, sc),
        h as i32 - spx(40, sc),
        spx(84, sc),
        spx(28, sc),
    );

    let draw = |surf: &mut ShmSurface, text: &mut TextEngine, hov: bool| {
        surf.clear(pal.chrome);
        let pad = spx(14, sc);
        let pane = Rect::new(pad, pad, w as i32 - pad * 2, h as i32 - spx(64, sc));
        draw_card(surf, pane.x, pane.y, pane.w, pane.h, sc, &pal.tok);

        let rh = spx(24, sc);
        let kw = spx(136, sc);
        let mut ry = pane.y + spx(12, sc);
        for (k, v) in &rows {
            draw_text_vc(
                surf,
                text,
                k,
                pane.x + spx(12, sc),
                ry,
                rh,
                pane.x + spx(12, sc) + kw,
                UI_LPX,
                sc,
                FontRole::UiRegular,
                pal.dim,
            );
            draw_text_vc(
                surf,
                text,
                v,
                pane.x + spx(18, sc) + kw,
                ry,
                rh,
                pane.x + pane.w - spx(12, sc),
                UI_LPX,
                sc,
                FontRole::UiRegular,
                pal.text,
            );
            ry += rh;
        }
        // Enable logging checked (read-only)
        let cbs = spx(13, sc);
        let cby = ry + spx(8, sc);
        icons::draw_checkbox(surf, pane.x + spx(12, sc), cby, cbs, true, sc, &pal);
        draw_text_vc(
            surf,
            text,
            "Enable logging",
            pane.x + spx(32, sc),
            cby - spx(2, sc),
            spx(18, sc),
            pane.x + pane.w - spx(12, sc),
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.disabled,
        );

        draw_btn(surf, text, close_r, "Close", sc, &pal, true, hov);
    };

    draw(&mut surf, text, hover_close);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    'modal: loop {
        let mut need_paint = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::Expose(_) => need_paint = true,
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'modal;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let h = close_r.contains(m.event_x as i32, m.event_y as i32);
                    if h != hover_close {
                        hover_close = h;
                        need_paint = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    if close_r.contains(b.event_x as i32, b.event_y as i32) {
                        break 'modal;
                    }
                }
                Event::KeyPress(k) => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if ks == XK_ESCAPE || ks == XK_RETURN || ks == XK_SPACE {
                        break 'modal;
                    }
                }
                _ => {}
            }
        }
        if need_paint {
            draw(&mut surf, text, hover_close);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        // A frame's `present()` syncs, which can pull new events into the client queue:
        // drain again before blocking on the socket.
        if !need_paint {
            wait_x(conn, MODAL_IDLE_WAIT_MS);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    repaint_parent();
}

/// Show Event Properties modal (Enter / Double-click / Actions > Event Properties).
/// Supports Copy, Prev (▲), Next (▼), General/Details tab switching.
pub fn show_event_properties(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    state: &mut AppState,
    text: &mut TextEngine,
    on_copy: &mut dyn FnMut(String),
    repaint_parent: &mut dyn FnMut(),
) {
    if state.current_event_idx().is_none() {
        return;
    }
    let sc = state.scale;
    let pal = Palette::for_mode(state.light, &state.accent_hex);
    let w = spx(660, sc) as u32;
    let h = spx(540, sc) as u32;
    let init_title = {
        let Some(idx) = state.current_event_idx() else { return };
        format!(
            "Event Properties - Event {}, {}",
            state.store.events[idx].eid,
            state.store.source(idx)
        )
    };
    let Some(win) = create_centered_modal(conn, screen_num, parent, &init_title, w, h) else {
        return;
    };

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut tab = DetailsTab::General;
    let mut dview = DetailsView::Friendly;
    let mut hover_id: Option<&'static str> = None;

    let btn_y = h as i32 - spx(42, sc);
    let btn_h = spx(28, sc);
    let copy_r = Rect::new(spx(14, sc), btn_y, spx(86, sc), btn_h);
    let close_r = Rect::new(w as i32 - spx(98, sc), btn_y, spx(84, sc), btn_h);
    let down_r = Rect::new(close_r.x - spx(42, sc), btn_y, spx(34, sc), btn_h);
    let up_r = Rect::new(down_r.x - spx(40, sc), btn_y, spx(34, sc), btn_h);

    let tab_y = spx(12, sc);
    let tab_h = spx(28, sc);
    let gen_w = text.measure_width("General", UI_LPX, sc, FontRole::UiBold) + spx(28, sc);
    let det_w = text.measure_width("Details", UI_LPX, sc, FontRole::UiBold) + spx(28, sc);
    let tab_gen_r = Rect::new(spx(16, sc), tab_y + spx(2, sc), gen_w, tab_h - spx(4, sc));
    let tab_det_r = Rect::new(tab_gen_r.x + tab_gen_r.w + spx(4, sc), tab_y + spx(2, sc), det_w, tab_h - spx(4, sc));

    let draw = |surf: &mut ShmSurface,
                text: &mut TextEngine,
                state: &AppState,
                tab: DetailsTab,
                dview: DetailsView,
                hov: Option<&'static str>| {
        let px1 = spx(1, sc).max(1);
        surf.clear(pal.chrome);

        // Segmented pill tab strip
        let seg_r = Rect::new(
            spx(14, sc),
            tab_y,
            gen_w + det_w + spx(8, sc),
            tab_h,
        );
        let seg_rad = ModernTokens::radius_px(pal.tok.r_pill, seg_r.w, seg_r.h, sc);
        fill_rounded_rect(surf, seg_r.x, seg_r.y, seg_r.w, seg_r.h, seg_rad, pal.panel);
        stroke_rounded_rect(surf, seg_r.x, seg_r.y, seg_r.w, seg_r.h, seg_rad, px1, pal.border);

        for (t, r, lbl) in [
            (DetailsTab::General, tab_gen_r, "General"),
            (DetailsTab::Details, tab_det_r, "Details"),
        ] {
            let sel = tab == t;
            let tr_rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, sc);
            if sel {
                fill_rounded_rect(surf, r.x, r.y, r.w, r.h, tr_rad, pal.sel);
                stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, tr_rad, px1, pal.accent);
            }
            let role = if sel { FontRole::UiBold } else { FontRole::UiRegular };
            let tw = text.measure_width(lbl, UI_LPX, sc, role);
            draw_text_vc(
                surf,
                text,
                lbl,
                r.x + (r.w - tw) / 2,
                r.y,
                r.h,
                r.x + r.w - spx(4, sc),
                UI_LPX,
                sc,
                role,
                if sel { pal.text } else { pal.dim },
            );
        }

        let pane_r = Rect::new(
            spx(14, sc),
            tab_y + tab_h + spx(10, sc),
            w as i32 - spx(28, sc),
            btn_y - (tab_y + tab_h + spx(10, sc)) - spx(12, sc),
        );
        draw_card(surf, pane_r.x, pane_r.y, pane_r.w, pane_r.h, sc, &pal.tok);

        if let Some(idx) = state.current_event_idx() {
            let pad = spx(10, sc);
            let inner = Rect::new(
                pane_r.x + pad,
                pane_r.y + pad,
                pane_r.w - pad * 2,
                pane_r.h - pad * 2,
            );
            let log_name = state
                .current_spec()
                .map(|s| s.name.clone())
                .unwrap_or_else(|| "System".into());
            let log_kind = state
                .current_spec()
                .map(|s| s.kind)
                .unwrap_or(LogKind::System);
            let ev = &state.store.events[idx];

            if tab == DetailsTab::General {
                let msg_h = (inner.h / 2).max(spx(110, sc));
                let msg_r = Rect::new(inner.x, inner.y, inner.w, msg_h);
                let in_rad = ModernTokens::radius_px(pal.tok.r_input, msg_r.w, msg_r.h, sc);
                fill_rounded_rect(surf, msg_r.x, msg_r.y, msg_r.w, msg_r.h, in_rad, pal.panel);
                stroke_rounded_rect(surf, msg_r.x, msg_r.y, msg_r.w, msg_r.h, in_rad, px1, pal.border);
                let line_h = spx(18, sc);
                let mut ly = msg_r.y + spx(8, sc);
                let wrapped = crate::ui::wrap_text_lines(
                    text,
                    &ev.message,
                    msg_r.w - spx(18, sc),
                    MONO_LPX,
                    sc,
                    FontRole::Mono,
                );
                for ln in &wrapped {
                    if ly + line_h > msg_r.y + msg_r.h - spx(6, sc) {
                        break;
                    }
                    draw_text_vc(
                        surf,
                        text,
                        ln,
                        msg_r.x + spx(10, sc),
                        ly,
                        line_h,
                        msg_r.x + msg_r.w - spx(10, sc),
                        MONO_LPX,
                        sc,
                        FontRole::Mono,
                        pal.text,
                    );
                    ly += line_h;
                }
                let gy = msg_r.y + msg_r.h + spx(10, sc);
                let rh = spx(20, sc);
                let half = inner.w / 2;
                let left = [
                    ("Log Name:", log_name),
                    ("Source:", state.store.source(idx).to_string()),
                    ("Event ID:", ev.eid.to_string()),
                    ("Level:", state.store.level_full_str(idx)),
                    ("User:", journal::user_name(ev.uid)),
                    ("Process:", state.store.process_str(idx)),
                    ("Unit:", state.store.unit(idx).to_string()),
                ];
                let right = [
                    ("Logged:", journal::format_time(ev.rt_usec)),
                    ("Task Category:", journal::category_name(ev.cat).to_string()),
                    ("Keywords:", state.store.keywords_str(idx, log_kind)),
                    ("Computer:", state.store.host_display(idx)),
                    ("Boot:", state.store.boot(idx).chars().take(12).collect()),
                    ("Message ID:", ev.message_id.clone()),
                ];
                for (r, (k, v)) in left.iter().enumerate() {
                    let y = gy + (r as i32) * rh;
                    if y + rh > inner.y + inner.h {
                        break;
                    }
                    draw_text_vc(surf, text, k, inner.x, y, rh, inner.x + spx(80, sc), UI_LPX, sc, FontRole::UiRegular, pal.dim);
                    draw_text_vc(surf, text, v, inner.x + spx(84, sc), y, rh, inner.x + half - spx(8, sc), UI_LPX, sc, FontRole::UiRegular, pal.text);
                }
                for (r, (k, v)) in right.iter().enumerate() {
                    let y = gy + (r as i32) * rh;
                    if y + rh > inner.y + inner.h {
                        break;
                    }
                    let rx = inner.x + half;
                    draw_text_vc(surf, text, k, rx, y, rh, rx + spx(102, sc), UI_LPX, sc, FontRole::UiRegular, pal.dim);
                    draw_text_vc(surf, text, v, rx + spx(106, sc), y, rh, inner.x + inner.w, UI_LPX, sc, FontRole::UiRegular, pal.text);
                }
            } else {
                let raw = state.store.format_raw_fields(idx);
                let box_r = Rect::new(inner.x, inner.y, inner.w, inner.h);
                let in_rad = ModernTokens::radius_px(pal.tok.r_input, box_r.w, box_r.h, sc);
                fill_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, in_rad, pal.panel);
                stroke_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, in_rad, px1, pal.border);
                let line_h = spx(18, sc);
                let mut ly = box_r.y + spx(8, sc);
                let role = if dview == DetailsView::Text {
                    FontRole::Mono
                } else {
                    FontRole::UiRegular
                };
                let lpx = if dview == DetailsView::Text { MONO_LPX } else { UI_LPX };
                for ln in raw.lines() {
                    if ly + line_h > box_r.y + box_r.h - spx(6, sc) {
                        break;
                    }
                    draw_text_vc(surf, text, ln, box_r.x + spx(10, sc), ly, line_h, box_r.x + box_r.w - spx(10, sc), lpx, sc, role, pal.text);
                    ly += line_h;
                }
            }
        }

        draw_btn(surf, text, copy_r, "Copy", sc, &pal, false, hov == Some("copy"));
        draw_btn(surf, text, up_r, "▲", sc, &pal, false, hov == Some("up"));
        draw_btn(surf, text, down_r, "▼", sc, &pal, false, hov == Some("down"));
        draw_btn(surf, text, close_r, "Close", sc, &pal, true, hov == Some("close"));
    };

    draw(&mut surf, text, state, tab, dview, hover_id);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    'modal: loop {
        let mut need_paint = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::Expose(_) => need_paint = true,
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'modal;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if copy_r.contains(mx, my) {
                        Some("copy")
                    } else if up_r.contains(mx, my) {
                        Some("up")
                    } else if down_r.contains(mx, my) {
                        Some("down")
                    } else if close_r.contains(mx, my) {
                        Some("close")
                    } else {
                        None
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_paint = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if close_r.contains(mx, my) {
                        break 'modal;
                    } else if copy_r.contains(mx, my) {
                        if let Some(idx) = state.current_event_idx() {
                            let name = state.current_spec().map(|s| s.name.clone()).unwrap_or_default();
                            let kind = state.current_spec().map(|s| s.kind).unwrap_or(LogKind::System);
                            on_copy(state.store.format_details_text(idx, &name, kind));
                        }
                    } else if up_r.contains(mx, my) {
                        state.move_selection(-1);
                        repaint_parent();
                        if let Some(idx) = state.current_event_idx() {
                            let t = format!(
                                "Event Properties - Event {}, {}",
                                state.store.events[idx].eid,
                                state.store.source(idx)
                            );
                            window_geom::set_window_title(conn, win.window, &t);
                        }
                        need_paint = true;
                    } else if down_r.contains(mx, my) {
                        state.move_selection(1);
                        repaint_parent();
                        if let Some(idx) = state.current_event_idx() {
                            let t = format!(
                                "Event Properties - Event {}, {}",
                                state.store.events[idx].eid,
                                state.store.source(idx)
                            );
                            window_geom::set_window_title(conn, win.window, &t);
                        }
                        need_paint = true;
                    } else if tab_gen_r.contains(mx, my) {
                        tab = DetailsTab::General;
                        need_paint = true;
                    } else if tab_det_r.contains(mx, my) {
                        tab = DetailsTab::Details;
                        dview = DetailsView::Text;
                        need_paint = true;
                    }
                }
                Event::KeyPress(k) => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if ks == XK_ESCAPE {
                        break 'modal;
                    } else if ks == XK_UP {
                        state.move_selection(-1);
                        repaint_parent();
                        need_paint = true;
                    } else if ks == XK_DOWN {
                        state.move_selection(1);
                        repaint_parent();
                        need_paint = true;
                    }
                }
                _ => {}
            }
        }
        if need_paint {
            draw(&mut surf, text, state, tab, dview, hover_id);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        // A frame's `present()` syncs, which can pull new events into the client queue:
        // drain again before blocking on the socket.
        if !need_paint {
            wait_x(conn, MODAL_IDLE_WAIT_MS);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    repaint_parent();
}

/// Show Filter Current Log modal (`Ctrl+L` / Actions > Filter Current Log...).
pub fn show_filter_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    state: &AppState,
    text: &mut TextEngine,
    repaint_parent: &mut dyn FnMut(),
) -> Option<FilterState> {
    let sc = state.scale;
    let pal = Palette::for_mode(state.light, &state.accent_hex);
    let w = spx(500, sc) as u32;
    let h = spx(370, sc) as u32;
    let Some(win) = create_centered_modal(conn, screen_num, parent, "Filter Current Log", w, h)
    else {
        return None;
    };

    let mut flt = state.filter.clone();
    let mut range_idx = TimeRange::PRESETS
        .iter()
        .position(|&r| r == flt.time_range)
        .unwrap_or(0);
    let mut focus_field = 0u8; // 0 = Event IDs, 1 = Keywords
    let mut err_msg: Option<String> = None;
    let mut hover_btn: Option<&'static str> = None;

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let pad = spx(14, sc);
    let range_r = Rect::new(spx(116, sc), spx(24, sc), w as i32 - spx(144, sc), spx(28, sc));
    let cb_rects = [
        (CRITICAL, Rect::new(spx(116, sc), spx(64, sc), spx(124, sc), spx(24, sc)), "Critical"),
        (ERROR, Rect::new(spx(116, sc), spx(92, sc), spx(124, sc), spx(24, sc)), "Error"),
        (WARNING, Rect::new(spx(254, sc), spx(64, sc), spx(124, sc), spx(24, sc)), "Warning"),
        (INFORMATION, Rect::new(spx(254, sc), spx(92, sc), spx(146, sc), spx(24, sc)), "Information"),
    ];
    let ids_r = Rect::new(pad, spx(168, sc), w as i32 - pad * 2, spx(28, sc));
    let kw_r = Rect::new(spx(116, sc), spx(210, sc), w as i32 - spx(144, sc), spx(28, sc));

    let btn_y = h as i32 - spx(42, sc);
    let btn_h = spx(28, sc);
    let cancel_r = Rect::new(w as i32 - spx(98, sc), btn_y, spx(84, sc), btn_h);
    let ok_r = Rect::new(cancel_r.x - spx(92, sc), btn_y, spx(84, sc), btn_h);
    let clear_r = Rect::new(pad, btn_y, spx(84, sc), btn_h);

    let draw = |surf: &mut ShmSurface,
                text: &mut TextEngine,
                flt: &FilterState,
                range_idx: usize,
                focus_field: u8,
                err_msg: &Option<String>,
                hov: Option<&'static str>| {
        let px1 = spx(1, sc).max(1);
        surf.clear(pal.chrome);
        let pane = Rect::new(pad, pad, w as i32 - pad * 2, btn_y - pad - spx(12, sc));
        draw_card(surf, pane.x, pane.y, pane.w, pane.h, sc, &pal.tok);

        let in_rad = ModernTokens::radius_px(pal.tok.r_input, range_r.w, range_r.h, sc);

        // Logged: time range cycle button
        draw_text_vc(surf, text, "Logged:", pad + spx(12, sc), range_r.y, range_r.h, spx(112, sc), UI_LPX, sc, FontRole::UiRegular, pal.dim);
        fill_rounded_rect(surf, range_r.x, range_r.y, range_r.w, range_r.h, in_rad, pal.field);
        stroke_rounded_rect(surf, range_r.x, range_r.y, range_r.w, range_r.h, in_rad, px1, pal.field_border);
        let rlbl = TimeRange::PRESETS[range_idx].label();
        draw_text_vc(surf, text, &rlbl, range_r.x + spx(10, sc), range_r.y, range_r.h, range_r.x + range_r.w - spx(24, sc), UI_LPX, sc, FontRole::UiRegular, pal.text);
        icons::draw_chevron_down(surf, (range_r.x + range_r.w - spx(12, sc)) as f32, (range_r.y + range_r.h / 2) as f32, sc * 0.85, pal.chevron);

        // Event levels
        draw_text_vc(surf, text, "Event level:", pad + spx(12, sc), spx(64, sc), spx(24, sc), spx(112, sc), UI_LPX, sc, FontRole::UiRegular, pal.dim);
        let cbs = spx(14, sc);
        let ico_s = spx(14, sc);
        for &(lvl, r, lbl) in &cb_rects {
            icons::draw_checkbox(surf, r.x, r.y + (r.h - cbs) / 2, cbs, flt.level_enabled(lvl), sc, &pal);
            icons::draw_level_icon(surf, lvl, r.x + cbs + spx(6, sc), r.y + (r.h - ico_s) / 2, ico_s);
            draw_text_vc(surf, text, lbl, r.x + cbs + ico_s + spx(11, sc), r.y, r.h, r.x + r.w, UI_LPX, sc, FontRole::UiRegular, pal.text);
        }

        // Divider
        surf.fill_rect(pane.x + spx(12, sc), spx(124, sc), pane.w - spx(24, sc), px1, pal.line);

        // Event IDs
        draw_text_vc(
            surf,
            text,
            "Includes/Excludes Event IDs (e.g. 1,3,5-99,-76):",
            pad + spx(12, sc),
            spx(136, sc),
            spx(22, sc),
            w as i32 - pad * 2,
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
        let ids_box = Rect::new(ids_r.x + spx(12, sc), ids_r.y, ids_r.w - spx(24, sc), ids_r.h);
        let ids_rad = ModernTokens::radius_px(pal.tok.r_input, ids_box.w, ids_box.h, sc);
        fill_rounded_rect(surf, ids_box.x, ids_box.y, ids_box.w, ids_box.h, ids_rad, pal.field);
        stroke_rounded_rect(surf, ids_box.x, ids_box.y, ids_box.w, ids_box.h, ids_rad, px1, if focus_field == 0 { pal.accent } else { pal.field_border });
        let id_disp = if flt.ids_text.is_empty() { "<All Event IDs>" } else { &flt.ids_text };
        draw_text_vc(
            surf,
            text,
            id_disp,
            ids_box.x + spx(10, sc),
            ids_box.y,
            ids_box.h,
            ids_box.x + ids_box.w - spx(10, sc),
            UI_LPX,
            sc,
            FontRole::UiRegular,
            if flt.ids_text.is_empty() { pal.placeholder } else { pal.text },
        );

        // Keywords / Search
        draw_text_vc(surf, text, "Keywords:", pad + spx(12, sc), kw_r.y, kw_r.h, spx(112, sc), UI_LPX, sc, FontRole::UiRegular, pal.dim);
        let kw_rad = ModernTokens::radius_px(pal.tok.r_input, kw_r.w, kw_r.h, sc);
        fill_rounded_rect(surf, kw_r.x, kw_r.y, kw_r.w, kw_r.h, kw_rad, pal.field);
        stroke_rounded_rect(surf, kw_r.x, kw_r.y, kw_r.w, kw_r.h, kw_rad, px1, if focus_field == 1 { pal.accent } else { pal.field_border });
        let kw_disp = if flt.search.is_empty() { "Words that must appear in the message" } else { &flt.search };
        draw_text_vc(
            surf,
            text,
            kw_disp,
            kw_r.x + spx(10, sc),
            kw_r.y,
            kw_r.h,
            kw_r.x + kw_r.w - spx(10, sc),
            UI_LPX,
            sc,
            FontRole::UiRegular,
            if flt.search.is_empty() { pal.placeholder } else { pal.text },
        );

        if let Some(ref e) = err_msg {
            draw_text_vc(surf, text, e, pad + spx(12, sc), spx(248, sc), spx(22, sc), w as i32 - pad * 2, UI_LPX, sc, FontRole::UiRegular, pal.tok.danger);
        }

        draw_btn(surf, text, clear_r, "Clear", sc, &pal, false, hov == Some("clear"));
        draw_btn(surf, text, ok_r, "OK", sc, &pal, true, hov == Some("ok"));
        draw_btn(surf, text, cancel_r, "Cancel", sc, &pal, false, hov == Some("cancel"));
    };

    draw(&mut surf, text, &flt, range_idx, focus_field, &err_msg, hover_btn);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut accepted = false;
    'modal: loop {
        let mut need_paint = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::Expose(_) => need_paint = true,
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'modal;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if clear_r.contains(mx, my) {
                        Some("clear")
                    } else if ok_r.contains(mx, my) {
                        Some("ok")
                    } else if cancel_r.contains(mx, my) {
                        Some("cancel")
                    } else {
                        None
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        need_paint = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if cancel_r.contains(mx, my) {
                        break 'modal;
                    } else if ok_r.contains(mx, my) {
                        if !flt.ids_text.trim().is_empty() && journal::parse_ids(&flt.ids_text).is_err() {
                            err_msg = Some("Invalid Event ID list (use e.g. 1,3,5-99,-76).".into());
                            need_paint = true;
                        } else {
                            flt.time_range = TimeRange::PRESETS[range_idx];
                            accepted = true;
                            break 'modal;
                        }
                    } else if clear_r.contains(mx, my) {
                        flt.clear();
                        range_idx = 0;
                        err_msg = None;
                        need_paint = true;
                    } else if range_r.contains(mx, my) {
                        range_idx = (range_idx + 1) % TimeRange::PRESETS.len();
                        need_paint = true;
                    } else if ids_r.contains(mx, my) {
                        focus_field = 0;
                        need_paint = true;
                    } else if kw_r.contains(mx, my) {
                        focus_field = 1;
                        need_paint = true;
                    } else {
                        for &(lvl, r, _) in &cb_rects {
                            if r.contains(mx, my) {
                                flt.toggle_level(lvl);
                                need_paint = true;
                                break;
                            }
                        }
                    }
                }
                Event::KeyPress(k) => {
                    let shift = (u16::from(k.state) & 1) != 0;
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break 'modal;
                    } else if ks == XK_RETURN {
                        if !flt.ids_text.trim().is_empty() && journal::parse_ids(&flt.ids_text).is_err() {
                            err_msg = Some("Invalid Event ID list (use e.g. 1,3,5-99,-76).".into());
                            need_paint = true;
                        } else {
                            flt.time_range = TimeRange::PRESETS[range_idx];
                            accepted = true;
                            break 'modal;
                        }
                    } else if ks == XK_TAB {
                        focus_field = 1 - focus_field;
                        need_paint = true;
                    } else if ks == XK_BACKSPACE {
                        if focus_field == 0 {
                            flt.ids_text.pop();
                        } else {
                            flt.search.pop();
                        }
                        err_msg = None;
                        need_paint = true;
                    } else if let Some(ch) = field_char(conn, &k, ks, focus_field != 0) {
                        if focus_field == 0 {
                            flt.ids_text.push(ch);
                        } else {
                            flt.search.push(ch);
                        }
                        err_msg = None;
                        need_paint = true;
                    }
                }
                _ => {}
            }
        }
        if need_paint {
            draw(&mut surf, text, &flt, range_idx, focus_field, &err_msg, hover_btn);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        // A frame's `present()` syncs, which can pull new events into the client queue:
        // drain again before blocking on the socket.
        if !need_paint {
            wait_x(conn, MODAL_IDLE_WAIT_MS);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    repaint_parent();

    if accepted { Some(flt) } else { None }
}

/// Output of the Create Custom View modal.
#[derive(Debug, Clone)]
pub struct CustomViewInput {
    pub name: String,
    pub units_text: String,
    pub filter: FilterState,
}

/// Show Create Custom View modal (Name, Time Range, Event Levels, Units, Event IDs, Search).
#[allow(clippy::too_many_arguments)]
pub fn show_custom_view_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    state: &AppState,
    text: &mut TextEngine,
    default_name: &str,
    default_units: &str,
    repaint_parent: &mut dyn FnMut(),
) -> Option<CustomViewInput> {
    let sc = state.scale;
    let pal = Palette::for_mode(state.light, &state.accent_hex);
    let w = spx(540, sc) as u32;
    let h = spx(470, sc) as u32;
    let Some(win) = create_centered_modal(conn, screen_num, parent, "Create Custom View", w, h)
    else {
        return None;
    };

    let mut name = default_name.to_string();
    let mut units_text = default_units.to_string();
    let mut flt = state.filter.clone();
    let mut range_idx = TimeRange::PRESETS
        .iter()
        .position(|&r| r == flt.time_range)
        .unwrap_or(0);
    // 0 = Name, 1 = Units, 2 = Event IDs, 3 = Search/Keywords
    let mut focus_field = 0u8;
    let mut err_msg: Option<String> = None;
    let mut hover_btn: Option<&'static str> = None;

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let pad = spx(14, sc);
    let lbl_w = spx(118, sc);
    let fld_x = lbl_w + spx(8, sc);
    let fld_w = w as i32 - fld_x - pad - spx(12, sc);
    let fh = spx(28, sc);

    let name_r = Rect::new(fld_x, spx(24, sc), fld_w, fh);
    let range_r = Rect::new(fld_x, spx(62, sc), fld_w, fh);
    let cb_rects = [
        (CRITICAL, Rect::new(fld_x, spx(102, sc), spx(132, sc), spx(24, sc)), "Critical"),
        (ERROR, Rect::new(fld_x, spx(130, sc), spx(132, sc), spx(24, sc)), "Error"),
        (WARNING, Rect::new(fld_x + spx(144, sc), spx(102, sc), spx(132, sc), spx(24, sc)), "Warning"),
        (INFORMATION, Rect::new(fld_x + spx(144, sc), spx(130, sc), spx(150, sc), spx(24, sc)), "Information"),
    ];
    let units_r = Rect::new(pad + spx(12, sc), spx(198, sc), w as i32 - (pad + spx(12, sc)) * 2, fh);
    let ids_r = Rect::new(pad + spx(12, sc), spx(260, sc), w as i32 - (pad + spx(12, sc)) * 2, fh);
    let kw_r = Rect::new(pad + spx(12, sc), spx(322, sc), w as i32 - (pad + spx(12, sc)) * 2, fh);

    let btn_y = h as i32 - spx(42, sc);
    let btn_h = spx(28, sc);
    let cancel_r = Rect::new(w as i32 - spx(98, sc), btn_y, spx(84, sc), btn_h);
    let ok_r = Rect::new(cancel_r.x - spx(92, sc), btn_y, spx(84, sc), btn_h);

    let draw_input = |surf: &mut ShmSurface,
                      text: &mut TextEngine,
                      r: Rect,
                      val: &str,
                      placeholder: &str,
                      focused: bool| {
        let px1 = spx(1, sc).max(1);
        let rad = ModernTokens::radius_px(pal.tok.r_input, r.w, r.h, sc);
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.field);
        stroke_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            px1,
            if focused { pal.accent } else { pal.field_border },
        );
        let disp = if val.is_empty() { placeholder } else { val };
        draw_text_vc(
            surf,
            text,
            disp,
            r.x + spx(10, sc),
            r.y,
            r.h,
            r.x + r.w - spx(10, sc),
            UI_LPX,
            sc,
            FontRole::UiRegular,
            if val.is_empty() { pal.placeholder } else { pal.text },
        );
    };

    let draw = |surf: &mut ShmSurface,
                text: &mut TextEngine,
                name: &str,
                units_text: &str,
                flt: &FilterState,
                range_idx: usize,
                focus_field: u8,
                err_msg: &Option<String>,
                hov: Option<&'static str>| {
        let px1 = spx(1, sc).max(1);
        surf.clear(pal.chrome);
        let pane = Rect::new(pad, pad, w as i32 - pad * 2, btn_y - pad - spx(12, sc));
        draw_card(surf, pane.x, pane.y, pane.w, pane.h, sc, &pal.tok);

        // Name
        draw_text_vc(surf, text, "Name:", pad + spx(12, sc), name_r.y, name_r.h, lbl_w, UI_LPX, sc, FontRole::UiRegular, pal.dim);
        draw_input(surf, text, name_r, name, "Custom View Name", focus_field == 0);

        // Logged: time range
        draw_text_vc(surf, text, "Logged:", pad + spx(12, sc), range_r.y, range_r.h, lbl_w, UI_LPX, sc, FontRole::UiRegular, pal.dim);
        let in_rad = ModernTokens::radius_px(pal.tok.r_input, range_r.w, range_r.h, sc);
        fill_rounded_rect(surf, range_r.x, range_r.y, range_r.w, range_r.h, in_rad, pal.field);
        stroke_rounded_rect(surf, range_r.x, range_r.y, range_r.w, range_r.h, in_rad, px1, pal.field_border);
        let rlbl = TimeRange::PRESETS[range_idx].label();
        draw_text_vc(surf, text, &rlbl, range_r.x + spx(10, sc), range_r.y, range_r.h, range_r.x + range_r.w - spx(24, sc), UI_LPX, sc, FontRole::UiRegular, pal.text);
        icons::draw_chevron_down(surf, (range_r.x + range_r.w - spx(12, sc)) as f32, (range_r.y + range_r.h / 2) as f32, sc * 0.85, pal.chevron);

        // Event levels
        draw_text_vc(surf, text, "Event level:", pad + spx(12, sc), spx(102, sc), spx(24, sc), lbl_w, UI_LPX, sc, FontRole::UiRegular, pal.dim);
        let cbs = spx(14, sc);
        let ico_s = spx(14, sc);
        for &(lvl, r, lbl) in &cb_rects {
            icons::draw_checkbox(surf, r.x, r.y + (r.h - cbs) / 2, cbs, flt.level_enabled(lvl), sc, &pal);
            icons::draw_level_icon(surf, lvl, r.x + cbs + spx(6, sc), r.y + (r.h - ico_s) / 2, ico_s);
            draw_text_vc(surf, text, lbl, r.x + cbs + ico_s + spx(11, sc), r.y, r.h, r.x + r.w, UI_LPX, sc, FontRole::UiRegular, pal.text);
        }

        // Divider
        surf.fill_rect(pane.x + spx(12, sc), spx(164, sc), pane.w - spx(24, sc), px1, pal.line);

        // Units
        draw_text_vc(
            surf,
            text,
            "Units (optional, comma-separated, e.g. sshd.service, docker.service):",
            pad + spx(12, sc),
            spx(174, sc),
            spx(20, sc),
            w as i32 - pad * 2,
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
        draw_input(surf, text, units_r, units_text, "<Use current log>", focus_field == 1);

        // Event IDs
        draw_text_vc(
            surf,
            text,
            "Event IDs (optional, e.g. 1,3,5-99,-76):",
            pad + spx(12, sc),
            spx(236, sc),
            spx(20, sc),
            w as i32 - pad * 2,
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
        draw_input(surf, text, ids_r, &flt.ids_text, "<All Event IDs>", focus_field == 2);

        // Search / Keywords
        draw_text_vc(
            surf,
            text,
            "Keywords / Search text (optional):",
            pad + spx(12, sc),
            spx(298, sc),
            spx(20, sc),
            w as i32 - pad * 2,
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
        draw_input(surf, text, kw_r, &flt.search, "Words that must appear in the message", focus_field == 3);

        if let Some(ref e) = err_msg {
            draw_text_vc(
                surf,
                text,
                e,
                pad + spx(12, sc),
                spx(362, sc),
                spx(22, sc),
                w as i32 - pad * 2,
                UI_LPX,
                sc,
                FontRole::UiRegular,
                pal.tok.danger,
            );
        }

        draw_btn(surf, text, ok_r, "OK", sc, &pal, true, hov == Some("ok"));
        draw_btn(surf, text, cancel_r, "Cancel", sc, &pal, false, hov == Some("cancel"));
    };

    draw(&mut surf, text, &name, &units_text, &flt, range_idx, focus_field, &err_msg, hover_btn);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut accepted = false;
    'modal: loop {
        let mut need_paint = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::Expose(_) => need_paint = true,
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'modal;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if ok_r.contains(mx, my) {
                        Some("ok")
                    } else if cancel_r.contains(mx, my) {
                        Some("cancel")
                    } else {
                        None
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        need_paint = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if cancel_r.contains(mx, my) {
                        break 'modal;
                    } else if ok_r.contains(mx, my) {
                        if name.trim().is_empty() {
                            err_msg = Some("Enter a name for the custom view.".into());
                            focus_field = 0;
                            need_paint = true;
                        } else if !flt.ids_text.trim().is_empty()
                            && journal::parse_ids(&flt.ids_text).is_err()
                        {
                            err_msg = Some("Invalid Event ID list (use e.g. 1,3,5-99,-76).".into());
                            focus_field = 2;
                            need_paint = true;
                        } else {
                            flt.time_range = TimeRange::PRESETS[range_idx];
                            accepted = true;
                            break 'modal;
                        }
                    } else if range_r.contains(mx, my) {
                        range_idx = (range_idx + 1) % TimeRange::PRESETS.len();
                        need_paint = true;
                    } else if name_r.contains(mx, my) {
                        focus_field = 0;
                        need_paint = true;
                    } else if units_r.contains(mx, my) {
                        focus_field = 1;
                        need_paint = true;
                    } else if ids_r.contains(mx, my) {
                        focus_field = 2;
                        need_paint = true;
                    } else if kw_r.contains(mx, my) {
                        focus_field = 3;
                        need_paint = true;
                    } else {
                        for &(lvl, r, _) in &cb_rects {
                            if r.contains(mx, my) {
                                flt.toggle_level(lvl);
                                need_paint = true;
                                break;
                            }
                        }
                    }
                }
                Event::KeyPress(k) => {
                    let shift = (u16::from(k.state) & 1) != 0;
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break 'modal;
                    } else if ks == XK_RETURN {
                        if name.trim().is_empty() {
                            err_msg = Some("Enter a name for the custom view.".into());
                            focus_field = 0;
                            need_paint = true;
                        } else if !flt.ids_text.trim().is_empty()
                            && journal::parse_ids(&flt.ids_text).is_err()
                        {
                            err_msg = Some("Invalid Event ID list (use e.g. 1,3,5-99,-76).".into());
                            focus_field = 2;
                            need_paint = true;
                        } else {
                            flt.time_range = TimeRange::PRESETS[range_idx];
                            accepted = true;
                            break 'modal;
                        }
                    } else if ks == XK_TAB {
                        focus_field = (focus_field + 1) % 4;
                        need_paint = true;
                    } else if ks == XK_BACKSPACE {
                        match focus_field {
                            0 => {
                                name.pop();
                            }
                            1 => {
                                units_text.pop();
                            }
                            2 => {
                                flt.ids_text.pop();
                            }
                            _ => {
                                flt.search.pop();
                            }
                        }
                        err_msg = None;
                        need_paint = true;
                    } else if let Some(ch) =
                        field_char(conn, &k, ks, focus_field == 0 || focus_field == 3)
                    {
                        match focus_field {
                            0 => name.push(ch),
                            1 => units_text.push(ch),
                            2 => flt.ids_text.push(ch),
                            _ => flt.search.push(ch),
                        }
                        err_msg = None;
                        need_paint = true;
                    }
                }
                _ => {}
            }
        }
        if need_paint {
            draw(
                &mut surf,
                text,
                &name,
                &units_text,
                &flt,
                range_idx,
                focus_field,
                &err_msg,
                hover_btn,
            );
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        // A frame's `present()` syncs, which can pull new events into the client queue:
        // drain again before blocking on the socket.
        if !need_paint {
            wait_x(conn, MODAL_IDLE_WAIT_MS);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    repaint_parent();

    if accepted {
        Some(CustomViewInput {
            name: name.trim().to_string(),
            units_text: units_text.trim().to_string(),
            filter: flt,
        })
    } else {
        None
    }
}

/// Fallback inline path prompt modal when `nfua-filedialog`/`zenity`/`kdialog` are unavailable.
#[allow(clippy::too_many_arguments)]
pub fn show_path_input_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    state: &AppState,
    text: &mut TextEngine,
    title: &str,
    prompt: &str,
    initial_path: &str,
    repaint_parent: &mut dyn FnMut(),
) -> Option<String> {
    let sc = state.scale;
    let pal = Palette::for_mode(state.light, &state.accent_hex);
    let w = spx(540, sc) as u32;
    let h = spx(186, sc) as u32;
    let Some(win) = create_centered_modal(conn, screen_num, parent, title, w, h) else {
        return None;
    };

    let mut path_text = initial_path.to_string();
    let mut hover_btn: Option<&'static str> = None;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let pad = spx(14, sc);
    let btn_y = h as i32 - spx(42, sc);
    let btn_h = spx(28, sc);
    let cancel_r = Rect::new(w as i32 - spx(98, sc), btn_y, spx(84, sc), btn_h);
    let ok_r = Rect::new(cancel_r.x - spx(92, sc), btn_y, spx(84, sc), btn_h);
    let fld_r = Rect::new(pad + spx(12, sc), spx(58, sc), w as i32 - (pad + spx(12, sc)) * 2, spx(28, sc));

    let draw = |surf: &mut ShmSurface,
                text: &mut TextEngine,
                val: &str,
                hov: Option<&'static str>| {
        let px1 = spx(1, sc).max(1);
        surf.clear(pal.chrome);
        let pane = Rect::new(pad, pad, w as i32 - pad * 2, btn_y - pad - spx(12, sc));
        draw_card(surf, pane.x, pane.y, pane.w, pane.h, sc, &pal.tok);
        draw_text_vc(
            surf,
            text,
            prompt,
            pad + spx(12, sc),
            spx(28, sc),
            spx(22, sc),
            w as i32 - pad * 2,
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
        let rad = ModernTokens::radius_px(pal.tok.r_input, fld_r.w, fld_r.h, sc);
        fill_rounded_rect(surf, fld_r.x, fld_r.y, fld_r.w, fld_r.h, rad, pal.field);
        stroke_rounded_rect(surf, fld_r.x, fld_r.y, fld_r.w, fld_r.h, rad, px1, pal.accent);
        draw_text_vc(
            surf,
            text,
            val,
            fld_r.x + spx(10, sc),
            fld_r.y,
            fld_r.h,
            fld_r.x + fld_r.w - spx(10, sc),
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.text,
        );
        draw_btn(surf, text, ok_r, "OK", sc, &pal, true, hov == Some("ok"));
        draw_btn(surf, text, cancel_r, "Cancel", sc, &pal, false, hov == Some("cancel"));
    };

    draw(&mut surf, text, &path_text, hover_btn);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut accepted = false;
    'modal: loop {
        let mut need_paint = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::Expose(_) => need_paint = true,
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'modal;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if ok_r.contains(mx, my) {
                        Some("ok")
                    } else if cancel_r.contains(mx, my) {
                        Some("cancel")
                    } else {
                        None
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        need_paint = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if cancel_r.contains(mx, my) {
                        break 'modal;
                    } else if ok_r.contains(mx, my) && !path_text.trim().is_empty() {
                        accepted = true;
                        break 'modal;
                    }
                }
                Event::KeyPress(k) => {
                    let shift = (u16::from(k.state) & 1) != 0;
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break 'modal;
                    } else if ks == XK_RETURN && !path_text.trim().is_empty() {
                        accepted = true;
                        break 'modal;
                    } else if ks == XK_BACKSPACE {
                        path_text.pop();
                        need_paint = true;
                    } else if let Some(ch) = field_char(conn, &k, ks, true) {
                        path_text.push(ch);
                        need_paint = true;
                    }
                }
                _ => {}
            }
        }
        if need_paint {
            draw(&mut surf, text, &path_text, hover_btn);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        // A frame's `present()` syncs, which can pull new events into the client queue:
        // drain again before blocking on the socket.
        if !need_paint {
            wait_x(conn, MODAL_IDLE_WAIT_MS);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    repaint_parent();

    if accepted {
        Some(path_text.trim().to_string())
    } else {
        None
    }
}
