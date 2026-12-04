//! All System Properties modal & standalone sub-dialogs (zero-flicker MIT-SHM X11):
//! - Environment Variables (`--env`) + New/Edit Variable + PATH List Editor + Sources
//! - Startup and Recovery (`--startup`) + Diff viewer + `RealTimeIsUniversal.reg` writer
//! - Performance Options (`--performance`) + Virtual Memory + CPU Mitigations
//! - User Profiles (`--profiles`)
//! - Computer Name/Domain Changes + DNS Suffix & NetBIOS
//! - Red Warning (typed confirmation + recovery box) & Message dialogs.

use crate::envd::{self, EnvPlan, EnvRow};
use crate::palette::{self, Palette};
use crate::rules::{self, RiskKind};
use crate::sysbus::{self, HelperClient, TimedatedClient};
use crate::sysinfo::{self, ComputerInfo, SwapInfo};
use crate::widgets::{
    bdr_px, draw_button, draw_checkbox, draw_combo_box, draw_group_box, draw_link_button,
    draw_radio, draw_spinbox, draw_tab_widget, draw_table, draw_text_input, draw_wrapped_text,
    measure_wrapped_height, spx, Rect, TableRowData, TableState, TextInputState, MONO_FONT_LPX,
    TITLE_FONT_LPX, UI_FONT_LPX,
};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, KeyButMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_KP_ENTER: u32 = 0xff8d;

pub struct UiCtx<'a> {
    pub conn: &'a RustConnection,
    pub screen_num: usize,
    pub depth: u8,
    pub scale: f32,
    pub text: &'a mut TextEngine,
    pub icons: &'a mut IconLoader,
    pub clip: &'a mut ClipboardManager,
    pub cursors: &'a mut CursorManager,
    pub keys: &'a PhysicalKeys,
    pub pal: Palette,
    pub geom_store: &'a WindowGeomStore,
}

pub fn log_change(kind: &str, user_names: &[String], sys_set: &[String], sys_remove: &[String]) {
    let mut t: libc::time_t = 0;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::time(&mut t);
        libc::localtime_r(&t, &mut tm);
    }
    let stamp = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    let rec = json!({
        "time": stamp,
        "kind": kind,
        "user": user_names,
        "system_set": sys_set,
        "system_remove": sys_remove,
    });
    let dir = paths::app_dir(XdgKind::Data, "sysprop")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Data).join("nfua").join("sysprop"));
    if fs::create_dir_all(&dir).is_ok() {
        let p = dir.join("changes.log");
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{rec}");
        }
    }
}

struct ModalWin<'a> {
    conn: &'a RustConnection,
    win: Window,
    gc: u32,
    wm_delete: u32,
    root: Window,
    w: u32,
    h: u32,
    surf: ShmSurface,
    geom_key: Option<String>,
    scale: f32,
    store: &'a WindowGeomStore,
}

impl<'a> ModalWin<'a> {
    #[allow(clippy::too_many_arguments)]
    fn create(
        ctx: &UiCtx<'a>,
        parent: Option<Window>,
        title: &str,
        logical_w: u32,
        logical_h: u32,
        resizable: bool,
        geom_key: Option<&str>,
    ) -> Result<Self, String> {
        let phys_w = spx(logical_w as i32, ctx.scale).max(200) as u32;
        let phys_h = spx(logical_h as i32, ctx.scale).max(160) as u32;
        let saved = geom_key.and_then(|k| ctx.geom_store.load(k, ctx.scale));
        let (dx, dy, dw, dh) = if let Some(g) = saved {
            (g.x, g.y, g.w, g.h)
        } else if let Some(p) = parent {
            let root = ctx.conn.setup().roots[ctx.screen_num].root;
            if let Some((px, py, pw, ph)) = window_geom::query_outer_geometry(ctx.conn, root, p) {
                (
                    px + (pw as i32 - phys_w as i32) / 2,
                    py + (ph as i32 - phys_h as i32) / 2,
                    phys_w,
                    phys_h,
                )
            } else {
                (160, 100, phys_w, phys_h)
            }
        } else {
            let scr = &ctx.conn.setup().roots[ctx.screen_num];
            (
                (scr.width_in_pixels as i32 - phys_w as i32) / 2,
                (scr.height_in_pixels as i32 - phys_h as i32) / 2,
                phys_w,
                phys_h,
            )
        };
        let min_w = if resizable { phys_w.min(spx(340, ctx.scale) as u32) } else { dw };
        let min_h = if resizable { phys_h.min(spx(240, ctx.scale) as u32) } else { dh };
        let max_sz = if resizable { None } else { Some((dw, dh)) };
        let (x, y, w, h) = window_geom::clamp_to_workarea(ctx.conn, ctx.screen_num, dx, dy, dw, dh, min_w, min_h);
        let mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW;
        let created = window_geom::create_zero_flicker_window(
            ctx.conn,
            ctx.screen_num,
            x,
            y,
            w,
            h,
            min_w,
            min_h,
            max_sz,
            mask,
        )?;
        window_geom::set_window_title(ctx.conn, created.window, title);
        window_geom::set_wm_class(ctx.conn, created.window, "nfua-sysprop", "nfua-sysprop");
        if let Some(p) = parent {
            let _ = ctx.conn.change_property32(
                PropMode::REPLACE,
                created.window,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[p],
            );
        }
        let mut surf = ShmSurface::new(ctx.conn);
        surf.ensure_size(ctx.conn, w, h);
        Ok(Self {
            conn: ctx.conn,
            win: created.window,
            gc: created.gc,
            wm_delete: created.wm_delete_window,
            root: created.root,
            w,
            h,
            surf,
            geom_key: geom_key.map(String::from),
            scale: ctx.scale,
            store: ctx.geom_store,
        })
    }

    fn present(&self, depth: u8) {
        let _ = self.surf.present(self.conn, self.win, self.gc, depth);
    }

    fn map(&self) {
        let _ = self.conn.map_window(self.win);
        let _ = self.conn.flush();
    }

    fn is_delete(&self, ev: &Event) -> bool {
        if let Event::ClientMessage(cm) = ev {
            return cm.window == self.win
                && cm.format == 32
                && cm.data.as_data32()[0] == self.wm_delete;
        }
        false
    }
}

impl Drop for ModalWin<'_> {
    fn drop(&mut self) {
        if let Some(ref key) = self.geom_key {
            if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(self.conn, self.root, self.win) {
                let _ = self
                    .store
                    .save(key, SavedGeom::new(ox, oy, ow, oh, false, self.scale));
            }
        }
        let _ = self.conn.unmap_window(self.win);
        self.surf.release(self.conn);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.sync();
    }
}

fn root_pos_for(conn: &RustConnection, win: Window, local_x: i32, local_y: i32) -> (i32, i32) {
    let root = conn.setup().roots[0].root;
    if let Ok(c) = conn.translate_coordinates(win, root, local_x as i16, local_y as i16) {
        if let Ok(r) = c.reply() {
            return (r.dst_x as i32, r.dst_y as i32);
        }
    }
    (local_x, local_y)
}

// ---------------------------------------------------------------------------
// Message Dialog & Diff Dialog
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub enum MsgIcon {
    Info,
    Warning,
    Error,
}

#[allow(clippy::too_many_arguments)]
pub fn show_message_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    title: &str,
    body: &str,
    detail: Option<&str>,
    icon: MsgIcon,
    buttons: &[(&str, &str)],
    default_key: &str,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) -> Option<String> {
    let w_log = 420u32;
    let body_w = spx(345, ctx.scale);
    let mut h_px = spx(28, ctx.scale)
        + measure_wrapped_height(ctx.text, body, body_w, UI_FONT_LPX, ctx.scale, FontRole::UiRegular);
    if let Some(d) = detail {
        h_px += spx(10, ctx.scale)
            + measure_wrapped_height(ctx.text, d, body_w, UI_FONT_LPX, ctx.scale, FontRole::UiRegular);
    }
    h_px = h_px.max(spx(74, ctx.scale)) + spx(54, ctx.scale);
    let h_log = ((h_px as f32) / ctx.scale).ceil().max(135.0) as u32;

    let Ok(mut dlg) = ModalWin::create(ctx, parent, title, w_log, h_log, false, None) else {
        return None;
    };

    let mut hovered_btn: Option<usize> = None;
    let mut btn_rects: Vec<Rect> = Vec::new();

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 hovered_btn: Option<usize>,
                 btn_rects: &mut Vec<Rect>| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        let strip_h = spx(42, s);
        let body_h = h - strip_h;
        dlg.surf.clear(pal.dialog);
        dlg.surf.fill_rect(0, 0, w, body_h, pal.page);

        let pad = spx(14, s);
        let isz = spx(32, s);
        match icon {
            MsgIcon::Info => palette::draw_info_icon(&mut dlg.surf, pad, pad, isz),
            MsgIcon::Warning => palette::draw_warning_icon(&mut dlg.surf, pad, pad, isz),
            MsgIcon::Error => palette::draw_error_icon(&mut dlg.surf, pad, pad, isz),
        }
        let tx = pad + isz + spx(12, s);
        let tw = (w - tx - pad).max(40);
        let mut cy = pad;
        cy += draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            tx,
            cy,
            tw,
            body,
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text,
        );
        if let Some(d) = detail {
            cy += spx(8, s);
            draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                tx,
                cy,
                tw,
                d,
                UI_FONT_LPX,
                s,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }

        btn_rects.clear();
        let bh = spx(24, s);
        let gap = spx(6, s);
        let mut rx = w - spx(10, s);
        let by = body_h + (strip_h - bh) / 2;
        let mut rects_rev = Vec::new();
        for &(k, lbl) in buttons.iter().rev() {
            let bw = (ctx.text.measure_width(lbl, UI_FONT_LPX, s, FontRole::UiRegular) + spx(20, s))
                .max(spx(75, s));
            rx -= bw;
            rects_rev.push((k, lbl, Rect::new(rx, by, bw, bh)));
            rx -= gap;
        }
        rects_rev.reverse();
        for (i, (k, lbl, r)) in rects_rev.into_iter().enumerate() {
            draw_button(
                &mut dlg.surf,
                ctx.text,
                ctx.icons,
                r,
                lbl,
                s,
                pal,
                true,
                k == default_key,
                hovered_btn == Some(i),
                false,
                false,
            );
            btn_rects.push(r);
        }
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, hovered_btn, &mut btn_rects);
    dlg.map();
    paint(&mut dlg, ctx, hovered_btn, &mut btn_rects);

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else {
            break;
        };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            return None;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, hovered_btn, &mut btn_rects);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let nh = btn_rects.iter().position(|r| r.contains(m.event_x as i32, m.event_y as i32));
                if nh != hovered_btn {
                    hovered_btn = nh;
                    ctx.cursors.set(
                        ctx.conn,
                        dlg.win,
                        if nh.is_some() { CursorKind::Pointer } else { CursorKind::Arrow },
                    );
                    paint(&mut dlg, ctx, hovered_btn, &mut btn_rects);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                if let Some(i) = btn_rects
                    .iter()
                    .position(|r| r.contains(bp.event_x as i32, bp.event_y as i32))
                {
                    return Some(buttons[i].0.to_string());
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    return None;
                }
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    return Some(default_key.to_string());
                }
            }
            Event::SelectionRequest(req) => {
                ctx.clip.handle_selection_request(ctx.conn, &req);
            }
            Event::SelectionClear(cl) => {
                ctx.clip.handle_selection_clear(&cl);
            }
            _ => {}
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn show_diff_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    title: &str,
    intro: &str,
    diff_text: &str,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let Ok(mut dlg) = ModalWin::create(ctx, parent, title, 560, 360, true, None) else {
        return;
    };
    let lines: Vec<String> = if diff_text.trim().is_empty() {
        vec!["(no change)".to_string()]
    } else {
        diff_text.lines().map(String::from).collect()
    };
    let mut scroll = 0usize;
    let mut sb_geom: Option<VScrollbar> = None;
    let mut sb_drag: Option<i32> = None;
    let mut sb_hover = false;
    let mut hover_close = false;
    let mut close_r = Rect::default();

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 scroll: usize,
                 sb_geom: &mut Option<VScrollbar>,
                 sb_dragging: bool,
                 sb_hover: bool,
                 hover_close: bool,
                 close_r: &mut Rect| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);
        let pad = spx(11, s);
        let mut cy = pad;
        cy += draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            pad,
            cy,
            w - pad * 2,
            intro,
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text,
        );
        cy += spx(8, s);
        let strip_h = spx(40, s);
        let box_r = Rect::new(pad, cy, w - pad * 2, (h - strip_h - cy).max(spx(80, s)));
        let b = bdr_px(s);
        dlg.surf.fill_rect(box_r.x, box_r.y, box_r.w, box_r.h, pal.field);
        dlg.surf.stroke_rect(box_r.x, box_r.y, box_r.w, box_r.h, b, pal.field_border);

        let (asc, _desc, lh) = ctx.text.line_metrics(MONO_FONT_LPX, s, FontRole::Mono);
        let step = (lh + spx(2, s)).max(1);
        let inner_h = (box_r.h - spx(9, s)).max(step);
        let vis_lines = (inner_h / step).max(1) as usize;
        let sb_w = spx(14, s);
        *sb_geom = VScrollbar::from_counts(
            box_r.x + box_r.w - b - sb_w,
            box_r.y + b,
            sb_w,
            (box_r.h - b * 2).max(1),
            vis_lines as i32,
            lines.len() as i32,
            scroll as i32,
            spx(20, s),
            (14.0 * s).round() as i32,
        );
        let text_right = if sb_geom.is_some() {
            box_r.x + box_r.w - b - sb_w - spx(6, s)
        } else {
            box_r.x + box_r.w - spx(6, s)
        };
        let mut ly = box_r.y + spx(5, s);
        for ln in lines.iter().skip(scroll) {
            if ly + step > box_r.y + box_r.h - spx(4, s) {
                break;
            }
            let col = if ln.starts_with('+') && !ln.starts_with("+++") {
                pal.diff_add
            } else if ln.starts_with('-') && !ln.starts_with("---") {
                pal.diff_del
            } else {
                pal.mono
            };
            dlg.surf.draw_text(
                ctx.text,
                box_r.x + spx(6, s),
                ly + asc,
                text_right,
                ln,
                MONO_FONT_LPX,
                s,
                FontRole::Mono,
                col,
            );
            ly += step;
        }
        if let Some(sb) = *sb_geom {
            dlg.surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
            let thumb_col = if sb_dragging {
                pal.scroll_handle_active
            } else if sb_hover {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            dlg.surf.fill_rect(
                sb.track_x + b,
                sb.thumb_y,
                (sb.track_w - b * 2).max(1),
                sb.thumb_h,
                thumb_col,
            );
        }

        let bw = spx(75, s);
        let bh = spx(24, s);
        *close_r = Rect::new(w - pad - bw, h - spx(10, s) - bh, bw, bh);
        draw_button(
            &mut dlg.surf,
            ctx.text,
            ctx.icons,
            *close_r,
            "Close",
            s,
            pal,
            true,
            true,
            hover_close,
            false,
            false,
        );
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, scroll, &mut sb_geom, false, sb_hover, hover_close, &mut close_r);
    dlg.map();
    paint(&mut dlg, ctx, scroll, &mut sb_geom, false, sb_hover, hover_close, &mut close_r);

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else { break };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, scroll, &mut sb_geom, sb_drag.is_some(), sb_hover, hover_close, &mut close_r);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::ConfigureNotify(cn) if cn.window == dlg.win => {
                let nw = cn.width as u32;
                let nh = cn.height as u32;
                if (nw, nh) != (dlg.w, dlg.h) {
                    dlg.w = nw;
                    dlg.h = nh;
                    dlg.surf.ensure_size(ctx.conn, nw, nh);
                    paint(&mut dlg, ctx, scroll, &mut sb_geom, sb_drag.is_some(), sb_hover, hover_close, &mut close_r);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (mx, my) = (m.event_x as i32, m.event_y as i32);
                if let (Some(grab), Some(sb)) = (sb_drag, sb_geom) {
                    let ns = sb.drag_scroll(my, grab).max(0) as usize;
                    if ns != scroll {
                        scroll = ns;
                        paint(&mut dlg, ctx, scroll, &mut sb_geom, true, true, hover_close, &mut close_r);
                    }
                    continue;
                }
                let hc = close_r.contains(mx, my);
                let hs = sb_geom.is_some_and(|sb| sb.hit_track(mx, my));
                if hc != hover_close || hs != sb_hover {
                    hover_close = hc;
                    sb_hover = hs;
                    paint(&mut dlg, ctx, scroll, &mut sb_geom, false, sb_hover, hover_close, &mut close_r);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                if sb_drag.take().is_some() {
                    sb_hover = sb_geom.is_some_and(|sb| sb.hit_track(br.event_x as i32, br.event_y as i32));
                    paint(&mut dlg, ctx, scroll, &mut sb_geom, false, sb_hover, hover_close, &mut close_r);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                if bp.detail == 1 {
                    if let Some(sb) = sb_geom {
                        if let Some((grab, jump)) = sb.on_press(mx, my) {
                            sb_drag = Some(grab);
                            sb_hover = true;
                            if let Some(ns) = jump {
                                scroll = ns.max(0) as usize;
                            }
                            paint(&mut dlg, ctx, scroll, &mut sb_geom, true, true, hover_close, &mut close_r);
                            continue;
                        }
                    }
                    if close_r.contains(mx, my) {
                        break;
                    }
                }
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    let max_sc = sb_geom.map(|sb| sb.max_scroll as usize).unwrap_or(0);
                    if dir > 0 {
                        scroll = scroll.saturating_sub(1);
                    } else {
                        scroll = (scroll + 1).min(max_sc);
                    }
                    paint(&mut dlg, ctx, scroll, &mut sb_geom, sb_drag.is_some(), sb_hover, hover_close, &mut close_r);
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE || sym == XK_RETURN || sym == XK_KP_ENTER {
                    break;
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Red Warning Dialog (typed confirmation + console recovery box)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_red_warning_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    title: &str,
    heading: &str,
    body: &str,
    points: &[String],
    typed: Option<&str>,
    recovery: Option<&str>,
    go_label: &str,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) -> bool {
    let w_log = 480u32;
    let body_w = spx(450, ctx.scale);
    let mut h_px = spx(50, ctx.scale)
        + spx(24, ctx.scale)
        + measure_wrapped_height(ctx.text, body, body_w, UI_FONT_LPX, ctx.scale, FontRole::UiRegular);
    for pt in points {
        h_px += spx(6, ctx.scale)
            + measure_wrapped_height(
                ctx.text,
                &format!("•  {pt}"),
                body_w,
                UI_FONT_LPX,
                ctx.scale,
                FontRole::UiRegular,
            );
    }
    if let Some(rec) = recovery {
        h_px += spx(32, ctx.scale)
            + measure_wrapped_height(ctx.text, rec, body_w - spx(16, ctx.scale), MONO_FONT_LPX, ctx.scale, FontRole::Mono);
    }
    if typed.is_some() {
        h_px += spx(58, ctx.scale);
    }
    h_px += spx(56, ctx.scale);
    let h_log = ((h_px as f32) / ctx.scale).ceil().clamp(210.0, 620.0) as u32;

    let Ok(mut dlg) = ModalWin::create(ctx, parent, title, w_log, h_log, false, None) else {
        return false;
    };

    let mut typed_in = TextInputState::new("", 128);
    let mut go_r = Rect::default();
    let mut cancel_r = Rect::default();
    let mut edit_r = Rect::default();
    let mut hover_id: Option<u8> = None;

    let can_go = |typed_in: &TextInputState| -> bool {
        match typed {
            Some(want) => typed_in.text.trim() == want,
            None => true,
        }
    };

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 typed_in: &TextInputState,
                 hover_id: Option<u8>,
                 go_r: &mut Rect,
                 cancel_r: &mut Rect,
                 edit_r: &mut Rect| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        let strip_h = spx(42, s);
        let head_h = spx(44, s);
        dlg.surf.clear(pal.dialog);
        dlg.surf.fill_rect(0, 0, w, head_h, pal.warn_head);
        dlg.surf.fill_rect(0, head_h, w, h - head_h - strip_h, pal.page);

        let pad = spx(14, s);
        let isz = spx(24, s);
        palette::draw_warning_icon(&mut dlg.surf, pad, (head_h - isz) / 2, isz);
        let (asc_t, desc_t, _) = ctx.text.line_metrics(TITLE_FONT_LPX, s, FontRole::UiBold);
        dlg.surf.draw_text(
            ctx.text,
            pad + isz + spx(10, s),
            (head_h - (asc_t + desc_t)) / 2 + asc_t,
            w - pad,
            heading,
            TITLE_FONT_LPX,
            s,
            FontRole::UiBold,
            pal.warn_head_text,
        );

        let mut cy = head_h + spx(12, s);
        let bw = w - pad * 2;
        cy += draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            pad,
            cy,
            bw,
            body,
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text,
        );
        for pt in points {
            cy += spx(6, s);
            cy += draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                pad,
                cy,
                bw,
                &format!("•  {pt}"),
                UI_FONT_LPX,
                s,
                FontRole::UiRegular,
                pal.text,
            );
        }
        if let Some(rec) = recovery {
            cy += spx(8, s);
            let rh1 = measure_wrapped_height(
                ctx.text,
                "To undo it from a text console (Ctrl+Alt+F3):",
                bw - spx(16, s),
                UI_FONT_LPX,
                s,
                FontRole::UiRegular,
            );
            let rh2 = measure_wrapped_height(ctx.text, rec, bw - spx(16, s), MONO_FONT_LPX, s, FontRole::Mono);
            let box_h = rh1 + rh2 + spx(16, s);
            let rb = Rect::new(pad, cy, bw, box_h);
            dlg.surf.fill_rect(rb.x, rb.y, rb.w, rb.h, pal.warn_bg);
            dlg.surf.stroke_rect(rb.x, rb.y, rb.w, rb.h, bdr_px(s), pal.warn_line);
            let mut ry = rb.y + spx(6, s);
            ry += draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                rb.x + spx(8, s),
                ry,
                rb.w - spx(16, s),
                "To undo it from a text console (Ctrl+Alt+F3):",
                UI_FONT_LPX,
                s,
                FontRole::UiRegular,
                pal.text,
            );
            ry += spx(3, s);
            draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                rb.x + spx(8, s),
                ry,
                rb.w - spx(16, s),
                rec,
                MONO_FONT_LPX,
                s,
                FontRole::Mono,
                pal.mono,
            );
            cy += box_h;
        }
        if let Some(want) = typed {
            cy += spx(10, s);
            cy += draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                pad,
                cy,
                bw,
                &format!("Type {want} to confirm:"),
                UI_FONT_LPX,
                s,
                FontRole::UiRegular,
                pal.text,
            );
            cy += spx(4, s);
            *edit_r = Rect::new(pad, cy, bw, spx(24, s));
            draw_text_input(&mut dlg.surf, ctx.text, *edit_r, typed_in, true, hover_id == Some(3), s, pal);
        }

        let bh = spx(24, s);
        let by = h - strip_h + (strip_h - bh) / 2;
        let cw = spx(75, s);
        let gw = (ctx.text.measure_width(go_label, UI_FONT_LPX, s, FontRole::UiRegular) + spx(38, s))
            .max(spx(95, s));
        *cancel_r = Rect::new(w - spx(10, s) - cw, by, cw, bh);
        *go_r = Rect::new(cancel_r.x - spx(6, s) - gw, by, gw, bh);
        draw_button(
            &mut dlg.surf,
            ctx.text,
            ctx.icons,
            *go_r,
            go_label,
            s,
            pal,
            can_go(typed_in),
            false,
            hover_id == Some(1),
            false,
            true,
        );
        draw_button(
            &mut dlg.surf,
            ctx.text,
            ctx.icons,
            *cancel_r,
            "Cancel",
            s,
            pal,
            true,
            true,
            hover_id == Some(2),
            false,
            false,
        );
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);
    dlg.map();
    paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else { break };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            return false;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                let nh = if go_r.contains(x, y) {
                    Some(1)
                } else if cancel_r.contains(x, y) {
                    Some(2)
                } else if typed.is_some() && edit_r.contains(x, y) {
                    Some(3)
                } else {
                    None
                };
                if nh != hover_id {
                    hover_id = nh;
                    ctx.cursors.set(
                        ctx.conn,
                        dlg.win,
                        match nh {
                            Some(1) if can_go(&typed_in) => CursorKind::Pointer,
                            Some(2) => CursorKind::Pointer,
                            Some(3) => CursorKind::Text,
                            _ => CursorKind::Arrow,
                        },
                    );
                    paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if bp.detail == 1 {
                    if go_r.contains(x, y) && can_go(&typed_in) {
                        return true;
                    }
                    if cancel_r.contains(x, y) {
                        return false;
                    }
                    if typed.is_some() && edit_r.contains(x, y) {
                        typed_in.place_cursor_from_x(x, edit_r, ctx.text, ctx.scale, bp.state.contains(KeyButMask::SHIFT));
                        paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);
                    }
                } else if bp.detail == 3 && typed.is_some() && edit_r.contains(x, y) {
                    let (rx, ry) = root_pos_for(ctx.conn, dlg.win, x, y);
                    if typed_in.show_context_menu(
                        ctx.conn,
                        ctx.screen_num,
                        dlg.win,
                        ctx.text,
                        ctx.icons,
                        ctx.clip,
                        rx,
                        ry,
                        ctx.scale,
                        ctx.pal.light,
                    ) {
                        paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    return false;
                }
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    return if typed.is_some() && can_go(&typed_in) {
                        true
                    } else {
                        false
                    };
                }
                if typed.is_some() && typed_in.handle_key(&kp, ctx.keys, ctx.clip, ctx.conn, dlg.win) {
                    paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);
                }
            }
            Event::SelectionRequest(req) => {
                ctx.clip.handle_selection_request(ctx.conn, &req);
            }
            Event::SelectionClear(cl) => {
                ctx.clip.handle_selection_clear(&cl);
            }
            _ => {}
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Environment Variables Dialog (`--env`) + EditVar + ListEdit + Sources
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn show_edit_var_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    scope: &str,
    init_name: &str,
    init_val: &str,
    is_new: bool,
    taken: &[String],
    name_readonly: bool,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) -> Option<(String, String)> {
    let title = format!(
        "{} {} Variable",
        if is_new { "New" } else { "Edit" },
        if scope == "user" { "User" } else { "System" }
    );
    let Ok(mut dlg) = ModalWin::create(ctx, parent, &title, 460, 172, false, None) else {
        return None;
    };
    let mut name_in = TextInputState::new(init_name, 255);
    name_in.read_only = name_readonly;
    let mut val_in = TextInputState::new(init_val, rules::MAX_VALUE);
    let mut focus_field = if init_name.is_empty() && !name_readonly { 0u8 } else { 1u8 };

    let mut name_r = Rect::default();
    let mut val_r = Rect::default();
    let mut ok_r = Rect::default();
    let mut cancel_r = Rect::default();
    let mut hovered: Option<u8> = None;

    let result_val = |v: &str| -> String {
        if scope == "user" {
            envd::percent_to_template(v)
        } else {
            v.to_string()
        }
    };

    let validate = |n_str: &str, v_str: &str| -> (bool, String) {
        let n = n_str.trim();
        let v = result_val(v_str);
        if n.is_empty() || v.is_empty() {
            return (false, String::new());
        }
        if !rules::name_ok(n) {
            return (
                false,
                "A variable name has letters, digits and _ only, and does not start with a digit.".into(),
            );
        }
        if taken.iter().any(|t| t == n) {
            return (false, format!("{n} already exists: use Edit."));
        }
        if scope == "system" {
            if let Err(e) = rules::check_system_value(n, &v) {
                return (false, e);
            }
        }
        (true, String::new())
    };

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 name_in: &TextInputState,
                 val_in: &TextInputState,
                 focus_field: u8,
                 hovered: Option<u8>,
                 name_r: &mut Rect,
                 val_r: &mut Rect,
                 ok_r: &mut Rect,
                 cancel_r: &mut Rect| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);

        let pad = spx(12, s);
        let lbl_w = spx(96, s);
        let fld_h = spx(24, s);
        let (asc, desc, _) = ctx.text.line_metrics(UI_FONT_LPX, s, FontRole::UiRegular);
        let mut cy = pad;

        *name_r = Rect::new(pad + lbl_w, cy, w - pad * 2 - lbl_w, fld_h);
        dlg.surf.draw_text(
            ctx.text,
            pad,
            cy + (fld_h - (asc + desc)) / 2 + asc,
            name_r.x - spx(4, s),
            "Variable name:",
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text,
        );
        draw_text_input(&mut dlg.surf, ctx.text, *name_r, name_in, focus_field == 0, hovered == Some(3), s, pal);

        cy += fld_h + spx(8, s);
        *val_r = Rect::new(pad + lbl_w, cy, w - pad * 2 - lbl_w, fld_h);
        dlg.surf.draw_text(
            ctx.text,
            pad,
            cy + (fld_h - (asc + desc)) / 2 + asc,
            val_r.x - spx(4, s),
            "Variable value:",
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text,
        );
        draw_text_input(&mut dlg.surf, ctx.text, *val_r, val_in, focus_field == 1, hovered == Some(4), s, pal);

        cy += fld_h + spx(8, s);
        let hint = if scope == "user" {
            "Use ${NAME} (or %NAME%) for another variable's value; $$ for a dollar sign."
        } else {
            "A system variable is read by the sign-in as it is: no $, quotes or backslashes."
        };
        cy += draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            pad,
            cy,
            w - pad * 2,
            hint,
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text_dim,
        );

        let (ok_en, prob) = validate(&name_in.text, &val_in.text);
        if !prob.is_empty() {
            cy += spx(4, s);
            draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                pad,
                cy,
                w - pad * 2,
                &prob,
                UI_FONT_LPX,
                s,
                FontRole::UiRegular,
                pal.error_text,
            );
        }

        let bw = spx(75, s);
        let bh = spx(24, s);
        let by = h - spx(10, s) - bh;
        *cancel_r = Rect::new(w - pad - bw, by, bw, bh);
        *ok_r = Rect::new(cancel_r.x - spx(6, s) - bw, by, bw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *ok_r, "OK", s, pal, ok_en, true, hovered == Some(1), false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *cancel_r, "Cancel", s, pal, true, false, hovered == Some(2), false, false);
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
    dlg.map();
    paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else { break };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            return None;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                let nh = if ok_r.contains(x, y) {
                    Some(1)
                } else if cancel_r.contains(x, y) {
                    Some(2)
                } else if name_r.contains(x, y) {
                    Some(3)
                } else if val_r.contains(x, y) {
                    Some(4)
                } else {
                    None
                };
                if nh != hovered {
                    hovered = nh;
                    ctx.cursors.set(
                        ctx.conn,
                        dlg.win,
                        match nh {
                            Some(1) | Some(2) => CursorKind::Pointer,
                            Some(3) | Some(4) => CursorKind::Text,
                            _ => CursorKind::Arrow,
                        },
                    );
                    paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if bp.detail == 1 {
                    if ok_r.contains(x, y) && validate(&name_in.text, &val_in.text).0 {
                        return Some((name_in.text.trim().to_string(), result_val(&val_in.text)));
                    }
                    if cancel_r.contains(x, y) {
                        return None;
                    }
                    if name_r.contains(x, y) {
                        focus_field = 0;
                        name_in.place_cursor_from_x(x, name_r, ctx.text, ctx.scale, bp.state.contains(KeyButMask::SHIFT));
                        paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                    } else if val_r.contains(x, y) {
                        focus_field = 1;
                        val_in.place_cursor_from_x(x, val_r, ctx.text, ctx.scale, bp.state.contains(KeyButMask::SHIFT));
                        paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                    }
                } else if bp.detail == 3 {
                    let (rx, ry) = root_pos_for(ctx.conn, dlg.win, x, y);
                    let changed = if name_r.contains(x, y) {
                        focus_field = 0;
                        name_in.show_context_menu(ctx.conn, ctx.screen_num, dlg.win, ctx.text, ctx.icons, ctx.clip, rx, ry, ctx.scale, ctx.pal.light)
                    } else if val_r.contains(x, y) {
                        focus_field = 1;
                        val_in.show_context_menu(ctx.conn, ctx.screen_num, dlg.win, ctx.text, ctx.icons, ctx.clip, rx, ry, ctx.scale, ctx.pal.light)
                    } else {
                        false
                    };
                    if changed {
                        paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    return None;
                }
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    if validate(&name_in.text, &val_in.text).0 {
                        return Some((name_in.text.trim().to_string(), result_val(&val_in.text)));
                    }
                    continue;
                }
                if sym == nfua_common_rs::shm_surface::XK_TAB {
                    focus_field = 1 - focus_field;
                    paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                    continue;
                }
                let chg = if focus_field == 0 {
                    name_in.handle_key(&kp, ctx.keys, ctx.clip, ctx.conn, dlg.win)
                } else {
                    val_in.handle_key(&kp, ctx.keys, ctx.clip, ctx.conn, dlg.win)
                };
                if chg {
                    paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                }
            }
            Event::SelectionRequest(req) => {
                ctx.clip.handle_selection_request(ctx.conn, &req);
            }
            Event::SelectionClear(cl) => ctx.clip.handle_selection_clear(&cl),
            _ => {}
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn show_list_edit_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    scope: &str,
    var_name: &str,
    template: &str,
    session: &HashMap<String, String>,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) -> Option<String> {
    let Ok(mut dlg) = ModalWin::create(ctx, parent, "Edit environment variable", 455, 390, true, None) else {
        return None;
    };
    let marker = format!("${{{var_name}}}");
    let parse_parts = |tpl: &str| -> Vec<String> {
        let mut out = Vec::new();
        let braceless = format!("${var_name}");
        for p in tpl.split(':') {
            if p == marker || p == braceless {
                out.push(marker.clone());
            } else if !p.is_empty() {
                out.push(p.to_string());
            }
        }
        if scope == "user" && var_name == "PATH" && !out.iter().any(|x| x == &marker) {
            out.insert(0, marker.clone());
        }
        out
    };

    let mut entries = parse_parts(template);
    let mut tbl = TableState {
        selected: if entries.is_empty() { None } else { Some(0) },
        ..TableState::default()
    };
    let mut table_r = Rect::default();
    let mut btns: Vec<(&'static str, Rect, bool)> = Vec::new();
    let mut hovered_btn: Option<usize> = None;

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 entries: &[String],
                 tbl: &TableState,
                 hovered_btn: Option<usize>,
                 table_r: &mut Rect,
                 btns: &mut Vec<(&'static str, Rect, bool)>| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);

        let pad = spx(11, s);
        let btn_col_w = spx(92, s);
        let strip_h = spx(42, s);
        let note_h = spx(32, s);
        *table_r = Rect::new(pad, pad, w - pad * 3 - btn_col_w, h - pad - strip_h - note_h);

        let rows: Vec<TableRowData> = entries
            .iter()
            .map(|e| {
                if e == &marker {
                    let n = session
                        .get(var_name)
                        .map(|v| v.split(':').filter(|p| !p.is_empty()).count())
                        .unwrap_or(0);
                    TableRowData {
                        cells: vec![format!("{marker}   (system + sign-in: {n} folders)")],
                        disabled: true,
                        icon: None,
                    }
                } else {
                    TableRowData {
                        cells: vec![e.clone()],
                        disabled: false,
                        icon: None,
                    }
                }
            })
            .collect();
        draw_table(&mut dlg.surf, ctx.text, *table_r, &[], &[320], &rows, tbl, s, pal);

        let sel_idx = tbl.selected;
        let is_marker = sel_idx.and_then(|i| entries.get(i)).map(|e| e == &marker).unwrap_or(false);
        let has_sel = sel_idx.is_some();

        btns.clear();
        let bx = table_r.x + table_r.w + pad;
        let bh = spx(24, s);
        let gap = spx(6, s);
        let mut by = pad;
        let specs: &[(&str, &str, bool, bool)] = &[
            ("new", "New", true, false),
            ("edit", "Edit", has_sel && !is_marker, false),
            ("delete", "Delete", has_sel && !is_marker, true),
            ("up", "Move Up", sel_idx.map(|i| i > 0).unwrap_or(false), false),
            ("down", "Move Down", sel_idx.map(|i| i + 1 < entries.len()).unwrap_or(false), true),
            ("text", "Edit text...", true, false),
        ];
        for (i, &(k, lbl, en, extra_gap)) in specs.iter().enumerate() {
            let r = Rect::new(bx, by, btn_col_w, bh);
            draw_button(&mut dlg.surf, ctx.text, ctx.icons, r, lbl, s, pal, en, false, hovered_btn == Some(i), false, false);
            btns.push((k, r, en));
            by += bh + gap + if extra_gap { spx(12, s) } else { 0 };
        }

        let note = if scope == "user" && var_name == "PATH" {
            "Folders below the greyed row are searched after the system's.".to_string()
        } else if scope == "system" && var_name == "PATH" {
            let missing: Vec<&str> = rules::ESSENTIAL_PATH
                .iter()
                .copied()
                .filter(|e| !entries.iter().any(|x| x.trim_end_matches('/') == *e))
                .collect();
            if !missing.is_empty() {
                format!(
                    "Missing: {}. Without them the sign-in, sudo and most commands are not found.",
                    missing.join(", ")
                )
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        if !note.is_empty() {
            draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                pad,
                table_r.y + table_r.h + spx(6, s),
                w - pad * 2,
                &note,
                UI_FONT_LPX,
                s,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }

        let ok_en = entries.iter().any(|e| !e.trim().is_empty());
        let bw = spx(75, s);
        let sy = h - spx(10, s) - bh;
        let cancel_r = Rect::new(w - pad - bw, sy, bw, bh);
        let ok_r = Rect::new(cancel_r.x - spx(6, s) - bw, sy, bw, bh);
        let ok_idx = btns.len();
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, ok_r, "OK", s, pal, ok_en, true, hovered_btn == Some(ok_idx), false, false);
        btns.push(("ok", ok_r, ok_en));
        let can_idx = btns.len();
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, cancel_r, "Cancel", s, pal, true, false, hovered_btn == Some(can_idx), false, false);
        btns.push(("cancel", cancel_r, true));
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
    dlg.map();
    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);

    let mut enter_click: Option<Event> = None;
    let mut last_row_click: Option<(&'static str, usize, u32)> = None;
    loop {
        let ev = match enter_click.take() {
            Some(ev) => ev,
            None => {
                let Ok(ev) = ctx.conn.wait_for_event() else { break };
                ev
            }
        };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            return None;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                if tbl.sb_drag.is_some() {
                    if tbl.sb_motion(table_r, false, entries.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                    }
                    continue;
                }
                let sb_changed = tbl.sb_motion(table_r, false, entries.len(), ctx.scale, x, y);
                let nh = btns.iter().position(|(_, r, _)| r.contains(x, y));
                if nh != hovered_btn || sb_changed {
                    hovered_btn = nh;
                    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                if tbl.sb_release(br.event_x as i32, br.event_y as i32) {
                    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    let vis = tbl.visible_count(table_r, false, ctx.scale);
                    tbl.scroll_by(if dir > 0 { -1 } else { 1 }, entries.len(), vis);
                    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                    continue;
                }
                if bp.detail != 1 {
                    continue;
                }
                if tbl.sb_press(table_r, false, entries.len(), ctx.scale, x, y) {
                    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                    continue;
                }
                if table_r.contains(x, y) {
                    if let Some(r) = tbl.row_at(table_r, y, false, ctx.scale) {
                        if r < entries.len() {
                            tbl.selected = Some(r);
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                            // Double-click an entry = Edit (when the Edit button allows it).
                            if is_double_click(last_row_click, ("list", r, bp.time)) {
                                last_row_click = None;
                                if let Some(&(_, er, true)) = btns.iter().find(|(k, _, _)| *k == "edit") {
                                    enter_click = Some(click_at_center(dlg.win, er, bp.time));
                                }
                            } else {
                                last_row_click = Some(("list", r, bp.time));
                            }
                        }
                    }
                    continue;
                }
                if let Some((k, _, en)) = btns.iter().find(|(_, r, _)| r.contains(x, y)).copied() {
                    if !en {
                        continue;
                    }
                    match k {
                        "ok" => {
                            let joined: Vec<&str> = entries
                                .iter()
                                .map(|s| s.trim())
                                .filter(|s| !s.is_empty())
                                .collect();
                            return Some(joined.join(":"));
                        }
                        "cancel" => return None,
                        "new" => {
                            if let Some((_, val)) = show_edit_var_dialog(
                                ctx,
                                Some(dlg.win),
                                scope,
                                var_name,
                                "",
                                false,
                                &[],
                                true,
                                &mut |_| {},
                            ) {
                                let at = tbl.selected.map(|i| i + 1).unwrap_or(entries.len()).min(entries.len());
                                entries.insert(at, val);
                                tbl.selected = Some(at);
                            }
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                        }
                        "edit" => {
                            if let Some(idx) = tbl.selected {
                                if let Some(cur) = entries.get(idx).cloned() {
                                    if cur != marker {
                                        if let Some((_, val)) = show_edit_var_dialog(
                                            ctx,
                                            Some(dlg.win),
                                            scope,
                                            var_name,
                                            &cur,
                                            false,
                                            &[],
                                            true,
                                            &mut |_| {},
                                        ) {
                                            entries[idx] = val;
                                        }
                                    }
                                }
                            }
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                        }
                        "delete" => {
                            if let Some(idx) = tbl.selected {
                                if entries.get(idx).map(|e| e != &marker).unwrap_or(false) {
                                    entries.remove(idx);
                                    tbl.selected = if entries.is_empty() {
                                        None
                                    } else {
                                        Some(idx.min(entries.len() - 1))
                                    };
                                }
                            }
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                        }
                        "up" => {
                            if let Some(idx) = tbl.selected {
                                if idx > 0 {
                                    entries.swap(idx, idx - 1);
                                    tbl.selected = Some(idx - 1);
                                }
                            }
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                        }
                        "down" => {
                            if let Some(idx) = tbl.selected {
                                if idx + 1 < entries.len() {
                                    entries.swap(idx, idx + 1);
                                    tbl.selected = Some(idx + 1);
                                }
                            }
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                        }
                        "text" => {
                            let cur_tpl = entries.join(":");
                            if let Some((_, val)) = show_edit_var_dialog(
                                ctx,
                                Some(dlg.win),
                                scope,
                                var_name,
                                &cur_tpl,
                                false,
                                &[],
                                true,
                                &mut |_| {},
                            ) {
                                entries = parse_parts(&val);
                                tbl.selected = if entries.is_empty() { None } else { Some(0) };
                            }
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                        }
                        _ => {}
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    return None;
                }
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    if let Some(&(_, r, true)) = btns.iter().find(|(k, _, _)| *k == "ok") {
                        enter_click = Some(click_at_center(dlg.win, r, kp.time));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn show_sources_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    session: &HashMap<String, String>,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let Ok(mut dlg) = ModalWin::create(ctx, parent, "Variables of this session", 740, 460, true, None) else {
        return;
    };
    let src_map = envd::sources(session);
    let rows: Vec<TableRowData> = rules::session_source_rows(session, &src_map)
        .into_iter()
        .map(|(k, val, from)| TableRowData {
            cells: vec![k, val, from],
            disabled: false,
            icon: None,
        })
        .collect();
    let mut tbl = TableState::default();
    let mut table_r = Rect::default();
    let mut close_r = Rect::default();
    let mut hover_close = false;

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 tbl: &TableState,
                 hover_close: bool,
                 table_r: &mut Rect,
                 close_r: &mut Rect| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);
        let pad = spx(11, s);
        let mut cy = pad;
        cy += draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            pad,
            cy,
            w - pad * 2,
            "Every variable programs started from the desktop get now, and the files or programs that set it. Greyed in the lists = set by the sign-in or another app.",
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text,
        );
        cy += spx(8, s);
        let strip_h = spx(40, s);
        *table_r = Rect::new(pad, cy, w - pad * 2, (h - strip_h - cy).max(spx(100, s)));
        draw_table(
            &mut dlg.surf,
            ctx.text,
            *table_r,
            &["Variable", "Value", "Comes from"],
            &[190, 260, 250],
            &rows,
            tbl,
            s,
            pal,
        );
        let bw = spx(75, s);
        let bh = spx(24, s);
        *close_r = Rect::new(w - pad - bw, h - spx(10, s) - bh, bw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *close_r, "Close", s, pal, true, true, hover_close, false, false);
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
    dlg.map();
    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else { break };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::ConfigureNotify(cn) if cn.window == dlg.win => {
                let (nw, nh) = (cn.width as u32, cn.height as u32);
                if (nw, nh) != (dlg.w, dlg.h) {
                    dlg.w = nw;
                    dlg.h = nh;
                    dlg.surf.ensure_size(ctx.conn, nw, nh);
                    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                if tbl.sb_drag.is_some() {
                    if tbl.sb_motion(table_r, true, rows.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                    }
                    continue;
                }
                let sb_changed = tbl.sb_motion(table_r, true, rows.len(), ctx.scale, x, y);
                let hc = close_r.contains(x, y);
                if hc != hover_close || sb_changed {
                    hover_close = hc;
                    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                if tbl.sb_release(br.event_x as i32, br.event_y as i32) {
                    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    let vis = tbl.visible_count(table_r, true, ctx.scale);
                    tbl.scroll_by(if dir > 0 { -1 } else { 1 }, rows.len(), vis);
                    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                    continue;
                }
                if bp.detail == 1 {
                    if tbl.sb_press(table_r, true, rows.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                        continue;
                    }
                    if close_r.contains(x, y) {
                        break;
                    }
                    if table_r.contains(x, y) {
                        if let Some(r) = tbl.row_at(table_r, y, true, ctx.scale) {
                            if r < rows.len() {
                                tbl.selected = Some(r);
                                paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                            }
                        }
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE || sym == XK_RETURN || sym == XK_KP_ENTER {
                    break;
                }
            }
            _ => {}
        }
    }
}

/// A left click in the middle of `r`, queued when Enter presses a dialog's default button so
/// the key takes exactly the click's path (enabled checks, confirmations).
fn click_at_center(win: Window, r: Rect, time: u32) -> Event {
    Event::ButtonPress(x11rb::protocol::xproto::ButtonPressEvent {
        response_type: x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
        detail: 1,
        sequence: 0,
        time,
        root: win,
        event: win,
        child: x11rb::NONE,
        root_x: 0,
        root_y: 0,
        event_x: (r.x + r.w / 2) as i16,
        event_y: (r.y + r.h / 2) as i16,
        state: KeyButMask::default(),
        same_screen: true,
    })
}

/// Double-click window for list rows (ms, X server time).
const DOUBLE_CLICK_MS: u32 = 500;

/// True when `now` is the second click on the same row of the same list within
/// [`DOUBLE_CLICK_MS`] of `prev`.
fn is_double_click(prev: Option<(&str, usize, u32)>, now: (&str, usize, u32)) -> bool {
    prev.is_some_and(|(scope, row, t)| {
        scope == now.0 && row == now.1 && now.2.wrapping_sub(t) <= DOUBLE_CLICK_MS
    })
}

pub fn show_env_vars_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    import_all: bool,
    shot_path: Option<&Path>,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let gate = sysbus::gate();
    let h_log = if gate.is_some() { 590 } else { 555 };
    let Ok(mut dlg) = ModalWin::create(
        ctx,
        parent,
        "Environment Variables",
        625,
        h_log,
        true,
        if parent.is_none() { Some("env") } else { None },
    ) else {
        return;
    };

    let session = sysinfo::session_env();
    let etc_env = sysbus::real_path(envd::ETC_ENVIRONMENT);
    let user0: BTreeMap<String, EnvRow> = envd::user_rows(&session, None, envd::SYSTEM_DIRS)
        .into_iter()
        .map(|r| (r.name.clone(), r))
        .collect();
    let sys0: BTreeMap<String, EnvRow> = envd::system_rows(&session, &etc_env, envd::SYSTEM_DIRS)
        .into_iter()
        .map(|r| (r.name.clone(), r))
        .collect();
    let mut user = user0.clone();
    let mut sys = sys0.clone();
    let base_hash = rules::sha256_file(&etc_env);
    let helper_ok = HelperClient.installed();
    let uname = sysinfo::current_user_name();

    let others: Vec<String> = {
        let mut s: Vec<String> = user0
            .values()
            .filter(|r| r.editable && !envd::is_own(Path::new(&r.path)))
            .filter_map(|r| Path::new(&r.path).file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        s.sort();
        s.dedup();
        s
    };
    let extra_note = if !others.is_empty() && import_all {
        format!(
            "At the next sign-in your own files ({}) also reach programs started from the desktop, not only services.",
            others.join(", ")
        )
    } else {
        String::new()
    };

    let mut note_text = "New values apply to programs started after you sign out and back in.".to_string();
    let mut user_tbl = TableState::default();
    let mut sys_tbl = TableState::default();
    let mut u_table_r = Rect::default();
    let mut s_table_r = Rect::default();
    let mut src_link_r = Rect::default();
    let mut btns: Vec<(&'static str, Rect, bool)> = Vec::new();
    let mut hovered_btn: Option<usize> = None;
    let mut hovered_link = false;

    let sorted_rows = |m: &BTreeMap<String, EnvRow>| -> Vec<EnvRow> {
        let mut v: Vec<EnvRow> = m.values().cloned().collect();
        v.sort_by(|a, b| a.name.to_uppercase().cmp(&b.name.to_uppercase()));
        v
    };

    let sys_reason = gate.as_deref().or(if !helper_ok { Some(sysbus::INSTALL_HINT) } else { None });

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 user: &BTreeMap<String, EnvRow>,
                 sys: &BTreeMap<String, EnvRow>,
                 user_tbl: &TableState,
                 sys_tbl: &TableState,
                 note_text: &str,
                 hovered_btn: Option<usize>,
                 hovered_link: bool,
                 u_table_r: &mut Rect,
                 s_table_r: &mut Rect,
                 src_link_r: &mut Rect,
                 btns: &mut Vec<(&'static str, Rect, bool)>| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);
        let pad = spx(11, s);
        let mut cy = pad;

        if let Some(ref gtxt) = gate {
            let gh = measure_wrapped_height(ctx.text, gtxt, w - pad * 2 - spx(16, s), UI_FONT_LPX, s, FontRole::UiRegular)
                + spx(12, s);
            let gr = Rect::new(pad, cy, w - pad * 2, gh);
            dlg.surf.fill_rect(gr.x, gr.y, gr.w, gr.h, pal.note_bg);
            dlg.surf.stroke_rect(gr.x, gr.y, gr.w, gr.h, bdr_px(s), pal.note_line);
            draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                gr.x + spx(8, s),
                gr.y + spx(6, s),
                gr.w - spx(16, s),
                gtxt,
                UI_FONT_LPX,
                s,
                FontRole::UiRegular,
                pal.text,
            );
            cy += gh + spx(8, s);
        }

        let footer_h = spx(106, s) + if extra_note.is_empty() { 0 } else { spx(26, s) };
        let avail_h = (h - cy - footer_h).max(spx(260, s));
        let grp_h = (avail_h - spx(10, s)) / 2;

        let u_list = sorted_rows(user);
        let s_list = sorted_rows(sys);

        btns.clear();
        let bh = spx(24, s);
        let bw = spx(75, s);
        let bgap = spx(6, s);

        // User variables group
        let ug_r = Rect::new(pad, cy, w - pad * 2, grp_h);
        draw_group_box(&mut dlg.surf, ctx.text, ug_r, &format!("User variables for {uname}"), pal.dialog, s, pal, true);
        let inner_pad = spx(9, s);
        *u_table_r = Rect::new(
            ug_r.x + inner_pad,
            ug_r.y + spx(16, s),
            ug_r.w - inner_pad * 2,
            ug_r.h - spx(24, s) - bh - spx(8, s),
        );
        let u_trows: Vec<TableRowData> = u_list
            .iter()
            .map(|r| TableRowData {
                cells: vec![r.name.clone(), rules::display_value(&r.name, &r.template)],
                disabled: !r.editable,
                icon: None,
            })
            .collect();
        draw_table(&mut dlg.surf, ctx.text, *u_table_r, &["Variable", "Value"], &[205, 360], &u_trows, user_tbl, s, pal);
        let u_sel_ed = user_tbl.selected.and_then(|i| u_list.get(i)).map(|r| r.editable).unwrap_or(false);
        let u_en = gate.is_none();
        let u_by = u_table_r.y + u_table_r.h + spx(6, s);
        let mut bx = ug_r.x + ug_r.w - inner_pad;
        for &(k, lbl, en) in &[("u_del", "Delete", u_en && u_sel_ed), ("u_edit", "Edit...", u_en && u_sel_ed), ("u_new", "New...", u_en)] {
            bx -= bw;
            let r = Rect::new(bx, u_by, bw, bh);
            let idx = btns.len();
            draw_button(&mut dlg.surf, ctx.text, ctx.icons, r, lbl, s, pal, en, false, hovered_btn == Some(idx), false, false);
            btns.push((k, r, en));
            bx -= bgap;
        }

        // System variables group
        cy += grp_h + spx(8, s);
        let sg_r = Rect::new(pad, cy, w - pad * 2, grp_h);
        draw_group_box(&mut dlg.surf, ctx.text, sg_r, "System variables", pal.dialog, s, pal, true);
        *s_table_r = Rect::new(
            sg_r.x + inner_pad,
            sg_r.y + spx(16, s),
            sg_r.w - inner_pad * 2,
            sg_r.h - spx(24, s) - bh - spx(8, s),
        );
        let s_trows: Vec<TableRowData> = s_list
            .iter()
            .map(|r| TableRowData {
                cells: vec![r.name.clone(), rules::display_value(&r.name, &r.template)],
                disabled: !r.editable,
                icon: None,
            })
            .collect();
        draw_table(&mut dlg.surf, ctx.text, *s_table_r, &["Variable", "Value"], &[205, 360], &s_trows, sys_tbl, s, pal);
        let s_sel_ed = sys_tbl.selected.and_then(|i| s_list.get(i)).map(|r| r.editable).unwrap_or(false);
        let s_en = sys_reason.is_none();
        let s_by = s_table_r.y + s_table_r.h + spx(6, s);
        let s_bw = spx(84, s);
        let mut sbx = sg_r.x + sg_r.w - inner_pad;
        for &(k, lbl, en) in &[("s_del", "Delete", s_en && s_sel_ed), ("s_edit", "Edit...", s_en && s_sel_ed), ("s_new", "New...", s_en)] {
            sbx -= s_bw;
            let r = Rect::new(sbx, s_by, s_bw, bh);
            let idx = btns.len();
            draw_button(&mut dlg.surf, ctx.text, ctx.icons, r, lbl, s, pal, en, false, hovered_btn == Some(idx), false, true);
            btns.push((k, r, en));
            sbx -= bgap;
        }

        cy += grp_h + spx(8, s);
        cy += draw_wrapped_text(&mut dlg.surf, ctx.text, pad, cy, w - pad * 2, note_text, UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
        if !extra_note.is_empty() {
            cy += spx(4, s);
            cy += draw_wrapped_text(&mut dlg.surf, ctx.text, pad, cy, w - pad * 2, &extra_note, UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
        }
        cy += spx(6, s);
        *src_link_r = draw_link_button(
            &mut dlg.surf,
            ctx.text,
            ctx.icons,
            pad,
            cy,
            w - pad * 2,
            "Where does each variable come from?",
            s,
            pal,
            true,
            hovered_link,
            false,
        );

        let sy = h - spx(10, s) - bh;
        let cancel_r = Rect::new(w - pad - bw, sy, bw, bh);
        let ok_r = Rect::new(cancel_r.x - bgap - bw, sy, bw, bh);
        let oi = btns.len();
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, ok_r, "OK", s, pal, true, true, hovered_btn == Some(oi), false, false);
        btns.push(("ok", ok_r, true));
        let ci = btns.len();
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, cancel_r, "Cancel", s, pal, true, false, hovered_btn == Some(ci), false, false);
        btns.push(("cancel", cancel_r, true));

        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
    if let Some(sp) = shot_path {
        let _ = dlg.surf.save_png(sp);
        return;
    }
    dlg.map();
    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);

    let mut last_row_click: Option<(&'static str, usize, u32)> = None;
    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else { break };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        // A button click, Enter (default OK) or a double-clicked row (Edit) all end up here.
        let mut action: Option<&'static str> = None;
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::ConfigureNotify(cn) if cn.window == dlg.win => {
                let (nw, nh) = (cn.width as u32, cn.height as u32);
                if (nw, nh) != (dlg.w, dlg.h) {
                    dlg.w = nw;
                    dlg.h = nh;
                    dlg.surf.ensure_size(ctx.conn, nw, nh);
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                if user_tbl.sb_drag.is_some() {
                    if user_tbl.sb_motion(u_table_r, true, user.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                    }
                    continue;
                }
                if sys_tbl.sb_drag.is_some() {
                    if sys_tbl.sb_motion(s_table_r, true, sys.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                    }
                    continue;
                }
                let u_sb = user_tbl.sb_motion(u_table_r, true, user.len(), ctx.scale, x, y);
                let s_sb = sys_tbl.sb_motion(s_table_r, true, sys.len(), ctx.scale, x, y);
                let nh = btns.iter().position(|(_, r, _)| r.contains(x, y));
                let nl = src_link_r.contains(x, y);
                if nh != hovered_btn || nl != hovered_link || u_sb || s_sb {
                    hovered_btn = nh;
                    hovered_link = nl;
                    let ptr = nl || nh.map(|i| btns[i].2).unwrap_or(false);
                    ctx.cursors.set(ctx.conn, dlg.win, if ptr { CursorKind::Pointer } else { CursorKind::Arrow });
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                let (x, y) = (br.event_x as i32, br.event_y as i32);
                let u_rel = user_tbl.sb_release(x, y);
                let s_rel = sys_tbl.sb_release(x, y);
                if u_rel || s_rel {
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    let d = if dir > 0 { -1 } else { 1 };
                    if u_table_r.contains(x, y) {
                        let vis = user_tbl.visible_count(u_table_r, true, ctx.scale);
                        user_tbl.scroll_by(d, user.len(), vis);
                    } else if s_table_r.contains(x, y) {
                        let vis = sys_tbl.visible_count(s_table_r, true, ctx.scale);
                        sys_tbl.scroll_by(d, sys.len(), vis);
                    }
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                    continue;
                }
                if bp.detail != 1 {
                    continue;
                }
                if user_tbl.sb_press(u_table_r, true, user.len(), ctx.scale, x, y) {
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                    continue;
                }
                if sys_tbl.sb_press(s_table_r, true, sys.len(), ctx.scale, x, y) {
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                    continue;
                }
                let row_hit = if u_table_r.contains(x, y) {
                    Some(("user", user_tbl.row_at(u_table_r, y, true, ctx.scale).filter(|&r| r < user.len())))
                } else if s_table_r.contains(x, y) {
                    Some(("system", sys_tbl.row_at(s_table_r, y, true, ctx.scale).filter(|&r| r < sys.len())))
                } else {
                    None
                };
                if let Some((scope, row)) = row_hit {
                    if let Some(r) = row {
                        if scope == "user" {
                            user_tbl.selected = Some(r);
                        } else {
                            sys_tbl.selected = Some(r);
                        }
                        paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                        if is_double_click(last_row_click, (scope, r, bp.time)) {
                            last_row_click = None;
                            let k = if scope == "user" { "u_edit" } else { "s_edit" };
                            // Same rule as the Edit button: a disabled button means no editing.
                            if btns.iter().any(|&(b, _, en)| b == k && en) {
                                action = Some(k);
                            }
                        } else {
                            last_row_click = Some((scope, r, bp.time));
                        }
                    }
                    if action.is_none() {
                        continue;
                    }
                }
                if src_link_r.contains(x, y) {
                    show_sources_dialog(ctx, Some(dlg.win), &session, &mut |_| {});
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                    continue;
                }
                if action.is_none() {
                    match btns.iter().find(|(_, r, _)| r.contains(x, y)).copied() {
                        Some((k, _, true)) => action = Some(k),
                        _ => continue,
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    break;
                }
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    action = Some("ok");
                }
            }
            _ => {}
        }
        if let Some(k) = action {
            match k {
                "cancel" => break,
                "u_new" | "s_new" => {
                    let scope = if k == "u_new" { "user" } else { "system" };
                    let map = if scope == "user" { &user } else { &sys };
                    let taken: Vec<String> = map
                        .values()
                        .filter(|r| r.editable || scope == "user")
                        .map(|r| r.name.clone())
                        .collect();
                    if let Some((name, tpl)) = show_edit_var_dialog(ctx, Some(dlg.win), scope, "", "", true, &taken, false, &mut |_| {}) {
                        let p = if scope == "user" {
                            envd::own_path(None).to_string_lossy().into_owned()
                        } else {
                            etc_env.to_string_lossy().into_owned()
                        };
                        let val = if scope == "user" {
                            envd::expand(&tpl, &HashMap::new(), Some(&session))
                        } else {
                            tpl.clone()
                        };
                        let row = EnvRow {
                            name: name.clone(),
                            template: tpl,
                            value: val,
                            source: String::new(),
                            path: p,
                            scope: scope.into(),
                            editable: true,
                            why: String::new(),
                            note: String::new(),
                            shadowed: Vec::new(),
                        };
                        if scope == "user" {
                            user.insert(name, row);
                        } else {
                            sys.insert(name, row);
                        }
                    }
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                }
                "u_edit" | "s_edit" => {
                    let scope = if k == "u_edit" { "user" } else { "system" };
                    let list = if scope == "user" { sorted_rows(&user) } else { sorted_rows(&sys) };
                    let sel = if scope == "user" { user_tbl.selected } else { sys_tbl.selected };
                    if let Some(r) = sel.and_then(|i| list.get(i)) {
                        if r.editable {
                            let updated = if envd::is_list(&r.name, &r.template) {
                                show_list_edit_dialog(ctx, Some(dlg.win), scope, &r.name, &r.template, &session, &mut |_| {})
                                    .map(|tpl| (r.name.clone(), tpl))
                            } else {
                                let taken: Vec<String> = list
                                    .iter()
                                    .filter(|x| x.name != r.name && (x.editable || scope == "user"))
                                    .map(|x| x.name.clone())
                                    .collect();
                                show_edit_var_dialog(ctx, Some(dlg.win), scope, &r.name, &r.template, false, &taken, false, &mut |_| {})
                            };
                            if let Some((new_name, tpl)) = updated {
                                let target_map = if scope == "user" { &mut user } else { &mut sys };
                                if new_name != r.name {
                                    target_map.remove(&r.name);
                                }
                                let mut nr = r.clone();
                                nr.name = new_name.clone();
                                nr.value = if scope == "user" {
                                    envd::expand(&tpl, &HashMap::new(), Some(&session))
                                } else {
                                    tpl.clone()
                                };
                                nr.template = tpl;
                                target_map.insert(new_name, nr);
                            }
                        }
                    }
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                }
                "u_del" | "s_del" => {
                    let scope = if k == "u_del" { "user" } else { "system" };
                    let list = if scope == "user" { sorted_rows(&user) } else { sorted_rows(&sys) };
                    let sel = if scope == "user" { user_tbl.selected } else { sys_tbl.selected };
                    if let Some(r) = sel.and_then(|i| list.get(i)) {
                        if r.editable {
                            if scope == "user" {
                                user.remove(&r.name);
                            } else {
                                sys.remove(&r.name);
                            }
                        }
                    }
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                }
                "ok" => {
                    // Compute diff plan
                    let mut plan = EnvPlan::new(None);
                    let mut uc: BTreeMap<String, Option<String>> = BTreeMap::new();
                    let all_u: std::collections::BTreeSet<&String> = user0.keys().chain(user.keys()).collect();
                    for n in all_u {
                        let a = user0.get(n);
                        let b = user.get(n);
                        if b.is_none() && a.map(|x| x.editable).unwrap_or(false) {
                            uc.insert(n.clone(), None);
                            let old = a.unwrap();
                            let mut ps: Vec<PathBuf> = old.shadowed.iter().map(PathBuf::from).collect();
                            ps.push(PathBuf::from(&old.path));
                            plan.remove_user(n, &ps);
                        } else if let Some(br) = b {
                            if br.editable && a.map(|ar| ar.template != br.template || !ar.editable).unwrap_or(true) {
                                uc.insert(n.clone(), Some(br.template.clone()));
                                let _ = plan.set_user(n, &br.template, Some(PathBuf::from(&br.path)));
                            }
                        }
                    }
                    let all_s: std::collections::BTreeSet<&String> = sys0.keys().chain(sys.keys()).collect();
                    for n in all_s {
                        let a = sys0.get(n);
                        let b = sys.get(n);
                        if b.is_none() && a.map(|x| x.editable).unwrap_or(false) {
                            plan.remove_system(n);
                        } else if let Some(br) = b {
                            if br.editable && a.map(|ar| ar.template != br.template || !ar.editable).unwrap_or(true) {
                                plan.set_system(n, &br.template);
                            }
                        }
                    }
                    if plan.is_empty() {
                        break;
                    }
                    // Risky check with typed confirmation
                    let mut risky_items: Vec<(&str, String, RiskKind)> = Vec::new();
                    for (n, t_opt) in &uc {
                        let exp = t_opt.as_deref().map(|t| envd::expand(t, &HashMap::new(), Some(&session)));
                        if let Some(rk) = rules::risk(n, exp.as_deref(), false) {
                            risky_items.push(("user", n.clone(), rk));
                        }
                    }
                    for (n, v) in &plan.sys_set {
                        if let Some(rk) = rules::risk(n, Some(v), true) {
                            risky_items.push(("system", n.clone(), rk));
                        }
                    }
                    for n in &plan.sys_remove {
                        if let Some(rk) = rules::risk(n, None, true) {
                            risky_items.push(("system", n.clone(), rk));
                        }
                    }
                    let mut confirmed = Vec::new();
                    let mut aborted = false;
                    for (sc, name, kind) in risky_items {
                        let (a, b) = kind.words(&name);
                        let where_str = if sc == "user" {
                            if kind == RiskKind::Session {
                                "your user variables (only systemd services get it: programs started from the desktop keep the session's own value)"
                            } else {
                                "your user variables (every program you start)"
                            }
                        } else {
                            "/etc/environment: every account, sudo and ssh sign-ins"
                        };
                        let rec = if sc == "user" {
                            format!("rm ~/.config/environment.d/{}   (or put back a copy from ~/.local/share/nfua/sysprop/backups/)", envd::OWN_FILE)
                        } else {
                            "/usr/bin/sudo /usr/bin/cp /var/lib/nfua-sysprop/backups/environment/<newest>/environment /etc/environment   (or: sudo nano /etc/environment)".into()
                        };
                        let ok = show_red_warning_dialog(
                            ctx,
                            Some(dlg.win),
                            "Environment Variables",
                            &format!("Changing {name} can break the next sign-in"),
                            &format!("{a} {b}"),
                            &[format!("Where: {where_str}"), "It takes effect at the next sign-in.".into()],
                            Some(&name),
                            Some(&rec),
                            "Change it",
                            &mut |_| {},
                        );
                        if !ok {
                            aborted = true;
                            break;
                        }
                        if sc == "system" {
                            confirmed.push(name);
                        }
                    }
                    if aborted {
                        paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                        continue;
                    }
                    if !plan.sys_set.is_empty() || !plan.sys_remove.is_empty() {
                        if confirmed.is_empty() {
                            let mut names: Vec<String> = plan.sys_set.keys().cloned().chain(plan.sys_remove.iter().cloned()).collect();
                            names.sort();
                            let ok = show_red_warning_dialog(
                                ctx,
                                Some(dlg.win),
                                "Environment Variables",
                                "Change the system environment variables?",
                                "System variables are in /etc/environment: every account on this PC gets them at sign-in, and so do sudo and ssh sign-ins (system services keep their own).",
                                &[
                                    format!("Variables: {}", names.join(", ")),
                                    "A copy of the file is kept first (/var/lib/nfua-sysprop/backups).".into(),
                                    "You are asked for your password next.".into(),
                                ],
                                None,
                                None,
                                "Change",
                                &mut |_| {},
                            );
                            if !ok {
                                paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                                continue;
                            }
                        }
                        if let Err(e) = HelperClient.set_system_env(&plan.sys_set, &plan.sys_remove, &confirmed, &base_hash) {
                            if e.kind == "Dismissed" {
                                note_text = "Nothing was changed: the password window was closed.".into();
                            } else {
                                show_message_dialog(
                                    ctx,
                                    Some(dlg.win),
                                    "Environment Variables",
                                    &format!("The system variables were not changed.\n\n{}", e.message),
                                    None,
                                    MsgIcon::Error,
                                    &[("ok", "OK")],
                                    "ok",
                                    &mut |_| {},
                                );
                            }
                            paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                            continue;
                        }
                    }
                    let uch = plan.user_changes();
                    if !uch.is_empty() {
                        if let Err(e) = envd::write_user(&uch) {
                            show_message_dialog(
                                ctx,
                                Some(dlg.win),
                                "Environment Variables",
                                &format!("Your user variables were not saved:\n\n{e}"),
                                None,
                                MsgIcon::Error,
                                &[("ok", "OK")],
                                "ok",
                                &mut |_| {},
                            );
                            paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                            continue;
                        }
                    }
                    let u_names: Vec<String> = uc.keys().cloned().collect();
                    let s_names: Vec<String> = plan.sys_set.keys().cloned().collect();
                    log_change("environment", &u_names, &s_names, &plan.sys_remove);
                    break;
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Startup and Recovery Dialog (`--startup`)
// ---------------------------------------------------------------------------

/// "Helper missing" hint with the reason the boot menu needs it, as one sentence.
fn helper_reason_text(hint: &str) -> String {
    format!(
        "{} (it reads the boot menu, which only root may read, and changes it).",
        hint.trim_end().trim_end_matches('.')
    )
}

/// Height of a group frame starting at `top` that must reach past `content_bottom` by
/// `bottom_pad`, never smaller than its designed `min_h`.
fn fit_group_height(min_h: i32, top: i32, content_bottom: i32, bottom_pad: i32) -> i32 {
    min_h.max(content_bottom - top + bottom_pad)
}

pub fn show_startup_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    shot_path: Option<&Path>,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let Ok(mut dlg) = ModalWin::create(
        ctx,
        parent,
        "Startup and Recovery",
        475,
        668,
        true,
        if parent.is_none() { Some("startup") } else { None },
    ) else {
        return;
    };

    let gate = sysbus::gate();
    let helper = HelperClient;
    let boot_res = if helper.installed() {
        helper.boot_state().ok()
    } else {
        None
    };

    let mut entries: Vec<(String, String)> = Vec::new();
    let mut selected_idx = 0usize;
    let mut list_on;
    let mut list_time;
    let mut rec_on;
    let mut rec_time;
    let mut osp_on;
    let osp_found_text;
    let mut boot_reason = gate.clone();
    let osp_reason: Option<String>;
    let mut base_hash = String::new();
    let mut menu_forced = false;
    let mut forced_timeout = 10i32;

    if let Some(ref st) = boot_res {
        base_hash = st.get("base").and_then(Value::as_str).unwrap_or("").to_string();
        menu_forced = st.get("menu_forced").and_then(Value::as_bool).unwrap_or(false);
        forced_timeout = st.get("forced_timeout").and_then(Value::as_i64).unwrap_or(10) as i32;
        let cur = st.get("default_entry").and_then(Value::as_str).unwrap_or("");
        if let Some(arr) = st.get("entries").and_then(Value::as_array) {
            for e in arr {
                if e.get("os").and_then(Value::as_bool).unwrap_or(false) {
                    let lbl = e.get("path").and_then(Value::as_str).unwrap_or("").replace(" > ", "  ›  ");
                    let val = e.get("value").and_then(Value::as_str).unwrap_or("").to_string();
                    if val == cur {
                        selected_idx = entries.len();
                    }
                    entries.push((lbl, val));
                }
            }
        }
        if entries.is_empty() {
            let gd = st
                .get("values")
                .and_then(|v| v.get("GRUB_DEFAULT"))
                .and_then(Value::as_str)
                .unwrap_or("0");
            entries.push((format!("(current: {gd})"), gd.to_string()));
        }
        let v = &st["values"];
        let hidden = v.get("GRUB_TIMEOUT_STYLE").and_then(Value::as_str).unwrap_or("menu") == "hidden";
        list_on = !hidden;
        list_time = if !hidden {
            v.get("GRUB_TIMEOUT").and_then(Value::as_str).and_then(|s| s.parse().ok()).unwrap_or(5)
        } else {
            5
        };
        let rf = v
            .get("GRUB_RECORDFAIL_TIMEOUT")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<i32>().ok());
        rec_on = rf.map(|x| x > 0).unwrap_or(true);
        rec_time = rf.filter(|&x| x > 0).unwrap_or(30);

        let osp = st.get("os_prober");
        osp_on = osp.and_then(|o| o.get("on")).and_then(Value::as_bool).unwrap_or(false);
        let in_menu: Vec<String> = osp
            .and_then(|o| o.get("in_menu"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default();
        osp_found_text = if !in_menu.is_empty() {
            format!("In the boot menu now: {}.", in_menu.join("; "))
        } else if osp_on {
            "os-prober found no other system the last time the boot menu was made.".into()
        } else {
            "Off: other systems are not added to the boot menu.".into()
        };
        let svc_ver = st.get("service").and_then(Value::as_str).unwrap_or("1.0");
        osp_reason = boot_reason.clone().or_else(|| {
            if !rules::version_at_least(svc_ver, rules::OSPROBER_HELPER_MIN) {
                Some("The installed System Properties helper is older than this window.".into())
            } else if !osp.and_then(|o| o.get("installed")).and_then(Value::as_bool).unwrap_or(false) {
                Some("os-prober is not installed (package os-prober).".into())
            } else {
                None
            }
        });
    } else {
        let vals = rules::parse_default_grub(&rules::read_text(&sysbus::real_path("/etc/default/grub")));
        let gd = vals.get("GRUB_DEFAULT").map(String::as_str).unwrap_or("0");
        entries.push((format!("(GRUB_DEFAULT={gd})"), gd.to_string()));
        list_on = vals.get("GRUB_TIMEOUT_STYLE").map(String::as_str).unwrap_or("menu") != "hidden";
        list_time = vals.get("GRUB_TIMEOUT").and_then(|s| s.parse().ok()).unwrap_or(5);
        rec_on = true;
        rec_time = vals.get("GRUB_RECORDFAIL_TIMEOUT").and_then(|s| s.parse().ok()).unwrap_or(30);
        osp_on = rules::os_prober_on(vals.get("GRUB_DISABLE_OS_PROBER").map(String::as_str), Some("")).unwrap_or(false);
        osp_found_text = "What os-prober put into the boot menu shows once the helper can read it.".into();
        boot_reason = Some(helper_reason_text(sysbus::INSTALL_HINT));
        osp_reason = boot_reason.clone();
    }

    let start_tuple = (
        entries.get(selected_idx).map(|x| x.1.clone()).unwrap_or_default(),
        list_on,
        list_time,
        rec_on,
        rec_time,
        osp_on,
    );

    let clock_res = TimedatedClient.state();
    let mut local_rtc = clock_res.as_ref().map(|c| c.local_rtc).unwrap_or(false);
    let init_local_rtc = local_rtc;
    let clock_ok = clock_res.is_ok();
    let clock_reason = if !clock_ok {
        Some(format!(
            "The clock mode could not be read (timedated): {}",
            clock_res.as_ref().err().map(|e| e.message.as_str()).unwrap_or("unavailable")
        ))
    } else {
        gate.clone()
    };
    let mut rtc_now_text = match &clock_res {
        Ok(c) => {
            let mut t = if c.local_rtc {
                format!("Now: local time ({}).", if c.timezone.is_empty() { "?" } else { &c.timezone })
            } else {
                "Now: UTC, as Linux keeps it; dual-boot OS needs RealTimeIsUniversal=1 to agree.".into()
            };
            if !c.ntp {
                t.push_str(" Network time is off, so neither system corrects the clock on its own.");
            }
            t
        }
        Err(e) => format!("The clock mode could not be read (timedated): {}", e.message),
    };

    let mut status_text = boot_reason.clone().unwrap_or_default();
    let mut scroll_y = 0i32;

    #[derive(Default)]
    struct StartupHits {
        combo: Rect,
        chk_list: Rect,
        spin_list_up: Rect,
        spin_list_dn: Rect,
        chk_rec: Rect,
        spin_rec_up: Rect,
        spin_rec_dn: Rect,
        chk_osp: Rect,
        btn_probe: Rect,
        rad_local: Rect,
        rad_utc: Rect,
        btn_reg: Rect,
        btn_preview: Rect,
        btn_ok: Rect,
        btn_cancel: Rect,
        sb: Option<VScrollbar>,
        sb_drag: Option<i32>,
        sb_hover: bool,
    }
    let mut hits = StartupHits::default();
    let mut hover_tag: Option<&'static str> = None;

    let boot_en = boot_res.is_some() && boot_reason.is_none();
    let osp_en = boot_res.is_some() && osp_reason.is_none();
    let clk_en = clock_ok && clock_reason.is_none();

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 entries: &[(String, String)],
                 selected_idx: usize,
                 list_on: bool,
                 list_time: i32,
                 rec_on: bool,
                 rec_time: i32,
                 osp_on: bool,
                 local_rtc: bool,
                 rtc_now_text: &str,
                 status_text: &str,
                 scroll_y: i32,
                 hover_tag: Option<&'static str>,
                 hits: &mut StartupHits| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        let strip_h = spx(42, s);
        let body_h = h - strip_h;
        dlg.surf.clear(pal.dialog);

        let pad = spx(11, s);
        let in_pad = spx(9, s);
        let gw = w - pad * 2 - spx(14, s);
        let mut cy = pad - scroll_y;

        // ---- Group 1: System startup ----
        let forced_note = if menu_forced && (!list_on || list_time == 0) {
            format!("On this PC the list still shows for {forced_timeout} seconds: the boot loader always shows it when the time is 0 and another system is found.")
        } else if !list_on {
            "The list then shows only while you hold Esc as the PC starts.".into()
        } else {
            String::new()
        };
        let g1_min = spx(198, s) + if forced_note.is_empty() { 0 } else { spx(28, s) };
        let g1_r = Rect::new(pad, cy, gw, g1_min);
        let gx = g1_r.x + in_pad;
        let giw = g1_r.w - in_pad * 2;
        let mut y1 = g1_r.y + spx(18, s);
        y1 += draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y1, giw, "Default operating system:", UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
        y1 += spx(4, s);
        hits.combo = Rect::new(gx, y1, giw, spx(24, s));
        let cur_lbl = entries.get(selected_idx).map(|x| x.0.as_str()).unwrap_or("");
        draw_combo_box(&mut dlg.surf, ctx.text, hits.combo, cur_lbl, boot_en, hover_tag == Some("combo"), false, s, pal);
        y1 += spx(30, s);

        let spin_w = spx(58, s);
        let sec_w = spx(54, s);
        let chk_w = giw - spin_w - sec_w - spx(12, s);
        let (asc, desc, _) = ctx.text.line_metrics(UI_FONT_LPX, s, FontRole::UiRegular);
        let row_h = spx(24, s);
        hits.chk_list = draw_checkbox(&mut dlg.surf, ctx.text, gx, y1 + spx(3, s), chk_w, "Time to display list of operating systems:", list_on, boot_en, hover_tag == Some("chk_list"), s, pal);
        let spin1_r = Rect::new(gx + chk_w + spx(4, s), y1, spin_w, row_h);
        let (u1, d1) = draw_spinbox(&mut dlg.surf, ctx.text, spin1_r, list_time, boot_en && list_on, hover_tag == Some("s1u"), hover_tag == Some("s1d"), false, s, pal);
        hits.spin_list_up = u1;
        hits.spin_list_dn = d1;
        dlg.surf.draw_text(ctx.text, spin1_r.x + spin_w + spx(6, s), y1 + (row_h - (asc + desc)) / 2 + asc, gx + giw, "seconds", UI_FONT_LPX, s, FontRole::UiRegular, pal.text);

        y1 += row_h + spx(6, s);
        hits.chk_rec = draw_checkbox(&mut dlg.surf, ctx.text, gx, y1 + spx(3, s), chk_w, "Time to display recovery options when needed:", rec_on, boot_en, hover_tag == Some("chk_rec"), s, pal);
        let spin2_r = Rect::new(gx + chk_w + spx(4, s), y1, spin_w, row_h);
        let (u2, d2) = draw_spinbox(&mut dlg.surf, ctx.text, spin2_r, rec_time, boot_en && rec_on, hover_tag == Some("s2u"), hover_tag == Some("s2d"), false, s, pal);
        hits.spin_rec_up = u2;
        hits.spin_rec_dn = d2;
        dlg.surf.draw_text(ctx.text, spin2_r.x + spin_w + spx(6, s), y1 + (row_h - (asc + desc)) / 2 + asc, gx + giw, "seconds", UI_FONT_LPX, s, FontRole::UiRegular, pal.text);

        y1 += row_h + spx(6, s);
        if !forced_note.is_empty() {
            y1 += draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y1, giw, &forced_note, UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
            y1 += spx(4, s);
        }
        hits.chk_osp = draw_checkbox(&mut dlg.surf, ctx.text, gx, y1, giw, "Show other operating systems at startup", osp_on, osp_en, hover_tag == Some("chk_osp"), s, pal);
        y1 += spx(22, s);
        let probe_w = spx(122, s);
        let bh = spx(24, s);
        hits.btn_probe = Rect::new(gx + giw - probe_w, y1, probe_w, bh);
        let osp_h = draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y1, giw - probe_w - spx(8, s), &osp_found_text, UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, hits.btn_probe, "Look for them now...", s, pal, osp_en, false, hover_tag == Some("probe"), false, false);
        // The frame grows with its text (long os-prober results, the forced-menu note).
        let g1_h = fit_group_height(g1_min, g1_r.y, y1 + osp_h.max(bh), spx(10, s));
        draw_group_box(&mut dlg.surf, ctx.text, Rect::new(pad, cy, gw, g1_h), "System startup", pal.dialog, s, pal, true);

        // ---- Group 2: Dual boot clock ----
        cy += g1_h + spx(8, s);
        let g2_r = Rect::new(pad, cy, gw, spx(172, s));
        let mut y2 = g2_r.y + spx(18, s);
        y2 += draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y2, giw, rtc_now_text, UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
        y2 += spx(6, s);
        hits.rad_local = draw_radio(&mut dlg.surf, ctx.text, gx, y2, giw, "Hardware clock in local time", local_rtc, clk_en, hover_tag == Some("rl"), s, pal);
        y2 += spx(20, s);
        hits.rad_utc = draw_radio(&mut dlg.surf, ctx.text, gx, y2, giw, "Hardware clock in UTC (requires RealTimeIsUniversal on the other OS)", !local_rtc, clk_en, hover_tag == Some("ru"), s, pal);
        y2 += spx(24, s);
        let reg_w = spx(122, s);
        hits.btn_reg = Rect::new(gx + giw - reg_w, y2, reg_w, bh);
        let reg_note_h = draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            gx,
            y2,
            giw - reg_w - spx(8, s),
            "Dual-boot systems may keep the hardware clock in local time while Linux uses UTC; when they differ, the clock is hours off after switching. For UTC, import the saved file and restart.",
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text_dim,
        );
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, hits.btn_reg, "Save registry file...", s, pal, true, false, hover_tag == Some("reg"), false, false);
        // A multi-line clock status (e.g. timedated cannot be reached) pushes the note down:
        // the frame grows with it instead of cutting through the last line.
        let g2_h = fit_group_height(g2_r.h, g2_r.y, y2 + reg_note_h.max(bh), spx(10, s));
        draw_group_box(&mut dlg.surf, ctx.text, Rect::new(g2_r.x, g2_r.y, g2_r.w, g2_h), "Dual boot: keep the clock in step", pal.dialog, s, pal, true);

        // ---- Group 3: System failure (read-only / greyed 1:1) ----
        cy += g2_h + spx(8, s);
        let g3_h = spx(226, s);
        let g3_r = Rect::new(pad, cy, gw, g3_h);
        draw_group_box(&mut dlg.surf, ctx.text, g3_r, "System failure", pal.dialog, s, pal, true);
        let mut y3 = g3_r.y + spx(18, s);
        draw_checkbox(&mut dlg.surf, ctx.text, gx, y3, giw, "Write an event to the system log", true, false, false, s, pal);
        y3 += spx(20, s);
        draw_checkbox(&mut dlg.surf, ctx.text, gx, y3, giw, "Automatically restart", true, false, false, s, pal);
        y3 += spx(24, s);
        let sub_r = Rect::new(gx, y3, giw, spx(124, s));
        draw_group_box(&mut dlg.surf, ctx.text, sub_r, "Write debugging information", pal.dialog, s, pal, true);
        let sx = sub_r.x + spx(8, s);
        let siw = sub_r.w - spx(16, s);
        let mut sy3 = sub_r.y + spx(18, s);
        draw_combo_box(&mut dlg.surf, ctx.text, Rect::new(sx, sy3, siw, spx(22, s)), "Automatic memory dump", false, false, false, s, pal);
        sy3 += spx(26, s);
        sy3 += draw_wrapped_text(&mut dlg.surf, ctx.text, sx, sy3, siw, "Dump file:", UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
        sy3 += spx(2, s);
        let mut df = TextInputState::new("/var/crash", 64);
        df.enabled = false;
        draw_text_input(&mut dlg.surf, ctx.text, Rect::new(sx, sy3, siw, spx(22, s)), &df, false, false, s, pal);
        sy3 += spx(26, s);
        draw_checkbox(&mut dlg.surf, ctx.text, sx, sy3, siw, "Overwrite any existing file", true, false, false, s, pal);
        sy3 += spx(18, s);
        draw_checkbox(&mut dlg.surf, ctx.text, sx, sy3, siw, "Disable automatic deletion of memory dumps when disk space is low", false, false, false, s, pal);

        y3 += sub_r.h + spx(6, s);
        draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            gx,
            y3,
            giw,
            "kdump is not installed, so Linux keeps no crash dumps here; after a kernel panic the PC restarts as the kernel decides.",
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text_dim,
        );

        cy += g3_h + spx(6, s);
        if !status_text.is_empty() {
            cy += draw_wrapped_text(&mut dlg.surf, ctx.text, pad, cy, gw, status_text, UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
        }
        let content_h = (cy + scroll_y + spx(10, s)).max(body_h);
        let sb_w = spx(14, s);
        let sbx = w - sb_w;
        hits.sb = VScrollbar::compute(
            sbx,
            0,
            sb_w,
            body_h,
            body_h,
            content_h,
            scroll_y,
            spx(24, s),
            (14.0 * s).round() as i32,
        );
        if let Some(sb) = hits.sb {
            dlg.surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
            let thumb_col = if hits.sb_drag.is_some() {
                pal.scroll_handle_active
            } else if hits.sb_hover {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            let b = bdr_px(s);
            dlg.surf.fill_rect(
                sb.track_x + b,
                sb.thumb_y,
                (sb.track_w - b * 2).max(1),
                sb.thumb_h,
                thumb_col,
            );
        }

        // Fixed bottom strip (painted over scroll content cleanly)
        dlg.surf.fill_rect(0, body_h, w, strip_h, pal.dialog);
        let bw = spx(75, s);
        let pw = spx(108, s);
        let bgap = spx(6, s);
        let by = body_h + (strip_h - bh) / 2;
        hits.btn_cancel = Rect::new(w - pad - bw, by, bw, bh);
        hits.btn_ok = Rect::new(hits.btn_cancel.x - bgap - bw, by, bw, bh);
        hits.btn_preview = Rect::new(hits.btn_ok.x - bgap - pw, by, pw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, hits.btn_preview, "Show changes...", s, pal, boot_res.is_some(), false, hover_tag == Some("preview"), false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, hits.btn_ok, "OK", s, pal, boot_en || clk_en, true, hover_tag == Some("ok"), false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, hits.btn_cancel, "Cancel", s, pal, true, false, hover_tag == Some("cancel"), false, false);
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
    if let Some(sp) = shot_path {
        let _ = dlg.surf.save_png(sp);
        return;
    }
    dlg.map();
    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);

    let mut enter_click: Option<Event> = None;
    loop {
        let ev = match enter_click.take() {
            Some(ev) => ev,
            None => {
                let Ok(ev) = ctx.conn.wait_for_event() else { break };
                ev
            }
        };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::ConfigureNotify(cn) if cn.window == dlg.win => {
                let (nw, nh) = (cn.width as u32, cn.height as u32);
                if (nw, nh) != (dlg.w, dlg.h) {
                    dlg.w = nw;
                    dlg.h = nh;
                    dlg.surf.ensure_size(ctx.conn, nw, nh);
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                if let (Some(grab), Some(sb)) = (hits.sb_drag, hits.sb) {
                    let ns = sb.drag_scroll(y, grab);
                    if ns != scroll_y {
                        scroll_y = ns;
                        paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                    }
                    continue;
                }
                let next_sb_hover = hits.sb.is_some_and(|sb| sb.hit_track(x, y));
                let sb_changed = next_sb_hover != hits.sb_hover;
                hits.sb_hover = next_sb_hover;
                let nh = if hits.btn_ok.contains(x, y) {
                    Some("ok")
                } else if hits.btn_cancel.contains(x, y) {
                    Some("cancel")
                } else if hits.btn_preview.contains(x, y) {
                    Some("preview")
                } else if hits.btn_reg.contains(x, y) {
                    Some("reg")
                } else if hits.btn_probe.contains(x, y) {
                    Some("probe")
                } else if hits.combo.contains(x, y) {
                    Some("combo")
                } else if hits.chk_list.contains(x, y) {
                    Some("chk_list")
                } else if hits.chk_rec.contains(x, y) {
                    Some("chk_rec")
                } else if hits.chk_osp.contains(x, y) {
                    Some("chk_osp")
                } else if hits.spin_list_up.contains(x, y) {
                    Some("s1u")
                } else if hits.spin_list_dn.contains(x, y) {
                    Some("s1d")
                } else if hits.spin_rec_up.contains(x, y) {
                    Some("s2u")
                } else if hits.spin_rec_dn.contains(x, y) {
                    Some("s2d")
                } else if hits.rad_local.contains(x, y) {
                    Some("rl")
                } else if hits.rad_utc.contains(x, y) {
                    Some("ru")
                } else {
                    None
                };
                if nh != hover_tag || sb_changed {
                    hover_tag = nh;
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                if hits.sb_drag.take().is_some() {
                    hits.sb_hover = hits.sb.is_some_and(|sb| sb.hit_track(br.event_x as i32, br.event_y as i32));
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    let max_sc = hits
                        .sb
                        .map(|sb| sb.max_scroll)
                        .unwrap_or_else(|| (spx(680, ctx.scale) - dlg.h as i32).max(0));
                    scroll_y = (scroll_y + if dir > 0 { -spx(24, ctx.scale) } else { spx(24, ctx.scale) }).clamp(0, max_sc);
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                    continue;
                }
                if bp.detail != 1 {
                    continue;
                }
                if let Some(sb) = hits.sb {
                    if let Some((grab, jump)) = sb.on_press(x, y) {
                        hits.sb_drag = Some(grab);
                        hits.sb_hover = true;
                        if let Some(ns) = jump {
                            scroll_y = ns;
                        }
                        paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                        continue;
                    }
                }
                if hits.btn_cancel.contains(x, y) {
                    break;
                }
                if hits.btn_reg.contains(x, y) {
                    let dest = paths::home_dir().join(rules::REG_NAME);
                    match fs::write(&dest, rules::reg_bytes()) {
                        Ok(()) => {
                            show_message_dialog(
                                ctx,
                                Some(dlg.win),
                                "Startup and Recovery",
                                &format!("Saved {}.\n\nIn the other OS: open it (double-click, Yes), then restart. From then on it keeps the hardware clock in UTC, as Linux does.", dest.display()),
                                None,
                                MsgIcon::Info,
                                &[("ok", "OK")],
                                "ok",
                                &mut |_| {},
                            );
                        }
                        Err(e) => {
                            show_message_dialog(
                                ctx,
                                Some(dlg.win),
                                "Startup and Recovery",
                                "The file was not saved.",
                                Some(&e.to_string()),
                                MsgIcon::Error,
                                &[("ok", "OK")],
                                "ok",
                                &mut |_| {},
                            );
                        }
                    }
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                    continue;
                }
                if boot_en && hits.combo.contains(x, y) && !entries.is_empty() {
                    let items: Vec<MenuItem> = entries
                        .iter()
                        .enumerate()
                        .map(|(i, (lbl, _))| MenuItem::action(i.to_string(), lbl.clone()))
                        .collect();
                    let (rx, ry) = root_pos_for(ctx.conn, dlg.win, hits.combo.x, hits.combo.y + hits.combo.h);
                    if let Some(id) = context_menu::show_context_menu_themed(ctx.conn, ctx.screen_num, ctx.text, ctx.icons, &items, rx, ry, ctx.scale, None, Some(ctx.pal.light)) {
                        if let Ok(idx) = id.parse::<usize>() {
                            if idx < entries.len() {
                                selected_idx = idx;
                            }
                        }
                    }
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                    continue;
                }
                if boot_en && hits.chk_list.contains(x, y) {
                    list_on = !list_on;
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if boot_en && list_on && hits.spin_list_up.contains(x, y) {
                    list_time = (list_time + 1).min(999);
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if boot_en && list_on && hits.spin_list_dn.contains(x, y) {
                    list_time = (list_time - 1).max(0);
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if boot_en && hits.chk_rec.contains(x, y) {
                    rec_on = !rec_on;
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if boot_en && rec_on && hits.spin_rec_up.contains(x, y) {
                    rec_time = (rec_time + 1).min(999);
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if boot_en && rec_on && hits.spin_rec_dn.contains(x, y) {
                    rec_time = (rec_time - 1).max(0);
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if osp_en && hits.chk_osp.contains(x, y) {
                    osp_on = !osp_on;
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if clk_en && hits.rad_local.contains(x, y) {
                    local_rtc = true;
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if clk_en && hits.rad_utc.contains(x, y) {
                    local_rtc = false;
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if osp_en && hits.btn_probe.contains(x, y) {
                    match helper.probe_others() {
                        Ok(val) => {
                            let found = val.as_array().cloned().unwrap_or_default();
                            let msg = if found.is_empty() {
                                "os-prober found no other operating system on this PC's drives.".into()
                            } else {
                                let lines: Vec<String> = found
                                    .iter()
                                    .map(|f| {
                                        format!(
                                            "{} on {}",
                                            f.get("name").and_then(Value::as_str).unwrap_or(""),
                                            f.get("device").and_then(Value::as_str).unwrap_or("")
                                        )
                                    })
                                    .collect();
                                format!("os-prober found:\n\n{}", lines.join("\n"))
                            };
                            show_message_dialog(ctx, Some(dlg.win), "Startup and Recovery", &msg, None, MsgIcon::Info, &[("ok", "OK")], "ok", &mut |_| {});
                        }
                        Err(e) if e.kind == "Dismissed" => {
                            status_text = "Nothing was changed: the password window was closed.".into();
                        }
                        Err(e) => {
                            show_message_dialog(ctx, Some(dlg.win), "Startup and Recovery", "os-prober could not look for other systems.", Some(&e.message), MsgIcon::Error, &[("ok", "OK")], "ok", &mut |_| {});
                        }
                    }
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if boot_res.is_some() && hits.btn_preview.contains(x, y) {
                    let mut req = serde_json::Map::new();
                    let cur_def = entries.get(selected_idx).map(|x| x.1.clone()).unwrap_or_default();
                    if cur_def != start_tuple.0 {
                        req.insert("default".into(), json!(cur_def));
                    }
                    req.insert("menu".into(), json!(list_on));
                    req.insert("timeout".into(), json!(if list_on { list_time } else { 0 }));
                    if (if rec_on { rec_time } else { 0 }) != (if start_tuple.3 { start_tuple.4 } else { 0 }) {
                        req.insert("recordfail_timeout".into(), json!(if rec_on { rec_time } else { 0 }));
                    }
                    if osp_en && osp_on != start_tuple.5 {
                        req.insert("os_prober".into(), json!(osp_on));
                    }
                    match helper.preview_boot(&req) {
                        Ok(diff) => {
                            show_diff_dialog(
                                ctx,
                                Some(dlg.win),
                                "Startup and Recovery",
                                "What OK would write to /etc/default/grub (then update-grub rebuilds the boot menu; it also looks for other systems with os-prober):",
                                &diff,
                                &mut |_| {},
                            );
                        }
                        Err(e) => {
                            show_message_dialog(ctx, Some(dlg.win), "Startup and Recovery", &e.message, None, MsgIcon::Error, &[("ok", "OK")], "ok", &mut |_| {});
                        }
                    }
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if (boot_en || clk_en) && hits.btn_ok.contains(x, y) {
                    let cur_def = entries.get(selected_idx).map(|x| x.1.clone()).unwrap_or_default();
                    let mut req = serde_json::Map::new();
                    if boot_en {
                        if cur_def != start_tuple.0 {
                            req.insert("default".into(), json!(cur_def));
                        }
                        if (list_on, list_time) != (start_tuple.1, start_tuple.2) {
                            req.insert("menu".into(), json!(list_on));
                            req.insert("timeout".into(), json!(if list_on { list_time } else { 0 }));
                        }
                        if (rec_on, rec_time) != (start_tuple.3, start_tuple.4) {
                            req.insert("recordfail_timeout".into(), json!(if rec_on { rec_time } else { 0 }));
                        }
                        if osp_en && osp_on != start_tuple.5 {
                            req.insert("os_prober".into(), json!(osp_on));
                        }
                    }
                    let clk_chg = clk_en && local_rtc != init_local_rtc;
                    if req.is_empty() && !clk_chg {
                        break;
                    }
                    let mut stay_open = false;
                    if clk_chg {
                        let ok = show_red_warning_dialog(
                            ctx,
                            Some(dlg.win),
                            "Startup and Recovery",
                            "Change how the hardware clock keeps time?",
                            "Some operating systems read the hardware clock as local time, Linux as UTC (world time). When they disagree, the clock is off by your time zone's hours after switching systems.",
                            &[
                                if local_rtc {
                                    "Hardware clock in local time: another OS then shows the right time with no change there.".into()
                                } else {
                                    "Hardware clock in UTC: another OS needs the registry file (RealTimeIsUniversal=1), or its clock is off by your time zone's hours.".into()
                                },
                                "You are asked for your password (timedated).".into(),
                            ],
                            None,
                            None,
                            "Change",
                            &mut |_| {},
                        );
                        if !ok {
                            paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                            continue;
                        }
                        match TimedatedClient.set_local_rtc(local_rtc) {
                            Ok(()) => {
                                log_change("clock", &[], &[], &[]);
                                if !local_rtc {
                                    stay_open = true;
                                    rtc_now_text = "Now: UTC, as Linux keeps it; dual-boot OS needs RealTimeIsUniversal=1 to agree.".into();
                                    status_text = "The hardware clock keeps UTC now. Save the registry file with \"Save registry file...\" below; OK closes this window.".into();
                                    show_message_dialog(
                                        ctx,
                                        Some(dlg.win),
                                        "Startup and Recovery",
                                        "The hardware clock now keeps UTC.\n\nSave the registry file (the button in this dialog) and import it in the other OS, or its clock is off after the next switch.",
                                        None,
                                        MsgIcon::Info,
                                        &[("ok", "OK")],
                                        "ok",
                                        &mut |_| {},
                                    );
                                }
                            }
                            Err(e) => {
                                status_text = if e.kind == "Dismissed" {
                                    "Nothing was changed: the password window was closed.".into()
                                } else {
                                    format!("The clock mode was not changed: {}", e.message)
                                };
                                paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                                continue;
                            }
                        }
                    }
                    if !req.is_empty() {
                        let ok = show_red_warning_dialog(
                            ctx,
                            Some(dlg.win),
                            "Startup and Recovery",
                            "Change how this PC starts?",
                            "A wrong default can start another system instead of this one.",
                            &[
                                "/etc/default/grub is copied first; update-grub then rebuilds the boot menu, and if it fails both files are put back.".into(),
                                "You are asked for your password every time.".into(),
                            ],
                            None,
                            None,
                            "Change",
                            &mut |_| {},
                        );
                        if !ok {
                            paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                            continue;
                        }
                        req.insert("base".into(), json!(base_hash));
                        match helper.set_boot(&req) {
                            Ok(_) => {
                                log_change("boot", &[], &[], &[]);
                                show_message_dialog(ctx, Some(dlg.win), "Startup and Recovery", "The boot menu was rebuilt.", None, MsgIcon::Info, &[("ok", "OK")], "ok", &mut |_| {});
                            }
                            Err(e) => {
                                status_text = if e.kind == "Dismissed" {
                                    "Nothing was changed: the password window was closed.".into()
                                } else {
                                    format!("The boot menu was not changed: {}", e.message)
                                };
                                paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                                continue;
                            }
                        }
                    }
                    if !stay_open {
                        break;
                    }
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    break;
                }
                // Enter = the default OK button; the click path keeps its own enabled checks.
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    enter_click = Some(click_at_center(dlg.win, hits.btn_ok, kp.time));
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Performance Options (`--performance`) + Virtual Memory
// ---------------------------------------------------------------------------

const EFFECTS: &[(&str, &str, bool)] = &[
    ("anim_controls", "Animate controls and elements inside windows", false),
    ("anim_windows", "Animate windows when minimizing and maximizing", false),
    ("anim_taskbar", "Animations in the taskbar", false),
    ("peek", "Enable Peek", false),
    ("fade_menus", "Fade or slide menus into view", false),
    ("fade_tips", "Fade or slide ToolTips into view", false),
    ("fade_items", "Fade out menu items after clicking", false),
    ("taskbar_thumbs", "Save taskbar thumbnail previews", false),
    ("pointer_shadow", "Show shadows under mouse pointer", false),
    ("window_shadow", "Show shadows under windows", false),
    ("thumbnails", "Show thumbnails instead of icons", true),
    ("rubber_band", "Show translucent selection rectangle", false),
    ("drag_contents", "Show window contents while dragging", true),
    ("combo_slide", "Slide open combo boxes", false),
    ("font_smoothing", "Smooth edges of screen fonts", true),
    ("smooth_scroll", "Smooth-scroll list boxes", false),
    ("icon_shadows", "Use drop shadows for icon labels on the desktop", true),
];

fn show_virtual_memory_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    swap: &SwapInfo,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let Ok(mut dlg) = ModalWin::create(ctx, parent, "Virtual Memory", 420, 440, false, None) else {
        return;
    };
    let mut ok_r = Rect::default();
    let mut cancel_r = Rect::default();
    let mut hover: Option<u8> = None;

    let rows: Vec<TableRowData> = swap
        .areas
        .iter()
        .map(|a| TableRowData {
            cells: vec![a.label.clone(), format!("{} (priority {})", a.size / 1_048_576, a.priority)],
            disabled: false,
            icon: None,
        })
        .collect();
    let tbl = TableState::default();

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 hover: Option<u8>,
                 ok_r: &mut Rect,
                 cancel_r: &mut Rect| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);
        let pad = spx(11, s);
        let gw = w - pad * 2;
        let mut cy = pad;
        draw_checkbox(&mut dlg.surf, ctx.text, pad, cy, gw, "Automatically manage paging file size for all drives", false, false, false, s, pal);
        cy += spx(24, s);

        let g1_h = spx(186, s);
        draw_group_box(&mut dlg.surf, ctx.text, Rect::new(pad, cy, gw, g1_h), "Paging file size for each drive", pal.dialog, s, pal, true);
        let gx = pad + spx(9, s);
        let giw = gw - spx(18, s);
        let mut y1 = cy + spx(18, s);
        draw_table(&mut dlg.surf, ctx.text, Rect::new(gx, y1, giw, spx(78, s)), &["Drive [Volume Label]", "Paging File Size (MB)"], &[230, 140], &rows, &tbl, s, pal);
        y1 += spx(84, s);
        let sel_lbl = swap.areas.first().map(|a| a.label.as_str()).unwrap_or("-");
        y1 += draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y1, giw, &format!("Selected drive:   {sel_lbl}"), UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
        y1 += spx(4, s);
        draw_radio(&mut dlg.surf, ctx.text, gx, y1, giw, "Custom size:", false, false, false, s, pal);
        y1 += spx(18, s);
        draw_radio(&mut dlg.surf, ctx.text, gx, y1, giw, "System managed size", false, false, false, s, pal);
        y1 += spx(18, s);
        draw_radio(&mut dlg.surf, ctx.text, gx, y1, giw, "No paging file", false, false, false, s, pal);

        cy += g1_h + spx(8, s);
        let g2_h = spx(106, s);
        draw_group_box(&mut dlg.surf, ctx.text, Rect::new(pad, cy, gw, g2_h), "Total paging file size for all drives", pal.dialog, s, pal, true);
        let mut y2 = cy + spx(18, s);
        for (a, b) in [
            ("Minimum allowed:", "0 MB".to_string()),
            ("Recommended:", format!("{} MB", swap.ram / 1_048_576 / 4)),
            ("Currently allocated:", format!("{} MB", swap.total / 1_048_576)),
            ("Swappiness / page-cluster:", format!("{} / {}", swap.swappiness, swap.page_cluster)),
        ] {
            draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y2, giw, &format!("{a:<28} {b}"), UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
            y2 += spx(19, s);
        }

        cy += g2_h + spx(8, s);
        draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            pad,
            cy,
            gw,
            "Swap is tuned by hand; it is shown here, not changed.",
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text_dim,
        );

        let bw = spx(75, s);
        let bh = spx(24, s);
        let by = h - spx(10, s) - bh;
        *cancel_r = Rect::new(w - pad - bw, by, bw, bh);
        *ok_r = Rect::new(cancel_r.x - spx(6, s) - bw, by, bw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *ok_r, "OK", s, pal, true, true, hover == Some(1), false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *cancel_r, "Cancel", s, pal, true, false, hover == Some(2), false, false);
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, hover, &mut ok_r, &mut cancel_r);
    dlg.map();
    paint(&mut dlg, ctx, hover, &mut ok_r, &mut cancel_r);

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else { break };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, hover, &mut ok_r, &mut cancel_r);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                let nh = if ok_r.contains(x, y) { Some(1) } else if cancel_r.contains(x, y) { Some(2) } else { None };
                if nh != hover {
                    hover = nh;
                    paint(&mut dlg, ctx, hover, &mut ok_r, &mut cancel_r);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if ok_r.contains(x, y) || cancel_r.contains(x, y) {
                    break;
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE || sym == XK_RETURN || sym == XK_KP_ENTER {
                    break;
                }
            }
            _ => {}
        }
    }
}

pub fn show_performance_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    shot_path: Option<&Path>,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let Ok(mut dlg) = ModalWin::create(
        ctx,
        parent,
        "Performance Options",
        445,
        548,
        false,
        if parent.is_none() { Some("performance") } else { None },
    ) else {
        return;
    };

    let gate = sysbus::gate();
    let swap = sysinfo::swaps();
    let state0 = sysinfo::effects();
    let mut eff_vals: BTreeMap<String, bool> = BTreeMap::new();
    for &(k, _, real) in EFFECTS {
        if real {
            eff_vals.insert(k.to_string(), state0.get(k).and_then(|x| *x).unwrap_or(false));
        }
    }
    let mut mit_state = sysinfo::mitigations();
    let mut mit_want_on = mit_state.next_boot;
    let nx_ok = rules::read_text(Path::new("/proc/cpuinfo")).contains(" nx ");

    let mut active_tab = 0usize;
    let mut preset_idx = 3usize; // 0=auto,1=appearance,2=performance,3=custom
    let mut tab_rects: Vec<Rect> = Vec::new();
    let mut radio_rects: Vec<Rect> = Vec::new();
    let mut eff_rects: Vec<(String, Rect, bool)> = Vec::new();
    let mut vm_btn = Rect::default();
    let mut mit_on_r = Rect::default();
    let mut mit_off_r = Rect::default();
    let mut ok_r = Rect::default();
    let mut cancel_r = Rect::default();
    let mut apply_r = Rect::default();
    let mut vuln_r = Rect::default();
    let mut vtbl = TableState::default();
    let mut hover_tab: Option<usize> = None;

    let has_changes = |eff_vals: &BTreeMap<String, bool>, mit_want_on: bool, mit_state: &rules::MitigationsState| -> bool {
        if gate.is_some() {
            return false;
        }
        let eff_chg = eff_vals.iter().any(|(k, &v)| state0.get(k).and_then(|x| *x).map(|o| o != v).unwrap_or(false));
        let mit_chg = mit_want_on != mit_state.next_boot && mit_state.helper_installed;
        eff_chg || mit_chg
    };

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 active_tab: usize,
                 preset_idx: usize,
                 eff_vals: &BTreeMap<String, bool>,
                 mit_want_on: bool,
                 mit_state: &rules::MitigationsState,
                 hover_tab: Option<usize>,
                 tab_rects: &mut Vec<Rect>,
                 radio_rects: &mut Vec<Rect>,
                 eff_rects: &mut Vec<(String, Rect, bool)>,
                 vm_btn: &mut Rect,
                 mit_on_r: &mut Rect,
                 mit_off_r: &mut Rect,
                 ok_r: &mut Rect,
                 cancel_r: &mut Rect,
                 apply_r: &mut Rect,
                 vuln_r: &mut Rect,
                 vtbl: &TableState| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);

        let pad = spx(8, s);
        let strip_h = spx(40, s);
        let titles = ["Visual Effects", "Advanced", "Data Execution Prevention", "CPU Mitigations"];
        let (tr, pane) = draw_tab_widget(&mut dlg.surf, ctx.text, pad, pad, w - pad * 2, h - pad - strip_h, &titles, active_tab, hover_tab, s, pal);
        *tab_rects = tr;

        radio_rects.clear();
        eff_rects.clear();
        let px_in = spx(10, s);
        let x = pane.x + px_in;
        let pw = pane.w - px_in * 2;
        let mut cy = pane.y + px_in;

        match active_tab {
            0 => {
                cy += draw_wrapped_text(
                    &mut dlg.surf,
                    ctx.text,
                    x,
                    cy,
                    pw,
                    "Select the settings you want to use for the appearance and performance of NFUA OS on this computer.",
                    UI_FONT_LPX,
                    s,
                    FontRole::UiRegular,
                    pal.text,
                );
                cy += spx(6, s);
                let labels = [
                    "Let NFUA OS choose what's best for my computer",
                    "Adjust for best appearance",
                    "Adjust for best performance",
                    "Custom:",
                ];
                for (i, lbl) in labels.iter().enumerate() {
                    let r = draw_radio(&mut dlg.surf, ctx.text, x, cy, pw, lbl, preset_idx == i, gate.is_none(), false, s, pal);
                    radio_rects.push(r);
                    cy += spx(19, s);
                }
                cy += spx(4, s);
                let list_h = spx(17, s) * EFFECTS.len() as i32 + spx(8, s);
                let lr = Rect::new(x, cy, pw, list_h);
                dlg.surf.fill_rect(lr.x, lr.y, lr.w, lr.h, pal.table);
                dlg.surf.stroke_rect(lr.x, lr.y, lr.w, lr.h, bdr_px(s), pal.field_border);
                let mut ey = lr.y + spx(4, s);
                for &(k, lbl, real) in EFFECTS {
                    let avail = real && state0.get(k).and_then(|x| *x).is_some() && gate.is_none();
                    let checked = real && *eff_vals.get(k).unwrap_or(&false);
                    let rr = draw_checkbox(&mut dlg.surf, ctx.text, lr.x + spx(6, s), ey, lr.w - spx(12, s), lbl, checked, avail, false, s, pal);
                    eff_rects.push((k.to_string(), rr, avail));
                    ey += spx(17, s);
                }
                cy += list_h + spx(6, s);
                draw_wrapped_text(
                    &mut dlg.surf,
                    ctx.text,
                    x,
                    cy,
                    pw,
                    "Greyed: there is nothing on this desktop for it to switch (point at one to see why). The window compositor stays off.",
                    UI_FONT_LPX,
                    s,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
            1 => {
                let g1_h = spx(116, s);
                draw_group_box(&mut dlg.surf, ctx.text, Rect::new(x, cy, pw, g1_h), "Processor scheduling", pal.page, s, pal, true);
                let gx = x + spx(9, s);
                let giw = pw - spx(18, s);
                let mut y1 = cy + spx(18, s);
                y1 += draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y1, giw, "Choose how to allocate processor resources.", UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
                y1 += spx(6, s);
                y1 += draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y1, giw, "Adjust for best performance of:", UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
                y1 += spx(4, s);
                draw_radio(&mut dlg.surf, ctx.text, gx, y1, giw, "Programs", true, false, false, s, pal);
                y1 += spx(20, s);
                draw_radio(&mut dlg.surf, ctx.text, gx, y1, giw, "Background services", false, false, false, s, pal);

                cy += g1_h + spx(10, s);
                let g2_h = spx(118, s);
                draw_group_box(&mut dlg.surf, ctx.text, Rect::new(x, cy, pw, g2_h), "Virtual memory", pal.page, s, pal, true);
                let mut y2 = cy + spx(18, s);
                y2 += draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y2, giw, "A paging file is an area on the hard disk that NFUA OS uses as if it were RAM.", UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
                y2 += spx(10, s);
                y2 += draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y2, giw, &format!("Total paging file size for all drives:   {}", sysinfo::format_size(swap.total)), UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
                y2 += spx(10, s);
                let bw = spx(80, s);
                let bh = spx(24, s);
                *vm_btn = Rect::new(gx + giw - bw, y2, bw, bh);
                draw_button(&mut dlg.surf, ctx.text, ctx.icons, *vm_btn, "Change...", s, pal, true, false, false, false, false);
            }
            2 => {
                cy += draw_wrapped_text(&mut dlg.surf, ctx.text, x, cy, pw, "Data Execution Prevention (DEP) helps protect against damage from viruses and other security threats.", UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
                cy += spx(12, s);
                draw_radio(&mut dlg.surf, ctx.text, x, cy, pw, "Turn on DEP for essential NFUA OS programs and services only", false, false, false, s, pal);
                cy += spx(22, s);
                draw_radio(&mut dlg.surf, ctx.text, x, cy, pw, "Turn on DEP for all programs and services except those I select:", true, false, false, s, pal);
                let note = if nx_ok {
                    "Your computer's processor supports hardware-based DEP (the NX bit), and Linux uses it for all programs."
                } else {
                    "The NX bit was not found in /proc/cpuinfo."
                };
                draw_wrapped_text(&mut dlg.surf, ctx.text, x, pane.y + pane.h - spx(46, s), pw, note, UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
            }
            _ => {
                let g1_h = spx(76, s);
                draw_group_box(&mut dlg.surf, ctx.text, Rect::new(x, cy, pw, g1_h), "CPU security mitigations status", pal.page, s, pal, true);
                let gx = x + spx(9, s);
                let giw = pw - spx(18, s);
                let mut y1 = cy + spx(20, s);
                draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y1, giw, &format!("Current boot:   {}", mit_state.current_label), UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
                y1 += spx(20, s);
                let nxt = if mit_state.pending_reboot {
                    format!("{} (pending reboot)", mit_state.next_label)
                } else {
                    mit_state.next_label.clone()
                };
                draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y1, giw, &format!("Next boot:      {nxt}"), UI_FONT_LPX, s, FontRole::UiRegular, pal.text);

                cy += g1_h + spx(8, s);
                let g2_h = spx(172, s);
                draw_group_box(&mut dlg.surf, ctx.text, Rect::new(x, cy, pw, g2_h), "Boot policy (/etc/default/grub.d/60-nfua-mitigations.cfg)", pal.page, s, pal, true);
                let mut y2 = cy + spx(18, s);
                let mit_en = gate.is_none() && mit_state.helper_installed;
                *mit_on_r = draw_radio(&mut dlg.surf, ctx.text, gx, y2, giw, "On — Safe Default (recommended)", mit_want_on, mit_en, false, s, pal);
                y2 += spx(20, s);
                *mit_off_r = draw_radio(&mut dlg.surf, ctx.text, gx, y2, giw, "Off — Max Performance (mitigations=off)", !mit_want_on, mit_en, false, s, pal);
                y2 += spx(24, s);
                draw_wrapped_text(
                    &mut dlg.surf,
                    ctx.text,
                    gx,
                    y2,
                    giw,
                    "Trade-off disclosure: Disabling CPU mitigations stops hardware and kernel protections against speculative-execution and side-channel leaks. Changes require a reboot and administrator password.",
                    UI_FONT_LPX,
                    s,
                    FontRole::UiRegular,
                    pal.text_dim,
                );

                cy += g2_h + spx(8, s);
                let s_sum = &mit_state.summary;
                cy += draw_wrapped_text(
                    &mut dlg.surf,
                    ctx.text,
                    x,
                    cy,
                    pw,
                    &format!("Kernel CPU status: {} entries ({} mitigated, {} vulnerable, {} not affected)", s_sum.total, s_sum.mitigated, s_sum.vulnerable, s_sum.not_affected),
                    UI_FONT_LPX,
                    s,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                cy += spx(4, s);
                let vrows: Vec<TableRowData> = mit_state
                    .vulnerabilities
                    .iter()
                    .map(|v| TableRowData {
                        cells: vec![v.name.clone(), v.status.clone()],
                        disabled: false,
                        icon: None,
                    })
                    .collect();
                let rem_h = (pane.y + pane.h - cy - spx(8, s)).max(spx(60, s));
                *vuln_r = Rect::new(x, cy, pw, rem_h);
                draw_table(&mut dlg.surf, ctx.text, *vuln_r, &["Vulnerability", "Status"], &[125, 250], &vrows, vtbl, s, pal);
            }
        }

        let bw = spx(75, s);
        let bh = spx(24, s);
        let bgap = spx(6, s);
        let by = h - spx(8, s) - bh;
        *apply_r = Rect::new(w - pad - bw, by, bw, bh);
        *cancel_r = Rect::new(apply_r.x - bgap - bw, by, bw, bh);
        *ok_r = Rect::new(cancel_r.x - bgap - bw, by, bw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *ok_r, "OK", s, pal, true, true, false, false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *cancel_r, "Cancel", s, pal, true, false, false, false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *apply_r, "Apply", s, pal, has_changes(eff_vals, mit_want_on, mit_state), false, false, false, false);
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
    if let Some(sp) = shot_path {
        let _ = dlg.surf.save_png(sp);
        return;
    }
    dlg.map();
    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);

    let mut enter_click: Option<Event> = None;
    loop {
        let ev = match enter_click.take() {
            Some(ev) => ev,
            None => {
                let Ok(ev) = ctx.conn.wait_for_event() else { break };
                ev
            }
        };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                if active_tab == 3 && vtbl.sb_drag.is_some() {
                    if vtbl.sb_motion(vuln_r, true, mit_state.vulnerabilities.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    }
                    continue;
                }
                let sb_changed = active_tab == 3
                    && vtbl.sb_motion(vuln_r, true, mit_state.vulnerabilities.len(), ctx.scale, x, y);
                let nt = tab_rects.iter().position(|r| r.contains(x, y));
                if nt != hover_tab || sb_changed {
                    hover_tab = nt;
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                if vtbl.sb_release(br.event_x as i32, br.event_y as i32) {
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    if active_tab == 3 && vuln_r.contains(x, y) {
                        let vis = vtbl.visible_count(vuln_r, true, ctx.scale);
                        vtbl.scroll_by(if dir > 0 { -1 } else { 1 }, mit_state.vulnerabilities.len(), vis);
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    }
                    continue;
                }
                if bp.detail != 1 {
                    continue;
                }
                if active_tab == 3 && vtbl.sb_press(vuln_r, true, mit_state.vulnerabilities.len(), ctx.scale, x, y) {
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    continue;
                }
                if let Some(t) = tab_rects.iter().position(|r| r.contains(x, y)) {
                    active_tab = t;
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    continue;
                }
                if cancel_r.contains(x, y) {
                    break;
                }
                if active_tab == 0 && gate.is_none() {
                    if let Some(ri) = radio_rects.iter().position(|r| r.contains(x, y)) {
                        preset_idx = ri;
                        match ri {
                            0 => {
                                eff_vals.insert("thumbnails".into(), true);
                                eff_vals.insert("drag_contents".into(), true);
                                eff_vals.insert("icon_shadows".into(), true);
                            }
                            1 => {
                                for v in eff_vals.values_mut() {
                                    *v = true;
                                }
                            }
                            2 => {
                                for v in eff_vals.values_mut() {
                                    *v = false;
                                }
                            }
                            _ => {}
                        }
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                        continue;
                    }
                    if let Some((k, _, avail)) = eff_rects.iter().find(|(_, r, _)| r.contains(x, y)) {
                        if *avail {
                            let cur = *eff_vals.get(k).unwrap_or(&false);
                            eff_vals.insert(k.clone(), !cur);
                            preset_idx = 3;
                            paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                            continue;
                        }
                    }
                } else if active_tab == 1 && vm_btn.contains(x, y) {
                    show_virtual_memory_dialog(ctx, Some(dlg.win), &swap, &mut |_| {});
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    continue;
                } else if active_tab == 3 && gate.is_none() && mit_state.helper_installed {
                    if mit_on_r.contains(x, y) {
                        mit_want_on = true;
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                        continue;
                    } else if mit_off_r.contains(x, y) {
                        mit_want_on = false;
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                        continue;
                    }
                }
                if ok_r.contains(x, y) || (apply_r.contains(x, y) && has_changes(&eff_vals, mit_want_on, &mit_state)) {
                    let close = ok_r.contains(x, y);
                    if gate.is_none() {
                        let ch: BTreeMap<String, bool> = eff_vals
                            .iter()
                            .filter(|(k, &v)| state0.get(*k).and_then(|x| *x).map(|o| o != v).unwrap_or(false))
                            .map(|(k, &v)| (k.clone(), v))
                            .collect();
                        if !ch.is_empty() {
                            let _ = sysinfo::set_effects(&ch);
                            let names: Vec<String> = ch.keys().cloned().collect();
                            log_change("effects", &names, &[], &[]);
                        }
                        if mit_want_on != mit_state.next_boot && mit_state.helper_installed {
                            let ok = show_red_warning_dialog(
                                ctx,
                                Some(dlg.win),
                                "CPU Security Mitigations",
                                if mit_want_on { "Enable CPU security mitigations (Safe Default)?" } else { "Disable CPU security mitigations (mitigations=off)?" },
                                if mit_want_on {
                                    "CPU speculative-execution mitigations will be restored to their safe defaults at the next boot."
                                } else {
                                    "Disabling mitigations removes speculative-execution protections to maximize CPU speed. Never run untrusted code in this mode."
                                },
                                &[
                                    "Creates an atomic backup and runs update-grub (auto-rollback on error).".into(),
                                    "Requires administrator authentication and a computer restart to take effect.".into(),
                                ],
                                None,
                                None,
                                "Change",
                                &mut |_| {},
                            );
                            if ok {
                                if HelperClient.set_mitigations(mit_want_on, &mit_state.base).is_ok() {
                                    mit_state = sysinfo::mitigations();
                                }
                            }
                        }
                    }
                    if close {
                        break;
                    }
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    break;
                }
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    enter_click = Some(click_at_center(dlg.win, ok_r, kp.time));
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// User Profiles Dialog (`--profiles`)
// ---------------------------------------------------------------------------

pub fn show_profiles_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    shot_path: Option<&Path>,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let Ok(mut dlg) = ModalWin::create(
        ctx,
        parent,
        "User Profiles",
        475,
        320,
        true,
        if parent.is_none() { Some("profiles") } else { None },
    ) else {
        return;
    };

    let host = rules::read_text(Path::new("/proc/sys/kernel/hostname"))
        .trim()
        .to_ascii_uppercase();
    let profs = sysinfo::profiles();
    let rows: Vec<TableRowData> = profs
        .iter()
        .map(|p| {
            let sz = p.size.map(sysinfo::format_size).unwrap_or_else(|| "—".into());
            let md = p.modified.map(sysinfo::format_date).unwrap_or_default();
            TableRowData {
                cells: vec![format!("{host}\\{}", p.name), sz, p.kind.clone(), p.status.clone(), md],
                disabled: false,
                icon: None,
            }
        })
        .collect();
    let mut tbl = TableState {
        selected: if rows.is_empty() { None } else { Some(0) },
        ..TableState::default()
    };
    let has_accounts = sysinfo::tool("nfua-accounts").is_some();

    let mut table_r = Rect::default();
    let mut link_r = Rect::default();
    let mut btns: Vec<(&'static str, Rect, bool)> = Vec::new();
    let mut hover_btn: Option<usize> = None;

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 tbl: &TableState,
                 hover_btn: Option<usize>,
                 table_r: &mut Rect,
                 link_r: &mut Rect,
                 btns: &mut Vec<(&'static str, Rect, bool)>| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);
        let pad = spx(11, s);
        let mut cy = pad;
        cy += draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            pad,
            cy,
            w - pad * 2,
            "User profiles contain settings for desktops and other information related to your sign-in. A different profile can be created on each computer you use, or you can select a roaming profile that is the same on every computer you use.",
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text,
        );
        cy += spx(8, s);
        cy += draw_wrapped_text(&mut dlg.surf, ctx.text, pad, cy, w - pad * 2, "Profiles stored on this computer:", UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
        cy += spx(6, s);

        let footer_h = spx(102, s);
        *table_r = Rect::new(pad, cy, w - pad * 2, (h - cy - footer_h).max(spx(90, s)));
        draw_table(
            &mut dlg.surf,
            ctx.text,
            *table_r,
            &["Name", "Size", "Type", "Status", "Modified"],
            &[150, 75, 58, 58, 95],
            &rows,
            tbl,
            s,
            pal,
        );

        let cur_prof = tbl.selected.and_then(|i| profs.get(i));
        btns.clear();
        let bh = spx(24, s);
        let bw = spx(85, s);
        let gap = spx(6, s);
        let row_y = table_r.y + table_r.h + spx(8, s);
        let mut bx = w - pad;
        let del_en = cur_prof.map(|p| has_accounts && !p.current).unwrap_or(false);
        let typ_en = cur_prof.is_some() && has_accounts;
        for &(k, lbl, en) in &[("copy", "Copy To", false), ("delete", "Delete", del_en), ("type", "Change Type", typ_en)] {
            bx -= bw;
            let r = Rect::new(bx, row_y, bw, bh);
            let idx = btns.len();
            draw_button(&mut dlg.surf, ctx.text, ctx.icons, r, lbl, s, pal, en, false, hover_btn == Some(idx), false, false);
            btns.push((k, r, en));
            bx -= gap;
        }

        let ly = row_y + bh + spx(8, s);
        *link_r = draw_link_button(&mut dlg.surf, ctx.text, ctx.icons, pad, ly, w - pad * 2, "To create new user accounts, open User Accounts in Control Panel.", s, pal, has_accounts, false, false);

        let sy = h - spx(10, s) - bh;
        let b75 = spx(75, s);
        let cancel_r = Rect::new(w - pad - b75, sy, b75, bh);
        let ok_r = Rect::new(cancel_r.x - gap - b75, sy, b75, bh);
        let oi = btns.len();
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, ok_r, "OK", s, pal, true, true, hover_btn == Some(oi), false, false);
        btns.push(("ok", ok_r, true));
        let ci = btns.len();
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, cancel_r, "Cancel", s, pal, true, false, hover_btn == Some(ci), false, false);
        btns.push(("cancel", cancel_r, true));
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
    if let Some(sp) = shot_path {
        let _ = dlg.surf.save_png(sp);
        return;
    }
    dlg.map();
    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else { break };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                if tbl.sb_drag.is_some() {
                    if tbl.sb_motion(table_r, true, rows.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                    }
                    continue;
                }
                let sb_changed = tbl.sb_motion(table_r, true, rows.len(), ctx.scale, x, y);
                let nh = btns.iter().position(|(_, r, _)| r.contains(x, y));
                if nh != hover_btn || sb_changed {
                    hover_btn = nh;
                    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                if tbl.sb_release(br.event_x as i32, br.event_y as i32) {
                    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    if table_r.contains(x, y) {
                        let vis = tbl.visible_count(table_r, true, ctx.scale);
                        tbl.scroll_by(if dir > 0 { -1 } else { 1 }, rows.len(), vis);
                        paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                    }
                    continue;
                }
                if bp.detail != 1 {
                    continue;
                }
                if tbl.sb_press(table_r, true, rows.len(), ctx.scale, x, y) {
                    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                    continue;
                }
                if table_r.contains(x, y) {
                    if let Some(r) = tbl.row_at(table_r, y, true, ctx.scale) {
                        if r < rows.len() {
                            tbl.selected = Some(r);
                            paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                        }
                    }
                    continue;
                }
                if has_accounts && link_r.contains(x, y) {
                    if let Some(p) = sysinfo::tool("nfua-accounts") {
                        let _ = sysinfo::launch_detached(&p, &[]);
                    }
                    continue;
                }
                if let Some((k, _, en)) = btns.iter().find(|(_, r, _)| r.contains(x, y)).copied() {
                    if !en {
                        continue;
                    }
                    match k {
                        "ok" | "cancel" => break,
                        "type" | "delete" => {
                            if let (Some(p), Some(prof)) = (sysinfo::tool("nfua-accounts"), tbl.selected.and_then(|i| profs.get(i))) {
                                let _ = sysinfo::launch_detached(&p, &["--page".into(), k.into(), prof.name.clone()]);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE || sym == XK_RETURN || sym == XK_KP_ENTER {
                    break;
                }
                if sym == XK_UP {
                    tbl.selected = tbl.selected.map(|i| i.saturating_sub(1));
                    let vis = tbl.visible_count(table_r, true, ctx.scale);
                    tbl.ensure_visible(rows.len(), vis);
                    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                } else if sym == XK_DOWN && !rows.is_empty() {
                    tbl.selected = Some(tbl.selected.map(|i| (i + 1).min(rows.len() - 1)).unwrap_or(0));
                    let vis = tbl.visible_count(table_r, true, ctx.scale);
                    tbl.ensure_visible(rows.len(), vis);
                    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Computer Name/Domain Changes Dialog + More... (DNS Suffix & NetBIOS)
// ---------------------------------------------------------------------------

pub fn show_name_changes_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    info: &ComputerInfo,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) -> bool {
    let Ok(mut dlg) = ModalWin::create(ctx, parent, "Computer Name/Domain Changes", 390, 355, false, None) else {
        return false;
    };
    let mut name_in = TextInputState::new(&info.static_name, 63);
    let mut name_r = Rect::default();
    let mut more_r = Rect::default();
    let mut ok_r = Rect::default();
    let mut cancel_r = Rect::default();
    let mut hover: Option<u8> = None;

    let validate = |s: &str| -> (bool, String) {
        let t = s.trim();
        if t.is_empty() {
            return (false, String::new());
        }
        if rules::check_hostname(t).is_err() {
            return (
                false,
                "The new computer name may contain only letters (a-z, A-Z), numbers (0-9) and hyphens (-), may not start or end with a hyphen and may not be only numbers.".into(),
            );
        }
        (true, String::new())
    };

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 name_in: &TextInputState,
                 hover: Option<u8>,
                 name_r: &mut Rect,
                 more_r: &mut Rect,
                 ok_r: &mut Rect,
                 cancel_r: &mut Rect| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);
        let pad = spx(11, s);
        let gw = w - pad * 2;
        let mut cy = pad;
        cy += draw_wrapped_text(&mut dlg.surf, ctx.text, pad, cy, gw, "You can change the name and the membership of this computer. Changes might affect access to network resources.", UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
        cy += spx(8, s);
        cy += draw_wrapped_text(&mut dlg.surf, ctx.text, pad, cy, gw, "Computer name:", UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
        cy += spx(4, s);
        *name_r = Rect::new(pad, cy, gw, spx(24, s));
        draw_text_input(&mut dlg.surf, ctx.text, *name_r, name_in, true, hover == Some(4), s, pal);
        cy += spx(30, s);
        cy += draw_wrapped_text(&mut dlg.surf, ctx.text, pad, cy, gw, &format!("Full computer name:  {}", name_in.text.trim()), UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
        cy += spx(4, s);
        let bw = spx(75, s);
        let bh = spx(24, s);
        *more_r = Rect::new(w - pad - bw, cy, bw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *more_r, "More...", s, pal, true, false, hover == Some(3), false, false);
        cy += bh + spx(10, s);

        let mg_h = spx(116, s);
        draw_group_box(&mut dlg.surf, ctx.text, Rect::new(pad, cy, gw, mg_h), "Member of", pal.dialog, s, pal, true);
        let gx = pad + spx(9, s);
        let giw = gw - spx(18, s);
        let mut my = cy + spx(18, s);
        draw_radio(&mut dlg.surf, ctx.text, gx, my, giw, "Domain:", false, false, false, s, pal);
        my += spx(20, s);
        let mut dom = TextInputState::new("", 64);
        dom.enabled = false;
        draw_text_input(&mut dlg.surf, ctx.text, Rect::new(gx, my, giw, spx(22, s)), &dom, false, false, s, pal);
        my += spx(26, s);
        draw_radio(&mut dlg.surf, ctx.text, gx, my, giw, "Workgroup:", true, false, false, s, pal);
        my += spx(20, s);
        let mut wg = TextInputState::new(info.workgroup.as_deref().unwrap_or("WORKGROUP"), 64);
        wg.enabled = false;
        draw_text_input(&mut dlg.surf, ctx.text, Rect::new(gx, my, giw, spx(22, s)), &wg, false, false, s, pal);

        cy += mg_h + spx(6, s);
        let (ok_en, prob) = validate(&name_in.text);
        if !prob.is_empty() {
            draw_wrapped_text(&mut dlg.surf, ctx.text, pad, cy, gw, &prob, UI_FONT_LPX, s, FontRole::UiRegular, pal.error_text);
        }

        let by = h - spx(10, s) - bh;
        *cancel_r = Rect::new(w - pad - bw, by, bw, bh);
        *ok_r = Rect::new(cancel_r.x - spx(6, s) - bw, by, bw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *ok_r, "OK", s, pal, ok_en, true, hover == Some(1), false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *cancel_r, "Cancel", s, pal, true, false, hover == Some(2), false, false);
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
    dlg.map();
    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else { break };
        crate::keymap::observe(ctx.conn, &ev);
        let mut submit = false;
        if dlg.is_delete(&ev) {
            return false;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                let nh = if ok_r.contains(x, y) {
                    Some(1)
                } else if cancel_r.contains(x, y) {
                    Some(2)
                } else if more_r.contains(x, y) {
                    Some(3)
                } else if name_r.contains(x, y) {
                    Some(4)
                } else {
                    None
                };
                if nh != hover {
                    hover = nh;
                    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if cancel_r.contains(x, y) {
                    return false;
                }
                if more_r.contains(x, y) {
                    let nb: String = name_in.text.trim().to_ascii_uppercase().chars().take(15).collect();
                    show_message_dialog(
                        ctx,
                        Some(dlg.win),
                        "DNS Suffix and NetBIOS Computer Name",
                        &format!("NetBIOS computer name: {nb}"),
                        Some("This name is used for interoperability with older computers and services (Samba's folder sharing)."),
                        MsgIcon::Info,
                        &[("ok", "OK")],
                        "ok",
                        &mut |_| {},
                    );
                    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                    continue;
                }
                if name_r.contains(x, y) {
                    name_in.place_cursor_from_x(x, name_r, ctx.text, ctx.scale, bp.state.contains(KeyButMask::SHIFT));
                    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                    continue;
                }
                if ok_r.contains(x, y) && validate(&name_in.text).0 {
                    submit = true;
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    return false;
                }
                // Enter = the default OK button (only while the name is valid, like the button).
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    submit = validate(&name_in.text).0;
                    if !submit {
                        continue;
                    }
                }
                if name_in.handle_key(&kp, ctx.keys, ctx.clip, ctx.conn, dlg.win) {
                    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                }
            }
            Event::SelectionRequest(req) => {
                ctx.clip.handle_selection_request(ctx.conn, &req);
            }
            Event::SelectionClear(cl) => ctx.clip.handle_selection_clear(&cl),
            _ => {}
        }
        if submit {
            let n = name_in.text.trim().to_string();
            if n == info.static_name {
                return false;
            }
            if n.len() > 15 {
                let nb: String = n.to_ascii_uppercase().chars().take(15).collect();
                let cont = show_message_dialog(
                    ctx,
                    Some(dlg.win),
                    "Computer Name/Domain Changes",
                    &format!("The computer name is longer than 15 characters. Older computers and folder sharing (Samba's NetBIOS name) will see it shortened to \"{nb}\". Do you want to continue?"),
                    None,
                    MsgIcon::Warning,
                    &[("yes", "Yes"), ("no", "No")],
                    "no",
                    &mut |_| {},
                );
                if cont.as_deref() != Some("yes") {
                    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                    continue;
                }
            }
            let old = if !info.kernel_name.is_empty() {
                &info.kernel_name
            } else {
                &info.static_name
            };
            let ok = show_red_warning_dialog(
                ctx,
                Some(dlg.win),
                "Computer Name/Domain Changes",
                &format!("Rename this computer to {n}?"),
                &format!("The new name takes effect when you restart the PC. Things that know this PC as {old}:"),
                &[
                    format!("Other computers: drive mappings and ssh known_hosts entries for {old} stop matching."),
                    format!("Devices and services on your network that use {old}.local."),
                    "A copy of /etc/hostname and /etc/hosts is kept first; you are asked for your password.".into(),
                ],
                None,
                None,
                "Rename",
                &mut |_| {},
            );
            if !ok {
                paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                continue;
            }
            match HelperClient.set_computer_name(&n, &info.base) {
                Ok(_) => {
                    log_change("hostname", &[], &[], &[]);
                    show_message_dialog(
                        ctx,
                        Some(dlg.win),
                        "Computer Name/Domain Changes",
                        "You must restart your computer to apply these changes.",
                        Some("Before restarting, save any open files and close all programs."),
                        MsgIcon::Info,
                        &[("ok", "OK")],
                        "ok",
                        &mut |_| {},
                    );
                    return true;
                }
                Err(e) => {
                    show_message_dialog(
                        ctx,
                        Some(dlg.win),
                        "Computer Name/Domain Changes",
                        &format!("The computer was not renamed.\n\n{}", e.message),
                        None,
                        MsgIcon::Error,
                        &[("ok", "OK")],
                        "ok",
                        &mut |_| {},
                    );
                }
            }
            paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_click_needs_the_same_row_within_the_window() {
        assert!(is_double_click(Some(("user", 2, 1000)), ("user", 2, 1400)));
        assert!(is_double_click(Some(("list", 0, u32::MAX - 100)), ("list", 0, 200)), "server time wraps");
        assert!(!is_double_click(None, ("user", 2, 1000)));
        assert!(!is_double_click(Some(("user", 2, 1000)), ("user", 3, 1100)));
        assert!(!is_double_click(Some(("user", 2, 1000)), ("system", 2, 1100)));
        assert!(!is_double_click(Some(("user", 2, 1000)), ("user", 2, 1000 + DOUBLE_CLICK_MS + 1)));
    }

    #[test]
    fn enter_becomes_a_left_click_in_the_default_button() {
        let Event::ButtonPress(bp) = click_at_center(42, Rect::new(100, 200, 150, 48), 7) else {
            panic!("not a button press");
        };
        assert_eq!((bp.event, bp.detail, bp.time), (42, 1, 7));
        assert_eq!((bp.event_x, bp.event_y), (175, 224));
        assert!(Rect::new(100, 200, 150, 48).contains(bp.event_x as i32, bp.event_y as i32));
    }

    #[test]
    fn group_frames_grow_with_their_text() {
        // Fits: the designed height stays.
        assert_eq!(fit_group_height(344, 100, 380, 20), 344);
        // A three-line clock error pushed the note to 520: the frame now reaches past it.
        assert_eq!(fit_group_height(344, 100, 520, 20), 440);
    }

    #[test]
    fn helper_hint_reads_as_one_sentence() {
        let t = helper_reason_text(sysbus::INSTALL_HINT);
        assert!(t.ends_with("installer (it reads the boot menu, which only root may read, and changes it)."), "{t}");
        assert!(!t.contains(". ("));
        assert_eq!(helper_reason_text("No helper"), "No helper (it reads the boot menu, which only root may read, and changes it).");
    }
}
