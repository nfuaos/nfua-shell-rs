//! Native zero-flicker X11 modal `Analyze Wait Chain` dialog matching
//! `nfua_resmon/ui/app.py:show_wait_chain`.

use std::collections::HashSet;

use nfua_common_rs::shm_surface::{PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::details::WaitChainInfo;
use crate::graph::draw_text_clipped_vcenter;
use crate::palette::Palette;
use crate::table::{ColDef, Rect, RowDim, SortVal, TableRow, TableState};

pub fn show_wait_chain_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    info: &WaitChainInfo,
    on_host_expose: &mut dyn FnMut(),
) {
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let w = px(820).max(400) as u32;
    let h = px(360).max(240) as u32;
    let screen = &conn.setup().roots[screen_num];
    let (mut x, mut y) = (
        (screen.width_in_pixels as i32 - w as i32) / 2,
        (screen.height_in_pixels as i32 - h as i32) / 2,
    );
    if let Some((px0, py0, pw, ph)) = window_geom::query_outer_geometry(conn, screen.root, parent) {
        x = px0 + (pw as i32 - w as i32) / 2;
        y = py0 + (ph as i32 - h as i32) / 2;
    }
    let (x, y, w, h) = window_geom::clamp_to_workarea(conn, screen_num, x, y, w, h, 400, 240);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w,
        h,
        px(480) as u32,
        px(240) as u32,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    ) else {
        return;
    };
    window_geom::set_window_title(conn, win.window, "Analyze Wait Chain");
    window_geom::set_wm_class(conn, win.window, "nfua-resmon", "nfua-resmon");
    // Transient for parent
    let _ = x11rb::wrapper::ConnectionExt::change_property32(
        conn,
        x11rb::protocol::xproto::PropMode::REPLACE,
        win.window,
        x11rb::protocol::xproto::AtomEnum::WM_TRANSIENT_FOR,
        x11rb::protocol::xproto::AtomEnum::WINDOW,
        &[parent],
    );

    let mut table = TableState::new(
        vec![
            ColDef::new("Thread", false, 160),
            ColDef::new("State", false, 170),
            ColDef::new("Waits in", false, 120),
            ColDef::new("On", false, 200),
            ColDef::new("Other end held by", false, 200),
        ],
        false,
        0,
        false,
    );
    let rows: Vec<TableRow> = info
        .threads
        .iter()
        .map(|th| {
            let holders = th
                .holders
                .iter()
                .map(|(p, n)| format!("{n} ({p})"))
                .collect::<Vec<_>>()
                .join(", ");
            let waits_in = th
                .syscall
                .as_deref()
                .or(if th.wchan.is_empty() { None } else { Some(th.wchan.as_str()) })
                .unwrap_or("")
                .to_string();
            let thread_lbl = format!("{} ({})", th.name, th.tid);
            let on = th.on.clone().unwrap_or_default();
            TableRow {
                key: th.tid.to_string(),
                pid: Some(th.tid),
                start: None,
                cells: vec![
                    thread_lbl.clone(),
                    th.state.clone(),
                    waits_in.clone(),
                    on.clone(),
                    holders.clone(),
                ],
                sort_vals: vec![
                    SortVal::Num(th.tid as f64),
                    SortVal::Text(th.state.to_lowercase()),
                    SortVal::Text(waits_in.to_lowercase()),
                    SortVal::Text(on.to_lowercase()),
                    SortVal::Text(holders.to_lowercase()),
                ],
                dim: RowDim::Normal,
            }
        })
        .collect();
    let empty_ticked = HashSet::new();
    table.set_rows(rows, &empty_ticked);

    let heading = match &info.error {
        Some(err) => err.clone(),
        None => format!("{} (PID {}): {}", info.image, info.pid, info.state),
    };

    let mut cur_w = w;
    let mut cur_h = h;
    let mut hover = (-1, -1);
    let mut surf = ShmSurface::new(conn);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut close_rect = Rect::default();

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 table: &mut TableState,
                 close_rect: &mut Rect,
                 cw: u32,
                 ch: u32,
                 hover: (i32, i32)| {
        surf.ensure_size(conn, cw, ch);
        surf.clear(pal.window);
        let pad = px(10);
        let head_h = px(20);
        let clip_all = Rect { x: 0, y: 0, w: cw as i32, h: ch as i32 }.to_clip();
        draw_text_clipped_vcenter(
            surf,
            text,
            pad,
            pad,
            head_h,
            clip_all,
            &heading,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );

        let btn_w = px(78);
        let btn_h = px(24);
        let btn_y = ch as i32 - pad - btn_h;
        *close_rect = Rect {
            x: cw as i32 - pad - btn_w,
            y: btn_y,
            w: btn_w,
            h: btn_h,
        };

        let notes_h = info.notes.len() as i32 * px(20);
        let tbl_y = pad + head_h + px(6);
        let tbl_h = (btn_y - px(8) - notes_h - tbl_y).max(px(60));
        table.render(
            surf,
            text,
            pal,
            scale,
            Rect {
                x: pad,
                y: tbl_y,
                w: (cw as i32 - 2 * pad).max(40),
                h: tbl_h,
            },
            &empty_ticked,
            true,
            hover,
        );

        let mut ny = tbl_y + tbl_h + px(4);
        for note in &info.notes {
            let elided = text.elide_right(note, cw as i32 - 2 * pad, 11.5, scale, FontRole::UiRegular);
            draw_text_clipped_vcenter(
                surf,
                text,
                pad,
                ny,
                px(18),
                clip_all,
                &elided,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            ny += px(20);
        }

        // Default Close button with 2px accent border
        let btn_bg = if close_rect.contains(hover.0, hover.1) {
            pal.button_hover
        } else {
            pal.button
        };
        surf.fill_rect(close_rect.x, close_rect.y, close_rect.w, close_rect.h, btn_bg);
        surf.stroke_rect(
            close_rect.x,
            close_rect.y,
            close_rect.w,
            close_rect.h,
            px(2).max(2),
            pal.accent,
        );
        let lw = text.measure_width("Close", 12.0, scale, FontRole::UiRegular);
        draw_text_clipped_vcenter(
            surf,
            text,
            close_rect.x + (close_rect.w - lw) / 2,
            close_rect.y,
            close_rect.h,
            close_rect.to_clip(),
            "Close",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );

        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    paint(&mut surf, text, &mut table, &mut close_rect, cur_w, cur_h, hover);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    let mut dirty = false;
    let mut drag: Option<(bool, i32)> = None; // (is_vertical, grab_off)
    loop {
        match conn.wait_for_event() {
            Ok(ev) => {
                match ev {
                    Event::Expose(e) if e.window == win.window => {
                        if e.count == 0 {
                            dirty = true;
                        }
                    }
                    Event::Expose(e) if e.window == parent => {
                        if e.count == 0 {
                            on_host_expose();
                        }
                    }
                    Event::ConfigureNotify(e) if e.window == win.window => {
                        if e.width as u32 != cur_w || e.height as u32 != cur_h {
                            cur_w = e.width as u32;
                            cur_h = e.height as u32;
                            dirty = true;
                        }
                    }
                    Event::ClientMessage(cm) if cm.window == win.window => {
                        if cm.type_ == win.wm_protocols
                            && cm.data.as_data32().first().copied() == Some(win.wm_delete_window)
                        {
                            break;
                        }
                    }
                    Event::MotionNotify(m) if m.event == win.window => {
                        let next = (m.event_x as i32, m.event_y as i32);
                        if let Some((is_v, grab_off)) = drag {
                            if is_v {
                                if let Some(sb) = table.vscroll {
                                    table.scroll_y = sb.drag_scroll(next.1, grab_off);
                                    dirty = true;
                                }
                            } else if let Some(sb) = table.hscroll {
                                table.scroll_x = sb.drag_scroll(next.0, grab_off);
                                dirty = true;
                            }
                            hover = next;
                        } else {
                            let sb_prev = table.vscroll.is_some_and(|s| s.hit_track(hover.0, hover.1))
                                || table.hscroll.is_some_and(|s| s.hit_track(hover.0, hover.1));
                            let sb_next = table.vscroll.is_some_and(|s| s.hit_track(next.0, next.1))
                                || table.hscroll.is_some_and(|s| s.hit_track(next.0, next.1));
                            if close_rect.contains(next.0, next.1)
                                != close_rect.contains(hover.0, hover.1)
                                || sb_prev != sb_next
                            {
                                dirty = true;
                            }
                            hover = next;
                        }
                    }
                    Event::ButtonRelease(br) if br.event == win.window && br.detail == 1 => {
                        if drag.take().is_some() {
                            table.vscroll_dragging = false;
                            table.hscroll_dragging = false;
                            dirty = true;
                        }
                    }
                    Event::ButtonPress(bp) if bp.event == win.window => {
                        let mx = bp.event_x as i32;
                        let my = bp.event_y as i32;
                        if bp.detail == 1 {
                            if close_rect.contains(mx, my) {
                                break;
                            }
                            if let Some((grab_off, jumped)) =
                                table.vscroll.and_then(|sb| sb.on_press(mx, my))
                            {
                                if let Some(ns) = jumped {
                                    table.scroll_y = ns;
                                }
                                table.vscroll_dragging = true;
                                drag = Some((true, grab_off));
                                dirty = true;
                            } else if let Some((grab_off, jumped)) =
                                table.hscroll.and_then(|sb| sb.on_press(mx, my))
                            {
                                if let Some(ns) = jumped {
                                    table.scroll_x = ns;
                                }
                                table.hscroll_dragging = true;
                                drag = Some((false, grab_off));
                                dirty = true;
                            } else if let Some(col) = table.hit_col_header(mx, my) {
                                table.toggle_sort(col, &empty_ticked);
                                dirty = true;
                            } else if let Some((r, _)) = table.hit_body_row(mx, my, scale) {
                                table.select_index(r, scale);
                                dirty = true;
                            }
                        } else if bp.detail == 4 {
                            table.scroll_y = (table.scroll_y - TableState::row_height(scale) * 3).max(0);
                            dirty = true;
                        } else if bp.detail == 5 {
                            table.scroll_y += TableState::row_height(scale) * 3;
                            table.clamp_scroll(scale);
                            dirty = true;
                        }
                    }
                    Event::KeyPress(kp) if kp.event == win.window => {
                        let sym = pkeys.group0_keysym(kp.detail);
                        if sym == XK_ESCAPE || sym == XK_RETURN {
                            break;
                        } else if sym == XK_UP {
                            table.move_selection(-1, scale);
                            dirty = true;
                        } else if sym == XK_DOWN {
                            table.move_selection(1, scale);
                            dirty = true;
                        }
                    }
                    _ => {}
                }
                if dirty {
                    paint(&mut surf, text, &mut table, &mut close_rect, cur_w, cur_h, hover);
                    dirty = false;
                }
            }
            Err(_) => break,
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    on_host_expose();
}
