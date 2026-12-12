//! Native zero-flicker 200% HiDPI X11 modal dialogs for `nfua-taskmgr-rs`:
//! 1. `Processor affinity` dialog (matching C++ `actions.cpp:chooseAffinity`)
//! 2. `<name> Properties` dialog with General + Environment tabs (matching C++ `actions.cpp:showProperties`)

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use nfua_common_rs::i18n::{self, t, MsgKey};
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_TAB,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_ui::widgets::{self, ButtonKind, WidgetState};
use tiny_skia::{Color, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask,
    Gravity, InputFocus, MapState, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::render::PT_TO_PX;
use crate::telemetry::{
    analyze_wait_chain, get_process_affinity, set_process_affinity, ProcEntry, ProcessDetails,
    StartupItem, WaitChainNode,
};
use crate::theme_tm::TmPalette;

#[derive(Debug, Clone, PartialEq, Eq)]
enum AffHit {
    AllBox,
    CpuBox(usize),
    OkBtn,
    CancelBtn,
}

#[derive(Debug, Clone)]
pub(crate) struct RectHit<T> {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) w: i32,
    pub(crate) h: i32,
    pub(crate) tag: T,
}

impl<T: Clone> RectHit<T> {
    pub(crate) fn hit_at(hits: &[Self], x: i32, y: i32) -> Option<T> {
        hits.iter()
            .rev()
            .find(|r| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h)
            .map(|r| r.tag.clone())
    }
}

/// Blocking wait for the next X event inside a modal dialog loop that still
/// honours SIGTERM / SIGINT. `wait_for_event` restarts its read after the
/// handler runs (SA_RESTART), so a stop request used to hang until the user
/// closed the dialog. `poll()` is never restarted, and the 1 s timeout covers a
/// signal that lands between the flag check and the poll. Returns `None` on a
/// stop request or a broken connection; callers treat that as Cancel.
/// [`wait_modal_event`] that gives up after `ms`: `Ok(None)` then, `Err` when the dialog must end.
fn wait_modal_event_for(conn: &RustConnection, ms: i32) -> Result<Option<x11rb::protocol::Event>, ()> {
    use std::os::fd::AsRawFd;
    if crate::stop_requested() {
        return Err(());
    }
    match conn.poll_for_event() {
        Ok(Some(ev)) => return Ok(Some(ev)),
        Ok(None) => {}
        Err(_) => return Err(()),
    }
    conn.flush().map_err(|_| ())?;
    let mut pfd = libc::pollfd { fd: conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let r = unsafe { libc::poll(&mut pfd, 1, ms) };
    if r > 0 && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 && (pfd.revents & libc::POLLIN) == 0 {
        return Err(());
    }
    conn.poll_for_event().map_err(|_| ())
}

fn wait_modal_event(conn: &RustConnection) -> Option<x11rb::protocol::Event> {
    use std::os::fd::AsRawFd;
    loop {
        if crate::stop_requested() {
            return None;
        }
        match conn.poll_for_event() {
            Ok(Some(ev)) => return Some(ev),
            Ok(None) => {}
            Err(_) => return None,
        }
        if conn.flush().is_err() {
            return None;
        }
        let mut pfd = libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let r = unsafe { libc::poll(&mut pfd, 1, 1000) };
        if r > 0 && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 && (pfd.revents & libc::POLLIN) == 0 {
            return None;
        }
    }
}

fn pt_in(x: i32, y: i32, rx: i32, ry: i32, rw: i32, rh: i32) -> bool {
    x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

fn copy_clipboard(text: &str) {
    if text.is_empty() {
        return;
    }
    let payload = text.to_string();
    let _ = std::thread::Builder::new()
        .name("nfua-taskmgr-clip".into())
        .spawn(move || {
            if let Ok(mut child) = Command::new("xclip")
                .args(["-selection", "clipboard"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    use std::io::Write;
                    let _ = stdin.write_all(payload.as_bytes());
                }
                let _ = child.wait();
            }
        });
}

fn draw_checkbox(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    checked: bool,
    hovered: bool,
    pal: &TmPalette,
) {
    let sz = sz.max(10);
    let fill = if checked {
        pal.link
    } else if hovered {
        pal.hover
    } else {
        pal.field_bg
    };
    let border = if checked || hovered { pal.link } else { pal.btn_border };
    if pal.modern {
        let r = (sz / 4).max(2);
        nfua_common_rs::modern_ui::fill_rounded_rect(surf, x, y, sz, sz, r, fill);
        nfua_common_rs::modern_ui::stroke_rounded_rect(surf, x, y, sz, sz, r, 1, border);
    } else {
        surf.fill_rect(x, y, sz, sz, fill);
        surf.stroke_rect(x, y, sz, sz, 1, border);
    }
    if checked {
        let s = sz as f32;
        if let Some(mut pm) = Pixmap::new(sz as u32, sz as u32) {
            let mut pb = PathBuilder::new();
            pb.move_to(s * 0.22, s * 0.52);
            pb.line_to(s * 0.42, s * 0.72);
            pb.line_to(s * 0.78, s * 0.28);
            if let Some(path) = pb.finish() {
                let mut paint = Paint::default();
                paint.set_color(Color::from_rgba8(255, 255, 255, 255));
                paint.anti_alias = true;
                let stroke = Stroke {
                    width: (s * 0.145).max(1.8),
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Stroke::default()
                };
                pm.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
            }
            let src = pm.data();
            let bw = surf.width() as usize;
            let bh = surf.height() as usize;
            let dst = surf.pixels_mut();
            let sw = sz as usize;
            for py in 0..sw {
                let dy = y + py as i32;
                if dy < 0 || (dy as usize) >= bh {
                    continue;
                }
                for px in 0..sw {
                    let dx = x + px as i32;
                    if dx < 0 || (dx as usize) >= bw {
                        continue;
                    }
                    let si = (py * sw + px) * 4;
                    let a = src[si + 3] as u32;
                    if a == 0 {
                        continue;
                    }
                    let di = ((dy as usize) * bw + (dx as usize)) * 4;
                    if di + 2 < dst.len() {
                        let inv = 255 - a;
                        dst[di] = ((src[si + 2] as u32 * 255 + dst[di] as u32 * inv) / 255).min(255) as u8;
                        dst[di + 1] = ((src[si + 1] as u32 * 255 + dst[di + 1] as u32 * inv) / 255).min(255) as u8;
                        dst[di + 2] = ((src[si] as u32 * 255 + dst[di + 2] as u32 * inv) / 255).min(255) as u8;
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    primary: bool,
    hovered: bool,
    scale: f32,
    pal: &TmPalette,
) {
    let mut ink = pal.text;
    if pal.modern {
        let kind = if primary { ButtonKind::Primary } else { ButtonKind::Secondary };
        ink = widgets::draw_button(surf, x, y, w, h, &pal.tok, kind, WidgetState::hovered(hovered), scale);
    } else {
        let bg = if hovered { pal.btn_hover } else { pal.btn_bg };
        let bdr = if primary || hovered { pal.link } else { pal.btn_border };
        surf.fill_rect(x, y, w, h, bg);
        surf.stroke_rect(x, y, w, h, if primary { 2 } else { 1 }, bdr);
    }
    let (a, _, lh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let tw = text.measure_width(label, 9.0, scale * PT_TO_PX, FontRole::UiRegular);
    surf.draw_text(
        text,
        x + (w - tw) / 2,
        y + (h - lh) / 2 + a,
        x + w - 4,
        label,
        9.0,
        scale * PT_TO_PX,
        FontRole::UiRegular,
        ink,
    );
}

fn ellipsize(text: &mut TextEngine, s: &str, max_w: i32, pt: f32, scale: f32) -> String {
    if text.measure_width(s, pt, scale, FontRole::UiRegular) <= max_w {
        return s.to_string();
    }
    let mut out = String::new();
    for ch in s.chars() {
        let mut cand = out.clone();
        cand.push(ch);
        cand.push_str("...");
        if text.measure_width(&cand, pt, scale, FontRole::UiRegular) > max_w {
            break;
        }
        out.push(ch);
    }
    out.push_str("...");
    out
}

/// Word-wraps `s` to `max_w` pixels. `scale` must be the same factor the
/// text is drawn with (`scale * PT_TO_PX`), otherwise lines overflow and get
/// clipped. Breaks at spaces; a single word wider than the line is split.
fn wrap_lines(text: &mut TextEngine, s: &str, max_w: i32, pt: f32, scale: f32) -> Vec<String> {
    wrap_lines_with(s, max_w, |t| text.measure_width(t, pt, scale, FontRole::UiRegular))
}

fn wrap_lines_with(s: &str, max_w: i32, mut measure: impl FnMut(&str) -> i32) -> Vec<String> {
    if s.is_empty() {
        return vec![String::new()];
    }
    let mut lines = Vec::new();
    for para in s.split('\n') {
        let mut cur = String::new();
        for word in para.split(' ') {
            let cand = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
            if measure(&cand) <= max_w {
                cur = cand;
                continue;
            }
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            // The word alone may still be too wide: split it by characters.
            for ch in word.chars() {
                let mut c2 = cur.clone();
                c2.push(ch);
                if !cur.is_empty() && measure(&c2) > max_w {
                    lines.push(std::mem::take(&mut cur));
                    cur.push(ch);
                } else {
                    cur = c2;
                }
            }
        }
        lines.push(cur);
    }
    lines
}

struct DialogAtoms {
    wm_protocols: Atom,
    wm_delete: Atom,
    net_wm_name: Atom,
    utf8_string: Atom,
    net_wm_window_type: Atom,
    net_wm_window_type_dialog: Atom,
}

impl DialogAtoms {
    fn intern(conn: &RustConnection) -> Option<Self> {
        let a = |name: &[u8]| -> Option<Atom> {
            conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom)
        };
        Some(Self {
            wm_protocols: a(b"WM_PROTOCOLS")?,
            wm_delete: a(b"WM_DELETE_WINDOW")?,
            net_wm_name: a(b"_NET_WM_NAME")?,
            utf8_string: a(b"UTF8_STRING")?,
            net_wm_window_type: a(b"_NET_WM_WINDOW_TYPE")?,
            net_wm_window_type_dialog: a(b"_NET_WM_WINDOW_TYPE_DIALOG")?,
        })
    }
}

fn create_modal_window(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    title: &str,
    w: u32,
    h: u32,
    atoms: &DialogAtoms,
) -> Option<(Window, u32, u8)> {
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let sw = screen.width_in_pixels as i32;
    let sh = screen.height_in_pixels as i32;

    // Center over parent window when available, clamped to screen
    let (mut wx, mut wy) = ((sw - w as i32) / 2, (sh - h as i32) / 2);
    if let (Ok(gc), Ok(tc)) = (
        conn.get_geometry(parent),
        conn.translate_coordinates(parent, root, 0, 0),
    ) {
        if let (Ok(gr), Ok(tr)) = (gc.reply(), tc.reply()) {
            wx = tr.dst_x as i32 + (gr.width as i32 - w as i32) / 2;
            wy = tr.dst_y as i32 + (gr.height as i32 - h as i32) / 2;
        }
    }
    wx = wx.clamp(0, (sw - w as i32).max(0));
    wy = wy.clamp(0, (sh - h as i32).max(0));

    let win = conn.generate_id().ok()?;
    let gc = conn.generate_id().ok()?;
    conn.create_window(
        depth,
        win,
        root,
        wx as i16,
        wy as i16,
        w as u16,
        h as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .background_pixmap(x11rb::NONE)
            .bit_gravity(Gravity::NORTH_WEST)
            .event_mask(modal_event_mask()),
    )
    .ok()?;
    conn.create_gc(gc, win, &CreateGCAux::new()).ok()?;

    let _ = conn.change_property8(PropMode::REPLACE, win, AtomEnum::WM_NAME, AtomEnum::STRING, title.as_bytes());
    let _ = conn.change_property8(PropMode::REPLACE, win, atoms.net_wm_name, atoms.utf8_string, title.as_bytes());
    let _ = conn.change_property8(PropMode::REPLACE, win, AtomEnum::WM_CLASS, AtomEnum::STRING, b"nfua-taskmgr\0nfua-taskmgr\0");
    let _ = conn.change_property32(PropMode::REPLACE, win, atoms.wm_protocols, AtomEnum::ATOM, &[atoms.wm_delete]);
    let _ = conn.change_property32(PropMode::REPLACE, win, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[parent]);
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_window_type,
        AtomEnum::ATOM,
        &[atoms.net_wm_window_type_dialog],
    );
    // WM_NORMAL_HINTS with USPosition | PPosition | USSize | PSize | PWinGravity (NorthWest)
    let mut hints = [0u32; 18];
    hints[0] = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 9);
    hints[1] = wx as u32;
    hints[2] = wy as u32;
    hints[3] = w;
    hints[4] = h;
    hints[17] = 1; // NorthWestGravity
    let _ = conn.change_property32(PropMode::REPLACE, win, AtomEnum::WM_NORMAL_HINTS, AtomEnum::WM_SIZE_HINTS, &hints);

    let _ = conn.map_window(win);
    let _ = conn.configure_window(
        win,
        &ConfigureWindowAux::new()
            .x(wx)
            .y(wy)
            .width(w)
            .height(h)
            .stack_mode(StackMode::ABOVE),
    );
    let _ = conn.flush();
    focus_when_viewable(conn, win);
    Some((win, gc, depth))
}

/// Events every modal dialog listens to. `BUTTON_RELEASE` is required: the
/// confirm / notice / Run new task dialogs act on button release, and X only
/// delivers a release to a client that selected it.
fn modal_event_mask() -> EventMask {
    EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
}

/// Give the freshly mapped dialog the keyboard focus (Return / Escape /
/// typing in Run new task) instead of leaving it on the main window. Waits
/// briefly for the window manager to map it; focus reverts to the window
/// under the pointer (normally the main window) when the dialog closes.
fn focus_when_viewable(conn: &RustConnection, win: Window) {
    for _ in 0..40 {
        let viewable = conn
            .get_window_attributes(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|a| a.map_state == MapState::VIEWABLE);
        if viewable {
            let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
            let _ = conn.flush();
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------------------
// 1. Processor Affinity Dialog
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_affinity_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    proc_name: &str,
    checked: &[bool],
    scroll_row: usize,
    error_msg: Option<&str>,
    hover_xy: (i32, i32),
    scale: f32,
    pal: &TmPalette,
) -> Vec<RectHit<AffHit>> {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let mut hits = Vec::with_capacity(checked.len() + 8);
    surf.fill_rect(0, 0, pw, ph, pal.bg);

    let pad = s(16);
    let (a, _, lh) = text.line_metrics(9.2, scale * PT_TO_PX, FontRole::UiRegular);
    let mut y = pad;

    let prompt = crate::memtools::tr_with(crate::memtools::Str::AffinityPrompt, &[("name", proc_name)]);
    let prompt_ell = ellipsize(text, &prompt, pw - pad * 2, 9.2, scale * PT_TO_PX);
    surf.draw_text(text, pad, y + a, pw - pad, &prompt_ell, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
    y += lh + s(12);

    // Master `<All Processors>` checkbox
    let all_on = !checked.is_empty() && checked.iter().all(|&b| b);
    let box_sz = s(15).max(12);
    let row_h = s(24);
    let all_w = pw - pad * 2;
    let all_hov = pt_in(hover_xy.0, hover_xy.1, pad, y, all_w, row_h);
    draw_checkbox(surf, pad, y + (row_h - box_sz) / 2, box_sz, all_on, all_hov, pal);
    surf.draw_text(
        text,
        pad + box_sz + s(8),
        y + (row_h - lh) / 2 + a,
        pw - pad,
        i18n::tr("<All Processors>"),
        9.2,
        scale * PT_TO_PX,
        FontRole::UiRegular,
        pal.text,
    );
    hits.push(RectHit { x: pad, y, w: all_w, h: row_h, tag: AffHit::AllBox });
    y += row_h + s(6);
    surf.fill_rect(pad, y, pw - pad * 2, 1, pal.line);
    y += s(8);

    // 4-column column-major CPU grid matching C++ `actions.cpp:305`!
    let n = checked.len();
    let cols = 4usize.min(n.max(1));
    let total_rows = n.div_ceil(cols);
    let err_h = if error_msg.is_some() { s(26) } else { 0 };
    let foot_h = s(44);
    let grid_h = (ph - y - foot_h - err_h - s(8)).max(row_h);
    let vis_rows = (grid_h / row_h).max(1) as usize;
    let clamped_scroll = scroll_row.min(total_rows.saturating_sub(vis_rows));
    let col_w = ((pw - pad * 2) / cols as i32).max(s(96));
    let (ca, _, clh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);

    for (i, &is_chk) in checked.iter().enumerate().take(n) {
        let r = i % total_rows;
        let c = i / total_rows;
        if r < clamped_scroll || r >= clamped_scroll + vis_rows {
            continue;
        }
        let vis_r = r - clamped_scroll;
        let cx = pad + (c as i32) * col_w;
        let cy = y + (vis_r as i32) * row_h;
        let hov = pt_in(hover_xy.0, hover_xy.1, cx, cy, col_w - s(4), row_h);
        draw_checkbox(surf, cx, cy + (row_h - box_sz) / 2, box_sz, is_chk, hov, pal);
        let lbl = format!("CPU {i}");
        surf.draw_text(
            text,
            cx + box_sz + s(8),
            cy + (row_h - clh) / 2 + ca,
            cx + col_w - s(4),
            &lbl,
            9.0,
            scale * PT_TO_PX,
            FontRole::UiRegular,
            pal.text,
        );
        hits.push(RectHit {
            x: cx,
            y: cy,
            w: col_w - s(4),
            h: row_h,
            tag: AffHit::CpuBox(i),
        });
    }

    // Optional error banner
    if let Some(err) = error_msg {
        let ey = ph - foot_h - err_h - s(2);
        let bg = if pal.light { (0xfd, 0xe7, 0xe9) } else { (0x44, 0x1d, 0x20) };
        let fg = if pal.light { (0xa4, 0x26, 0x2c) } else { (0xff, 0x99, 0xa4) };
        surf.fill_rect(pad, ey, pw - pad * 2, err_h - s(2), bg);
        surf.stroke_rect(pad, ey, pw - pad * 2, err_h - s(2), 1, fg);
        let err_ell = ellipsize(text, err, pw - pad * 2 - s(14), 8.6, scale * PT_TO_PX);
        let (ea, _, elh) = text.line_metrics(8.6, scale * PT_TO_PX, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad + s(7),
            ey + (err_h - s(2) - elh) / 2 + ea,
            pw - pad - s(4),
            &err_ell,
            8.6,
            scale * PT_TO_PX,
            FontRole::UiRegular,
            fg,
        );
    }

    // Bottom button bar
    let fy = ph - foot_h;
    surf.fill_rect(0, fy, pw, foot_h, pal.panel);
    surf.fill_rect(0, fy, pw, 1, pal.line);
    let ok_lbl = t(MsgKey::Ok);
    let ca_lbl = t(MsgKey::Cancel);
    let bw = s(84)
        .max(text.measure_width(ok_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24))
        .max(text.measure_width(ca_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24))
        .min((pw - pad * 2 - s(10)) / 2);
    let bh = s(26);
    let by = fy + (foot_h - bh) / 2;
    let cancel_x = pw - pad - bw;
    let ok_x = cancel_x - s(10) - bw;
    let ok_hov = pt_in(hover_xy.0, hover_xy.1, ok_x, by, bw, bh);
    let cancel_hov = pt_in(hover_xy.0, hover_xy.1, cancel_x, by, bw, bh);
    draw_button(surf, text, ok_x, by, bw, bh, ok_lbl, true, ok_hov, scale, pal);
    draw_button(surf, text, cancel_x, by, bw, bh, ca_lbl, false, cancel_hov, scale, pal);
    hits.push(RectHit { x: ok_x, y: by, w: bw, h: bh, tag: AffHit::OkBtn });
    hits.push(RectHit { x: cancel_x, y: by, w: bw, h: bh, tag: AffHit::CancelBtn });
    hits
}

pub fn affinity_dialog_logical_size(ncpus: usize) -> (i32, i32) {
    let cols = 4usize.min(ncpus.max(1));
    let rows = ncpus.div_ceil(cols).clamp(1, 10);
    let w = (cols as i32 * 112 + 48).clamp(440, 560);
    let h = 136 + rows as i32 * 24 + 28;
    (w, h)
}

#[allow(clippy::too_many_arguments)]
pub fn show_affinity_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    pkeys: &PhysicalKeys,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    pid: u32,
    proc_name: &str,
    logical_cpus: usize,
    mut on_parent_expose: impl FnMut(),
) {
    let ncpus = logical_cpus.max(1);
    let cur = get_process_affinity(pid).unwrap_or_else(|| (0..ncpus).collect());
    let mut checked = vec![false; ncpus];
    for c in cur {
        if c < ncpus {
            checked[c] = true;
        }
    }
    let (lw, lh) = affinity_dialog_logical_size(ncpus);
    let w = ((lw as f32) * scale).round() as u32;
    let h = ((lh as f32) * scale).round() as u32;
    let Some(atoms) = DialogAtoms::intern(conn) else { return };
    let Some((win, gc, depth)) = create_modal_window(conn, screen_num, parent, i18n::tr("Processor affinity"), w, h, &atoms) else {
        return;
    };

    let pal = TmPalette::current(light);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let mut hover_xy = (-1, -1);
    let mut scroll_row = 0usize;
    let mut error_msg: Option<String> = None;
    let mut hits = render_affinity_frame(&mut surf, text, proc_name, &checked, scroll_row, error_msg.as_deref(), hover_xy, scale, &pal);
    let _ = surf.present(conn, win, gc, depth);
    let _ = conn.flush();

    let cols = 4usize.min(ncpus.max(1));
    let total_rows = ncpus.div_ceil(cols);

    while let Some(ev) = wait_modal_event(conn) {
        let mut dirty = false;
        match ev {
            Event::Expose(e) => {
                if e.window == parent {
                    on_parent_expose();
                } else if e.window == win {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                }
            }
            Event::ClientMessage(e) => {
                if e.window == win
                    && e.type_ == atoms.wm_protocols
                    && e.data.as_data32()[0] == atoms.wm_delete
                {
                    break;
                }
            }
            Event::MotionNotify(e) if e.event == win => {
                hover_xy = (e.event_x as i32, e.event_y as i32);
                dirty = true;
            }
            Event::LeaveNotify(e) if e.event == win => {
                hover_xy = (-1, -1);
                dirty = true;
            }
            Event::KeyPress(e) if e.event == win => {
                let shift = (u16::from(e.state) & 1) != 0;
                let ks = pkeys.shifted_keysym(e.detail, shift);
                if ks == XK_ESCAPE {
                    break;
                } else if ks == XK_RETURN {
                    let chosen: Vec<usize> = checked
                        .iter()
                        .enumerate()
                        .filter_map(|(i, &on)| on.then_some(i))
                        .collect();
                    match set_process_affinity(pid, &chosen) {
                        Ok(()) => break,
                        Err(msg) => {
                            error_msg = Some(msg);
                            dirty = true;
                        }
                    }
                }
            }
            Event::ButtonPress(e) if e.event == win => {
                if e.detail == 4 {
                    scroll_row = scroll_row.saturating_sub(1);
                    dirty = true;
                } else if e.detail == 5 {
                    let max_sc = total_rows.saturating_sub(8);
                    scroll_row = (scroll_row + 1).min(max_sc);
                    dirty = true;
                } else if e.detail == 1 {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    if let Some(tag) = RectHit::hit_at(&hits, mx, my) {
                        match tag {
                            AffHit::AllBox => {
                                let all_on = checked.iter().all(|&b| b);
                                checked.fill(!all_on);
                                error_msg = None;
                                dirty = true;
                            }
                            AffHit::CpuBox(idx) => {
                                if let Some(b) = checked.get_mut(idx) {
                                    *b = !*b;
                                }
                                error_msg = None;
                                dirty = true;
                            }
                            AffHit::CancelBtn => break,
                            AffHit::OkBtn => {
                                let chosen: Vec<usize> = checked
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(i, &on)| on.then_some(i))
                                    .collect();
                                match set_process_affinity(pid, &chosen) {
                                    Ok(()) => break,
                                    Err(msg) => {
                                        error_msg = Some(msg);
                                        dirty = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if dirty {
            hits = render_affinity_frame(
                &mut surf,
                text,
                proc_name,
                &checked,
                scroll_row,
                error_msg.as_deref(),
                hover_xy,
                scale,
                &pal,
            );
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        }
    }

    surf.release(conn);
    let _ = conn.unmap_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
    shm_surface::trim_heap();
}

/// Render `Processor affinity` dialog directly to PNG (for deterministic automated tests & proofs).
#[allow(clippy::too_many_arguments)]
pub fn save_affinity_dialog_png(
    conn: &RustConnection,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    pid: u32,
    proc_name: &str,
    logical_cpus: usize,
    out_path: &Path,
) -> bool {
    let ncpus = logical_cpus.max(1);
    let cur = get_process_affinity(pid).unwrap_or_else(|| (0..ncpus).collect());
    let mut checked = vec![false; ncpus];
    for c in cur {
        if c < ncpus {
            checked[c] = true;
        }
    }
    let (lw, lh) = affinity_dialog_logical_size(ncpus);
    let w = ((lw as f32) * scale).round() as u32;
    let h = ((lh as f32) * scale).round() as u32;
    let pal = TmPalette::current(light);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let _ = render_affinity_frame(&mut surf, text, proc_name, &checked, 0, None, (-1, -1), scale, &pal);
    let ok = surf.save_png(out_path).is_ok();
    surf.release(conn);
    ok
}

// ---------------------------------------------------------------------------
// 2. Process Properties Dialog (General + Environment tabs)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum PropHit {
    TabGeneral,
    TabEnv,
    CopyBtn,
    CloseBtn,
}

#[allow(clippy::too_many_arguments)]
fn render_properties_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    info: &ProcessDetails,
    active_tab: usize,
    env_scroll: &mut usize,
    copied_notice: bool,
    hover_xy: (i32, i32),
    scale: f32,
    pal: &TmPalette,
) -> Vec<RectHit<PropHit>> {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let mut hits = Vec::with_capacity(8);
    surf.fill_rect(0, 0, pw, ph, pal.bg);

    let pad = s(14);
    let tab_y = s(10);
    let tab_h = s(28);
    let b1 = (scale.round() as i32).max(1);
    let (ta, _, tlh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);

    // Tab strip (`General` | `Environment`)
    surf.fill_rect(pad, tab_y + tab_h - b1, pw - pad * 2, b1, pal.border);
    let mut tx = pad;
    for (idx, (lbl, tag)) in [
        (i18n::tr("General"), PropHit::TabGeneral),
        (i18n::tr("Environment"), PropHit::TabEnv),
    ]
    .into_iter()
    .enumerate()
    {
        let tw = text.measure_width(lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24);
        let act = active_tab == idx;
        let hov = !act && pt_in(hover_xy.0, hover_xy.1, tx, tab_y, tw, tab_h);
        if act {
            surf.fill_rect(tx, tab_y, tw, tab_h, pal.tab_sel);
            surf.fill_rect(tx, tab_y, tw, b1, pal.border);
            surf.fill_rect(tx, tab_y, b1, tab_h, pal.border);
            surf.fill_rect(tx + tw - b1, tab_y, b1, tab_h, pal.border);
            surf.fill_rect(tx + b1, tab_y + tab_h - b1, (tw - 2 * b1).max(1), b1, pal.tab_sel);
        } else if hov {
            surf.fill_rect(tx, tab_y, tw, tab_h - b1, pal.hover_soft);
        }
        surf.draw_text(
            text,
            tx + s(12),
            tab_y + (tab_h - tlh) / 2 + ta,
            tx + tw - s(4),
            lbl,
            9.0,
            scale * PT_TO_PX,
            FontRole::UiRegular,
            pal.text,
        );
        hits.push(RectHit { x: tx, y: tab_y, w: tw, h: tab_h, tag });
        tx += tw + s(2);
    }

    let foot_h = s(46);
    let body_y = tab_y + tab_h;
    let body_h = (ph - body_y - foot_h - s(10)).max(s(80));
    surf.fill_rect(pad, body_y, pw - pad * 2, body_h, pal.tab_sel);
    pal.frame_box(surf, pad, body_y, pw - pad * 2, body_h, 1, pal.border, scale);

    let inner_x = pad + s(14);
    let inner_w = (pw - pad * 2 - s(28)).max(s(120));
    let (ra, _, rlh) = text.line_metrics(8.9, scale * PT_TO_PX, FontRole::UiRegular);

    if active_tab == 0 {
        // General tab matching C++ `actions.cpp:388–412`
        let prio_val = if let Some((base, tail)) = info.priority.split_once(" (") {
            format!("{} ({tail}", i18n::tr_dyn(base))
        } else {
            i18n::tr_dyn(&info.priority).into_owned()
        };
        let pid_key = format!("{}:", i18n::tr("PID"));
        let mut rows: Vec<(String, String)> = vec![
            (i18n::tr("Name:").into(), i18n::tr_dyn(&info.display_name).into_owned()),
            (i18n::tr("Process name:").into(), info.comm.clone()),
            (i18n::tr("Type:").into(), i18n::tr_dyn(&info.kind).into_owned()),
            (i18n::tr("Location:").into(), i18n::tr_dyn(&info.exe_path).into_owned()),
        ];
        if let Some(ref sz) = info.bin_size {
            rows.push((i18n::tr("Size:").into(), sz.clone()));
        }
        if let Some(ref mt) = info.bin_mtime {
            rows.push((i18n::tr("Modified:").into(), mt.clone()));
        }
        rows.extend([
            (pid_key, info.pid.to_string()),
            (i18n::tr("Parent:").into(), info.parent_label.clone()),
            (i18n::tr("User:").into(), info.user.clone()),
            (i18n::tr("State:").into(), i18n::tr_dyn(&info.state).into_owned()),
            (i18n::tr("Started:").into(), i18n::tr_dyn(&info.started).into_owned()),
            (i18n::tr("CPU time:").into(), info.cpu_time.clone()),
            (i18n::tr("Memory:").into(), info.mem_summary.clone()),
            (i18n::tr("Threads:").into(), info.threads.to_string()),
            (i18n::tr("Handles:").into(), i18n::tr_dyn(&info.handles).into_owned()),
            (i18n::tr("Priority:").into(), prio_val),
            (i18n::tr("Affinity:").into(), i18n::tr_dyn(&info.affinity).into_owned()),
            (i18n::tr("Folder:").into(), i18n::tr_dyn(&info.cwd).into_owned()),
            (i18n::tr("Service / unit:").into(), i18n::tr_dyn(&info.unit).into_owned()),
        ]);

        let cmd_lbl = i18n::tr("Command line:");
        let cmd_lbl_w = text.measure_width(cmd_lbl, 8.9, scale * PT_TO_PX, FontRole::UiRegular);
        let max_kw = rows
            .iter()
            .map(|(k, _)| text.measure_width(k, 8.9, scale * PT_TO_PX, FontRole::UiRegular))
            .max()
            .unwrap_or(0)
            .max(cmd_lbl_w);
        let key_w = (max_kw + s(8)).max(s(104)).min(inner_w / 2);
        let val_x = inner_x + key_w + s(8);
        let val_w = (inner_w - key_w - s(8)).max(s(100));

        let row_h = (rlh + s(4)).max(s(20));
        let mut y = body_y + s(12);
        let cmd_box_h = s(68);
        let max_rows_y = body_y + body_h - cmd_box_h - s(16);
        for (k, v) in rows {
            if y + row_h > max_rows_y {
                break;
            }
            surf.draw_text(text, inner_x, y + ra, val_x - s(4), &k, 8.9, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            let v_ell = ellipsize(text, &v, val_w, 8.9, scale * PT_TO_PX);
            surf.draw_text(text, val_x, y + ra, val_x + val_w, &v_ell, 8.9, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            y += row_h;
        }

        // Command line bordered read-only box
        let cy = (y + s(4)).min(max_rows_y + s(4));
        let ch = (body_y + body_h - cy - s(10)).max(s(42));
        surf.draw_text(text, inner_x, cy + s(4) + ra, val_x - s(4), cmd_lbl, 8.9, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
        surf.fill_rect(val_x, cy, val_w, ch, pal.field_bg);
        surf.stroke_rect(val_x, cy, val_w, ch, 1, pal.border);
        let wrapped = wrap_lines(text, &info.cmdline, val_w - s(12), 8.6, scale * PT_TO_PX);
        let (ca, _, clh) = text.line_metrics(8.6, scale * PT_TO_PX, FontRole::UiRegular);
        let mut ly = cy + s(5);
        for ln in wrapped {
            if ly + clh > cy + ch - s(4) {
                break;
            }
            surf.draw_text(text, val_x + s(6), ly + ca, val_x + val_w - s(4), &ln, 8.6, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            ly += clh + s(2);
        }
    } else {
        // Environment tab
        let box_x = inner_x;
        let box_y = body_y + s(12);
        let box_w = inner_w;
        let box_h = (body_h - s(24)).max(s(40));
        surf.fill_rect(box_x, box_y, box_w, box_h, pal.field_bg);
        surf.stroke_rect(box_x, box_y, box_w, box_h, 1, pal.border);
        let (ea, _, elh) = text.line_metrics(8.6, scale * PT_TO_PX, FontRole::UiRegular);
        let row_h = (elh + s(3)).max(s(18));
        if info.environ.is_empty() {
            surf.draw_text(
                text,
                box_x + s(10),
                box_y + s(12) + ea,
                box_x + box_w - s(8),
                i18n::tr("The environment of this process is not available."),
                8.8,
                scale * PT_TO_PX,
                FontRole::UiRegular,
                pal.grey,
            );
        } else {
            let vis = ((box_h - s(12)) / row_h).max(1) as usize;
            // Clamp the caller's offset too, so wheel-down past the end does
            // not build up invisible scroll that wheel-up must first undo.
            let start = (*env_scroll).min(info.environ.len().saturating_sub(vis));
            *env_scroll = start;
            for (slot, line) in info.environ.iter().skip(start).take(vis).enumerate() {
                let ly = box_y + s(6) + (slot as i32) * row_h;
                let ell = ellipsize(text, line, box_w - s(16), 8.6, scale * PT_TO_PX);
                surf.draw_text(
                    text,
                    box_x + s(8),
                    ly + ea,
                    box_x + box_w - s(8),
                    &ell,
                    8.6,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        }
    }

    // Bottom button bar (`Copy` + `OK`)
    let fy = ph - foot_h;
    surf.fill_rect(0, fy, pw, foot_h, pal.panel);
    surf.fill_rect(0, fy, pw, 1, pal.line);
    let ok_lbl = t(MsgKey::Ok);
    let bw = s(86).max(text.measure_width(ok_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24));
    let bh = s(26);
    let by = fy + (foot_h - bh) / 2;
    let ok_x = pw - pad - bw;
    let copy_lbl = if copied_notice { i18n::tr("Copied") } else { t(MsgKey::Copy) };
    let copy_w = s(96)
        .max(text.measure_width(copy_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24))
        .min((ok_x - pad - s(10)).max(s(64)));
    let copy_x = pad;
    let copy_hov = pt_in(hover_xy.0, hover_xy.1, copy_x, by, copy_w, bh);
    let ok_hov = pt_in(hover_xy.0, hover_xy.1, ok_x, by, bw, bh);
    draw_button(surf, text, copy_x, by, copy_w, bh, copy_lbl, false, copy_hov, scale, pal);
    draw_button(surf, text, ok_x, by, bw, bh, ok_lbl, true, ok_hov, scale, pal);
    hits.push(RectHit { x: copy_x, y: by, w: copy_w, h: bh, tag: PropHit::CopyBtn });
    hits.push(RectHit { x: ok_x, y: by, w: bw, h: bh, tag: PropHit::CloseBtn });
    hits
}

fn format_properties_clipboard(info: &ProcessDetails, active_tab: usize) -> String {
    if active_tab == 1 {
        return info.environ.join("\n");
    }
    let prio_val = if let Some((base, tail)) = info.priority.split_once(" (") {
        format!("{} ({tail}", i18n::tr_dyn(base))
    } else {
        i18n::tr_dyn(&info.priority).into_owned()
    };
    let mut out = format!(
        "{} {}\n{} {}\n{} {}\n{} {}\n",
        i18n::tr("Name:"),
        i18n::tr_dyn(&info.display_name),
        i18n::tr("Process name:"),
        info.comm,
        i18n::tr("Type:"),
        i18n::tr_dyn(&info.kind),
        i18n::tr("Location:"),
        i18n::tr_dyn(&info.exe_path),
    );
    if let Some(ref sz) = info.bin_size {
        out.push_str(&format!("{} {sz}\n", i18n::tr("Size:")));
    }
    if let Some(ref mt) = info.bin_mtime {
        out.push_str(&format!("{} {mt}\n", i18n::tr("Modified:")));
    }
    out.push_str(&format!(
        "{}: {}\n{} {}\n{} {}\n{} {}\n{} {}\n{} {}\n{} {}\n{} {}\n{} {}\n{} {}\n{} {}\n{} {}\n{} {}\n{} {}\n",
        i18n::tr("PID"),
        info.pid,
        i18n::tr("Parent:"),
        info.parent_label,
        i18n::tr("User:"),
        info.user,
        i18n::tr("State:"),
        i18n::tr_dyn(&info.state),
        i18n::tr("Started:"),
        i18n::tr_dyn(&info.started),
        i18n::tr("CPU time:"),
        info.cpu_time,
        i18n::tr("Memory:"),
        info.mem_summary,
        i18n::tr("Threads:"),
        info.threads,
        i18n::tr("Handles:"),
        i18n::tr_dyn(&info.handles),
        i18n::tr("Priority:"),
        prio_val,
        i18n::tr("Affinity:"),
        i18n::tr_dyn(&info.affinity),
        i18n::tr("Folder:"),
        i18n::tr_dyn(&info.cwd),
        i18n::tr("Service / unit:"),
        i18n::tr_dyn(&info.unit),
        i18n::tr("Command line:"),
        info.cmdline
    ));
    out
}

#[allow(clippy::too_many_arguments)]
pub fn show_properties_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    pkeys: &PhysicalKeys,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    info: &ProcessDetails,
    mut on_parent_expose: impl FnMut(),
) {
    let w = (540.0 * scale).round() as u32;
    let h = (610.0 * scale).round() as u32;
    let title = format!("{} - {}", i18n::tr_dyn(&info.display_name), i18n::tr("Properties"));
    let Some(atoms) = DialogAtoms::intern(conn) else { return };
    let Some((win, gc, depth)) = create_modal_window(conn, screen_num, parent, &title, w, h, &atoms) else {
        return;
    };

    let pal = TmPalette::current(light);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let mut active_tab = 0usize;
    let mut env_scroll = 0usize;
    let mut copied_notice = false;
    let mut hover_xy = (-1, -1);
    let mut hits = render_properties_frame(&mut surf, text, info, active_tab, &mut env_scroll, copied_notice, hover_xy, scale, &pal);
    let _ = surf.present(conn, win, gc, depth);
    let _ = conn.flush();

    while let Some(ev) = wait_modal_event(conn) {
        let mut dirty = false;
        match ev {
            Event::Expose(e) => {
                if e.window == parent {
                    on_parent_expose();
                } else if e.window == win {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                }
            }
            Event::ClientMessage(e) => {
                if e.window == win
                    && e.type_ == atoms.wm_protocols
                    && e.data.as_data32()[0] == atoms.wm_delete
                {
                    break;
                }
            }
            Event::MotionNotify(e) if e.event == win => {
                hover_xy = (e.event_x as i32, e.event_y as i32);
                dirty = true;
            }
            Event::LeaveNotify(e) if e.event == win => {
                hover_xy = (-1, -1);
                dirty = true;
            }
            Event::KeyPress(e) if e.event == win => {
                let shift = (u16::from(e.state) & 1) != 0;
                let ks = pkeys.shifted_keysym(e.detail, shift);
                if ks == XK_ESCAPE || ks == XK_RETURN {
                    break;
                }
            }
            Event::ButtonPress(e) if e.event == win => {
                if e.detail == 4 && active_tab == 1 {
                    env_scroll = env_scroll.saturating_sub(3);
                    dirty = true;
                } else if e.detail == 5 && active_tab == 1 {
                    env_scroll = env_scroll.saturating_add(3).min(info.environ.len().saturating_sub(1));
                    dirty = true;
                } else if e.detail == 1 {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    if let Some(tag) = RectHit::hit_at(&hits, mx, my) {
                        match tag {
                            PropHit::TabGeneral => {
                                active_tab = 0;
                                copied_notice = false;
                                dirty = true;
                            }
                            PropHit::TabEnv => {
                                active_tab = 1;
                                copied_notice = false;
                                dirty = true;
                            }
                            PropHit::CopyBtn => {
                                copy_clipboard(&format_properties_clipboard(info, active_tab));
                                copied_notice = true;
                                dirty = true;
                            }
                            PropHit::CloseBtn => break,
                        }
                    }
                }
            }
            _ => {}
        }
        if dirty {
            hits = render_properties_frame(
                &mut surf,
                text,
                info,
                active_tab,
                &mut env_scroll,
                copied_notice,
                hover_xy,
                scale,
                &pal,
            );
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        }
    }

    surf.release(conn);
    let _ = conn.unmap_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
    shm_surface::trim_heap();
}

/// Render `<name> Properties` dialog directly to PNG (for deterministic automated tests & proofs).
pub fn save_properties_dialog_png(
    conn: &RustConnection,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    info: &ProcessDetails,
    out_path: &Path,
) -> bool {
    let w = (540.0 * scale).round() as u32;
    let h = (610.0 * scale).round() as u32;
    let pal = TmPalette::current(light);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let _ = render_properties_frame(&mut surf, text, info, 0, &mut 0, false, (-1, -1), scale, &pal);
    let ok = surf.save_png(out_path).is_ok();
    surf.release(conn);
    ok
}

// ---------------------------------------------------------------------------
// 3. Confirmation & Notice Modals (`confirm_end_task`, `Sign out`, errors)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_confirm_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pkeys: &PhysicalKeys,
    scale: f32,
    light: bool,
    title: &str,
    heading: &str,
    body: &str,
    confirm_label: &str,
    danger: bool,
    mut on_parent_expose: impl FnMut(),
) -> bool {
    let Some(atoms) = DialogAtoms::intern(conn) else {
        return false;
    };
    let pal = TmPalette::current(light);
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let w = s(440) as u32;
    let pad = s(16);
    let body_lines = wrap_lines(text, body, w as i32 - pad * 2, 9.0, scale * PT_TO_PX);
    let (_, _, lh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let h = (pad * 2 + s(32) + body_lines.len() as i32 * (lh + s(3)) + s(50))
        .clamp(s(165), s(360)) as u32;

    let Some((win, gc, depth)) = create_modal_window(conn, screen_num, parent, title, w, h, &atoms) else {
        return false;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);

    let ca_lbl = t(MsgKey::Cancel);
    let btn_w = s(106)
        .max(text.measure_width(confirm_label, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24))
        .max(text.measure_width(ca_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24))
        .min((w as i32 - pad * 2 - s(8)) / 2);
    let btn_h = s(28);
    let btn_y = h as i32 - pad - btn_h;
    let cancel_x = w as i32 - pad - btn_w;
    let ok_x = cancel_x - s(8) - btn_w;
    let mut hover_xy = (-1i32, -1i32);
    // Focus starts on Cancel (1) when danger is true, Confirm (0) otherwise.
    let mut focused_btn: u8 = if danger { 1 } else { 0 };
    let mut pressed_btn: Option<u8> = None;

    let hit_btn = |x: i32, y: i32| -> Option<u8> {
        if pt_in(x, y, ok_x, btn_y, btn_w, btn_h) {
            Some(0)
        } else if pt_in(x, y, cancel_x, btn_y, btn_w, btn_h) {
            Some(1)
        } else {
            None
        }
    };

    let paint = |surf: &mut ShmSurface, text: &mut TextEngine, hxy: (i32, i32), foc: u8, prs: Option<u8>| {
        surf.clear(pal.bg);
        if danger {
            surf.fill_rect(0, 0, w as i32, s(4), (0xd8, 0x3b, 0x3b));
        }
        let (ha, _, _) = text.line_metrics(10.5, scale * PT_TO_PX, FontRole::UiBold);
        let h_col = if danger { (0xe6, 0x4b, 0x4b) } else { pal.text };
        surf.draw_text(
            text,
            pad,
            pad + s(4) + ha,
            w as i32 - pad,
            heading,
            10.5,
            scale * PT_TO_PX,
            FontRole::UiBold,
            h_col,
        );
        let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
        let mut cy = pad + s(34);
        for ln in &body_lines {
            surf.draw_text(
                text,
                pad,
                cy + la,
                w as i32 - pad,
                ln,
                9.0,
                scale * PT_TO_PX,
                FontRole::UiRegular,
                pal.dim,
            );
            cy += llh + s(3);
        }
        surf.fill_rect(0, btn_y - s(10), w as i32, 1, pal.line);
        let ok_hov = pt_in(hxy.0, hxy.1, ok_x, btn_y, btn_w, btn_h);
        let ca_hov = pt_in(hxy.0, hxy.1, cancel_x, btn_y, btn_w, btn_h);
        let ok_primary = foc == 0;
        let ca_primary = foc == 1;
        draw_button(
            surf,
            text,
            ok_x,
            btn_y,
            btn_w,
            btn_h,
            confirm_label,
            ok_primary,
            ok_hov || prs == Some(0),
            scale,
            &pal,
        );
        draw_button(
            surf,
            text,
            cancel_x,
            btn_y,
            btn_w,
            btn_h,
            t(MsgKey::Cancel),
            ca_primary,
            ca_hov || prs == Some(1),
            scale,
            &pal,
        );
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };

    paint(&mut surf, text, hover_xy, focused_btn, pressed_btn);
    let _ = conn.map_window(win);
    let _ = conn.flush();

    let mut accepted = false;
    while let Some(ev) = wait_modal_event(conn) {
        match ev {
            Event::Expose(e) if e.window == win => paint(&mut surf, text, hover_xy, focused_btn, pressed_btn),
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::ClientMessage(e) if e.window == win => {
                if e.type_ == atoms.wm_protocols && e.data.as_data32()[0] == atoms.wm_delete {
                    break;
                }
            }
            Event::MotionNotify(e) if e.event == win => {
                hover_xy = (e.event_x as i32, e.event_y as i32);
                paint(&mut surf, text, hover_xy, focused_btn, pressed_btn);
            }
            Event::ButtonPress(e) if e.event == win && e.detail == 1 => {
                let (mx, my) = (e.event_x as i32, e.event_y as i32);
                hover_xy = (mx, my);
                pressed_btn = hit_btn(mx, my);
                if let Some(b) = pressed_btn {
                    focused_btn = b;
                }
                paint(&mut surf, text, hover_xy, focused_btn, pressed_btn);
            }
            Event::ButtonRelease(e) if e.event == win && e.detail == 1 => {
                let (mx, my) = (e.event_x as i32, e.event_y as i32);
                let was = pressed_btn.take();
                let now = hit_btn(mx, my);
                if was.is_some() && was == now {
                    if now == Some(0) {
                        accepted = true;
                    }
                    break;
                }
                paint(&mut surf, text, hover_xy, focused_btn, pressed_btn);
            }
            Event::KeyPress(e) if e.event == win => {
                let ks = pkeys.shifted_keysym(e.detail, false);
                if ks == XK_ESCAPE {
                    break;
                }
                if matches!(ks, XK_TAB | 0xfe20 | XK_LEFT | XK_RIGHT) {
                    focused_btn = 1 - focused_btn;
                    paint(&mut surf, text, hover_xy, focused_btn, pressed_btn);
                } else if matches!(ks, XK_RETURN | 0xff8d | XK_SPACE) {
                    accepted = focused_btn == 0;
                    break;
                }
            }
            _ => {}
        }
    }

    surf.release(conn);
    let _ = conn.unmap_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
    shm_surface::trim_heap();
    accepted
}

#[allow(clippy::too_many_arguments)]
pub fn show_notice_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pkeys: &PhysicalKeys,
    scale: f32,
    light: bool,
    title: &str,
    heading: &str,
    body: &str,
    mut on_parent_expose: impl FnMut(),
) {
    let Some(atoms) = DialogAtoms::intern(conn) else {
        return;
    };
    let pal = TmPalette::current(light);
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let w = s(440) as u32;
    let pad = s(16);
    let body_lines = wrap_lines(text, body, w as i32 - pad * 2, 9.0, scale * PT_TO_PX);
    let (_, _, lh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let h = (pad * 2 + s(32) + body_lines.len() as i32 * (lh + s(3)) + s(50))
        .clamp(s(160), s(360)) as u32;
    let Some((win, gc, depth)) = create_modal_window(conn, screen_num, parent, title, w, h, &atoms) else {
        return;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);

    let ok_lbl = t(MsgKey::Ok);
    let btn_w = s(90)
        .max(text.measure_width(ok_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24))
        .min(w as i32 - pad * 2);
    let btn_h = s(28);
    let btn_y = h as i32 - pad - btn_h;
    let ok_x = w as i32 - pad - btn_w;
    let mut hover_xy = (-1i32, -1i32);

    let paint = |surf: &mut ShmSurface, text: &mut TextEngine, hxy: (i32, i32)| {
        surf.clear(pal.bg);
        let (ha, _, _) = text.line_metrics(10.5, scale * PT_TO_PX, FontRole::UiBold);
        surf.draw_text(text, pad, pad + ha, w as i32 - pad, heading, 10.5, scale * PT_TO_PX, FontRole::UiBold, pal.text);
        let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
        let mut cy = pad + s(30);
        for ln in &body_lines {
            surf.draw_text(text, pad, cy + la, w as i32 - pad, ln, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            cy += llh + s(3);
        }
        surf.fill_rect(0, btn_y - s(10), w as i32, 1, pal.line);
        let hov = pt_in(hxy.0, hxy.1, ok_x, btn_y, btn_w, btn_h);
        draw_button(surf, text, ok_x, btn_y, btn_w, btn_h, t(MsgKey::Ok), true, hov, scale, &pal);
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };

    paint(&mut surf, text, hover_xy);
    let _ = conn.map_window(win);
    let _ = conn.flush();

    while let Some(ev) = wait_modal_event(conn) {
        match ev {
            Event::Expose(e) if e.window == win => paint(&mut surf, text, hover_xy),
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::ClientMessage(e) if e.window == win => {
                if e.type_ == atoms.wm_protocols && e.data.as_data32()[0] == atoms.wm_delete {
                    break;
                }
            }
            Event::MotionNotify(e) if e.event == win => {
                hover_xy = (e.event_x as i32, e.event_y as i32);
                paint(&mut surf, text, hover_xy);
            }
            Event::ButtonRelease(e) if e.event == win && e.detail == 1 => {
                if pt_in(e.event_x as i32, e.event_y as i32, ok_x, btn_y, btn_w, btn_h) {
                    break;
                }
            }
            Event::KeyPress(e) if e.event == win => {
                let ks = pkeys.shifted_keysym(e.detail, false);
                if ks == XK_ESCAPE || ks == XK_RETURN || ks == 0xff8d {
                    break;
                }
            }
            _ => {}
        }
    }

    surf.release(conn);
    let _ = conn.unmap_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
    shm_surface::trim_heap();
}

// ---------------------------------------------------------------------------
// 4. `Analyze wait chain` Modal (matching C++ `actions.cpp:1059-1165`)
// ---------------------------------------------------------------------------

struct FlatWaitRow {
    depth: usize,
    pid: u32,
    label: String,
    waiting_for: String,
    blocked: bool,
}

fn flatten_wait_tree(node: &WaitChainNode, depth: usize, out: &mut Vec<FlatWaitRow>) {
    out.push(FlatWaitRow {
        depth,
        pid: node.pid,
        label: node.label.clone(),
        waiting_for: crate::memtools::wait_chain_text(&node.waiting_for),
        blocked: node.blocked,
    });
    for ch in &node.children {
        flatten_wait_tree(ch, depth + 1, out);
    }
}

/// Show native `Analyze wait chain` modal. Returns `Some(pid)` if the user clicked `End process` on a row.
#[allow(clippy::too_many_arguments)]
pub fn show_wait_chain_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pkeys: &PhysicalKeys,
    scale: f32,
    light: bool,
    pid: u32,
    procs: &[ProcEntry],
    mut on_parent_expose: impl FnMut(),
) -> Option<u32> {
    let atoms = DialogAtoms::intern(conn)?;
    let pal = TmPalette::current(light);
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let w = s(760) as u32;
    let h = s(430) as u32;
    let (win, gc, depth) =
        create_modal_window(conn, screen_num, parent, i18n::tr("Analyze wait chain"), w, h, &atoms)?;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);

    let mut res = analyze_wait_chain(pid, procs);
    let mut flat = Vec::new();
    flatten_wait_tree(&res.root, 0, &mut flat);
    let mut selected_row: Option<usize> = Some(0);
    let mut scroll: usize = 0;
    let mut hover_xy = (-1i32, -1i32);

    let pad = s(14);
    let btn_h = s(28);
    let btn_y = h as i32 - pad - btn_h;
    let ref_lbl = t(MsgKey::Refresh);
    let end_lbl = i18n::tr("End process");
    let close_lbl = t(MsgKey::Close);
    let ref_w = s(90).max(text.measure_width(ref_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24));
    let close_w = s(90).max(text.measure_width(close_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24));
    let end_w = s(110).max(text.measure_width(end_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24));
    let ref_r = (pad, btn_y, ref_w, btn_h);
    let close_r = (w as i32 - pad - close_w, btn_y, close_w, btn_h);
    let end_r = (close_r.0 - s(8) - end_w, btn_y, end_w, btn_h);
    let table_x = pad;
    let table_y = pad + s(48);
    let table_w = w as i32 - pad * 2;
    let table_h = (btn_y - table_y - s(12)).max(s(120));
    let hdr_h = s(24);
    let row_h = s(22);
    let vis_rows = ((table_h - hdr_h) / row_h).max(1) as usize;
    let col0_w = (table_w * 42) / 100;

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 summary: &str,
                 flat: &[FlatWaitRow],
                 sel: Option<usize>,
                 scroll: usize,
                 hxy: (i32, i32)| {
        surf.clear(pal.bg);
        let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
        let sum_lines = wrap_lines(text, summary, table_w, 9.0, scale * PT_TO_PX);
        let mut sy = pad;
        for ln in sum_lines.iter().take(2) {
            surf.draw_text(text, pad, sy + la, w as i32 - pad, ln, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            sy += llh + s(2);
        }

        surf.fill_rect(table_x, table_y, table_w, table_h, pal.field_bg);
        pal.frame_box(surf, table_x, table_y, table_w, table_h, 1, pal.border, scale);
        surf.fill_rect(table_x + 1, table_y + 1, table_w - 2, hdr_h - 1, pal.panel);
        surf.fill_rect(table_x + 1, table_y + hdr_h, table_w - 2, 1, pal.line);
        surf.fill_rect(table_x + col0_w, table_y + 1, 1, table_h - 2, pal.line);
        surf.draw_text(text, table_x + s(8), table_y + (hdr_h - llh) / 2 + la, table_x + col0_w - s(4), i18n::tr("Process / Thread"), 9.0, scale * PT_TO_PX, FontRole::UiBold, pal.dim);
        surf.draw_text(text, table_x + col0_w + s(8), table_y + (hdr_h - llh) / 2 + la, table_x + table_w - s(6), i18n::tr("Waiting for"), 9.0, scale * PT_TO_PX, FontRole::UiBold, pal.dim);

        for (slot, row) in flat.iter().skip(scroll).take(vis_rows).enumerate() {
            let idx = scroll + slot;
            let ry = table_y + hdr_h + 1 + (slot as i32) * row_h;
            if sel == Some(idx) {
                surf.fill_rect(table_x + 1, ry, table_w - 2, row_h, pal.sel_active);
            } else if pt_in(hxy.0, hxy.1, table_x + 1, ry, table_w - 2, row_h) {
                surf.fill_rect(table_x + 1, ry, table_w - 2, row_h, pal.hover);
            }
            let indent = s(8) + (row.depth as i32) * s(16);
            let pref = if row.depth == 0 { "" } else { "└ " };
            let lbl = ellipsize(text, &format!("{pref}{}", row.label), (col0_w - indent - s(6)).max(s(40)), 9.0, scale * PT_TO_PX);
            let wait = ellipsize(text, &row.waiting_for, (table_w - col0_w - s(14)).max(s(60)), 9.0, scale * PT_TO_PX);
            let by = ry + (row_h - llh) / 2 + la;
            surf.draw_text(text, table_x + indent, by, table_x + col0_w - s(4), &lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            let wcol = if row.blocked { pal.blue } else { pal.dim };
            surf.draw_text(text, table_x + col0_w + s(8), by, table_x + table_w - s(6), &wait, 9.0, scale * PT_TO_PX, FontRole::UiRegular, wcol);
        }

        draw_button(surf, text, ref_r.0, ref_r.1, ref_r.2, ref_r.3, ref_lbl, false, pt_in(hxy.0, hxy.1, ref_r.0, ref_r.1, ref_r.2, ref_r.3), scale, &pal);
        draw_button(surf, text, end_r.0, end_r.1, end_r.2, end_r.3, end_lbl, false, pt_in(hxy.0, hxy.1, end_r.0, end_r.1, end_r.2, end_r.3), scale, &pal);
        draw_button(surf, text, close_r.0, close_r.1, close_r.2, close_r.3, close_lbl, true, pt_in(hxy.0, hxy.1, close_r.0, close_r.1, close_r.2, close_r.3), scale, &pal);
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };

    paint(&mut surf, text, &crate::memtools::wait_chain_text(&res.summary), &flat, selected_row, scroll, hover_xy);
    let _ = conn.map_window(win);
    let _ = conn.flush();

    let mut end_pid: Option<u32> = None;
    while let Some(ev) = wait_modal_event(conn) {
        let mut dirty = false;
        match ev {
            Event::Expose(e) if e.window == win => dirty = true,
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::ClientMessage(e) if e.window == win => {
                if e.type_ == atoms.wm_protocols && e.data.as_data32()[0] == atoms.wm_delete {
                    break;
                }
            }
            Event::MotionNotify(e) if e.event == win => {
                hover_xy = (e.event_x as i32, e.event_y as i32);
                dirty = true;
            }
            Event::ButtonPress(e) if e.event == win => {
                if e.detail == 4 {
                    scroll = scroll.saturating_sub(3);
                    dirty = true;
                } else if e.detail == 5 {
                    let max_s = flat.len().saturating_sub(vis_rows);
                    scroll = (scroll + 3).min(max_s);
                    dirty = true;
                } else if e.detail == 1 {
                    let (mx, my) = (e.event_x as i32, e.event_y as i32);
                    if pt_in(mx, my, table_x, table_y + hdr_h, table_w, table_h - hdr_h) {
                        let rel = ((my - (table_y + hdr_h)) / row_h).max(0) as usize;
                        let idx = scroll + rel;
                        if idx < flat.len() {
                            selected_row = Some(idx);
                            dirty = true;
                        }
                    } else if pt_in(mx, my, ref_r.0, ref_r.1, ref_r.2, ref_r.3) {
                        res = analyze_wait_chain(pid, procs);
                        flat.clear();
                        flatten_wait_tree(&res.root, 0, &mut flat);
                        scroll = 0;
                        selected_row = Some(0);
                        dirty = true;
                    } else if pt_in(mx, my, end_r.0, end_r.1, end_r.2, end_r.3) {
                        if let Some(idx) = selected_row {
                            if let Some(r) = flat.get(idx) {
                                end_pid = Some(r.pid);
                                break;
                            }
                        }
                    } else if pt_in(mx, my, close_r.0, close_r.1, close_r.2, close_r.3) {
                        break;
                    }
                }
            }
            Event::KeyPress(e) if e.event == win => {
                let ks = pkeys.shifted_keysym(e.detail, false);
                if ks == XK_ESCAPE || ks == XK_RETURN || ks == 0xff8d {
                    break;
                }
            }
            _ => {}
        }
        if dirty {
            paint(&mut surf, text, &crate::memtools::wait_chain_text(&res.summary), &flat, selected_row, scroll, hover_xy);
        }
    }

    surf.release(conn);
    let _ = conn.unmap_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
    shm_surface::trim_heap();
    end_pid
}

// ---------------------------------------------------------------------------
// `Trim Idle Apps` Modal (Performance -> Memory)
// ---------------------------------------------------------------------------

/// One app of the `Trim Idle Apps` dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrimRow {
    /// Index of the app in the caller's list: rows leave the dialog, the index stays.
    pub id: usize,
    /// The name the Processes tab gives the app (`Paint`, not `nfua-paint`).
    pub name: String,
    pub mem_kb: u64,
    /// Asked to close already: the button is gone, the row says so.
    pub closing: bool,
    /// When it was asked (the "Closing…" state times out).
    pub closing_at: Option<Instant>,
    /// Not closed: it changed since the list was made or cannot be closed safely.
    pub skipped: bool,
}

impl TrimRow {
    pub fn new(id: usize, name: String, mem_kb: u64) -> Self {
        Self { id, name, mem_kb, closing: false, closing_at: None, skipped: false }
    }
}

/// How long a row says "Closing…" before its `Close` button comes back: the app may be asking
/// whether to save, or did not answer the request.
pub const TRIM_CLOSING_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the open dialog looks whether its apps are still running.
const TRIM_POLL_MS: i32 = 500;

/// Rows of apps that have ended leave the list; a row closing for longer than
/// [`TRIM_CLOSING_TIMEOUT`] gets its button back. `true` when anything changed.
pub fn refresh_trim_rows(rows: &mut Vec<TrimRow>, now: Instant, mut alive: impl FnMut(usize) -> bool) -> bool {
    let before = rows.len();
    rows.retain(|r| alive(r.id));
    let mut changed = rows.len() != before;
    for r in rows.iter_mut() {
        if r.closing && r.closing_at.is_none_or(|t| now.saturating_duration_since(t) >= TRIM_CLOSING_TIMEOUT) {
            r.closing = false;
            r.closing_at = None;
            changed = true;
        }
    }
    changed
}

/// What a `Close` click did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimClose {
    /// The app was asked to close.
    Sent,
    /// Left alone on purpose; the row says so.
    Skipped,
    /// Nothing happened (no request could be made here); the button stays.
    NotSent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimHit {
    Close(usize),
    Done,
}

/// Lines reserved for the explanation under the list (the window never resizes on hover).
pub(crate) const TRIM_NOTE_LINES: usize = 4;

/// How many lines `wrap_lines` makes of `s` (for the layout tests).
#[cfg(test)]
pub(crate) fn wrap_lines_for_test(text: &mut TextEngine, s: &str, max_w: i32, pt: f32, scale: f32) -> usize {
    wrap_lines(text, s, max_w, pt, scale).len()
}

/// Physical size of the `Trim Idle Apps` dialog for `rows` apps at `scale`.
pub fn trim_dialog_size(text: &mut TextEngine, rows: usize, scale: f32) -> (u32, u32) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let (_, _, lh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let body = if rows == 0 { s(44) } else { rows as i32 * s(30) };
    let note = TRIM_NOTE_LINES as i32 * (lh + s(3));
    let h = s(16) * 2 + s(28) + body + s(10) + note + s(12) + s(28);
    (s(480) as u32, h as u32)
}

/// Paint the `Trim Idle Apps` dialog into `surf` (already sized `w`x`h`); returns the click targets.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_trim_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &TmPalette,
    scale: f32,
    w: i32,
    h: i32,
    rows: &[TrimRow],
    hover: (i32, i32),
) -> Vec<RectHit<TrimHit>> {
    use crate::memtools::{tr, Str};
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let px = scale * PT_TO_PX;
    let uk = crate::memtools::is_uk();
    let pad = s(16);
    let mut hits = Vec::new();
    surf.clear(pal.bg);
    let (a, _, lh) = text.line_metrics(9.0, px, FontRole::UiRegular);
    let (ha, _, hlh) = text.line_metrics(10.5, px, FontRole::UiBold);
    surf.draw_text(text, pad, pad + (s(24) - hlh) / 2 + ha, w - pad, tr(Str::TrimHeading), 10.5, px, FontRole::UiBold, pal.text);

    let list_y = pad + s(28);
    let row_h = s(30);
    let btn_h = s(24);
    // One width for "Close", "Closing…" and "Skipped", so the right column never moves.
    let close_w = text
        .measure_width(tr(Str::Close), 9.0, px, FontRole::UiRegular)
        .max(text.measure_width(tr(Str::Closing), 9.0, px, FontRole::UiRegular))
        .max(text.measure_width(tr(Str::Skipped), 9.0, px, FontRole::UiRegular))
        .max(s(60))
        + s(24);
    let close_x = w - pad - close_w;
    let mut note: Option<String> = None;
    if rows.is_empty() {
        let lines = wrap_lines(text, tr(Str::TrimEmpty), w - pad * 2, 9.0, px);
        for (i, l) in lines.iter().take(2).enumerate() {
            surf.draw_text(text, pad, list_y + s(6) + i as i32 * (lh + s(3)) + a, w - pad, l, 9.0, px, FontRole::UiRegular, pal.dim);
        }
    }
    for (i, r) in rows.iter().enumerate() {
        let ry = list_y + i as i32 * row_h;
        surf.fill_rect(pad, ry + row_h - 1, w - pad * 2, 1, pal.line);
        let mem = crate::trim::format_mem_kb(r.mem_kb, uk);
        let mem_w = text.measure_width(&mem, 9.0, px, FontRole::UiRegular);
        let mem_right = close_x - s(14);
        let by = ry + (row_h - lh) / 2 + a;
        let name_max = (mem_right - mem_w - s(12) - pad).max(s(40));
        let name = ellipsize(text, &r.name, name_max, 9.0, px);
        surf.draw_text(text, pad, by, mem_right - mem_w - s(8), &name, 9.0, px, FontRole::UiRegular, pal.text);
        surf.draw_text(text, mem_right - mem_w, by, mem_right, &mem, 9.0, px, FontRole::UiRegular, pal.text);
        let bt = ry + (row_h - btn_h) / 2;
        if r.closing || r.skipped {
            let lbl = tr(if r.skipped { Str::Skipped } else { Str::Closing });
            let tw = text.measure_width(lbl, 9.0, px, FontRole::UiRegular);
            surf.draw_text(text, close_x + (close_w - tw) / 2, by, w - pad, lbl, 9.0, px, FontRole::UiRegular, pal.dim);
            if r.skipped && pt_in(hover.0, hover.1, pad, ry, w - pad * 2, row_h) {
                note = Some(tr(Str::SkippedBody).replace("{name}", &r.name));
            }
        } else {
            let hovered = pt_in(hover.0, hover.1, close_x, bt, close_w, btn_h);
            draw_button(surf, text, close_x, bt, close_w, btn_h, tr(Str::Close), false, hovered, scale, pal);
            hits.push(RectHit { x: close_x, y: bt, w: close_w, h: btn_h, tag: TrimHit::Close(i) });
            if hovered {
                note = Some(tr(Str::CloseBody).replace("{name}", &r.name));
            }
        }
    }

    let body_h = if rows.is_empty() { s(44) } else { rows.len() as i32 * row_h };
    let note_y = list_y + body_h + s(10);
    if let Some(n) = note {
        let lines = wrap_lines(text, &n, w - pad * 2, 9.0, px);
        for (i, l) in lines.iter().take(TRIM_NOTE_LINES).enumerate() {
            surf.draw_text(text, pad, note_y + i as i32 * (lh + s(3)) + a, w - pad, l, 9.0, px, FontRole::UiRegular, pal.dim);
        }
    }

    let done_lbl = tr(Str::TrimDone);
    let done_w = s(90).max(text.measure_width(done_lbl, 9.0, px, FontRole::UiRegular) + s(24));
    let done_h = s(28);
    let (dx, dy) = (w - pad - done_w, h - pad - done_h);
    draw_button(surf, text, dx, dy, done_w, done_h, done_lbl, true, pt_in(hover.0, hover.1, dx, dy, done_w, done_h), scale, pal);
    hits.push(RectHit { x: dx, y: dy, w: done_w, h: done_h, tag: TrimHit::Done });
    hits
}

/// Native `Trim Idle Apps` modal: the apps using the most memory, each with a one-click `Close`.
/// `close(i)` asks app `i` to close and says what came of it.
#[allow(clippy::too_many_arguments)]
pub fn show_trim_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pkeys: &PhysicalKeys,
    scale: f32,
    light: bool,
    mut rows: Vec<TrimRow>,
    mut close: impl FnMut(usize) -> TrimClose,
    mut alive: impl FnMut(usize) -> bool,
    mut on_parent_expose: impl FnMut(),
) {
    let Some(atoms) = DialogAtoms::intern(conn) else {
        return;
    };
    let pal = TmPalette::current(light);
    let (mut w, mut h) = trim_dialog_size(text, rows.len(), scale);
    let title = crate::memtools::tr(crate::memtools::Str::TrimTitle);
    let Some((win, gc, depth)) = create_modal_window(conn, screen_num, parent, title, w, h, &atoms) else {
        return;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let mut hover = (-1i32, -1i32);
    let paint = |surf: &mut ShmSurface, text: &mut TextEngine, rows: &[TrimRow], hover: (i32, i32), (w, h): (u32, u32)| {
        let hits = render_trim_frame(surf, text, &pal, scale, w as i32, h as i32, rows, hover);
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
        hits
    };
    let mut hits = paint(&mut surf, text, &rows, hover, (w, h));
    let _ = conn.map_window(win);
    let _ = conn.flush();

    loop {
        let ev = match wait_modal_event_for(conn, TRIM_POLL_MS) {
            Err(()) => break,
            Ok(ev) => ev,
        };
        let mut dirty = false;
        // Apps that ended leave the list (whoever closed them); "Closing…" times out.
        if refresh_trim_rows(&mut rows, Instant::now(), &mut alive) {
            let (nw, nh) = trim_dialog_size(text, rows.len(), scale);
            if (nw, nh) != (w, h) {
                (w, h) = (nw, nh);
                let _ = conn.configure_window(win, &ConfigureWindowAux::new().width(w).height(h));
                surf.ensure_size(conn, w, h);
            }
            dirty = true;
        }
        let Some(ev) = ev else {
            if dirty {
                hits = paint(&mut surf, text, &rows, hover, (w, h));
            }
            continue;
        };
        match ev {
            Event::Expose(e) if e.window == win => dirty = true,
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::ClientMessage(e) if e.window == win => {
                if e.type_ == atoms.wm_protocols && e.data.as_data32()[0] == atoms.wm_delete {
                    break;
                }
            }
            Event::MotionNotify(e) if e.event == win => {
                hover = (e.event_x as i32, e.event_y as i32);
                dirty = true;
            }
            Event::LeaveNotify(e) if e.event == win => {
                hover = (-1, -1);
                dirty = true;
            }
            Event::ButtonPress(e) if e.event == win && e.detail == 1 => {
                match RectHit::hit_at(&hits, e.event_x as i32, e.event_y as i32) {
                    Some(TrimHit::Done) => break,
                    Some(TrimHit::Close(i)) if rows.get(i).is_some_and(|r| !r.closing && !r.skipped) => {
                        match close(rows[i].id) {
                            TrimClose::Sent => {
                                rows[i].closing = true;
                                rows[i].closing_at = Some(Instant::now());
                            }
                            TrimClose::Skipped => rows[i].skipped = true,
                            TrimClose::NotSent => {}
                        }
                        dirty = true;
                    }
                    Some(TrimHit::Close(_)) | None => {}
                }
            }
            Event::KeyPress(e) if e.event == win => {
                let ks = pkeys.shifted_keysym(e.detail, false);
                if ks == XK_ESCAPE || ks == XK_RETURN || ks == 0xff8d {
                    break;
                }
            }
            _ => {}
        }
        if dirty {
            hits = paint(&mut surf, text, &rows, hover, (w, h));
        }
    }

    surf.release(conn);
    let _ = conn.unmap_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
    shm_surface::trim_heap();
}

// ---------------------------------------------------------------------------
// 5. `Create new task` Modal (matching C++ `actions.cpp:693-755`)
// ---------------------------------------------------------------------------

/// Native `Create new task` modal with command input, `Browse...` (`nfua-filedialog --open`),
/// and `"Create this task with administrative privileges."` (`pkexec`) checkbox.
/// Returns `Some((command_text, run_as_admin))` on OK, or `None` on Cancel.
#[allow(clippy::too_many_arguments)]
pub fn show_run_task_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pkeys: &PhysicalKeys,
    scale: f32,
    light: bool,
    mut on_parent_expose: impl FnMut(),
) -> Option<(String, bool)> {
    let atoms = DialogAtoms::intern(conn)?;
    let pal = TmPalette::current(light);
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pad = s(16);
    let intro_lbl = i18n::tr(
        "Type the name of a program, folder, document, or Internet resource, and it will be opened for you.",
    );
    let open_lbl = i18n::tr("Open:");
    let admin_lbl = i18n::tr("Create this task with administrative privileges.");
    let ok_lbl = t(MsgKey::Ok);
    let cancel_lbl = t(MsgKey::Cancel);
    let browse_lbl = i18n::tr("Browse...");

    let open_w = text.measure_width(open_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let input_x = pad + s(48).max(open_w + s(10));
    let chk_sz = s(15);
    let admin_w = text.measure_width(admin_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let btn_ok_w = s(88).max(text.measure_width(ok_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24));
    let btn_ca_w = s(88).max(text.measure_width(cancel_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24));
    let btn_br_w = s(88).max(text.measure_width(browse_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24));
    let buttons_need_w = pad * 2 + btn_ok_w + btn_ca_w + btn_br_w + s(16);
    let chk_need_w = input_x + chk_sz + s(8) + admin_w + pad;
    let w = (s(460).max(buttons_need_w).max(chk_need_w)) as u32;

    let (_, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let intro_lines = wrap_lines(text, intro_lbl, w as i32 - pad * 2, 9.0, scale * PT_TO_PX);
    let intro_shown = intro_lines.len().min(3);
    let input_y = pad + (intro_shown as i32) * (llh + s(2)) + s(10);
    let input_w = w as i32 - input_x - pad;
    let input_h = s(26);
    let chk_y = input_y + input_h + s(12);
    let chk_row = (input_x, chk_y, input_w, s(22).max(llh + s(4)));
    let btn_h = s(28);
    let h = ((chk_y + chk_row.3 + s(22) + btn_h + pad).max(s(205))) as u32;
    let btn_y = h as i32 - pad - btn_h;
    let browse_r = (w as i32 - pad - btn_br_w, btn_y, btn_br_w, btn_h);
    let cancel_r = (browse_r.0 - s(8) - btn_ca_w, btn_y, btn_ca_w, btn_h);
    let ok_r = (cancel_r.0 - s(8) - btn_ok_w, btn_y, btn_ok_w, btn_h);

    let (win, gc, depth) = create_modal_window(
        conn,
        screen_num,
        parent,
        i18n::tr("Create new task"),
        w,
        h,
        &atoms,
    )?;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);

    let mut cmd_text = String::new();
    let mut admin = false;
    let mut hover_xy = (-1i32, -1i32);

    let paint = |surf: &mut ShmSurface, text: &mut TextEngine, cmd: &str, admin: bool, hxy: (i32, i32)| {
        surf.clear(pal.bg);
        let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
        let mut iy = pad;
        for ln in intro_lines.iter().take(3) {
            surf.draw_text(text, pad, iy + la, w as i32 - pad, ln, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            iy += llh + s(2);
        }

        surf.draw_text(text, pad, input_y + (input_h - llh) / 2 + la, input_x - s(4), open_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        surf.fill_rect(input_x, input_y, input_w, input_h, pal.field_bg);
        pal.frame_box(surf, input_x, input_y, input_w, input_h, 1, pal.link, scale);
        let disp = format!("{cmd}|");
        surf.draw_text(text, input_x + s(6), input_y + (input_h - llh) / 2 + la, input_x + input_w - s(6), &disp, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

        let chk_hov = pt_in(hxy.0, hxy.1, chk_row.0, chk_row.1, chk_row.2, chk_row.3);
        draw_checkbox(surf, input_x, chk_y + (chk_row.3 - chk_sz) / 2, chk_sz, admin, chk_hov, &pal);
        surf.draw_text(
            text,
            input_x + chk_sz + s(8),
            chk_y + (chk_row.3 - llh) / 2 + la,
            w as i32 - pad,
            admin_lbl,
            9.0,
            scale * PT_TO_PX,
            FontRole::UiRegular,
            pal.text,
        );

        surf.fill_rect(0, btn_y - s(10), w as i32, 1, pal.line);
        draw_button(surf, text, ok_r.0, ok_r.1, ok_r.2, ok_r.3, ok_lbl, true, pt_in(hxy.0, hxy.1, ok_r.0, ok_r.1, ok_r.2, ok_r.3), scale, &pal);
        draw_button(surf, text, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3, cancel_lbl, false, pt_in(hxy.0, hxy.1, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3), scale, &pal);
        draw_button(surf, text, browse_r.0, browse_r.1, browse_r.2, browse_r.3, browse_lbl, false, pt_in(hxy.0, hxy.1, browse_r.0, browse_r.1, browse_r.2, browse_r.3), scale, &pal);

        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };

    paint(&mut surf, text, &cmd_text, admin, hover_xy);
    let _ = conn.map_window(win);
    let _ = conn.flush();

    let mut result = None;
    while let Some(ev) = wait_modal_event(conn) {
        let mut dirty = false;
        match ev {
            Event::Expose(e) if e.window == win => dirty = true,
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::ClientMessage(e) if e.window == win => {
                if e.type_ == atoms.wm_protocols && e.data.as_data32()[0] == atoms.wm_delete {
                    break;
                }
            }
            Event::MotionNotify(e) if e.event == win => {
                hover_xy = (e.event_x as i32, e.event_y as i32);
                dirty = true;
            }
            Event::ButtonRelease(e) if e.event == win && e.detail == 1 => {
                let (mx, my) = (e.event_x as i32, e.event_y as i32);
                if pt_in(mx, my, chk_row.0, chk_row.1, chk_row.2, chk_row.3) {
                    admin = !admin;
                    dirty = true;
                } else if pt_in(mx, my, ok_r.0, ok_r.1, ok_r.2, ok_r.3) {
                    let t = cmd_text.trim().to_string();
                    if !t.is_empty() {
                        result = Some((t, admin));
                        break;
                    }
                } else if pt_in(mx, my, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3) {
                    break;
                } else if pt_in(mx, my, browse_r.0, browse_r.1, browse_r.2, browse_r.3) {
                    if let Ok(out) = Command::new("nfua-filedialog")
                        .arg("--open")
                        .stdin(std::process::Stdio::null())
                        .output()
                    {
                        if out.status.success() {
                            let picked = String::from_utf8_lossy(&out.stdout).trim().to_string();
                            if !picked.is_empty() {
                                cmd_text = if picked.contains(' ') {
                                    format!("\"{picked}\"")
                                } else {
                                    picked
                                };
                                dirty = true;
                            }
                        }
                    }
                }
            }
            Event::KeyPress(e) if e.event == win => {
                let shift = (u16::from(e.state) & 1) != 0;
                let ks = pkeys.shifted_keysym(e.detail, shift);
                if ks == XK_ESCAPE {
                    break;
                } else if ks == XK_RETURN || ks == 0xff8d {
                    let t = cmd_text.trim().to_string();
                    if !t.is_empty() {
                        result = Some((t, admin));
                        break;
                    }
                } else if ks == 0xff08 {
                    cmd_text.pop();
                    dirty = true;
                } else if (0x20..=0x7e).contains(&ks) {
                    if let Some(ch) = char::from_u32(ks) {
                        cmd_text.push(ch);
                        dirty = true;
                    }
                }
            }
            _ => {}
        }
        if dirty {
            paint(&mut surf, text, &cmd_text, admin, hover_xy);
        }
    }

    surf.release(conn);
    let _ = conn.unmap_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
    shm_surface::trim_heap();
    result
}

// ---------------------------------------------------------------------------
// 6. Startup Item File/Unit Properties Modal
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_startup_properties_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pkeys: &PhysicalKeys,
    scale: f32,
    light: bool,
    item: &StartupItem,
    mut on_parent_expose: impl FnMut(),
) {
    let Some(atoms) = DialogAtoms::intern(conn) else {
        return;
    };
    let pal = TmPalette::current(light);
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let w = s(520) as u32;
    let h = s(440) as u32;
    let title = format!("{} - {}", item.name, i18n::tr("Properties"));
    let Some((win, gc, depth)) = create_modal_window(conn, screen_num, parent, &title, w, h, &atoms) else {
        return;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);

    let size_str = std::fs::metadata(&item.path)
        .map(|m| format!("{} B", m.len()))
        .unwrap_or_else(|_| i18n::tr("Unknown").into());
    let raw_contents = std::fs::read_to_string(&item.path).unwrap_or_default();
    let preview_lines: Vec<String> = raw_contents.lines().take(120).map(str::to_string).collect();
    let rows = vec![
        (i18n::tr("Name:"), item.name.clone()),
        (i18n::tr("Publisher:"), if item.publisher.is_empty() { i18n::tr("Unknown").into() } else { i18n::tr_dyn(&item.publisher).into_owned() }),
        (i18n::tr("Status:"), if item.enabled { i18n::tr("Enabled").into() } else { i18n::tr("Disabled").into() }),
        (i18n::tr("Startup impact:"), i18n::tr_dyn(&item.impact).into_owned()),
        (i18n::tr("Scope:"), crate::memtools::tr(if item.is_user { crate::memtools::Str::ScopeUser } else { crate::memtools::Str::ScopeSystem }).into()),
        (i18n::tr("Command:"), item.exec_cmd.clone()),
        (i18n::tr("File path:"), item.path.to_string_lossy().into_owned()),
        (i18n::tr("File size:"), size_str),
    ];

    let pad = s(14);
    let btn_h = s(28);
    let btn_y = h as i32 - pad - btn_h;
    let copy_path_lbl = i18n::tr("Copy path");
    let ok_lbl = t(MsgKey::Ok);
    let close_w = s(90).max(text.measure_width(ok_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24));
    let copy_w = s(110).max(text.measure_width(copy_path_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(24));
    let close_r = (w as i32 - pad - close_w, btn_y, close_w, btn_h);
    let copy_r = (pad, btn_y, copy_w, btn_h);
    let max_key_w = rows
        .iter()
        .map(|(k, _)| text.measure_width(k, 9.0, scale * PT_TO_PX, FontRole::UiBold))
        .max()
        .unwrap_or(0);
    let key_col_w = (max_key_w + s(12)).max(s(112)).min((w as i32) / 2);
    let mut scroll = 0usize;
    let mut hover_xy = (-1i32, -1i32);

    let paint = |surf: &mut ShmSurface, text: &mut TextEngine, scroll: usize, hxy: (i32, i32)| {
        surf.clear(pal.bg);
        let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
        let mut cy = pad;
        let col2 = pad + key_col_w;
        for (k, v) in &rows {
            surf.draw_text(text, pad, cy + la, col2 - s(6), k, 9.0, scale * PT_TO_PX, FontRole::UiBold, pal.dim);
            let vv = ellipsize(text, v, (w as i32 - col2 - pad).max(s(60)), 9.0, scale * PT_TO_PX);
            surf.draw_text(text, col2, cy + la, w as i32 - pad, &vv, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            cy += llh + s(4);
        }
        cy += s(6);
        surf.draw_text(text, pad, cy + la, w as i32 - pad, i18n::tr("Entry file contents:"), 9.0, scale * PT_TO_PX, FontRole::UiBold, pal.dim);
        cy += llh + s(4);
        let box_h = (btn_y - cy - s(10)).max(s(60));
        surf.fill_rect(pad, cy, w as i32 - pad * 2, box_h, pal.field_bg);
        pal.frame_box(surf, pad, cy, w as i32 - pad * 2, box_h, 1, pal.border, scale);
        let vis = ((box_h - s(8)) / (llh + s(2))).max(1) as usize;
        let mut py = cy + s(4);
        for ln in preview_lines.iter().skip(scroll).take(vis) {
            let txt = ellipsize(text, ln, w as i32 - pad * 2 - s(12), 8.5, scale * PT_TO_PX);
            surf.draw_text(text, pad + s(6), py + la, w as i32 - pad - s(6), &txt, 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            py += llh + s(2);
        }
        draw_button(surf, text, copy_r.0, copy_r.1, copy_r.2, copy_r.3, copy_path_lbl, false, pt_in(hxy.0, hxy.1, copy_r.0, copy_r.1, copy_r.2, copy_r.3), scale, &pal);
        draw_button(surf, text, close_r.0, close_r.1, close_r.2, close_r.3, ok_lbl, true, pt_in(hxy.0, hxy.1, close_r.0, close_r.1, close_r.2, close_r.3), scale, &pal);
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };

    paint(&mut surf, text, scroll, hover_xy);
    let _ = conn.map_window(win);
    let _ = conn.flush();

    while let Some(ev) = wait_modal_event(conn) {
        let mut dirty = false;
        match ev {
            Event::Expose(e) if e.window == win => dirty = true,
            Event::Expose(e) if e.window == parent => on_parent_expose(),
            Event::ClientMessage(e) if e.window == win => {
                if e.type_ == atoms.wm_protocols && e.data.as_data32()[0] == atoms.wm_delete {
                    break;
                }
            }
            Event::MotionNotify(e) if e.event == win => {
                hover_xy = (e.event_x as i32, e.event_y as i32);
                dirty = true;
            }
            Event::ButtonPress(e) if e.event == win => {
                if e.detail == 4 {
                    scroll = scroll.saturating_sub(3);
                    dirty = true;
                } else if e.detail == 5 {
                    scroll = (scroll + 3).min(preview_lines.len().saturating_sub(1));
                    dirty = true;
                } else if e.detail == 1 {
                    let (mx, my) = (e.event_x as i32, e.event_y as i32);
                    if pt_in(mx, my, copy_r.0, copy_r.1, copy_r.2, copy_r.3) {
                        copy_clipboard(&item.path.to_string_lossy());
                    } else if pt_in(mx, my, close_r.0, close_r.1, close_r.2, close_r.3) {
                        break;
                    }
                }
            }
            Event::KeyPress(e) if e.event == win => {
                let ks = pkeys.shifted_keysym(e.detail, false);
                if ks == XK_ESCAPE || ks == XK_RETURN || ks == 0xff8d {
                    break;
                }
            }
            _ => {}
        }
        if dirty {
            paint(&mut surf, text, scroll, hover_xy);
        }
    }

    surf.release(conn);
    let _ = conn.unmap_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    on_parent_expose();
    shm_surface::trim_heap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_modal_dialogs_receive_button_release() {
        // Confirm / notice / Run new task buttons act on release; without this
        // bit X never delivers it and the buttons are dead (End task stuck).
        let m = modal_event_mask();
        assert!(m.contains(EventMask::BUTTON_RELEASE));
        assert!(m.contains(EventMask::BUTTON_PRESS));
        assert!(m.contains(EventMask::KEY_PRESS));
    }

    #[test]
    fn test_wrap_keeps_every_word_and_breaks_at_spaces() {
        let body = "If an open program is associated with \"qadummy\" (PID 619346), it will close and you will lose any unsaved data.";
        let measure = |t: &str| t.chars().count() as i32 * 10; // 10 px per char
        let lines = wrap_lines_with(body, 400, measure);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|l| measure(l) <= 400), "{lines:?}");
        assert_eq!(lines.join(" "), body, "no text may be lost");
        // A single overlong word is split by characters, still losing nothing.
        let long = "x".repeat(95);
        let parts = wrap_lines_with(&long, 400, measure);
        assert_eq!(parts.concat(), long);
        assert!(parts.iter().all(|l| measure(l) <= 400));
        assert_eq!(wrap_lines_with("", 400, measure), vec![String::new()]);
    }
}
