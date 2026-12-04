//! Native 200% HiDPI modal dialogs for Disk Management (zero-flicker MIT-SHM,
//! Dark + Light, `on_host_expose` uncomposited safety, full keyboard support):
//! - Volume Properties (General + 3D Pie, Tools, Hardware, Details)
//! - Disk Properties (General, Volumes, Health SMART, Details)
//! - Tier A Refusal dialog
//! - Tier B Red Danger Confirmation (`ConfirmB`: red band, warnings, Before/After
//!   MiniMaps, dry-run UDisks2 calls, exact typed confirmation + countdown)
//! - Tier C Normal Warning Confirmation (`question_c` + dry-run calls)
//! - Read-only Agent Gate dry-run notice
//! - Format Volume dialog, Change Drive Letter & Paths dialog, Initialize Disk dialog
//! - About Disk Management (`nfua_common_rs::dialogs::show_about_dialog`, sharp 90° 3×3 logo)

use std::env;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_TAB,
    XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xkb::{self, CoreKeymap};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, InputFocus, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::actions::{
    action_verb, available, fstab_paths_for, fs_choices_for_size, grow_mode, next_gap_after,
    shrink_mode, LettersInfo, MiniSeg, Plan,
};
use crate::icons::{draw_drive_icon, draw_usage_pie, draw_warning_triangle, DriveIconKind};
use crate::model::{
    device_status_line, format_byte_count, format_commas, format_gb, format_human_size,
    smart_detail_rows, tier_line_for_disk, tier_line_for_volume, Disk, Gap, ItemRef, Layout,
    Volume, GIB, MIB,
};
use crate::ntfs_fstab;
use crate::palette::{Palette, Rgb};
use crate::ui::{
    blend_rgb, compute_segment_widths, draw_hatch, elide_dots, fill_rounded_rect,
    fill_rounded_top_bar, fs_badge_colors, px, stroke_rounded_rect, Rect,
};

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;

fn confirm_delay_secs() -> f64 {
    env::var("NFUA_DISKMGMT_CONFIRM_DELAY")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map(|v| v.max(0.0))
        .unwrap_or(5.0)
}

pub(crate) fn create_modal_window(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    title: &str,
    w: u32,
    h: u32,
) -> Option<(window_geom::ZeroFlickerWindow, ShmSurface)> {
    let screen = &conn.setup().roots[screen_num];
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;
    let (cx, cy) = window_geom::query_outer_geometry(conn, screen.root, parent)
        .map(|(px_, py_, pw, ph)| (px_ + (pw as i32 - w as i32) / 2, py_ + (ph as i32 - h as i32) / 2))
        .unwrap_or(((scr_w - w as i32) / 2, (scr_h - h as i32) / 2));
    let (x, y, cw, ch) = window_geom::clamp_client_to_workarea(conn, screen_num, cx, cy, w, h, w, h);

    let zwin = window_geom::create_zero_flicker_window(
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
    window_geom::set_window_title(conn, zwin.window, title);
    window_geom::set_wm_class(conn, zwin.window, "nfua-diskmgmt", "nfua-diskmgmt");
    let _ = conn.change_property32(
        PropMode::REPLACE,
        zwin.window,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    Some((zwin, surf))
}

pub(crate) fn destroy_modal(
    conn: &RustConnection,
    zwin: &window_geom::ZeroFlickerWindow,
    surf: &mut ShmSurface,
    on_host_expose: &mut dyn FnMut(),
) {
    let _ = conn.unmap_window(zwin.window);
    let _ = conn.destroy_window(zwin.window);
    let _ = conn.free_gc(zwin.gc);
    surf.release(conn);
    let _ = conn.sync();
    on_host_expose();
}

pub(crate) fn wait_x11_event_timeout(conn: &RustConnection, timeout_ms: i32) -> bool {
    let fd = conn.stream().as_raw_fd();
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut pfd, 1, timeout_ms) > 0 }
}

pub(crate) fn keysym_to_ascii_char(ks: u32) -> Option<char> {
    if (0x20..=0x7e).contains(&ks) {
        char::from_u32(ks)
    } else {
        None
    }
}

/// Idle heartbeat of the modal dialog loops. They only react to X11 events (a timeout just
/// loops back), so a long timeout keeps an open dialog at 0.00% idle CPU.
pub(crate) const MODAL_IDLE_MS: i32 = 1000;

/// Layout-aware text input for free-text label fields (Ukrainian layout, AltGr, Caps Lock) via
/// the shared `nfua_common_rs::xkb` decoder. Typed confirmations keep the physical US keys.
pub(crate) struct LabelKeys {
    map: CoreKeymap,
    level3: u16,
}

impl LabelKeys {
    pub(crate) fn from_connection(conn: &RustConnection) -> Self {
        // Ask the server to report the active layout group in core key states.
        let _ = xkb::enable_xkb_text_input(conn);
        let map = CoreKeymap::from_connection(conn);
        let level3 = xkb::level3_mask(conn, &map);
        Self { map, level3 }
    }

    /// Printable character for a key press, or `None` for control / shortcut keys.
    /// `fallback_ks` (the physical US keysym) is used when the server keymap can't be read.
    pub(crate) fn text_char(&self, keycode: u8, state: u16, fallback_ks: u32) -> Option<char> {
        label_text_char(&self.map, self.level3, keycode, state, fallback_ks)
    }
}

pub(crate) fn label_text_char(
    map: &CoreKeymap,
    level3: u16,
    keycode: u8,
    state: u16,
    fallback_ks: u32,
) -> Option<char> {
    if state & (xkb::STATE_CONTROL | xkb::STATE_MOD1) != 0 {
        return None;
    }
    if map.is_empty() {
        return keysym_to_ascii_char(fallback_ks);
    }
    xkb::keysym_to_char(map.lookup_with_level3(keycode, state, level3)).filter(|c| !c.is_control())
}

/// Append `ch` to a label field unless that would exceed `max_bytes` (file-system label limits
/// are in bytes, and a Cyrillic letter takes two).
pub(crate) fn push_label_char(label: &mut String, ch: char, max_bytes: usize) -> bool {
    if label.len() + ch.len_utf8() > max_bytes {
        return false;
    }
    label.push(ch);
    true
}

pub(crate) fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    lpx: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let mut out = Vec::new();
    for para in s.split('\n') {
        if para.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            let w = text.layout_line(&cand, lpx, scale, role).width_phys;
            if !cur.is_empty() && w > max_w {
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
    out
}

pub(crate) fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    enabled: bool,
    hovered: bool,
    is_default: bool,
    danger: bool,
    scale: f32,
    pal: &Palette,
) {
    let one = px(1, scale).max(1);
    let rad = px(5, scale);
    let lpx = 12.0f32;
    let (bg, border, fg, role) = if !enabled {
        (pal.pill_disabled_bg, pal.line, pal.disabled_text, FontRole::UiRegular)
    } else if danger {
        let b = if hovered {
            blend_rgb(pal.danger_button, (255, 255, 255), 0.14)
        } else {
            pal.danger_button
        };
        (b, pal.danger_band, (255, 255, 255), FontRole::UiBold)
    } else if is_default {
        let b = if hovered {
            blend_rgb(pal.accent, (255, 255, 255), 0.14)
        } else {
            pal.accent
        };
        (b, b, pal.on_accent, FontRole::UiBold)
    } else if hovered {
        (pal.button_hover, pal.tb_hover_border, pal.text, FontRole::UiRegular)
    } else {
        (pal.button_bg, pal.border, pal.text, FontRole::UiRegular)
    };
    fill_rounded_rect(surf, r, rad, bg);
    stroke_rounded_rect(surf, r, rad, one, border);

    let lm = text.layout_line(label, lpx, scale, role);
    let tx = r.x + (r.w - lm.width_phys) / 2;
    let ty = r.y + (r.h - lm.line_height_phys) / 2 + lm.ascent_phys;
    surf.draw_text(
        text,
        tx.max(r.x + px(4, scale)),
        ty,
        r.right() - px(4, scale),
        label,
        lpx,
        scale,
        role,
        fg,
    );
}

fn draw_minimap(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    segs: &[MiniSeg],
    r: Rect,
    scale: f32,
    pal: &Palette,
) {
    let one = px(1, scale).max(1);
    let two = px(2, scale).max(2);
    let rad = px(4, scale);
    let band_h = px(4, scale);
    let sep = px(4, scale);
    let pad = px(6, scale);
    let lpx = 11.0f32;
    let hatch_step = px(7, scale).max(5);
    surf.fill_rect(r.x, r.y, r.w, r.h, pal.map_bg);

    let fallback = vec![MiniSeg {
        kind: "none".into(),
        title: "(the disk is gone: powered off)".into(),
        fs: String::new(),
        size: 1,
        id: "none".into(),
        hl: false,
    }];
    let list = if segs.is_empty() { &fallback } else { segs };
    let sizes: Vec<u64> = list.iter().map(|s| s.size.max(1)).collect();
    let min_w = px(70, scale).min(r.w / (list.len() as i32).max(1));
    let widths = compute_segment_widths(&sizes, r.w, min_w, sep);

    let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);
    let mut x = r.x;
    for (s, sw) in list.iter().zip(widths.iter().copied()) {
        let sr = Rect::new(x, r.y, sw, r.h);
        let is_gap = s.kind != "volume";
        let base_bg = if is_gap { pal.part_unalloc_bg } else { pal.part_bg };
        let tile_bg = if s.hl {
            blend_rgb(base_bg, pal.accent, if pal.light { 0.10 } else { 0.16 })
        } else {
            base_bg
        };
        fill_rounded_rect(surf, sr, rad, tile_bg);
        if is_gap {
            let body = Rect::new(
                sr.x + two,
                sr.y + band_h + one,
                (sr.w - 4 * one).max(0),
                (sr.h - band_h - two - one).max(0),
            );
            draw_hatch(surf, body, hatch_step, one, pal.hatch);
        }
        fill_rounded_top_bar(
            surf,
            sr,
            band_h,
            rad,
            if is_gap { pal.band_free } else { pal.band_primary },
        );
        let line1 = elide_dots(text, &s.title, (sr.w - 2 * pad).max(0), lpx, scale, FontRole::UiBold);
        let y1 = sr.y + band_h + px(4, scale) + lm.ascent_phys;
        surf.draw_text(
            text,
            sr.x + pad,
            y1,
            sr.right() - pad,
            &line1,
            lpx,
            scale,
            FontRole::UiBold,
            pal.part_text,
        );
        if s.kind != "none" {
            let sub = format!("{} {}", format_gb(s.size), s.fs).trim().to_string();
            let line2 = elide_dots(text, &sub, (sr.w - 2 * pad).max(0), lpx, scale, FontRole::UiRegular);
            let y2 = y1 + lm.line_height_phys + px(1, scale);
            surf.draw_text(
                text,
                sr.x + pad,
                y2,
                sr.right() - pad,
                &line2,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.part_dim,
            );
        }
        if s.hl {
            stroke_rounded_rect(surf, sr, rad, two, pal.accent);
        } else {
            stroke_rounded_rect(surf, sr, rad, one, pal.part_line);
        }
        x += sw + sep;
    }
}

// ---------------------------------------------------------------------------
// About Dialog (F1 / Help -> About Disk Management)
// ---------------------------------------------------------------------------

pub fn show_about_diskmgmt(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    lay: &Layout,
    scale: f32,
    light: bool,
    on_host_expose: &mut dyn FnMut(),
) {
    let summary = format!(
        "Manages disks, partitions, and volumes ({} disks, {} volumes) using native block-device inspection and UDisks2.",
        format_commas(lay.disks.len() as u64),
        format_commas(lay.volumes.len() as u64)
    );
    let info = AboutInfo {
        app_name: "Disk Management",
        version: "1.0.0",
        summary: &summary,
        bullets: &[
            "Top and bottom panes switchable between Volume List, Disk List, and Graphical View",
            "Format, create, delete, shrink, or extend partitions, labels, drive letters, mount, and repair",
            "3-tier safety confirmations with dry-run plans via UDisks2 and polkit; running system disks stay protected",
            "Live block-device and mount-table monitoring with zero-flicker 200% HiDPI rendering",
        ],
        shortcuts: &[
            ("F5", "Refresh disks and volumes"),
            ("F1", "About Disk Management"),
            ("Alt+Enter / Enter", "Open properties for selection"),
            ("Arrow keys", "Navigate items in Graphical View"),
            ("Home / End", "Jump to first or last item in disk row"),
            ("Shift+F10 / Menu", "Open context menu"),
            ("Ctrl+C", "Copy selected disk or volume summary"),
        ],
        footer: "Changes are logged in ~/.config/nfua/diskmgmt/changes.log.",
    };
    dialogs::show_about_dialog(conn, screen_num, parent, text, scale, light, &info, on_host_expose);
}

// ---------------------------------------------------------------------------
// Tier A Refusal / Info / Agent-Gate Modal
// ---------------------------------------------------------------------------

pub fn show_message_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    title: &str,
    message: &str,
    details: Option<&str>,
    is_warn: bool,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) {
    let w = px(480, scale) as u32;
    let pad = px(14, scale);
    let lpx = 12.0f32;
    let msg_lines = wrap_lines(
        text,
        message,
        w as i32 - pad * 2 - px(44, scale),
        lpx,
        scale,
        FontRole::UiRegular,
    );
    let det_lines: Vec<String> = details
        .map(|d| wrap_lines(text, d, w as i32 - pad * 2 - px(12, scale), 11.0, scale, FontRole::UiRegular))
        .unwrap_or_default();
    let lh = px(17, scale);
    let det_h = if det_lines.is_empty() {
        0
    } else {
        (det_lines.len().min(10) as i32 * px(15, scale) + px(16, scale)).max(px(60, scale))
    };
    let h = (pad * 3 + (msg_lines.len().max(2) as i32 * lh) + det_h + px(48, scale))
        .clamp(px(140, scale), px(520, scale)) as u32;

    let Some((zwin, mut surf)) = create_modal_window(conn, screen_num, parent, title, w, h) else {
        return;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let one = px(1, scale).max(1);

    let ok_w = px(84, scale);
    let ok_h = px(26, scale);
    let ok_r = Rect::new(w as i32 - pad - ok_w, h as i32 - pad - ok_h, ok_w, ok_h);

    let mut hover_ok = false;
    let render = |surf: &mut ShmSurface, text: &mut TextEngine, hover_ok: bool| {
        surf.clear(pal.dialog_strip);
        let ic_sz = px(32, scale);
        if is_warn {
            draw_warning_triangle(surf, pad, pad, ic_sz);
        } else {
            draw_drive_icon(surf, pad, pad, ic_sz, DriveIconKind::Disk, false);
        }
        let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);
        let tx = pad + ic_sz + px(12, scale);
        let mut ty = pad;
        for ln in &msg_lines {
            surf.draw_text(
                text,
                tx,
                ty + lm.ascent_phys,
                w as i32 - pad,
                ln,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            ty += lh;
        }
        if !det_lines.is_empty() {
            let box_y = (ty + px(8, scale)).max(pad + ic_sz + px(10, scale));
            let box_r = Rect::new(pad, box_y, w as i32 - pad * 2, (ok_r.y - box_y - px(10, scale)).max(px(40, scale)));
            surf.fill_rect(box_r.x, box_r.y, box_r.w, box_r.h, pal.field_bg);
            surf.stroke_rect(box_r.x, box_r.y, box_r.w, box_r.h, one, pal.border);
            let dlm = text.layout_line("A", 11.0, scale, FontRole::UiRegular);
            let mut dy = box_r.y + px(6, scale);
            for ln in det_lines.iter().take(10) {
                if dy + px(14, scale) > box_r.bottom() {
                    break;
                }
                surf.draw_text(
                    text,
                    box_r.x + px(6, scale),
                    dy + dlm.ascent_phys,
                    box_r.right() - px(6, scale),
                    ln,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                dy += px(15, scale);
            }
        }
        draw_button(surf, text, ok_r, "OK", true, hover_ok, true, false, scale, pal);
        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
    };

    render(&mut surf, text, hover_ok);
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => render(&mut surf, text, hover_ok),
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    let h2 = ok_r.contains(m.event_x as i32, m.event_y as i32);
                    if h2 != hover_ok {
                        hover_ok = h2;
                        render(&mut surf, text, hover_ok);
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    if ok_r.contains(b.event_x as i32, b.event_y as i32) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return;
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if matches!(ks, XK_ESCAPE | XK_RETURN | XK_KP_ENTER | XK_SPACE) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return;
                    }
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tier B Red Danger Confirmation Dialog (`ConfirmB`)
// ---------------------------------------------------------------------------

/// Shows the exact 1:1 Tier B red danger confirmation dialog (red header band,
/// bulleted warnings, Before/After minimaps, numbered UDisks2 dry-run calls,
/// exact typed `confirm_word` field, countdown timer, Cancel default).
/// Returns `true` ONLY when the user typed the exact `confirm_word`, waited for
/// the countdown, and clicked the red danger action button.
pub fn show_confirm_tier_b(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    plan: &Plan,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) -> bool {
    let w = px(620, scale) as u32;
    let pad = px(14, scale);
    let lpx = 12.0f32;
    let inner_w = w as i32 - pad * 2;
    let one = px(1, scale).max(1);

    let q_lines = if plan.question.is_empty() {
        Vec::new()
    } else {
        wrap_lines(text, &plan.question, inner_w, lpx, scale, FontRole::UiRegular)
    };
    let mut warn_wrapped: Vec<Vec<String>> = Vec::new();
    for witem in &plan.warnings {
        warn_wrapped.push(wrap_lines(
            text,
            witem,
            inner_w - px(16, scale),
            lpx,
            scale,
            FontRole::UiRegular,
        ));
    }
    let dry_lines: Vec<String> = plan
        .dry_run_lines()
        .into_iter()
        .enumerate()
        .map(|(i, s)| format!("{}. {s}", i + 1))
        .collect();

    let band_h = px(58, scale);
    let lh = px(16, scale);
    let q_h = if q_lines.is_empty() { 0 } else { q_lines.len() as i32 * lh + px(8, scale) };
    let w_total_lines: i32 = warn_wrapped.iter().map(|v| v.len() as i32).sum();
    let w_h = if warn_wrapped.is_empty() {
        0
    } else {
        px(20, scale) + w_total_lines * lh + px(8, scale)
    };
    let maps_h = px(48, scale) * 2 + px(14, scale);
    let dry_h = px(20, scale) + (dry_lines.len().clamp(2, 5) as i32 * px(16, scale)) + px(14, scale);
    let type_h = px(20, scale) + px(28, scale) + px(10, scale);
    let btn_h_area = px(38, scale);
    let total_h = (band_h + pad * 2 + q_h + w_h + maps_h + dry_h + type_h + btn_h_area)
        .clamp(px(360, scale), px(680, scale)) as u32;

    let Some((zwin, mut surf)) = create_modal_window(conn, screen_num, parent, &plan.title, w, total_h) else {
        return false;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let delay = confirm_delay_secs();
    let t0 = Instant::now();

    let mut typed = String::new();
    let mut hover_btn: Option<u8> = None; // 1 = ok, 2 = cancel

    let btn_h = px(26, scale);
    let btn_y = total_h as i32 - pad - btn_h;
    let cancel_w = px(84, scale);
    let ok_w = px(112, scale);
    let cancel_r = Rect::new(w as i32 - pad - cancel_w, btn_y, cancel_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(8, scale) - ok_w, btn_y, ok_w, btn_h);

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  typed: &str,
                  secs_left: u32,
                  can_confirm: bool,
                  hover_btn: Option<u8>| {
        surf.clear(pal.danger_body);

        // Red danger header band
        surf.fill_rect(0, 0, w as i32, band_h, pal.danger_band);
        let ic_sz = px(32, scale);
        draw_warning_triangle(surf, pad, (band_h - ic_sz) / 2, ic_sz);
        let lm_b = text.layout_line("A", lpx, scale, FontRole::UiBold);
        let lm_r = text.layout_line("A", lpx, scale, FontRole::UiRegular);
        let h_tx = pad + ic_sz + px(12, scale);
        let head_line = format!("{}: {}", plan.title, plan.item_name);
        surf.draw_text(
            text,
            h_tx,
            px(11, scale) + lm_b.ascent_phys,
            w as i32 - pad,
            &head_line,
            lpx,
            scale,
            FontRole::UiBold,
            pal.danger_text,
        );
        let sub_line = if plan.is_volume {
            format!("on {} ({}). This cannot be undone.", plan.disk_name, plan.disk_model)
        } else {
            format!("{}. This cannot be undone.", plan.disk_model)
        };
        surf.draw_text(
            text,
            h_tx,
            px(30, scale) + lm_r.ascent_phys,
            w as i32 - pad,
            &sub_line,
            lpx,
            scale,
            FontRole::UiRegular,
            pal.danger_sub,
        );

        let mut y = band_h + pad;

        // Question
        for ln in &q_lines {
            surf.draw_text(
                text,
                pad,
                y + lm_r.ascent_phys,
                w as i32 - pad,
                ln,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            y += lh;
        }
        if !q_lines.is_empty() {
            y += px(6, scale);
        }

        // Warnings ("What is on it:")
        if !warn_wrapped.is_empty() {
            surf.draw_text(
                text,
                pad,
                y + lm_b.ascent_phys,
                w as i32 - pad,
                "What is on it:",
                lpx,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            y += lh + px(4, scale);
            for bullet in &warn_wrapped {
                for (bi, ln) in bullet.iter().enumerate() {
                    if bi == 0 {
                        surf.draw_text(
                            text,
                            pad + px(4, scale),
                            y + lm_r.ascent_phys,
                            pad + px(16, scale),
                            "\u{2022}",
                            lpx,
                            scale,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    }
                    surf.draw_text(
                        text,
                        pad + px(16, scale),
                        y + lm_r.ascent_phys,
                        w as i32 - pad,
                        ln,
                        lpx,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    y += lh;
                }
            }
            y += px(6, scale);
        }

        // Before / After MiniMaps
        let lbl_w = px(52, scale);
        let map_h = px(48, scale);
        let map_w = inner_w - lbl_w;
        surf.draw_text(
            text,
            pad,
            y + (map_h - lm_r.line_height_phys) / 2 + lm_r.ascent_phys,
            pad + lbl_w,
            "Before:",
            lpx,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        draw_minimap(
            surf,
            text,
            &plan.before,
            Rect::new(pad + lbl_w, y, map_w, map_h),
            scale,
            pal,
        );
        y += map_h + px(6, scale);
        surf.draw_text(
            text,
            pad,
            y + (map_h - lm_r.line_height_phys) / 2 + lm_r.ascent_phys,
            pad + lbl_w,
            "After:",
            lpx,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        draw_minimap(
            surf,
            text,
            &plan.after,
            Rect::new(pad + lbl_w, y, map_w, map_h),
            scale,
            pal,
        );
        y += map_h + px(10, scale);

        // Dry run box
        surf.draw_text(
            text,
            pad,
            y + lm_r.ascent_phys,
            w as i32 - pad,
            "Dry run: the exact udisks calls (the administrator password is asked for each):",
            lpx,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        y += lh + px(4, scale);
        let dry_box_h = (dry_lines.len().clamp(2, 5) as i32 * px(16, scale)) + px(8, scale);
        let dry_r = Rect::new(pad, y, inner_w, dry_box_h);
        surf.fill_rect(dry_r.x, dry_r.y, dry_r.w, dry_r.h, pal.field_bg);
        surf.stroke_rect(dry_r.x, dry_r.y, dry_r.w, dry_r.h, one, pal.border);
        let mut dy = dry_r.y + px(4, scale);
        for ln in dry_lines.iter().take(5) {
            let shown = elide_dots(text, ln, dry_r.w - px(10, scale), 11.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                dry_r.x + px(5, scale),
                dy + lm_r.ascent_phys,
                dry_r.right() - px(5, scale),
                &shown,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.field_text,
            );
            dy += px(16, scale);
        }
        y = dry_r.bottom() + px(10, scale);

        // Typed confirmation prompt + input box
        let prompt_pre = "To continue, type ";
        let pre_w = text.layout_line(prompt_pre, lpx, scale, FontRole::UiRegular).width_phys;
        let word_w = text.layout_line(&plan.confirm_word, lpx, scale, FontRole::UiBold).width_phys;
        surf.draw_text(text, pad, y + lm_r.ascent_phys, w as i32 - pad, prompt_pre, lpx, scale, FontRole::UiRegular, pal.text);
        surf.draw_text(text, pad + pre_w, y + lm_b.ascent_phys, w as i32 - pad, &plan.confirm_word, lpx, scale, FontRole::UiBold, pal.text);
        surf.draw_text(text, pad + pre_w + word_w, y + lm_r.ascent_phys, w as i32 - pad, " below:", lpx, scale, FontRole::UiRegular, pal.text);
        y += lh + px(4, scale);

        let inp_h = px(26, scale);
        let inp_r = Rect::new(pad, y, inner_w, inp_h);
        surf.fill_rect(inp_r.x, inp_r.y, inp_r.w, inp_r.h, pal.field_bg);
        surf.stroke_rect(inp_r.x, inp_r.y, inp_r.w, inp_r.h, one, pal.field_border);
        let inp_ty = inp_r.y + (inp_r.h - lm_r.line_height_phys) / 2 + lm_r.ascent_phys;
        if typed.is_empty() {
            surf.draw_text(
                text,
                inp_r.x + px(6, scale),
                inp_ty,
                inp_r.right() - px(6, scale),
                &plan.confirm_word,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.disabled_text,
            );
        } else {
            let tw = surf.draw_text(
                text,
                inp_r.x + px(6, scale),
                inp_ty,
                inp_r.right() - px(8, scale),
                typed,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.field_text,
            );
            // Caret
            surf.fill_rect(
                (inp_r.x + px(6, scale) + tw + one).min(inp_r.right() - px(4, scale)),
                inp_r.y + px(4, scale),
                one,
                inp_r.h - px(8, scale),
                pal.field_text,
            );
        }

        // Buttons (Cancel is default; red OK enabled only when exact match + countdown done)
        let ok_lbl = if secs_left > 0 {
            format!("{} ({secs_left})", action_verb(&plan.action))
        } else {
            action_verb(&plan.action).to_string()
        };
        draw_button(
            surf,
            text,
            ok_r,
            &ok_lbl,
            can_confirm,
            hover_btn == Some(1),
            false,
            true,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            cancel_r,
            "Cancel",
            true,
            hover_btn == Some(2),
            true,
            false,
            scale,
            pal,
        );

        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
    };

    let compute_state = |typed: &str| -> (u32, bool) {
        let elapsed = t0.elapsed().as_secs_f64();
        let rem = (delay - elapsed).max(0.0);
        let secs = if rem > 0.0 { rem.ceil() as u32 } else { 0 };
        let ok = rem <= 0.0 && typed == plan.confirm_word;
        (secs, ok)
    };

    let (mut last_secs, mut last_can) = compute_state(&typed);
    render(&mut surf, text, &typed, last_secs, last_can, hover_btn);
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        let _ = wait_x11_event_timeout(conn, 100);
        let (secs, can) = compute_state(&typed);
        if secs != last_secs || can != last_can {
            last_secs = secs;
            last_can = can;
            render(&mut surf, text, &typed, last_secs, last_can, hover_btn);
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => {
                    render(&mut surf, text, &typed, last_secs, last_can, hover_btn);
                }
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    let h = if ok_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(1)
                    } else if cancel_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(2)
                    } else {
                        None
                    };
                    if h != hover_btn {
                        hover_btn = h;
                        render(&mut surf, text, &typed, last_secs, last_can, hover_btn);
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let (s, c) = compute_state(&typed);
                    if ok_r.contains(b.event_x as i32, b.event_y as i32) && c {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return true;
                    }
                    if cancel_r.contains(b.event_x as i32, b.event_y as i32) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                    last_secs = s;
                    last_can = c;
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                    // Enter inside typed input field MUST NOT submit (matches dialogs.py!)
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        continue;
                    }
                    if ks == XK_BACKSPACE {
                        typed.pop();
                    } else if let Some(ch) = keysym_to_ascii_char(ks) {
                        if typed.len() < 128 {
                            typed.push(ch);
                        }
                    }
                    let (s, c) = compute_state(&typed);
                    last_secs = s;
                    last_can = c;
                    render(&mut surf, text, &typed, last_secs, last_can, hover_btn);
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tier C Normal Confirmation Dialog (`question_c`)
// ---------------------------------------------------------------------------

pub fn show_confirm_tier_c(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    plan: &Plan,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) -> bool {
    let w = px(500, scale) as u32;
    let pad = px(14, scale);
    let lpx = 12.0f32;
    let ic_sz = px(32, scale);
    let tx = pad + ic_sz + px(12, scale);
    let msg_w = w as i32 - tx - pad;
    let q_lines = wrap_lines(text, &plan.question, msg_w, lpx, scale, FontRole::UiRegular);
    let warn_text = plan.warnings.join("\n");
    let w_lines = if warn_text.is_empty() {
        Vec::new()
    } else {
        wrap_lines(text, &warn_text, msg_w, lpx, scale, FontRole::UiRegular)
    };
    let dry_lines: Vec<String> = plan
        .dry_run_lines()
        .into_iter()
        .enumerate()
        .map(|(i, s)| format!("{}. {s}", i + 1))
        .collect();
    let lh = px(16, scale);
    let body_h = ((q_lines.len() + w_lines.len()).max(2) as i32 * lh) + px(16, scale);
    let dry_h = (dry_lines.len().clamp(1, 4) as i32 * px(15, scale)) + px(28, scale);
    let h = (pad * 3 + body_h + dry_h + px(38, scale)).clamp(px(190, scale), px(440, scale)) as u32;

    let Some((zwin, mut surf)) = create_modal_window(conn, screen_num, parent, &plan.title, w, h) else {
        return false;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let one = px(1, scale).max(1);

    let btn_w = px(82, scale);
    let btn_h = px(26, scale);
    let btn_y = h as i32 - pad - btn_h;
    let no_r = Rect::new(w as i32 - pad - btn_w, btn_y, btn_w, btn_h);
    let yes_r = Rect::new(no_r.x - px(8, scale) - btn_w, btn_y, btn_w, btn_h);
    let mut hover: Option<u8> = None;

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, hover: Option<u8>| {
        surf.clear(pal.dialog_strip);
        draw_warning_triangle(surf, pad, pad, ic_sz);
        let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);
        let mut y = pad;
        for ln in &q_lines {
            surf.draw_text(text, tx, y + lm.ascent_phys, w as i32 - pad, ln, lpx, scale, FontRole::UiRegular, pal.text);
            y += lh;
        }
        if !w_lines.is_empty() {
            y += px(4, scale);
            for ln in &w_lines {
                surf.draw_text(text, tx, y + lm.ascent_phys, w as i32 - pad, ln, lpx, scale, FontRole::UiRegular, pal.text_dim);
                y += lh;
            }
        }
        y = y.max(pad + ic_sz + px(8, scale)) + px(6, scale);
        surf.draw_text(text, pad, y + lm.ascent_phys, w as i32 - pad, "Dry run (udisks calls):", 11.0, scale, FontRole::UiRegular, pal.text_dim);
        y += px(15, scale);
        let box_h = (btn_y - y - px(10, scale)).max(px(28, scale));
        let dr = Rect::new(pad, y, w as i32 - pad * 2, box_h);
        surf.fill_rect(dr.x, dr.y, dr.w, dr.h, pal.field_bg);
        surf.stroke_rect(dr.x, dr.y, dr.w, dr.h, one, pal.border);
        let mut dy = dr.y + px(4, scale);
        for ln in dry_lines.iter().take(4) {
            let shown = elide_dots(text, ln, dr.w - px(8, scale), 11.0, scale, FontRole::UiRegular);
            surf.draw_text(text, dr.x + px(4, scale), dy + lm.ascent_phys, dr.right() - px(4, scale), &shown, 11.0, scale, FontRole::UiRegular, pal.field_text);
            dy += px(15, scale);
        }
        draw_button(surf, text, yes_r, "Yes", true, hover == Some(1), false, false, scale, pal);
        draw_button(surf, text, no_r, "No", true, hover == Some(2), true, false, scale, pal);
        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
    };

    render(&mut surf, text, hover);
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => render(&mut surf, text, hover),
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    let h2 = if yes_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(1)
                    } else if no_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(2)
                    } else {
                        None
                    };
                    if h2 != hover {
                        hover = h2;
                        render(&mut surf, text, hover);
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    if yes_r.contains(b.event_x as i32, b.event_y as i32) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return true;
                    }
                    if no_r.contains(b.event_x as i32, b.event_y as i32) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if ks == XK_ESCAPE || ks == XK_RETURN || ks == XK_KP_ENTER {
                        // No is default!
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                    if ks == b'y' as u32 || ks == b'Y' as u32 {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return true;
                    }
                    if ks == b'n' as u32 || ks == b'N' as u32 {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Format Volume Dialog
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct FormatParams {
    pub label: String,
    pub fs: String,
    pub quick: bool,
}

pub fn show_format_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    v: &Volume,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) -> Option<FormatParams> {
    let title = if !v.letter.is_empty() {
        format!("Format {}:", v.letter)
    } else {
        format!("Format {}", v.name())
    };
    let w = px(390, scale) as u32;
    let h = px(235, scale) as u32;
    let Some((zwin, mut surf)) = create_modal_window(conn, screen_num, parent, &title, w, h) else {
        return None;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let lkeys = LabelKeys::from_connection(conn);
    let pad = px(12, scale);
    let one = px(1, scale).max(1);
    let lpx = 12.0f32;

    let choices = fs_choices_for_size(v.size);
    let mut fs_idx = choices
        .iter()
        .position(|&f| f == v.fstype)
        .unwrap_or(0);
    let mut label = v.label.clone();
    let mut quick = true;
    let mut hover: Option<u8> = None;

    let col_x = pad + px(130, scale);
    let field_w = w as i32 - col_x - pad;
    let row_h = px(26, scale);
    let label_r = Rect::new(col_x, pad + px(24, scale), field_w, row_h);
    let fs_r = Rect::new(col_x, label_r.bottom() + px(8, scale), field_w, row_h);
    let alloc_r = Rect::new(col_x, fs_r.bottom() + px(8, scale), field_w, row_h);
    let quick_r = Rect::new(pad, alloc_r.bottom() + px(12, scale), px(220, scale), px(20, scale));
    let btn_w = px(82, scale);
    let btn_h = px(26, scale);
    let btn_y = h as i32 - pad - btn_h;
    let cancel_r = Rect::new(w as i32 - pad - btn_w, btn_y, btn_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(8, scale) - btn_w, btn_y, btn_w, btn_h);

    fn fs_disp(f: &str) -> &str {
        match f {
            "ntfs" => "NTFS",
            "exfat" => "exFAT",
            "vfat" => "FAT32",
            "ext4" => "ext4",
            other => other,
        }
    }

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  label: &str,
                  fs_idx: usize,
                  quick: bool,
                  hover: Option<u8>| {
        surf.clear(pal.dialog_strip);
        let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);
        let cap_str = format_gb(v.size);
        surf.draw_text(text, pad, pad + lm.ascent_phys, col_x, "Capacity:", lpx, scale, FontRole::UiRegular, pal.text);
        surf.draw_text(text, col_x, pad + lm.ascent_phys, w as i32 - pad, &cap_str, lpx, scale, FontRole::UiRegular, pal.text);

        // Volume label
        surf.draw_text(text, pad, label_r.y + (row_h - lm.line_height_phys) / 2 + lm.ascent_phys, col_x, "Volume label:", lpx, scale, FontRole::UiRegular, pal.text);
        surf.fill_rect(label_r.x, label_r.y, label_r.w, label_r.h, pal.field_bg);
        surf.stroke_rect(label_r.x, label_r.y, label_r.w, label_r.h, one, pal.field_border);
        let tw = surf.draw_text(text, label_r.x + px(5, scale), label_r.y + (row_h - lm.line_height_phys) / 2 + lm.ascent_phys, label_r.right() - px(6, scale), label, lpx, scale, FontRole::UiRegular, pal.field_text);
        surf.fill_rect((label_r.x + px(5, scale) + tw + one).min(label_r.right() - px(4, scale)), label_r.y + px(4, scale), one, row_h - px(8, scale), pal.field_text);

        // File system selector (click to cycle)
        surf.draw_text(text, pad, fs_r.y + (row_h - lm.line_height_phys) / 2 + lm.ascent_phys, col_x, "File system:", lpx, scale, FontRole::UiRegular, pal.text);
        surf.fill_rect(fs_r.x, fs_r.y, fs_r.w, fs_r.h, if hover == Some(3) { pal.button_hover } else { pal.button_bg });
        surf.stroke_rect(fs_r.x, fs_r.y, fs_r.w, fs_r.h, one, pal.border);
        let f_name = fs_disp(choices[fs_idx]);
        surf.draw_text(text, fs_r.x + px(6, scale), fs_r.y + (row_h - lm.line_height_phys) / 2 + lm.ascent_phys, fs_r.right() - px(20, scale), f_name, lpx, scale, FontRole::UiRegular, pal.text);
        surf.draw_text(text, fs_r.right() - px(14, scale), fs_r.y + (row_h - lm.line_height_phys) / 2 + lm.ascent_phys, fs_r.right(), "\u{25be}", lpx, scale, FontRole::UiRegular, pal.text_dim);

        // Allocation unit size (disabled)
        surf.draw_text(text, pad, alloc_r.y + (row_h - lm.line_height_phys) / 2 + lm.ascent_phys, col_x, "Allocation unit size:", lpx, scale, FontRole::UiRegular, pal.text);
        surf.fill_rect(alloc_r.x, alloc_r.y, alloc_r.w, alloc_r.h, pal.dialog_bg);
        surf.stroke_rect(alloc_r.x, alloc_r.y, alloc_r.w, alloc_r.h, one, pal.border);
        surf.draw_text(text, alloc_r.x + px(6, scale), alloc_r.y + (row_h - lm.line_height_phys) / 2 + lm.ascent_phys, alloc_r.right() - px(6, scale), "Default", lpx, scale, FontRole::UiRegular, pal.disabled_text);

        // Quick format checkbox
        let cb = px(14, scale);
        let cby = quick_r.y + (quick_r.h - cb) / 2;
        surf.fill_rect(quick_r.x, cby, cb, cb, if quick { pal.accent } else { pal.field_bg });
        surf.stroke_rect(quick_r.x, cby, cb, cb, one, if quick { pal.accent } else { pal.border });
        if quick {
            surf.draw_text(text, quick_r.x + px(2, scale), cby + lm.ascent_phys - px(2, scale), quick_r.x + cb, "\u{2713}", 11.0, scale, FontRole::UiBold, pal.on_accent);
        }
        surf.draw_text(text, quick_r.x + cb + px(6, scale), quick_r.y + (quick_r.h - lm.line_height_phys) / 2 + lm.ascent_phys, w as i32 - pad, "Perform a quick format", lpx, scale, FontRole::UiRegular, pal.text);

        // Compression disabled checkbox
        let comp_y = quick_r.bottom() + px(6, scale);
        surf.fill_rect(pad, comp_y + px(2, scale), cb, cb, pal.dialog_bg);
        surf.stroke_rect(pad, comp_y + px(2, scale), cb, cb, one, pal.border);
        surf.draw_text(text, pad + cb + px(6, scale), comp_y + lm.ascent_phys, w as i32 - pad, "Enable file and folder compression", lpx, scale, FontRole::UiRegular, pal.disabled_text);

        draw_button(surf, text, ok_r, "OK", true, hover == Some(1), true, false, scale, pal);
        draw_button(surf, text, cancel_r, "Cancel", true, hover == Some(2), false, false, scale, pal);
        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
    };

    render(&mut surf, text, &label, fs_idx, quick, hover);
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => {
                    render(&mut surf, text, &label, fs_idx, quick, hover);
                }
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    let h2 = if ok_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(1)
                    } else if cancel_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(2)
                    } else if fs_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(3)
                    } else {
                        None
                    };
                    if h2 != hover {
                        hover = h2;
                        render(&mut surf, text, &label, fs_idx, quick, hover);
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    if ok_r.contains(x, y) {
                        let res = FormatParams {
                            label,
                            fs: choices[fs_idx].to_string(),
                            quick,
                        };
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return Some(res);
                    }
                    if cancel_r.contains(x, y) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                    if fs_r.contains(x, y) {
                        fs_idx = (fs_idx + 1) % choices.len();
                        render(&mut surf, text, &label, fs_idx, quick, hover);
                    } else if quick_r.contains(x, y) {
                        quick = !quick;
                        render(&mut surf, text, &label, fs_idx, quick, hover);
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        let res = FormatParams {
                            label,
                            fs: choices[fs_idx].to_string(),
                            quick,
                        };
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return Some(res);
                    }
                    if ks == XK_BACKSPACE {
                        label.pop();
                    } else if let Some(ch) = lkeys.text_char(k.detail, u16::from(k.state), ks) {
                        push_label_char(&mut label, ch, 32);
                    }
                    render(&mut surf, text, &label, fs_idx, quick, hover);
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Change Drive Letter and Paths Dialog
// ---------------------------------------------------------------------------

/// Returns `Some(letter_or_none)` if user picked a new drive letter or "none" to remove.
pub fn show_paths_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    v: &Volume,
    info: Option<&LettersInfo>,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) -> Option<String> {
    let title = format!("Change Drive Letter and Paths for {}", v.name());
    let w = px(470, scale) as u32;
    let h = px(270, scale) as u32;
    let Some((zwin, mut surf)) = create_modal_window(conn, screen_num, parent, &title, w, h) else {
        return None;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let pad = px(12, scale);
    let one = px(1, scale).max(1);
    let lpx = 12.0f32;

    let fstab_list = fstab_paths_for(v);
    let mut entries: Vec<(String, String)> = Vec::new(); // (kind, display)
    if !v.letter.is_empty() {
        entries.push(("letter".into(), format!("{}:", v.letter)));
    }
    for p in &fstab_list {
        entries.push(("path".into(), p.clone()));
    }
    for m in &v.mounts {
        if !fstab_list.contains(m) {
            entries.push(("mount".into(), format!("{m}  (mounted now, by udisks)")));
        }
    }
    let free_letters: Vec<String> = info
        .map(|i| i.free.clone())
        .unwrap_or_else(|| {
            ('D'..='Z')
                .map(|c| c.to_string())
                .filter(|s| s != &v.letter)
                .collect()
        });
    let mut pick_idx = 0usize;
    let mut hover: Option<u8> = None;

    let list_r = Rect::new(pad, pad + px(24, scale), w as i32 - pad * 2, px(92, scale));
    let btn_y1 = list_r.bottom() + px(10, scale);
    let b_h = px(26, scale);
    let pick_r = Rect::new(pad, btn_y1, px(90, scale), b_h);
    let assign_r = Rect::new(pick_r.right() + px(8, scale), btn_y1, px(120, scale), b_h);
    let remove_r = Rect::new(assign_r.right() + px(8, scale), btn_y1, px(90, scale), b_h);
    let close_r = Rect::new(w as i32 - pad - px(84, scale), h as i32 - pad - b_h, px(84, scale), b_h);

    let can_letter = info.is_some() && !v.is_efi() && !v.protected();
    let note = if info.is_some() {
        if !v.uuid.is_empty() {
            format!("The letter follows the volume's UUID ({}), not its label or partition.", v.uuid)
        } else {
            format!("The letter follows the volume's label ({}), not the partition.", v.label)
        }
    } else {
        "Drive letters belong to the Explorer (explorer --letters): shown read-only when Explorer does not answer.".into()
    };

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, pick_idx: usize, hover: Option<u8>| {
        surf.clear(pal.dialog_strip);
        let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad,
            pad + lm.ascent_phys,
            w as i32 - pad,
            "Allow access to this volume by using the following drive letter and paths:",
            lpx,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        surf.fill_rect(list_r.x, list_r.y, list_r.w, list_r.h, pal.field_bg);
        surf.stroke_rect(list_r.x, list_r.y, list_r.w, list_r.h, one, pal.border);
        let rh = px(20, scale);
        for (i, (_, disp)) in entries.iter().enumerate() {
            let ry = list_r.y + one + i as i32 * rh;
            if ry + rh > list_r.bottom() {
                break;
            }
            if i == 0 {
                surf.fill_rect(list_r.x + one, ry, list_r.w - 2 * one, rh, pal.list_sel);
            }
            surf.draw_text(
                text,
                list_r.x + px(6, scale),
                ry + (rh - lm.line_height_phys) / 2 + lm.ascent_phys,
                list_r.right() - px(6, scale),
                disp,
                lpx,
                scale,
                FontRole::UiRegular,
                if i == 0 { pal.list_sel_text } else { pal.field_text },
            );
        }

        let cur_pick = free_letters
            .get(pick_idx)
            .map(|s| format!("{s}: \u{25be}"))
            .unwrap_or_else(|| "None".into());
        draw_button(surf, text, pick_r, &cur_pick, can_letter && !free_letters.is_empty(), hover == Some(1), false, false, scale, pal);
        draw_button(surf, text, assign_r, if v.letter.is_empty() { "Assign Letter" } else { "Change Letter" }, can_letter && !free_letters.is_empty(), hover == Some(2), false, false, scale, pal);
        draw_button(surf, text, remove_r, "Remove", can_letter && !v.letter.is_empty(), hover == Some(3), false, false, scale, pal);

        let note_lines = wrap_lines(text, &note, w as i32 - pad * 2, 11.0, scale, FontRole::UiRegular);
        let mut ny = btn_y1 + b_h + px(12, scale);
        for ln in &note_lines {
            surf.draw_text(text, pad, ny + lm.ascent_phys, w as i32 - pad, ln, 11.0, scale, FontRole::UiRegular, pal.text_dim);
            ny += px(15, scale);
        }

        draw_button(surf, text, close_r, "Close", true, hover == Some(4), true, false, scale, pal);
        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
    };

    render(&mut surf, text, pick_idx, hover);
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => render(&mut surf, text, pick_idx, hover),
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    let x = m.event_x as i32;
                    let y = m.event_y as i32;
                    let h2 = if pick_r.contains(x, y) {
                        Some(1)
                    } else if assign_r.contains(x, y) {
                        Some(2)
                    } else if remove_r.contains(x, y) {
                        Some(3)
                    } else if close_r.contains(x, y) {
                        Some(4)
                    } else {
                        None
                    };
                    if h2 != hover {
                        hover = h2;
                        render(&mut surf, text, pick_idx, hover);
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    if pick_r.contains(x, y) && can_letter && !free_letters.is_empty() {
                        pick_idx = (pick_idx + 1) % free_letters.len();
                        render(&mut surf, text, pick_idx, hover);
                    } else if assign_r.contains(x, y) && can_letter && !free_letters.is_empty() {
                        let chosen = free_letters[pick_idx].clone();
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return Some(chosen);
                    } else if remove_r.contains(x, y) && can_letter && !v.letter.is_empty() {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return Some("none".into());
                    } else if close_r.contains(x, y) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if ks == XK_ESCAPE || ks == XK_RETURN || ks == XK_KP_ENTER {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Volume Properties Modal (General + 3D Pie, Tools, Hardware, Details)
// ---------------------------------------------------------------------------

/// Returns `Some(new_label)` if the user edited the label and clicked OK / Apply.
pub fn show_volume_properties(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    lay: &Layout,
    v: &Volume,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) -> Option<String> {
    let title = format!("{} Properties", v.name());
    let w = px(440, scale) as u32;
    let h = px(600, scale) as u32;
    let Some((zwin, mut surf)) = create_modal_window(conn, screen_num, parent, &title, w, h) else {
        return None;
    };
    let fstab_entries = ntfs_fstab::read_fstab_mounts();
    let automount_line = ntfs_fstab::automount_status_line(v, &fstab_entries);
    let automount_enabled = ntfs_fstab::find_volume_fstab_entry(v, &fstab_entries).is_some();
    let root_owned_tip = ntfs_fstab::root_owned_warning_for_volume(v);
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let lkeys = LabelKeys::from_connection(conn);
    let pad = px(10, scale);
    let one = px(1, scale).max(1);
    let lpx = 12.0f32;

    let label_editable = available(lay, &ItemRef::Volume(v), "label").is_none();
    let mut tab: usize = 0; // 0=General, 1=Tools, 2=Hardware, 3=Details
    let mut label = v.label.clone();
    let mut hover_btn: Option<u8> = None;
    let tabs = ["General", "Tools", "Hardware", "Details"];

    let tab_y = pad;
    let tab_h = px(24, scale);
    let mut tab_rects = Vec::new();
    let mut tx = pad;
    for t in &tabs {
        let tw = text.layout_line(t, lpx, scale, FontRole::UiRegular).width_phys + px(18, scale);
        tab_rects.push(Rect::new(tx, tab_y, tw, tab_h));
        tx += tw - one;
    }

    let btn_w = px(78, scale);
    let btn_h = px(26, scale);
    let btn_y = h as i32 - pad - btn_h;
    let apply_r = Rect::new(w as i32 - pad - btn_w, btn_y, btn_w, btn_h);
    let cancel_r = Rect::new(apply_r.x - px(6, scale) - btn_w, btn_y, btn_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(6, scale) - btn_w, btn_y, btn_w, btn_h);
    let pane_r = Rect::new(pad, tab_y + tab_h - one, w as i32 - pad * 2, btn_y - (tab_y + tab_h) - px(8, scale));

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  tab: usize,
                  label: &str,
                  hover_btn: Option<u8>| {
        surf.clear(pal.dialog_strip);
        let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);

        // Pane frame
        surf.fill_rect(pane_r.x, pane_r.y, pane_r.w, pane_r.h, pal.dialog_bg);
        surf.stroke_rect(pane_r.x, pane_r.y, pane_r.w, pane_r.h, one, pal.border);

        // Tab strip
        for (i, (&t, &r)) in tabs.iter().zip(tab_rects.iter()).enumerate() {
            let sel = i == tab;
            let bg = if sel { pal.dialog_bg } else { pal.dialog_strip };
            surf.fill_rect(r.x, r.y, r.w, r.h, bg);
            surf.stroke_rect(r.x, r.y, r.w, r.h, one, pal.border);
            if sel {
                surf.fill_rect(r.x + one, r.bottom() - one, r.w - 2 * one, one * 2, pal.dialog_bg);
            }
            surf.draw_text(
                text,
                r.x + px(9, scale),
                r.y + (r.h - lm.line_height_phys) / 2 + lm.ascent_phys,
                r.right() - px(4, scale),
                t,
                lpx,
                scale,
                FontRole::UiRegular,
                if sel { pal.text } else { pal.text_dim },
            );
        }

        let ip = px(14, scale);
        let ix = pane_r.x + ip;
        let iw = pane_r.w - ip * 2;
        let mut y = pane_r.y + ip;

        match tab {
            0 => {
                // Header: icon + editable label
                let ic = px(32, scale);
                draw_drive_icon(surf, ix, y, ic, DriveIconKind::Volume, v.protected());
                let field_r = Rect::new(ix + ic + px(12, scale), y + px(3, scale), iw - ic - px(12, scale), px(26, scale));
                surf.fill_rect(field_r.x, field_r.y, field_r.w, field_r.h, if label_editable { pal.field_bg } else { pal.dialog_bg });
                surf.stroke_rect(field_r.x, field_r.y, field_r.w, field_r.h, one, pal.field_border);
                surf.draw_text(
                    text,
                    field_r.x + px(6, scale),
                    field_r.y + (field_r.h - lm.line_height_phys) / 2 + lm.ascent_phys,
                    field_r.right() - px(6, scale),
                    label,
                    lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.field_text,
                );
                y += ic + px(10, scale);
                surf.fill_rect(ix, y, iw, one, pal.line);
                y += px(10, scale);

                let kv_x = ix + px(110, scale);
                let pairs = [
                    ("Type:", if v.disk_removable { "Removable Disk" } else { "Local Disk" }),
                    ("File system:", &v.fs_name()),
                    ("Location:", if v.mount_point().is_empty() { "Not mounted" } else { v.mount_point() }),
                    ("Device:", &v.path),
                ];
                for (k, val) in pairs {
                    surf.draw_text(text, ix, y + lm.ascent_phys, kv_x, k, lpx, scale, FontRole::UiRegular, pal.text);
                    let el = elide_dots(text, val, ix + iw - kv_x, lpx, scale, FontRole::UiRegular);
                    surf.draw_text(text, kv_x, y + lm.ascent_phys, ix + iw, &el, lpx, scale, FontRole::UiRegular, pal.text);
                    y += px(20, scale);
                }
                y += px(4, scale);
                surf.fill_rect(ix, y, iw, one, pal.line);
                y += px(10, scale);

                // Used / Free / Capacity rows
                let sw = px(14, scale);
                let size_rows: &[(Option<Rgb>, &str, Option<u64>)] = &[
                    (Some(pal.pie_used), "Used space:", v.used()),
                    (Some(pal.pie_free), "Free space:", v.free()),
                    (None, "Capacity:", Some(v.capacity())),
                ];
                for (idx, &(swatch, k, bytes)) in size_rows.iter().enumerate() {
                    if idx == 2 {
                        surf.fill_rect(ix, y, iw, one, pal.line);
                        y += px(8, scale);
                    }
                    if let Some(col) = swatch {
                        surf.fill_rect(ix, y + px(1, scale), sw, sw, col);
                        surf.stroke_rect(ix, y + px(1, scale), sw, sw, one, pal.pie_line);
                    }
                    surf.draw_text(text, ix + sw + px(10, scale), y + lm.ascent_phys, ix + px(130, scale), k, lpx, scale, FontRole::UiRegular, pal.text);
                    let b_str = bytes
                        .map(format_byte_count)
                        .unwrap_or_else(|| "Unknown (not mounted)".into());
                    let h_str = bytes.map(format_human_size).unwrap_or_default();
                    let h_w = text.layout_line(&h_str, lpx, scale, FontRole::UiRegular).width_phys;
                    let b_w = text.layout_line(&b_str, lpx, scale, FontRole::UiRegular).width_phys;
                    let hr_x = ix + iw - h_w;
                    let br_x = (ix + iw - px(74, scale) - b_w).max(ix + px(120, scale));
                    surf.draw_text(text, br_x, y + lm.ascent_phys, hr_x - px(6, scale), &b_str, lpx, scale, FontRole::UiRegular, pal.text);
                    surf.draw_text(text, hr_x, y + lm.ascent_phys, ix + iw, &h_str, lpx, scale, FontRole::UiRegular, pal.text);
                    y += px(22, scale);
                }

                // 3D Pie Chart
                if let (Some(used), Some(free)) = (v.used(), v.free()) {
                    let pie_w = px(120, scale);
                    let pie_h = px(62, scale);
                    let pie_x = ix + (iw - pie_w) / 2 - px(24, scale);
                    draw_usage_pie(surf, pie_x, y + px(8, scale), pie_w, pie_h, px(12, scale), used, free, pal);
                    let dlbl = if !v.letter.is_empty() {
                        format!("Drive {}:", v.letter)
                    } else if !v.label.is_empty() {
                        v.label.clone()
                    } else {
                        v.name()
                    };
                    let dlw = text.layout_line(&dlbl, lpx, scale, FontRole::UiRegular).width_phys;
                    surf.draw_text(
                        text,
                        pie_x + (pie_w - dlw) / 2,
                        y + pie_h + px(16, scale) + lm.ascent_phys,
                        ix + iw,
                        &dlbl,
                        lpx,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    y += pie_h + px(40, scale);
                } else {
                    y += px(14, scale);
                }

                // Tier summary line
                let tl = tier_line_for_volume(v);
                for ln in wrap_lines(text, &tl, iw, 11.0, scale, FontRole::UiRegular) {
                    surf.draw_text(text, ix, y + lm.ascent_phys, ix + iw, &ln, 11.0, scale, FontRole::UiRegular, pal.text_dim);
                    y += px(15, scale);
                }

                // Auto-mount at boot status
                y += px(4, scale);
                let auto_text = format!("Auto-mount at boot: {automount_line}");
                let auto_col = if automount_enabled { pal.good } else { pal.text_dim };
                for ln in wrap_lines(text, &auto_text, iw, 11.0, scale, FontRole::UiRegular) {
                    if y + px(15, scale) > pane_r.bottom() - px(4, scale) {
                        break;
                    }
                    surf.draw_text(text, ix, y + lm.ascent_phys, ix + iw, &ln, 11.0, scale, FontRole::UiRegular, auto_col);
                    y += px(15, scale);
                }

                // Root-owned mount warning tip for game libraries
                if let Some(tip) = root_owned_tip {
                    y += px(4, scale);
                    let tip_lines = wrap_lines(text, tip, iw - px(14, scale), 10.5, scale, FontRole::UiRegular);
                    let box_h = (tip_lines.len() as i32) * px(14, scale) + px(10, scale);
                    if y + box_h <= pane_r.bottom() - px(4, scale) {
                        let br = Rect::new(ix, y, iw, box_h);
                        fill_rounded_rect(surf, br, px(5, scale), pal.warn_bg);
                        surf.stroke_rect(br.x, br.y, br.w, br.h, one, pal.warn_border);
                        let mut ty = br.y + px(5, scale);
                        for ln in &tip_lines {
                            surf.draw_text(text, br.x + px(7, scale), ty + lm.ascent_phys, br.right() - px(7, scale), ln, 10.5, scale, FontRole::UiRegular, pal.warn);
                            ty += px(14, scale);
                        }
                    }
                }
            }
            1 => {
                // Tools tab
                let groups = [
                    (
                        "Error checking",
                        "This option will check the drive for file system errors.",
                        "Not available in this version: checking a file system needs it unmounted and administrator rights.",
                    ),
                    (
                        "Optimize and defragment drive",
                        "Optimizing your computer's drives can help it run more efficiently.",
                        "Not needed here: the system trims SSDs on a schedule (fstrim.timer).",
                    ),
                ];
                for (gtitle, desc, note) in groups {
                    let gh = px(110, scale);
                    surf.stroke_rect(ix, y, iw, gh, one, pal.border);
                    surf.draw_text(text, ix + px(10, scale), y + px(10, scale) + lm.ascent_phys, ix + iw - px(10, scale), gtitle, lpx, scale, FontRole::UiBold, pal.text);
                    let mut gy = y + px(32, scale);
                    for ln in wrap_lines(text, desc, iw - px(20, scale), lpx, scale, FontRole::UiRegular) {
                        surf.draw_text(text, ix + px(10, scale), gy + lm.ascent_phys, ix + iw - px(10, scale), &ln, lpx, scale, FontRole::UiRegular, pal.text);
                        gy += px(16, scale);
                    }
                    gy += px(4, scale);
                    for ln in wrap_lines(text, note, iw - px(20, scale), 11.0, scale, FontRole::UiRegular) {
                        surf.draw_text(text, ix + px(10, scale), gy + lm.ascent_phys, ix + iw - px(10, scale), &ln, 11.0, scale, FontRole::UiRegular, pal.text_dim);
                        gy += px(15, scale);
                    }
                    y += gh + px(12, scale);
                }
            }
            2 => {
                // Hardware tab
                surf.draw_text(text, ix, y + lm.ascent_phys, ix + iw, "All disk drives:", lpx, scale, FontRole::UiRegular, pal.text);
                y += px(20, scale);
                let tr = Rect::new(ix, y, iw, px(210, scale));
                surf.fill_rect(tr.x, tr.y, tr.w, tr.h, pal.field_bg);
                surf.stroke_rect(tr.x, tr.y, tr.w, tr.h, one, pal.border);
                let rh = px(20, scale);
                let split_x = tr.x + (tr.w * 2) / 3;
                surf.fill_rect(tr.x + one, tr.y + one, tr.w - 2 * one, rh, pal.list_bg);
                surf.fill_rect(tr.x + one, tr.y + rh, tr.w - 2 * one, one, pal.line);
                surf.draw_text(text, tr.x + px(6, scale), tr.y + px(3, scale) + lm.ascent_phys, split_x, "Name", lpx, scale, FontRole::UiRegular, pal.text_dim);
                surf.draw_text(text, split_x + px(6, scale), tr.y + px(3, scale) + lm.ascent_phys, tr.right(), "Type", lpx, scale, FontRole::UiRegular, pal.text_dim);
                let mut ry = tr.y + rh + one;
                for d in lay.all_disks() {
                    if ry + rh > tr.bottom() {
                        break;
                    }
                    let is_this = d.id == v.disk_id;
                    if is_this {
                        surf.fill_rect(tr.x + one, ry, tr.w - 2 * one, rh, pal.list_sel);
                    }
                    let fg = if is_this { pal.list_sel_text } else { pal.field_text };
                    let nm = elide_dots(text, &d.display_model(), split_x - tr.x - px(10, scale), lpx, scale, FontRole::UiRegular);
                    surf.draw_text(text, tr.x + px(6, scale), ry + px(2, scale) + lm.ascent_phys, split_x - px(4, scale), &nm, lpx, scale, FontRole::UiRegular, fg);
                    surf.draw_text(text, split_x + px(6, scale), ry + px(2, scale) + lm.ascent_phys, tr.right() - px(4, scale), if d.is_rom { "DVD/CD-ROM drives" } else { "Disk drives" }, lpx, scale, FontRole::UiRegular, fg);
                    ry += rh;
                }
                y = tr.bottom() + px(14, scale);
                if let Some(d) = lay.disk(&v.disk_id) {
                    let info_text = format!(
                        "Manufacturer: {}\nLocation: {} ({})\nDevice status: {}",
                        if d.vendor.is_empty() { "(Standard disk drives)" } else { &d.vendor },
                        d.device_type(),
                        d.path,
                        device_status_line(d)
                    );
                    for ln in wrap_lines(text, &info_text, iw, lpx, scale, FontRole::UiRegular) {
                        surf.draw_text(text, ix, y + lm.ascent_phys, ix + iw, &ln, lpx, scale, FontRole::UiRegular, pal.text);
                        y += px(18, scale);
                    }
                }
            }
            _ => {
                // Details tab
                let mut rows = vec![
                    ("Device", v.path.clone()),
                    ("Disk", format!("Disk {} ({})", v.disk_number, v.disk_model)),
                    ("Partition", if v.number > 0 { v.number.to_string() } else { "whole disk".into() }),
                    ("Label", if v.label.is_empty() { "(none)".into() } else { v.label.clone() }),
                    ("File system", format!("{} {}", if v.fstype.is_empty() { "none" } else { &v.fstype }, v.fsver).trim().to_string()),
                    ("UUID", if v.uuid.is_empty() { "(none)".into() } else { v.uuid.clone() }),
                    ("Partition UUID", if v.partuuid.is_empty() { "(none)".into() } else { v.partuuid.clone() }),
                    ("Partition type", if !v.parttypename.is_empty() { v.parttypename.clone() } else if !v.parttype.is_empty() { v.parttype.clone() } else { "(none)".into() }),
                    ("Start sector", v.start.map(format_commas).unwrap_or_default()),
                    ("Size", format_byte_count(v.size)),
                    ("Mount points", if v.mounts.is_empty() { "(not mounted)".into() } else { v.mounts.join(", ") }),
                    ("Auto-mount at boot", automount_line.clone()),
                    ("Status", v.status()),
                    ("Tier", tier_line_for_volume(v)),
                    ("Mount", if v.mount_why.is_empty() { "Allowed".into() } else { v.mount_why.clone() }),
                    ("Unmount", if v.unmount_why.is_empty() { "Allowed".into() } else { v.unmount_why.clone() }),
                ];
                if let Some(tip) = root_owned_tip {
                    rows.push(("Mount root tip", tip.to_string()));
                }
                draw_kv_table(surf, text, Rect::new(ix, y, iw, pane_r.bottom() - y - ip), &rows, px(124, scale), scale, pal);
            }
        }

        let dirty = label_editable && label != v.label;
        draw_button(surf, text, ok_r, "OK", true, hover_btn == Some(1), true, false, scale, pal);
        draw_button(surf, text, cancel_r, "Cancel", true, hover_btn == Some(2), false, false, scale, pal);
        draw_button(surf, text, apply_r, "Apply", dirty, hover_btn == Some(3), false, false, scale, pal);

        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
    };

    render(&mut surf, text, tab, &label, hover_btn);
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => {
                    render(&mut surf, text, tab, &label, hover_btn);
                }
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    let x = m.event_x as i32;
                    let y = m.event_y as i32;
                    let h2 = if ok_r.contains(x, y) {
                        Some(1)
                    } else if cancel_r.contains(x, y) {
                        Some(2)
                    } else if apply_r.contains(x, y) {
                        Some(3)
                    } else {
                        None
                    };
                    if h2 != hover_btn {
                        hover_btn = h2;
                        render(&mut surf, text, tab, &label, hover_btn);
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    for (i, &r) in tab_rects.iter().enumerate() {
                        if r.contains(x, y) {
                            tab = i;
                            render(&mut surf, text, tab, &label, hover_btn);
                        }
                    }
                    if ok_r.contains(x, y) || (apply_r.contains(x, y) && label_editable && label != v.label) {
                        let out = if label_editable && label != v.label {
                            Some(label)
                        } else {
                            None
                        };
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return out;
                    }
                    if cancel_r.contains(x, y) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        let out = if label_editable && label != v.label {
                            Some(label)
                        } else {
                            None
                        };
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return out;
                    }
                    if ks == XK_TAB {
                        tab = (tab + 1) % tabs.len();
                    } else if tab == 0 && label_editable {
                        if ks == XK_BACKSPACE {
                            label.pop();
                        } else if let Some(ch) = lkeys.text_char(k.detail, u16::from(k.state), ks) {
                            push_label_char(&mut label, ch, 32);
                        }
                    }
                    render(&mut surf, text, tab, &label, hover_btn);
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Disk Properties Modal (General, Volumes, Health SMART, Details)
// ---------------------------------------------------------------------------

pub fn show_disk_properties(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    lay: &Layout,
    d: &Disk,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) {
    let title = format!("{} Properties", d.display_model());
    let w = px(430, scale) as u32;
    let h = px(490, scale) as u32;
    let Some((zwin, mut surf)) = create_modal_window(conn, screen_num, parent, &title, w, h) else {
        return;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let pad = px(10, scale);
    let one = px(1, scale).max(1);
    let lpx = 12.0f32;

    let tabs = ["General", "Volumes", "Health", "Details"];
    let mut tab: usize = 0;
    let mut hover_btn: Option<u8> = None;

    let tab_y = pad;
    let tab_h = px(24, scale);
    let mut tab_rects = Vec::new();
    let mut tx = pad;
    for t in &tabs {
        let tw = text.layout_line(t, lpx, scale, FontRole::UiRegular).width_phys + px(18, scale);
        tab_rects.push(Rect::new(tx, tab_y, tw, tab_h));
        tx += tw - one;
    }

    let btn_w = px(78, scale);
    let btn_h = px(26, scale);
    let btn_y = h as i32 - pad - btn_h;
    let apply_r = Rect::new(w as i32 - pad - btn_w, btn_y, btn_w, btn_h);
    let cancel_r = Rect::new(apply_r.x - px(6, scale) - btn_w, btn_y, btn_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(6, scale) - btn_w, btn_y, btn_w, btn_h);
    let pane_r = Rect::new(pad, tab_y + tab_h - one, w as i32 - pad * 2, btn_y - (tab_y + tab_h) - px(8, scale));

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, tab: usize, hover_btn: Option<u8>| {
        surf.clear(pal.dialog_strip);
        let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);

        surf.fill_rect(pane_r.x, pane_r.y, pane_r.w, pane_r.h, pal.dialog_bg);
        surf.stroke_rect(pane_r.x, pane_r.y, pane_r.w, pane_r.h, one, pal.border);

        for (i, (&t, &r)) in tabs.iter().zip(tab_rects.iter()).enumerate() {
            let sel = i == tab;
            surf.fill_rect(r.x, r.y, r.w, r.h, if sel { pal.dialog_bg } else { pal.dialog_strip });
            surf.stroke_rect(r.x, r.y, r.w, r.h, one, pal.border);
            if sel {
                surf.fill_rect(r.x + one, r.bottom() - one, r.w - 2 * one, one * 2, pal.dialog_bg);
            }
            surf.draw_text(
                text,
                r.x + px(9, scale),
                r.y + (r.h - lm.line_height_phys) / 2 + lm.ascent_phys,
                r.right() - px(4, scale),
                t,
                lpx,
                scale,
                FontRole::UiRegular,
                if sel { pal.text } else { pal.text_dim },
            );
        }

        let ip = px(14, scale);
        let ix = pane_r.x + ip;
        let iw = pane_r.w - ip * 2;
        let mut y = pane_r.y + ip;

        match tab {
            0 => {
                let ic = px(32, scale);
                let kind = if d.is_rom {
                    DriveIconKind::CdRom
                } else if d.removable {
                    DriveIconKind::Removable
                } else {
                    DriveIconKind::Disk
                };
                draw_drive_icon(surf, ix, y, ic, kind, d.protected());
                surf.draw_text(
                    text,
                    ix + ic + px(12, scale),
                    y + (ic - lm.line_height_phys) / 2 + lm.ascent_phys,
                    ix + iw,
                    &d.display_model(),
                    lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                y += ic + px(10, scale);
                surf.fill_rect(ix, y, iw, one, pal.line);
                y += px(10, scale);

                let kv_x = ix + px(110, scale);
                let loc = format!("{} ({})", d.device_type(), d.path);
                let mfr = if d.vendor.is_empty() { "(Standard disk drives)" } else { &d.vendor };
                let pairs = [
                    ("Device type:", if d.is_rom { "DVD/CD-ROM drives" } else { "Disk drives" }),
                    ("Manufacturer:", mfr),
                    ("Location:", &loc),
                ];
                for (k, val) in pairs {
                    surf.draw_text(text, ix, y + lm.ascent_phys, kv_x, k, lpx, scale, FontRole::UiRegular, pal.text);
                    surf.draw_text(text, kv_x, y + lm.ascent_phys, ix + iw, val, lpx, scale, FontRole::UiRegular, pal.text);
                    y += px(22, scale);
                }
                y += px(10, scale);
                let box_h = px(82, scale);
                surf.stroke_rect(ix, y, iw, box_h, one, pal.border);
                surf.draw_text(text, ix + px(10, scale), y + px(10, scale) + lm.ascent_phys, ix + iw - px(10, scale), "Device status", lpx, scale, FontRole::UiBold, pal.text);
                let st = device_status_line(d);
                let mut sy = y + px(30, scale);
                for ln in wrap_lines(text, &st, iw - px(20, scale), lpx, scale, FontRole::UiRegular) {
                    surf.draw_text(text, ix + px(10, scale), sy + lm.ascent_phys, ix + iw - px(10, scale), &ln, lpx, scale, FontRole::UiRegular, pal.text);
                    sy += px(16, scale);
                }
                y += box_h + px(14, scale);
                let tl = tier_line_for_disk(d);
                for ln in wrap_lines(text, &tl, iw, 11.0, scale, FontRole::UiRegular) {
                    surf.draw_text(text, ix, y + lm.ascent_phys, ix + iw, &ln, 11.0, scale, FontRole::UiRegular, pal.text_dim);
                    y += px(16, scale);
                }
            }
            1 => {
                surf.draw_text(text, ix, y + lm.ascent_phys, ix + iw, "The volumes contained on this disk are listed below.", lpx, scale, FontRole::UiRegular, pal.text);
                y += px(22, scale);
                let kv_x = ix + px(130, scale);
                let style_full = match d.style() {
                    "GPT" => "GUID Partition Table (GPT)",
                    "MBR" => "Master Boot Record (MBR)",
                    other => other,
                };
                let reserved: u64 = d.hidden_parts.iter().map(|(_, _, sz)| *sz).sum();
                let pairs = [
                    ("Disk:", d.name()),
                    ("Type:", d.dtype().into()),
                    ("Status:", d.status().into()),
                    ("Partition style:", style_full.into()),
                    ("Capacity:", format!("{} MB", format_commas(d.size / MIB))),
                    ("Unallocated space:", format!("{} MB", format_commas(d.unallocated() / MIB))),
                    ("Reserved space:", format!("{} MB", format_commas(reserved / MIB))),
                ];
                for (k, val) in pairs {
                    surf.draw_text(text, ix, y + lm.ascent_phys, kv_x, k, lpx, scale, FontRole::UiRegular, pal.text);
                    surf.draw_text(text, kv_x, y + lm.ascent_phys, ix + iw, &val, lpx, scale, FontRole::UiRegular, pal.text);
                    y += px(18, scale);
                }
                y += px(8, scale);
                let vrows: Vec<(&str, String)> = Vec::new();
                let _ = vrows;
                let rows: Vec<(String, String)> = d
                    .volume_ids
                    .iter()
                    .filter_map(|id| lay.volume(id))
                    .map(|v| (v.name(), format!("{} MB", format_commas(v.size / MIB))))
                    .collect();
                let owned: Vec<(&str, String)> = rows.iter().map(|(a, b)| (a.as_str(), b.clone())).collect();
                draw_kv_table_titled(surf, text, Rect::new(ix, y, iw, pane_r.bottom() - y - ip), "Volume", "Capacity", &owned, px(220, scale), scale, pal);
            }
            2 => {
                surf.draw_text(text, ix, y + lm.ascent_phys, ix + iw, "SMART, as udisks last read it (read-only, no administrator needed):", lpx, scale, FontRole::UiRegular, pal.text);
                y += px(22, scale);
                let rows = smart_detail_rows(d);
                let borrowed: Vec<(&str, String)> = rows.iter().map(|(a, b)| (a.as_str(), b.clone())).collect();
                draw_kv_table(surf, text, Rect::new(ix, y, iw, pane_r.bottom() - y - ip), &borrowed, px(165, scale), scale, pal);
            }
            _ => {
                let hidden_str = if d.hidden_parts.is_empty() {
                    "None".into()
                } else {
                    d.hidden_parts
                        .iter()
                        .map(|(p, t, _)| format!("{p} ({t})"))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let rows = vec![
                    ("Device", d.path.clone()),
                    ("Model", if d.model.is_empty() { "(unknown)".into() } else { d.model.clone() }),
                    ("Serial number", if d.serial.is_empty() { "(unknown)".into() } else { d.serial.clone() }),
                    ("WWN", if d.wwn.is_empty() { "(none)".into() } else { d.wwn.clone() }),
                    ("Firmware", if d.rev.is_empty() { "(unknown)".into() } else { d.rev.clone() }),
                    ("Bus", d.device_type()),
                    ("Size", format_byte_count(d.size)),
                    ("Sector size", format!("{} bytes", d.sector)),
                    ("Rotational", if d.rota { "Yes".into() } else { "No (SSD)".into() }),
                    ("Partition table", format!("{} {}", d.style(), d.ptuuid).trim().to_string()),
                    ("Hidden partitions", hidden_str),
                    ("Tier", tier_line_for_disk(d)),
                ];
                draw_kv_table(surf, text, Rect::new(ix, y, iw, pane_r.bottom() - y - ip), &rows, px(130, scale), scale, pal);
            }
        }

        draw_button(surf, text, ok_r, "OK", true, hover_btn == Some(1), true, false, scale, pal);
        draw_button(surf, text, cancel_r, "Cancel", true, hover_btn == Some(2), false, false, scale, pal);
        draw_button(surf, text, apply_r, "Apply", false, false, false, false, scale, pal);

        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
    };

    render(&mut surf, text, tab, hover_btn);
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => render(&mut surf, text, tab, hover_btn),
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    let x = m.event_x as i32;
                    let y = m.event_y as i32;
                    let h2 = if ok_r.contains(x, y) {
                        Some(1)
                    } else if cancel_r.contains(x, y) {
                        Some(2)
                    } else {
                        None
                    };
                    if h2 != hover_btn {
                        hover_btn = h2;
                        render(&mut surf, text, tab, hover_btn);
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    for (i, &r) in tab_rects.iter().enumerate() {
                        if r.contains(x, y) {
                            tab = i;
                            render(&mut surf, text, tab, hover_btn);
                        }
                    }
                    if ok_r.contains(x, y) || cancel_r.contains(x, y) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return;
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if matches!(ks, XK_ESCAPE | XK_RETURN | XK_KP_ENTER) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return;
                    }
                    if ks == XK_TAB || ks == XK_RIGHT {
                        tab = (tab + 1) % tabs.len();
                        render(&mut surf, text, tab, hover_btn);
                    } else if ks == XK_LEFT {
                        tab = (tab + tabs.len() - 1) % tabs.len();
                        render(&mut surf, text, tab, hover_btn);
                    }
                }
                _ => {}
            }
        }
    }
}

fn draw_kv_table(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    rows: &[(&str, String)],
    col0_w: i32,
    scale: f32,
    pal: &Palette,
) {
    draw_kv_table_titled(surf, text, r, "Property", "Value", rows, col0_w, scale, pal);
}

#[allow(clippy::too_many_arguments)]
fn draw_kv_table_titled(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    h0: &str,
    h1: &str,
    rows: &[(&str, String)],
    col0_w: i32,
    scale: f32,
    pal: &Palette,
) {
    if r.w <= 4 || r.h <= 4 {
        return;
    }
    let one = px(1, scale).max(1);
    let lpx = 12.0f32;
    let rh = px(19, scale);
    let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);
    surf.fill_rect(r.x, r.y, r.w, r.h, pal.field_bg);
    surf.stroke_rect(r.x, r.y, r.w, r.h, one, pal.border);

    let split_x = (r.x + col0_w).min(r.right() - px(40, scale));
    surf.fill_rect(r.x + one, r.y + one, r.w - 2 * one, rh, pal.list_bg);
    surf.fill_rect(r.x + one, r.y + rh, r.w - 2 * one, one, pal.line);
    surf.fill_rect(split_x, r.y + one, one, rh - one, pal.header_line);

    let hy = r.y + (rh - lm.line_height_phys) / 2 + lm.ascent_phys;
    surf.draw_text(text, r.x + px(6, scale), hy, split_x - px(4, scale), h0, lpx, scale, FontRole::UiRegular, pal.text_dim);
    surf.draw_text(text, split_x + px(6, scale), hy, r.right() - px(4, scale), h1, lpx, scale, FontRole::UiRegular, pal.text_dim);

    let mut ry = r.y + rh + one;
    for (k, val) in rows {
        if ry + rh > r.bottom() {
            break;
        }
        let ty = ry + (rh - lm.line_height_phys) / 2 + lm.ascent_phys;
        let k_el = elide_dots(text, k, split_x - r.x - px(10, scale), lpx, scale, FontRole::UiRegular);
        let v_el = elide_dots(text, val, r.right() - split_x - px(10, scale), lpx, scale, FontRole::UiRegular);
        surf.draw_text(text, r.x + px(6, scale), ty, split_x - px(4, scale), &k_el, lpx, scale, FontRole::UiRegular, pal.field_text);
        surf.draw_text(text, split_x + px(6, scale), ty, r.right() - px(4, scale), &v_el, lpx, scale, FontRole::UiRegular, pal.field_text);
        ry += rh;
    }
}

// ---------------------------------------------------------------------------
// Initialize Disk Dialog
// ---------------------------------------------------------------------------

pub fn show_initialize_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    d: &Disk,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) -> Option<String> {
    let w = px(390, scale) as u32;
    let h = px(215, scale) as u32;
    let Some((zwin, mut surf)) = create_modal_window(conn, screen_num, parent, "Initialize Disk", w, h) else {
        return None;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let pad = px(12, scale);
    let one = px(1, scale).max(1);
    let lpx = 12.0f32;
    let mut gpt = true;
    let mut hover: Option<u8> = None;

    let mbr_r = Rect::new(pad, pad + px(78, scale), w as i32 - pad * 2, px(22, scale));
    let gpt_r = Rect::new(pad, mbr_r.bottom() + px(6, scale), w as i32 - pad * 2, px(22, scale));
    let btn_w = px(82, scale);
    let btn_h = px(26, scale);
    let btn_y = h as i32 - pad - btn_h;
    let cancel_r = Rect::new(w as i32 - pad - btn_w, btn_y, btn_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(8, scale) - btn_w, btn_y, btn_w, btn_h);

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, gpt: bool, hover: Option<u8>| {
        surf.clear(pal.dialog_strip);
        let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);
        let intro = format!("Initialize {} ({}):", d.name(), d.display_model());
        surf.draw_text(text, pad, pad + lm.ascent_phys, w as i32 - pad, &intro, lpx, scale, FontRole::UiBold, pal.text);
        surf.draw_text(text, pad, pad + px(30, scale) + lm.ascent_phys, w as i32 - pad, "Use the following partition style for the selected disk:", lpx, scale, FontRole::UiRegular, pal.text);

        for (is_gpt, r, lbl) in [
            (false, mbr_r, "MBR (Master Boot Record)"),
            (true, gpt_r, "GPT (GUID Partition Table)"),
        ] {
            let sel = gpt == is_gpt;
            let rad = px(14, scale);
            let ry = r.y + (r.h - rad) / 2;
            surf.fill_rect(r.x, ry, rad, rad, pal.field_bg);
            surf.stroke_rect(r.x, ry, rad, rad, one, if sel { pal.accent } else { pal.border });
            if sel {
                let ins = px(3, scale);
                surf.fill_rect(r.x + ins, ry + ins, rad - 2 * ins, rad - 2 * ins, pal.accent);
            }
            surf.draw_text(text, r.x + rad + px(8, scale), r.y + (r.h - lm.line_height_phys) / 2 + lm.ascent_phys, r.right(), lbl, lpx, scale, FontRole::UiRegular, pal.text);
        }

        draw_button(surf, text, ok_r, "OK", true, hover == Some(1), true, false, scale, pal);
        draw_button(surf, text, cancel_r, "Cancel", true, hover == Some(2), false, false, scale, pal);
        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
    };

    render(&mut surf, text, gpt, hover);
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => render(&mut surf, text, gpt, hover),
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    let h2 = if ok_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(1)
                    } else if cancel_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(2)
                    } else {
                        None
                    };
                    if h2 != hover {
                        hover = h2;
                        render(&mut surf, text, gpt, hover);
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    if mbr_r.contains(x, y) {
                        gpt = false;
                        render(&mut surf, text, gpt, hover);
                    } else if gpt_r.contains(x, y) {
                        gpt = true;
                        render(&mut surf, text, gpt, hover);
                    } else if ok_r.contains(x, y) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return Some(if gpt { "gpt".into() } else { "dos".into() });
                    } else if cancel_r.contains(x, y) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if ks == XK_ESCAPE {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return Some(if gpt { "gpt".into() } else { "dos".into() });
                    }
                    if ks == XK_UP || ks == XK_DOWN {
                        gpt = !gpt;
                        render(&mut surf, text, gpt, hover);
                    }
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Visual Interactive Partition Resize (Shrink / Extend) Dialog
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeInitialMode {
    Unified,
    Shrink,
    Extend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizePreset {
    Minimum,
    Drop10,
    Drop25,
    Drop50,
    Max,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeOutcome {
    Shrink { amount_bytes: u64 },
    Extend { amount_bytes: u64 },
}

#[derive(Debug, Clone, Copy)]
pub struct ResizeBounds {
    pub current_bytes: u64,
    pub used_bytes: u64,
    pub used_known: bool,
    pub min_bytes: u64,
    pub max_bytes: u64,
    pub total_span_bytes: u64,
    pub can_shrink: bool,
    pub can_extend: bool,
}

pub fn compute_resize_bounds(lay: &Layout, v: &Volume) -> ResizeBounds {
    let item = ItemRef::Volume(v);
    let can_shrink_act = available(lay, &item, "shrink").is_none();
    let can_extend_act = available(lay, &item, "extend").is_none();

    let trailing_gap_bytes = next_gap_after(lay, v).map(|g| g.size).unwrap_or(0);
    let raw_max_shrink = v.free().unwrap_or(v.size / 2).saturating_sub(64 * MIB);
    let max_shrink_mib = (raw_max_shrink / MIB) * MIB;
    let shrink_cap = v.size.saturating_sub(64 * MIB).min(max_shrink_mib);
    let shrink_cap_aligned = (shrink_cap / MIB) * MIB;
    let can_shrink = can_shrink_act && shrink_cap_aligned >= MIB;
    let min_bytes = if can_shrink {
        v.size.saturating_sub(shrink_cap_aligned)
    } else {
        v.size
    };

    let extend_cap_aligned = if can_extend_act {
        (trailing_gap_bytes / MIB) * MIB
    } else {
        0
    };
    let can_extend = can_extend_act && extend_cap_aligned >= MIB;
    let max_bytes = v.size.saturating_add(extend_cap_aligned);
    let total_span_bytes = v.size.saturating_add(trailing_gap_bytes).max(MIB);

    let (used_bytes, used_known) = match v.used() {
        Some(u) => (u.min(v.size), true),
        None => (v.size / 2, false),
    };

    ResizeBounds {
        current_bytes: v.size,
        used_bytes,
        used_known,
        min_bytes,
        max_bytes,
        total_span_bytes,
        can_shrink,
        can_extend,
    }
}

pub fn snap_resize_target(bounds: &ResizeBounds, raw: u64) -> u64 {
    let clamped = raw.clamp(bounds.min_bytes, bounds.max_bytes);
    if clamped < bounds.current_bytes {
        let delta = bounds.current_bytes - clamped;
        let aligned = (delta / MIB) * MIB;
        if aligned == 0 {
            bounds.current_bytes
        } else {
            bounds.current_bytes.saturating_sub(aligned).max(bounds.min_bytes)
        }
    } else if clamped > bounds.current_bytes {
        let delta = clamped - bounds.current_bytes;
        let aligned = (delta / MIB) * MIB;
        if aligned == 0 {
            bounds.current_bytes
        } else {
            bounds.current_bytes.saturating_add(aligned).min(bounds.max_bytes)
        }
    } else {
        bounds.current_bytes
    }
}

pub fn apply_resize_preset(bounds: &ResizeBounds, preset: ResizePreset) -> u64 {
    match preset {
        ResizePreset::Minimum => bounds.min_bytes,
        ResizePreset::Drop10 => {
            if !bounds.can_shrink {
                return bounds.current_bytes;
            }
            let drop = ((bounds.current_bytes as f64) * 0.10).round() as u64;
            let raw = bounds.current_bytes.saturating_sub(drop.max(MIB));
            snap_resize_target(bounds, raw)
        }
        ResizePreset::Drop25 => {
            if !bounds.can_shrink {
                return bounds.current_bytes;
            }
            let drop = ((bounds.current_bytes as f64) * 0.25).round() as u64;
            let raw = bounds.current_bytes.saturating_sub(drop.max(MIB));
            snap_resize_target(bounds, raw)
        }
        ResizePreset::Drop50 => {
            if !bounds.can_shrink {
                return bounds.current_bytes;
            }
            let drop = ((bounds.current_bytes as f64) * 0.50).round() as u64;
            let raw = bounds.current_bytes.saturating_sub(drop.max(MIB));
            snap_resize_target(bounds, raw)
        }
        ResizePreset::Max => bounds.max_bytes,
    }
}

fn format_size_input(bytes: u64, unit_gb: bool) -> String {
    if unit_gb {
        format!("{:.2}", bytes as f64 / GIB as f64)
    } else {
        format!("{}", ((bytes as f64) / (MIB as f64)).round() as u64)
    }
}

fn parse_size_input(s: &str, unit_gb: bool) -> Option<u64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: f64 = trimmed.parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    let mul = if unit_gb { GIB as f64 } else { MIB as f64 };
    Some((val * mul).round() as u64)
}

#[allow(clippy::too_many_arguments)]
pub fn show_resize_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    lay: &Layout,
    v: &Volume,
    initial_mode: ResizeInitialMode,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) -> Option<ResizeOutcome> {
    let bounds = compute_resize_bounds(lay, v);
    let title = format!("Resize Volume — {}", v.name());
    let w = px(540, scale) as u32;
    let h = px(440, scale) as u32;
    let Some((zwin, mut surf)) = create_modal_window(conn, screen_num, parent, &title, w, h) else {
        return None;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let pad = px(16, scale);
    let inner_w = w as i32 - pad * 2;
    let one = px(1, scale).max(1);
    let two = px(2, scale).max(2);

    let mut target_bytes = match initial_mode {
        ResizeInitialMode::Extend if bounds.can_extend => bounds.max_bytes,
        ResizeInitialMode::Shrink if bounds.can_shrink => {
            apply_resize_preset(&bounds, ResizePreset::Drop25)
        }
        _ => bounds.current_bytes,
    };
    let mut unit_gb = bounds.total_span_bytes >= 2 * GIB;
    let mut size_text = format_size_input(target_bytes, unit_gb);
    let mut input_err: Option<String> = None;
    let mut dragging = false;
    let mut hover_handle = false;
    let mut hover_preset: Option<usize> = None;
    let mut hover_btn: Option<u8> = None; // 1=apply, 2=cancel, 3=unit

    let presets: [(ResizePreset, &str, bool); 5] = [
        (ResizePreset::Minimum, "Minimum", bounds.can_shrink),
        (ResizePreset::Drop10, "-10%", bounds.can_shrink),
        (ResizePreset::Drop25, "-25%", bounds.can_shrink),
        (ResizePreset::Drop50, "-50%", bounds.can_shrink),
        (ResizePreset::Max, "Max", bounds.can_extend || bounds.can_shrink),
    ];

    // Layout geometry
    let bar_y = pad + px(54, scale);
    let bar_h = px(44, scale);
    let bar_r = Rect::new(pad, bar_y, inner_w, bar_h);
    let legend_y = bar_r.bottom() + px(12, scale);
    let preset_y = legend_y + px(24, scale);
    let preset_h = px(26, scale);
    let preset_gap = px(8, scale);
    let preset_w = (inner_w - preset_gap * 4) / 5;
    let preset_rects: Vec<Rect> = (0..5)
        .map(|i| Rect::new(pad + i as i32 * (preset_w + preset_gap), preset_y, preset_w, preset_h))
        .collect();

    let inp_y = preset_y + preset_h + px(16, scale);
    let inp_h = px(28, scale);
    let inp_lbl_w = px(82, scale);
    let inp_r = Rect::new(pad + inp_lbl_w, inp_y, px(136, scale), inp_h);
    let unit_r = Rect::new(inp_r.right() + px(8, scale), inp_y, px(64, scale), inp_h);

    let sum_y = inp_r.bottom() + px(18, scale);
    let sum_h = px(58, scale);
    let sum_r = Rect::new(pad, sum_y, inner_w, sum_h);

    let banner_y = sum_r.bottom() + px(12, scale);
    let banner_h = px(52, scale);
    let banner_r = Rect::new(pad, banner_y, inner_w, banner_h);

    let btn_h = px(28, scale);
    let btn_y = h as i32 - pad - btn_h;
    let cancel_w = px(88, scale);
    let ok_w = px(124, scale);
    let cancel_r = Rect::new(w as i32 - pad - cancel_w, btn_y, cancel_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(8, scale) - ok_w, btn_y, ok_w, btn_h);

    let x_for_bytes = |bytes: u64| -> i32 {
        let frac = (bytes as f64 / bounds.total_span_bytes.max(1) as f64).clamp(0.0, 1.0);
        bar_r.x + (frac * bar_r.w as f64).round() as i32
    };
    let handle_rect_for = |target: u64| -> Rect {
        let hx = x_for_bytes(target);
        let hw = px(14, scale);
        let clamped_x = (hx - hw / 2).clamp(bar_r.x - px(2, scale), bar_r.right() - hw + px(2, scale));
        Rect::new(clamped_x, bar_r.y - px(5, scale), hw, bar_r.h + px(10, scale))
    };

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  target: u64,
                  unit_gb: bool,
                  size_text: &str,
                  input_err: Option<&str>,
                  dragging: bool,
                  hover_handle: bool,
                  hover_preset: Option<usize>,
                  hover_btn: Option<u8>| {
        surf.clear(pal.dialog_strip);
        let lm_b = text.layout_line("A", 13.0, scale, FontRole::UiBold);
        let lm = text.layout_line("A", 12.0, scale, FontRole::UiRegular);
        let lm_s = text.layout_line("A", 11.0, scale, FontRole::UiRegular);

        // Header
        let ic = px(32, scale);
        draw_drive_icon(surf, pad, pad, ic, DriveIconKind::Volume, v.protected());
        let htx = pad + ic + px(10, scale);
        let hdr_title = format!("Resize {}", v.name());
        surf.draw_text(
            text,
            htx,
            pad + px(1, scale) + lm_b.ascent_phys,
            w as i32 - pad - px(72, scale),
            &hdr_title,
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let fs_name = v.fs_name();
        let sub = format!(
            "Disk {} \u{00b7} {} \u{00b7} Current: {}",
            v.disk_number,
            if fs_name.is_empty() { "RAW" } else { &fs_name },
            format_gb(bounds.current_bytes)
        );
        surf.draw_text(
            text,
            htx,
            pad + px(19, scale) + lm_s.ascent_phys,
            w as i32 - pad,
            &sub,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        if !fs_name.is_empty() {
            let (bbg, bfg) = fs_badge_colors(&fs_name, pal);
            let blm = text.layout_line(&fs_name, 10.5, scale, FontRole::UiBold);
            let bw = blm.width_phys + px(14, scale);
            let br = Rect::new(w as i32 - pad - bw, pad + px(2, scale), bw, px(20, scale));
            fill_rounded_rect(surf, br, px(4, scale), bbg);
            surf.draw_text(
                text,
                br.x + px(7, scale),
                br.y + (br.h - blm.line_height_phys) / 2 + blm.ascent_phys,
                br.right(),
                &fs_name,
                10.5,
                scale,
                FontRole::UiBold,
                bfg,
            );
        }

        // Interactive Visual Partition Bar
        let bar_rad = px(6, scale);
        fill_rounded_rect(surf, bar_r, bar_rad, pal.part_unalloc_bg);
        draw_hatch(
            surf,
            Rect::new(bar_r.x + two, bar_r.y + two, (bar_r.w - 4 * one).max(0), (bar_r.h - 4 * one).max(0)),
            px(8, scale).max(6),
            one,
            pal.hatch,
        );

        let used_x = x_for_bytes(bounds.used_bytes);
        let cur_x = x_for_bytes(bounds.current_bytes);
        let handle_x = x_for_bytes(target);

        // Free space inside target volume [used_x .. handle_x]
        let free_end = handle_x.min(cur_x);
        if free_end > used_x {
            let free_col = blend_rgb(pal.part_bg, pal.band_primary, if pal.light { 0.25 } else { 0.36 });
            surf.fill_rect(used_x, bar_r.y + one, free_end - used_x, bar_r.h - two, free_col);
        }
        // Extended zone [cur_x .. handle_x] (emerald highlight when extending!)
        if handle_x > cur_x {
            let ext_col = blend_rgb(pal.part_bg, pal.band_data, if pal.light { 0.38 } else { 0.48 });
            surf.fill_rect(cur_x, bar_r.y + one, handle_x - cur_x, bar_r.h - two, ext_col);
        }
        // Used space [bar_r.x .. used_x] (solid vibrant blue!)
        if used_x > bar_r.x {
            let uw = (used_x - bar_r.x).min(bar_r.w);
            fill_rounded_rect(surf, Rect::new(bar_r.x, bar_r.y, uw, bar_r.h), bar_rad, pal.band_primary);
            // Square off right edge of used fill if partition continues past used_x
            if handle_x > used_x + bar_rad && uw > bar_rad {
                surf.fill_rect(used_x - bar_rad, bar_r.y, bar_rad, bar_r.h, pal.band_primary);
            }
        }
        // Outer rounded bar border
        stroke_rounded_rect(surf, bar_r, bar_rad, one, pal.border);

        // Inline labels inside bar segments
        let seg_ty = bar_r.y + (bar_r.h - lm_s.line_height_phys) / 2 + lm_s.ascent_phys;
        if used_x - bar_r.x >= px(46, scale) {
            let ulbl = "Used";
            let uw = text.layout_line(ulbl, 11.0, scale, FontRole::UiBold).width_phys;
            surf.draw_text(
                text,
                bar_r.x + ((used_x - bar_r.x) - uw) / 2,
                seg_ty,
                used_x - px(4, scale),
                ulbl,
                11.0,
                scale,
                FontRole::UiBold,
                (255, 255, 255),
            );
        }
        if handle_x - used_x >= px(46, scale) {
            let flbl = if target > bounds.current_bytes { "Free +" } else { "Free" };
            let fw = text.layout_line(flbl, 11.0, scale, FontRole::UiBold).width_phys;
            surf.draw_text(
                text,
                used_x + ((handle_x - used_x) - fw) / 2,
                seg_ty,
                handle_x - px(4, scale),
                flbl,
                11.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
        }
        if bar_r.right() - handle_x >= px(76, scale) {
            let rlbl = if target < bounds.current_bytes { "Reclaimed" } else { "Unallocated" };
            let rw = text.layout_line(rlbl, 10.5, scale, FontRole::UiRegular).width_phys;
            surf.draw_text(
                text,
                handle_x + ((bar_r.right() - handle_x) - rw) / 2,
                seg_ty,
                bar_r.right() - px(4, scale),
                rlbl,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }

        // Current size reference tick
        if target != bounds.current_bytes && cur_x > bar_r.x + two && cur_x < bar_r.right() - two {
            let mut ty_dash = bar_r.y + px(3, scale);
            while ty_dash < bar_r.bottom() - px(3, scale) {
                surf.fill_rect(cur_x, ty_dash, one, px(4, scale).min(bar_r.bottom() - ty_dash), pal.text_dim);
                ty_dash += px(7, scale);
            }
        }

        // Draggable right-edge handle
        let hr = handle_rect_for(target);
        let h_active = dragging || hover_handle;
        let h_bg = if h_active { pal.accent } else { pal.pill_bg };
        fill_rounded_rect(surf, hr, px(5, scale), h_bg);
        stroke_rounded_rect(surf, hr, px(5, scale), two, pal.accent);
        // Grip lines inside handle
        let grip_col = if h_active { pal.on_accent } else { pal.text_dim };
        let gx1 = hr.x + hr.w / 2 - px(2, scale).max(1);
        let gx2 = hr.x + hr.w / 2 + px(1, scale).max(1);
        let gy0 = hr.y + hr.h / 2 - px(8, scale);
        let gh = px(16, scale);
        surf.fill_rect(gx1, gy0, one, gh, grip_col);
        surf.fill_rect(gx2, gy0, one, gh, grip_col);

        // Bar Legend row
        let new_free = target.saturating_sub(bounds.used_bytes);
        let unalloc_after = bounds.total_span_bytes.saturating_sub(target);
        let leg_items = [
            (pal.band_primary, format!("Used {}", format_gb(bounds.used_bytes))),
            (
                if target > bounds.current_bytes { pal.band_data } else { blend_rgb(pal.part_bg, pal.band_primary, 0.45) },
                format!("Free {}", format_gb(new_free)),
            ),
            (pal.band_free, format!("Unallocated {}", format_gb(unalloc_after))),
        ];
        let mut lx = pad;
        let sw = px(10, scale);
        for (col, lbl) in &leg_items {
            fill_rounded_rect(surf, Rect::new(lx, legend_y + px(2, scale), sw, sw), px(2, scale), *col);
            lx += sw + px(5, scale);
            let lw = text.layout_line(lbl, 11.0, scale, FontRole::UiRegular).width_phys;
            surf.draw_text(
                text,
                lx,
                legend_y + lm_s.ascent_phys,
                w as i32 - pad,
                lbl,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            lx += lw + px(14, scale);
        }

        // Quick Preset Pills (Minimum, -10%, -25%, -50%, Max)
        for (i, ((preset, lbl, en), &pr)) in presets.iter().zip(preset_rects.iter()).enumerate() {
            let active = *en && target == apply_resize_preset(&bounds, *preset);
            let hov = hover_preset == Some(i) && *en;
            let (pbg, pbrd, pfg) = if !*en {
                (pal.pill_disabled_bg, pal.line, pal.disabled_text)
            } else if active {
                (pal.accent, pal.accent, pal.on_accent)
            } else if hov {
                (pal.button_hover, pal.tb_hover_border, pal.text)
            } else {
                (pal.pill_bg, pal.pill_border, pal.text)
            };
            fill_rounded_rect(surf, pr, px(5, scale), pbg);
            stroke_rounded_rect(surf, pr, px(5, scale), one, pbrd);
            let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
            let plm = text.layout_line(lbl, 11.5, scale, role);
            surf.draw_text(
                text,
                pr.x + (pr.w - plm.width_phys) / 2,
                pr.y + (pr.h - plm.line_height_phys) / 2 + plm.ascent_phys,
                pr.right() - px(4, scale),
                lbl,
                11.5,
                scale,
                role,
                pfg,
            );
        }

        // Exact MB/GB Size Input Row
        surf.draw_text(
            text,
            pad,
            inp_r.y + (inp_r.h - lm.line_height_phys) / 2 + lm.ascent_phys,
            inp_r.x - px(4, scale),
            "New size:",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        fill_rounded_rect(surf, inp_r, px(5, scale), pal.field_bg);
        stroke_rounded_rect(
            surf,
            inp_r,
            px(5, scale),
            one,
            if input_err.is_some() { pal.bad } else { pal.accent },
        );
        let ity = inp_r.y + (inp_r.h - lm.line_height_phys) / 2 + lm.ascent_phys;
        let tw = surf.draw_text(
            text,
            inp_r.x + px(8, scale),
            ity,
            inp_r.right() - px(8, scale),
            size_text,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.field_text,
        );
        surf.fill_rect(
            (inp_r.x + px(8, scale) + tw + one).min(inp_r.right() - px(5, scale)),
            inp_r.y + px(5, scale),
            one,
            inp_r.h - px(10, scale),
            pal.field_text,
        );

        // Unit toggle pill (GB / MB)
        let unit_lbl = if unit_gb { "GB \u{21c5}" } else { "MB \u{21c5}" };
        draw_button(
            surf,
            text,
            unit_r,
            unit_lbl,
            true,
            hover_btn == Some(3),
            false,
            false,
            scale,
            pal,
        );

        // Range hint or validation error next to unit pill
        let hint_x = unit_r.right() + px(10, scale);
        let (hint_txt, hint_col) = if let Some(err) = input_err {
            (err.to_string(), pal.bad)
        } else {
            (
                format!("{} \u{2013} {}", format_gb(bounds.min_bytes), format_gb(bounds.max_bytes)),
                pal.text_dim,
            )
        };
        let hint_el = elide_dots(text, &hint_txt, (w as i32 - pad - hint_x).max(0), 11.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            hint_x,
            inp_r.y + (inp_r.h - lm_s.line_height_phys) / 2 + lm_s.ascent_phys,
            w as i32 - pad,
            &hint_el,
            11.0,
            scale,
            FontRole::UiRegular,
            hint_col,
        );

        // Live Summary Card
        fill_rounded_rect(surf, sum_r, px(6, scale), pal.head_bg);
        stroke_rounded_rect(surf, sum_r, px(6, scale), one, pal.line);
        let (delta_str, delta_col) = if target > bounds.current_bytes {
            (format!("+{}", format_gb(target - bounds.current_bytes)), pal.good)
        } else if target < bounds.current_bytes {
            (format!("-{}", format_gb(bounds.current_bytes - target)), pal.warn)
        } else {
            ("No change".into(), pal.text_dim)
        };
        let sum_line1 = format!(
            "{}  \u{2192}  {}  (Change: {})",
            format_gb(bounds.current_bytes),
            format_gb(target),
            delta_str
        );
        let s1_el = elide_dots(text, &sum_line1, sum_r.w - px(20, scale), 12.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            sum_r.x + px(10, scale),
            sum_r.y + px(10, scale) + lm_b.ascent_phys,
            sum_r.right() - px(10, scale),
            &s1_el,
            12.5,
            scale,
            FontRole::UiBold,
            if target == bounds.current_bytes { pal.text } else { delta_col },
        );
        let sum_line2 = format!(
            "Used: {}  \u{00b7}  New Free: {}  \u{00b7}  Unallocated After: {}",
            format_gb(bounds.used_bytes),
            format_gb(new_free),
            format_gb(unalloc_after)
        );
        let s2_el = elide_dots(text, &sum_line2, sum_r.w - px(20, scale), 11.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            sum_r.x + px(10, scale),
            sum_r.y + px(33, scale) + lm_s.ascent_phys,
            sum_r.right() - px(10, scale),
            &s2_el,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );

        // Unmount Warning / Info Banner
        let need_unmount = v.mounted()
            && ((target < bounds.current_bytes && shrink_mode(&v.fstype) == Some("offline"))
                || (target > bounds.current_bytes && grow_mode(&v.fstype) == Some("offline")));
        let online_ok = v.mounted()
            && ((target > bounds.current_bytes && grow_mode(&v.fstype) != Some("offline"))
                || (target < bounds.current_bytes && shrink_mode(&v.fstype) == Some("online")));

        let (b_bg, b_brd, b_fg, b_warn, b_msg) = if need_unmount {
            let verb = if target < bounds.current_bytes { "shrinking" } else { "extending" };
            (
                pal.warn_bg,
                pal.warn_border,
                pal.text,
                true,
                format!(
                    "{} must be unmounted before {verb}. Disk Management will unmount it first and mount it again afterwards.",
                    v.fs_name()
                ),
            )
        } else if !bounds.used_known {
            (
                pal.head_bg,
                pal.line,
                pal.text_dim,
                false,
                "Volume is not mounted: free space is estimated. Mount it first for exact minimum size.".into(),
            )
        } else if online_ok {
            (
                pal.head_bg,
                pal.line,
                pal.good,
                false,
                format!("{} supports live online resizing while mounted (no unmount needed).", v.fs_name()),
            )
        } else {
            (
                pal.head_bg,
                pal.line,
                pal.text_dim,
                false,
                "Drag the right-edge handle, click a preset pill, or type an exact size in GB or MB.".into(),
            )
        };
        fill_rounded_rect(surf, banner_r, px(6, scale), b_bg);
        stroke_rounded_rect(surf, banner_r, px(6, scale), one, b_brd);
        let btx = if b_warn {
            let wi = px(18, scale);
            draw_warning_triangle(surf, banner_r.x + px(10, scale), banner_r.y + (banner_r.h - wi) / 2, wi);
            banner_r.x + px(10, scale) + wi + px(8, scale)
        } else {
            banner_r.x + px(10, scale)
        };
        let b_lines = wrap_lines(text, &b_msg, banner_r.right() - btx - px(10, scale), 11.0, scale, FontRole::UiRegular);
        let total_lh = b_lines.len().min(2) as i32 * px(15, scale);
        let mut by = banner_r.y + (banner_r.h - total_lh) / 2;
        for ln in b_lines.iter().take(2) {
            surf.draw_text(
                text,
                btx,
                by + lm_s.ascent_phys,
                banner_r.right() - px(10, scale),
                ln,
                11.0,
                scale,
                FontRole::UiRegular,
                b_fg,
            );
            by += px(15, scale);
        }

        // Bottom Buttons
        let can_apply = target != bounds.current_bytes && input_err.is_none();
        let ok_lbl = if target < bounds.current_bytes {
            "Shrink Volume"
        } else if target > bounds.current_bytes {
            "Extend Volume"
        } else {
            "Resize"
        };
        draw_button(surf, text, ok_r, ok_lbl, can_apply, hover_btn == Some(1), can_apply, false, scale, pal);
        draw_button(surf, text, cancel_r, "Cancel", true, hover_btn == Some(2), false, false, scale, pal);

        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
    };

    render(
        &mut surf,
        text,
        target_bytes,
        unit_gb,
        &size_text,
        input_err.as_deref(),
        dragging,
        hover_handle,
        hover_preset,
        hover_btn,
    );
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    let submit = |target: u64| -> Option<ResizeOutcome> {
        if target < bounds.current_bytes {
            Some(ResizeOutcome::Shrink {
                amount_bytes: bounds.current_bytes - target,
            })
        } else if target > bounds.current_bytes {
            Some(ResizeOutcome::Extend {
                amount_bytes: target - bounds.current_bytes,
            })
        } else {
            None
        }
    };

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        let mut last_motion: Option<(i32, i32)> = None;
        let mut dirty = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => dirty = true,
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        cursors.release(conn);
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    last_motion = Some((m.event_x as i32, m.event_y as i32));
                }
                Event::ButtonPress(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    let hr = handle_rect_for(target_bytes);
                    let bar_hit = Rect::new(bar_r.x - px(8, scale), bar_r.y - px(6, scale), bar_r.w + px(16, scale), bar_r.h + px(12, scale));
                    if hr.contains(x, y) || bar_hit.contains(x, y) {
                        dragging = true;
                        let frac = ((x - bar_r.x) as f64 / bar_r.w.max(1) as f64).clamp(0.0, 1.0);
                        let raw = (frac * bounds.total_span_bytes as f64).round() as u64;
                        target_bytes = snap_resize_target(&bounds, raw);
                        size_text = format_size_input(target_bytes, unit_gb);
                        input_err = None;
                        cursors.set(conn, zwin.window, CursorKind::ResizeEW);
                        dirty = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    if dragging {
                        dragging = false;
                        dirty = true;
                        continue;
                    }
                    if ok_r.contains(x, y) && target_bytes != bounds.current_bytes && input_err.is_none() {
                        let out = submit(target_bytes);
                        cursors.release(conn);
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return out;
                    }
                    if cancel_r.contains(x, y) {
                        cursors.release(conn);
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                    if unit_r.contains(x, y) {
                        unit_gb = !unit_gb;
                        size_text = format_size_input(target_bytes, unit_gb);
                        input_err = None;
                        dirty = true;
                    }
                    for (i, &pr) in preset_rects.iter().enumerate() {
                        if pr.contains(x, y) && presets[i].2 {
                            target_bytes = apply_resize_preset(&bounds, presets[i].0);
                            size_text = format_size_input(target_bytes, unit_gb);
                            input_err = None;
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        cursors.release(conn);
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        if target_bytes != bounds.current_bytes && input_err.is_none() {
                            let out = submit(target_bytes);
                            cursors.release(conn);
                            destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                            return out;
                        }
                        continue;
                    }
                    if ks == XK_LEFT || ks == XK_RIGHT {
                        let step = if shift {
                            10 * MIB
                        } else if unit_gb {
                            GIB
                        } else {
                            100 * MIB
                        };
                        let raw = if ks == XK_LEFT {
                            target_bytes.saturating_sub(step)
                        } else {
                            target_bytes.saturating_add(step)
                        };
                        target_bytes = snap_resize_target(&bounds, raw);
                        size_text = format_size_input(target_bytes, unit_gb);
                        input_err = None;
                        dirty = true;
                        continue;
                    }
                    let mut edited = false;
                    if ks == XK_BACKSPACE {
                        size_text.pop();
                        edited = true;
                    } else if let Some(ch) = keysym_to_ascii_char(ks) {
                        if (ch.is_ascii_digit() || (ch == '.' && !size_text.contains('.')))
                            && size_text.len() < 12
                        {
                            size_text.push(ch);
                            edited = true;
                        }
                    }
                    if edited {
                        match parse_size_input(&size_text, unit_gb) {
                            Some(raw) => {
                                if raw < bounds.min_bytes {
                                    target_bytes = bounds.min_bytes;
                                    input_err = Some(format!("Min {}", format_gb(bounds.min_bytes)));
                                } else if raw > bounds.max_bytes {
                                    target_bytes = bounds.max_bytes;
                                    input_err = Some(format!("Max {}", format_gb(bounds.max_bytes)));
                                } else {
                                    target_bytes = snap_resize_target(&bounds, raw);
                                    input_err = None;
                                }
                            }
                            None => {
                                input_err = Some("Enter a valid number".into());
                            }
                        }
                        dirty = true;
                    }
                }
                _ => {}
            }
        }

        if let Some((x, y)) = last_motion {
            if dragging {
                let frac = ((x - bar_r.x) as f64 / bar_r.w.max(1) as f64).clamp(0.0, 1.0);
                let raw = (frac * bounds.total_span_bytes as f64).round() as u64;
                let snapped = snap_resize_target(&bounds, raw);
                if snapped != target_bytes {
                    target_bytes = snapped;
                    size_text = format_size_input(target_bytes, unit_gb);
                    input_err = None;
                    dirty = true;
                }
            } else {
                let hr = handle_rect_for(target_bytes);
                let bar_hit = Rect::new(bar_r.x - px(4, scale), bar_r.y - px(4, scale), bar_r.w + px(8, scale), bar_r.h + px(8, scale));
                let hh = hr.contains(x, y) || bar_hit.contains(x, y);
                let hp = preset_rects.iter().position(|r| r.contains(x, y));
                let hb = if ok_r.contains(x, y) {
                    Some(1)
                } else if cancel_r.contains(x, y) {
                    Some(2)
                } else if unit_r.contains(x, y) {
                    Some(3)
                } else {
                    None
                };
                let want_cur = if hh {
                    CursorKind::ResizeEW
                } else if hb.is_some() || hp.is_some() {
                    CursorKind::Pointer
                } else {
                    CursorKind::Arrow
                };
                cursors.set(conn, zwin.window, want_cur);
                if hh != hover_handle || hp != hover_preset || hb != hover_btn {
                    hover_handle = hh;
                    hover_preset = hp;
                    hover_btn = hb;
                    dirty = true;
                }
            }
        }

        if dirty {
            render(
                &mut surf,
                text,
                target_bytes,
                unit_gb,
                &size_text,
                input_err.as_deref(),
                dragging,
                hover_handle,
                hover_preset,
                hover_btn,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// New Simple Volume Dialog (with Interactive Visual Size Bar)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct NewVolumeParams {
    pub size_bytes: u64,
    pub fs: String,
    pub label: String,
    pub quick: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn show_new_volume_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    d: &Disk,
    g: &Gap,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) -> Option<NewVolumeParams> {
    let title = format!("New Simple Volume — {}", d.name());
    let w = px(510, scale) as u32;
    let h = px(400, scale) as u32;
    let Some((zwin, mut surf)) = create_modal_window(conn, screen_num, parent, &title, w, h) else {
        return None;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let pad = px(16, scale);
    let inner_w = w as i32 - pad * 2;
    let one = px(1, scale).max(1);
    let two = px(2, scale).max(2);

    let min_bytes = (8 * MIB).min(g.size);
    let max_bytes = (g.size / MIB).max(8) * MIB;
    let max_bytes = max_bytes.min(g.size);

    let mut target_bytes = max_bytes;
    let mut unit_gb = max_bytes >= 2 * GIB;
    let mut size_text = format_size_input(target_bytes, unit_gb);
    let mut label = "New Volume".to_string();
    let mut quick = true;
    let mut focus_field: u8 = 1; // 0 = size, 1 = label
    let mut selected_fs = "ext4".to_string();
    let mut dragging = false;
    let mut hover_handle = false;
    let mut hover_preset: Option<usize> = None;
    let mut hover_btn: Option<u8> = None;

    let bar_r = Rect::new(pad, pad + px(48, scale), inner_w, px(36, scale));
    let preset_y = bar_r.bottom() + px(14, scale);
    let preset_h = px(24, scale);
    let preset_gap = px(8, scale);
    let preset_w = (inner_w - preset_gap * 3) / 4;
    let preset_rects: Vec<Rect> = (0..4)
        .map(|i| Rect::new(pad + i as i32 * (preset_w + preset_gap), preset_y, preset_w, preset_h))
        .collect();
    let preset_fracs: [(&str, f64); 4] = [("25%", 0.25), ("50%", 0.50), ("75%", 0.75), ("Max", 1.0)];

    let lbl_w = px(108, scale);
    let row_h = px(28, scale);
    let size_y = preset_y + preset_h + px(16, scale);
    let size_r = Rect::new(pad + lbl_w, size_y, px(134, scale), row_h);
    let unit_r = Rect::new(size_r.right() + px(8, scale), size_y, px(64, scale), row_h);

    let label_y = size_r.bottom() + px(12, scale);
    let label_r = Rect::new(pad + lbl_w, label_y, inner_w - lbl_w, row_h);

    let fs_y = label_r.bottom() + px(12, scale);
    let fs_row_r = Rect::new(pad + lbl_w, fs_y, inner_w - lbl_w, row_h);

    let quick_y = fs_row_r.bottom() + px(14, scale);
    let quick_r = Rect::new(pad, quick_y, px(220, scale), px(22, scale));

    let btn_h = px(28, scale);
    let btn_y = h as i32 - pad - btn_h;
    let cancel_w = px(86, scale);
    let ok_w = px(120, scale);
    let cancel_r = Rect::new(w as i32 - pad - cancel_w, btn_y, cancel_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(8, scale) - ok_w, btn_y, ok_w, btn_h);

    let snap_new = |raw: u64| -> u64 {
        let c = raw.clamp(min_bytes, max_bytes);
        let aligned = (c / MIB) * MIB;
        aligned.clamp(min_bytes, max_bytes)
    };
    let handle_rect_for = |target: u64| -> Rect {
        let frac = (target as f64 / max_bytes.max(1) as f64).clamp(0.0, 1.0);
        let hx = bar_r.x + (frac * bar_r.w as f64).round() as i32;
        let hw = px(14, scale);
        let cx = (hx - hw / 2).clamp(bar_r.x - px(2, scale), bar_r.right() - hw + px(2, scale));
        Rect::new(cx, bar_r.y - px(4, scale), hw, bar_r.h + px(8, scale))
    };

    fn fs_disp_new(f: &str) -> &str {
        match f {
            "ntfs" => "NTFS",
            "exfat" => "exFAT",
            "vfat" => "FAT32",
            "ext4" => "ext4",
            other => other,
        }
    }

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  target: u64,
                  unit_gb: bool,
                  size_text: &str,
                  label: &str,
                  selected_fs: &str,
                  quick: bool,
                  focus_field: u8,
                  dragging: bool,
                  hover_handle: bool,
                  hover_preset: Option<usize>,
                  hover_btn: Option<u8>|
     -> Vec<(String, Rect)> {
        surf.clear(pal.dialog_strip);
        let lm_b = text.layout_line("A", 13.0, scale, FontRole::UiBold);
        let lm = text.layout_line("A", 12.0, scale, FontRole::UiRegular);
        let lm_s = text.layout_line("A", 11.0, scale, FontRole::UiRegular);

        let ic = px(28, scale);
        draw_drive_icon(surf, pad, pad, ic, DriveIconKind::Disk, false);
        let htx = pad + ic + px(10, scale);
        surf.draw_text(
            text,
            htx,
            pad + lm_b.ascent_phys,
            w as i32 - pad,
            "New Simple Volume",
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let sub = format!("{} ({}) \u{00b7} Available: {}", d.name(), d.display_model(), format_gb(g.size));
        let sub_el = elide_dots(text, &sub, w as i32 - htx - pad, 11.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            htx,
            pad + px(18, scale) + lm_s.ascent_phys,
            w as i32 - pad,
            &sub_el,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );

        // Visual size slider bar
        let rad = px(6, scale);
        fill_rounded_rect(surf, bar_r, rad, pal.part_unalloc_bg);
        draw_hatch(
            surf,
            Rect::new(bar_r.x + two, bar_r.y + two, (bar_r.w - 4 * one).max(0), (bar_r.h - 4 * one).max(0)),
            px(8, scale).max(6),
            one,
            pal.hatch,
        );
        let frac = (target as f64 / max_bytes.max(1) as f64).clamp(0.0, 1.0);
        let fw = (frac * bar_r.w as f64).round() as i32;
        if fw > 0 {
            fill_rounded_rect(surf, Rect::new(bar_r.x, bar_r.y, fw, bar_r.h), rad, pal.band_data);
            if fw >= px(64, scale) {
                let txt = format_gb(target);
                let tw = text.layout_line(&txt, 11.0, scale, FontRole::UiBold).width_phys;
                surf.draw_text(
                    text,
                    bar_r.x + (fw - tw) / 2,
                    bar_r.y + (bar_r.h - lm_s.line_height_phys) / 2 + lm_s.ascent_phys,
                    bar_r.x + fw - px(4, scale),
                    &txt,
                    11.0,
                    scale,
                    FontRole::UiBold,
                    (255, 255, 255),
                );
            }
        }
        stroke_rounded_rect(surf, bar_r, rad, one, pal.border);

        let hr = handle_rect_for(target);
        let h_act = dragging || hover_handle;
        fill_rounded_rect(surf, hr, px(5, scale), if h_act { pal.accent } else { pal.pill_bg });
        stroke_rounded_rect(surf, hr, px(5, scale), two, pal.accent);

        // Preset pills
        for (i, (&(plbl, pf), &pr)) in preset_fracs.iter().zip(preset_rects.iter()).enumerate() {
            let p_val = snap_new(((max_bytes as f64) * pf).round() as u64);
            let act = target == p_val;
            let hov = hover_preset == Some(i);
            let (bg, brd, fg) = if act {
                (pal.accent, pal.accent, pal.on_accent)
            } else if hov {
                (pal.button_hover, pal.tb_hover_border, pal.text)
            } else {
                (pal.pill_bg, pal.pill_border, pal.text)
            };
            fill_rounded_rect(surf, pr, px(5, scale), bg);
            stroke_rounded_rect(surf, pr, px(5, scale), one, brd);
            let plm = text.layout_line(plbl, 11.0, scale, if act { FontRole::UiBold } else { FontRole::UiRegular });
            surf.draw_text(
                text,
                pr.x + (pr.w - plm.width_phys) / 2,
                pr.y + (pr.h - plm.line_height_phys) / 2 + plm.ascent_phys,
                pr.right(),
                plbl,
                11.0,
                scale,
                if act { FontRole::UiBold } else { FontRole::UiRegular },
                fg,
            );
        }

        // Size input
        surf.draw_text(text, pad, size_r.y + (row_h - lm.line_height_phys) / 2 + lm.ascent_phys, size_r.x, "Volume size:", 12.0, scale, FontRole::UiRegular, pal.text);
        fill_rounded_rect(surf, size_r, px(5, scale), pal.field_bg);
        stroke_rounded_rect(surf, size_r, px(5, scale), one, if focus_field == 0 { pal.accent } else { pal.field_border });
        let stw = surf.draw_text(text, size_r.x + px(8, scale), size_r.y + (row_h - lm.line_height_phys) / 2 + lm.ascent_phys, size_r.right() - px(8, scale), size_text, 12.0, scale, FontRole::UiRegular, pal.field_text);
        if focus_field == 0 {
            surf.fill_rect((size_r.x + px(8, scale) + stw + one).min(size_r.right() - px(4, scale)), size_r.y + px(5, scale), one, row_h - px(10, scale), pal.field_text);
        }
        draw_button(surf, text, unit_r, if unit_gb { "GB \u{21c5}" } else { "MB \u{21c5}" }, true, hover_btn == Some(3), false, false, scale, pal);

        // Label input
        surf.draw_text(text, pad, label_r.y + (row_h - lm.line_height_phys) / 2 + lm.ascent_phys, label_r.x, "Volume label:", 12.0, scale, FontRole::UiRegular, pal.text);
        fill_rounded_rect(surf, label_r, px(5, scale), pal.field_bg);
        stroke_rounded_rect(surf, label_r, px(5, scale), one, if focus_field == 1 { pal.accent } else { pal.field_border });
        let ltw = surf.draw_text(text, label_r.x + px(8, scale), label_r.y + (row_h - lm.line_height_phys) / 2 + lm.ascent_phys, label_r.right() - px(8, scale), label, 12.0, scale, FontRole::UiRegular, pal.field_text);
        if focus_field == 1 {
            surf.fill_rect((label_r.x + px(8, scale) + ltw + one).min(label_r.right() - px(4, scale)), label_r.y + px(5, scale), one, row_h - px(10, scale), pal.field_text);
        }

        // File system selector pills
        surf.draw_text(text, pad, fs_row_r.y + (row_h - lm.line_height_phys) / 2 + lm.ascent_phys, fs_row_r.x, "File system:", 12.0, scale, FontRole::UiRegular, pal.text);
        let choices = fs_choices_for_size(target);
        let mut fs_rects = Vec::new();
        let fgap = px(6, scale);
        let fw_each = (fs_row_r.w - fgap * (choices.len() as i32 - 1).max(0)) / (choices.len() as i32).max(1);
        for (i, &f) in choices.iter().enumerate() {
            let fr = Rect::new(fs_row_r.x + i as i32 * (fw_each + fgap), fs_row_r.y, fw_each, row_h);
            let act = selected_fs == f;
            fill_rounded_rect(surf, fr, px(5, scale), if act { pal.accent } else { pal.pill_bg });
            stroke_rounded_rect(surf, fr, px(5, scale), one, if act { pal.accent } else { pal.pill_border });
            let fl = fs_disp_new(f);
            let flm = text.layout_line(fl, 11.5, scale, if act { FontRole::UiBold } else { FontRole::UiRegular });
            surf.draw_text(
                text,
                fr.x + (fr.w - flm.width_phys) / 2,
                fr.y + (fr.h - flm.line_height_phys) / 2 + flm.ascent_phys,
                fr.right(),
                fl,
                11.5,
                scale,
                if act { FontRole::UiBold } else { FontRole::UiRegular },
                if act { pal.on_accent } else { pal.text },
            );
            fs_rects.push((f.to_string(), fr));
        }

        // Quick format checkbox
        let cb = px(15, scale);
        let cby = quick_r.y + (quick_r.h - cb) / 2;
        fill_rounded_rect(surf, Rect::new(quick_r.x, cby, cb, cb), px(3, scale), if quick { pal.accent } else { pal.field_bg });
        stroke_rounded_rect(surf, Rect::new(quick_r.x, cby, cb, cb), px(3, scale), one, if quick { pal.accent } else { pal.border });
        if quick {
            surf.draw_text(text, quick_r.x + px(3, scale), cby + lm_s.ascent_phys, quick_r.x + cb, "\u{2713}", 11.0, scale, FontRole::UiBold, pal.on_accent);
        }
        surf.draw_text(text, quick_r.x + cb + px(8, scale), quick_r.y + (quick_r.h - lm.line_height_phys) / 2 + lm.ascent_phys, w as i32 - pad, "Perform a quick format", 12.0, scale, FontRole::UiRegular, pal.text);

        draw_button(surf, text, ok_r, "Create Volume", true, hover_btn == Some(1), true, false, scale, pal);
        draw_button(surf, text, cancel_r, "Cancel", true, hover_btn == Some(2), false, false, scale, pal);

        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
        fs_rects
    };

    let mut fs_rects = render(
        &mut surf,
        text,
        target_bytes,
        unit_gb,
        &size_text,
        &label,
        &selected_fs,
        quick,
        focus_field,
        dragging,
        hover_handle,
        hover_preset,
        hover_btn,
    );
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        let mut last_motion: Option<(i32, i32)> = None;
        let mut dirty = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => dirty = true,
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        cursors.release(conn);
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    last_motion = Some((m.event_x as i32, m.event_y as i32));
                }
                Event::ButtonPress(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    let hr = handle_rect_for(target_bytes);
                    let bar_hit = Rect::new(bar_r.x - px(6, scale), bar_r.y - px(4, scale), bar_r.w + px(12, scale), bar_r.h + px(8, scale));
                    if hr.contains(x, y) || bar_hit.contains(x, y) {
                        dragging = true;
                        let frac = ((x - bar_r.x) as f64 / bar_r.w.max(1) as f64).clamp(0.0, 1.0);
                        target_bytes = snap_new((frac * max_bytes as f64).round() as u64);
                        size_text = format_size_input(target_bytes, unit_gb);
                        let choices = fs_choices_for_size(target_bytes);
                        if !choices.iter().any(|&c| c == selected_fs) {
                            selected_fs = choices.first().copied().unwrap_or("ext4").to_string();
                        }
                        dirty = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    if dragging {
                        dragging = false;
                        dirty = true;
                        continue;
                    }
                    if ok_r.contains(x, y) {
                        let out = NewVolumeParams {
                            size_bytes: target_bytes,
                            fs: selected_fs,
                            label,
                            quick,
                        };
                        cursors.release(conn);
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return Some(out);
                    }
                    if cancel_r.contains(x, y) {
                        cursors.release(conn);
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                    if size_r.contains(x, y) {
                        focus_field = 0;
                        dirty = true;
                    } else if label_r.contains(x, y) {
                        focus_field = 1;
                        dirty = true;
                    } else if unit_r.contains(x, y) {
                        unit_gb = !unit_gb;
                        size_text = format_size_input(target_bytes, unit_gb);
                        dirty = true;
                    } else if quick_r.contains(x, y) {
                        quick = !quick;
                        dirty = true;
                    }
                    for (i, &pr) in preset_rects.iter().enumerate() {
                        if pr.contains(x, y) {
                            target_bytes = snap_new(((max_bytes as f64) * preset_fracs[i].1).round() as u64);
                            size_text = format_size_input(target_bytes, unit_gb);
                            let choices = fs_choices_for_size(target_bytes);
                            if !choices.iter().any(|&c| c == selected_fs) {
                                selected_fs = choices.first().copied().unwrap_or("ext4").to_string();
                            }
                            dirty = true;
                        }
                    }
                    for (f, fr) in &fs_rects {
                        if fr.contains(x, y) {
                            selected_fs = f.clone();
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        cursors.release(conn);
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        let out = NewVolumeParams {
                            size_bytes: target_bytes,
                            fs: selected_fs,
                            label,
                            quick,
                        };
                        cursors.release(conn);
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return Some(out);
                    }
                    if ks == XK_TAB {
                        focus_field = 1 - focus_field;
                        dirty = true;
                        continue;
                    }
                    if focus_field == 0 {
                        if ks == XK_BACKSPACE {
                            size_text.pop();
                            if let Some(raw) = parse_size_input(&size_text, unit_gb) {
                                target_bytes = snap_new(raw);
                                let choices = fs_choices_for_size(target_bytes);
                                if !choices.iter().any(|&c| c == selected_fs) {
                                    selected_fs = choices.first().copied().unwrap_or("ext4").to_string();
                                }
                            }
                            dirty = true;
                        } else if let Some(ch) = keysym_to_ascii_char(ks) {
                            if (ch.is_ascii_digit() || (ch == '.' && !size_text.contains('.')))
                                && size_text.len() < 12
                            {
                                size_text.push(ch);
                                if let Some(raw) = parse_size_input(&size_text, unit_gb) {
                                    target_bytes = snap_new(raw);
                                    let choices = fs_choices_for_size(target_bytes);
                                    if !choices.iter().any(|&c| c == selected_fs) {
                                        selected_fs = choices.first().copied().unwrap_or("ext4").to_string();
                                    }
                                }
                                dirty = true;
                            }
                        }
                    } else if ks == XK_BACKSPACE {
                        label.pop();
                        dirty = true;
                    } else if let Some(ch) = keysym_to_ascii_char(ks) {
                        if label.len() < 32 {
                            label.push(ch);
                            dirty = true;
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some((x, y)) = last_motion {
            if dragging {
                let frac = ((x - bar_r.x) as f64 / bar_r.w.max(1) as f64).clamp(0.0, 1.0);
                let snapped = snap_new((frac * max_bytes as f64).round() as u64);
                if snapped != target_bytes {
                    target_bytes = snapped;
                    size_text = format_size_input(target_bytes, unit_gb);
                    let choices = fs_choices_for_size(target_bytes);
                    if !choices.iter().any(|&c| c == selected_fs) {
                        selected_fs = choices.first().copied().unwrap_or("ext4").to_string();
                    }
                    dirty = true;
                }
            } else {
                let hr = handle_rect_for(target_bytes);
                let hh = hr.contains(x, y) || bar_r.contains(x, y);
                let hp = preset_rects.iter().position(|r| r.contains(x, y));
                let hb = if ok_r.contains(x, y) {
                    Some(1)
                } else if cancel_r.contains(x, y) {
                    Some(2)
                } else if unit_r.contains(x, y) {
                    Some(3)
                } else {
                    None
                };
                let want_cur = if hh {
                    CursorKind::ResizeEW
                } else if hb.is_some() || hp.is_some() || fs_rects.iter().any(|(_, r)| r.contains(x, y)) {
                    CursorKind::Pointer
                } else {
                    CursorKind::Arrow
                };
                cursors.set(conn, zwin.window, want_cur);
                if hh != hover_handle || hp != hover_preset || hb != hover_btn {
                    hover_handle = hh;
                    hover_preset = hp;
                    hover_btn = hb;
                    dirty = true;
                }
            }
        }

        if dirty {
            fs_rects = render(
                &mut surf,
                text,
                target_bytes,
                unit_gb,
                &size_text,
                &label,
                &selected_fs,
                quick,
                focus_field,
                dragging,
                hover_handle,
                hover_preset,
                hover_btn,
            );
        }
    }
}

/// Helper sleep-free short duration alias to avoid unused import warning.
#[allow(dead_code)]
fn _dur_check() -> Duration {
    Duration::from_millis(1)
}

// ---------------------------------------------------------------------------
// Action > NTFS Driver... Modal (`ntfs3` vs `ntfs-3g`)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_ntfs_driver_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    info: &crate::ntfs_fstab::NtfsDriverInfo,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) -> Option<String> {
    let w = px(440, scale) as u32;
    let h = px(285, scale) as u32;
    let Some((zwin, mut surf)) =
        create_modal_window(conn, screen_num, parent, "NTFS Driver", w, h)
    else {
        return None;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let pad = px(14, scale);
    let one = px(1, scale).max(1);
    let lpx = 12.0f32;
    let small_px = 11.0f32;
    let mut use_ntfs3g = info.driver == "ntfs-3g";
    let mut hover: Option<u8> = None;

    let ntfs3_r = Rect::new(pad, pad + px(54, scale), w as i32 - pad * 2, px(54, scale));
    let ntfs3g_r = Rect::new(
        pad,
        ntfs3_r.bottom() + px(10, scale),
        w as i32 - pad * 2,
        px(62, scale),
    );
    let btn_w = px(86, scale);
    let btn_h = px(28, scale);
    let btn_y = h as i32 - pad - btn_h;
    let cancel_r = Rect::new(w as i32 - pad - btn_w, btn_y, btn_w, btn_h);
    let apply_r = Rect::new(cancel_r.x - px(8, scale) - btn_w, btn_y, btn_w, btn_h);

    let render =
        |surf: &mut ShmSurface, text: &mut TextEngine, use_3g: bool, hover: Option<u8>| {
            surf.clear(pal.dialog_strip);
            let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);
            let sm = text.layout_line("A", small_px, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                pad,
                pad + lm.ascent_phys,
                w as i32 - pad,
                "Choose which NTFS driver udisks uses when mounting NTFS volumes:",
                lpx,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let cur_line = format!("Current setting: {} ({})", info.driver, info.file);
            surf.draw_text(
                text,
                pad,
                pad + px(24, scale) + sm.ascent_phys,
                w as i32 - pad,
                &cur_line,
                small_px,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );

            let choices = [
                (
                    false,
                    ntfs3_r,
                    "ntfs3 (Linux kernel driver — recommended default)",
                    "Faster I/O; built into the kernel. Stricter on unclean volumes.",
                    true,
                ),
                (
                    true,
                    ntfs3g_r,
                    if info.ntfs3g {
                        "ntfs-3g (FUSE user-space driver)"
                    } else {
                        "ntfs-3g (not installed — install package ntfs-3g)"
                    },
                    "More forgiving on hibernated/dirty volumes; mounts read-only reliably.",
                    info.ntfs3g,
                ),
            ];
            for (is_3g, r, title, desc, enabled) in choices {
                let sel = use_3g == is_3g;
                surf.fill_rect(r.x, r.y, r.w, r.h, pal.field_bg);
                surf.stroke_rect(
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    one,
                    if sel { pal.accent } else { pal.border },
                );
                let rad = px(14, scale);
                let rx = r.x + px(10, scale);
                let ry = r.y + px(10, scale);
                surf.fill_rect(rx, ry, rad, rad, pal.field_bg);
                surf.stroke_rect(
                    rx,
                    ry,
                    rad,
                    rad,
                    one,
                    if sel { pal.accent } else { pal.border },
                );
                if sel {
                    let ins = px(3, scale);
                    surf.fill_rect(
                        rx + ins,
                        ry + ins,
                        rad - 2 * ins,
                        rad - 2 * ins,
                        pal.accent,
                    );
                }
                let tx = rx + rad + px(8, scale);
                surf.draw_text(
                    text,
                    tx,
                    r.y + px(9, scale) + lm.ascent_phys,
                    r.right() - px(8, scale),
                    title,
                    lpx,
                    scale,
                    FontRole::UiBold,
                    if enabled { pal.text } else { pal.text_dim },
                );
                surf.draw_text(
                    text,
                    tx,
                    r.y + px(30, scale) + sm.ascent_phys,
                    r.right() - px(8, scale),
                    desc,
                    small_px,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }

            surf.draw_text(
                text,
                pad,
                ntfs3g_r.bottom() + px(12, scale) + sm.ascent_phys,
                w as i32 - pad,
                "Changes apply to future mounts via io.github.nfuaos.DiskMgmt1 (administrator auth).",
                small_px,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );

            let can_apply = !use_3g || info.ntfs3g;
            draw_button(
                surf,
                text,
                apply_r,
                "Apply",
                can_apply,
                hover == Some(1),
                true,
                false,
                scale,
                pal,
            );
            draw_button(
                surf,
                text,
                cancel_r,
                "Cancel",
                true,
                hover == Some(2),
                false,
                false,
                scale,
                pal,
            );
            let _ = surf.present(conn, zwin.window, zwin.gc, depth);
            let _ = conn.flush();
        };

    render(&mut surf, text, use_ntfs3g, hover);
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => {
                    render(&mut surf, text, use_ntfs3g, hover);
                }
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    let h2 = if apply_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(1)
                    } else if cancel_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(2)
                    } else {
                        None
                    };
                    if h2 != hover {
                        hover = h2;
                        render(&mut surf, text, use_ntfs3g, hover);
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    if ntfs3_r.contains(x, y) {
                        use_ntfs3g = false;
                        render(&mut surf, text, use_ntfs3g, hover);
                    } else if ntfs3g_r.contains(x, y) && info.ntfs3g {
                        use_ntfs3g = true;
                        render(&mut surf, text, use_ntfs3g, hover);
                    } else if apply_r.contains(x, y) && (!use_ntfs3g || info.ntfs3g) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return Some(if use_ntfs3g {
                            "ntfs-3g".into()
                        } else {
                            "ntfs3".into()
                        });
                    } else if cancel_r.contains(x, y) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if ks == XK_ESCAPE {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return None;
                    }
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        if !use_ntfs3g || info.ntfs3g {
                            destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                            return Some(if use_ntfs3g {
                                "ntfs-3g".into()
                            } else {
                                "ntfs3".into()
                            });
                        }
                    }
                    if (ks == XK_UP || ks == XK_DOWN) && info.ntfs3g {
                        use_ntfs3g = !use_ntfs3g;
                        render(&mut surf, text, use_ntfs3g, hover);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Confirm modal shown before mounting an NTFS volume that is hibernated/Fast Startup/unclean/dirty.
/// Returns `true` if the user chose to proceed with the mount (read-only if `read_only` is true).
#[allow(clippy::too_many_arguments)]
pub fn show_ntfs_mount_warning_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    title: &str,
    message: &str,
    how_to: &str,
    proceed_label: &str,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) -> bool {
    let w = px(520, scale) as u32;
    let pad = px(16, scale);
    let max_text_w = w as i32 - pad * 2 - px(42, scale);
    let lpx = 12.0f32;
    let small_px = 11.0f32;
    let msg_lines = wrap_lines(text, message, max_text_w, lpx, scale, FontRole::UiBold);
    let how_lines = if how_to.is_empty() {
        Vec::new()
    } else {
        wrap_lines(text, how_to, w as i32 - pad * 2, small_px, scale, FontRole::UiRegular)
    };
    let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);
    let sm = text.layout_line("A", small_px, scale, FontRole::UiRegular);
    let body_h = (msg_lines.len() as i32 * (lm.line_height_phys + px(3, scale))).max(px(36, scale))
        + if how_lines.is_empty() {
            0
        } else {
            px(14, scale) + how_lines.len() as i32 * (sm.line_height_phys + px(2, scale))
        };
    let h = (pad * 2 + body_h + px(54, scale)).clamp(px(170, scale), px(440, scale)) as u32;

    let Some((zwin, mut surf)) = create_modal_window(conn, screen_num, parent, title, w, h) else {
        return false;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut hover: Option<u8> = None;

    let btn_h = px(28, scale);
    let btn_y = h as i32 - pad - btn_h;
    let cancel_w = px(86, scale);
    let ok_w = px(136, scale);
    let cancel_r = Rect::new(w as i32 - pad - cancel_w, btn_y, cancel_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(8, scale) - ok_w, btn_y, ok_w, btn_h);

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, hover: Option<u8>| {
        surf.clear(pal.dialog_strip);
        draw_warning_triangle(surf, pad, pad + px(2, scale), px(30, scale));
        let mut y = pad;
        let tx = pad + px(40, scale);
        for ln in &msg_lines {
            surf.draw_text(
                text,
                tx,
                y + lm.ascent_phys,
                w as i32 - pad,
                ln,
                lpx,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            y += lm.line_height_phys + px(3, scale);
        }
        if !how_lines.is_empty() {
            y = y.max(pad + px(38, scale)) + px(10, scale);
            for ln in &how_lines {
                surf.draw_text(
                    text,
                    pad,
                    y + sm.ascent_phys,
                    w as i32 - pad,
                    ln,
                    small_px,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                y += sm.line_height_phys + px(2, scale);
            }
        }
        draw_button(
            surf,
            text,
            ok_r,
            proceed_label,
            true,
            hover == Some(1),
            true,
            false,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            cancel_r,
            "Cancel",
            true,
            hover == Some(2),
            false,
            false,
            scale,
            pal,
        );
        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
    };

    render(&mut surf, text, hover);
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => render(&mut surf, text, hover),
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    let h2 = if ok_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(1)
                    } else if cancel_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(2)
                    } else {
                        None
                    };
                    if h2 != hover {
                        hover = h2;
                        render(&mut surf, text, hover);
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    if ok_r.contains(x, y) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return true;
                    } else if cancel_r.contains(x, y) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if ks == XK_ESCAPE {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
}
