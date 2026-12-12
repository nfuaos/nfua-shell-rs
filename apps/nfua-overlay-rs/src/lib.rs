//! `nfua-overlay-rs`: 1:1 native Rust `Alt+Shift+Z` NFUA Gaming Overlay Panel + click-through
//! Corner Splash & Performance HUD (`0.00%` idle CPU, `< 5 MB` hidden RSS, `< 5 ms` open).

mod bench;
mod capture;
mod corner;
mod draw;
mod gpu;
mod hotkeys;
mod hud;
mod icons;
mod panel;
mod replay;
mod settings;
mod settings_win;
mod theme;

use std::env;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::cli;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch::{self, LockWatchConfig, LockWatchListener};
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_ESCAPE, XK_LEFT,
    XK_RETURN, XK_RIGHT, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self as shell_theme, FontSmoothing};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;
use nfua_common_rs::x11::{KeyboardGrabGuard, PointerGrabGuard};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt};
use x11rb::protocol::xproto::{
    Arc, Atom, AtomEnum, BackPixmap, ConfigureWindowAux, ConnectionExt, CreateGCAux,
    CreateWindowAux, EventMask, Gravity, ImageFormat, ImageOrder, InputFocus, KeyButMask,
    Rectangle, StackMode, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::CURRENT_TIME;

use crate::capture::{CaptureController, CaptureEvent};
use crate::corner::{CornerHudState, SplashSpec, StatusPillSpec};
use crate::gpu::SysSampler;
use crate::icons::OverlayIcons;
use crate::panel::{CaptureState, Drawer, PanelAction, PanelState, LEAVES};
use crate::settings::{OverlaySettings, APP, DISPLAY_NAME, VERSION};
use crate::theme::Palette;

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const SPLASH_DURATION_MS: u64 = 2500;
const IDLE_QUIT_DEFAULT_MS: u64 = 600_000;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// `true` once a signal, `QUIT`, or a lost X connection asked every loop to end.
pub(crate) fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Sorts one `poll_for_event()` result: `(event, lost)`. An `Err` means the X server is
/// gone (logout, crash): its socket stays readable forever, so a loop that treated the
/// error as "no events" would spin at 100% CPU in state R instead of exiting.
pub(crate) fn sort_x_poll<E>(r: Result<Option<Event>, E>) -> (Option<Event>, bool) {
    match r {
        Ok(ev) => (ev, false),
        Err(_) => (None, true),
    }
}

/// Next queued X event; on a dead X connection raises `STOP` (every loop exits cleanly).
pub(crate) fn next_x_event(conn: &RustConnection) -> Option<Event> {
    let (ev, lost) = sort_x_poll(conn.poll_for_event());
    if lost && !STOP.swap(true, Ordering::SeqCst) {
        eprintln!("{APP}: X connection lost, exiting");
    }
    ev
}

/// Detect active screen rect `(x, y, w, h)` and refresh rate Hz via RandR (read-only).
fn query_screen_info(conn: &RustConnection, screen_num: usize) -> ((i32, i32, i32, i32), f32) {
    let screen = &conn.setup().roots[screen_num];
    let mut rect = (
        0i32,
        0i32,
        screen.width_in_pixels as i32,
        screen.height_in_pixels as i32,
    );
    let mut hz = 60.0f32;

    if let Ok(cookie) = conn.randr_get_screen_resources_current(screen.root) {
        if let Ok(res) = cookie.reply() {
            let primary = conn
                .randr_get_output_primary(screen.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.output)
                .unwrap_or(0);
            let mut chosen_crtc = 0u32;
            if primary != 0 {
                if let Ok(oc) = conn.randr_get_output_info(primary, res.config_timestamp) {
                    if let Ok(oi) = oc.reply() {
                        chosen_crtc = oi.crtc;
                    }
                }
            }
            if chosen_crtc == 0 {
                for &c in &res.crtcs {
                    if let Ok(cc) = conn.randr_get_crtc_info(c, res.config_timestamp) {
                        if let Ok(ci) = cc.reply() {
                            if ci.width > 0 && ci.height > 0 {
                                chosen_crtc = c;
                                break;
                            }
                        }
                    }
                }
            }
            if chosen_crtc != 0 {
                if let Ok(cc) = conn.randr_get_crtc_info(chosen_crtc, res.config_timestamp) {
                    if let Ok(ci) = cc.reply() {
                        if ci.width > 0 && ci.height > 0 {
                            rect = (ci.x as i32, ci.y as i32, ci.width as i32, ci.height as i32);
                            for m in &res.modes {
                                if m.id == ci.mode && m.htotal > 0 && m.vtotal > 0 {
                                    let r = m.dot_clock as f64
                                        / (m.htotal as f64 * m.vtotal as f64);
                                    if r > 1.0 && r < 1000.0 {
                                        hz = r as f32;
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    (rect, hz)
}

/// Apply empty `ShapeInput` so X11 routes all clicks straight through to the game below.
fn apply_clickthrough(conn: &RustConnection, win: u32) -> bool {
    conn.shape_rectangles(
        shape::SO::SET,
        shape::SK::INPUT,
        x11rb::protocol::xproto::ClipOrdering::UNSORTED,
        win,
        0,
        0,
        &[],
    )
    .is_ok()
}

/// Apply rounded pill `ShapeBounding` + empty `ShapeInput` (zero black corners on uncomposited X11).
fn apply_pill_shape(conn: &RustConnection, win: u32, w: u16, h: u16) -> bool {
    let w = w.max(2);
    let h = h.max(2);
    let Ok(pm) = conn.generate_id() else {
        return apply_clickthrough(conn, win);
    };
    let Ok(gc) = conn.generate_id() else {
        return apply_clickthrough(conn, win);
    };
    if conn.create_pixmap(1, pm, win, w, h).is_err() {
        return apply_clickthrough(conn, win);
    }
    let _ = conn.create_gc(gc, pm, &CreateGCAux::new().foreground(0));
    let _ = conn.poly_fill_rectangle(
        pm,
        gc,
        &[Rectangle {
            x: 0,
            y: 0,
            width: w,
            height: h,
        }],
    );
    let _ = conn.change_gc(
        gc,
        &x11rb::protocol::xproto::ChangeGCAux::new().foreground(1),
    );
    let d = h;
    let _ = conn.poly_fill_arc(
        pm,
        gc,
        &[
            Arc {
                x: 0,
                y: 0,
                width: d,
                height: d,
                angle1: 0,
                angle2: 360 * 64,
            },
            Arc {
                x: w.saturating_sub(d) as i16,
                y: 0,
                width: d,
                height: d,
                angle1: 0,
                angle2: 360 * 64,
            },
        ],
    );
    if w > d {
        let _ = conn.poly_fill_rectangle(
            pm,
            gc,
            &[Rectangle {
                x: (d / 2) as i16,
                y: 0,
                width: w - d,
                height: h,
            }],
        );
    }
    let _ = conn.shape_mask(shape::SO::SET, shape::SK::BOUNDING, win, 0, 0, pm);
    let _ = conn.free_gc(gc);
    let _ = conn.free_pixmap(pm);
    apply_clickthrough(conn, win)
}

/// Apply a rounded-rectangle `ShapeBounding` mask (zero square corners on uncomposited X11),
/// optionally also setting empty `ShapeInput` for click-through overlays.
fn apply_rounded_shape(
    conn: &RustConnection,
    win: u32,
    w: u16,
    h: u16,
    radius: u16,
    clickthrough: bool,
) -> bool {
    let w = w.max(2);
    let h = h.max(2);
    let r = radius.min(w / 2).min(h / 2);
    if r == 0 {
        return if clickthrough {
            apply_clickthrough(conn, win)
        } else {
            true
        };
    }
    let Ok(pm) = conn.generate_id() else {
        return if clickthrough {
            apply_clickthrough(conn, win)
        } else {
            false
        };
    };
    let Ok(gc) = conn.generate_id() else {
        return if clickthrough {
            apply_clickthrough(conn, win)
        } else {
            false
        };
    };
    if conn.create_pixmap(1, pm, win, w, h).is_err() {
        return if clickthrough {
            apply_clickthrough(conn, win)
        } else {
            false
        };
    }
    let _ = conn.create_gc(gc, pm, &CreateGCAux::new().foreground(0));
    let _ = conn.poly_fill_rectangle(
        pm,
        gc,
        &[Rectangle {
            x: 0,
            y: 0,
            width: w,
            height: h,
        }],
    );
    let _ = conn.change_gc(
        gc,
        &x11rb::protocol::xproto::ChangeGCAux::new().foreground(1),
    );
    let d = (r.saturating_mul(2)).min(w).min(h);
    let rx = w.saturating_sub(d) as i16;
    let by = h.saturating_sub(d) as i16;
    let _ = conn.poly_fill_arc(
        pm,
        gc,
        &[
            Arc { x: 0, y: 0, width: d, height: d, angle1: 0, angle2: 360 * 64 },
            Arc { x: rx, y: 0, width: d, height: d, angle1: 0, angle2: 360 * 64 },
            Arc { x: 0, y: by, width: d, height: d, angle1: 0, angle2: 360 * 64 },
            Arc { x: rx, y: by, width: d, height: d, angle1: 0, angle2: 360 * 64 },
        ],
    );
    let mut rects = Vec::with_capacity(2);
    if w > d {
        rects.push(Rectangle {
            x: r as i16,
            y: 0,
            width: w - d,
            height: h,
        });
    }
    if h > d {
        rects.push(Rectangle {
            x: 0,
            y: r as i16,
            width: w,
            height: h - d,
        });
    }
    if !rects.is_empty() {
        let _ = conn.poly_fill_rectangle(pm, gc, &rects);
    }
    let ok = conn
        .shape_mask(shape::SO::SET, shape::SK::BOUNDING, win, 0, 0, pm)
        .is_ok();
    let _ = conn.free_gc(gc);
    let _ = conn.free_pixmap(pm);
    if clickthrough {
        apply_clickthrough(conn, win) && ok
    } else {
        ok
    }
}

/// Capture the exact live desktop/game rectangle `(wx, wy, cw, ch)` from the X11 root window
/// before mapping `panel_win` and apply a fast 2-pass separable frosted glass blur.
/// Gracefully returns `None` on unsupported byte orders, off-screen/headless errors, or BadMatch.
fn capture_blurred_backdrop(
    conn: &RustConnection,
    screen_num: usize,
    wx: i32,
    wy: i32,
    cw: u32,
    ch: u32,
    scale: f32,
) -> Option<Vec<u8>> {
    if cw == 0 || ch == 0 || conn.setup().image_byte_order != ImageOrder::LSB_FIRST {
        return None;
    }
    let screen = conn.setup().roots.get(screen_num)?;
    let rw = i32::from(screen.width_in_pixels);
    let rh = i32::from(screen.height_in_pixels);
    let rx0 = wx.max(0);
    let ry0 = wy.max(0);
    let rx1 = (wx.saturating_add(cw as i32)).min(rw);
    let ry1 = (wy.saturating_add(ch as i32)).min(rh);
    if rx0 >= rx1 || ry0 >= ry1 {
        return None;
    }
    let gw = (rx1 - rx0) as u16;
    let gh = (ry1 - ry0) as u16;
    let img = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            screen.root,
            rx0 as i16,
            ry0 as i16,
            gw,
            gh,
            u32::MAX,
        )
        .ok()?
        .reply()
        .ok()?;
    let row_bytes = usize::from(gw).checked_mul(4)?;
    let needed_src = row_bytes.checked_mul(usize::from(gh))?;
    if img.depth < 24 || img.data.len() < needed_src {
        return None;
    }
    let radius = (5.0 * scale).round().clamp(4.0, 14.0) as usize;
    let blurred = if rx0 == wx && ry0 == wy && u32::from(gw) == cw && u32::from(gh) == ch {
        draw::frosted_blur_bgra(&img.data, cw, ch, radius)
    } else {
        let total = (cw as usize).checked_mul(ch as usize)?.checked_mul(4)?;
        let mut buf = vec![0u8; total];
        for px in buf.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[18, 12, 9, 255]);
        }
        let ox = (rx0 - wx) as usize;
        let oy = (ry0 - wy) as usize;
        for y in 0..usize::from(gh) {
            let src_off = y * row_bytes;
            let dst_off = ((oy + y) * (cw as usize) + ox) * 4;
            buf[dst_off..dst_off + row_bytes]
                .copy_from_slice(&img.data[src_off..src_off + row_bytes]);
        }
        draw::frosted_blur_bgra(&buf, cw, ch, radius)
    };
    if blurred.is_empty() {
        None
    } else {
        Some(blurred)
    }
}

fn is_fullscreen_active(conn: &RustConnection, res: &UiRes) -> bool {
    let Some(atom) = res.fullscreen_active_atom else {
        return false;
    };
    let Some(screen) = conn.setup().roots.get(res.screen_num) else {
        return false;
    };
    let Ok(prop_c) = conn.get_property(
        false,
        screen.root,
        atom,
        AtomEnum::CARDINAL,
        0,
        1,
    ) else {
        return false;
    };
    prop_c
        .reply()
        .ok()
        .and_then(|r| r.value32().and_then(|mut it| it.next()))
        .is_some_and(|v| v == 1)
}

/// Resize/crop an existing blurred panel backdrop without unmapping `panel_win` (so active
/// keyboard & pointer grabs are never dropped when opening or closing drawers).
fn adapt_panel_backdrop(
    prev: Option<&(i32, i32, u32, u32, Vec<u8>)>,
    wx: i32,
    wy: i32,
    cw: u32,
    ch: u32,
) -> Option<(i32, i32, u32, u32, Vec<u8>)> {
    let (bx, by, bw, bh, src) = prev?;
    if *bw == 0 || *bh == 0 || cw == 0 || ch == 0 {
        return None;
    }
    let expected_src = (*bw as usize).checked_mul(*bh as usize)?.checked_mul(4)?;
    if src.len() < expected_src {
        return None;
    }
    let total = (cw as usize).checked_mul(ch as usize)?.checked_mul(4)?;
    let mut dst = vec![0u8; total];
    let bw_i = *bw as i32;
    let bh_i = *bh as i32;
    let cw_u = cw as usize;
    for ny in 0..ch as i32 {
        let sy = (wy + ny - *by).clamp(0, bh_i - 1) as usize;
        let src_row = sy * (*bw as usize);
        let dst_row = (ny as usize) * cw_u;
        for nx in 0..cw as i32 {
            let sx = (wx + nx - *bx).clamp(0, bw_i - 1) as usize;
            let soff = (src_row + sx) * 4;
            let doff = (dst_row + nx as usize) * 4;
            dst[doff..doff + 4].copy_from_slice(&src[soff..soff + 4]);
        }
    }
    Some((wx, wy, cw, ch, dst))
}

/// Detect the active window's friendly app/game name via `_NET_ACTIVE_WINDOW` -> `WM_CLASS`,
/// falling back cleanly to `"Desktop"`.
fn active_game_name(conn: &RustConnection, screen_num: usize) -> String {
    let root = conn.setup().roots[screen_num].root;
    let Ok(atom_c) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW") else {
        return "Desktop".to_string();
    };
    let Ok(atom_r) = atom_c.reply() else {
        return "Desktop".to_string();
    };
    let Ok(prop_c) = conn.get_property(false, root, atom_r.atom, AtomEnum::WINDOW, 0, 1) else {
        return "Desktop".to_string();
    };
    let Some(win) = prop_c
        .reply()
        .ok()
        .and_then(|r| r.value32().and_then(|mut it| it.next()))
        .filter(|&w| w != 0 && w != root)
    else {
        return "Desktop".to_string();
    };
    if let Ok(cls_c) = conn.get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 128) {
        if let Ok(cls_r) = cls_c.reply() {
            let parts: Vec<String> = cls_r
                .value
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).trim().to_string())
                .collect();
            let cand = parts.get(1).or_else(|| parts.first()).cloned().unwrap_or_default();
            let low = cand.to_ascii_lowercase();
            if !cand.is_empty()
                && !low.contains("nfua-overlay")
                && !low.contains("xfdesktop")
                && !low.contains("nfua-desktop")
                && !low.contains("nfua-taskbar")
            {
                return capture::safe_game_name(&cand);
            }
        }
    }
    "Desktop".to_string()
}

/// Acquire RAII keyboard & pointer grabs with short retry for Desktop double-click / hotkey races
/// (when the WM or desktop briefly holds an implicit button/key grab for ~50–150 ms).
fn acquire_panel_grabs<'a>(
    conn: &'a RustConnection,
    win: u32,
    no_grab: bool,
) -> (
    Option<KeyboardGrabGuard<'a, RustConnection>>,
    Option<PointerGrabGuard<'a, RustConnection>>,
) {
    if no_grab {
        let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, CURRENT_TIME);
        let _ = conn.flush();
        return (None, None);
    }
    let ptr_mask = EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::ENTER_WINDOW
        | EventMask::LEAVE_WINDOW;
    let mut kb: Option<KeyboardGrabGuard<'a, RustConnection>> = None;
    let mut ptr: Option<PointerGrabGuard<'a, RustConnection>> = None;
    for attempt in 0..12 {
        if kb.is_none() {
            kb = KeyboardGrabGuard::acquire(conn, win, true).ok().flatten();
        }
        if ptr.is_none() {
            ptr = PointerGrabGuard::acquire(conn, win, true, ptr_mask)
                .ok()
                .flatten();
        }
        if kb.is_some() && ptr.is_some() {
            break;
        }
        if attempt + 1 < 12 {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    if kb.is_none() {
        let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, CURRENT_TIME);
        let _ = conn.flush();
    }
    (kb, ptr)
}

/// Create a zero-flicker override-redirect window with `BackPixmap::NONE` & `NorthWestGravity`.
fn create_or_window(
    conn: &RustConnection,
    screen_num: usize,
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    mask: EventMask,
) -> Option<(u32, u32)> {
    let screen = &conn.setup().roots[screen_num];
    let win = conn.generate_id().ok()?;
    let gc = conn.generate_id().ok()?;
    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .override_redirect(1)
        .bit_gravity(Gravity::NORTH_WEST)
        .event_mask(mask);
    conn.create_window(
        screen.root_depth,
        win,
        screen.root,
        x,
        y,
        w.max(1),
        h.max(1),
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &aux,
    )
    .ok()?;
    conn.create_gc(gc, win, &CreateGCAux::new()).ok()?;
    window_geom::set_wm_class(conn, win, APP, DISPLAY_NAME);
    window_geom::set_window_title(conn, win, i18n::tr("NFUA Overlay"));
    Some((win, gc))
}

fn write_runtime_flag(path: &PathBuf, active: bool) {
    if active {
        if let Some(p) = path.parent() {
            let _ = fs::create_dir_all(p);
        }
        let _ = fs::write(path, std::process::id().to_string());
    } else {
        let _ = fs::remove_file(path);
    }
}

/// Query capture daemon (`nfua-overlay` socket) STATUS, or fall back to local dry-run state.
fn query_capture_daemon(dry_run: bool, cur: &CaptureState) -> CaptureState {
    if dry_run {
        return cur.clone();
    }
    let sock = ipc::socket_path(APP, false);
    let mut out = CaptureState {
        mic_muted: settings::mic_muted(),
        ..Default::default()
    };
    if let AskResult::Reply(r) = ipc::ask(&sock, "STATUS", Duration::from_millis(350)) {
        if let Ok(v) = serde_json::from_str::<Value>(&r) {
            out.replay = v.get("replay").and_then(Value::as_bool).unwrap_or(false);
            out.waiting = v.get("waiting").and_then(Value::as_bool).unwrap_or(false);
            out.capturing = v.get("capturing").and_then(Value::as_bool).unwrap_or(false);
            out.recording = v.get("recording").and_then(Value::as_bool).unwrap_or(false);
            out.record_seconds = v
                .get("record")
                .and_then(|r| r.get("seconds"))
                .and_then(Value::as_f64)
                .map(|x| x as i64)
                .unwrap_or(0);
            out.ring_seconds = v
                .get("ring_seconds")
                .and_then(Value::as_f64)
                .map(|x| x as i64)
                .unwrap_or(0);
            out.ring_bytes = v.get("ring_bytes").and_then(Value::as_u64).unwrap_or(0);
            out.backend = v
                .get("backend")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            out.mic_muted = v
                .get("mic_muted")
                .and_then(Value::as_bool)
                .unwrap_or(out.mic_muted);
            out.mic_open = v.get("mic_open").and_then(Value::as_bool).unwrap_or(false);
            out.busy = v
                .get("busy")
                .and_then(Value::as_object)
                .map(|m| !m.is_empty())
                .unwrap_or(false);
            out.last_saved = v
                .get("last_saved")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            out.last_error = v
                .get("last_error")
                .and_then(Value::as_str)
                .map(ToString::to_string);
        }
    }
    out
}

fn send_capture_cmd(line: &str) -> (bool, Value) {
    let sock = ipc::socket_path(APP, false);
    if let AskResult::Reply(r) = ipc::ask(&sock, line, Duration::from_secs(3)) {
        if let Some(rest) = r.strip_prefix("OK") {
            let body = rest.trim();
            if body.is_empty() {
                return (true, json!({"done": true}));
            }
            if let Ok(v) = serde_json::from_str::<Value>(body) {
                return (true, v);
            }
            return (true, json!({"done": true, "text": body}));
        }
        let why = r.strip_prefix("ERR ").unwrap_or(&r);
        return (false, json!({"done": false, "why": why}));
    }
    (
        false,
        json!({"done": false, "why": i18n::tr("the capture daemon is not running")}),
    )
}

/// Mutable UI resources separated from `RustConnection` so RAII grab guards can borrow
/// `&RustConnection` continuously across the entire active panel lifetime.
struct UiRes {
    screen_num: usize,
    scale: f32,
    fullscreen_active_atom: Option<Atom>,
    pkeys: PhysicalKeys,
    text: TextEngine,
    icons: OverlayIcons,
    menu_icons: IconLoader,
    cursors: CursorManager,
    wheel: WheelCoalescer,
    panel_win: u32,
    panel_gc: u32,
    panel_surf: ShmSurface,
    panel_shape_key: (u32, u32, u16),
    splash_win: u32,
    splash_gc: u32,
    splash_surf: ShmSurface,
    splash_shaped: bool,
    dot_win: u32,
    dot_gc: u32,
    dot_surf: ShmSurface,
    dot_shaped: bool,
}

impl UiRes {
    fn connect() -> Option<(RustConnection, Self)> {
        let (conn, screen_num) = RustConnection::connect(None).ok()?;
        let fullscreen_active_atom = conn
            .intern_atom(false, b"_NFUA_FULLSCREEN_ACTIVE")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
            .filter(|&a| a != x11rb::NONE);
        let scale = detect_scale_strict(Some(&conn), screen_num);
        let pkeys = PhysicalKeys::from_connection(&conn);
        let mut text = TextEngine::new(None)?;
        text.set_mode(match shell_theme::font_smoothing() {
            FontSmoothing::Off => TextMode::HardPixel,
            FontSmoothing::On => TextMode::Smooth,
        });
        let panel_mask = EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE;
        let (panel_win, panel_gc) = create_or_window(&conn, screen_num, 0, 0, 100, 100, panel_mask)?;
        let (splash_win, splash_gc) =
            create_or_window(&conn, screen_num, 0, 0, 100, 50, EventMask::EXPOSURE)?;
        let splash_shaped = apply_clickthrough(&conn, splash_win);
        let (dot_win, dot_gc) =
            create_or_window(&conn, screen_num, 0, 0, 100, 32, EventMask::EXPOSURE)?;
        let dot_shaped = apply_clickthrough(&conn, dot_win);

        let panel_surf = ShmSurface::new(&conn);
        let splash_surf = ShmSurface::new(&conn);
        let dot_surf = ShmSurface::new(&conn);
        let cursors = CursorManager::new(&conn, screen_num, scale);
        Some((
            conn,
            Self {
                screen_num,
                scale,
                fullscreen_active_atom,
                pkeys,
                text,
                icons: OverlayIcons::new(),
                menu_icons: IconLoader::new(),
                cursors,
                wheel: WheelCoalescer::new(),
                panel_win,
                panel_gc,
                panel_surf,
                panel_shape_key: (0, 0, 0),
                splash_win,
                splash_gc,
                splash_surf,
                splash_shaped,
                dot_win,
                dot_gc,
                dot_surf,
                dot_shaped,
            },
        ))
    }

    fn reload_theme_and_fonts(&mut self) -> Palette {
        i18n::reload_active_locale();
        self.text.set_mode(match shell_theme::font_smoothing() {
            FontSmoothing::Off => TextMode::HardPixel,
            FontSmoothing::On => TextMode::Smooth,
        });
        Palette::load_now()
    }

    fn release_surfaces(&mut self, conn: &RustConnection) {
        self.panel_surf.release(conn);
        self.splash_surf.release(conn);
        self.dot_surf.release(conn);
        self.menu_icons.clear();
        self.text.flush_cache();
        let _ = conn.flush();
        shm_surface::trim_heap();
    }
}

/// The session may first ask whether the screen is locked and then starts a program.
const HOTKEY_ECHO: Duration = Duration::from_millis(600);

struct DaemonCtx {
    dry_run: bool,
    standalone: bool,
    panel_visible: bool,
    splash_visible: bool,
    splash_spec: Option<SplashSpec>,
    splash_geom: [i32; 4],
    splash_until: Option<Instant>,
    dot_visible: bool,
    dot_spec: Option<StatusPillSpec>,
    dot_geom: [i32; 4],
    /// Always `false` in the daemon: the X11 corner preview window is ONLY mapped inside
    /// `settings_win::open_hud_preview_window` when the user explicitly clicks Preview.
    hud_visible: bool,
    hud_state: CornerHudState,
    capture: CaptureController,
    panel: PanelState,
    pal: Palette,
    last_refresh: Instant,
    last_gpu: Instant,
    idle_since: Option<Instant>,
    /// When the own hotkey opened the panel, until the session's `TOGGLE` for that press came.
    hotkey_opened: Option<Instant>,
    idle_quit_ms: u64,
    no_grab: bool,
    /// Cached live X11 frosted backdrop `(wx, wy, cw, ch, blurred_bgra)` captured BEFORE mapping
    /// `panel_win` so hover/click repaints reuse it cleanly without self-capture darkening.
    panel_backdrop: Option<(i32, i32, u32, u32, Vec<u8>)>,
    events: Vec<Value>,
    event_seq: u64,
    /// Shared flag set immediately by `LockWatchListener` on `Locking`/`SessionLock`/`PrepareForSleep`.
    lock_wake_flag: std::sync::Arc<AtomicBool>,
}

impl DaemonCtx {
    fn new(dry_run: bool, standalone: bool) -> Self {
        let cfg = OverlaySettings::load();
        let readonly = settings::readonly_reason(dry_run);
        let pal = Palette::load_now();
        let mut panel = PanelState::new(cfg, readonly, 60.0);
        panel.bench_running = capture::bench_is_running();
        let idle_quit_ms = env::var("NFUA_OVERLAY_PANEL_IDLE_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(IDLE_QUIT_DEFAULT_MS);
        let no_grab = env::var("NFUA_OVERLAY_NO_GRAB")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false);
        Self {
            dry_run,
            standalone,
            panel_visible: false,
            splash_visible: false,
            splash_spec: None,
            splash_geom: [0; 4],
            splash_until: None,
            dot_visible: false,
            dot_spec: None,
            dot_geom: [0; 4],
            hud_visible: false,
            hud_state: CornerHudState::new(160.0),
            capture: CaptureController::new(),
            panel,
            pal,
            last_refresh: Instant::now(),
            last_gpu: Instant::now(),
            idle_since: None,
            hotkey_opened: None,
            idle_quit_ms,
            no_grab,
            panel_backdrop: None,
            events: Vec::new(),
            event_seq: 0,
            lock_wake_flag: std::sync::Arc::new(AtomicBool::new(false)),
        }
    }

    fn is_session_locked(&self) -> bool {
        if self.dry_run {
            return false;
        }
        self.lock_wake_flag.load(Ordering::Acquire) || lockwatch::is_session_locked()
    }

    fn stop_capture_and_hide_on_lock(&mut self, conn: &RustConnection, res: &mut UiRes) -> bool {
        let stopped = self.capture.stop_all_on_lock(&self.panel.cfg);
        self.refresh_capture_state();
        self.hide_splash(conn, res);
        self.hide_status_pill(conn, res);
        if self.panel_visible {
            self.close_panel(conn, res);
        }
        stopped
    }

    fn push_event(&mut self, kind: &str, detail: Value) {
        self.event_seq += 1;
        self.events.push(json!({
            "seq": self.event_seq,
            "kind": kind,
            "detail": detail,
        }));
        if self.events.len() > 100 {
            self.events.remove(0);
        }
    }

    fn splash_json(&self, res: Option<&UiRes>) -> Value {
        let shaped = res.map(|u| u.splash_shaped).unwrap_or(false);
        if let Some(ref sp) = self.splash_spec {
            sp.state_json(self.splash_visible, shaped, self.splash_geom)
        } else {
            json!({
                "visible": false,
                "kind": null,
                "title": "",
                "subtitle": "",
                "x11_shaped": false,
                "geometry": [],
            })
        }
    }

    fn dot_json(&self, res: Option<&UiRes>) -> Value {
        let shaped = res.map(|u| u.dot_shaped).unwrap_or(false);
        if let Some(ref sp) = self.dot_spec {
            sp.state_json(self.dot_visible, shaped, self.dot_geom)
        } else {
            json!({
                "visible": false,
                "mode": null,
                "text": "",
                "x11_shaped": false,
                "geometry": [],
            })
        }
    }

    fn use_external_daemon(&self) -> bool {
        if self.dry_run
            || self.standalone
            || settings::has_recorder_override()
            || self.capture.is_busy()
        {
            return false;
        }
        let sock = ipc::socket_path(APP, false);
        matches!(
            ipc::ask(&sock, "PING", Duration::from_millis(120)),
            AskResult::Reply(_)
        )
    }

    fn refresh_capture_state(&mut self) {
        if self.dry_run {
            return;
        }
        if self.capture.is_busy() || self.standalone || settings::has_recorder_override() {
            self.panel.cap = self.capture.snapshot(&self.panel.cfg);
        } else if self.use_external_daemon() {
            self.panel.cap = query_capture_daemon(false, &self.panel.cap);
        } else {
            self.panel.cap = self.capture.snapshot(&self.panel.cfg);
        }
        if let Some(ref saved) = self.panel.cap.last_saved {
            self.panel.last_clip = Some(saved.clone());
        } else {
            self.panel.last_clip = settings::last_clip_on_disk();
        }
        self.panel.bench_running = capture::bench_is_running();
    }

    fn replay_status(&self) -> Value {
        let mut st = replay::status_json(
            &self.panel.cfg,
            &self.panel.cap,
            &replay::availability(),
            replay::detect_encoder(),
            true,
        );
        st["saving"] = json!(self.capture.saving());
        st
    }

    /// Put changed replay settings into effect: a running buffer is started again, at once or
    /// when the recording / save in progress is done.
    fn refresh_replay_buffer(&mut self, conn: &RustConnection, res: &mut UiRes) {
        if self.dry_run || !self.capture.replay_outdated(&self.panel.cfg) {
            return;
        }
        let disp = env::var("DISPLAY").unwrap_or_else(|_| ":0".to_string());
        let (scr, _) = query_screen_info(conn, res.screen_num);
        let size = (scr.2.max(2) as u32, scr.3.max(2) as u32);
        let result = self.capture.restart_replay(&self.panel.cfg, &disp, size);
        self.refresh_capture_state();
        if let Err(e) = result {
            self.show_splash(
                conn,
                res,
                "error",
                &json!({"title": i18n::tr("Instant Replay stopped"), "subtitle": e, "tone": "warn", "icon": "replay"}),
            );
        }
        self.sync_status_pill(conn, res);
    }

    /// Serve `REPLAY ...`: the answer says what really happened, not just that it was asked for.
    fn serve_replay(
        &mut self,
        conn: &RustConnection,
        res: &mut UiRes,
        req: replay::Request,
    ) -> String {
        use replay::Request;
        let want = match req {
            Request::Start => true,
            Request::Stop => false,
            Request::Toggle => !self.panel.cap.replay,
            Request::Save(secs) => {
                return match self.save_replay(conn, res, secs) {
                    Ok(ans) => format!("OK {ans}"),
                    Err(e) => format!("ERR {e}"),
                };
            }
            Request::Reload => {
                let before = self.panel.cfg.replay.enabled;
                self.panel.cfg = OverlaySettings::load();
                self.refresh_replay_buffer(conn, res);
                let now = self.panel.cfg.replay.enabled;
                if now == before {
                    return format!("OK {}", json!({"replay": self.panel.cap.replay}));
                }
                now
            }
            Request::Status => return format!("OK {}", self.replay_status()),
        };
        if want != self.panel.cap.replay {
            self.execute_action(conn, res, PanelAction::ToggleReplay, None);
        }
        if want != self.panel.cap.replay {
            let why = self
                .panel
                .cap
                .last_error
                .as_deref()
                .unwrap_or_else(|| i18n::tr("Instant Replay failed"));
            return format!("ERR {why}");
        }
        format!("OK {}", json!({"replay": want, "seconds": self.panel.cfg.replay_seconds}))
    }

    fn save_replay(
        &mut self,
        conn: &RustConnection,
        res: &mut UiRes,
        secs: Option<i64>,
    ) -> Result<Value, String> {
        let result = if self.dry_run {
            let dur = secs.unwrap_or(self.panel.cfg.replay_seconds);
            Ok(("replay_saved", json!({"seconds": dur, "filename": "Replay_clip.mp4"})))
        } else if self.use_external_daemon() {
            let cmd = match secs {
                Some(s) => format!("SAVE {s}"),
                None => "SAVE".to_string(),
            };
            match send_capture_cmd(&cmd) {
                (true, ans) => Ok(("replay_saved", ans)),
                (false, ans) => Err(ans
                    .get("why")
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| i18n::tr("Replay save failed"))
                    .to_string()),
            }
        } else {
            let game = active_game_name(conn, res.screen_num);
            // "Replay saved" follows when the file is there (`CaptureEvent::ReplaySaved`).
            self.capture
                .save_replay(&self.panel.cfg, secs, &game)
                .map(|ans| ("replay_saving", ans))
        };
        match result {
            Ok((kind, ans)) => {
                self.refresh_capture_state();
                self.show_splash(conn, res, kind, &ans);
                Ok(ans)
            }
            Err(e) => {
                self.panel.cap.last_error = Some(e.clone());
                self.show_splash(
                    conn,
                    res,
                    "error",
                    &json!({"title": i18n::tr("Replay not saved"), "subtitle": e, "tone": "warn", "icon": "replay"}),
                );
                Err(e)
            }
        }
    }

    fn should_suppress_splash(&self, fullscreen_active: bool) -> bool {
        self.is_session_locked() || fullscreen_active
    }

    fn needs_background_tick(&self, state_changed: bool) -> bool {
        state_changed
            || self.capture.is_busy()
            || self.capture.saving()
            || self.panel.cap.recording
            || self.panel.cap.replay
            || self.panel.cap.capturing
            || self.dot_visible
            || self.splash_visible
    }

    fn sync_status_pill(&mut self, conn: &RustConnection, res: &mut UiRes) {
        let spec_opt = StatusPillSpec::from_capture(
            self.panel.cap.recording,
            self.panel.cap.replay,
            self.panel.cap.capturing,
            self.panel.cap.record_seconds,
            self.panel.cap.mic_open,
            self.panel.cap.mic_muted,
            &self.panel.cfg.dot,
        );
        let Some(spec) = spec_opt else {
            self.hide_status_pill(conn, res);
            return;
        };
        if self.is_session_locked() || is_fullscreen_active(conn, res) {
            self.hide_status_pill(conn, res);
            return;
        }
        if self.dot_visible && self.dot_spec.as_ref() == Some(&spec) {
            return;
        }
        let (scr, _) = query_screen_info(conn, res.screen_num);
        let scale = detect_scale_strict(Some(conn), res.screen_num);
        res.scale = scale;
        let (w, h) = spec.measure(&mut res.text, scale);
        let (x, y) = spec.place(&self.panel.cfg.dot, scr, (w as i32, h as i32), scale);
        res.dot_surf.ensure_size(conn, w, h);
        spec.render(
            &mut res.dot_surf,
            &mut res.text,
            &mut res.icons,
            &self.pal,
            &self.panel.cfg,
            scale,
        );
        res.dot_shaped = apply_pill_shape(conn, res.dot_win, w as u16, h as u16);
        let _ = conn.configure_window(
            res.dot_win,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .width(w)
                .height(h)
                .stack_mode(StackMode::ABOVE),
        );
        if !self.dot_visible {
            let _ = conn.map_window(res.dot_win);
        }
        let depth = conn.setup().roots[res.screen_num].root_depth;
        let _ = res.dot_surf.present(conn, res.dot_win, res.dot_gc, depth);
        let _ = conn.flush();
        self.dot_spec = Some(spec);
        self.dot_geom = [x, y, w as i32, h as i32];
        self.dot_visible = true;
        self.idle_since = None;
    }

    fn hide_status_pill(&mut self, conn: &RustConnection, res: &mut UiRes) {
        if self.dot_visible {
            let _ = conn.unmap_window(res.dot_win);
            res.dot_surf.release(conn);
            let _ = conn.flush();
        }
        self.dot_visible = false;
        self.dot_spec = None;
        if !self.panel_visible && !self.splash_visible && !self.hud_visible && !self.capture.is_busy()
        {
            res.release_surfaces(conn);
        }
    }

    fn tick_capture_and_overlays(&mut self, conn: &RustConnection, res: &mut UiRes) -> bool {
        let mut changed = false;
        if !self.dry_run && self.is_session_locked() {
            // Immediately stop active recording, tear down replay buffer, and kill MicLoopback
            // BEFORE hiding the pill so capture never continues silently across the lock screen.
            if self.stop_capture_and_hide_on_lock(conn, res) {
                changed = true;
            }
            return changed;
        }
        if !self.dry_run {
            let events = self.capture.tick(&self.panel.cfg);
            for ev in events {
                changed = true;
                match ev {
                    CaptureEvent::RecordingSaved {
                        path,
                        seconds,
                        game,
                    } => {
                        self.panel.last_clip = Some(path.clone());
                        self.show_splash(
                            conn,
                            res,
                            "recording_saved",
                            &json!({"path": path, "seconds": seconds, "game": game}),
                        );
                    }
                    CaptureEvent::ReplaySaved {
                        path,
                        seconds,
                        game,
                    } => {
                        self.panel.last_clip = Some(path.clone());
                        self.show_splash(
                            conn,
                            res,
                            "replay_saved",
                            &json!({"path": path, "seconds": seconds, "game": game}),
                        );
                    }
                    CaptureEvent::ScreenshotSaved { path } => {
                        self.panel.last_clip = Some(path.clone());
                        self.show_splash(conn, res, "screenshot_saved", &json!({"path": path}));
                    }
                    CaptureEvent::Error { title, message } => {
                        self.panel.cap.last_error = Some(message.clone());
                        self.show_splash(
                            conn,
                            res,
                            "error",
                            &json!({"title": title, "subtitle": message, "tone": "warn", "icon": "record"}),
                        );
                    }
                }
            }
            let prev_rec = self.panel.cap.recording;
            let prev_secs = self.panel.cap.record_seconds;
            let prev_rep = self.panel.cap.replay;
            self.refresh_replay_buffer(conn, res);
            self.refresh_capture_state();
            if self.panel.cap.recording != prev_rec
                || self.panel.cap.record_seconds != prev_secs
                || self.panel.cap.replay != prev_rep
            {
                changed = true;
            }
        }
        if self.splash_visible && is_fullscreen_active(conn, res) {
            self.hide_splash(conn, res);
        }
        self.sync_status_pill(conn, res);
        changed
    }

    fn paint_panel(&mut self, conn: &RustConnection, res: &mut UiRes, map_and_raise: bool) {
        let (scr, hz) = query_screen_info(conn, res.screen_num);
        self.panel.monitor_hz = hz;
        let scale = detect_scale_strict(Some(conn), res.screen_num);
        res.scale = scale;
        let (pw, ph) = self.panel.compute_size(scale, true);
        let (raw_x, raw_y) = self
            .panel
            .compute_position(scr, (pw as i32, ph as i32), scale);
        let (wx, wy, cw, ch) = window_geom::clamp_to_workarea(
            conn,
            res.screen_num,
            raw_x,
            raw_y,
            pw,
            ph,
            pw,
            ph,
        );
        self.panel.win_x = wx;
        self.panel.win_y = wy;
        self.panel.win_w = cw;
        self.panel.win_h = ch;

        let backdrop_matches = self
            .panel_backdrop
            .as_ref()
            .is_some_and(|(bx, by, bw, bh, _)| *bx == wx && *by == wy && *bw == cw && *bh == ch);
        let need_map = map_and_raise;
        if !backdrop_matches {
            if self.panel_visible && !need_map {
                // Keep `panel_win` mapped so modal keyboard & pointer grabs stay intact during
                // resize (e.g. toggling a drawer); reuse/clamp the existing blurred backdrop.
                if let Some(adapted) =
                    adapt_panel_backdrop(self.panel_backdrop.as_ref(), wx, wy, cw, ch)
                {
                    self.panel_backdrop = Some(adapted);
                }
            } else {
                self.panel_backdrop =
                    capture_blurred_backdrop(conn, res.screen_num, wx, wy, cw, ch, scale)
                        .map(|px| (wx, wy, cw, ch, px));
            }
        }

        res.panel_surf.ensure_size(conn, cw, ch);
        let backdrop_slice = self
            .panel_backdrop
            .as_ref()
            .and_then(|(bx, by, bw, bh, px)| {
                if *bx == wx && *by == wy && *bw == cw && *bh == ch {
                    Some(px.as_slice())
                } else {
                    None
                }
            });
        self.panel.render(
            &mut res.panel_surf,
            &mut res.text,
            &mut res.icons,
            &self.pal,
            backdrop_slice,
            scale,
            true,
        );

        let r_win = ModernTokens::radius_px(
            self.pal.tok.r_window,
            cw as i32,
            ch as i32,
            scale,
        ) as u16;
        let shape_key = (cw, ch, r_win);
        if res.panel_shape_key != shape_key {
            let _ = apply_rounded_shape(conn, res.panel_win, cw as u16, ch as u16, r_win, false);
            res.panel_shape_key = shape_key;
        }

        let mut cfg_aux = ConfigureWindowAux::new()
            .x(wx)
            .y(wy)
            .width(cw)
            .height(ch);
        if need_map {
            cfg_aux = cfg_aux.stack_mode(StackMode::ABOVE);
        }
        let _ = conn.configure_window(res.panel_win, &cfg_aux);
        if need_map {
            let _ = conn.map_window(res.panel_win);
        }
        let depth = conn.setup().roots[res.screen_num].root_depth;
        let _ = res
            .panel_surf
            .present(conn, res.panel_win, res.panel_gc, depth);
        let _ = conn.flush();
    }

    fn show_splash(&mut self, conn: &RustConnection, res: &mut UiRes, kind: &str, data: &Value) {
        let fs_active = is_fullscreen_active(conn, res);
        if self.should_suppress_splash(fs_active) {
            if fs_active && self.splash_visible {
                self.hide_splash(conn, res);
            }
            return;
        }
        self.pal = res.reload_theme_and_fonts();
        let spec = SplashSpec::from_event(kind, data, &self.panel.cfg);
        let (scr, _) = query_screen_info(conn, res.screen_num);
        let scale = res.scale;
        let (w, h) = spec.measure(&mut res.text, scale);
        let corner = data
            .get("corner")
            .and_then(Value::as_str)
            .unwrap_or(&self.panel.cfg.dot);
        let (x, y) = spec.place(corner, scr, (w as i32, h as i32), scale);

        res.splash_surf.ensure_size(conn, w, h);
        spec.render(
            &mut res.splash_surf,
            &mut res.text,
            &mut res.icons,
            &self.pal,
            scale,
        );
        let r_splash =
            ModernTokens::radius_px(self.pal.tok.r_card, w as i32, h as i32, scale) as u16;
        res.splash_shaped =
            apply_rounded_shape(conn, res.splash_win, w as u16, h as u16, r_splash, true);

        let _ = conn.configure_window(
            res.splash_win,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .width(w)
                .height(h)
                .stack_mode(StackMode::ABOVE),
        );
        let _ = conn.map_window(res.splash_win);
        let depth = conn.setup().roots[res.screen_num].root_depth;
        let _ = res
            .splash_surf
            .present(conn, res.splash_win, res.splash_gc, depth);
        let _ = conn.flush();

        let dur = data
            .get("duration_ms")
            .and_then(Value::as_u64)
            .unwrap_or(SPLASH_DURATION_MS);
        self.splash_spec = Some(spec);
        self.splash_geom = [x, y, w as i32, h as i32];
        self.splash_visible = true;
        self.splash_until = Some(Instant::now() + Duration::from_millis(dur));
        write_runtime_flag(&settings::splash_flag_path(), true);
    }

    fn hide_splash(&mut self, conn: &RustConnection, res: &mut UiRes) {
        if self.splash_visible {
            let _ = conn.unmap_window(res.splash_win);
            res.splash_surf.release(conn);
            let _ = conn.flush();
        }
        self.splash_visible = false;
        self.splash_until = None;
        write_runtime_flag(&settings::splash_flag_path(), false);
        if !self.panel_visible && !self.hud_visible && !self.dot_visible && !self.capture.is_busy()
        {
            res.release_surfaces(conn);
        }
    }

    /// Cycle Performance HUD (`off -> minimal -> full -> off`) and atomically sync MangoHud.conf.
    /// Never maps any X11 corner window on desktop or over fullscreen games.
    fn cycle_hud_mode_at(&mut self, cfg_path: &Path, mango_path: &Path) -> &'static str {
        let (patch, next_mode) = settings::cycle_hud_mode_patch(&self.panel.cfg);
        let _ = settings::apply_settings_at(cfg_path, mango_path, patch);
        self.panel.cfg = OverlaySettings::from_path(cfg_path);
        self.hud_visible = false;
        self.panel.hud_visible = false;
        self.push_event(
            "hud_mode",
            json!({
                "mode": next_mode,
                "preset": self.panel.cfg.hud_preset,
                "hud_start": self.panel.cfg.hud_start,
            }),
        );
        next_mode
    }

    fn cycle_hud_mode(&mut self) -> &'static str {
        let cfg_p = settings::settings_path();
        let mango_p = settings::mango_conf_path();
        self.cycle_hud_mode_at(&cfg_p, &mango_p)
    }

    fn set_hud_mode_at(&mut self, mode: &str, cfg_path: &Path, mango_path: &Path) {
        let mut m = Map::new();
        match mode {
            "off" => {
                m.insert("hud_start".into(), json!("hidden"));
            }
            "minimal" => {
                if matches!(self.panel.cfg.hud_preset.as_str(), "pro" | "detailed" | "custom") {
                    m.insert("hud_full_preset".into(), json!(self.panel.cfg.hud_preset));
                }
                m.insert("hud_preset".into(), json!("minimal"));
                m.insert("hud_start".into(), json!("shown"));
            }
            _ => {
                if self.panel.cfg.hud_preset == "minimal" {
                    let full = if matches!(
                        self.panel.cfg.hud_full_preset.as_str(),
                        "pro" | "detailed" | "custom"
                    ) {
                        self.panel.cfg.hud_full_preset.as_str()
                    } else {
                        "pro"
                    };
                    m.insert("hud_preset".into(), json!(full));
                }
                m.insert("hud_start".into(), json!("shown"));
            }
        }
        let _ = settings::apply_settings_at(cfg_path, mango_path, m);
        self.panel.cfg = OverlaySettings::from_path(cfg_path);
        self.hud_visible = false;
        self.panel.hud_visible = false;
        self.push_event(
            "hud_mode",
            json!({
                "mode": self.panel.hud_mode(),
                "preset": self.panel.cfg.hud_preset,
                "hud_start": self.panel.cfg.hud_start,
            }),
        );
    }

    fn set_hud_mode(&mut self, mode: &str) {
        let cfg_p = settings::settings_path();
        let mango_p = settings::mango_conf_path();
        self.set_hud_mode_at(mode, &cfg_p, &mango_p);
    }

    fn open_panel(&mut self, conn: &RustConnection, res: &mut UiRes) {
        if !self.dry_run && lockwatch::is_session_locked() {
            return;
        }
        self.idle_since = None;
        self.pal = res.reload_theme_and_fonts();
        self.panel.cfg = OverlaySettings::load();
        self.panel.bench_cfg = settings::BenchSettings::load();
        self.panel.recorder = replay::availability();
        self.refresh_capture_state();
        self.panel.gpu = gpu::probe_gpu();
        self.panel.set_drawer(None);
        self.panel.select_key(if self.panel.replay_unavailable() {
            "replay_install"
        } else {
            "replay_toggle"
        });
        self.panel.clear_kbd_focus();
        self.panel_backdrop = None;
        self.panel_visible = true;
        self.last_refresh = Instant::now();
        self.last_gpu = Instant::now();
        self.paint_panel(conn, res, true);
        self.sync_status_pill(conn, res);
        write_runtime_flag(&settings::panel_flag_path(), true);
    }

    fn close_panel(&mut self, conn: &RustConnection, res: &mut UiRes) {
        self.panel_visible = false;
        self.panel.grabbed = false;
        self.panel.mouse_grabbed = false;
        self.panel.hover_key = None;
        self.panel.pressed_key = None;
        self.panel.clear_kbd_focus();
        self.panel.active_drag_slider = None;
        self.panel.set_drawer(None);
        let _ = conn.unmap_window(res.panel_win);
        res.panel_surf.release(conn);
        self.panel_backdrop = None;
        res.menu_icons.clear();
        res.text.flush_cache();
        let _ = conn.flush();
        shm_surface::trim_heap();
        write_runtime_flag(&settings::panel_flag_path(), false);
        if !self.splash_visible
            && !self.hud_visible
            && !self.dot_visible
            && !self.capture.is_busy()
        {
            res.release_surfaces(conn);
            if !self.standalone && self.idle_quit_ms > 0 {
                self.idle_since = Some(Instant::now());
            }
        }
    }

    fn execute_action(
        &mut self,
        conn: &RustConnection,
        res: &mut UiRes,
        action: PanelAction,
        close_if_leaf_key: Option<&str>,
    ) {
        if let Some(k) = close_if_leaf_key {
            if LEAVES.contains(&k) && self.panel_visible {
                self.close_panel(conn, res);
            }
        }
        let disp = env::var("DISPLAY").unwrap_or_else(|_| ":0".to_string());
        let (scr_i, _) = query_screen_info(conn, res.screen_num);
        let scr_u = (scr_i.0, scr_i.1, scr_i.2.max(2) as u32, scr_i.3.max(2) as u32);
        let game = active_game_name(conn, res.screen_num);

        match action {
            PanelAction::None => {}
            PanelAction::ClosePanel => {
                self.close_panel(conn, res);
            }
            PanelAction::ToggleReplay => {
                if self.dry_run {
                    self.panel.cap.replay = !self.panel.cap.replay;
                    self.panel.cap.capturing = self.panel.cap.replay;
                    self.panel.cap.ring_seconds = if self.panel.cap.replay { 45 } else { 0 };
                    self.panel.cap.ring_bytes = if self.panel.cap.replay {
                        180 * 1024 * 1024
                    } else {
                        0
                    };
                    let kind = if self.panel.cap.replay {
                        "replay_on"
                    } else {
                        "replay_off"
                    };
                    self.show_splash(
                        conn,
                        res,
                        kind,
                        &json!({"seconds": self.panel.cfg.replay_seconds}),
                    );
                    self.sync_status_pill(conn, res);
                } else if self.use_external_daemon() {
                    let (ok, ans) = send_capture_cmd("REPLAY toggle");
                    if ok {
                        let on = ans.get("replay").and_then(Value::as_bool).unwrap_or(false);
                        self.show_splash(
                            conn,
                            res,
                            if on { "replay_on" } else { "replay_off" },
                            &ans,
                        );
                    } else {
                        let why = ans
                            .get("why")
                            .and_then(Value::as_str)
                            .unwrap_or_else(|| i18n::tr("Instant Replay failed"));
                        self.panel.cap.last_error = Some(why.to_string());
                        self.show_splash(
                            conn,
                            res,
                            "error",
                            &json!({"title": i18n::tr("Instant Replay failed"), "subtitle": why, "tone": "warn", "icon": "replay"}),
                        );
                    }
                    self.refresh_capture_state();
                    self.sync_status_pill(conn, res);
                } else {
                    let fs_active = is_fullscreen_active(conn, res);
                    match self
                        .capture
                        .toggle_replay(&self.panel.cfg, &disp, scr_u, fs_active)
                    {
                        Ok((on, ans)) => {
                            self.refresh_capture_state();
                            self.show_splash(
                                conn,
                                res,
                                if on { "replay_on" } else { "replay_off" },
                                &ans,
                            );
                            self.sync_status_pill(conn, res);
                        }
                        Err(e) => {
                            self.panel.cap.last_error = Some(e.clone());
                            self.show_splash(
                                conn,
                                res,
                                "error",
                                &json!({"title": i18n::tr("Instant Replay failed"), "subtitle": e, "tone": "warn", "icon": "replay"}),
                            );
                        }
                    }
                }
            }
            PanelAction::SaveReplay(secs) => {
                let _ = self.save_replay(conn, res, secs);
            }
            PanelAction::SetReplaySeconds(secs) => {
                let mut m = Map::new();
                m.insert("replay.seconds".into(), json!(secs));
                let _ = settings::apply_settings(m);
                self.panel.cfg = OverlaySettings::load();
                self.refresh_replay_buffer(conn, res);
            }
            PanelAction::InstallRecorder => {
                if !self.dry_run {
                    if let Err(e) = replay::open_installer() {
                        self.show_splash(
                            conn,
                            res,
                            "error",
                            &json!({"title": i18n::tr("App Installer"), "subtitle": e, "tone": "warn", "icon": "replay"}),
                        );
                    }
                }
            }
            PanelAction::ToggleRecord => {
                if self.dry_run {
                    self.panel.cap.recording = !self.panel.cap.recording;
                    if self.panel.cap.recording {
                        self.panel.cap.record_seconds = 1;
                        self.show_splash(conn, res, "recording_started", &json!({"game": game}));
                    } else {
                        let dur = self.panel.cap.record_seconds;
                        self.panel.cap.record_seconds = 0;
                        self.show_splash(
                            conn,
                            res,
                            "recording_saved",
                            &json!({"seconds": dur, "filename": "Recording.mkv"}),
                        );
                    }
                    self.sync_status_pill(conn, res);
                } else if self.use_external_daemon() {
                    let (ok, ans) = send_capture_cmd("RECORD toggle");
                    if ok {
                        let rec = ans.get("recording").and_then(Value::as_bool).unwrap_or(false);
                        self.show_splash(
                            conn,
                            res,
                            if rec {
                                "recording_started"
                            } else {
                                "recording_saved"
                            },
                            &ans,
                        );
                    } else {
                        let why = ans
                            .get("why")
                            .and_then(Value::as_str)
                            .unwrap_or_else(|| i18n::tr("Recording failed"));
                        self.panel.cap.last_error = Some(why.to_string());
                        self.show_splash(
                            conn,
                            res,
                            "error",
                            &json!({"title": i18n::tr("Recording failed"), "subtitle": why, "tone": "warn", "icon": "record"}),
                        );
                    }
                    self.refresh_capture_state();
                    self.sync_status_pill(conn, res);
                } else {
                    let fs_active = is_fullscreen_active(conn, res);
                    match self
                        .capture
                        .toggle_record(&self.panel.cfg, &disp, scr_u, &game, fs_active)
                    {
                        Ok((rec, ans)) => {
                            self.refresh_capture_state();
                            self.show_splash(
                                conn,
                                res,
                                if rec {
                                    "recording_started"
                                } else {
                                    "recording_saved"
                                },
                                &ans,
                            );
                            self.sync_status_pill(conn, res);
                        }
                        Err(e) => {
                            self.panel.cap.last_error = Some(e.clone());
                            self.show_splash(
                                conn,
                                res,
                                "error",
                                &json!({"title": i18n::tr("Recording failed"), "subtitle": e, "tone": "warn", "icon": "record"}),
                            );
                        }
                    }
                }
            }
            PanelAction::ToggleMic => {
                if self.dry_run {
                    self.panel.cap.mic_muted = !self.panel.cap.mic_muted;
                    settings::set_mic_muted(self.panel.cap.mic_muted);
                    let kind = if self.panel.cap.mic_muted {
                        "mic_muted"
                    } else {
                        "mic_live"
                    };
                    self.show_splash(conn, res, kind, &json!({}));
                    self.sync_status_pill(conn, res);
                } else if self.use_external_daemon() {
                    let (ok, ans) = send_capture_cmd("MIC toggle");
                    let muted = if ok {
                        ans.get("mic_muted").and_then(Value::as_bool).unwrap_or(false)
                    } else {
                        self.capture.toggle_mic(&self.panel.cfg)
                    };
                    self.panel.cap.mic_muted = muted;
                    self.show_splash(
                        conn,
                        res,
                        if muted { "mic_muted" } else { "mic_live" },
                        &json!({"mic_muted": muted}),
                    );
                    self.sync_status_pill(conn, res);
                } else {
                    let muted = self.capture.toggle_mic(&self.panel.cfg);
                    self.refresh_capture_state();
                    self.show_splash(
                        conn,
                        res,
                        if muted { "mic_muted" } else { "mic_live" },
                        &json!({"mic_muted": muted}),
                    );
                    self.sync_status_pill(conn, res);
                }
            }
            PanelAction::Screenshot => {
                let was_open = self.panel_visible;
                if was_open {
                    self.close_panel(conn, res);
                }
                let _ = x11rb::wrapper::ConnectionExt::sync(conn);
                if was_open && !self.dry_run {
                    std::thread::sleep(Duration::from_millis(35));
                }
                if self.dry_run {
                    self.show_splash(
                        conn,
                        res,
                        "screenshot_saved",
                        &json!({"filename": "Screenshot.png"}),
                    );
                } else if let Err(e) = self.capture.spawn_screenshot(&self.panel.cfg, &game) {
                    self.show_splash(
                        conn,
                        res,
                        "error",
                        &json!({"title": i18n::tr("Screenshot failed"), "subtitle": e, "tone": "warn", "icon": "shot"}),
                    );
                }
            }
            PanelAction::OpenSettings(page) => {
                let _ = settings_win::open_settings_window(page.as_deref(), self.dry_run);
                self.panel.cfg = OverlaySettings::load();
                self.panel.bench_cfg = settings::BenchSettings::load();
                self.panel.bench_running = capture::bench_is_running();
                self.push_event("settings_closed", json!({"page": page}));
            }
            PanelAction::OpenBenchmarks => {
                let _ = bench::open_benchmarks_window(self.dry_run);
                self.push_event("benchmarks_closed", json!({}));
            }
            PanelAction::OpenHudPreview => {
                let _ = settings_win::open_hud_preview_window(self.dry_run);
                self.panel.cfg = OverlaySettings::load();
                self.push_event("hud_preview_closed", json!({}));
            }
            PanelAction::OpenLastClip => {
                if !self.dry_run {
                    if let Some(ref p) = self.panel.last_clip {
                        let opener =
                            env::var("NFUA_OVERLAY_OPEN").unwrap_or_else(|_| "xdg-open".into());
                        let mut cmd = Command::new(opener);
                        cmd.arg(p)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null());
                        let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
                    }
                }
            }
            PanelAction::OpenFolder => {
                if !self.dry_run {
                    let folder = self
                        .panel
                        .last_clip
                        .as_deref()
                        .and_then(|p| Path::new(p).parent().map(Path::to_path_buf))
                        .unwrap_or_else(|| settings::clips_root(&self.panel.cfg));
                    let _ = fs::create_dir_all(&folder);
                    let opener =
                        env::var("NFUA_OVERLAY_OPEN").unwrap_or_else(|_| "xdg-open".into());
                    let mut cmd = Command::new(opener);
                    cmd.arg(folder)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
                }
            }
            PanelAction::CycleHud | PanelAction::ToggleHud => {
                self.cycle_hud_mode();
            }
            PanelAction::ToggleBench => {
                if self.dry_run {
                    self.panel.bench_running = !self.panel.bench_running;
                    if self.panel.bench_running {
                        self.show_splash(
                            conn,
                            res,
                            "bench_started",
                            &json!({"label": i18n::tr("Live run")}),
                        );
                    } else {
                        self.show_splash(
                            conn,
                            res,
                            "bench_saved",
                            &json!({"avg_fps": self.hud_state.avg_fps.to_string(), "low1_fps": self.hud_state.low1_fps.to_string()}),
                        );
                    }
                } else {
                    let (started, label) =
                        capture::toggle_bench_state(&self.panel.bench_cfg, &game);
                    self.panel.bench_running = started;
                    if started {
                        self.show_splash(conn, res, "bench_started", &json!({"label": label}));
                    } else {
                        self.show_splash(
                            conn,
                            res,
                            "bench_saved",
                            &json!({"subtitle": label}),
                        );
                    }
                }
            }
            PanelAction::HudPreset(preset) => {
                let mut m = Map::new();
                m.insert("hud_preset".into(), json!(preset));
                let _ = settings::apply_settings(m);
                self.panel.cfg = OverlaySettings::load();
            }
            PanelAction::ApplyFpsCap(val) => {
                let v = val.clamp(0, 1000);
                let cur = self.panel.bench_cfg.fps_limit;
                let mut m = Map::new();
                if v == 0 && cur > 0 {
                    m.insert("fps_cap_last".into(), json!(cur));
                } else if v > 0 {
                    m.insert("fps_cap_last".into(), json!(v));
                }
                if !m.is_empty() {
                    let _ = settings::apply_settings(m);
                    self.panel.cfg = OverlaySettings::load();
                }
                self.panel.bench_cfg.fps_limit = v;
                self.panel.bench_cfg.save_and_sync();
                if v > 0 {
                    self.panel.fps_spin_val = v;
                }
            }
            PanelAction::ToggleFpsCap => {
                let cur = self.panel.bench_cfg.fps_limit;
                if cur > 0 {
                    let mut m = Map::new();
                    m.insert("fps_cap_last".into(), json!(cur));
                    let _ = settings::apply_settings(m);
                    self.panel.bench_cfg.fps_limit = 0;
                    self.panel.bench_cfg.save_and_sync();
                } else {
                    let last = self.panel.cfg.fps_cap_last as i32;
                    let target = if last > 0 {
                        last
                    } else {
                        self.panel.auto_fps_cap()
                    };
                    if last <= 0 {
                        let mut m = Map::new();
                        m.insert("fps_cap_last".into(), json!(target));
                        let _ = settings::apply_settings(m);
                    }
                    self.panel.bench_cfg.fps_limit = target;
                    self.panel.bench_cfg.save_and_sync();
                    self.panel.fps_spin_val = target;
                }
                self.panel.cfg = OverlaySettings::load();
            }
            PanelAction::CycleVsync => {
                let next = match self.panel.bench_cfg.vsync.as_str() {
                    "game" => "off",
                    "off" => "on",
                    _ => "game",
                };
                self.panel.bench_cfg.vsync = next.to_string();
                self.panel.bench_cfg.save_and_sync();
            }
            PanelAction::SetVsync(mode) => {
                let clean = match mode.as_str() {
                    "off" => "off",
                    "on" => "on",
                    _ => "game",
                };
                self.panel.bench_cfg.vsync = clean.to_string();
                self.panel.bench_cfg.save_and_sync();
            }
            PanelAction::SetHudMode(mode) => {
                self.set_hud_mode(&mode);
            }
            PanelAction::SetHudBackdrop(val) => {
                let clean = if val.eq_ignore_ascii_case("card") {
                    "card"
                } else {
                    "transparent"
                };
                let mut m = Map::new();
                m.insert("hud_backdrop".into(), json!(clean));
                let _ = settings::apply_settings(m);
                self.panel.cfg = OverlaySettings::load();
            }
            PanelAction::ToggleHotkeys => {
                let next = !self.panel.cfg.hotkeys_enabled;
                let mut m = Map::new();
                m.insert("hotkeys_enabled".into(), json!(next));
                let _ = settings::apply_settings(m);
                self.panel.cfg = OverlaySettings::load();
            }
            PanelAction::SetHudOpacity(pct) => {
                let v = pct.clamp(0, 100);
                let mut m = Map::new();
                m.insert("hud_opacity".into(), json!(v));
                let _ = settings::apply_settings(m);
                self.panel.cfg = OverlaySettings::load();
            }
            PanelAction::SetHudScale(pct) => {
                let v = pct.clamp(50, 300);
                let mut m = Map::new();
                m.insert("hud_scale".into(), json!(v));
                let _ = settings::apply_settings(m);
                self.panel.cfg = OverlaySettings::load();
            }
            PanelAction::SetMicGain(db) => {
                let v = db.clamp(0, 20);
                let mut m = Map::new();
                m.insert("mic_gain_db".into(), json!(v));
                let _ = settings::apply_settings(m);
                self.panel.cfg = OverlaySettings::load();
                self.capture.set_mic_gain(v);
            }
        }
        if self.panel_visible {
            self.paint_panel(conn, res, false);
        }
    }

    /// The session runs `--toggle` for the same key press the own hotkey just opened the panel with.
    /// That one must not close it again; the next one does.
    fn is_hotkey_echo(&mut self) -> bool {
        self.hotkey_opened.take().is_some_and(|at| at.elapsed() < HOTKEY_ECHO)
    }

    fn dispatch_hotkey_action(
        &mut self,
        conn: &RustConnection,
        res: &mut UiRes,
        action: &str,
    ) {
        self.push_event("hotkey", json!({"action": action}));
        match action {
            "panel" => {
                if self.panel_visible {
                    self.close_panel(conn, res);
                } else {
                    self.open_panel(conn, res);
                    self.hotkey_opened = Some(Instant::now());
                }
            }
            "save_replay" => self.execute_action(conn, res, PanelAction::SaveReplay(None), None),
            "replay" => self.execute_action(conn, res, PanelAction::ToggleReplay, None),
            "replay_off" => {
                if self.panel.cap.replay {
                    self.execute_action(conn, res, PanelAction::ToggleReplay, None);
                }
            }
            "record" => self.execute_action(conn, res, PanelAction::ToggleRecord, None),
            "mic" => self.execute_action(conn, res, PanelAction::ToggleMic, None),
            "screenshot" => self.execute_action(conn, res, PanelAction::Screenshot, None),
            "open_last" => self.execute_action(conn, res, PanelAction::OpenLastClip, None),
            "fps" => self.execute_action(conn, res, PanelAction::CycleHud, None),
            "hud_reset" => {
                self.hud_state = CornerHudState::new(160.0);
            }
            "bench" => self.execute_action(conn, res, PanelAction::ToggleBench, None),
            _ => {}
        }
    }
}

fn build_plan_json(cfg: &OverlaySettings) -> Value {
    let gsr = capture::gsr_binary();
    let ffmpeg = capture::ffmpeg_binary();
    let eff_backend = if cfg.backend == "gsr" {
        "gsr"
    } else if cfg.backend == "ffmpeg" {
        "ffmpeg"
    } else if gsr.is_some() {
        "gsr"
    } else {
        "ffmpeg"
    };
    let (ow, oh) = cfg.out_size(3840, 2160);
    let clips = settings::clips_root(cfg);
    let sample_out = clips.join(format!("Sample.{}", cfg.container));
    let mut audio_tracks = Vec::new();
    if cfg.desktop_audio {
        audio_tracks.push(if cfg.desktop_source.is_empty() {
            "default_output".to_string()
        } else {
            cfg.desktop_source.clone()
        });
    }
    if cfg.mic {
        audio_tracks.push(if cfg.mic_source.is_empty() {
            "default_input".to_string()
        } else {
            cfg.mic_source.clone()
        });
    }
    let gsr_argv = capture::build_gsr_argv(
        cfg,
        (ow, oh),
        &clips,
        &clips,
        &audio_tracks,
        cfg.replay_seconds,
    );
    let encoder = replay::detect_encoder();
    let replay_dir = cfg.replay.dir_path();
    let replay_tracks: Vec<String> = Some(cfg.replay.audio.clone())
        .filter(|a| !a.is_empty())
        .into_iter()
        .chain(cfg.mic.then(|| capture::MIC_NODE.to_string()))
        .collect();
    let replay_argv = replay::build_argv(
        cfg,
        cfg.replay.targets(encoder)[0],
        (ow, oh),
        &replay_dir,
        &clips,
        &replay_tracks,
    );
    let ffmpeg_argv = capture::build_ffmpeg_record_argv(
        cfg,
        &env::var("DISPLAY").unwrap_or_else(|_| ":0".into()),
        (0, 0, ow, oh),
        &sample_out,
    );
    json!({
        "backend": eff_backend,
        "configured_backend": cfg.backend,
        "gsr_path": gsr.map(|p| p.to_string_lossy().into_owned()),
        "ffmpeg_path": ffmpeg.map(|p| p.to_string_lossy().into_owned()),
        "resolution": cfg.resolution,
        "output_size": [ow, oh],
        "fps": cfg.fps,
        "codec": cfg.codec,
        "quality": cfg.quality,
        "bitrate_mbps": cfg.bitrate_now(),
        "container": cfg.container,
        "replay_seconds": cfg.replay_seconds,
        "desktop_audio": cfg.desktop_audio,
        "mic": cfg.mic,
        "separate_tracks": cfg.separate_tracks,
        "desktop_capture": cfg.desktop_capture,
        "folder": clips.to_string_lossy(),
        "gsr_argv": gsr_argv,
        "ffmpeg_argv": ffmpeg_argv,
        "replay_argv": replay_argv,
        "replay_encoder": encoder.map(replay::HwEncoder::label),
    })
}

fn overlay_hit_should_fire(armed: Option<&str>, released_hit: Option<&str>) -> bool {
    matches!((armed, released_hit), (Some(a), Some(r)) if a == r)
}

#[cfg(test)]
fn overlay_close_should_fire(armed: bool, released_hit: Option<&str>) -> bool {
    armed && overlay_hit_should_fire(Some("close"), released_hit)
}

fn keysym_to_nav_name(ks: u32) -> Option<String> {
    match ks {
        XK_ESCAPE => Some("Escape".into()),
        XK_LEFT => Some("Left".into()),
        XK_RIGHT => Some("Right".into()),
        XK_UP => Some("Up".into()),
        XK_DOWN => Some("Down".into()),
        XK_TAB => Some("Tab".into()),
        XK_RETURN | XK_KP_ENTER => Some("Return".into()),
        XK_SPACE => Some("space".into()),
        XK_BACKSPACE => Some("BackSpace".into()),
        XK_DELETE => Some("Delete".into()),
        0x002b => Some("plus".into()),
        0x003d => Some("equal".into()),
        0x002d => Some("minus".into()),
        0x0030..=0x0039 => Some(((ks as u8) as char).to_string()),
        _ => None,
    }
}

fn poll_fds(
    server: &Option<LineServer>,
    conn: Option<&RustConnection>,
    extra_fd: Option<std::os::fd::RawFd>,
    lock_fd: Option<std::os::fd::RawFd>,
    timeout_ms: libc::c_int,
) {
    let mut pfds = Vec::new();
    if let Some(ref srv) = server {
        pfds.push(libc::pollfd {
            fd: srv.listener_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        for cfd in srv.client_fds() {
            pfds.push(libc::pollfd {
                fd: cfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
    }
    if let Some(c) = conn {
        pfds.push(libc::pollfd {
            fd: c.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
    }
    if let Some(fd) = extra_fd {
        if fd >= 0 {
            pfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
    }
    if let Some(fd) = lock_fd {
        if fd >= 0 {
            pfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
    }
    if !pfds.is_empty() {
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
    } else {
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ipc_is_mutating_verb(verb: &str, rest: &str) -> bool {
    match verb {
        "SHOW" | "TOGGLE" | "SPLASH" | "RECORD" | "SAVE" | "MIC" | "BENCH" | "HOTKEY"
        | "HUD_SHOW" | "HUD_HIDE" | "HUD_TOGGLE" | "DRAWER" | "SETTINGS" => true,
        "REPLAY" => replay::parse_request(rest) != Some(replay::Request::Status),
        _ => false,
    }
}

/// Evaluate IPC security gates (test_mode for `KEY`, lockscreen guard, fail-closed peer automation check).
fn check_ipc_gates(
    verb: &str,
    rest: &str,
    peer_pid: u32,
    locked: bool,
    dry_run: bool,
    test_mode: bool,
) -> Option<String> {
    if verb == "KEY" && !test_mode {
        return Some("ERR KEY is only allowed in test mode".to_string());
    }
    if ipc_is_mutating_verb(verb, rest) {
        if locked {
            return Some("ERR session is locked".to_string());
        }
        if !dry_run && !test_mode && ipc::peer_is_automation(peer_pid) {
            return Some("ERR blocked for automation peer".to_string());
        }
    }
    None
}

fn handle_ipc_line(
    line: &str,
    peer_pid: u32,
    ctx: &mut DaemonCtx,
    conn: Option<&RustConnection>,
    res: Option<&mut UiRes>,
    pending_settings: &mut Option<Option<String>>,
) -> String {
    let trimmed = line.trim();
    let (verb, rest) = match trimmed.split_once(' ') {
        Some((v, r)) => (v, r.trim()),
        None => (trimmed, ""),
    };
    let test_mode = paths::in_test() || ctx.dry_run;
    if let Some(err) = check_ipc_gates(
        verb,
        rest,
        peer_pid,
        ctx.is_session_locked(),
        ctx.dry_run,
        test_mode,
    ) {
        return err;
    }
    match verb {
        "PING" => "PONG".to_string(),
        "QUIT" => {
            STOP.store(true, Ordering::SeqCst);
            "OK".to_string()
        }
        "SHOW" => {
            if let (Some(c), Some(r)) = (conn, res) {
                ctx.open_panel(c, r);
            }
            "OK".to_string()
        }
        "HIDE" => {
            if let (Some(c), Some(r)) = (conn, res) {
                ctx.close_panel(c, r);
            }
            "OK".to_string()
        }
        "TOGGLE" => {
            if let (false, Some(c), Some(r)) = (ctx.is_hotkey_echo(), conn, res) {
                if ctx.panel_visible {
                    ctx.close_panel(c, r);
                } else {
                    ctx.open_panel(c, r);
                }
            }
            "OK".to_string()
        }
        "DRAWER" => {
            let d = if rest.is_empty() || rest == "none" {
                None
            } else {
                Drawer::from_str(rest)
            };
            ctx.panel.set_drawer(d);
            if ctx.panel_visible {
                if let (Some(c), Some(r)) = (conn, res) {
                    ctx.paint_panel(c, r, false);
                }
            }
            "OK".to_string()
        }
        "KEY" => {
            if ctx.panel_visible {
                let focus_before = ctx.panel.focus_key.clone();
                let act = ctx.panel.handle_key_name(rest);
                if let (Some(c), Some(r)) = (conn, res) {
                    if act != PanelAction::None {
                        ctx.execute_action(c, r, act, Some(&focus_before));
                    } else {
                        ctx.paint_panel(c, r, false);
                    }
                }
            }
            "OK".to_string()
        }
        "SPLASH" => {
            if let Ok(v) = serde_json::from_str::<Value>(if rest.is_empty() { "{}" } else { rest })
            {
                let kind = v.get("kind").and_then(Value::as_str).unwrap_or("");
                if kind.is_empty() {
                    "ERR missing splash kind".to_string()
                } else {
                    if let (Some(c), Some(r)) = (conn, res) {
                        ctx.show_splash(c, r, kind, &v);
                    }
                    "OK".to_string()
                }
            } else {
                "ERR invalid json".to_string()
            }
        }
        "HUD_SHOW" => {
            if let Some(why) = settings::readonly_reason(ctx.dry_run) {
                return format!("ERR {why}");
            }
            if ctx.panel.hud_mode() == "off" {
                ctx.cycle_hud_mode();
            }
            if ctx.panel_visible {
                if let (Some(c), Some(r)) = (conn, res) {
                    ctx.paint_panel(c, r, false);
                }
            }
            "OK".to_string()
        }
        "HUD_HIDE" => {
            if let Some(why) = settings::readonly_reason(ctx.dry_run) {
                return format!("ERR {why}");
            }
            ctx.set_hud_mode("off");
            if ctx.panel_visible {
                if let (Some(c), Some(r)) = (conn, res) {
                    ctx.paint_panel(c, r, false);
                }
            }
            "OK".to_string()
        }
        "HUD_TOGGLE" => {
            if let Some(why) = settings::readonly_reason(ctx.dry_run) {
                return format!("ERR {why}");
            }
            ctx.cycle_hud_mode();
            if ctx.panel_visible {
                if let (Some(c), Some(r)) = (conn, res) {
                    ctx.paint_panel(c, r, false);
                }
            }
            "OK".to_string()
        }
        "RECORD" => {
            if let Some(why) = settings::readonly_reason(ctx.dry_run) {
                return format!("ERR {why}");
            }
            if let (Some(c), Some(r)) = (conn, res) {
                let want = match rest {
                    "start" => Some(true),
                    "stop" => Some(false),
                    "" | "toggle" => Some(!ctx.panel.cap.recording),
                    _ => None,
                };
                if let Some(w) = want {
                    if w != ctx.panel.cap.recording {
                        ctx.execute_action(c, r, PanelAction::ToggleRecord, None);
                    }
                    return format!(
                        "OK {}",
                        json!({
                            "recording": ctx.panel.cap.recording,
                            "record_seconds": ctx.panel.cap.record_seconds,
                            "file": ctx.panel.last_clip,
                        })
                    );
                }
            }
            "ERR usage: RECORD start|stop|toggle".to_string()
        }
        "REPLAY" => {
            let Some(req) = replay::parse_request(rest) else {
                return "ERR usage: REPLAY on|off|toggle|save [SECONDS]|status|reload".to_string();
            };
            if req == replay::Request::Status {
                return format!("OK {}", ctx.replay_status());
            }
            if let Some(why) = settings::readonly_reason(ctx.dry_run) {
                return format!("ERR {why}");
            }
            match (conn, res) {
                (Some(c), Some(r)) => ctx.serve_replay(c, r, req),
                _ => "ERR no display".to_string(),
            }
        }
        "SAVE" => {
            if let Some(why) = settings::readonly_reason(ctx.dry_run) {
                return format!("ERR {why}");
            }
            if let (Some(c), Some(r)) = (conn, res) {
                let secs = if rest.is_empty() {
                    None
                } else {
                    rest.parse::<f64>().ok().map(|v| v.round() as i64)
                };
                return ctx.serve_replay(c, r, replay::Request::Save(secs));
            }
            "ERR no display".to_string()
        }
        "MIC" => {
            if let Some(why) = settings::readonly_reason(ctx.dry_run) {
                return format!("ERR {why}");
            }
            if let (Some(c), Some(r)) = (conn, res) {
                let want_muted = match rest {
                    "mute" => Some(true),
                    "unmute" => Some(false),
                    "" | "toggle" => Some(!ctx.panel.cap.mic_muted),
                    _ => None,
                };
                if let Some(m) = want_muted {
                    if m != ctx.panel.cap.mic_muted {
                        ctx.execute_action(c, r, PanelAction::ToggleMic, None);
                    }
                    return format!("OK {}", json!({"mic_muted": ctx.panel.cap.mic_muted}));
                }
            }
            "ERR usage: MIC mute|unmute|toggle".to_string()
        }
        "STATE" => {
            let sp = ctx.splash_json(res.as_deref());
            let dt = ctx.dot_json(res.as_deref());
            ctx.panel
                .state_json(ctx.panel_visible, sp, dt, ctx.hud_visible)
                .to_string()
        }
        "STATUS" => json!({
            "running": true,
            "visible": ctx.panel_visible,
            "hud_visible": ctx.hud_visible,
            "hud_mode": ctx.panel.hud_mode(),
            "splash_visible": ctx.splash_visible,
            "dot_visible": ctx.dot_visible,
            "fps": ctx.hud_state.fps,
            "replay": ctx.panel.cap.replay,
            "recording": ctx.panel.cap.recording,
            "record_seconds": ctx.panel.cap.record_seconds,
            "mic_muted": ctx.panel.cap.mic_muted,
            "busy": if ctx.capture.saving() { json!({"saving": true}) } else { json!({}) },
        })
        .to_string(),
        "SETTINGS" => {
            *pending_settings = Some(if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            });
            "OK".to_string()
        }
        "BENCH" => {
            if let (Some(c), Some(r)) = (conn, res) {
                ctx.execute_action(c, r, PanelAction::OpenBenchmarks, None);
            }
            "OK".to_string()
        }
        "HOTKEY" => {
            if let Some(why) = settings::readonly_reason(ctx.dry_run) {
                return format!("ERR {why}");
            }
            if let (Some(c), Some(r)) = (conn, res) {
                ctx.dispatch_hotkey_action(c, r, rest);
                return "OK".to_string();
            }
            if rest == "fps" {
                ctx.cycle_hud_mode();
                return "OK".to_string();
            }
            if rest == "hud_reset" {
                ctx.hud_state = CornerHudState::new(160.0);
                return "OK".to_string();
            }
            "ERR no display".to_string()
        }
        "EVENTS" => {
            let after: u64 = rest.parse().unwrap_or(0);
            let list: Vec<Value> = ctx
                .events
                .iter()
                .filter(|ev| ev.get("seq").and_then(Value::as_u64).unwrap_or(0) > after)
                .cloned()
                .collect();
            format!("OK {}", Value::Array(list))
        }
        _ => "ERR unknown command".to_string(),
    }
}

/// Active panel loop holding RAII keyboard & pointer grabs CONTINUOUSLY while panel is visible.
/// Returning from this function guarantees both grabs are released via `Drop`.
fn run_panel_active_session(
    conn: &RustConnection,
    res: &mut UiRes,
    ctx: &mut DaemonCtx,
    server: &mut Option<LineServer>,
    mut locale_watch: Option<&mut FileWatcher>,
    global_keys: &mut Option<hotkeys::GlobalHotkeyListener>,
    lock_wake_fd: Option<std::os::fd::RawFd>,
) {
    if ctx.is_session_locked() {
        ctx.stop_capture_and_hide_on_lock(conn, res);
        return;
    }
    let (mut kb_guard, mut ptr_guard) = acquire_panel_grabs(conn, res.panel_win, ctx.no_grab);
    ctx.panel.grabbed = kb_guard.is_some();
    ctx.panel.mouse_grabbed = ptr_guard.is_some();
    let mut last_grab_retry = Instant::now();
    let mut pressed_hit: Option<String> = None;
    let mut pending_outside_close: Option<u8> = None;

    while !STOP.load(Ordering::SeqCst) && ctx.panel_visible {
        if ctx.is_session_locked() {
            drop(kb_guard.take());
            drop(ptr_guard.take());
            ctx.stop_capture_and_hide_on_lock(conn, res);
            break;
        }
        // Retry transiently refused grabs (e.g. desktop double-click release still in flight).
        if !ctx.no_grab
            && (kb_guard.is_none() || ptr_guard.is_none())
            && last_grab_retry.elapsed() >= Duration::from_millis(120)
        {
            last_grab_retry = Instant::now();
            if kb_guard.is_none() {
                kb_guard = KeyboardGrabGuard::acquire(conn, res.panel_win, true)
                    .ok()
                    .flatten();
            }
            if ptr_guard.is_none() {
                ptr_guard = PointerGrabGuard::acquire(
                    conn,
                    res.panel_win,
                    true,
                    EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::POINTER_MOTION
                        | EventMask::ENTER_WINDOW
                        | EventMask::LEAVE_WINDOW,
                )
                .ok()
                .flatten();
            }
            ctx.panel.grabbed = kb_guard.is_some();
            ctx.panel.mouse_grabbed = ptr_guard.is_some();
        }

        // 1. ALWAYS drain & apply all pending X11 events FIRST before answering IPC `STATE`
        //    (prevents one-event lag when x11rb buffers events during flush/reply).
        let mut need_close = false;
        let mut open_ctx_menu: Option<(i32, i32)> = None;
        let mut pending_action: Option<(PanelAction, Option<String>)> = None;
        let mut fired_hotkeys: Vec<String> = Vec::new();
        let mut dirty_panel = false;
        let mut latest_motion: Option<(i32, i32)> = None;

        while let Some(ev) = next_x_event(conn) {
            if let Some(ref mut hk) = *global_keys {
                let matched = hk.handle_event(conn, &ev).or_else(|| {
                    if let Event::KeyPress(ref kp) = ev {
                        if kp.event == res.panel_win {
                            return hk.handle_grabbed_keypress(kp);
                        }
                    }
                    None
                });
                if let Some(act) = matched {
                    if act == "panel" {
                        ctx.push_event("hotkey", json!({"action": act}));
                        ctx.hotkey_opened = Some(Instant::now());
                        need_close = true;
                    } else {
                        fired_hotkeys.push(act);
                    }
                    if matches!(ev, Event::KeyPress(_)) {
                        continue;
                    }
                }
            }
            if need_close && matches!(ev, Event::KeyPress(_)) {
                continue;
            }
            match ev {
                Event::Expose(ex) if ex.count == 0 => {
                    let depth = conn.setup().roots[res.screen_num].root_depth;
                    if ex.window == res.panel_win && ctx.panel_visible {
                        let _ = res
                            .panel_surf
                            .present(conn, res.panel_win, res.panel_gc, depth);
                        let _ = conn.flush();
                    } else if ex.window == res.splash_win && ctx.splash_visible {
                        let _ = res
                            .splash_surf
                            .present(conn, res.splash_win, res.splash_gc, depth);
                        let _ = conn.flush();
                    } else if ex.window == res.dot_win && ctx.dot_visible {
                        let _ = res.dot_surf.present(conn, res.dot_win, res.dot_gc, depth);
                        let _ = conn.flush();
                    }
                }
                Event::MotionNotify(mn) => {
                    let mx = (mn.root_x as i32) - ctx.panel.win_x;
                    let my = (mn.root_y as i32) - ctx.panel.win_y;
                    latest_motion = Some((mx, my));
                }
                Event::LeaveNotify(ln) if ln.event == res.panel_win => {
                    if ctx.panel.hover_key.is_some() {
                        ctx.panel.hover_key = None;
                        res.cursors.set(conn, res.panel_win, CursorKind::Arrow);
                        dirty_panel = true;
                    }
                }
                Event::KeyPress(kp) => {
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let ks = res.pkeys.shifted_keysym(kp.detail, shift);
                    if let Some(name) = keysym_to_nav_name(ks) {
                        let focus_before = ctx.panel.focus_key.clone();
                        let act = ctx.panel.handle_key_name(&name);
                        if act == PanelAction::ClosePanel {
                            need_close = true;
                        } else if act != PanelAction::None {
                            pending_action = Some((act, Some(focus_before)));
                        } else {
                            dirty_panel = true;
                        }
                    }
                }
                Event::ButtonPress(bp) => {
                    let px = (bp.root_x as i32) - ctx.panel.win_x;
                    let py = (bp.root_y as i32) - ctx.panel.win_y;
                    let inside = px >= 0
                        && py >= 0
                        && px < ctx.panel.win_w as i32
                        && py < ctx.panel.win_h as i32;
                    if !inside {
                        if bp.detail == 1 || bp.detail == 3 {
                            // Arm close and keep pointer grab until matching ButtonRelease arrives
                            // so the click release is absorbed and never leaks into the game below.
                            pending_outside_close = Some(bp.detail);
                            if pressed_hit.take().is_some() {
                                ctx.panel.pressed_key = None;
                                dirty_panel = true;
                            }
                        }
                        continue;
                    }
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if ctx.panel.readonly.is_none() && res.wheel.accept(dir, bp.time) {
                            let hit = ctx.panel.hit_test(px, py);
                            match hit.as_deref() {
                                Some("fps_cap_spin") => {
                                    let step = if bp.state.contains(KeyButMask::SHIFT) {
                                        5
                                    } else {
                                        1
                                    };
                                    if dir > 0 {
                                        ctx.panel.fps_spin_val =
                                            (ctx.panel.fps_spin_val + step).min(1000);
                                    } else {
                                        ctx.panel.fps_spin_val =
                                            (ctx.panel.fps_spin_val - step).max(0);
                                    }
                                    ctx.panel.select_key("fps_cap_spin");
                                    dirty_panel = true;
                                }
                                Some("hud_opacity_slider") => {
                                    let delta = if dir > 0 { 5 } else { -5 };
                                    let next = (ctx.panel.cfg.hud_opacity + delta).clamp(0, 100);
                                    ctx.panel.cfg.hud_opacity = next;
                                    pending_action =
                                        Some((PanelAction::SetHudOpacity(next), None));
                                    dirty_panel = true;
                                }
                                Some("mic_gain_slider") => {
                                    let delta = if dir > 0 { 1 } else { -1 };
                                    let next = (ctx.panel.cfg.mic_gain_db + delta).clamp(0, 20);
                                    ctx.panel.cfg.mic_gain_db = next;
                                    pending_action = Some((PanelAction::SetMicGain(next), None));
                                    dirty_panel = true;
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }
                    if bp.detail == 3 {
                        open_ctx_menu = Some((bp.root_x as i32, bp.root_y as i32));
                        continue;
                    }
                    if bp.detail == 1 {
                        if let Some(r) = ctx.panel.opacity_slider_rect {
                            if r.contains(px, py) && ctx.panel.readonly.is_none() {
                                let frac = ((px - r.x) as f32 / r.w.max(1) as f32).clamp(0.0, 1.0);
                                ctx.panel.cfg.hud_opacity = (frac * 100.0).round() as i64;
                                ctx.panel.active_drag_slider = Some("hud_opacity");
                                dirty_panel = true;
                                continue;
                            }
                        }
                        if let Some(r) = ctx.panel.mic_gain_slider_rect {
                            if r.contains(px, py) && ctx.panel.readonly.is_none() {
                                let frac = ((px - r.x) as f32 / r.w.max(1) as f32).clamp(0.0, 1.0);
                                ctx.panel.cfg.mic_gain_db = (frac * 20.0).round() as i64;
                                ctx.panel.active_drag_slider = Some("mic_gain");
                                dirty_panel = true;
                                continue;
                            }
                        }
                        if let Some(r) = ctx.panel.spin_up_rect {
                            if r.contains(px, py) && ctx.panel.readonly.is_none() {
                                ctx.panel.clear_kbd_focus();
                                ctx.panel.select_key("fps_cap_spin");
                                ctx.panel.fps_spin_val = (ctx.panel.fps_spin_val + 1).min(1000);
                                dirty_panel = true;
                                continue;
                            }
                        }
                        if let Some(r) = ctx.panel.spin_down_rect {
                            if r.contains(px, py) && ctx.panel.readonly.is_none() {
                                ctx.panel.clear_kbd_focus();
                                ctx.panel.select_key("fps_cap_spin");
                                ctx.panel.fps_spin_val = (ctx.panel.fps_spin_val - 1).max(0);
                                dirty_panel = true;
                                continue;
                            }
                        }
                        if let Some(hit) = ctx.panel.hit_test(px, py) {
                            ctx.panel.clear_kbd_focus();
                            if hit == "fps_cap_spin" {
                                pressed_hit = None;
                                ctx.panel.pressed_key = None;
                                ctx.panel.select_key("fps_cap_spin");
                                dirty_panel = true;
                            } else {
                                // Arm on mousedown; fire strictly on matching mouseup inside the same tile/button.
                                pressed_hit = Some(hit.clone());
                                ctx.panel.pressed_key = Some(hit);
                                dirty_panel = true;
                            }
                        } else if pressed_hit.take().is_some() {
                            ctx.panel.pressed_key = None;
                            dirty_panel = true;
                        }
                    }
                }
                Event::ButtonRelease(br) => {
                    if pending_outside_close == Some(br.detail) {
                        pending_outside_close = None;
                        need_close = true;
                        continue;
                    }
                    if br.detail != 1 {
                        continue;
                    }
                    if let Some(armed) = pressed_hit.take() {
                        ctx.panel.pressed_key = None;
                        let px = (br.root_x as i32) - ctx.panel.win_x;
                        let py = (br.root_y as i32) - ctx.panel.win_y;
                        let rel = ctx.panel.hit_test(px, py);
                        if overlay_hit_should_fire(Some(armed.as_str()), rel.as_deref()) {
                            if armed == "close" {
                                need_close = true;
                            } else {
                                ctx.panel.select_key(&armed);
                                let act = ctx.panel.press(&armed);
                                if act == PanelAction::ClosePanel {
                                    need_close = true;
                                } else if act != PanelAction::None {
                                    pending_action = Some((act, Some(armed)));
                                } else {
                                    dirty_panel = true;
                                }
                            }
                        } else {
                            dirty_panel = true;
                        }
                    }
                    if let Some(which) = ctx.panel.active_drag_slider.take() {
                        match which {
                            "hud_opacity" => {
                                pending_action = Some((
                                    PanelAction::SetHudOpacity(ctx.panel.cfg.hud_opacity),
                                    None,
                                ));
                            }
                            "mic_gain" => {
                                pending_action = Some((
                                    PanelAction::SetMicGain(ctx.panel.cfg.mic_gain_db),
                                    None,
                                ));
                            }
                            _ => {}
                        }
                        dirty_panel = true;
                    }
                }
                _ => {}
            }
        }

        if let Some((mx, my)) = latest_motion {
            if let Some(which) = ctx.panel.active_drag_slider {
                match which {
                    "hud_opacity" => {
                        if let Some(r) = ctx.panel.opacity_slider_rect {
                            let frac = ((mx - r.x) as f32 / r.w.max(1) as f32).clamp(0.0, 1.0);
                            let pct = (frac * 100.0).round() as i64;
                            if pct != ctx.panel.cfg.hud_opacity {
                                ctx.panel.cfg.hud_opacity = pct;
                                if ctx.panel.readonly.is_none() && !ctx.dry_run {
                                    let mut m = Map::new();
                                    m.insert("hud_opacity".into(), json!(pct));
                                    let _ = settings::apply_settings(m);
                                }
                                dirty_panel = true;
                            }
                        }
                    }
                    "mic_gain" => {
                        if let Some(r) = ctx.panel.mic_gain_slider_rect {
                            let frac = ((mx - r.x) as f32 / r.w.max(1) as f32).clamp(0.0, 1.0);
                            let db = (frac * 20.0).round() as i64;
                            if db != ctx.panel.cfg.mic_gain_db {
                                ctx.panel.cfg.mic_gain_db = db;
                                dirty_panel = true;
                            }
                        }
                    }
                    _ => {}
                }
            } else {
                let next_hover = ctx.panel.hit_test(mx, my);
                if next_hover != ctx.panel.hover_key {
                    let kind = match next_hover.as_deref() {
                        Some("fps_cap_spin") => CursorKind::Text,
                        Some(_) => CursorKind::Pointer,
                        None => CursorKind::Arrow,
                    };
                    res.cursors.set(conn, res.panel_win, kind);
                    ctx.panel.hover_key = next_hover;
                    dirty_panel = true;
                }
            }
        }

        if need_close {
            ctx.close_panel(conn, res);
            break;
        }
        for act in fired_hotkeys {
            ctx.dispatch_hotkey_action(conn, res, &act);
            dirty_panel = true;
            if !ctx.panel_visible {
                break;
            }
        }
        if !ctx.panel_visible {
            break;
        }

        // 2. Apply any X11-triggered action/repaint immediately before answering IPC `STATE`
        if let Some((rx, ry)) = open_ctx_menu {
            drop(kb_guard.take());
            drop(ptr_guard.take());
            let hud_lbl = i18n::tr(match ctx.panel.hud_mode() {
                "off" => "Perf HUD: Minimal",
                "minimal" => "Perf HUD: Full",
                _ => "Perf HUD: Turn Off",
            });
            let items = vec![
                MenuItem::action("toggle_hud", hud_lbl)
                    .with_shortcut(ctx.panel.cfg.key_for("fps")),
                MenuItem::action("hotkeys", i18n::tr("Hotkeys & All Settings\u{2026}")),
                MenuItem::Separator,
                MenuItem::action("about", i18n::tr("About NFUA Overlay\u{2026}")),
                MenuItem::Separator,
                MenuItem::action("close", i18n::tr("Close")).with_shortcut("Esc"),
            ];
            let depth = conn.setup().roots[res.screen_num].root_depth;
            let mut repaint = || {
                let _ = res
                    .panel_surf
                    .present(conn, res.panel_win, res.panel_gc, depth);
                let _ = conn.flush();
            };
            if let Some(pick) = show_context_menu_with_expose(
                conn,
                res.screen_num,
                &mut res.text,
                &mut res.menu_icons,
                &items,
                rx,
                ry,
                res.scale,
                Some(Duration::from_secs(15)),
                Some(ctx.pal.light),
                Some(&mut repaint),
            ) {
                match pick.as_str() {
                    "toggle_hud" => ctx.execute_action(conn, res, PanelAction::ToggleHud, None),
                    "hotkeys" => ctx.execute_action(
                        conn,
                        res,
                        PanelAction::OpenSettings(Some("hotkeys".to_string())),
                        None,
                    ),
                    "about" => {
                        let app_name = i18n::tr("NFUA Overlay");
                        let panel_key = ctx.panel.cfg.key_for("panel");
                        let save_key = ctx.panel.cfg.key_for("save_replay");
                        let rec_key = ctx.panel.cfg.key_for("record");
                        let fps_key = ctx.panel.cfg.key_for("fps");
                        let summary = i18n::tr(
                            "Native zero-overhead Alt+Shift+Z gaming overlay, replay strip, and performance HUD.",
                        );
                        let b1 = i18n::tr("Zero-flicker uncomposited 160 Hz MIT-SHM rendering");
                        let b2 = i18n::tr(
                            "Click-through X11 XShape corner splash & performance HUD",
                        );
                        let b3 = i18n::tr(
                            "RAII leak-proof keyboard/pointer grabs & < 5 MB hidden RSS",
                        );
                        let s1 = i18n::tr("Toggle overlay panel");
                        let s2 = i18n::tr("Save instant replay");
                        let s3 = i18n::tr("Start / stop recording");
                        let s4 = i18n::tr("Cycle in-game MangoHud (Off / Minimal / Full)");
                        let bullets_arr = [b1, b2, b3];
                        let shortcuts_arr = [
                            (panel_key.as_str(), s1),
                            (save_key.as_str(), s2),
                            (rec_key.as_str(), s3),
                            (fps_key.as_str(), s4),
                        ];
                        let mut rep2 = || {};
                        dialogs::show_about_dialog(
                            conn,
                            res.screen_num,
                            res.panel_win,
                            &mut res.text,
                            res.scale,
                            ctx.pal.light,
                            &AboutInfo {
                                app_name,
                                version: VERSION,
                                summary,
                                bullets: &bullets_arr,
                                shortcuts: &shortcuts_arr,
                                footer: "NFUA OS",
                            },
                            &mut rep2,
                        );
                    }
                    "close" => ctx.close_panel(conn, res),
                    _ => {}
                }
            }
            if !ctx.panel_visible {
                break;
            }
            let (k, p) = acquire_panel_grabs(conn, res.panel_win, ctx.no_grab);
            kb_guard = k;
            ptr_guard = p;
            ctx.panel.grabbed = kb_guard.is_some();
            ctx.panel.mouse_grabbed = ptr_guard.is_some();
        } else if let Some((act, key)) = pending_action {
            let needs_modal = matches!(
                act,
                PanelAction::OpenSettings(_)
                    | PanelAction::OpenBenchmarks
                    | PanelAction::OpenHudPreview
            );
            if needs_modal {
                drop(kb_guard.take());
                drop(ptr_guard.take());
            }
            ctx.execute_action(conn, res, act, key.as_deref());
            if !ctx.panel_visible {
                break;
            }
            if needs_modal {
                let (k, p) = acquire_panel_grabs(conn, res.panel_win, ctx.no_grab);
                kb_guard = k;
                ptr_guard = p;
                ctx.panel.grabbed = kb_guard.is_some();
                ctx.panel.mouse_grabbed = ptr_guard.is_some();
            }
        } else if dirty_panel {
            ctx.paint_panel(conn, res, false);
        }

        // 3. Poll IPC socket commands AFTER applying all X11 input
        let mut pending_settings: Option<Option<String>> = None;
        if let Some(ref mut srv) = server {
            srv.poll_once(|line, pid| {
                Some(handle_ipc_line(
                    line,
                    pid,
                    ctx,
                    Some(conn),
                    Some(res),
                    &mut pending_settings,
                ))
            });
        }
        if !ctx.panel_visible || STOP.load(Ordering::SeqCst) {
            break;
        }
        if let Some(page) = pending_settings {
            drop(kb_guard.take());
            drop(ptr_guard.take());
            ctx.execute_action(conn, res, PanelAction::OpenSettings(page), None);
            if !ctx.panel_visible {
                break;
            }
            let (k, p) = acquire_panel_grabs(conn, res.panel_win, ctx.no_grab);
            kb_guard = k;
            ptr_guard = p;
            ctx.panel.grabbed = kb_guard.is_some();
            ctx.panel.mouse_grabbed = ptr_guard.is_some();
        }

        // Timers while panel is open
        let now = Instant::now();
        if let Some(until) = ctx.splash_until {
            if now >= until {
                ctx.hide_splash(conn, res);
            }
        }
        if ctx.is_session_locked() {
            drop(kb_guard.take());
            drop(ptr_guard.take());
            ctx.stop_capture_and_hide_on_lock(conn, res);
            break;
        }
        let mut repaint_needed = false;
        if ctx.capture.saving() || now.duration_since(ctx.last_refresh) >= Duration::from_millis(500)
        {
            ctx.last_refresh = now;
            if ctx.dry_run && ctx.panel.cap.recording {
                ctx.panel.cap.record_seconds += 1;
                ctx.sync_status_pill(conn, res);
                repaint_needed = true;
            } else if !ctx.dry_run && ctx.tick_capture_and_overlays(conn, res) {
                repaint_needed = true;
            }
        }
        if ctx.panel.cfg.gpu_stats && now.duration_since(ctx.last_gpu) >= Duration::from_secs(1) {
            ctx.last_gpu = now;
            ctx.panel.gpu = gpu::probe_gpu();
            repaint_needed = true;
        }
        if let Some(ref mut fw) = locale_watch {
            let prev = i18n::current_locale();
            if !fw.drain_changes().is_empty() && i18n::reload_active_locale() != prev {
                window_geom::set_window_title(conn, res.panel_win, i18n::tr("NFUA Overlay"));
                repaint_needed = true;
            }
        }
        if repaint_needed {
            ctx.paint_panel(conn, res, false);
        }

        if dirty_panel || open_ctx_menu.is_some() {
            continue;
        }
        poll_fds(
            server,
            Some(conn),
            locale_watch.as_deref().map(FileWatcher::as_raw_fd),
            lock_wake_fd,
            if ctx.capture.saving() { 30 } else { 250 },
        );
        if let Some(fd) = lock_wake_fd {
            let mut drain = [0u8; 32];
            unsafe {
                while libc::read(fd, drain.as_mut_ptr() as *mut libc::c_void, drain.len()) > 0 {}
            }
        }
    }
    // Both kb_guard and ptr_guard are automatically dropped here!
    ctx.panel.grabbed = false;
    ctx.panel.mouse_grabbed = false;
}

fn run_shot_mode(
    shot_panel: Option<PathBuf>,
    drawer_arg: Option<String>,
    shot_splash: Option<PathBuf>,
    shot_hud: Option<PathBuf>,
    dry_run: bool,
) -> i32 {
    let t0 = Instant::now();
    shm_surface::configure_glibc_allocator();
    let Some((conn, mut res)) = UiRes::connect() else {
        eprintln!("{APP}: failed to connect to X11 display");
        return 1;
    };
    let mut ctx = DaemonCtx::new(dry_run, true);
    ctx.pal = res.reload_theme_and_fonts();
    ctx.panel.gpu = gpu::probe_gpu();
    if let Some(ref d) = drawer_arg {
        if let Some(dr) = Drawer::from_str(d) {
            ctx.panel.set_drawer(Some(dr));
            ctx.panel.select_key(dr.opener_key());
        }
    }

    if let Some(ref sp) = shot_panel {
        ctx.paint_panel(&conn, &mut res, true);
        let open_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
        let _ = res.panel_surf.save_png(sp);
        println!(
            "{}",
            json!({
                "open_ms": open_ms,
                "shot": sp,
                "geometry": [ctx.panel.win_x, ctx.panel.win_y, ctx.panel.win_w, ctx.panel.win_h],
            })
        );
    }
    if let Some(ref sp) = shot_splash {
        let data = json!({
            "seconds": 120,
            "path": "/tmp/Game_Clip_2026.mkv",
        });
        ctx.show_splash(&conn, &mut res, "replay_saved", &data);
        let open_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
        let _ = res.splash_surf.save_png(sp);
        println!(
            "{}",
            json!({
                "open_ms": open_ms,
                "shot": sp,
                "geometry": ctx.splash_geom,
                "x11_shaped": res.splash_shaped,
            })
        );
        ctx.hide_splash(&conn, &mut res);
    }
    if let Some(ref sp) = shot_hud {
        let (scr, hz) = query_screen_info(&conn, res.screen_num);
        let scale = detect_scale_strict(Some(&conn), res.screen_num);
        res.scale = scale;
        ctx.pal = res.reload_theme_and_fonts();
        ctx.panel.gpu = gpu::probe_gpu();
        ctx.hud_state.step(hz);
        let (w, h) = corner::measure_corner_hud(&ctx.panel.cfg, scale);
        let (x, y) = corner::place_corner_hud(&ctx.panel.cfg, scr, (w as i32, h as i32), scale);
        let mut off = ShmSurface::new_offscreen(w, h);
        let sys = SysSampler::new();
        corner::render_corner_hud(
            &mut off,
            &mut res.text,
            &ctx.panel.cfg,
            &ctx.pal,
            ctx.panel.gpu.as_ref(),
            &sys,
            &ctx.hud_state,
            scale,
        );
        let open_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
        let _ = off.save_png(sp);
        println!(
            "{}",
            json!({
                "open_ms": open_ms,
                "shot": sp,
                "geometry": [x, y, w as i32, h as i32],
            })
        );
    }
    res.cursors.release(&conn);
    res.release_surfaces(&conn);
    0
}

fn sync_global_hotkeys(
    conn: &RustConnection,
    res: &UiRes,
    ctx: &mut DaemonCtx,
    global_keys: &mut Option<hotkeys::GlobalHotkeyListener>,
    force_enable: bool,
) {
    let want = force_enable || ctx.panel.cfg.hotkeys_enabled;
    if want && global_keys.is_none() {
        let root = conn.setup().roots[res.screen_num].root;
        if let Ok(hk) =
            hotkeys::GlobalHotkeyListener::start(conn, root, &ctx.panel.cfg, ctx.dry_run)
        {
            ctx.push_event(
                "hotkeys_ready",
                json!({"xi2": hk.xi2_active(), "bindings": hk.binding_count()}),
            );
            *global_keys = Some(hk);
        }
    } else if !want {
        if let Some(mut hk) = global_keys.take() {
            hk.ungrab_all(conn);
        }
    }
}

fn install_signal_handlers() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_sig as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESTART;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGHUP, &sa, std::ptr::null_mut());
    }
}

fn run_daemon(
    start_visible: bool,
    start_hud: bool,
    enable_hotkeys: bool,
    dry_run: bool,
    standalone: bool,
) -> i32 {
    shm_surface::configure_glibc_allocator();
    install_signal_handlers();

    let custom_server = env::var("NFUA_OVERLAY_PANEL_SERVER")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let sock_app = if standalone && !custom_server {
        "nfua-overlay-rs-standalone"
    } else {
        "nfua-overlay-panel"
    };
    let panel_sock = ipc::socket_path(sock_app, false);
    let _lock = if standalone && custom_server {
        None
    } else {
        match InstanceLock::acquire_app(sock_app) {
            Ok(Some(lk)) => Some(lk),
            Ok(None) => {
                let cmd = if start_hud {
                    "HUD_TOGGLE"
                } else if start_visible {
                    "SHOW"
                } else {
                    return 0;
                };
                return if ipc::hand_over(
                    &panel_sock,
                    cmd,
                    Duration::from_secs(3),
                    Duration::from_secs(2),
                )
                .is_some()
                {
                    0
                } else {
                    1
                };
            }
            Err(_) => None,
        }
    };

    let mut server = LineServer::bind(&panel_sock).ok().flatten();
    let mut locale_watch = FileWatcher::new(&[i18n::locale_file()]).ok();
    i18n::reload_active_locale();
    if enable_hotkeys && !dry_run {
        settings::set_key_helper_active(true);
    }
    let mut ctx = DaemonCtx::new(dry_run, standalone);
    // Start a LockWatchListener + non-blocking wake pipe so Locking/SessionLock/PrepareForSleep
    // immediately drops active grabs and halts recording/replay/mic without waiting for poll timeout.
    let mut lock_pipe = [-1 as libc::c_int; 2];
    let (lock_wake_rd, lock_wake_wr) = if !dry_run && !paths::in_test() {
        if unsafe { libc::pipe(lock_pipe.as_mut_ptr()) } == 0 {
            for fd in lock_pipe {
                unsafe {
                    let fl = libc::fcntl(fd, libc::F_GETFL);
                    if fl >= 0 {
                        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                    }
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            }
            (Some(lock_pipe[0]), lock_pipe[1])
        } else {
            (None, -1)
        }
    } else {
        (None, -1)
    };
    let lock_listener = if !dry_run && !paths::in_test() {
        let flag = std::sync::Arc::clone(&ctx.lock_wake_flag);
        Some(LockWatchListener::spawn(LockWatchConfig::default(), move |_ev| {
            flag.store(true, Ordering::Release);
            if lock_wake_wr >= 0 {
                let b: u8 = 1;
                unsafe {
                    let _ = libc::write(lock_wake_wr, &b as *const u8 as *const libc::c_void, 1);
                }
            }
        }))
    } else {
        None
    };
    if !dry_run && settings::readonly_reason(dry_run).is_none() {
        let _ = settings::write_mango_conf(None);
    }

    // Lazy X11 + FreeType + SHM: hidden `--daemon` allocates ZERO X11/SHM/FreeType until shown
    // (unless global X11 hotkey listening is active via `--key-helper` or `hotkeys_enabled`).
    let mut ui_opt: Option<(RustConnection, UiRes)> = None;
    let mut global_keys: Option<hotkeys::GlobalHotkeyListener> = None;

    let ensure_ui = |ui_opt: &mut Option<(RustConnection, UiRes)>| -> bool {
        if ui_opt.is_some() {
            return true;
        }
        if let Some(pair) = UiRes::connect() {
            *ui_opt = Some(pair);
            true
        } else {
            false
        }
    };

    let want_hotkeys = enable_hotkeys || ctx.panel.cfg.hotkeys_enabled;
    if want_hotkeys && ensure_ui(&mut ui_opt) {
        if let Some((ref conn, ref res)) = ui_opt {
            let root = conn.setup().roots[res.screen_num].root;
            if let Ok(hk) = hotkeys::GlobalHotkeyListener::start(conn, root, &ctx.panel.cfg, dry_run) {
                ctx.push_event(
                    "hotkeys_ready",
                    json!({"xi2": hk.xi2_active(), "bindings": hk.binding_count()}),
                );
                global_keys = Some(hk);
            }
        }
    }

    if start_hud {
        ctx.cycle_hud_mode();
        shm_surface::trim_heap();
    } else if start_visible && ensure_ui(&mut ui_opt) {
        if let Some((ref conn, ref mut res)) = ui_opt {
            ctx.open_panel(conn, res);
        }
    } else {
        shm_surface::trim_heap();
    }

    if !start_visible
        && !start_hud
        && ctx.panel.cfg.replay.enabled
        && settings::readonly_reason(dry_run).is_none()
        && ensure_ui(&mut ui_opt)
    {
        if let Some((ref conn, ref mut res)) = ui_opt {
            let _ = ctx.serve_replay(conn, res, replay::Request::Start);
        }
    }

    while !STOP.load(Ordering::SeqCst) {
        if let Some(ref ll) = lock_listener {
            if !ll.is_locked_hint() && !lockwatch::is_session_locked() {
                ctx.lock_wake_flag.store(false, Ordering::Release);
            }
        }
        if ctx.is_session_locked() {
            if let Some((ref conn, ref mut res)) = ui_opt {
                ctx.stop_capture_and_hide_on_lock(conn, res);
            } else {
                let _ = ctx.capture.stop_all_on_lock(&ctx.panel.cfg);
                ctx.refresh_capture_state();
            }
        }
        if let Some(ref mut fw) = locale_watch {
            let prev = i18n::current_locale();
            if !fw.drain_changes().is_empty() && i18n::reload_active_locale() != prev {
                if let Some((ref conn, ref mut res)) = ui_opt {
                    window_geom::set_window_title(conn, res.panel_win, i18n::tr("NFUA Overlay"));
                    ctx.sync_status_pill(conn, res);
                }
            }
        }
        if ctx.panel_visible {
            if let Some((ref conn, ref mut res)) = ui_opt {
                run_panel_active_session(
                    conn,
                    res,
                    &mut ctx,
                    &mut server,
                    locale_watch.as_mut(),
                    &mut global_keys,
                    lock_wake_rd,
                );
                sync_global_hotkeys(conn, res, &mut ctx, &mut global_keys, enable_hotkeys);
            }
            if STOP.load(Ordering::SeqCst) {
                break;
            }
        }

        let mut pending_settings: Option<Option<String>> = None;
        if let Some(ref mut srv) = server {
            srv.poll_once(|line, pid| {
                let verb = line.split_whitespace().next().unwrap_or("");
                let needs_ui = line.trim() != "REPLAY status" && matches!(
                    verb,
                    "SHOW"
                        | "TOGGLE"
                        | "SPLASH"
                        | "HUD_SHOW"
                        | "HUD_TOGGLE"
                        | "SETTINGS"
                        | "BENCH"
                        | "HOTKEY"
                        | "RECORD"
                        | "REPLAY"
                        | "SAVE"
                        | "MIC"
                );
                if needs_ui {
                    let _ = ensure_ui(&mut ui_opt);
                }
                let (c_opt, r_opt) = match ui_opt.as_mut() {
                    Some((c, r)) => (Some(&*c), Some(r)),
                    None => (None, None),
                };
                Some(handle_ipc_line(
                    line,
                    pid,
                    &mut ctx,
                    c_opt,
                    r_opt,
                    &mut pending_settings,
                ))
            });
        }
        if STOP.load(Ordering::SeqCst) {
            break;
        }

        if let Some(page) = pending_settings {
            if ensure_ui(&mut ui_opt) {
                if let Some((ref conn, ref mut res)) = ui_opt {
                    ctx.execute_action(conn, res, PanelAction::OpenSettings(page), None);
                    sync_global_hotkeys(conn, res, &mut ctx, &mut global_keys, enable_hotkeys);
                }
            }
        }

        if ctx.panel_visible {
            continue;
        }

        if let Some((ref conn, ref mut res)) = ui_opt {
            let mut fired_actions: Vec<String> = Vec::new();
            while let Some(ev) = next_x_event(conn) {
                if let Some(ref mut hk) = global_keys {
                    if let Some(act) = hk.handle_event(conn, &ev) {
                        fired_actions.push(act);
                    }
                }
                if let Event::Expose(ex) = ev {
                    if ex.count == 0 {
                        let depth = conn.setup().roots[res.screen_num].root_depth;
                        if ex.window == res.splash_win && ctx.splash_visible {
                            let _ = res
                                .splash_surf
                                .present(conn, res.splash_win, res.splash_gc, depth);
                            let _ = conn.flush();
                        } else if ex.window == res.dot_win && ctx.dot_visible {
                            let _ = res.dot_surf.present(conn, res.dot_win, res.dot_gc, depth);
                            let _ = conn.flush();
                        }
                    }
                }
            }
            let fired_any = !fired_actions.is_empty();
            for act in fired_actions {
                ctx.dispatch_hotkey_action(conn, res, &act);
            }
            let now = Instant::now();
            let mut overlay_changed = fired_any;
            if let Some(until) = ctx.splash_until {
                if now >= until {
                    ctx.hide_splash(conn, res);
                    overlay_changed = true;
                }
            }
            if ctx.needs_background_tick(overlay_changed)
                && (overlay_changed
                    || ctx.capture.saving()
                    || now.duration_since(ctx.last_refresh) >= Duration::from_millis(250))
            {
                ctx.last_refresh = now;
                if ctx.dry_run && ctx.panel.cap.recording {
                    ctx.panel.cap.record_seconds += 1;
                    ctx.sync_status_pill(conn, res);
                } else {
                    let _ = ctx.tick_capture_and_overlays(conn, res);
                }
            }
        }

        let active_work =
            ctx.panel_visible || ctx.splash_visible || ctx.dot_visible || ctx.capture.is_busy();
        if active_work {
            ctx.idle_since = None;
        }
        if let Some(since) = ctx.idle_since {
            if !active_work && since.elapsed() >= Duration::from_millis(ctx.idle_quit_ms) {
                break;
            }
        }

        let timeout_ms: libc::c_int = if ctx.capture.saving() {
            30 // the clip lands within moments: confirm it right away
        } else if ctx.splash_visible || ctx.dot_visible || ctx.capture.is_busy() {
            250
        } else if let Some(since) = ctx.idle_since {
            let rem = Duration::from_millis(ctx.idle_quit_ms)
                .saturating_sub(since.elapsed())
                .as_millis()
                .min(60_000) as libc::c_int;
            rem.max(50)
        } else {
            -1 // Infinite wait: 0 wakeups/sec and 0.00% idle CPU!
        };
        poll_fds(
            &server,
            ui_opt.as_ref().map(|(c, _)| c),
            locale_watch.as_ref().map(FileWatcher::as_raw_fd),
            lock_wake_rd,
            timeout_ms,
        );
        if let Some(fd) = lock_wake_rd {
            let mut drain = [0u8; 32];
            unsafe {
                while libc::read(fd, drain.as_mut_ptr() as *mut libc::c_void, drain.len()) > 0 {}
            }
        }
    }

    drop(lock_listener);
    if let Some(fd) = lock_wake_rd {
        unsafe { libc::close(fd) };
    }
    if lock_wake_wr >= 0 {
        unsafe { libc::close(lock_wake_wr) };
    }

    // Always cleanly finalize active recordings & stop child capture processes before exit!
    ctx.capture.shutdown(&ctx.panel.cfg);
    if let Some((ref conn, ref mut res)) = ui_opt {
        if let Some(ref mut hk) = global_keys {
            hk.ungrab_all(conn);
        }
        ctx.hide_status_pill(conn, res);
        ctx.hide_splash(conn, res);
        res.cursors.release(conn);
        res.release_surfaces(conn);
    }
    write_runtime_flag(&settings::panel_flag_path(), false);
    write_runtime_flag(&settings::splash_flag_path(), false);
    if enable_hotkeys && !dry_run {
        settings::set_key_helper_active(false);
    }
    0
}

fn print_help() {
    println!(
        "{DISPLAY_NAME} ({APP} {VERSION}) — instant replay, recording, screenshots, and performance HUD.\n\n\
        Usage:\n\
          nfua-overlay-rs                      open the overlay panel\n\
          nfua-overlay-rs --daemon [--restart] run hidden resident panel daemon\n\
          nfua-overlay-rs --key-helper [--restart] run global X11 hotkey helper (XI2 + XGrabKey)\n\
          nfua-overlay-rs --hotkey ACTION      dispatch hotkey action (panel|save_replay|replay|record|mic|screenshot|open_last|fps|hud_reset|bench)\n\
          nfua-overlay-rs --settings [PAGE]    open multi-page C6 Overlay Settings (capture|audio|hud|hotkeys|storage|privacy)\n\
          nfua-overlay-rs --benchmarks         open C6 Benchmarks Viewer window\n\
          nfua-overlay-rs --bench start|stop|toggle  start/stop/toggle a benchmark run\n\
          nfua-overlay-rs --results            print analyzed benchmark runs as JSON (read-only)\n\
          nfua-overlay-rs --hud-preview        open interactive HUD Live Preview window\n\
          nfua-overlay-rs --plan               print capture backend & command plan JSON (read-only)\n\
          nfua-overlay-rs --events [SEQ]       print recent daemon events after SEQ as JSON\n\
          nfua-overlay-rs --save-replay [S] [--wait] save instant replay (optionally wait until written)\n\
          nfua-overlay-rs --replay-start | --replay-stop | --replay-toggle  instant replay buffer on / off\n\
          nfua-overlay-rs --replay-save [S]    save the buffer (or its last S seconds)\n\
          nfua-overlay-rs --replay-status [--json]  recorder, encoder, buffer and settings (read-only)\n\
          nfua-overlay-rs --toggle             toggle running overlay panel\n\
          nfua-overlay-rs --show | --hide      show or hide running overlay panel\n\
          nfua-overlay-rs --hud                print Performance HUD configuration JSON (read-only)\n\
          nfua-overlay-rs --hud-items          list every Performance HUD item as JSON (read-only)\n\
          nfua-overlay-rs --hud-env [PRESET]   print MANGOHUD_CONFIG fragment (current|minimal|pro|detailed|custom)\n\
          nfua-overlay-rs --hud-window         cycle in-game MangoHud preset (Off / Minimal / Full; never maps a desktop X11 window)\n\
          nfua-overlay-rs --hotkeys            list hotkeys as JSON (read-only)\n\
          nfua-overlay-rs --launch-option      print launch option line (read-only)\n\
          nfua-overlay-rs --status [--json]    daemon + settings status JSON\n\
          nfua-overlay-rs --get KEY            read one setting\n\
          nfua-overlay-rs --set KEY=VALUE ...  update setting(s) and sync MangoHud.conf\n\
          nfua-overlay-rs --keys [--json]      list all setting keys\n\
          nfua-overlay-rs --quit               quit running panel / daemon\n\
          nfua-overlay-rs --standalone         isolated single-process mode\n\
          nfua-overlay-rs --dry-run            safe dry-run mode (never mutates live capture)\n\
          nfua-overlay-rs --shot PNG [--drawer NAME]  render 200% HiDPI panel PNG\n\
          nfua-overlay-rs --shot-splash PNG    render 200% HiDPI corner splash PNG\n\
          nfua-overlay-rs --shot-hud PNG       render 200% HiDPI corner performance HUD PNG"
    );
}

/// `--replay-start|stop|toggle|save|status`: JSON on stdout, exit code 1 when it did not work.
fn run_replay_cli(args: &[String], wire: &str, dry_run: bool, socks: &[&Path]) -> i32 {
    let is_status = wire == "REPLAY status";
    if !is_status {
        if let Some(why) = settings::readonly_reason(dry_run) {
            println!("{}", json!({"done": false, "why": why}));
            return 1;
        }
    }
    // Starting waits for the recorder to settle, so give it more time than a plain query.
    let wait = Duration::from_secs(if is_status { 2 } else { 12 });
    let reply = socks.iter().find_map(|s| match ipc::ask(s, wire, wait) {
        AskResult::Reply(r) => Some(r),
        _ => None,
    });
    if is_status {
        let st = reply
            .and_then(|r| serde_json::from_str::<Value>(r.strip_prefix("OK ")?).ok())
            .unwrap_or_else(|| {
                replay::status_json(
                    &OverlaySettings::load(),
                    &CaptureState::default(),
                    &replay::availability(),
                    replay::detect_encoder(),
                    false,
                )
            });
        if args.iter().any(|a| a == "--json") {
            println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
        } else {
            println!("{}", replay::status_line(&st));
        }
        return 0;
    }
    let why = match reply {
        Some(r) => match r.strip_prefix("OK") {
            Some(body) => {
                println!("{}", body.trim());
                return 0;
            }
            None => r.strip_prefix("ERR ").unwrap_or(&r).to_string(),
        },
        None => i18n::tr("the overlay daemon is not running (start it with --daemon)").to_string(),
    };
    println!("{}", json!({"done": false, "why": why}));
    1
}

/// After `--set`: keep both length keys equal and let a running daemon apply replay settings.
fn after_replay_set(set_args: &[String], cfg: &Path, keys: &cli::KeyTable, socks: &[&Path]) {
    let names: Vec<&str> = set_args
        .iter()
        .map(|a| a.split('=').next().unwrap_or(""))
        .collect();
    if !names.iter().any(|k| k.starts_with("replay.") || *k == "replay_seconds") {
        return;
    }
    let eff = keys.effective(&nfua_common_rs::config::read(cfg));
    let changed: Map<String, Value> = ["replay.seconds", "replay_seconds"]
        .iter()
        .filter(|k| names.contains(k))
        .filter_map(|k| Some((k.to_string(), eff.get(*k)?.clone())))
        .collect();
    if let Some((k, v)) = replay::mirrored_seconds(&changed) {
        let pair = Map::from_iter([(k.to_string(), v)]);
        if let Err(e) = nfua_common_rs::config::merge_write(cfg, &pair, &[], false) {
            eprintln!("{APP}: {k} was not updated: {e}");
        }
    }
    for s in socks {
        let _ = ipc::ask(s, "REPLAY reload", Duration::from_secs(12));
    }
}

fn wait_for_save_completion(sock: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let AskResult::Reply(r) = ipc::ask(sock, "STATUS", Duration::from_secs(2)) {
            if let Ok(v) = serde_json::from_str::<Value>(&r) {
                let busy = v
                    .get("busy")
                    .and_then(Value::as_object)
                    .map(|m| !m.is_empty())
                    .unwrap_or(false);
                if !busy {
                    return true;
                }
            } else {
                return true;
            }
        } else {
            return false;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    false
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{APP} {VERSION}");
        return;
    }

    let dry_run = settings::is_dry_run(args.iter().any(|a| a == "--dry-run"));
    let standalone = args.iter().any(|a| a == "--standalone");

    if args.first().map(String::as_str) == Some("--hud") {
        let s = OverlaySettings::load();
        println!(
            "{}",
            serde_json::to_string_pretty(&hud::hud_json(&s)).unwrap_or_default()
        );
        return;
    }
    if args.first().map(String::as_str) == Some("--hud-items") {
        let s = OverlaySettings::load();
        println!(
            "{}",
            serde_json::to_string_pretty(&hud::hud_items_json(&s)).unwrap_or_default()
        );
        return;
    }
    if args.first().map(String::as_str) == Some("--hud-env") {
        let s = OverlaySettings::load();
        let preset = args.get(1).map(String::as_str).unwrap_or("current");
        match hud::env_line(&s, preset) {
            Ok(line) => {
                println!("{line}");
                return;
            }
            Err(e) => {
                eprintln!("{APP}: {e}");
                std::process::exit(2);
            }
        }
    }
    if args.first().map(String::as_str) == Some("--hotkeys") {
        let s = OverlaySettings::load();
        println!(
            "{}",
            serde_json::to_string_pretty(&hud::hotkeys_json(&s)).unwrap_or_default()
        );
        return;
    }
    if args.first().map(String::as_str) == Some("--launch-option") {
        println!("{}", hud::launch_option());
        return;
    }
    if args.first().map(String::as_str) == Some("--plan") {
        let s = OverlaySettings::load();
        println!(
            "{}",
            serde_json::to_string_pretty(&build_plan_json(&s)).unwrap_or_default()
        );
        return;
    }
    if args.first().map(String::as_str) == Some("--results") {
        println!(
            "{}",
            serde_json::to_string_pretty(&bench::results_json()).unwrap_or_default()
        );
        return;
    }
    if args.first().map(String::as_str) == Some("--settings") {
        let page = args
            .get(1)
            .filter(|a| !a.starts_with('-'))
            .map(String::as_str);
        std::process::exit(settings_win::open_settings_window(page, dry_run));
    }
    if args.first().map(String::as_str) == Some("--benchmarks") {
        std::process::exit(bench::open_benchmarks_window(dry_run));
    }
    if args.first().map(String::as_str) == Some("--hud-preview") {
        std::process::exit(settings_win::open_hud_preview_window(dry_run));
    }
    if args.first().map(String::as_str) == Some("--bench") {
        if let Some(why) = settings::readonly_reason(dry_run) {
            println!("{}", json!({"done": false, "why": why}));
            std::process::exit(1);
        }
        let how = args.get(1).map(String::as_str).unwrap_or("toggle");
        if !matches!(how, "start" | "stop" | "toggle") {
            eprintln!("{APP}: --bench takes start|stop|toggle");
            std::process::exit(2);
        }
        let cur = capture::bench_is_running();
        let running = if how == "toggle" || (how == "start") != cur {
            let bcfg = settings::BenchSettings::load();
            capture::toggle_bench_state(&bcfg, "Desktop").0
        } else {
            cur
        };
        println!("{}", json!({"running": running}));
        return;
    }

    let cap_sock = ipc::socket_path(APP, false);
    let panel_sock = ipc::socket_path("nfua-overlay-panel", false);
    let standalone_sock = ipc::socket_path("nfua-overlay-rs-standalone", false);

    if args.first().map(String::as_str) == Some("--events") {
        let seq: u64 = args
            .get(1)
            .filter(|a| !a.starts_with('-'))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let cmd = format!("EVENTS {seq}");
        for sock in [&panel_sock, &standalone_sock, &cap_sock] {
            if let AskResult::Reply(r) = ipc::ask(sock, &cmd, Duration::from_secs(2)) {
                if let Some(json_part) = r.strip_prefix("OK ") {
                    println!("{json_part}");
                } else {
                    println!("[]");
                }
                return;
            }
        }
        println!("[]");
        return;
    }

    if args.first().map(String::as_str) == Some("--hotkey") {
        if let Some(why) = settings::readonly_reason(dry_run) {
            println!("{}", json!({"done": false, "why": why}));
            std::process::exit(1);
        }
        if lockwatch::is_session_locked() {
            eprintln!("{APP}: session is locked");
            std::process::exit(1);
        }
        let Some(action) = args.get(1).filter(|a| !a.starts_with('-')).map(String::as_str) else {
            eprintln!("{APP}: --hotkey requires an action name");
            std::process::exit(2);
        };
        if !settings::HOTKEY_ACTIONS.contains(&action) && !matches!(action, "replay_off" | "hud_help") {
            eprintln!("{APP}: unknown hotkey action {action:?}");
            std::process::exit(2);
        }
        let cmd = format!("HOTKEY {action}");
        for sock in [&panel_sock, &standalone_sock, &cap_sock] {
            if let AskResult::Reply(r) = ipc::ask(sock, &cmd, Duration::from_secs(3)) {
                println!("{}", json!({"ok": r.starts_with("OK"), "action": action, "reply": r}));
                std::process::exit(if r.starts_with("OK") { 0 } else { 1 });
            }
        }
        if action == "panel" {
            std::process::exit(run_daemon(true, false, false, dry_run, standalone));
        }
        if action == "fps" {
            let cur = OverlaySettings::load();
            let (patch, mode) = settings::cycle_hud_mode_patch(&cur);
            if let Err(e) = settings::apply_settings(patch) {
                eprintln!("{APP}: {e}");
                std::process::exit(1);
            }
            let next = OverlaySettings::load();
            println!(
                "{}",
                json!({"ok": true, "action": "fps", "mode": mode, "hud_preset": next.hud_preset, "hud_start": next.hud_start})
            );
            return;
        }
        if action == "bench" {
            let bcfg = settings::BenchSettings::load();
            let (running, label) = capture::toggle_bench_state(&bcfg, "Desktop");
            println!("{}", json!({"ok": true, "running": running, "label": label}));
            return;
        }
        println!("{}", json!({"ok": false, "why": "nfua-overlay daemon is not running"}));
        std::process::exit(1);
    }

    let cfg_path = settings::settings_path();
    let mut keys = settings::key_table();
    if matches!(args.first().map(String::as_str), Some("--status" | "--get")) {
        settings::show_carried_over_values(&mut keys);
    }
    let hook_args: Vec<String> = if args.len() == 2 && args[0] == "--status" && args[1] == "--json" {
        vec!["--status".to_string()]
    } else {
        args.clone()
    };
    if matches!(
        hook_args.first().map(String::as_str),
        Some("--status" | "--get" | "--set" | "--keys")
    ) {
        if hook_args[0] == "--set" {
            if let Some(why) = settings::readonly_reason(dry_run) {
                println!("{}", json!({"done": false, "why": why}));
                std::process::exit(1);
            }
        }
        let mut out = std::io::stdout();
        let mut err = std::io::stderr();
        let rc = cli::run_hooks(
            &hook_args,
            APP,
            &keys,
            Some(&cap_sock),
            &cfg_path,
            true,
            || {
                settings::stopped_state_json()
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
            },
            || None,
            &mut out,
            &mut err,
        )
        .unwrap_or(0);
        if hook_args[0] == "--set" && rc == 0 {
            let touches_hud = hook_args[1..].iter().any(|a| {
                let k = a.split('=').next().unwrap_or("");
                k.starts_with("hud_") || matches!(k, "key_fps" | "key_hud_reset" | "key_bench")
            });
            if touches_hud {
                let _ = settings::write_mango_conf(None);
            }
            after_replay_set(&hook_args[1..], &cfg_path, &keys, &[&panel_sock, &standalone_sock]);
        }
        std::process::exit(rc);
    }

    if args.first().map(String::as_str) == Some("--quit") {
        let _ = ipc::ask(&panel_sock, "QUIT", Duration::from_secs(2));
        let _ = ipc::ask(&standalone_sock, "QUIT", Duration::from_secs(2));
        let _ = ipc::ask(&cap_sock, "QUIT", Duration::from_secs(2));
        return;
    }

    if let Some(wire) = replay::wire_for_cli(&args) {
        std::process::exit(run_replay_cli(
            &args,
            &wire,
            dry_run,
            &[&panel_sock, &standalone_sock],
        ));
    }

    if matches!(
        args.first().map(String::as_str),
        Some("--record" | "--replay" | "--save-replay" | "--mic")
    ) {
        if let Some(why) = settings::readonly_reason(dry_run) {
            println!("{}", json!({"done": false, "why": why}));
            std::process::exit(1);
        }
        let want_wait = args.iter().any(|a| a == "--wait");
        let cmd = match args[0].as_str() {
            "--record" => format!(
                "RECORD {}",
                args.get(1)
                    .filter(|a| !a.starts_with("--"))
                    .map(String::as_str)
                    .unwrap_or("toggle")
            ),
            "--replay" => format!(
                "REPLAY {}",
                args.get(1)
                    .filter(|a| !a.starts_with("--"))
                    .map(String::as_str)
                    .unwrap_or("toggle")
            ),
            "--save-replay" => match args.get(1).filter(|a| !a.starts_with("--")) {
                Some(s) => format!("SAVE {s}"),
                None => "SAVE".to_string(),
            },
            "--mic" => format!(
                "MIC {}",
                args.get(1)
                    .filter(|a| !a.starts_with("--"))
                    .map(String::as_str)
                    .unwrap_or("toggle")
            ),
            _ => unreachable!(),
        };
        for sock in [&panel_sock, &standalone_sock, &cap_sock] {
            if let AskResult::Reply(r) = ipc::ask(sock, &cmd, Duration::from_secs(5)) {
                println!("{r}");
                if want_wait && args[0] == "--save-replay" {
                    let ok = wait_for_save_completion(sock, Duration::from_secs(60));
                    if !ok {
                        std::process::exit(1);
                    }
                }
                return;
            }
        }
        println!(
            "{}",
            json!({"done": false, "why": "nfua-overlay-rs daemon is not running"})
        );
        std::process::exit(1);
    }

    let arg_val = |flag: &str| -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let shot_panel = arg_val("--shot").map(PathBuf::from);
    let shot_splash = arg_val("--shot-splash").map(PathBuf::from);
    let shot_hud = arg_val("--shot-hud").map(PathBuf::from);
    let drawer_arg = arg_val("--drawer");
    if shot_panel.is_some() || shot_splash.is_some() || shot_hud.is_some() {
        std::process::exit(run_shot_mode(
            shot_panel,
            drawer_arg,
            shot_splash,
            shot_hud,
            dry_run,
        ));
    }

    let is_key_helper = args.iter().any(|a| a == "--key-helper");
    let is_restart = args.iter().any(|a| a == "--restart");
    let is_daemon = args.iter().any(|a| a == "--daemon") || is_key_helper;

    if is_restart {
        let _ = ipc::ask(&panel_sock, "QUIT", Duration::from_secs(2));
        let _ = ipc::ask(&standalone_sock, "QUIT", Duration::from_secs(2));
        let dl = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dl {
            if !matches!(
                ipc::ask(&panel_sock, "PING", Duration::from_millis(100)),
                AskResult::Reply(_)
            ) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    if !standalone && !is_daemon {
        if args.iter().any(|a| a == "--toggle")
            && matches!(
                ipc::ask(&panel_sock, "TOGGLE", Duration::from_millis(800)),
                AskResult::Reply(_)
            )
        {
            return;
        }
        if args.iter().any(|a| a == "--show")
            && matches!(
                ipc::ask(&panel_sock, "SHOW", Duration::from_millis(800)),
                AskResult::Reply(_)
            )
        {
            return;
        }
        if args.iter().any(|a| a == "--hide") {
            let _ = ipc::ask(&panel_sock, "HIDE", Duration::from_millis(800));
            return;
        }
        if args.iter().any(|a| a == "--hud-window") {
            if let Some(why) = settings::readonly_reason(dry_run) {
                println!("{}", json!({"done": false, "why": why}));
                std::process::exit(1);
            }
            if !matches!(
                ipc::ask(&panel_sock, "HUD_TOGGLE", Duration::from_millis(800)),
                AskResult::Reply(_)
            ) {
                let cur = OverlaySettings::load();
                let (patch, mode) = settings::cycle_hud_mode_patch(&cur);
                if let Err(e) = settings::apply_settings(patch) {
                    eprintln!("{APP}: {e}");
                    std::process::exit(1);
                }
                let next = OverlaySettings::load();
                println!(
                    "{}",
                    json!({"ok": true, "mode": mode, "hud_preset": next.hud_preset, "hud_start": next.hud_start})
                );
            }
            return;
        }
        if args.is_empty()
            && matches!(
                ipc::ask(&panel_sock, "SHOW", Duration::from_millis(800)),
                AskResult::Reply(_)
            )
        {
            return;
        }
    }

    let start_vis = !is_daemon;
    std::process::exit(run_daemon(
        start_vis,
        false,
        is_key_helper,
        dry_run,
        standalone,
    ));
}

#[cfg(test)]
static TEST_LOCALE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) struct LocaleTestGuard<'a> {
    _guard: std::sync::MutexGuard<'a, ()>,
    prev: &'static str,
}

#[cfg(test)]
impl Drop for LocaleTestGuard<'_> {
    fn drop(&mut self) {
        let _ = i18n::set_active_locale(self.prev);
    }
}

#[cfg(test)]
pub(crate) fn test_locale_guard(code: &str) -> LocaleTestGuard<'static> {
    let g = TEST_LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = i18n::current_locale();
    let _ = i18n::set_active_locale(code);
    LocaleTestGuard { _guard: g, prev }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{BenchSettings, OverlaySettings};
    use nfua_common_rs::modern_ui::ModernPaletteId;
    use std::path::Path;

    #[test]
    fn lost_x_connection_is_reported_not_swallowed() {
        // An Err from poll_for_event() (X server gone) must be flagged as lost so the
        // loops exit, instead of reading as "no events" and spinning on a dead socket.
        let lost: Result<Option<Event>, x11rb::errors::ConnectionError> =
            Err(x11rb::errors::ConnectionError::UnknownError);
        assert!(matches!(sort_x_poll(lost), (None, true)));
        let idle: Result<Option<Event>, ()> = Ok(None);
        assert!(matches!(sort_x_poll(idle), (None, false)));
    }

    #[test]
    fn test_settings_defaults_and_key_table() {
        let kt = settings::key_table();
        assert!(kt.get("replay_seconds").is_some());
        assert!(kt.get("hud_preset").is_some());
        assert!(kt.get("hud_backdrop").is_some());
        assert!(kt.get("key_panel").is_some());
        assert!(kt.get("key_save_replay").is_some());
        assert!(kt.get("panel_corner").is_some());
        assert!(kt.get("hotkeys_enabled").is_some());
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        assert_eq!(s.replay_seconds, 60);
        assert_eq!(s.hud_preset, "pro");
        assert_eq!(s.hud_backdrop, "transparent");
        assert!(s.is_transparent_backdrop());
        assert_eq!(s.key_for("panel"), "Alt+Shift+Z");
        assert_eq!(s.key_for("save_replay"), "Alt+F10");
        assert_eq!(s.key_for("record"), "Alt+F9");
        assert_eq!(s.key_for("fps"), "Alt+R");
    }

    #[test]
    fn test_hud_presets_and_env_line() {
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let env_pro = hud::env_line(&s, "pro").expect("pro env line");
        assert!(env_pro.contains("fps"));
        assert!(env_pro.contains("gpu_stats"));
        assert!(!env_pro
            .split(',')
            .any(|p| p == "no_display" || p.starts_with("fps_limit=")));
        let env_min = hud::env_line(&s, "minimal").expect("minimal env line");
        assert!(env_min.contains("fps_only"));
        assert!(hud::env_line(&s, "bogus").is_err());
    }

    #[test]
    fn test_mango_conf_merge_preserves_user_keys() {
        let old = "# user comment\nfps_limit=144\ncustom_key=42\n";
        let ours = vec!["fps".into(), "fps_limit=60".into(), "gpu_stats".into()];
        let live = BenchSettings {
            fps_limit: 120,
            vsync: "off".into(),
        };
        let merged = settings::merge_mango_text(old, &ours, Some(&live));
        assert!(merged.contains("custom_key=42"));
        assert!(merged.contains("fps_limit=120"));
        assert!(merged.contains("vsync=1"));
        assert!(merged.contains("gl_vsync=0"));
        assert!(!merged.contains("fps_limit=60"));
        assert!(merged.contains("gpu_stats"));
    }

    #[test]
    fn test_settings_rail_opens_full_settings_window() {
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let mut p = PanelState::new(s, None, 60.0);
        assert_eq!(p.press("settings"), PanelAction::OpenSettings(None));
        assert_eq!(
            settings_win::SettingsPage::from_name(Some("hud")),
            settings_win::SettingsPage::Hud
        );
        assert_eq!(
            settings_win::SettingsPage::from_name(Some("hotkeys")),
            settings_win::SettingsPage::Hotkeys
        );
    }

    #[test]
    fn test_hotkey_conflict_detection() {
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        assert_eq!(settings::hotkey_conflict(&s, "open_last", "Alt+Shift+Z"), Some("panel"));
        assert_eq!(settings::hotkey_conflict(&s, "open_last", "ALT+f10"), Some("save_replay"));
        assert_eq!(settings::hotkey_conflict(&s, "panel", "Alt+Shift+Z"), None);
        assert_eq!(settings::hotkey_conflict(&s, "open_last", ""), None);
        assert_eq!(settings::hotkey_conflict(&s, "open_last", "Ctrl+Shift+Q"), None);
    }

    #[test]
    fn test_panel_minimal_3tile_and_rail_keyboard_navigation() {
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let mut p = PanelState::new(s, None, 160.0);
        p.recorder = replay::Availability::Ready("/bin/true".into());
        assert_eq!(p.focus_key, "replay_toggle");
        assert!(!p.kbd_focus);
        assert_eq!(p.open_drawer, None);
        assert_eq!(
            p.nav_order(),
            vec![
                "replay_toggle",
                "record_toggle",
                "hud_cycle",
                "shot",
                "mic",
                "folder",
                "settings",
                "close",
            ]
        );

        let act = p.handle_key_name("Return");
        assert_eq!(act, PanelAction::ToggleReplay);

        p.handle_key_name("Right");
        assert_eq!(p.focus_key, "record_toggle");
        assert!(p.kbd_focus);
        assert_eq!(p.handle_key_name("Return"), PanelAction::ToggleRecord);

        p.handle_key_name("Right");
        assert_eq!(p.focus_key, "hud_cycle");
        assert_eq!(p.handle_key_name("Return"), PanelAction::CycleHud);

        p.handle_key_name("Right");
        assert_eq!(p.focus_key, "shot");
        assert_eq!(p.handle_key_name("Return"), PanelAction::Screenshot);
        p.handle_key_name("Down");
        assert_eq!(p.focus_key, "mic");
        p.handle_key_name("Down");
        assert_eq!(p.focus_key, "folder");
        assert_eq!(p.handle_key_name("Return"), PanelAction::OpenFolder);
        p.handle_key_name("Down");
        assert_eq!(p.focus_key, "settings");
        p.handle_key_name("Down");
        assert_eq!(p.focus_key, "close");
        p.handle_key_name("Up");
        assert_eq!(p.focus_key, "settings");
        p.handle_key_name("Left");
        assert_eq!(p.focus_key, "hud_cycle");
        assert_eq!(p.handle_key_name("Escape"), PanelAction::ClosePanel);

        // When Replay is active & capturing (not busy), 1-click Save (Alt+F10) is enabled
        p.cap.replay = true;
        assert!(p.nav_order().contains(&"sall"));
        assert!(!p.is_enabled("sall"));
        assert_eq!(p.press("sall"), PanelAction::None);
        p.cap.capturing = true;
        assert!(p.is_enabled("sall"));
        assert_eq!(p.press("sall"), PanelAction::SaveReplay(None));
        p.cap.busy = true;
        assert!(!p.is_enabled("sall"));
        p.cap.busy = false;
        assert_eq!(p.press("mic"), PanelAction::ToggleMic);
        assert_eq!(p.press("hud_cycle"), PanelAction::CycleHud);
    }

    #[test]
    fn test_panel_readonly_gate() {
        let _guard = test_locale_guard("en");
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let mut p = PanelState::new(s, Some("Read-only test".into()), 60.0);
        assert!(!p.is_enabled("replay_toggle"));
        assert!(!p.is_enabled("sall"));
        assert!(!p.is_enabled("record_toggle"));
        assert!(!p.is_enabled("hud_cycle"));
        assert!(!p.is_enabled("mic"));
        assert!(p.is_enabled("settings"));
        assert!(p.is_enabled("folder"));
        assert!(p.is_enabled("close"));
        assert_eq!(p.press("replay_toggle"), PanelAction::None);
        assert_eq!(p.press("hud_cycle"), PanelAction::None);
        assert_eq!(p.press("mic"), PanelAction::None);
        assert_eq!(p.press("settings"), PanelAction::OpenSettings(None));
    }

    #[test]
    fn test_c6_titanium_neon_palette_tokens() {
        let dark = Palette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            false,
            "#3898ff",
        ));
        assert!(!dark.light);
        assert_eq!(dark.tok.canvas, (0x06, 0x07, 0x09));
        assert_eq!(dark.tok.sidebar, (0x0c, 0x0e, 0x13));
        assert_eq!(dark.tok.card, (0x12, 0x15, 0x1c));
        assert_eq!(dark.tok.card2, (0x1b, 0x20, 0x2b));
        assert_eq!(dark.tok.border, (0x2c, 0x34, 0x45));
        assert_eq!(dark.tok.border_strong, (0x4a, 0x57, 0x72));
        assert_eq!(dark.tok.r_window, 14);
        assert_eq!(dark.tok.r_card, 12);
        assert_eq!(dark.tok.r_input, 10);
        assert_eq!(dark.tok.r_pill, 999);

        let light = Palette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            true,
            "#0078d7",
        ));
        assert!(light.light);
        assert_eq!(light.tok.canvas, (0xf5, 0xf6, 0xf9));
        assert_eq!(light.tok.card, (0xff, 0xff, 0xff));
    }

    #[test]
    fn test_panel_exact_200pct_dimensions() {
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let mut p = PanelState::new(s, None, 160.0);
        let (w0, h0) = p.compute_size(2.0, true);
        assert_eq!(w0, 1104);
        assert_eq!(h0, 312);
        let (px, py) = p.compute_position((0, 0, 3840, 2160), (w0 as i32, h0 as i32), 2.0);
        assert_eq!(px, (3840 - 1104) / 2);
        assert_eq!(py, 24);

        p.readonly = Some("Read-only".into());
        let (_, h_note) = p.compute_size(2.0, true);
        assert_eq!(h_note - h0, 60);
    }

    #[test]
    fn test_splash_spec_all_kinds() {
        let _guard = test_locale_guard("en");
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let sp = SplashSpec::from_event(
            "replay_saved",
            &json!({"seconds": 120, "path": "/tmp/Game_Clip.mkv"}),
            &s,
        );
        assert_eq!(sp.title, "Replay saved (120s)");
        assert_eq!(sp.subtitle, "Last 2 min \u{00b7} Game_Clip.mkv");
        assert_eq!(sp.tone, "good");

        let sp2 = SplashSpec::from_event("mic_muted", &json!({}), &s);
        assert_eq!(sp2.title, "Mic muted");
        assert_eq!(sp2.icon, "mic_off");
        assert!(sp2.subtitle.contains("Alt+F8"));
    }

    #[test]
    fn test_gpu_compact_text_format() {
        let g = gpu::GpuStats {
            name: "Example GPU 1000".into(),
            temp: Some(52),
            load: Some(24),
            power: Some(115),
            ..Default::default()
        };
        assert_eq!(
            g.compact_text(),
            "Example GPU 1000 \u{00b7} 52 \u{00b0}C \u{00b7} 24 % \u{00b7} 115 W"
        );
    }

    #[test]
    fn test_format_helpers() {
        let _guard = test_locale_guard("en");
        assert_eq!(settings::format_mmss(0), "0:00");
        assert_eq!(settings::format_mmss(125), "2:05");
        assert_eq!(settings::format_length_text(30), "30 s");
        assert_eq!(settings::format_length_text(120), "2 min");
        assert_eq!(settings::mango_key("Alt+Shift+F2"), "Alt_L+Shift_L+F2");
        assert_eq!(settings::mango_key("Alt+R"), "Alt_L+r");
    }

    #[test]
    fn test_gsr_argv_parity() {
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let argv = capture::build_gsr_argv(
            &s,
            (3840, 2160),
            Path::new("/tmp/replay"),
            Path::new("/tmp/rec"),
            &["default_output|nfua-overlay-mic".into()],
            120,
        );
        assert!(argv.windows(2).any(|w| w == ["-w", "focused"]));
        assert!(argv.windows(2).any(|w| w == ["-s", "3840x2160"]));
        assert!(argv.windows(2).any(|w| w == ["-f", "60"]));
        assert!(argv.windows(2).any(|w| w == ["-k", "hevc"]));
        assert!(argv.windows(2).any(|w| w == ["-bm", "cbr"]));
        assert!(argv.windows(2).any(|w| w == ["-q", "35000"]));
        assert!(argv.windows(2).any(|w| w == ["-c", "mkv"]));
        assert!(argv.windows(2).any(|w| w == ["-r", "120"]));
        assert!(argv.windows(2).any(|w| w == ["-o", "/tmp/replay"]));
        assert!(argv.windows(2).any(|w| w == ["-ro", "/tmp/rec"]));
        assert!(argv.windows(2).any(|w| w == ["-cursor", "yes"]));
        assert!(argv.windows(2).any(|w| w == ["-ac", "aac"]));
    }

    #[test]
    fn test_ffmpeg_record_argv_parity() {
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let argv = capture::build_ffmpeg_record_argv(
            &s,
            ":235",
            (0, 0, 1920, 1080),
            Path::new("/tmp/out.mkv"),
        );
        assert!(argv.windows(2).any(|w| w == ["-f", "x11grab"]));
        assert!(argv.windows(2).any(|w| w == ["-video_size", "1920x1080"]));
        assert!(argv.windows(2).any(|w| w == ["-i", ":235+0,0"]));
        assert_eq!(argv.last().map(String::as_str), Some("/tmp/out.mkv"));
    }

    #[test]
    fn test_status_pill_spec_recording_and_replay() {
        let _guard = test_locale_guard("en");
        assert!(StatusPillSpec::from_capture(false, false, false, 0, false, false, "top-right").is_none());
        assert!(StatusPillSpec::from_capture(true, false, true, 5, false, false, "off").is_none());
        let rec = StatusPillSpec::from_capture(true, false, true, 65, true, false, "top-right")
            .expect("recording pill");
        assert_eq!(rec.mode_str(), "recording");
        assert_eq!(rec.status_text(), "REC 1:05");
        assert_eq!(rec.full_label(), "REC 1:05 \u{00b7} MIC");

        let rec_muted = StatusPillSpec::from_capture(true, false, true, 12, true, true, "top-right")
            .expect("recording muted pill");
        assert_eq!(rec_muted.full_label(), "REC 0:12 \u{00b7} MIC OFF");

        let rep = StatusPillSpec::from_capture(false, true, true, 0, false, false, "top-right")
            .expect("replay pill");
        assert_eq!(rep.mode_str(), "replay");
        assert_eq!(rep.full_label(), "REPLAY");
    }

    #[test]
    fn test_replay_card_states_and_minimal_actions() {
        let _guard = test_locale_guard("en");
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let mut p = PanelState::new(s, None, 160.0);
        p.recorder = replay::Availability::Ready("/bin/true".into());
        assert_eq!(p.replay_card_text(), "Off");
        p.cap.replay = true;
        p.cap.capturing = true;
        assert_eq!(p.replay_card_text(), "On \u{b7} 60s");
        p.cap.buffer_seconds = 120;
        assert_eq!(p.replay_card_text(), "On \u{b7} 120s");
        assert_eq!(p.press("sall"), PanelAction::SaveReplay(None));
        p.cap.waiting = true;
        assert_eq!(p.replay_card_text(), "Armed");

        p.cap = CaptureState::default();
        p.recorder = replay::Availability::Missing;
        assert_eq!(p.replay_card_text(), "Not installed");
        assert!(p.status_text().contains("Install via App Installer"));
        assert!(p.nav_order().contains(&"replay_install"));
        assert!(!p.nav_order().contains(&"replay_toggle"));
        assert_eq!(p.press("replay_install"), PanelAction::InstallRecorder);
        p.readonly = Some("read-only".into());
        assert_eq!(p.press("replay_install"), PanelAction::None);
    }

    #[test]
    fn one_key_press_opens_the_panel_once() {
        let mut ctx = DaemonCtx::new(true, true);
        assert!(!ctx.is_hotkey_echo(), "an ordinary toggle");
        ctx.hotkey_opened = Some(Instant::now());
        assert!(ctx.is_hotkey_echo(), "the same press");
        assert!(!ctx.is_hotkey_echo(), "the next press closes");
        ctx.hotkey_opened = Instant::now().checked_sub(HOTKEY_ECHO);
        assert!(!ctx.is_hotkey_echo(), "long ago");
    }

    #[test]
    fn test_replay_ipc_routing_without_a_display() {
        let _guard = test_locale_guard("en");
        let mut ctx = DaemonCtx::new(true, true);
        let mut pending = None;
        let mut ask = |line: &str| handle_ipc_line(line, std::process::id(), &mut ctx, None, None, &mut pending);
        let st: Value =
            serde_json::from_str(ask("REPLAY status").strip_prefix("OK ").unwrap()).unwrap();
        assert_eq!(st["daemon"], true);
        assert_eq!(st["active"], false);
        assert_eq!(st["saving"], false);
        assert!(ask("REPLAY bogus").starts_with("ERR usage"));
        assert!(ask("REPLAY save nope").starts_with("ERR usage"));
        for line in ["REPLAY on", "REPLAY off", "REPLAY toggle", "REPLAY save 30", "SAVE"] {
            assert_eq!(ask(line), "ERR no display", "{line}");
        }
    }

    #[test]
    fn test_plan_json_and_privacy_storage_settings() {
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        assert!(s.desktop_capture);
        assert_eq!(s.max_disk_gb, 0);
        let plan = build_plan_json(&s);
        assert_eq!(plan["fps"], 60);
        assert_eq!(plan["codec"], "hevc");
        assert_eq!(plan["desktop_capture"], true);
        assert!(plan["gsr_argv"].is_array());
        assert!(plan["ffmpeg_argv"].is_array());
    }

    #[test]
    fn test_build_shape_rects_from_alpha_spans_bands_and_invariants() {
        // 1. Empty transparent buffer -> empty rects
        let empty = vec![0u8; 16 * 12 * 4];
        assert!(corner::build_shape_rects_from_alpha(&empty, 16, 12, 128).is_empty());

        // 2. Solid box -> 1 rect per band
        let mut solid = vec![0u8; 10 * 10 * 4];
        for y in 2..7 {
            for x in 3..8 {
                let off = (y * 10 + x) * 4;
                solid[off + 3] = 255;
            }
        }
        let rects = corner::build_shape_rects_from_alpha(&solid, 10, 10, 128);
        let tuples = |rs: &[Rectangle]| -> Vec<(i16, i16, u16, u16)> {
            rs.iter().map(|r| (r.x, r.y, r.width, r.height)).collect()
        };
        assert_eq!(tuples(&rects), vec![(3, 2, 5, 5)]);

        // 3. Multiple horizontal spans + identical consecutive rows + threshold + gap row -> exact YX_BANDED RLE
        let mut buf = vec![0u8; 12 * 8 * 4];
        let set_a = |b: &mut [u8], x: usize, y: usize, a: u8| {
            b[(y * 12 + x) * 4 + 3] = a;
        };
        // Band 1: rows 1 & 2 have [1..4) and [7..10), plus sub-threshold pixel at x=5
        for y in 1..=2 {
            for x in 1..4 {
                set_a(&mut buf, x, y, 200);
            }
            set_a(&mut buf, 5, y, 127); // below threshold=128
            for x in 7..10 {
                set_a(&mut buf, x, y, 128); // exact threshold=128
            }
        }
        // Row 3 is empty gap -> prevents band 1 from merging with band 2!
        // Band 2: row 4 has same spans [1..4) and [7..10)
        for x in 1..4 {
            set_a(&mut buf, x, 4, 255);
        }
        for x in 7..10 {
            set_a(&mut buf, x, 4, 255);
        }
        let r2 = corner::build_shape_rects_from_alpha(&buf, 12, 8, 128);
        assert_eq!(
            tuples(&r2),
            vec![(1, 1, 3, 2), (7, 1, 3, 2), (1, 4, 3, 1), (7, 4, 3, 1)]
        );
    }

    #[test]
    fn test_transparent_hud_leaves_bg_alpha_zero_and_letters_opaque() {
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        assert!(s.is_transparent_backdrop());
        let scale = 2.0;
        let (w, h) = corner::measure_corner_hud(&s, scale);
        let mut surf = ShmSurface::new_offscreen(w, h);
        let mut eng = TextEngine::new(None).expect("text engine");
        let pal = Palette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            false,
            "#3898ff",
        ));
        let st = CornerHudState::new(160.0);
        let g = gpu::GpuStats {
            name: "Example GPU 4070 Ti".into(),
            temp: Some(42),
            load: Some(6),
            power: Some(19),
            vram_used_mib: Some(3584.0),
            ..Default::default()
        };
        corner::render_corner_hud(&mut surf, &mut eng, &s, &pal, Some(&g), &SysSampler::new(), &st, scale);

        let px = surf.pixels();
        let total = (w as usize) * (h as usize);
        let opaque_cnt = px.as_chunks::<4>().0.iter().filter(|c| c[3] >= 128).count();
        let zero_cnt = px.as_chunks::<4>().0.iter().filter(|c| c[3] == 0).count();
        // Corner pixels must be completely transparent (alpha == 0)!
        assert_eq!(px[3], 0, "top-left corner must stay alpha=0");
        assert_eq!(px[(w as usize - 1) * 4 + 3], 0, "top-right corner must stay alpha=0");
        // Most of the HUD area stays transparent see-through background!
        assert!(
            zero_cnt > total / 2,
            "expected majority transparent bg pixels: zero={zero_cnt} total={total}"
        );
        // Outlined text & frametime polyline must produce opaque pixels!
        assert!(
            opaque_cnt > 1500,
            "expected crisp opaque outlined letters/graph, got {opaque_cnt}"
        );

        let rects = corner::build_shape_rects_from_alpha(px, w, h, 128);
        assert!(!rects.is_empty());
        // Verify strict ClipOrdering::YX_BANDED invariants across all generated rects
        let mut prev_y = i16::MIN;
        let mut prev_h = 0u16;
        let mut prev_x = i16::MIN;
        for r in &rects {
            assert!(r.width > 0 && r.height > 0);
            if r.y == prev_y {
                assert_eq!(r.height, prev_h);
                assert!(r.x > prev_x);
            } else {
                assert!(r.y >= prev_y.saturating_add(prev_h as i16));
                prev_y = r.y;
                prev_h = r.height;
            }
            prev_x = r.x + r.width as i16 - 1;
        }

        // Solid card mode fills the card instead of leaving background alpha 0
        let mut s_card = s.clone();
        s_card.hud_backdrop = "card".into();
        let mut surf_c = ShmSurface::new_offscreen(w, h);
        corner::render_corner_hud(&mut surf_c, &mut eng, &s_card, &pal, Some(&g), &SysSampler::new(), &st, scale);
        assert_eq!(surf_c.pixels()[((h as usize / 2) * (w as usize) + (w as usize / 2)) * 4 + 3], 255);

        if let Ok(out_path) = env::var("NFUA_HUD_PREVIEW_PNG") {
            if !out_path.trim().is_empty() {
                // Split backdrop composite preview: left=bright snow white, right=dark forest shadow
                let mut scene = ShmSurface::new_offscreen(w, h);
                scene.fill_rect(0, 0, w as i32 / 2, h as i32, (238, 244, 250));
                scene.fill_rect(w as i32 / 2, 0, w as i32 - w as i32 / 2, h as i32, (16, 20, 28));
                let dst = scene.pixels_mut();
                for (i, c) in px.as_chunks::<4>().0.iter().enumerate() {
                    let a = c[3] as u32;
                    if a > 0 {
                        let inv = 255 - a;
                        let off = i * 4;
                        dst[off] = ((c[0] as u32 * a + dst[off] as u32 * inv + 127) / 255) as u8;
                        dst[off + 1] = ((c[1] as u32 * a + dst[off + 1] as u32 * inv + 127) / 255) as u8;
                        dst[off + 2] = ((c[2] as u32 * a + dst[off + 2] as u32 * inv + 127) / 255) as u8;
                    }
                }
                let p = Path::new(&out_path);
                if let Some(parent) = p.parent() {
                    fs::create_dir_all(parent).expect("create hud preview parent dir");
                }
                scene.save_png(p).expect("save NFUA_HUD_PREVIEW_PNG");
            }
        }
    }

    #[test]
    fn test_hud_drag_placement_roundtrip() {
        let scr = (0, 0, 3840, 2160);
        let size = (490, 520);
        let scale = 2.0;
        for target in [(40, 60), (3200, 50), (48, 1550), (3100, 1520)] {
            let (pos, ox, oy) = corner::hud_placement_from_coords(scr, target, size, scale);
            let mut cfg = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
            cfg.hud_position = pos;
            cfg.hud_offset_x = ox;
            cfg.hud_offset_y = oy;
            let placed = corner::place_corner_hud(&cfg, scr, size, scale);
            assert_eq!(placed, target, "round-trip failed for {target:?}");
        }
    }

    #[test]
    fn test_alt_r_cycles_mangohud_and_never_maps_corner_window() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("nfua-overlay-hud-test-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let cfg_p = dir.join("settings.json");
        let mango_p = dir.join("MangoHud.conf");
        fs::write(
            &cfg_p,
            r#"{"hud_preset":"custom","hud_items":"fps,gpu_load,cpu_load","hud_start":"hidden","hotkeys_enabled":true}"#,
        )
        .unwrap();

        let mut ctx = DaemonCtx::new(true, true);
        ctx.panel.cfg = OverlaySettings::from_path(&cfg_p);
        assert!(!ctx.hud_visible);
        assert_eq!(ctx.panel.hud_mode(), "off");
        assert_eq!(hud::launch_option(), "MANGOHUD=1 MANGOHUD_CONFIG=read_cfg %command%");

        // 1. Off -> Minimal: atomic MangoHud.conf write with fps_only + no toggle_hud + no no_display
        assert_eq!(ctx.cycle_hud_mode_at(&cfg_p, &mango_p), "minimal");
        assert!(!ctx.hud_visible, "Alt+R must never map X11 corner_win");
        assert!(!ctx.panel.hud_visible);
        assert_eq!(ctx.panel.hud_mode(), "minimal");
        assert_eq!(ctx.panel.cfg.hud_full_preset, "custom");
        let mh1 = fs::read_to_string(&mango_p).expect("MangoHud.conf minimal");
        assert!(mh1.contains("fps_only\n"));
        assert!(mh1.contains("background_alpha=0.00\n"));
        assert!(!mh1.contains("\nno_display\n"));
        assert!(!mh1.contains("toggle_hud="), "daemon handles Alt+R directly");

        // 2. Minimal -> Full: restores custom preset, drops fps_only, keeps no_display absent
        assert_eq!(ctx.cycle_hud_mode_at(&cfg_p, &mango_p), "full");
        assert!(!ctx.hud_visible, "Alt+R must never map X11 corner_win");
        assert_eq!(ctx.panel.hud_mode(), "full");
        assert_eq!(ctx.panel.cfg.hud_preset, "custom");
        let mh2 = fs::read_to_string(&mango_p).expect("MangoHud.conf full");
        assert!(!mh2.contains("fps_only"));
        assert!(mh2.contains("gpu_stats\n"));
        assert!(mh2.contains("cpu_stats\n"));
        assert!(mh2.contains("background_alpha=0.00\n"));
        assert!(!mh2.contains("\nno_display\n"));

        // 3. Full -> Off: writes no_display while preserving preferred full preset
        assert_eq!(ctx.cycle_hud_mode_at(&cfg_p, &mango_p), "off");
        assert!(!ctx.hud_visible, "Alt+R must never map X11 corner_win");
        assert_eq!(ctx.panel.hud_mode(), "off");
        assert_eq!(ctx.panel.cfg.hud_preset, "custom");
        let mh3 = fs::read_to_string(&mango_p).expect("MangoHud.conf off");
        assert!(mh3.lines().any(|l| l.trim() == "no_display"));
        assert_eq!(
            ctx.panel.state_json(false, json!({}), json!({}), ctx.hud_visible)["hud_open"],
            false
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_ipc_state_and_hud_mode_without_corner_window() {
        let mut ctx = DaemonCtx::new(true, true);
        assert!(!ctx.hud_visible);
        let mut pending = None;
        let st_raw = handle_ipc_line("STATE", std::process::id(), &mut ctx, None, None, &mut pending);
        let st: Value = serde_json::from_str(&st_raw).expect("STATE json");
        assert_eq!(st["hud_open"], false);
        assert!(matches!(st["hud_mode"].as_str(), Some("off" | "minimal" | "full")));

        let status_raw = handle_ipc_line("STATUS", std::process::id(), &mut ctx, None, None, &mut pending);
        let status: Value = serde_json::from_str(&status_raw).expect("STATUS json");
        assert_eq!(status["hud_visible"], false);
        assert!(matches!(status["hud_mode"].as_str(), Some("off" | "minimal" | "full")));
        assert!(!ctx.hud_visible);
    }

    #[test]
    fn test_ipc_security_gates_lock_key_and_peer_automation() {
        // KEY is refused outside test_mode and allowed inside test_mode.
        assert!(check_ipc_gates("KEY", "Escape", 1234, false, false, false).is_some());
        assert!(check_ipc_gates("KEY", "Escape", 1234, false, false, true).is_none());

        // Every mutating verb is refused when locked.
        for (verb, rest) in [
            ("SHOW", ""),
            ("TOGGLE", ""),
            ("SPLASH", "{\"kind\":\"error\"}"),
            ("RECORD", "start"),
            ("REPLAY", "on"),
            ("SAVE", ""),
            ("MIC", "unmute"),
            ("BENCH", ""),
            ("HOTKEY", "record"),
        ] {
            assert!(
                check_ipc_gates(verb, rest, 1234, true, false, false)
                    .unwrap_or_default()
                    .contains("locked"),
                "{verb} {rest} must be blocked while locked"
            );
        }
        // Read-only verbs remain allowed even while locked.
        assert!(check_ipc_gates("STATUS", "", 0, true, false, false).is_none());
        assert!(check_ipc_gates("REPLAY", "status", 0, true, false, false).is_none());
        assert!(check_ipc_gates("PING", "", 0, true, false, false).is_none());

        // Fail-closed peer_pid=0 is rejected for mutating verbs on live daemon.
        assert!(
            check_ipc_gates("RECORD", "start", 0, false, false, false)
                .unwrap_or_default()
                .contains("automation")
        );
        assert!(
            check_ipc_gates("SHOW", "", 0, false, false, false)
                .unwrap_or_default()
                .contains("automation")
        );
    }

    #[test]
    fn test_wcag_aa_contrast_and_render_overlay_panel_v4_preview_png() {
        for palette_id in [
            ModernPaletteId::TitaniumNeon,
            ModernPaletteId::HighSepGraphite,
        ] {
            for is_light in [false, true] {
                for accent in ["#0078d7", "#3898ff"] {
                    let tok = ModernTokens::for_palette(palette_id, is_light, accent);
                    for bg in [tok.canvas, tok.sidebar, tok.card, tok.card2] {
                        let muted = theme::muted_aa(&tok, bg);
                        assert!(
                            shell_theme::contrast_ratio_rgb(muted, bg) >= 4.5,
                            "muted_aa failed WCAG AA on {bg:?}: {:?}",
                            muted
                        );
                    }
                    for fill in [tok.accent, tok.danger, tok.warning, tok.success] {
                        let (sbg, sfg) = theme::solid_pill_pair(fill);
                        assert!(
                            shell_theme::contrast_ratio_rgb(sfg, sbg) >= 4.5,
                            "solid_pill_pair failed WCAG AA for {fill:?}"
                        );
                    }
                }
            }
        }

        // Verify minimalist obsidian surface contrast for hero tile text & active accents
        let obsidian = (14, 18, 26);
        for fg in [(34, 197, 94), (239, 68, 68), (56, 189, 248), (255, 255, 255)] {
            let safe_fg = theme::ensure_aa_fg(fg, obsidian);
            assert!(
                shell_theme::contrast_ratio_rgb(safe_fg, obsidian) >= 4.5,
                "accent contrast insufficient on obsidian: {fg:?} -> {safe_fg:?}"
            );
        }

        let _guard = test_locale_guard("en");
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let mut p = PanelState::new(s.clone(), None, 160.0);
        p.recorder = replay::Availability::Ready("/bin/true".into());
        p.cap.replay = true;
        p.cap.capturing = true;
        p.cap.buffer_seconds = 60;
        p.cfg.hud_start = "shown".into();
        p.cfg.hud_preset = "minimal".into();
        p.cfg.hotkeys_enabled = true;

        let scale = 2.0f32;
        let (pw, ph) = p.compute_size(scale, true);
        assert_eq!((pw, ph), (1104, 312));
        let mut eng = TextEngine::new(None).expect("text engine");
        eng.set_mode(TextMode::HardPixel);
        let mut icons = OverlayIcons::new();
        let pal = Palette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            false,
            "#0078d7",
        ));

        // 1. Solid fallback (`backdrop = None`) still renders cleanly with 9 hit targets
        let mut surf_solid = ShmSurface::new_offscreen(pw, ph);
        p.render(&mut surf_solid, &mut eng, &mut icons, &pal, None, scale, true);
        assert_eq!(p.hits.len(), 9, "3 tiles + save pill + 5 rail buttons = 9 hits");

        // 2. Synthesize a vibrant cosmic nebula / game backdrop to showcase live frosted glass
        let scene_w = 1320u32;
        let scene_h = 460u32;
        let mut scene = ShmSurface::new_offscreen(scene_w, scene_h);
        {
            let sw = scene_w as f32;
            let sh = scene_h as f32;
            let buf = scene.pixels_mut();
            for y in 0..scene_h {
                let fy = y as f32 / sh;
                for x in 0..scene_w {
                    let fx = x as f32 / sw;
                    // Layered colorful nebula clouds + diagonal plasma beams + horizon glow
                    let n1 = (-( (fx - 0.24).powi(2) * 10.0 + (fy - 0.36).powi(2) * 14.0 )).exp();
                    let n2 = (-( (fx - 0.54).powi(2) * 11.0 + (fy - 0.42).powi(2) * 10.0 )).exp();
                    let n3 = (-( (fx - 0.80).powi(2) * 12.0 + (fy - 0.34).powi(2) * 13.0 )).exp();
                    let beam = (-( (fy - (0.70 - fx * 0.48)).powi(2) * 55.0 )).exp();
                    let grid_x = if x % 64 < 2 { 0.16 } else { 0.0 };
                    let grid_y = if y % 64 < 2 && fy > 0.55 { 0.18 } else { 0.0 };
                    let wave = (fx * 18.0 + fy * 10.0).sin() * 0.5 + 0.5;
                    let r = 14.0
                        + 30.0 * (1.0 - fy)
                        + 215.0 * n2
                        + 235.0 * n1 * 0.45
                        + 170.0 * beam * 0.65
                        + 55.0 * wave * n2
                        + grid_x * 90.0;
                    let g = 18.0
                        + 42.0 * n1
                        + 195.0 * n1
                        + 70.0 * n2
                        + 195.0 * n3
                        + 120.0 * beam
                        + grid_y * 140.0;
                    let b = 36.0
                        + 68.0 * (1.0 - fx * 0.4)
                        + 135.0 * n1
                        + 225.0 * n2
                        + 255.0 * n3
                        + 210.0 * beam
                        + (grid_x + grid_y) * 180.0;
                    let idx = ((y * scene_w + x) * 4) as usize;
                    buf[idx] = b.clamp(0.0, 255.0) as u8;
                    buf[idx + 1] = g.clamp(0.0, 255.0) as u8;
                    buf[idx + 2] = r.clamp(0.0, 255.0) as u8;
                    buf[idx + 3] = 255;
                }
            }
            // Crisp bright stars + game planet orb so the frosted blur visually pops
            draw::fill_circle(&mut scene, 360.0, 170.0, 32.0, (251, 191, 36));
            draw::fill_circle(&mut scene, 710.0, 195.0, 42.0, (236, 72, 153));
            draw::fill_circle(&mut scene, 1020.0, 155.0, 36.0, (56, 189, 248));
            for &(sx, sy, sr, sc) in &[
                (140.0, 90.0, 2.5, (255, 255, 255)),
                (290.0, 110.0, 3.0, (167, 243, 208)),
                (520.0, 130.0, 3.2, (253, 224, 71)),
                (640.0, 240.0, 2.8, (244, 114, 182)),
                (870.0, 120.0, 3.0, (125, 211, 252)),
                (1170.0, 260.0, 2.6, (255, 255, 255)),
                (210.0, 375.0, 2.4, (196, 181, 253)),
                (960.0, 390.0, 2.8, (103, 232, 249)),
            ] {
                draw::fill_circle(&mut scene, sx, sy, sr, sc);
            }
        }

        let dx = ((scene_w - pw) / 2) as usize;
        let dy = 36usize;
        let mut crop = vec![0u8; (pw * ph * 4) as usize];
        for row in 0..ph as usize {
            let src_off = ((dy + row) * scene_w as usize + dx) * 4;
            let dst_off = row * (pw as usize) * 4;
            let len = (pw as usize) * 4;
            crop[dst_off..dst_off + len].copy_from_slice(&scene.pixels()[src_off..src_off + len]);
        }
        let blurred = draw::frosted_blur_bgra(&crop, pw, ph, (5.0 * scale).round() as usize);
        assert_eq!(blurred.len(), crop.len());

        let mut surf_glass = ShmSurface::new_offscreen(pw, ph);
        p.render(
            &mut surf_glass,
            &mut eng,
            &mut icons,
            &pal,
            Some(&blurred),
            scale,
            true,
        );
        assert_eq!(p.hits.len(), 9);

        // Verify frosted glass interior genuinely blends underlying nebula brightness (differs from solid)
        let mid_idx = ((150usize * pw as usize) + (pw as usize / 2)) * 4;
        assert_ne!(
            &surf_glass.pixels()[mid_idx..mid_idx + 3],
            &surf_solid.pixels()[mid_idx..mid_idx + 3],
            "frosted panel pixels must blend live blurred backdrop instead of opaque obsidian"
        );

        // Composite onto colorful nebula scene using exact outer rounded pill clip (zero square corners)
        let r_win = ModernTokens::radius_px(pal.tok.r_window, pw as i32, ph as i32, scale) as f32;
        let pre_corner_pixel = [
            scene.pixels()[(dy * scene_w as usize + dx) * 4],
            scene.pixels()[(dy * scene_w as usize + dx) * 4 + 1],
            scene.pixels()[(dy * scene_w as usize + dx) * 4 + 2],
        ];
        {
            let sw = scene_w as usize;
            let spx = scene.pixels_mut();
            let gpx = surf_glass.pixels();
            let pw_f = pw as f32;
            let ph_f = ph as f32;
            for py in 0..ph as usize {
                let fy = py as f32 + 0.5;
                let dy_edge = if fy < r_win {
                    r_win - fy
                } else if fy > ph_f - r_win {
                    fy - (ph_f - r_win)
                } else {
                    0.0
                };
                for px in 0..pw as usize {
                    let fx = px as f32 + 0.5;
                    let dx_edge = if fx < r_win {
                        r_win - fx
                    } else if fx > pw_f - r_win {
                        fx - (pw_f - r_win)
                    } else {
                        0.0
                    };
                    let cov = if dx_edge == 0.0 || dy_edge == 0.0 {
                        1.0
                    } else {
                        (r_win + 0.5 - (dx_edge * dx_edge + dy_edge * dy_edge).sqrt()).clamp(0.0, 1.0)
                    };
                    if cov > 0.001 {
                        let di = ((dy + py) * sw + (dx + px)) * 4;
                        let si = (py * pw as usize + px) * 4;
                        if cov >= 0.999 {
                            spx[di..di + 4].copy_from_slice(&gpx[si..si + 4]);
                        } else {
                            let inv = 1.0 - cov;
                            spx[di] = ((spx[di] as f32) * inv + (gpx[si] as f32) * cov).round() as u8;
                            spx[di + 1] = ((spx[di + 1] as f32) * inv + (gpx[si + 1] as f32) * cov).round() as u8;
                            spx[di + 2] = ((spx[di + 2] as f32) * inv + (gpx[si + 2] as f32) * cov).round() as u8;
                            spx[di + 3] = 255;
                        }
                    }
                }
            }
        }
        // Corner pixel outside rounded pill radius remains exact untouched nebula backdrop!
        assert_eq!(
            &scene.pixels()[(dy * scene_w as usize + dx) * 4..(dy * scene_w as usize + dx) * 4 + 3],
            &pre_corner_pixel,
            "outer rounded corner outside X11 Shape mask must have zero square dark artifact"
        );

        // Also verify active-recording & HUD Off state renders cleanly with 7 hits
        let mut p_rec = PanelState::new(s, None, 160.0);
        p_rec.recorder = replay::Availability::Ready("/bin/true".into());
        p_rec.cap.replay = false;
        p_rec.cap.recording = true;
        p_rec.cap.record_seconds = 84;
        p_rec.cfg.hud_start = "hidden".into();
        let mut surf_rec = ShmSurface::new_offscreen(pw, ph);
        p_rec.render(&mut surf_rec, &mut eng, &mut icons, &pal, Some(&blurred), scale, true);
        assert_eq!(p_rec.hits.len(), 8, "3 tiles + 5 rail buttons = 8 hits when Replay off");

        if let Ok(out_path) = env::var("NFUA_OVERLAY_PREVIEW_PNG") {
            if !out_path.trim().is_empty() {
                let path = Path::new(&out_path);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).expect("create preview parent dir");
                }
                scene.save_png(path).expect("save NFUA_OVERLAY_PREVIEW_PNG");
            }
        }
    }

    #[test]
    fn test_overlay_i18n_uk_and_en() {
        let _guard = test_locale_guard("uk");
        let s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let mut p = PanelState::new(s.clone(), None, 160.0);
        p.recorder = replay::Availability::Ready("/bin/true".into());
        assert_eq!(p.replay_card_text(), "Вимк.");
        p.cap.replay = true;
        p.cap.capturing = true;
        assert_eq!(p.replay_card_text(), "Увімк. · 60с");
        assert!(p.status_text().contains("Миттєвий повтор"));

        let sp = SplashSpec::from_event(
            "replay_saved",
            &json!({"seconds": 120, "path": "/tmp/Game_Clip.mkv"}),
            &s,
        );
        assert!(sp.title.contains("Повтор збережено"));
        assert!(sp.subtitle.contains("Game_Clip.mkv"));

        let pill = StatusPillSpec::from_capture(true, false, true, 12, true, true, "top-right")
            .expect("recording muted pill");
        assert!(pill.full_label().contains("МІКР. ВИМК."));

        let scale = 2.0f32;
        let (pw, ph) = p.compute_size(scale, true);
        let mut surf = ShmSurface::new_offscreen(pw, ph);
        let mut eng = TextEngine::new(None).expect("text engine");
        let mut icons = OverlayIcons::new();
        let pal = Palette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            false,
            "#3898ff",
        ));
        p.render(&mut surf, &mut eng, &mut icons, &pal, None, scale, true);
        assert_eq!(p.hits.len(), 9);

        let mut sw = ShmSurface::new_offscreen(1840, 1280);
        let mut sst = settings_win::SettingsWinState::new(settings_win::SettingsPage::Hud, true);
        for page in settings_win::SettingsPage::ALL {
            sst.page = page;
            settings_win::render_settings_window(&mut sw, &mut eng, &mut sst, &pal.tok, scale);
            assert!(sst.hit_count() > 0);
        }
        assert_eq!(settings_win::SettingsPage::Hotkeys.label(), "Гарячі клавіші");

        let mut bv = bench::BenchViewerState::new(true);
        bv.runs.clear();
        bench::render_bench_viewer(&mut sw, &mut eng, &mut bv, &pal.tok, scale);
    }

    #[test]
    fn test_hud_read_cfg_first_no_display_and_key_helper_toggle_suppression() {
        let mut s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        s.hotkeys_enabled = false;
        s.hud_start = "shown".into();

        // env_line MUST start with read_cfg and NEVER emit no_display
        let env_pro = hud::env_line(&s, "pro").unwrap();
        assert!(env_pro.starts_with("read_cfg"), "got {env_pro}");
        assert!(!env_pro.split(',').any(|t| t == "no_display" || t.starts_with("no_display=")));

        // When shown, block_lines emits no_display=0
        let shown_no_helper = hud::block_lines_with_helper(&s, false);
        assert!(shown_no_helper.iter().any(|l| l == "no_display=0"), "{shown_no_helper:?}");
        assert!(shown_no_helper.iter().any(|l| l.starts_with("toggle_hud=")), "{shown_no_helper:?}");

        // When --key-helper is active, toggle_hud= MUST be suppressed even if s.hotkeys_enabled == false
        let shown_with_helper = hud::block_lines_with_helper(&s, true);
        assert!(shown_with_helper.iter().any(|l| l == "no_display=0"));
        assert!(!shown_with_helper.iter().any(|l| l.starts_with("toggle_hud=")), "{shown_with_helper:?}");
    }

    #[test]
    fn test_merge_mango_text_survives_missing_end_marker() {
        let old = format!("{}\nfps_limit=60\nuser_custom=1\n", settings::MANGO_BEGIN);
        let ours = vec!["fps".into(), "no_display=0".into()];
        let merged = settings::merge_mango_text(&old, &ours, None);
        assert!(merged.contains("user_custom=1"), "unclosed BEGIN must not delete user lines:\n{merged}");
        assert!(merged.contains(settings::MANGO_END), "{merged}");
        assert_eq!(merged.matches(settings::MANGO_BEGIN).count(), 1);
    }

    #[test]
    fn test_gpu_sysfs_rtd3_simpledrm_and_intel_clock() {
        let dir = env::temp_dir().join(format!("nfua-ov-gpu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let drm = dir.join("sys/class/drm");

        // card0: simpledrm (must be skipped even with temp1_input!)
        let c0 = drm.join("card0/device");
        fs::create_dir_all(c0.join("hwmon/hwmon0")).unwrap();
        fs::write(c0.join("uevent"), "DRIVER=simpledrm\n").unwrap();
        fs::write(c0.join("hwmon/hwmon0/temp1_input"), "99000\n").unwrap();

        // card1: offload GPU suspended via RTD3 (must be skipped!)
        let c1 = drm.join("card1/device");
        fs::create_dir_all(c1.join("power")).unwrap();
        fs::create_dir_all(c1.join("hwmon/hwmon1")).unwrap();
        fs::write(c1.join("vendor"), "0x10de\n").unwrap();
        fs::write(c1.join("boot_vga"), "0\n").unwrap();
        fs::write(c1.join("power/runtime_status"), "suspended\n").unwrap();
        fs::write(c1.join("hwmon/hwmon1/temp1_input"), "80000\n").unwrap();

        // card2: active boot Intel iGPU with gt_act_freq_mhz
        let c2 = drm.join("card2");
        fs::create_dir_all(c2.join("device/power")).unwrap();
        fs::write(c2.join("device/vendor"), "0x8086\n").unwrap();
        fs::write(c2.join("device/boot_vga"), "1\n").unwrap();
        fs::write(c2.join("device/power/runtime_status"), "active\n").unwrap();
        fs::write(c2.join("gt_act_freq_mhz"), "1150\n").unwrap();

        let st = gpu::read_sysfs_gpu_in(&drm).expect("active Intel iGPU selected");
        assert_eq!(st.name, "Intel GPU");
        assert_eq!(st.clock_mhz, Some(1150));
        assert_eq!(st.temp, None);

        // Also verify VA-API render node selection skips simpledrm/suspended dGPU and picks renderD128
        let dev_drm = drm.join("card2/device/drm");
        fs::create_dir_all(&dev_drm).unwrap();
        fs::write(dev_drm.join("renderD128"), "").unwrap();
        fs::create_dir_all(dir.join("dev/dri")).unwrap();
        fs::write(dir.join("dev/dri/renderD128"), "").unwrap();
        let node = capture::pick_vaapi_render_node_in(&dir, true).expect("vaapi render node");
        assert_eq!(node, "/dev/dri/renderD128");
        let va_argv = capture::build_ffmpeg_record_argv_for_encoder(
            &OverlaySettings::from_path(Path::new("/nonexistent/settings.json")),
            ":0",
            (0, 0, 1920, 1080),
            Path::new("/tmp/out.mp4"),
            "h264_vaapi",
            Some(&node),
        );
        assert!(va_argv.windows(2).any(|w| w == ["-vaapi_device", "/dev/dri/renderD128"]), "{va_argv:?}");
        assert!(va_argv.windows(2).any(|w| w == ["-c:v", "h264_vaapi"]), "{va_argv:?}");
        assert!(va_argv.iter().any(|a| a.contains("format=nv12,hwupload")), "{va_argv:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_fullscreen_suppresses_splash_and_idle_tick_gate() {
        let mut ctx = DaemonCtx::new(true, true);

        // Fullscreen active MUST suppress splash mapping (preserves direct scanout FLIP).
        assert!(!ctx.should_suppress_splash(false));
        assert!(ctx.should_suppress_splash(true));

        // Session lock also suppresses splash even outside fullscreen.
        let live_ctx = DaemonCtx::new(false, true);
        live_ctx.lock_wake_flag.store(true, Ordering::Release);
        assert!(live_ctx.should_suppress_splash(false));
        assert!(live_ctx.should_suppress_splash(true));

        // Idle keypress wakeup (no state change, no capture, no dot, no splash) MUST skip background tick.
        assert!(!ctx.needs_background_tick(false));

        // Actual state change (hotkey fired or splash expired) ticks immediately.
        assert!(ctx.needs_background_tick(true));

        // Active dot / splash / recording / replay keeps the 250 ms tick active.
        ctx.dot_visible = true;
        assert!(ctx.needs_background_tick(false));
        ctx.dot_visible = false;

        ctx.splash_visible = true;
        assert!(ctx.needs_background_tick(false));
        ctx.splash_visible = false;

        ctx.panel.cap.recording = true;
        assert!(ctx.needs_background_tick(false));
        ctx.panel.cap.recording = false;

        ctx.panel.cap.replay = true;
        assert!(ctx.needs_background_tick(false));
        ctx.panel.cap.replay = false;

        assert!(!ctx.needs_background_tick(false));
    }

    #[test]
    fn test_overlay_close_fires_only_on_matching_mouseup() {
        assert!(overlay_close_should_fire(true, Some("close")));
        assert!(!overlay_close_should_fire(true, Some("settings")));
        assert!(!overlay_close_should_fire(true, None));
        assert!(!overlay_close_should_fire(false, Some("close")));
        for key in ["record_toggle", "replay_toggle", "sall", "hud_cycle", "shot", "mic", "settings", "folder", "close"] {
            assert!(overlay_hit_should_fire(Some(key), Some(key)));
            assert!(!overlay_hit_should_fire(Some(key), Some("other")));
            assert!(!overlay_hit_should_fire(Some(key), None));
        }
    }

    #[test]
    fn test_hud_opacity_zero_uses_transparent_cutout_in_card_mode() {
        let mut s = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        s.hud_backdrop = "card".into();
        s.hud_opacity = 0;
        let scale = 2.0f32;
        let (w, h) = corner::measure_corner_hud(&s, scale);
        let mut surf = ShmSurface::new_offscreen(w, h);
        let mut eng = TextEngine::new(None).expect("text engine");
        let pal = Palette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            false,
            "#3898ff",
        ));
        let st = CornerHudState::new(160.0);
        corner::render_corner_hud(&mut surf, &mut eng, &s, &pal, None, &SysSampler::new(), &st, scale);
        assert_eq!(surf.pixels()[3], 0, "hud_opacity == 0 in card mode must stay transparent cutout");
    }
}
