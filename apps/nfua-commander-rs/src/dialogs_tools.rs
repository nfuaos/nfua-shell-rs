//! Native 200% HiDPI MIT-SHM modal dialogs for NFUA Commander tools:
//! - Multi-Rename Tool (`Ctrl+M`)
//! - Compare by Content (`Ctrl+Shift+F2`)
//! - File Conflict Resolution (`ConflictDialog`)
//! - Live Byte-Level File Operation Progress Modal (with speed, ETA, Background, Cancel)
//! - Encrypted Archive Password Prompt
//! - Permissions (`chmod`) Editor
//! - `Open with…` Application Picker

use std::collections::VecDeque;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nfua_common_rs::i18n;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT,
    XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, InputFocus, KeyButMask, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::dialogs::{
    centered_dialog_pos, decode_key_char, draw_btn, draw_line, draw_line_cf, sc,
    setup_transient_dialog, show_message_dialog, wheel_scrolled,
};
use crate::fonts::CommanderFontEngine;
use crate::fs_model::{
    ConflictPrompt, ConflictResolution, FileOpProgress, RegionFormat,
};
use crate::settings::APP_NAME;
use crate::tools::{
    compare_files_by_content, compute_multi_rename, discover_open_with_apps, expand_desktop_exec,
    rename_many, CompareReport, DesktopAppEntry, DiffKind, MultiRenameConfig, MultiRenameItem,
    RenameCase,
};
use crate::ui::{Palette, Rect};

const XK_BACKSPACE: u32 = 0xff08;
const XK_DELETE: u32 = 0xffff;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_F7: u32 = 0xffc4;

#[derive(Clone)]
struct TextField {
    text: String,
    cursor: usize,
    sel_all: bool,
}

impl TextField {
    fn new(s: &str) -> Self {
        let len = s.chars().count();
        Self {
            text: s.to_string(),
            cursor: len,
            sel_all: false,
        }
    }

    fn set(&mut self, s: &str) {
        self.text = s.to_string();
        self.cursor = self.text.chars().count();
        self.sel_all = false;
    }

    fn handle_key(&mut self, ks: u32, ch: Option<char>, ctrl: bool, alt: bool) -> bool {
        if ctrl && (ks == b'a' as u32 || ks == b'A' as u32) {
            self.sel_all = true;
            return true;
        }
        match ks {
            XK_LEFT => {
                self.sel_all = false;
                self.cursor = self.cursor.saturating_sub(1);
                true
            }
            XK_RIGHT => {
                self.sel_all = false;
                self.cursor = (self.cursor + 1).min(self.text.chars().count());
                true
            }
            XK_HOME => {
                self.sel_all = false;
                self.cursor = 0;
                true
            }
            XK_END => {
                self.sel_all = false;
                self.cursor = self.text.chars().count();
                true
            }
            XK_BACKSPACE => {
                if self.sel_all {
                    self.text.clear();
                    self.cursor = 0;
                    self.sel_all = false;
                } else if self.cursor > 0 {
                    let mut v: Vec<char> = self.text.chars().collect();
                    let idx = (self.cursor - 1).min(v.len().saturating_sub(1));
                    if !v.is_empty() {
                        v.remove(idx);
                        self.text = v.into_iter().collect();
                        self.cursor = idx;
                    }
                }
                true
            }
            XK_DELETE => {
                if self.sel_all {
                    self.text.clear();
                    self.cursor = 0;
                    self.sel_all = false;
                } else {
                    let mut v: Vec<char> = self.text.chars().collect();
                    if self.cursor < v.len() {
                        v.remove(self.cursor);
                        self.text = v.into_iter().collect();
                    }
                }
                true
            }
            _ if !ctrl && !alt => {
                if let Some(c) = ch {
                    if self.sel_all {
                        self.text.clear();
                        self.cursor = 0;
                        self.sel_all = false;
                    }
                    let mut v: Vec<char> = self.text.chars().collect();
                    let pos = self.cursor.min(v.len());
                    v.insert(pos, c);
                    self.text = v.into_iter().collect();
                    self.cursor = pos + 1;
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_field(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    field: &TextField,
    focused: bool,
    masked: bool,
    pal: &Palette,
    lpx: f32,
    scale: f32,
) {
    surf.fill_rect(r.x, r.y, r.w, r.h, pal.base);
    surf.stroke_rect(
        r.x,
        r.y,
        r.w,
        r.h,
        if focused { 2 } else { 1 },
        if focused { pal.highlight } else { pal.mid },
    );
    let shown: String = if masked {
        "•".repeat(field.text.chars().count())
    } else {
        field.text.clone()
    };
    let pad = sc(6.0, scale);
    let inner_w = (r.w - pad * 2).max(4);
    if field.sel_all && focused && !shown.is_empty() {
        let tw = text
            .measure_width(&shown, lpx, scale, FontRole::UiRegular)
            .min(inner_w);
        surf.fill_rect(r.x + pad, r.y + sc(3.0, scale), tw, r.h - sc(6.0, scale), pal.highlight);
        draw_line(
            surf,
            text,
            &shown,
            r.x + pad,
            r.y + r.h / 2,
            inner_w,
            lpx,
            scale,
            FontRole::UiRegular,
            pal.highlighted_text,
        );
    } else {
        draw_line(
            surf,
            text,
            &shown,
            r.x + pad,
            r.y + r.h / 2,
            inner_w,
            lpx,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        if focused {
            let prefix: String = shown.chars().take(field.cursor).collect();
            let cx = r.x
                + pad
                + text
                    .measure_width(&prefix, lpx, scale, FontRole::UiRegular)
                    .min(inner_w);
            surf.fill_rect(cx, r.y + sc(4.0, scale), 1, r.h - sc(8.0, scale), pal.text);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_checkbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    checked: bool,
    pal: &Palette,
    lpx: f32,
    scale: f32,
) {
    let box_sz = sc(14.0, scale);
    let bx = r.x;
    let by = r.y + (r.h - box_sz) / 2;
    surf.fill_rect(bx, by, box_sz, box_sz, if checked { pal.highlight } else { pal.base });
    surf.stroke_rect(bx, by, box_sz, box_sz, 1, if checked { pal.highlight } else { pal.mid });
    if checked {
        draw_line(
            surf,
            text,
            "✓",
            bx + sc(2.0, scale),
            by + box_sz / 2,
            box_sz,
            lpx,
            scale,
            FontRole::UiBold,
            pal.highlighted_text,
        );
    }
    draw_line(
        surf,
        text,
        label,
        bx + box_sz + sc(6.0, scale),
        r.y + r.h / 2,
        (r.w - box_sz - sc(6.0, scale)).max(4),
        lpx,
        scale,
        FontRole::UiRegular,
        pal.window_text,
    );
}

// ===========================================================================
// 1. Encrypted Archive Password Prompt
// ===========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_password_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    archive_name: &str,
    wrong_previous: bool,
    on_host_expose: &mut dyn FnMut(),
) -> Option<String> {
    let w = sc(460.0, scale);
    let h = sc(168.0, scale);
    let (x, y) = centered_dialog_pos(conn, screen_num, parent, w, h);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w as u32,
        h as u32,
        w as u32,
        h as u32,
        None,
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION,
    ) else {
        return None;
    };
    setup_transient_dialog(conn, win.window, parent, i18n::tr("Archive Password"));
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let tkeys = crate::keytext::TextKeymap::from_connection(conn);
    let pal = Palette::for_mode(light);
    let pad = sc(16.0, scale);
    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");
    let bw = sc(92.0, scale).max(
        text.measure_width(ok_lbl, 11.0, scale, FontRole::UiRegular)
            .max(text.measure_width(cancel_lbl, 11.0, scale, FontRole::UiRegular))
            + sc(22.0, scale),
    );
    let bh = sc(28.0, scale);
    let btn_cancel = Rect::new(w - pad - bw, h - pad - bh, bw, bh);
    let btn_ok = Rect::new(btn_cancel.x - sc(8.0, scale) - bw, h - pad - bh, bw, bh);
    let inp_r = Rect::new(pad, sc(58.0, scale), w - pad * 2, sc(28.0, scale));

    let prompt = if wrong_previous {
        format!(
            "{} {} \"{archive_name}\":",
            i18n::tr("Incorrect archive password."),
            i18n::tr("Password:")
        )
    } else {
        format!(
            "{} {} \"{archive_name}\":",
            i18n::tr("Archive is password protected."),
            i18n::tr("Password:")
        )
    };
    let mut field = TextField::new("");
    let mut hover = 0u8;

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, field: &TextField, hover: u8| {
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, 1, pal.mid);
        draw_line(
            surf,
            text,
            &prompt,
            pad,
            sc(28.0, scale),
            w - pad * 2,
            11.0,
            scale,
            if wrong_previous { FontRole::UiBold } else { FontRole::UiRegular },
            if wrong_previous { pal.marked } else { pal.window_text },
        );
        draw_text_field(surf, text, inp_r, field, true, true, &pal, 11.0, scale);
        draw_btn(surf, text, btn_ok, ok_lbl, true, hover == 1, &pal, 11.0, scale);
        draw_btn(surf, text, btn_cancel, cancel_lbl, false, hover == 2, &pal, 11.0, scale);
    };

    render(&mut surf, text, &field, hover);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, win.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let mut result = None;
    while let Ok(ev) = conn.wait_for_event() {
        match ev {
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            Event::Expose(e) if e.window == parent && e.count == 0 => on_host_expose(),
            Event::ClientMessage(cm)
                if cm.window == win.window
                    && cm.type_ == win.wm_protocols
                    && cm.data.as_data32()[0] == win.wm_delete_window =>
            {
                break;
            }
            Event::MotionNotify(m) if m.event == win.window => {
                let nh = if btn_ok.contains(m.event_x as i32, m.event_y as i32) {
                    1
                } else if btn_cancel.contains(m.event_x as i32, m.event_y as i32) {
                    2
                } else {
                    0
                };
                if nh != hover {
                    hover = nh;
                    render(&mut surf, text, &field, hover);
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
            }
            Event::ButtonPress(bp) if bp.event == win.window && bp.detail == 1 => {
                let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                if btn_ok.contains(px, py) {
                    result = Some(field.text.clone());
                    break;
                }
                if btn_cancel.contains(px, py) {
                    break;
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let ctrl = kp.state.contains(KeyButMask::CONTROL);
                let alt = kp.state.contains(KeyButMask::MOD1);
                let ks = pkeys.group0_keysym(kp.detail);
                if ks == XK_ESCAPE {
                    break;
                }
                if ks == XK_RETURN || ks == XK_KP_ENTER {
                    result = Some(field.text.clone());
                    break;
                }
                let ch = decode_key_char(conn, &tkeys, kp.detail, kp.state);
                if field.handle_key(ks, ch, ctrl, alt) {
                    render(&mut surf, text, &field, hover);
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
            }
            _ => {}
        }
    }
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    result
}

// ===========================================================================
// 2. Multi-Rename Tool Dialog (Ctrl+M)
// ===========================================================================

/// Interactive Multi-Rename Tool modal (1:1 parity with `twincmd.py:4174-4391`).
/// Returns `true` if any files were renamed (or undone) so the caller reloads panels.
#[allow(clippy::too_many_arguments)]
pub fn show_multi_rename_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    initial_items: Vec<MultiRenameItem>,
    on_host_expose: &mut dyn FnMut(),
) -> bool {
    if initial_items.is_empty() {
        return false;
    }

    let pad = sc(14.0, scale);
    let row_h = sc(26.0, scale);
    let lbl_name = i18n::tr("Name mask:");
    let lbl_search = i18n::tr("Search for:");
    let lbl_ext = i18n::tr("Extension:");
    let lbl_replace = i18n::tr("Replace with:");
    let lbl_w = sc(136.0, scale).max(
        text.measure_width(lbl_name, 11.0, scale, FontRole::UiRegular)
            .max(text.measure_width(lbl_search, 11.0, scale, FontRole::UiRegular))
            + sc(12.0, scale),
    );
    let right_lbl_w = sc(96.0, scale).max(
        text.measure_width(lbl_ext, 11.0, scale, FontRole::UiRegular)
            .max(text.measure_width(lbl_replace, 11.0, scale, FontRole::UiRegular))
            + sc(12.0, scale),
    );
    let right_col_w = sc(210.0, scale);

    let lbl_re = i18n::tr("Regular expression");
    let lbl_cs = i18n::tr("Case sensitive");
    let chk_re_w = sc(148.0, scale)
        .max(sc(26.0, scale) + text.measure_width(lbl_re, 10.5, scale, FontRole::UiRegular) + sc(10.0, scale));
    let chk_cs_w = sc(130.0, scale)
        .max(sc(26.0, scale) + text.measure_width(lbl_cs, 10.5, scale, FontRole::UiRegular) + sc(10.0, scale));
    let max_case_w = [
        RenameCase::Unchanged,
        RenameCase::Lowercase,
        RenameCase::Uppercase,
        RenameCase::FirstLetterUpper,
        RenameCase::TitleCase,
    ]
    .iter()
    .map(|c| text.measure_width(i18n::tr(c.label()), 10.0, scale, FontRole::UiRegular))
    .max()
    .unwrap_or(0);
    let case_btn_w = sc(170.0, scale).max(max_case_w + sc(22.0, scale));

    let lbl_start = i18n::tr("Start:");
    let lbl_step = i18n::tr("Step:");
    let lbl_digits = i18n::tr("Digits:");
    let start_lw = sc(38.0, scale)
        .max(text.measure_width(lbl_start, 10.0, scale, FontRole::UiRegular) + sc(8.0, scale));
    let step_lw = sc(34.0, scale)
        .max(text.measure_width(lbl_step, 10.0, scale, FontRole::UiRegular) + sc(8.0, scale));
    let dig_lw = sc(40.0, scale)
        .max(text.measure_width(lbl_digits, 10.0, scale, FontRole::UiRegular) + sc(8.0, scale));

    let sp_btn = sc(22.0, scale);
    let sp_val = sc(40.0, scale);

    let lbl_btn_start = i18n::tr("Start!");
    let lbl_btn_undo = i18n::tr("Undo");
    let lbl_btn_undo_none = i18n::tr("Undo (—)");
    let lbl_btn_reset = i18n::tr("Reset");
    let lbl_btn_close = i18n::tr("Close");
    let bw_start = sc(100.0, scale)
        .max(text.measure_width(lbl_btn_start, 11.0, scale, FontRole::UiRegular) + sc(24.0, scale));
    let bw_undo = sc(86.0, scale).max(
        text.measure_width(lbl_btn_undo, 11.0, scale, FontRole::UiRegular)
            .max(text.measure_width(lbl_btn_undo_none, 11.0, scale, FontRole::UiRegular))
            + sc(24.0, scale),
    );
    let bw_reset = sc(86.0, scale)
        .max(text.measure_width(lbl_btn_reset, 11.0, scale, FontRole::UiRegular) + sc(24.0, scale));
    let bw_close = sc(92.0, scale)
        .max(text.measure_width(lbl_btn_close, 11.0, scale, FontRole::UiRegular) + sc(24.0, scale));

    let hint_txt = i18n::tr("[N] name   [N1-5] chars 1..5   [E] ext   [C] counter   [P] parent   [YMD] [hms] date/time");
    let row2_need_w = pad * 2
        + chk_re_w
        + sc(8.0, scale)
        + chk_cs_w
        + sc(8.0, scale)
        + case_btn_w
        + sc(18.0, scale)
        + start_lw
        + sp_btn
        + sp_val
        + sp_btn
        + sc(10.0, scale)
        + step_lw
        + sp_btn
        + sp_val
        + sp_btn
        + sc(10.0, scale)
        + dig_lw
        + sp_btn
        + sc(26.0, scale)
        + sp_btn;
    let row1_need_w = pad * 2 + lbl_w + sc(200.0, scale) + sc(20.0, scale) + right_lbl_w + right_col_w;
    let btns_need_w = pad * 2 + bw_start + bw_undo + bw_reset + bw_close + sc(32.0, scale);
    let hint_need_w = pad * 2 + text.measure_width(hint_txt, 10.0, scale, FontRole::UiRegular);

    let w = sc(960.0, scale)
        .max(row2_need_w)
        .max(row1_need_w)
        .max(btns_need_w)
        .max(hint_need_w);
    let h = sc(680.0, scale);
    let (x, y) = centered_dialog_pos(conn, screen_num, parent, w, h);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w as u32,
        h as u32,
        w as u32,
        h as u32,
        None,
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION,
    ) else {
        return false;
    };
    let title = format!("{} ({})", i18n::tr("Batch Rename"), initial_items.len());
    setup_transient_dialog(conn, win.window, parent, &title);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let tkeys = crate::keytext::TextKeymap::from_connection(conn);
    let pal = Palette::for_mode(light);

    let mut items = initial_items;
    let mut undo_stack: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut any_changed = false;
    let mut status_override: Option<String> = None;

    let mut f_name = TextField::new("[N]");
    let mut f_ext = TextField::new("[E]");
    let mut f_search = TextField::new("");
    let mut f_replace = TextField::new("");
    let mut use_regex = false;
    let mut case_sensitive = false;
    let mut case_mode = RenameCase::Unchanged;
    let mut c_start: i64 = 1;
    let mut c_step: i64 = 1;
    let mut c_digits: usize = 1;
    let mut focus_field: usize = 0; // 0=name, 1=ext, 2=search, 3=replace
    let mut scroll: usize = 0;

    let left_col_w = w - pad * 2 - lbl_w - right_lbl_w - right_col_w - sc(20.0, scale);

    let r_name = Rect::new(pad + lbl_w, pad, left_col_w, row_h);
    let r_ext = Rect::new(w - pad - right_col_w, pad, right_col_w, row_h);
    let y1 = pad + row_h + sc(8.0, scale);
    let r_search = Rect::new(pad + lbl_w, y1, left_col_w, row_h);
    let r_replace = Rect::new(w - pad - right_col_w, y1, right_col_w, row_h);

    let y2 = y1 + row_h + sc(10.0, scale);
    let r_chk_re = Rect::new(pad, y2, chk_re_w, row_h);
    let r_chk_cs = Rect::new(r_chk_re.x + r_chk_re.w + sc(8.0, scale), y2, chk_cs_w, row_h);
    let r_case_btn = Rect::new(r_chk_cs.x + r_chk_cs.w + sc(8.0, scale), y2, case_btn_w, row_h);

    let cx0 = r_case_btn.x + r_case_btn.w + sc(18.0, scale);
    let r_start_m = Rect::new(cx0 + start_lw, y2, sp_btn, row_h);
    let r_start_p = Rect::new(r_start_m.x + sp_btn + sp_val, y2, sp_btn, row_h);
    let cx1 = r_start_p.x + sp_btn + sc(10.0, scale);
    let r_step_m = Rect::new(cx1 + step_lw, y2, sp_btn, row_h);
    let r_step_p = Rect::new(r_step_m.x + sp_btn + sp_val, y2, sp_btn, row_h);
    let cx2 = r_step_p.x + sp_btn + sc(10.0, scale);
    let r_dig_m = Rect::new(cx2 + dig_lw, y2, sp_btn, row_h);
    let r_dig_p = Rect::new(r_dig_m.x + sp_btn + sc(26.0, scale), y2, sp_btn, row_h);

    let hint_y = y2 + row_h + sc(8.0, scale);
    let tbl_y = hint_y + sc(22.0, scale);
    let foot_h = sc(66.0, scale);
    let tbl_r = Rect::new(pad, tbl_y, w - pad * 2, (h - tbl_y - foot_h).max(sc(140.0, scale)));
    let tbl_hdr_h = sc(24.0, scale);
    let tbl_row_h = sc(22.0, scale);
    let vis_rows = ((tbl_r.h - tbl_hdr_h) / tbl_row_h).max(1) as usize;

    let bh = sc(28.0, scale);
    let by = h - pad - bh;
    let r_btn_start = Rect::new(pad, by, bw_start, bh);
    let r_btn_undo = Rect::new(r_btn_start.x + r_btn_start.w + sc(8.0, scale), by, bw_undo, bh);
    let r_btn_reset = Rect::new(r_btn_undo.x + r_btn_undo.w + sc(8.0, scale), by, bw_reset, bh);
    let r_btn_close = Rect::new(w - pad - bw_close, by, bw_close, bh);

    let build_cfg = |f_name: &TextField,
                     f_ext: &TextField,
                     f_search: &TextField,
                     f_replace: &TextField,
                     use_regex: bool,
                     case_sensitive: bool,
                     case_mode: RenameCase,
                     c_start: i64,
                     c_step: i64,
                     c_digits: usize| {
        MultiRenameConfig {
            mask_name: f_name.text.clone(),
            mask_ext: f_ext.text.clone(),
            search: f_search.text.clone(),
            replace: f_replace.text.clone(),
            use_regex,
            case_sensitive,
            case_mode,
            counter_start: c_start,
            counter_step: c_step,
            counter_digits: c_digits,
        }
    };

    let mut cfg = build_cfg(
        &f_name, &f_ext, &f_search, &f_replace, use_regex, case_sensitive, case_mode, c_start,
        c_step, c_digits,
    );
    let mut plan = compute_multi_rename(&items, &cfg);

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  f_name: &TextField,
                  f_ext: &TextField,
                  f_search: &TextField,
                  f_replace: &TextField,
                  use_regex: bool,
                  case_sensitive: bool,
                  case_mode: RenameCase,
                  c_start: i64,
                  c_step: i64,
                  c_digits: usize,
                  focus_field: usize,
                  scroll: usize,
                  plan: &crate::tools::MultiRenamePlan,
                  can_undo: bool,
                  status_override: &Option<String>| {
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, 1, pal.mid);

        draw_line(surf, text, lbl_name, pad, r_name.y + r_name.h / 2, lbl_w - 4, 11.0, scale, FontRole::UiRegular, pal.window_text);
        draw_text_field(surf, text, r_name, f_name, focus_field == 0, false, &pal, 11.0, scale);
        draw_line(surf, text, lbl_ext, r_ext.x - right_lbl_w, r_ext.y + r_ext.h / 2, right_lbl_w - 4, 11.0, scale, FontRole::UiRegular, pal.window_text);
        draw_text_field(surf, text, r_ext, f_ext, focus_field == 1, false, &pal, 11.0, scale);

        draw_line(surf, text, lbl_search, pad, r_search.y + r_search.h / 2, lbl_w - 4, 11.0, scale, FontRole::UiRegular, pal.window_text);
        draw_text_field(surf, text, r_search, f_search, focus_field == 2, false, &pal, 11.0, scale);
        draw_line(surf, text, lbl_replace, r_replace.x - right_lbl_w, r_replace.y + r_replace.h / 2, right_lbl_w - 4, 11.0, scale, FontRole::UiRegular, pal.window_text);
        draw_text_field(surf, text, r_replace, f_replace, focus_field == 3, false, &pal, 11.0, scale);

        draw_checkbox(surf, text, r_chk_re, lbl_re, use_regex, &pal, 10.5, scale);
        draw_checkbox(surf, text, r_chk_cs, lbl_cs, case_sensitive, &pal, 10.5, scale);
        draw_btn(surf, text, r_case_btn, i18n::tr(case_mode.label()), false, false, &pal, 10.0, scale);

        // Counter controls
        draw_line(surf, text, lbl_start, cx0, y2 + row_h / 2, start_lw - 2, 10.0, scale, FontRole::UiRegular, pal.window_text);
        draw_btn(surf, text, r_start_m, "−", false, false, &pal, 10.5, scale);
        draw_line(surf, text, &c_start.to_string(), r_start_m.x + sp_btn + sc(4.0, scale), y2 + row_h / 2, sp_val - sc(6.0, scale), 10.5, scale, FontRole::UiBold, pal.text);
        draw_btn(surf, text, r_start_p, "+", false, false, &pal, 10.5, scale);

        draw_line(surf, text, lbl_step, cx1, y2 + row_h / 2, step_lw - 2, 10.0, scale, FontRole::UiRegular, pal.window_text);
        draw_btn(surf, text, r_step_m, "−", false, false, &pal, 10.5, scale);
        draw_line(surf, text, &c_step.to_string(), r_step_m.x + sp_btn + sc(4.0, scale), y2 + row_h / 2, sp_val - sc(6.0, scale), 10.5, scale, FontRole::UiBold, pal.text);
        draw_btn(surf, text, r_step_p, "+", false, false, &pal, 10.5, scale);

        draw_line(surf, text, lbl_digits, cx2, y2 + row_h / 2, dig_lw - 2, 10.0, scale, FontRole::UiRegular, pal.window_text);
        draw_btn(surf, text, r_dig_m, "−", false, false, &pal, 10.5, scale);
        draw_line(surf, text, &c_digits.to_string(), r_dig_m.x + sp_btn + sc(4.0, scale), y2 + row_h / 2, sc(22.0, scale), 10.5, scale, FontRole::UiBold, pal.text);
        draw_btn(surf, text, r_dig_p, "+", false, false, &pal, 10.5, scale);

        draw_line(
            surf,
            text,
            hint_txt,
            pad,
            hint_y + sc(9.0, scale),
            w - pad * 2,
            10.0,
            scale,
            FontRole::UiRegular,
            pal.hidden,
        );

        // Preview table
        surf.fill_rect(tbl_r.x, tbl_r.y, tbl_r.w, tbl_r.h, pal.base);
        surf.fill_rect(tbl_r.x, tbl_r.y, tbl_r.w, tbl_hdr_h, pal.button);
        let mid_x = tbl_r.x + tbl_r.w / 2;
        draw_line(surf, text, i18n::tr("Old name"), tbl_r.x + sc(8.0, scale), tbl_r.y + tbl_hdr_h / 2, tbl_r.w / 2 - sc(12.0, scale), 10.5, scale, FontRole::UiBold, pal.window_text);
        draw_line(surf, text, i18n::tr("New name"), mid_x + sc(8.0, scale), tbl_r.y + tbl_hdr_h / 2, tbl_r.w / 2 - sc(12.0, scale), 10.5, scale, FontRole::UiBold, pal.window_text);
        surf.fill_rect(tbl_r.x, tbl_r.y + tbl_hdr_h, tbl_r.w, 1, pal.mid);
        surf.fill_rect(mid_x, tbl_r.y, 1, tbl_r.h, pal.mid);

        let end = (scroll + vis_rows).min(plan.rows.len());
        for (i, row) in plan.rows[scroll.min(end)..end].iter().enumerate() {
            let ry = tbl_r.y + tbl_hdr_h + 1 + i as i32 * tbl_row_h;
            if i % 2 == 1 {
                surf.fill_rect(tbl_r.x + 1, ry, tbl_r.w - 2, tbl_row_h, pal.alternate_base);
                surf.fill_rect(mid_x, ry, 1, tbl_row_h, pal.mid);
            }
            draw_line(surf, text, &row.old_name, tbl_r.x + sc(8.0, scale), ry + tbl_row_h / 2, tbl_r.w / 2 - sc(14.0, scale), 10.5, scale, FontRole::UiRegular, pal.text);
            let (new_disp, new_col) = if let Some(ref prob) = row.problem {
                (format!("{}   ← {}", row.new_name, i18n::tr_dyn(prob)), pal.marked)
            } else if row.changed {
                (row.new_name.clone(), pal.text)
            } else {
                (row.new_name.clone(), pal.hidden)
            };
            draw_line(surf, text, &new_disp, mid_x + sc(8.0, scale), ry + tbl_row_h / 2, tbl_r.w / 2 - sc(14.0, scale), 10.5, scale, FontRole::UiRegular, new_col);
        }
        surf.stroke_rect(tbl_r.x, tbl_r.y, tbl_r.w, tbl_r.h, 1, pal.mid);

        // Info line
        let info = if let Some(ref ov) = status_override {
            ov.clone()
        } else if let Some(ref err) = plan.error {
            if let Some(rest) = err.strip_prefix("Search expression: ") {
                format!("{} {rest}", i18n::tr("Search for:"))
            } else {
                i18n::tr_dyn(err).into_owned()
            }
        } else if plan.bad_count > 0 {
            format!("{}: {}", i18n::tr("Errors"), plan.bad_count)
        } else {
            format!("{}: {} / {}", i18n::tr("Count"), plan.changed_count, plan.rows.len())
        };
        let info_col = if plan.error.is_some() || plan.bad_count > 0 {
            pal.marked
        } else {
            pal.window_text
        };
        draw_line(surf, text, &info, pad, by - sc(16.0, scale), w - pad * 2, 10.5, scale, FontRole::UiRegular, info_col);

        let can_start = plan.error.is_none() && plan.bad_count == 0 && plan.changed_count > 0;
        draw_btn(surf, text, r_btn_start, lbl_btn_start, can_start, false, &pal, 11.0, scale);
        draw_btn(surf, text, r_btn_undo, if can_undo { lbl_btn_undo } else { lbl_btn_undo_none }, false, false, &pal, 11.0, scale);
        draw_btn(surf, text, r_btn_reset, lbl_btn_reset, false, false, &pal, 11.0, scale);
        draw_btn(surf, text, r_btn_close, lbl_btn_close, false, false, &pal, 11.0, scale);
    };

    render(
        &mut surf, text, &f_name, &f_ext, &f_search, &f_replace, use_regex, case_sensitive,
        case_mode, c_start, c_step, c_digits, focus_field, scroll, &plan, !undo_stack.is_empty(),
        &status_override,
    );
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, win.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    while let Ok(ev) = conn.wait_for_event() {
        let mut recompute = false;
        let mut need_draw = false;
        match ev {
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            Event::Expose(e) if e.window == parent && e.count == 0 => on_host_expose(),
            Event::ClientMessage(cm)
                if cm.window == win.window
                    && cm.type_ == win.wm_protocols
                    && cm.data.as_data32()[0] == win.wm_delete_window =>
            {
                break;
            }
            Event::ButtonPress(bp) if bp.event == win.window => {
                if matches!(bp.detail, 4..=7) {
                    let max_s = plan.rows.len().saturating_sub(vis_rows);
                    scroll = wheel_scrolled(scroll, max_s, bp.detail);
                    need_draw = true;
                } else if bp.detail == 1 {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    status_override = None;
                    if r_name.contains(px, py) {
                        focus_field = 0;
                        need_draw = true;
                    } else if r_ext.contains(px, py) {
                        focus_field = 1;
                        need_draw = true;
                    } else if r_search.contains(px, py) {
                        focus_field = 2;
                        need_draw = true;
                    } else if r_replace.contains(px, py) {
                        focus_field = 3;
                        need_draw = true;
                    } else if r_chk_re.contains(px, py) {
                        use_regex = !use_regex;
                        recompute = true;
                    } else if r_chk_cs.contains(px, py) {
                        case_sensitive = !case_sensitive;
                        recompute = true;
                    } else if r_case_btn.contains(px, py) {
                        case_mode = case_mode.next();
                        recompute = true;
                    } else if r_start_m.contains(px, py) {
                        c_start = (c_start - 1).max(0);
                        recompute = true;
                    } else if r_start_p.contains(px, py) {
                        c_start = (c_start + 1).min(999_999);
                        recompute = true;
                    } else if r_step_m.contains(px, py) {
                        c_step = (c_step - 1).max(1);
                        recompute = true;
                    } else if r_step_p.contains(px, py) {
                        c_step = (c_step + 1).min(9_999);
                        recompute = true;
                    } else if r_dig_m.contains(px, py) {
                        c_digits = c_digits.saturating_sub(1).max(1);
                        recompute = true;
                    } else if r_dig_p.contains(px, py) {
                        c_digits = (c_digits + 1).min(10);
                        recompute = true;
                    } else if r_btn_reset.contains(px, py) {
                        f_name.set("[N]");
                        f_ext.set("[E]");
                        f_search.set("");
                        f_replace.set("");
                        case_mode = RenameCase::Unchanged;
                        c_start = 1;
                        c_step = 1;
                        c_digits = 1;
                        recompute = true;
                    } else if r_btn_start.contains(px, py) {
                        if plan.error.is_none() && plan.bad_count == 0 && plan.changed_count > 0 {
                            let jobs: Vec<(PathBuf, PathBuf)> = items
                                .iter()
                                .zip(plan.rows.iter())
                                .filter(|(_, r)| r.changed)
                                .map(|(it, r)| (it.folder.join(&it.old_name), it.folder.join(&r.new_name)))
                                .collect();
                            let (done, errs) = rename_many(&jobs);
                            if !done.is_empty() {
                                any_changed = true;
                                undo_stack = done.iter().map(|(a, b)| (b.clone(), a.clone())).collect();
                                let map: std::collections::HashMap<PathBuf, PathBuf> =
                                    done.iter().cloned().collect();
                                for it in &mut items {
                                    let old_p = it.folder.join(&it.old_name);
                                    if let Some(new_p) = map.get(&old_p) {
                                        if let Some(nm) = new_p.file_name() {
                                            it.old_name = nm.to_string_lossy().into_owned();
                                        }
                                    }
                                }
                                f_name.set("[N]");
                                f_ext.set("[E]");
                                f_search.set("");
                                f_replace.set("");
                                case_mode = RenameCase::Unchanged;
                            }
                            status_override = Some(if errs.is_empty() {
                                format!("{} ({}) — {}", i18n::tr("Renamed."), done.len(), i18n::tr("Undo"))
                            } else {
                                format!(
                                    "{}: {}  ·  {}: {} ({})",
                                    i18n::tr("Renamed."),
                                    done.len(),
                                    i18n::tr("Errors"),
                                    errs.len(),
                                    errs[0]
                                )
                            });
                            recompute = true;
                        }
                    } else if r_btn_undo.contains(px, py) && !undo_stack.is_empty() {
                        let jobs = std::mem::take(&mut undo_stack);
                        let (done, errs) = rename_many(&jobs);
                        if !done.is_empty() {
                            any_changed = true;
                            let map: std::collections::HashMap<PathBuf, PathBuf> =
                                done.iter().cloned().collect();
                            for it in &mut items {
                                let cur_p = it.folder.join(&it.old_name);
                                if let Some(prev_p) = map.get(&cur_p) {
                                    if let Some(nm) = prev_p.file_name() {
                                        it.old_name = nm.to_string_lossy().into_owned();
                                    }
                                }
                            }
                        }
                        status_override = Some(if errs.is_empty() {
                            format!("{} ({})", i18n::tr("Undo"), done.len())
                        } else {
                            format!(
                                "{}: {}  ·  {}: {}",
                                i18n::tr("Undo"),
                                done.len(),
                                i18n::tr("Failed"),
                                errs.len()
                            )
                        });
                        recompute = true;
                    } else if r_btn_close.contains(px, py) {
                        break;
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let ctrl = kp.state.contains(KeyButMask::CONTROL);
                let alt = kp.state.contains(KeyButMask::MOD1);
                let ks = pkeys.group0_keysym(kp.detail);
                status_override = None;
                if ks == XK_ESCAPE {
                    break;
                }
                if ks == XK_TAB {
                    focus_field = (focus_field + 1) % 4;
                    need_draw = true;
                } else if ks == XK_UP {
                    scroll = scroll.saturating_sub(1);
                    need_draw = true;
                } else if ks == XK_DOWN {
                    let max_s = plan.rows.len().saturating_sub(vis_rows);
                    scroll = (scroll + 1).min(max_s);
                    need_draw = true;
                } else if ks == XK_PAGE_UP {
                    scroll = scroll.saturating_sub(vis_rows);
                    need_draw = true;
                } else if ks == XK_PAGE_DOWN {
                    let max_s = plan.rows.len().saturating_sub(vis_rows);
                    scroll = (scroll + vis_rows).min(max_s);
                    need_draw = true;
                } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                    if plan.error.is_none() && plan.bad_count == 0 && plan.changed_count > 0 {
                        let jobs: Vec<(PathBuf, PathBuf)> = items
                            .iter()
                            .zip(plan.rows.iter())
                            .filter(|(_, r)| r.changed)
                            .map(|(it, r)| (it.folder.join(&it.old_name), it.folder.join(&r.new_name)))
                            .collect();
                        let (done, errs) = rename_many(&jobs);
                        if !done.is_empty() {
                            any_changed = true;
                            undo_stack = done.iter().map(|(a, b)| (b.clone(), a.clone())).collect();
                            let map: std::collections::HashMap<PathBuf, PathBuf> =
                                done.iter().cloned().collect();
                            for it in &mut items {
                                let old_p = it.folder.join(&it.old_name);
                                if let Some(new_p) = map.get(&old_p) {
                                    if let Some(nm) = new_p.file_name() {
                                        it.old_name = nm.to_string_lossy().into_owned();
                                    }
                                }
                            }
                            f_name.set("[N]");
                            f_ext.set("[E]");
                            f_search.set("");
                            f_replace.set("");
                            case_mode = RenameCase::Unchanged;
                        }
                        status_override = Some(if errs.is_empty() {
                            format!("{} ({}) — {}", i18n::tr("Renamed."), done.len(), i18n::tr("Undo"))
                        } else {
                            format!(
                                "{}: {}  ·  {}: {}",
                                i18n::tr("Renamed."),
                                done.len(),
                                i18n::tr("Failed"),
                                errs.len()
                            )
                        });
                        recompute = true;
                    }
                } else {
                    let ch = decode_key_char(conn, &tkeys, kp.detail, kp.state);
                    let fld = match focus_field {
                        0 => &mut f_name,
                        1 => &mut f_ext,
                        2 => &mut f_search,
                        _ => &mut f_replace,
                    };
                    if fld.handle_key(ks, ch, ctrl, alt) {
                        recompute = true;
                    }
                }
            }
            _ => {}
        }

        if recompute {
            cfg = build_cfg(
                &f_name, &f_ext, &f_search, &f_replace, use_regex, case_sensitive, case_mode,
                c_start, c_step, c_digits,
            );
            plan = compute_multi_rename(&items, &cfg);
            need_draw = true;
        }
        if need_draw {
            render(
                &mut surf, text, &f_name, &f_ext, &f_search, &f_replace, use_regex, case_sensitive,
                case_mode, c_start, c_step, c_digits, focus_field, scroll, &plan,
                !undo_stack.is_empty(), &status_override,
            );
            let _ = surf.present(conn, win.window, win.gc, win.depth);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    any_changed
}

// ===========================================================================
// 3. Compare by Content Dialog (Ctrl+Shift+F2)
// ===========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_compare_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    fonts: &mut CommanderFontEngine,
    viewer_lpx: f32,
    scale: f32,
    light: bool,
    path_a: &Path,
    path_b: &Path,
    on_host_expose: &mut dyn FnMut(),
) {
    let report: CompareReport = match compare_files_by_content(path_a, path_b) {
        Ok(r) => r,
        Err(e) => {
            show_message_dialog(
                conn,
                screen_num,
                parent,
                text,
                scale,
                light,
                i18n::tr(APP_NAME),
                &format!("{}:\n{e}", i18n::tr("Failed")),
                on_host_expose,
            );
            return;
        }
    };

    let pad = sc(10.0, scale);
    let bh = sc(26.0, scale);
    let lbl_sbs = i18n::tr("Side-by-Side");
    let lbl_uni = i18n::tr("Unified");
    let lbl_prev = i18n::tr("Prev diff (P)");
    let lbl_next = i18n::tr("Next diff (N)");
    let lbl_close = i18n::tr("Close");
    let bw_sbs = sc(104.0, scale)
        .max(text.measure_width(lbl_sbs, 10.5, scale, FontRole::UiRegular) + sc(22.0, scale));
    let bw_uni = sc(82.0, scale)
        .max(text.measure_width(lbl_uni, 10.5, scale, FontRole::UiRegular) + sc(22.0, scale));
    let bw_prev = sc(92.0, scale)
        .max(text.measure_width(lbl_prev, 10.5, scale, FontRole::UiRegular) + sc(22.0, scale));
    let bw_next = sc(92.0, scale)
        .max(text.measure_width(lbl_next, 10.5, scale, FontRole::UiRegular) + sc(22.0, scale));
    let bw_close = sc(84.0, scale)
        .max(text.measure_width(lbl_close, 10.5, scale, FontRole::UiRegular) + sc(22.0, scale));
    let min_top_w = pad * 2
        + bw_sbs
        + sc(6.0, scale)
        + bw_uni
        + sc(16.0, scale)
        + bw_prev
        + sc(6.0, scale)
        + bw_next
        + sc(220.0, scale)
        + bw_close;

    let w = sc(1060.0, scale).max(min_top_w);
    let h = sc(720.0, scale);
    let (x, y) = centered_dialog_pos(conn, screen_num, parent, w, h);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w as u32,
        h as u32,
        sc(640.0, scale).max(min_top_w) as u32,
        sc(360.0, scale) as u32,
        None,
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION,
    ) else {
        return;
    };
    let name_a = path_a
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path_a.display().to_string());
    let name_b = path_b
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path_b.display().to_string());
    setup_transient_dialog(
        conn,
        win.window,
        parent,
        &format!("{} — {name_a} / {name_b}", i18n::tr("Compare")),
    );

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let pal = Palette::for_mode(light);
    let lpx = viewer_lpx.clamp(8.0, 28.0);
    let (_, _, lh) = fonts.line_metrics(lpx, scale, FontRole::Mono);
    let line_h = lh.max(sc(16.0, scale));

    let top_h = sc(92.0, scale);
    let foot_h = sc(24.0, scale);
    let vp_y = top_h + 1;
    let vp_h = (h - vp_y - foot_h).max(line_h);
    let vis_lines = (vp_h / line_h).max(1) as usize;

    let btn_y = sc(58.0, scale);
    let btn_sbs = Rect::new(pad, btn_y, bw_sbs, bh);
    let btn_uni = Rect::new(btn_sbs.x + btn_sbs.w + sc(6.0, scale), btn_y, bw_uni, bh);
    let btn_prev = Rect::new(btn_uni.x + btn_uni.w + sc(16.0, scale), btn_y, bw_prev, bh);
    let btn_next = Rect::new(btn_prev.x + btn_prev.w + sc(6.0, scale), btn_y, bw_next, bh);
    let btn_close = Rect::new(w - pad - bw_close, btn_y, bw_close, bh);

    // Theme-aware diff highlight backgrounds
    let (bg_add, bg_rem, bg_chg, bg_hunk, fg_hunk) = if light {
        (
            (215, 244, 218),
            (252, 220, 220),
            (254, 241, 206),
            (226, 236, 250),
            (25, 70, 145),
        )
    } else {
        (
            (30, 68, 40),
            (84, 34, 38),
            (72, 60, 28),
            (36, 52, 78),
            (150, 195, 255),
        )
    };

    let mut side_by_side_mode = true;
    let mut scroll: usize = 0;
    let mut cur_diff: usize = 0;

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  fonts: &mut CommanderFontEngine,
                  sbs: bool,
                  scroll: usize,
                  cur_diff: usize| {
        surf.clear(pal.base);
        surf.fill_rect(0, 0, w, top_h, pal.window);
        surf.fill_rect(0, top_h, w, 1, pal.mid);

        draw_line(surf, text, &format!("−  {}", report.path_a.display()), pad, sc(14.0, scale), w - pad * 2, 10.5, scale, FontRole::UiRegular, pal.window_text);
        draw_line(surf, text, &format!("+  {}", report.path_b.display()), pad, sc(32.0, scale), w - pad * 2, 10.5, scale, FontRole::UiRegular, pal.window_text);

        draw_btn(surf, text, btn_sbs, lbl_sbs, sbs, false, &pal, 10.5, scale);
        draw_btn(surf, text, btn_uni, lbl_uni, !sbs, false, &pal, 10.5, scale);
        draw_btn(surf, text, btn_prev, lbl_prev, false, false, &pal, 10.5, scale);
        draw_btn(surf, text, btn_next, lbl_next, false, false, &pal, 10.5, scale);
        draw_btn(surf, text, btn_close, lbl_close, false, false, &pal, 10.5, scale);

        let sum_disp = i18n::tr_dyn(&report.summary);
        let blocks = if sbs { &report.diff_blocks_sbs } else { &report.diff_blocks_uni };
        let diff_lbl = if blocks.is_empty() {
            sum_disp.to_string()
        } else {
            format!("{}/{}  ·  {}", (cur_diff + 1).min(blocks.len()), blocks.len(), sum_disp)
        };
        let sx = btn_next.x + btn_next.w + sc(14.0, scale);
        draw_line(surf, text, &diff_lbl, sx, btn_y + bh / 2, (btn_close.x - sx - sc(8.0, scale)).max(20), 10.5, scale, FontRole::UiBold, pal.window_text);

        if report.identical || (report.side_by_side.is_empty() && report.unified.is_empty()) {
            draw_line(
                surf,
                text,
                &sum_disp,
                pad * 2,
                vp_y + sc(32.0, scale),
                w - pad * 4,
                12.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
        } else if sbs {
            let mid = w / 2;
            let num_w = sc(46.0, scale);
            let end = (scroll + vis_lines).min(report.side_by_side.len());
            for (idx, row) in report.side_by_side[scroll.min(end)..end].iter().enumerate() {
                let ry = vp_y + idx as i32 * line_h;
                let (lbg, rbg) = match row.kind {
                    DiffKind::Equal => (pal.base, pal.base),
                    DiffKind::Removed => (bg_rem, pal.alternate_base),
                    DiffKind::Added => (pal.alternate_base, bg_add),
                    DiffKind::Changed => (bg_chg, bg_chg),
                    DiffKind::Hunk => (bg_hunk, bg_hunk),
                };
                if lbg != pal.base {
                    surf.fill_rect(0, ry, mid, line_h, lbg);
                }
                if rbg != pal.base {
                    surf.fill_rect(mid, ry, w - mid, line_h, rbg);
                }
                if let Some(ln) = row.left_no {
                    draw_line_cf(surf, fonts, &format!("{ln:>5}"), sc(4.0, scale), ry + line_h / 2, num_w - sc(4.0, scale), lpx, scale, FontRole::Mono, pal.hidden);
                }
                draw_line_cf(surf, fonts, &row.left_text, num_w + sc(4.0, scale), ry + line_h / 2, mid - num_w - sc(8.0, scale), lpx, scale, FontRole::Mono, pal.text);

                if let Some(rn) = row.right_no {
                    draw_line_cf(surf, fonts, &format!("{rn:>5}"), mid + sc(4.0, scale), ry + line_h / 2, num_w - sc(4.0, scale), lpx, scale, FontRole::Mono, pal.hidden);
                }
                draw_line_cf(surf, fonts, &row.right_text, mid + num_w + sc(4.0, scale), ry + line_h / 2, w - mid - num_w - sc(8.0, scale), lpx, scale, FontRole::Mono, pal.text);
            }
            surf.fill_rect(mid, vp_y, 1, vp_h, pal.mid);
        } else {
            let end = (scroll + vis_lines).min(report.unified.len());
            for (idx, row) in report.unified[scroll.min(end)..end].iter().enumerate() {
                let ry = vp_y + idx as i32 * line_h;
                let (bg, fg) = match row.kind {
                    DiffKind::Equal => (pal.base, pal.text),
                    DiffKind::Added => (bg_add, pal.text),
                    DiffKind::Removed => (bg_rem, pal.text),
                    DiffKind::Changed => (bg_chg, pal.text),
                    DiffKind::Hunk => (bg_hunk, fg_hunk),
                };
                if bg != pal.base {
                    surf.fill_rect(0, ry, w, line_h, bg);
                }
                draw_line_cf(surf, fonts, &row.text, pad, ry + line_h / 2, w - pad * 2, lpx, scale, FontRole::Mono, fg);
            }
        }

        // Footer
        let total = if sbs { report.side_by_side.len() } else { report.unified.len() };
        surf.fill_rect(0, h - foot_h, w, foot_h, pal.window);
        surf.fill_rect(0, h - foot_h, w, 1, pal.mid);
        let ftxt = format!(
            "{} / {}   ·   Tab: {} / {}   ·   N / F7: {}   ·   P / Shift+F7: {}   ·   {}",
            (scroll + 1).min(total.max(1)),
            total,
            lbl_sbs,
            lbl_uni,
            lbl_next,
            lbl_prev,
            i18n::tr("Close (Esc)"),
        );
        draw_line(surf, text, &ftxt, pad, h - foot_h / 2, w - pad * 2, 10.0, scale, FontRole::UiRegular, pal.hidden);
    };

    render(&mut surf, text, fonts, side_by_side_mode, scroll, cur_diff);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, win.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let jump_diff = |dir: isize, sbs: bool, cur_diff: &mut usize, scroll: &mut usize| {
        let blocks = if sbs { &report.diff_blocks_sbs } else { &report.diff_blocks_uni };
        if blocks.is_empty() {
            return;
        }
        let n = blocks.len() as isize;
        *cur_diff = ((*cur_diff as isize + dir).rem_euclid(n)) as usize;
        let target = blocks[*cur_diff];
        let total = if sbs { report.side_by_side.len() } else { report.unified.len() };
        *scroll = target.saturating_sub(2).min(total.saturating_sub(vis_lines));
    };

    while let Ok(ev) = conn.wait_for_event() {
        let mut need_draw = false;
        let total = if side_by_side_mode {
            report.side_by_side.len()
        } else {
            report.unified.len()
        };
        let max_s = total.saturating_sub(vis_lines);
        match ev {
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            Event::Expose(e) if e.window == parent && e.count == 0 => on_host_expose(),
            Event::ClientMessage(cm)
                if cm.window == win.window
                    && cm.type_ == win.wm_protocols
                    && cm.data.as_data32()[0] == win.wm_delete_window =>
            {
                break;
            }
            Event::ButtonPress(bp) if bp.event == win.window => {
                if matches!(bp.detail, 4..=7) {
                    scroll = wheel_scrolled(scroll, max_s, bp.detail);
                    need_draw = true;
                } else if bp.detail == 1 {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    if btn_close.contains(px, py) {
                        break;
                    } else if btn_sbs.contains(px, py) {
                        side_by_side_mode = true;
                        scroll = 0;
                        cur_diff = 0;
                        need_draw = true;
                    } else if btn_uni.contains(px, py) {
                        side_by_side_mode = false;
                        scroll = 0;
                        cur_diff = 0;
                        need_draw = true;
                    } else if btn_prev.contains(px, py) {
                        jump_diff(-1, side_by_side_mode, &mut cur_diff, &mut scroll);
                        need_draw = true;
                    } else if btn_next.contains(px, py) {
                        jump_diff(1, side_by_side_mode, &mut cur_diff, &mut scroll);
                        need_draw = true;
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let shift = kp.state.contains(KeyButMask::SHIFT);
                let ks = pkeys.group0_keysym(kp.detail);
                match ks {
                    XK_ESCAPE | 0x71 | 0x51 => break, // Esc / q / Q
                    XK_TAB | 0x76 | 0x56 => {
                        side_by_side_mode = !side_by_side_mode;
                        scroll = 0;
                        cur_diff = 0;
                        need_draw = true;
                    }
                    XK_UP => {
                        scroll = scroll.saturating_sub(1);
                        need_draw = true;
                    }
                    XK_DOWN => {
                        scroll = (scroll + 1).min(max_s);
                        need_draw = true;
                    }
                    XK_PAGE_UP => {
                        scroll = scroll.saturating_sub(vis_lines);
                        need_draw = true;
                    }
                    XK_PAGE_DOWN => {
                        scroll = (scroll + vis_lines).min(max_s);
                        need_draw = true;
                    }
                    XK_HOME => {
                        scroll = 0;
                        need_draw = true;
                    }
                    XK_END => {
                        scroll = max_s;
                        need_draw = true;
                    }
                    XK_F7 if shift => {
                        jump_diff(-1, side_by_side_mode, &mut cur_diff, &mut scroll);
                        need_draw = true;
                    }
                    XK_F7 | 0x6e | 0x4e => {
                        jump_diff(1, side_by_side_mode, &mut cur_diff, &mut scroll);
                        need_draw = true;
                    }
                    0x70 | 0x50 => {
                        jump_diff(-1, side_by_side_mode, &mut cur_diff, &mut scroll);
                        need_draw = true;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        if need_draw {
            render(&mut surf, text, fonts, side_by_side_mode, scroll, cur_diff);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
}

// ===========================================================================
// 4. File Conflict Resolution Dialog (ConflictDialog)
// ===========================================================================

#[allow(clippy::too_many_arguments)]
pub fn show_conflict_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    prompt: &ConflictPrompt,
    region: &RegionFormat,
    on_host_expose: &mut dyn FnMut(),
) -> ConflictResolution {
    let buttons: [(&str, ConflictResolution, bool); 8] = [
        ("Overwrite", ConflictResolution::Overwrite, false),
        ("Overwrite all", ConflictResolution::OverwriteAll, false),
        ("Skip", ConflictResolution::Skip, true),
        ("Skip all", ConflictResolution::SkipAll, false),
        ("Overwrite older", ConflictResolution::OverwriteOlderAll, false),
        ("Auto-rename", ConflictResolution::AutoRename, false),
        ("Auto-rename all", ConflictResolution::AutoRenameAll, false),
        ("Cancel", ConflictResolution::Cancel, false),
    ];

    let pad = sc(16.0, scale);
    let gap = sc(8.0, scale);
    let max_btn_w = buttons
        .iter()
        .map(|(lbl, _, _)| text.measure_width(i18n::tr(lbl), 10.5, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let min_bw = max_btn_w + sc(22.0, scale);
    let bw = ((sc(680.0, scale) - pad * 2 - gap * 3) / 4).max(min_bw);
    let w = sc(680.0, scale).max(pad * 2 + gap * 3 + bw * 4);
    let h = sc(276.0, scale);
    let (x, y) = centered_dialog_pos(conn, screen_num, parent, w, h);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w as u32,
        h as u32,
        w as u32,
        h as u32,
        None,
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION,
    ) else {
        return ConflictResolution::Cancel;
    };
    setup_transient_dialog(
        conn,
        win.window,
        parent,
        &format!("{} — {}", i18n::tr(APP_NAME), i18n::tr("Replace or Skip Files")),
    );

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let pal = Palette::for_mode(light);

    let mut notes: Vec<&str> = Vec::new();
    if (prompt.src_mtime - prompt.dst_mtime).abs() <= 2 {
        notes.push(i18n::tr("same date"));
    }
    if prompt.src_size == prompt.dst_size {
        notes.push(i18n::tr("same size"));
    }
    let bytes_lbl = i18n::tr("Bytes");
    let dst_info = format!(
        "   {} {} ({})   ·   {}",
        region.fmt_num(prompt.dst_size),
        bytes_lbl,
        region.fmt_bytes(prompt.dst_size),
        region.fmt_date(prompt.dst_mtime)
    );
    let src_info = if notes.is_empty() {
        format!(
            "   {} {} ({})   ·   {}",
            region.fmt_num(prompt.src_size),
            bytes_lbl,
            region.fmt_bytes(prompt.src_size),
            region.fmt_date(prompt.src_mtime)
        )
    } else {
        format!(
            "   {} {} ({})   ·   {}   ({})",
            region.fmt_num(prompt.src_size),
            bytes_lbl,
            region.fmt_bytes(prompt.src_size),
            region.fmt_date(prompt.src_mtime),
            notes.join(", ")
        )
    };

    let bh = sc(30.0, scale);
    let row0_y = h - pad - bh * 2 - gap;
    let row1_y = h - pad - bh;
    let rects: Vec<Rect> = (0..8)
        .map(|i| {
            let col = i % 4;
            let row_y = if i < 4 { row0_y } else { row1_y };
            Rect::new(pad + col * (bw + gap), row_y, bw, bh)
        })
        .collect();

    let mut hover: Option<usize> = None;

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, hover: Option<usize>| {
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, 1, pal.mid);

        draw_line(surf, text, i18n::tr("This file already exists:"), pad, sc(24.0, scale), w - pad * 2, 11.0, scale, FontRole::UiRegular, pal.window_text);
        draw_line(surf, text, &prompt.dst.display().to_string(), pad, sc(46.0, scale), w - pad * 2, 11.0, scale, FontRole::UiBold, pal.text);
        draw_line(surf, text, &dst_info, pad, sc(68.0, scale), w - pad * 2, 10.5, scale, FontRole::UiRegular, pal.hidden);

        draw_line(surf, text, i18n::tr("Replace it with:"), pad, sc(102.0, scale), w - pad * 2, 11.0, scale, FontRole::UiRegular, pal.window_text);
        draw_line(surf, text, &prompt.src.display().to_string(), pad, sc(124.0, scale), w - pad * 2, 11.0, scale, FontRole::UiBold, pal.text);
        draw_line(surf, text, &src_info, pad, sc(146.0, scale), w - pad * 2, 10.5, scale, FontRole::UiRegular, pal.hidden);

        for (i, (lbl, _, is_def)) in buttons.iter().enumerate() {
            draw_btn(surf, text, rects[i], i18n::tr(lbl), *is_def, hover == Some(i), &pal, 10.5, scale);
        }
    };

    render(&mut surf, text, hover);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, win.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let mut answer = ConflictResolution::Cancel;
    while let Ok(ev) = conn.wait_for_event() {
        match ev {
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            Event::Expose(e) if e.window == parent && e.count == 0 => on_host_expose(),
            Event::ClientMessage(cm)
                if cm.window == win.window
                    && cm.type_ == win.wm_protocols
                    && cm.data.as_data32()[0] == win.wm_delete_window =>
            {
                break;
            }
            Event::MotionNotify(m) if m.event == win.window => {
                let nh = rects
                    .iter()
                    .position(|r| r.contains(m.event_x as i32, m.event_y as i32));
                if nh != hover {
                    hover = nh;
                    render(&mut surf, text, hover);
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
            }
            Event::ButtonPress(bp) if bp.event == win.window && bp.detail == 1 => {
                let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(i) = rects.iter().position(|r| r.contains(px, py)) {
                    answer = buttons[i].1;
                    break;
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let ks = pkeys.group0_keysym(kp.detail);
                match ks {
                    XK_ESCAPE => {
                        answer = ConflictResolution::Cancel;
                        break;
                    }
                    XK_RETURN | XK_KP_ENTER | 0x73 | 0x53 => {
                        answer = ConflictResolution::Skip;
                        break;
                    }
                    0x6f | 0x4f => {
                        answer = ConflictResolution::Overwrite;
                        break;
                    }
                    0x61 | 0x41 => {
                        answer = ConflictResolution::OverwriteAll;
                        break;
                    }
                    0x72 | 0x52 => {
                        answer = ConflictResolution::AutoRename;
                        break;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    answer
}

// ===========================================================================
// 5. Live Byte-Level File Operation Progress Modal
// ===========================================================================

/// Run a live progress modal for `op`, showing current file, destination, progress bar,
/// live transfer speed (bytes/sec), ETA, Background button, and Cancel button.
/// Automatically intercepts conflict prompts via `show_conflict_dialog`.
/// Returns `true` if the user clicked Background (still running), `false` if finished/cancelled.
#[allow(clippy::too_many_arguments)]
pub fn show_file_op_progress_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    op: &Arc<FileOpProgress>,
    region: &RegionFormat,
    on_host_expose: &mut dyn FnMut(),
) -> bool {
    // Give very fast local ops a 40ms grace window — if they finish cleanly with no conflicts,
    // no modal flicker is needed at all!
    let grace = Instant::now();
    while grace.elapsed() < Duration::from_millis(40) {
        if op.done.load(AtomicOrdering::Acquire) {
            return false;
        }
        if op.pending_conflict.lock().ok().is_some_and(|s| s.is_some()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }

    let w = sc(580.0, scale);
    let h = sc(216.0, scale);
    let (x, y) = centered_dialog_pos(conn, screen_num, parent, w, h);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w as u32,
        h as u32,
        w as u32,
        h as u32,
        None,
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION,
    ) else {
        return true;
    };
    setup_transient_dialog(
        conn,
        win.window,
        parent,
        &format!("{} — {}", i18n::tr(APP_NAME), i18n::tr(op.kind.title())),
    );

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let pal = Palette::for_mode(light);

    let pad = sc(16.0, scale);
    let lbl_hide = i18n::tr("Hide");
    let lbl_cancel = i18n::tr("Cancel");
    let bw_hide = sc(104.0, scale)
        .max(text.measure_width(lbl_hide, 10.5, scale, FontRole::UiRegular) + sc(24.0, scale));
    let bw_cancel = sc(104.0, scale)
        .max(text.measure_width(lbl_cancel, 10.5, scale, FontRole::UiRegular) + sc(24.0, scale));
    let bh = sc(28.0, scale);
    let btn_cancel = Rect::new(w - pad - bw_cancel, h - pad - bh, bw_cancel, bh);
    let btn_bg = Rect::new(btn_cancel.x - sc(8.0, scale) - bw_hide, h - pad - bh, bw_hide, bh);
    let bar_r = Rect::new(pad, sc(104.0, scale), w - pad * 2, sc(20.0, scale));

    let mut samples: VecDeque<(Instant, u64)> = VecDeque::new();
    samples.push_back((Instant::now(), op.bytes_done.load(AtomicOrdering::Relaxed)));
    let mut hover = 0u8;
    let mut backgrounded = false;

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  samples: &VecDeque<(Instant, u64)>,
                  hover: u8| {
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, 1, pal.mid);

        let cur = op.current.lock().map(|s| s.clone()).unwrap_or_default();
        let cdst = op.current_dst.lock().map(|s| s.clone()).unwrap_or_default();
        let bd = op.bytes_done.load(AtomicOrdering::Relaxed);
        let bt = op.bytes_total.load(AtomicOrdering::Relaxed);
        let fd = op.files_done.load(AtomicOrdering::Relaxed);
        let ft = op.files_total.load(AtomicOrdering::Relaxed);
        let frac = op.fraction();
        let pct = (frac * 100.0).round() as u32;

        draw_line(
            surf,
            text,
            &format!("{}  ({} / {})", i18n::tr(op.kind.title()), fd, ft),
            pad,
            sc(24.0, scale),
            w - pad * 2,
            11.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        draw_line(
            surf,
            text,
            &format!("{} {cur}", i18n::tr("Source:")),
            pad,
            sc(52.0, scale),
            w - pad * 2,
            10.5,
            scale,
            FontRole::UiRegular,
            pal.window_text,
        );
        draw_line(
            surf,
            text,
            &format!("{} {cdst}", i18n::tr("Target:")),
            pad,
            sc(74.0, scale),
            w - pad * 2,
            10.5,
            scale,
            FontRole::UiRegular,
            pal.hidden,
        );

        // Progress bar
        surf.fill_rect(bar_r.x, bar_r.y, bar_r.w, bar_r.h, pal.base);
        let fill_w = ((bar_r.w as f32 - 2.0) * frac).round().max(0.0) as i32;
        if fill_w > 0 {
            surf.fill_rect(bar_r.x + 1, bar_r.y + 1, fill_w, bar_r.h - 2, pal.highlight);
        }
        surf.stroke_rect(bar_r.x, bar_r.y, bar_r.w, bar_r.h, 1, pal.mid);
        let pct_s = format!("{pct}%");
        let pw = text.measure_width(&pct_s, 10.5, scale, FontRole::UiBold);
        draw_line(
            surf,
            text,
            &pct_s,
            bar_r.x + (bar_r.w - pw) / 2,
            bar_r.y + bar_r.h / 2,
            bar_r.w,
            10.5,
            scale,
            FontRole::UiBold,
            if frac > 0.52 { pal.highlighted_text } else { pal.text },
        );

        // Speed + ETA
        let speed_bps = if let (Some(&(t0, b0)), Some(&(t1, b1))) = (samples.front(), samples.back()) {
            let dt = t1.saturating_duration_since(t0).as_secs_f64();
            if dt > 0.05 && b1 >= b0 {
                (b1 - b0) as f64 / dt
            } else {
                0.0
            }
        } else {
            0.0
        };
        let speed_s = if speed_bps > 1.0 {
            format!("{}/s", region.fmt_bytes(speed_bps as u64))
        } else {
            "—".into()
        };
        let eta_s = if speed_bps > 1.0 && bt > bd {
            let secs = ((bt - bd) as f64 / speed_bps).ceil() as u64;
            if secs >= 3600 {
                format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
            } else {
                format!("{:02}:{:02}", secs / 60, secs % 60)
            }
        } else {
            "—".into()
        };
        let stats = if bt > 0 {
            if eta_s == "—" {
                format!(
                    "{} / {}   ·   {} {}",
                    region.fmt_bytes(bd),
                    region.fmt_bytes(bt),
                    i18n::tr("Speed:"),
                    speed_s
                )
            } else {
                format!(
                    "{} / {}   ·   {} {}   ·   {eta_s}",
                    region.fmt_bytes(bd),
                    region.fmt_bytes(bt),
                    i18n::tr("Speed:"),
                    speed_s
                )
            }
        } else {
            format!("{} {fd} / {ft}", i18n::tr("Items:"))
        };
        draw_line(
            surf,
            text,
            &stats,
            pad,
            bar_r.y + bar_r.h + sc(18.0, scale),
            w - pad * 2,
            10.5,
            scale,
            FontRole::UiRegular,
            pal.window_text,
        );

        draw_btn(surf, text, btn_bg, lbl_hide, false, hover == 1, &pal, 10.5, scale);
        draw_btn(surf, text, btn_cancel, lbl_cancel, false, hover == 2, &pal, 10.5, scale);
    };

    render(&mut surf, text, &samples, hover);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut last_draw = Instant::now();
    loop {
        // 1. Check conflict prompt from worker
        if let Some((prompt, reply_tx)) = op.take_pending_conflict() {
            let mut nested_expose = || {
                on_host_expose();
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            };
            let res = show_conflict_dialog(
                conn,
                screen_num,
                win.window,
                text,
                scale,
                light,
                &prompt,
                region,
                &mut nested_expose,
            );
            let _ = reply_tx.send(res);
            samples.clear();
            samples.push_back((Instant::now(), op.bytes_done.load(AtomicOrdering::Relaxed)));
            render(&mut surf, text, &samples, hover);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
        }

        // 2. Check completion
        if op.done.load(AtomicOrdering::Acquire) {
            break;
        }

        // 3. Drain X11 events non-blocking
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == win.window && e.count == 0 => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::Expose(e) if e.window == parent && e.count == 0 => on_host_expose(),
                Event::ClientMessage(cm)
                    if cm.window == win.window
                        && cm.type_ == win.wm_protocols
                        && cm.data.as_data32()[0] == win.wm_delete_window =>
                {
                    op.backgrounded.store(true, AtomicOrdering::Release);
                    backgrounded = true;
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let nh = if btn_bg.contains(m.event_x as i32, m.event_y as i32) {
                        1
                    } else if btn_cancel.contains(m.event_x as i32, m.event_y as i32) {
                        2
                    } else {
                        0
                    };
                    if nh != hover {
                        hover = nh;
                        render(&mut surf, text, &samples, hover);
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    }
                }
                Event::ButtonPress(bp) if bp.event == win.window && bp.detail == 1 => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    if btn_bg.contains(px, py) {
                        op.backgrounded.store(true, AtomicOrdering::Release);
                        backgrounded = true;
                    } else if btn_cancel.contains(px, py) {
                        op.cancel();
                    }
                }
                Event::KeyPress(kp) if kp.event == win.window => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        op.cancel();
                    }
                }
                _ => {}
            }
        }
        if backgrounded {
            break;
        }

        // 4. Refresh progress bar at ~25 Hz
        if last_draw.elapsed() >= Duration::from_millis(40) {
            let now = Instant::now();
            samples.push_back((now, op.bytes_done.load(AtomicOrdering::Relaxed)));
            while samples.len() > 2
                && samples
                    .front()
                    .is_some_and(|&(t, _)| now.saturating_duration_since(t) > Duration::from_secs(3))
            {
                samples.pop_front();
            }
            render(&mut surf, text, &samples, hover);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            last_draw = now;
        }
        std::thread::sleep(Duration::from_millis(16));
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    backgrounded
}

// ===========================================================================
// 6. Permissions (chmod) Dialog
// ===========================================================================

/// Change file/directory permissions without ever following a symbolic link.
pub(crate) fn chmod_no_symlink(path: &Path, mode: u32) -> io::Result<()> {
    let md = fs::symlink_metadata(path)?;
    if md.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to chmod symbolic link",
        ));
    }
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid path"))?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd >= 0 {
        let rc = unsafe { libc::fchmod(fd, mode as libc::mode_t) };
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return if rc == 0 { Ok(()) } else { Err(err) };
    }
    let open_err = io::Error::last_os_error();
    if open_err.raw_os_error() == Some(libc::ELOOP) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to chmod symbolic link",
        ));
    }
    // Unreadable file (e.g. mode 0000): fallback after lstat confirmed it is not a symlink.
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[allow(clippy::too_many_arguments)]
pub fn show_chmod_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    paths: &[PathBuf],
    on_host_expose: &mut dyn FnMut(),
) -> bool {
    let targets: Vec<&PathBuf> = paths
        .iter()
        .filter(|p| {
            fs::symlink_metadata(p)
                .map(|m| !m.file_type().is_symlink())
                .unwrap_or(false)
        })
        .collect();
    let Some(&first) = targets.first() else {
        if !paths.is_empty() {
            show_message_dialog(
                conn,
                screen_num,
                parent,
                text,
                scale,
                light,
                i18n::tr(APP_NAME),
                i18n::tr("Cannot change permissions on symbolic links."),
                on_host_expose,
            );
        }
        return false;
    };
    let orig_mode = fs::symlink_metadata(first)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0o644);
    let mut mode = orig_mode;

    let pad = sc(16.0, scale);
    let row_names = [i18n::tr("Owner"), i18n::tr("Group"), i18n::tr("Others")];
    let col_names = [i18n::tr("Read"), i18n::tr("Write"), i18n::tr("Execute")];
    let bits: [[u32; 3]; 3] = [[0o400, 0o200, 0o100], [0o040, 0o020, 0o010], [0o004, 0o002, 0o001]];
    let max_row_w = row_names
        .iter()
        .map(|s| text.measure_width(s, 10.5, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let row_lbl_w = sc(78.0, scale).max(max_row_w + sc(10.0, scale));
    let grid_x = pad + row_lbl_w + sc(6.0, scale);
    let max_col_w = col_names
        .iter()
        .map(|s| text.measure_width(s, 10.5, scale, FontRole::UiBold))
        .max()
        .unwrap_or(0);
    let col_w = sc(96.0, scale).max(max_col_w + sc(16.0, scale));
    let row_h = sc(28.0, scale);
    let grid_y = sc(74.0, scale);

    let lbl_apply = i18n::tr("Apply");
    let lbl_cancel = i18n::tr("Cancel");
    let bw_apply = sc(90.0, scale)
        .max(text.measure_width(lbl_apply, 11.0, scale, FontRole::UiRegular) + sc(22.0, scale));
    let bw_cancel = sc(90.0, scale)
        .max(text.measure_width(lbl_cancel, 11.0, scale, FontRole::UiRegular) + sc(22.0, scale));
    let bh = sc(28.0, scale);

    let w = sc(420.0, scale)
        .max(grid_x + 3 * col_w + pad)
        .max(pad * 2 + bw_apply + bw_cancel + sc(16.0, scale));
    let h = sc(256.0, scale);
    let (x, y) = centered_dialog_pos(conn, screen_num, parent, w, h);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w as u32,
        h as u32,
        w as u32,
        h as u32,
        None,
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION,
    ) else {
        return false;
    };
    setup_transient_dialog(conn, win.window, parent, i18n::tr("Change Permissions (chmod)"));

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let pal = Palette::for_mode(light);

    let btn_cancel = Rect::new(w - pad - bw_cancel, h - pad - bh, bw_cancel, bh);
    let btn_apply = Rect::new(btn_cancel.x - sc(8.0, scale) - bw_apply, h - pad - bh, bw_apply, bh);

    let target_lbl = if targets.len() == 1 {
        first
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| first.display().to_string())
    } else {
        format!("{} ({})", i18n::tr("Items:"), targets.len())
    };

    let format_rwx = |m: u32| -> String {
        let mut s = String::with_capacity(9);
        for &b in &[0o400, 0o200, 0o100, 0o040, 0o020, 0o010, 0o004, 0o002, 0o001] {
            let ch = match b {
                0o400 | 0o040 | 0o004 => 'r',
                0o200 | 0o020 | 0o002 => 'w',
                _ => 'x',
            };
            s.push(if m & b != 0 { ch } else { '-' });
        }
        s
    };

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, mode: u32| {
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, 1, pal.mid);
        draw_line(
            surf,
            text,
            &format!("{} {target_lbl}", i18n::tr("Permissions:")),
            pad,
            sc(24.0, scale),
            w - pad * 2,
            11.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        for (c, &cn) in col_names.iter().enumerate() {
            draw_line(surf, text, cn, grid_x + c as i32 * col_w, sc(54.0, scale), col_w, 10.5, scale, FontRole::UiBold, pal.hidden);
        }
        for (r, &rn) in row_names.iter().enumerate() {
            let ry = grid_y + r as i32 * row_h;
            draw_line(surf, text, rn, pad, ry + row_h / 2, row_lbl_w, 10.5, scale, FontRole::UiRegular, pal.window_text);
            for (c, &bit) in bits[r].iter().enumerate() {
                let cr = Rect::new(grid_x + c as i32 * col_w, ry, col_w - sc(8.0, scale), row_h);
                draw_checkbox(surf, text, cr, "", mode & bit != 0, &pal, 10.5, scale);
            }
        }
        let oct = format!("{:04o}   ({})", mode, format_rwx(mode));
        draw_line(surf, text, &oct, pad, grid_y + 3 * row_h + sc(18.0, scale), w - pad * 2, 11.0, scale, FontRole::Mono, pal.text);

        draw_btn(surf, text, btn_apply, lbl_apply, true, false, &pal, 11.0, scale);
        draw_btn(surf, text, btn_cancel, lbl_cancel, false, false, &pal, 11.0, scale);
    };

    render(&mut surf, text, mode);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, win.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let mut applied = false;
    while let Ok(ev) = conn.wait_for_event() {
        match ev {
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            Event::Expose(e) if e.window == parent && e.count == 0 => on_host_expose(),
            Event::ClientMessage(cm)
                if cm.window == win.window
                    && cm.type_ == win.wm_protocols
                    && cm.data.as_data32()[0] == win.wm_delete_window =>
            {
                break;
            }
            Event::ButtonPress(bp) if bp.event == win.window && bp.detail == 1 => {
                let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                if btn_cancel.contains(px, py) {
                    break;
                }
                if btn_apply.contains(px, py) {
                    for p in &targets {
                        let _ = chmod_no_symlink(p, mode);
                    }
                    applied = true;
                    break;
                }
                for (r, row_bits) in bits.iter().enumerate() {
                    let ry = grid_y + r as i32 * row_h;
                    for (c, &bit) in row_bits.iter().enumerate() {
                        let cr = Rect::new(grid_x + c as i32 * col_w, ry, col_w - sc(8.0, scale), row_h);
                        if cr.contains(px, py) {
                            mode ^= bit;
                            render(&mut surf, text, mode);
                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                        }
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let ks = pkeys.group0_keysym(kp.detail);
                if ks == XK_ESCAPE {
                    break;
                }
                if ks == XK_RETURN || ks == XK_KP_ENTER {
                    for p in &targets {
                        let _ = chmod_no_symlink(p, mode);
                    }
                    applied = true;
                    break;
                }
            }
            _ => {}
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    applied
}

// ===========================================================================
// 7. Open With... Picker Dialog
// ===========================================================================

/// Show an `Open with…` picker modal and return the argv to spawn if the user confirms.
#[allow(clippy::too_many_arguments)]
pub fn show_open_with_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    file_path: &Path,
    on_host_expose: &mut dyn FnMut(),
) -> Option<Vec<String>> {
    let apps: Vec<DesktopAppEntry> = discover_open_with_apps();
    let pad = sc(14.0, scale);
    let lbl_open = i18n::tr("Open");
    let lbl_cancel = i18n::tr("Cancel");
    let bw_open = sc(92.0, scale)
        .max(text.measure_width(lbl_open, 11.0, scale, FontRole::UiRegular) + sc(22.0, scale));
    let bw_cancel = sc(92.0, scale)
        .max(text.measure_width(lbl_cancel, 11.0, scale, FontRole::UiRegular) + sc(22.0, scale));
    let bh = sc(28.0, scale);
    let w = sc(520.0, scale).max(pad * 2 + bw_open + bw_cancel + sc(16.0, scale));
    let h = sc(460.0, scale);
    let (x, y) = centered_dialog_pos(conn, screen_num, parent, w, h);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w as u32,
        h as u32,
        w as u32,
        h as u32,
        None,
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION,
    ) else {
        return None;
    };
    setup_transient_dialog(conn, win.window, parent, i18n::tr("Open with"));

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let tkeys = crate::keytext::TextKeymap::from_connection(conn);
    let pal = Palette::for_mode(light);

    let fname = file_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_path.display().to_string());
    let list_r = Rect::new(pad, sc(44.0, scale), w - pad * 2, sc(290.0, scale));
    let row_h = sc(24.0, scale);
    let vis_rows = (list_r.h / row_h).max(1) as usize;
    let cmd_r = Rect::new(pad, list_r.y + list_r.h + sc(26.0, scale), w - pad * 2, sc(28.0, scale));
    let btn_cancel = Rect::new(w - pad - bw_cancel, h - pad - bh, bw_cancel, bh);
    let btn_open = Rect::new(btn_cancel.x - sc(8.0, scale) - bw_open, h - pad - bh, bw_open, bh);

    let mut sel: usize = 0;
    let mut scroll: usize = 0;
    let mut custom = TextField::new("");
    let mut custom_focused = false;

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  sel: usize,
                  scroll: usize,
                  custom: &TextField,
                  custom_focused: bool| {
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, 1, pal.mid);
        draw_line(
            surf,
            text,
            &format!("{}  \"{fname}\"", i18n::tr("Open with")),
            pad,
            sc(22.0, scale),
            w - pad * 2,
            11.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );

        surf.fill_rect(list_r.x, list_r.y, list_r.w, list_r.h, pal.base);
        let end = (scroll + vis_rows).min(apps.len());
        for (i, app) in apps[scroll.min(end)..end].iter().enumerate() {
            let idx = scroll + i;
            let ry = list_r.y + i as i32 * row_h;
            let is_sel = !custom_focused && idx == sel;
            if is_sel {
                surf.fill_rect(list_r.x + 1, ry, list_r.w - 2, row_h, pal.highlight);
            } else if i % 2 == 1 {
                surf.fill_rect(list_r.x + 1, ry, list_r.w - 2, row_h, pal.alternate_base);
            }
            let fg = if is_sel { pal.highlighted_text } else { pal.text };
            let label = if app.comment.is_empty() {
                app.name.clone()
            } else {
                format!("{}   —   {}", app.name, app.comment)
            };
            draw_line(surf, text, &label, list_r.x + sc(8.0, scale), ry + row_h / 2, list_r.w - sc(16.0, scale), 10.5, scale, FontRole::UiRegular, fg);
        }
        surf.stroke_rect(list_r.x, list_r.y, list_r.w, list_r.h, 1, pal.mid);

        draw_line(surf, text, i18n::tr("Or custom command:"), pad, cmd_r.y - sc(11.0, scale), w - pad * 2, 10.5, scale, FontRole::UiRegular, pal.window_text);
        draw_text_field(surf, text, cmd_r, custom, custom_focused, false, &pal, 10.5, scale);
        draw_btn(surf, text, btn_open, lbl_open, true, false, &pal, 11.0, scale);
        draw_btn(surf, text, btn_cancel, lbl_cancel, false, false, &pal, 11.0, scale);
    };

    render(&mut surf, text, sel, scroll, &custom, custom_focused);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, win.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let mut chosen: Option<Vec<String>> = None;
    let pick_selected = |custom: &TextField, sel: usize| -> Option<Vec<String>> {
        let ct = custom.text.trim();
        if !ct.is_empty() {
            let v = expand_desktop_exec(ct, file_path);
            return (!v.is_empty()).then_some(v);
        }
        apps.get(sel).and_then(|a| {
            let v = expand_desktop_exec(&a.exec, file_path);
            (!v.is_empty()).then_some(v)
        })
    };

    let mut last_click: Option<(Instant, usize)> = None;
    while let Ok(ev) = conn.wait_for_event() {
        let mut need_draw = false;
        match ev {
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            Event::Expose(e) if e.window == parent && e.count == 0 => on_host_expose(),
            Event::ClientMessage(cm)
                if cm.window == win.window
                    && cm.type_ == win.wm_protocols
                    && cm.data.as_data32()[0] == win.wm_delete_window =>
            {
                break;
            }
            Event::ButtonPress(bp) if bp.event == win.window => {
                if matches!(bp.detail, 4..=7) {
                    let max_s = apps.len().saturating_sub(vis_rows);
                    scroll = wheel_scrolled(scroll, max_s, bp.detail);
                    need_draw = true;
                } else if bp.detail == 1 {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    if btn_cancel.contains(px, py) {
                        break;
                    }
                    if btn_open.contains(px, py) {
                        chosen = pick_selected(&custom, sel);
                        break;
                    }
                    if cmd_r.contains(px, py) {
                        custom_focused = true;
                        need_draw = true;
                    } else if list_r.contains(px, py) {
                        custom_focused = false;
                        let r = ((py - list_r.y) / row_h) as usize;
                        let idx = scroll + r;
                        if idx < apps.len() {
                            let is_dbl = last_click
                                .is_some_and(|(t, prev)| prev == idx && t.elapsed() < Duration::from_millis(400));
                            last_click = Some((Instant::now(), idx));
                            sel = idx;
                            if is_dbl {
                                chosen = pick_selected(&custom, sel);
                                break;
                            }
                            need_draw = true;
                        }
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let ctrl = kp.state.contains(KeyButMask::CONTROL);
                let alt = kp.state.contains(KeyButMask::MOD1);
                let ks = pkeys.group0_keysym(kp.detail);
                if ks == XK_ESCAPE {
                    break;
                }
                if ks == XK_RETURN || ks == XK_KP_ENTER {
                    chosen = pick_selected(&custom, sel);
                    break;
                }
                if ks == XK_TAB {
                    custom_focused = !custom_focused;
                    need_draw = true;
                } else if custom_focused {
                    let ch = decode_key_char(conn, &tkeys, kp.detail, kp.state);
                    if custom.handle_key(ks, ch, ctrl, alt) {
                        need_draw = true;
                    }
                } else {
                    match ks {
                        XK_UP if sel > 0 => {
                            sel -= 1;
                            if sel < scroll {
                                scroll = sel;
                            }
                            need_draw = true;
                        }
                        XK_DOWN if sel + 1 < apps.len() => {
                            sel += 1;
                            if sel >= scroll + vis_rows {
                                scroll = sel + 1 - vis_rows;
                            }
                            need_draw = true;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if need_draw {
            render(&mut surf, text, sel, scroll, &custom, custom_focused);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn chmod_refuses_symlinks() {
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("nfua-cmd-chmod-{}-{ts}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let real_f = d.join("real.txt");
        fs::write(&real_f, "hi").unwrap();
        fs::set_permissions(&real_f, fs::Permissions::from_mode(0o600)).unwrap();
        let link = d.join("sym.txt");
        std::os::unix::fs::symlink(&real_f, &link).unwrap();

        assert!(chmod_no_symlink(&link, 0o777).is_err());
        assert_eq!(fs::metadata(&real_f).unwrap().permissions().mode() & 0o777, 0o600);

        chmod_no_symlink(&real_f, 0o640).unwrap();
        assert_eq!(fs::metadata(&real_f).unwrap().permissions().mode() & 0o777, 0o640);
        let _ = fs::remove_dir_all(&d);
    }
}
