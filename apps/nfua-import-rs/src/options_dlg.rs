//! Native 200% HiDPI modal Import Options dialog (**C6 — Titanium Neon** / Code C plush shapes).

use crate::keytext::{self, TextKeymap};
use crate::plan;
use crate::settings::{self, Settings, PATTERNS};
use crate::widgets::{self, Palette, Rect, TextInput};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::dialogs::{self, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_BACKSPACE: u32 = 0xff08;
const XK_DELETE: u32 = 0xffff;
const XK_KP_ENTER: u32 = 0xff8d;

#[derive(Debug, Clone)]
pub struct OptionsResult {
    pub pictures: String,
    pub videos: String,
    pub pattern: String,
    pub gap_hours: f64,
    pub delete_after: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusField {
    Pic,
    Vid,
    Pattern,
    Gap,
    Delete,
    OkBtn,
    CancelBtn,
}

#[derive(Default)]
struct OptsLayout {
    pic_field: Rect,
    pic_browse: Rect,
    vid_field: Rect,
    vid_browse: Rect,
    pat_field: Rect,
    pat_arrow: Rect,
    pat_rows: Vec<Rect>,
    gap_field: Rect,
    del_row: Rect,
    ok_btn: Rect,
    cancel_btn: Rect,
}

pub fn pick_folder_external(title: &str, start_dir: &str) -> Result<Option<String>, String> {
    if let Ok(hook) = std::env::var("NFUA_IMPORT_FOLDER_PICKER") {
        if !hook.is_empty() {
            let out = Command::new(hook)
                .args([title, start_dir])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| e.to_string())?;
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return Ok(if out.status.success() && !s.is_empty() {
                Some(s)
            } else {
                None
            });
        }
    }
    if crate::safety::in_harness() {
        return Ok(None);
    }
    // Try zenity or kdialog if available
    if let Some(zen) = crate::gioio::find_in_path("zenity") {
        let mut cmd = Command::new(zen);
        cmd.args(["--file-selection", "--directory", "--title", title]);
        if !start_dir.is_empty() && Path::new(start_dir).is_dir() {
            cmd.arg(format!("--filename={}/", start_dir.trim_end_matches('/')));
        }
        let out = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .map_err(|e| e.to_string())?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Ok(if out.status.success() && !s.is_empty() {
            Some(s)
        } else {
            None
        });
    }
    if let Some(kd) = crate::gioio::find_in_path("kdialog") {
        let mut cmd = Command::new(kd);
        cmd.args(["--getexistingdirectory", start_dir, "--title", title]);
        let out = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .map_err(|e| e.to_string())?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Ok(if out.status.success() && !s.is_empty() {
            Some(s)
        } else {
            None
        });
    }
    Err("no folder picker tool found".into())
}

fn format_gap_spin(val: f64) -> String {
    if val <= 0.0 {
        return i18n::tr("one group per day").to_string();
    }
    plan::tr_tpl("{0} hours", "{0} години").replace("{0}", &format!("{val:.1}"))
}

fn parse_gap_spin(raw: &str) -> Result<f64, String> {
    let t = raw.trim().to_lowercase();
    let per_day = i18n::tr("one group per day").to_lowercase();
    if t == "one group per day"
        || t == per_day
        || t == "одна група на день"
        || t == "0"
        || t == "0.0"
        || t == "0,0"
    {
        return Ok(0.0);
    }
    let mut stripped = t.as_str();
    let loc_hours_suf = plan::tr_tpl("{0} hours", "{0} години")
        .split("{0}")
        .nth(1)
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    if !loc_hours_suf.is_empty() {
        if let Some(rest) = stripped.strip_suffix(loc_hours_suf.as_str()) {
            stripped = rest;
        }
    }
    for suf in [
        "hours", "hour", "h", "години", "година", "годин", "год.", "год", "г",
    ] {
        if let Some(rest) = stripped.strip_suffix(suf) {
            stripped = rest;
            break;
        }
    }
    let norm = stripped.trim().replace(',', ".");
    let v: f64 = norm.parse().map_err(|_| {
        plan::tr_tpl(
            "gap_hours: needs a number 0..720",
            "Інтервал: потрібне число від 0 до 720",
        )
        .to_string()
    })?;
    if !v.is_finite() || !(0.0..=720.0).contains(&v) {
        return Err(plan::tr_tpl(
            "gap_hours: must be 0..720",
            "Інтервал: має бути від 0 до 720",
        )
        .to_string());
    }
    Ok(v)
}

fn tr_opt_err(e: String) -> String {
    let tr = i18n::tr_dyn(&e);
    if tr != e {
        return tr.into_owned();
    }
    if let Some(ex) = e.strip_prefix("needs a folder pattern, e.g. ") {
        return plan::tr_tpl(
            "needs a folder pattern, e.g. {0}",
            "потрібен шаблон теки, напр. {0}",
        )
        .replace("{0}", ex);
    }
    e
}

#[allow(clippy::too_many_arguments)]
fn render_options(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    pal: &Palette,
    pic: &TextInput,
    vid: &TextInput,
    pat: &TextInput,
    gap: &TextInput,
    delete_after: bool,
    example_text: &str,
    err_text: &str,
    focus: FocusField,
    pat_open: bool,
    pat_hover: Option<usize>,
    hover_pos: (i32, i32),
) -> OptsLayout {
    let s = |v: i32| widgets::px(v, scale);
    let b1 = widgets::px1(scale);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.window);

    let pad = s(16);
    let cpad = s(14);
    let inner_w = (w - pad * 2).max(s(280));
    let lbl_pic = i18n::tr("Import photos to:");
    let lbl_vid = i18n::tr("Import videos to:");
    let lbl_pat = i18n::tr("Folder name:");
    let lbl_gap = i18n::tr("New group after:");
    let browse_lbl = i18n::tr("Browse...");
    let label_col_w = [lbl_pic, lbl_vid, lbl_pat, lbl_gap]
        .iter()
        .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiRegular) + s(4))
        .fold(s(112), i32::max);
    let row_h = s(28);
    let row_gap = s(10);
    let browse_w =
        (text.measure_width(browse_lbl, 12.0, scale, FontRole::UiRegular) + s(24)).max(s(92));
    let btn_gap = s(8);
    let (asc, desc, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let (asc11, _desc11, lh11) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let (asc_t, _desc_t, lh_t) = text.line_metrics(16.0, scale, FontRole::UiBold);
    let (asc_b, desc_b, _lh_b) = text.line_metrics(12.5, scale, FontRole::UiBold);

    let mut y = s(14);
    let mut lay = OptsLayout::default();

    // Dialog heading
    surf.draw_text(
        text,
        pad,
        y + asc_t,
        w - pad,
        i18n::tr("Import options"),
        16.0,
        scale,
        FontRole::UiBold,
        pal.heading,
    );
    y += lh_t + s(10);

    // Card 1: Destinations & Grouping (12 lpx C6 elevated card)
    let card1_h = cpad + row_h + row_gap + row_h + row_gap + row_h + s(5) + lh11 + s(8) + row_h + cpad;
    draw_card(surf, pad, y, inner_w, card1_h, scale, &pal.tok);

    let cx = pad + cpad;
    let c_right = pad + inner_w - cpad;
    let fx = cx + label_col_w + s(8);
    let browse_x = c_right - browse_w;
    let fw = (browse_x - btn_gap - fx).max(s(120));
    let full_fw = (c_right - fx).max(s(120));

    let mut cy = y + cpad;

    // Row 1: Import photos to:
    let ty1 = cy + (row_h - (asc + desc)) / 2 + asc;
    surf.draw_text(text, cx, ty1, cx + label_col_w, lbl_pic, 12.0, scale, FontRole::UiRegular, pal.text_dim);
    lay.pic_field = Rect::new(fx, cy, fw, row_h);
    lay.pic_browse = Rect::new(browse_x, cy, browse_w, row_h);
    pic.draw(surf, text, lay.pic_field, focus == FocusField::Pic, pal, scale, 0);
    widgets::draw_button(
        surf,
        text,
        lay.pic_browse,
        browse_lbl,
        scale,
        pal,
        false,
        true,
        lay.pic_browse.contains(hover_pos.0, hover_pos.1),
    );
    cy += row_h + row_gap;

    // Row 2: Import videos to:
    let ty2 = cy + (row_h - (asc + desc)) / 2 + asc;
    surf.draw_text(text, cx, ty2, cx + label_col_w, lbl_vid, 12.0, scale, FontRole::UiRegular, pal.text_dim);
    lay.vid_field = Rect::new(fx, cy, fw, row_h);
    lay.vid_browse = Rect::new(browse_x, cy, browse_w, row_h);
    vid.draw(surf, text, lay.vid_field, focus == FocusField::Vid, pal, scale, 0);
    widgets::draw_button(
        surf,
        text,
        lay.vid_browse,
        browse_lbl,
        scale,
        pal,
        false,
        true,
        lay.vid_browse.contains(hover_pos.0, hover_pos.1),
    );
    cy += row_h + row_gap;

    // Row 3: Folder name: (editable combo)
    let ty3 = cy + (row_h - (asc + desc)) / 2 + asc;
    surf.draw_text(text, cx, ty3, cx + label_col_w, lbl_pat, 12.0, scale, FontRole::UiRegular, pal.text_dim);
    let arrow_w = s(24);
    lay.pat_field = Rect::new(fx, cy, full_fw, row_h);
    lay.pat_arrow = Rect::new(fx + full_fw - arrow_w, cy, arrow_w, row_h);
    pat.draw(surf, text, lay.pat_field, focus == FocusField::Pattern, pal, scale, arrow_w);
    // Subtle divider & dropdown chevron inside rounded combo
    surf.fill_rect(
        lay.pat_arrow.x,
        lay.pat_arrow.y + s(5),
        b1,
        (lay.pat_arrow.h - s(10)).max(2),
        pal.border,
    );
    let acx = lay.pat_arrow.x + lay.pat_arrow.w / 2;
    let acy = lay.pat_arrow.y + lay.pat_arrow.h / 2 - s(1);
    let arrow_col = if lay.pat_arrow.contains(hover_pos.0, hover_pos.1) || pat_open {
        pal.accent
    } else {
        pal.text_dim
    };
    for row_i in 0..s(4).max(2) {
        let half = (s(4).max(2) - 1 - row_i).max(0);
        surf.fill_rect(acx - half, acy + row_i, half * 2 + 1, 1, arrow_col);
    }
    cy += row_h + s(5);

    // Row 3b: Example: YYYY-MM-DD Holiday
    surf.draw_text(text, fx + s(2), cy + asc11, c_right, example_text, 11.5, scale, FontRole::UiRegular, pal.text_dim);
    cy += lh11 + s(8);

    // Row 4: New group after:
    let ty4 = cy + (row_h - (asc + desc)) / 2 + asc;
    surf.draw_text(text, cx, ty4, cx + label_col_w, lbl_gap, 12.0, scale, FontRole::UiRegular, pal.text_dim);
    lay.gap_field = Rect::new(fx, cy, full_fw, row_h);
    gap.draw(surf, text, lay.gap_field, focus == FocusField::Gap, pal, scale, 0);

    y += card1_h + s(12);

    // Card 2: Delete from device after importing (with Code C draw_toggle_switch)
    let warn_msg = i18n::tr("Only items whose copy on this PC was read back and checked are deleted. Deleted items cannot be brought back on the device.");
    let warn_pad_x = s(10);
    let warn_pad_y = s(7);
    let warn_inner_w = (inner_w - cpad * 2 - warn_pad_x * 2).max(s(120));
    let warn_lines = widgets::wrap_lines(text, warn_msg, 11.5, scale, FontRole::UiRegular, warn_inner_w);
    let warn_box_h = warn_pad_y * 2 + (warn_lines.len() as i32) * lh11 + ((warn_lines.len() as i32 - 1).max(0)) * s(2);
    let toggle_row_h = s(28);
    let card2_h = cpad + toggle_row_h + s(8) + warn_box_h + cpad;
    draw_card(surf, pad, y, inner_w, card2_h, scale, &pal.tok);

    let c2y = y + cpad;
    lay.del_row = Rect::new(cx - s(4), c2y, inner_w - cpad * 2 + s(8), toggle_row_h);
    let del_hov = lay.del_row.contains(hover_pos.0, hover_pos.1);
    if del_hov || focus == FocusField::Delete {
        let rr = ModernTokens::radius_px(8, lay.del_row.w, lay.del_row.h, scale);
        if del_hov {
            fill_rounded_rect(surf, lay.del_row.x, lay.del_row.y, lay.del_row.w, lay.del_row.h, rr, pal.hover);
        }
        if focus == FocusField::Delete {
            stroke_rounded_rect(surf, lay.del_row.x, lay.del_row.y, lay.del_row.w, lay.del_row.h, rr, b1, pal.accent);
        }
    }

    let sw_w = s(42);
    let sw_h = s(22);
    let sw_x = c_right - sw_w;
    let sw_y = c2y + (toggle_row_h - sw_h) / 2;
    let del_ty = c2y + (toggle_row_h - (asc_b + desc_b)) / 2 + asc_b;
    surf.draw_text(
        text,
        cx,
        del_ty,
        sw_x - s(10),
        i18n::tr("Delete from device after importing"),
        12.5,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    draw_toggle_switch(surf, sw_x, sw_y, sw_w, sw_h, delete_after, &pal.tok);

    // Subtle tinted warning callout inside Card 2
    let wy = c2y + toggle_row_h + s(8);
    let warn_box_w = inner_w - cpad * 2;
    let warn_rad = ModernTokens::radius_px(8, warn_box_w, warn_box_h, scale);
    let warn_bg = if pal.light {
        mix_rgb(pal.tok.danger, pal.card, 0.91)
    } else {
        mix_rgb(pal.tok.danger, pal.card, 0.87)
    };
    let warn_bdr = mix_rgb(pal.tok.danger, pal.border, 0.45);
    fill_rounded_rect(surf, cx, wy, warn_box_w, warn_box_h, warn_rad, warn_bg);
    stroke_rounded_rect(surf, cx, wy, warn_box_w, warn_box_h, warn_rad, b1, warn_bdr);
    let mut wly = wy + warn_pad_y;
    for line in &warn_lines {
        surf.draw_text(
            text,
            cx + warn_pad_x,
            wly + asc11,
            cx + warn_box_w - warn_pad_x,
            line,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.warn,
        );
        wly += lh11 + s(2);
    }

    y += card2_h + s(8);

    if !err_text.is_empty() {
        let err_lines = widgets::wrap_lines(text, err_text, 12.0, scale, FontRole::UiRegular, inner_w);
        for line in &err_lines {
            surf.draw_text(text, pad, y + asc, w - pad, line, 12.0, scale, FontRole::UiRegular, pal.warn);
            y += lh + s(2);
        }
    }

    // Bottom footer bar + full-pill OK / Cancel buttons
    let foot_h = s(52);
    let foot_y = h - foot_h;
    surf.fill_rect(0, foot_y, w, foot_h, pal.sidebar);
    surf.fill_rect(0, foot_y, w, b1, pal.border);

    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");
    let ok_w = text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold) + s(28);
    let cancel_w = text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + s(28);
    let bw = ok_w.max(cancel_w).max(s(92));
    let bh = s(30);
    let by = foot_y + (foot_h - bh) / 2;
    lay.cancel_btn = Rect::new(w - pad - bw, by, bw, bh);
    lay.ok_btn = Rect::new(lay.cancel_btn.x - btn_gap - bw, by, bw, bh);
    widgets::draw_button(
        surf,
        text,
        lay.ok_btn,
        ok_lbl,
        scale,
        pal,
        true,
        true,
        lay.ok_btn.contains(hover_pos.0, hover_pos.1),
    );
    widgets::draw_button(
        surf,
        text,
        lay.cancel_btn,
        cancel_lbl,
        scale,
        pal,
        false,
        true,
        lay.cancel_btn.contains(hover_pos.0, hover_pos.1),
    );

    // Pattern combo popup (10 lpx rounded surface drawn on top if open)
    if pat_open {
        let item_h = s(26);
        let pop_pad = s(4);
        let pop_h = item_h * (PATTERNS.len() as i32) + pop_pad * 2;
        let pop = Rect::new(
            lay.pat_field.x,
            lay.pat_field.y + lay.pat_field.h + s(3),
            lay.pat_field.w,
            pop_h,
        );
        let pop_r = ModernTokens::radius_px(pal.tok.r_input, pop.w, pop.h, scale);
        fill_rounded_rect(surf, pop.x, pop.y, pop.w, pop.h, pop_r, pal.card2);
        stroke_rounded_rect(surf, pop.x, pop.y, pop.w, pop.h, pop_r, b1, pal.border_strong);
        for (i, &pstr) in PATTERNS.iter().enumerate() {
            let rr = Rect::new(
                pop.x + pop_pad,
                pop.y + pop_pad + (i as i32) * item_h,
                pop.w - pop_pad * 2,
                item_h,
            );
            let is_hov = pat_hover == Some(i);
            if is_hov {
                let hr = ModernTokens::radius_px(6, rr.w, rr.h, scale);
                fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, hr, pal.accent);
            }
            let fg = if is_hov { pal.accent_ink } else { pal.field_text };
            let py = rr.y + (rr.h - (asc + desc)) / 2 + asc;
            surf.draw_text(
                text,
                rr.x + s(8),
                py,
                rr.x + rr.w - s(6),
                pstr,
                12.0,
                scale,
                FontRole::UiRegular,
                fg,
            );
            lay.pat_rows.push(rr);
        }
    }

    lay
}

#[allow(clippy::too_many_arguments)]
pub fn show_options_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    scale: f32,
    pal: &Palette,
    current: &Settings,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<OptionsResult> {
    let eff_scale = scale.max(0.5);
    let is_en = i18n::current_locale() == "en";
    let log_w = if is_en { 588 } else { 640 };
    let log_h = if is_en { 428 } else { 460 };
    let want_w = ((log_w as f32) * eff_scale).round() as u32;
    let want_h = ((log_h as f32) * eff_scale).round() as u32;

    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let (want_x, want_y) = if parent != 0 && parent != root {
        if let Some((px, py, pw, ph)) = window_geom::query_outer_geometry(conn, root, parent) {
            (px + (pw as i32 - want_w as i32) / 2, py + (ph as i32 - want_h as i32) / 2)
        } else {
            (
                (i32::from(screen.width_in_pixels) - want_w as i32) / 2,
                (i32::from(screen.height_in_pixels) - want_h as i32) / 2,
            )
        }
    } else {
        (
            (i32::from(screen.width_in_pixels) - want_w as i32) / 2,
            (i32::from(screen.height_in_pixels) - want_h as i32) / 2,
        )
    };

    let (x, y, cw, ch) = window_geom::clamp_to_workarea(conn, screen_num, want_x, want_y, want_w, want_h, 420, 340);
    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let Ok(zfw) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        cw,
        ch,
        cw,
        ch,
        Some((cw, ch)),
        mask,
    ) else {
        return None;
    };
    window_geom::set_window_title(conn, zfw.window, i18n::tr("Import options"));
    if parent != 0 && parent != root {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            zfw.window,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[parent],
        );
    }
    if let (Ok(Ok(wt)), Ok(Ok(wd))) = (
        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE").map(|c| c.reply()),
        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DIALOG").map(|c| c.reply()),
    ) {
        let _ = conn.change_property32(PropMode::REPLACE, zfw.window, wt.atom, AtomEnum::ATOM, &[wd.atom]);
    }

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let mut cursors = CursorManager::new(conn, screen_num, eff_scale);
    let mut wheel = WheelCoalescer::new();
    let mut pkeys = PhysicalKeys::from_connection(conn);
    let mut text_keys = TextKeymap::from_connection(conn);

    let mut pic = TextInput::new(
        &current.pictures,
        settings::short_home(&settings::user_dir("PICTURES")),
    );
    let mut vid = TextInput::new(
        &current.videos,
        settings::short_home(&settings::user_dir("VIDEOS")),
    );
    let mut pat = TextInput::new(&current.pattern, settings::DEFAULT_PATTERN);
    let mut gap_val = current.gap_hours;
    let mut gap = TextInput::new(format_gap_spin(gap_val), i18n::tr("4.0 hours"));
    let mut delete_after = current.delete_after;
    let mut err_text = String::new();
    let mut focus = FocusField::Pic;
    let mut pat_open = false;
    let mut pat_hover: Option<usize> = None;
    let mut hover_pos = (-1, -1);

    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let compute_example = |p: &str| -> String {
        match settings::validate_pattern(p) {
            Ok(valid) => {
                let pfx = plan::tr_tpl("Example:", "Приклад:");
                let sample = plan::folder_name(&valid, now_ts, i18n::tr("Holiday"));
                format!("{pfx} {sample}")
            }
            Err(e) => tr_opt_err(e),
        }
    };
    let mut example_text = compute_example(&pat.text);

    let mut lay = render_options(
        &mut surf,
        text,
        eff_scale,
        pal,
        &pic,
        &vid,
        &pat,
        &gap,
        delete_after,
        &example_text,
        &err_text,
        focus,
        pat_open,
        pat_hover,
        hover_pos,
    );
    let _ = conn.map_window(zfw.window);
    let _ = surf.present(conn, zfw.window, zfw.gc, zfw.depth);
    // Take the keyboard: the text fields are useless while the main window keeps the focus.
    window_geom::raise_and_activate(conn, zfw.root, zfw.window);

    let mut result: Option<OptionsResult> = None;
    let mut open = true;

    let mut pending_ev: Option<Event> = None;
    while open {
        if crate::ui::term_requested() {
            // Asked to quit (session end, kill): close like Cancel, the main loop then exits.
            break;
        }
        let mut dirty = false;
        while let Some(ev) = pending_ev.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            match ev {
                ref ev if keytext::is_keymap_change(ev) => {
                    // Layouts were added / switched sets: re-read both key tables.
                    pkeys = PhysicalKeys::from_connection(conn);
                    text_keys = TextKeymap::from_connection(conn);
                }
                Event::Expose(e) if e.window == zfw.window && e.count == 0 => {
                    dirty = true;
                }
                Event::Expose(e) if e.window == parent && e.count == 0 => {
                    on_parent_expose();
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(sc) => {
                    clip.handle_selection_clear(&sc);
                }
                Event::ClientMessage(cm) if cm.window == zfw.window => {
                    if cm.type_ == zfw.wm_protocols && cm.data.as_data32()[0] == zfw.wm_delete_window {
                        open = false;
                    }
                }
                Event::MotionNotify(m) if m.event == zfw.window => {
                    let (mx, my) = (i32::from(m.event_x), i32::from(m.event_y));
                    hover_pos = (mx, my);
                    if pat_open {
                        let nh = lay.pat_rows.iter().position(|r| r.contains(mx, my));
                        if nh != pat_hover {
                            pat_hover = nh;
                            dirty = true;
                        }
                        cursors.set(conn, zfw.window, CursorKind::Pointer);
                    } else {
                        let ck = if lay.pic_field.contains(mx, my)
                            || lay.vid_field.contains(mx, my)
                            || (lay.pat_field.contains(mx, my) && !lay.pat_arrow.contains(mx, my))
                            || lay.gap_field.contains(mx, my)
                        {
                            CursorKind::Text
                        } else if lay.pic_browse.contains(mx, my)
                            || lay.vid_browse.contains(mx, my)
                            || lay.pat_arrow.contains(mx, my)
                            || lay.del_row.contains(mx, my)
                            || lay.ok_btn.contains(mx, my)
                            || lay.cancel_btn.contains(mx, my)
                        {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        };
                        cursors.set(conn, zfw.window, ck);
                        dirty = true;
                    }
                }
                Event::LeaveNotify(l) if l.event == zfw.window => {
                    hover_pos = (-1, -1);
                    cursors.set(conn, zfw.window, CursorKind::Arrow);
                    dirty = true;
                }
                Event::ButtonPress(bp) if bp.event == zfw.window => {
                    let (mx, my) = (i32::from(bp.event_x), i32::from(bp.event_y));
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if lay.gap_field.contains(mx, my) && wheel.accept(dir, bp.time) {
                            let cur_v = parse_gap_spin(&gap.text).unwrap_or(gap_val);
                            let delta = if dir > 0 { 0.5 } else { -0.5 };
                            gap_val = (cur_v + delta).clamp(0.0, 720.0);
                            gap.set_text(format_gap_spin(gap_val));
                            dirty = true;
                        }
                        continue;
                    }
                    if bp.detail != 1 {
                        continue;
                    }
                    if pat_open {
                        if let Some(idx) = lay.pat_rows.iter().position(|r| r.contains(mx, my)) {
                            pat.set_text(PATTERNS[idx]);
                            example_text = compute_example(&pat.text);
                            pat_open = false;
                            pat_hover = None;
                            focus = FocusField::Pattern;
                            dirty = true;
                            continue;
                        }
                        pat_open = false;
                        pat_hover = None;
                        dirty = true;
                        if lay.pat_arrow.contains(mx, my) {
                            continue;
                        }
                    }

                    if lay.pic_field.contains(mx, my) {
                        focus = FocusField::Pic;
                        pic.place_cursor_at_x(text, mx - lay.pic_field.x - widgets::input_pad_x(eff_scale), eff_scale);
                        dirty = true;
                    } else if lay.vid_field.contains(mx, my) {
                        focus = FocusField::Vid;
                        vid.place_cursor_at_x(text, mx - lay.vid_field.x - widgets::input_pad_x(eff_scale), eff_scale);
                        dirty = true;
                    } else if lay.pat_arrow.contains(mx, my) {
                        focus = FocusField::Pattern;
                        pat_open = !pat_open;
                        pat_hover = PATTERNS.iter().position(|&p| p == pat.text.trim());
                        dirty = true;
                    } else if lay.pat_field.contains(mx, my) {
                        focus = FocusField::Pattern;
                        pat.place_cursor_at_x(text, mx - lay.pat_field.x - widgets::input_pad_x(eff_scale), eff_scale);
                        dirty = true;
                    } else if lay.gap_field.contains(mx, my) {
                        focus = FocusField::Gap;
                        gap.place_cursor_at_x(text, mx - lay.gap_field.x - widgets::input_pad_x(eff_scale), eff_scale);
                        dirty = true;
                    } else if lay.del_row.contains(mx, my) {
                        focus = FocusField::Delete;
                        delete_after = !delete_after;
                        dirty = true;
                    } else if lay.pic_browse.contains(mx, my) {
                        let start = if pic.text.trim().is_empty() {
                            settings::user_dir("PICTURES").to_string_lossy().into_owned()
                        } else {
                            settings::expand_user(&pic.text)
                        };
                        match pick_folder_external(i18n::tr("Choose where to import photos"), &start) {
                            Ok(Some(chosen)) => {
                                pic.set_text(chosen);
                                err_text.clear();
                            }
                            Ok(None) => {}
                            Err(e) => {
                                let msg = i18n::tr_dyn(&e);
                                err_text = plan::tr_tpl(
                                    "The folder picker could not open: {0}",
                                    "Не вдалося відкрити вибір теки: {0}",
                                )
                                .replace("{0}", &msg);
                            }
                        }
                        dirty = true;
                    } else if lay.vid_browse.contains(mx, my) {
                        let start = if vid.text.trim().is_empty() {
                            settings::user_dir("VIDEOS").to_string_lossy().into_owned()
                        } else {
                            settings::expand_user(&vid.text)
                        };
                        match pick_folder_external(i18n::tr("Choose where to import videos"), &start) {
                            Ok(Some(chosen)) => {
                                vid.set_text(chosen);
                                err_text.clear();
                            }
                            Ok(None) => {}
                            Err(e) => {
                                let msg = i18n::tr_dyn(&e);
                                err_text = plan::tr_tpl(
                                    "The folder picker could not open: {0}",
                                    "Не вдалося відкрити вибір теки: {0}",
                                )
                                .replace("{0}", &msg);
                            }
                        }
                        dirty = true;
                    } else if lay.cancel_btn.contains(mx, my) {
                        open = false;
                    } else if lay.ok_btn.contains(mx, my) {
                        if let Some(ok_res) = try_validate_and_confirm(
                            conn,
                            screen_num,
                            zfw.window,
                            text,
                            eff_scale,
                            pal.light,
                            current.delete_after,
                            &pic.text,
                            &vid.text,
                            &pat.text,
                            &gap.text,
                            delete_after,
                            &mut err_text,
                            &mut || {
                                let _ = surf.present(conn, zfw.window, zfw.gc, zfw.depth);
                                on_parent_expose();
                            },
                        ) {
                            result = Some(ok_res);
                            open = false;
                        } else {
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == zfw.window => {
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let ks0 = pkeys.group0_keysym(kp.detail);

                    if ks0 == XK_ESCAPE {
                        if pat_open {
                            pat_open = false;
                            dirty = true;
                        } else {
                            open = false;
                        }
                        continue;
                    }
                    if ks0 == XK_TAB {
                        pat_open = false;
                        focus = next_focus(focus, shift);
                        dirty = true;
                        continue;
                    }
                    if ks0 == XK_RETURN || ks0 == XK_KP_ENTER {
                        if pat_open {
                            if let Some(i) = pat_hover {
                                pat.set_text(PATTERNS[i]);
                                example_text = compute_example(&pat.text);
                            }
                            pat_open = false;
                            dirty = true;
                        } else if focus == FocusField::CancelBtn {
                            open = false;
                        } else if let Some(ok_res) = try_validate_and_confirm(
                            conn,
                            screen_num,
                            zfw.window,
                            text,
                            eff_scale,
                            pal.light,
                            current.delete_after,
                            &pic.text,
                            &vid.text,
                            &pat.text,
                            &gap.text,
                            delete_after,
                            &mut err_text,
                            &mut || {
                                let _ = surf.present(conn, zfw.window, zfw.gc, zfw.depth);
                                on_parent_expose();
                            },
                        ) {
                            result = Some(ok_res);
                            open = false;
                        } else {
                            dirty = true;
                        }
                        continue;
                    }

                    if focus == FocusField::Delete && ks0 == XK_SPACE {
                        delete_after = !delete_after;
                        dirty = true;
                        continue;
                    }
                    if focus == FocusField::Gap && (ks0 == XK_UP || ks0 == XK_DOWN) {
                        let cur_v = parse_gap_spin(&gap.text).unwrap_or(gap_val);
                        let delta = if ks0 == XK_UP { 0.5 } else { -0.5 };
                        gap_val = (cur_v + delta).clamp(0.0, 720.0);
                        gap.set_text(format_gap_spin(gap_val));
                        dirty = true;
                        continue;
                    }
                    if pat_open && (ks0 == XK_UP || ks0 == XK_DOWN) {
                        let len = PATTERNS.len();
                        pat_hover = Some(match pat_hover {
                            Some(i) if ks0 == XK_UP => (i + len - 1) % len,
                            Some(i) => (i + 1) % len,
                            None => 0,
                        });
                        dirty = true;
                        continue;
                    }

                    let active_input = match focus {
                        FocusField::Pic => Some(&mut pic),
                        FocusField::Vid => Some(&mut vid),
                        FocusField::Pattern => Some(&mut pat),
                        FocusField::Gap => Some(&mut gap),
                        _ => None,
                    };
                    if let Some(inp) = active_input {
                        if ctrl {
                            match ks0 {
                                0x0061 | 0x0041 => {
                                    inp.select_all = true;
                                    dirty = true;
                                }
                                0x0063 | 0x0043 => {
                                    clip.set_text(conn, zfw.window, inp.text.clone());
                                }
                                0x0078 | 0x0058 => {
                                    clip.set_text(conn, zfw.window, inp.text.clone());
                                    inp.set_text("");
                                    dirty = true;
                                }
                                0x0076 | 0x0056 => {
                                    if let Some(pasted) =
                                        clip.read_text(conn, zfw.window, false, Duration::from_millis(120))
                                    {
                                        inp.insert_str(&pasted);
                                        dirty = true;
                                    }
                                }
                                _ => {}
                            }
                        } else {
                            match ks0 {
                                XK_BACKSPACE => {
                                    if inp.backspace() {
                                        dirty = true;
                                    }
                                }
                                XK_DELETE => {
                                    if inp.delete() {
                                        dirty = true;
                                    }
                                }
                                XK_LEFT => {
                                    inp.move_left();
                                    dirty = true;
                                }
                                XK_RIGHT => {
                                    inp.move_right();
                                    dirty = true;
                                }
                                XK_HOME => {
                                    inp.move_home();
                                    dirty = true;
                                }
                                XK_END => {
                                    inp.move_end();
                                    dirty = true;
                                }
                                _ => {
                                    if let Some(ch) = text_keys.typed_char(kp.detail, u16::from(kp.state)) {
                                        inp.insert_char(ch);
                                        dirty = true;
                                    }
                                }
                            }
                        }
                        if focus == FocusField::Pattern && dirty {
                            example_text = compute_example(&pat.text);
                        }
                    }
                }
                _ => {}
            }
        }

        if !open {
            break;
        }
        if dirty {
            lay = render_options(
                &mut surf,
                text,
                eff_scale,
                pal,
                &pic,
                &vid,
                &pat,
                &gap,
                delete_after,
                &example_text,
                &err_text,
                focus,
                pat_open,
                pat_hover,
                hover_pos,
            );
            let _ = surf.present(conn, zfw.window, zfw.gc, zfw.depth);
            let _ = conn.flush();
        }
        // Sleep until an X event or a termination signal (the main loop's self-pipe; it is
        // not drained here, the main loop does that after this dialog returns). Nothing in
        // this dialog animates, so an idle dialog costs zero wakeups.
        let sig_rd = crate::ui::signal_pipe_rd();
        let mut pfds = [
            libc::pollfd {
                fd: conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sig_rd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // Without the self-pipe a signal is only seen through the flag: re-check it 4x/s.
        let (nfds, timeout) = if sig_rd >= 0 { (2, -1) } else { (1, 250) };
        // Rendering can do round trips that pull events into x11rb's own queue; the socket is
        // then empty and poll(2) would sleep past them. Take one queued event first.
        if pending_ev.is_none() {
            pending_ev = conn.poll_for_event().ok().flatten();
        }
        if pending_ev.is_none() {
            unsafe {
                libc::poll(pfds.as_mut_ptr(), nfds, timeout);
            }
        }
    }

    cursors.release(conn);
    let _ = conn.unmap_window(zfw.window);
    surf.release(conn);
    let _ = conn.free_gc(zfw.gc);
    let _ = conn.destroy_window(zfw.window);
    if parent != 0 && parent != zfw.root {
        // Hand the keyboard back to the import window.
        window_geom::raise_and_activate(conn, zfw.root, parent);
    }
    let _ = conn.sync();
    on_parent_expose();
    shm_surface::trim_heap();
    result
}

fn next_focus(cur: FocusField, back: bool) -> FocusField {
    let order = [
        FocusField::Pic,
        FocusField::Vid,
        FocusField::Pattern,
        FocusField::Gap,
        FocusField::Delete,
        FocusField::OkBtn,
        FocusField::CancelBtn,
    ];
    let i = order.iter().position(|&f| f == cur).unwrap_or(0);
    if back {
        order[(i + order.len() - 1) % order.len()]
    } else {
        order[(i + 1) % order.len()]
    }
}

#[allow(clippy::too_many_arguments)]
fn try_validate_and_confirm(
    conn: &RustConnection,
    screen_num: usize,
    dlg_win: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    was_delete: bool,
    pic_raw: &str,
    vid_raw: &str,
    pat_raw: &str,
    gap_raw: &str,
    delete_after: bool,
    err_text: &mut String,
    on_expose: &mut dyn FnMut(),
) -> Option<OptionsResult> {
    let pictures = match settings::validate_folder(pic_raw) {
        Ok(v) => v,
        Err(e) => {
            *err_text = tr_opt_err(e);
            return None;
        }
    };
    let videos = match settings::validate_folder(vid_raw) {
        Ok(v) => v,
        Err(e) => {
            *err_text = tr_opt_err(e);
            return None;
        }
    };
    let pattern = match settings::validate_pattern(pat_raw) {
        Ok(v) => v,
        Err(e) => {
            *err_text = tr_opt_err(e);
            return None;
        }
    };
    let gap_hours = match parse_gap_spin(gap_raw) {
        Ok(v) => v,
        Err(e) => {
            *err_text = tr_opt_err(e);
            return None;
        }
    };
    err_text.clear();

    if delete_after && !was_delete {
        let confirmed = dialogs::show_confirm_dialog(
            conn,
            screen_num,
            dlg_win,
            text,
            scale,
            light,
            &ConfirmOpts {
                title: i18n::tr("Delete from device"),
                heading: i18n::tr("Delete the imported items from the device?"),
                body: i18n::tr("Each item is read again from the device and compared with its copy on this PC first; only matching items are deleted. Deleted items cannot be brought back on the device."),
                confirm_label: i18n::tr("Yes"),
                cancel_label: i18n::tr("No"),
                danger: true,
            },
            on_expose,
        );
        if !confirmed {
            return None;
        }
    }

    Some(OptionsResult {
        pictures,
        videos,
        pattern,
        gap_hours,
        delete_after,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_gap_spin_accepts_english_and_ukrainian_inputs() {
        assert_eq!(parse_gap_spin("one group per day").unwrap(), 0.0);
        assert_eq!(parse_gap_spin("одна група на день").unwrap(), 0.0);
        assert_eq!(parse_gap_spin("4.0 hours").unwrap(), 4.0);
        assert_eq!(parse_gap_spin("4.0 години").unwrap(), 4.0);
        assert_eq!(parse_gap_spin("4,5 год").unwrap(), 4.5);
        assert_eq!(parse_gap_spin("12 h").unwrap(), 12.0);
        assert!(parse_gap_spin("721 години").is_err());
        assert!(parse_gap_spin("-1 hours").is_err());
    }
}
