//! Drift-free X11 window geometry persistence & zero-flicker placement.
//!
//! Features:
//! - Atomic JSON persistence to `~/.config/nfua/<app>/windows.json` via [`crate::config::merge_write`],
//!   keyed by window name (`"main"`, `"properties"`, ...) and storing both logical and exact physical
//!   coordinates so 200% HiDPI save/restore has zero rounding drift.
//! - Exact outer frame queries (`translate_coordinates` minus `_NET_FRAME_EXTENTS`, with reparented
//!   WM parent fallback and unframed `(0, 0, 0, 0)` fallback) so WM titlebar height never drifts.
//! - `_NET_WORKAREA` clamping and full 18-word ICCCM `WM_NORMAL_HINTS` (`NorthWestGravity`).
//! - Zero-flicker window creation (`BackPixmap::NONE`, `Gravity::NORTH_WEST`, `graphics_exposures(0)`,
//!   `WM_DELETE_WINDOW`, and `WM_NORMAL_HINTS`) ready for pre-map [`crate::shm_surface::ShmSurface`] paint.
//! - `_NET_WM_STATE_ABOVE` always-on-top and `_NET_ACTIVE_WINDOW` raise/activate helpers.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, SK as ShapeKind, SO as ShapeOp};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, BackPixmap, ClientMessageEvent, ClipOrdering, ConfigureWindowAux,
    ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gravity, InputFocus, PropMode,
    Rectangle, StackMode, Window, WindowClass,
};
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::config;
use crate::paths;
use crate::x11::{self, Rect};

const US_POSITION: u32 = 1 << 0;
const US_SIZE: u32 = 1 << 1;
const P_POSITION: u32 = 1 << 2;
const P_SIZE: u32 = 1 << 3;
const P_MIN_SIZE: u32 = 1 << 4;
const P_MAX_SIZE: u32 = 1 << 5;
const P_WIN_GRAVITY: u32 = 1 << 9;

/// Persisted or restored window geometry in physical X11 device pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SavedGeom {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub maximized: bool,
    pub scale: f32,
}

impl SavedGeom {
    pub fn new(x: i32, y: i32, w: u32, h: u32, maximized: bool, scale: f32) -> Self {
        Self {
            x,
            y,
            w,
            h,
            maximized,
            scale: if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            },
        }
    }
}

/// Atomic per-app store for window geometries (`~/.config/nfua/<app>/windows.json`).
///
/// Each entry stores both logical pixels (`x`, `y`, `w`, `h`, `max`) for cross-scale
/// compatibility and exact physical pixels (`px.{x, y, w, h, scale}`) so repeated
/// open/close cycles at 200% HiDPI never accumulate rounding drift.
#[derive(Debug, Clone)]
pub struct WindowGeomStore {
    path: PathBuf,
}

impl WindowGeomStore {
    /// Open the standard store at `~/.config/nfua/<app>/windows.json`.
    pub fn for_app(app: &str) -> io::Result<Self> {
        Ok(Self {
            path: paths::config_dir(app)?.join("windows.json"),
        })
    }

    /// Open a store backed by an explicit file path (useful for tests or custom overrides).
    pub fn from_path(path: PathBuf) -> Self {
        Self { path }
    }

    /// Path to the backing `windows.json` file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load saved geometry for `window_name` (e.g. `"main"`, `"properties"`), returning
    /// physical device pixels for `scale`.
    pub fn load(&self, window_name: &str, scale: f32) -> Option<SavedGeom> {
        let root = config::read(&self.path);
        let entry = root.get(window_name)?;
        let eff_scale = if scale.is_finite() && scale >= 0.5 {
            scale
        } else {
            1.0
        };

        if let Some(obj) = entry.as_object() {
            let maximized = obj
                .get("max")
                .or_else(|| obj.get("maximized"))
                .and_then(Value::as_bool)
                .unwrap_or(false);

            // Prefer exact physical pixels when saved at the same scale factor.
            if let Some(px) = obj.get("px").and_then(Value::as_object) {
                let scale_matches = px
                    .get("scale")
                    .and_then(Value::as_f64)
                    .map(|s| (s - f64::from(eff_scale)).abs() < 0.05)
                    .unwrap_or(true);
                if scale_matches {
                    if let (Some(x), Some(y), Some(w), Some(h)) = (
                        json_i32(px.get("x")),
                        json_i32(px.get("y")),
                        json_u32(px.get("w")),
                        json_u32(px.get("h")),
                    ) {
                        if w > 0 && h > 0 {
                            return Some(SavedGeom {
                                x,
                                y,
                                w,
                                h,
                                maximized,
                                scale: eff_scale,
                            });
                        }
                    }
                }
            }

            // Logical pixel object (or scale-changed fallback).
            let x = json_i32(obj.get("x"))?;
            let y = json_i32(obj.get("y"))?;
            let w = json_u32(obj.get("w"))?;
            let h = json_u32(obj.get("h"))?;
            if w == 0 || h == 0 {
                return None;
            }
            return Some(SavedGeom {
                x: ((x as f32) * eff_scale).round() as i32,
                y: ((y as f32) * eff_scale).round() as i32,
                w: (((w as f32) * eff_scale).round() as u32).max(1),
                h: (((h as f32) * eff_scale).round() as u32).max(1),
                maximized,
                scale: eff_scale,
            });
        }

        // Legacy 4- or 5-element logical array `[x, y, w, h, max?]`.
        if let Some(arr) = entry.as_array() {
            if arr.len() >= 4 {
                let x = json_i32(arr.first())?;
                let y = json_i32(arr.get(1))?;
                let w = json_u32(arr.get(2))?;
                let h = json_u32(arr.get(3))?;
                if w == 0 || h == 0 {
                    return None;
                }
                let maximized = arr.get(4).and_then(Value::as_bool).unwrap_or(false);
                return Some(SavedGeom {
                    x: ((x as f32) * eff_scale).round() as i32,
                    y: ((y as f32) * eff_scale).round() as i32,
                    w: (((w as f32) * eff_scale).round() as u32).max(1),
                    h: (((h as f32) * eff_scale).round() as u32).max(1),
                    maximized,
                    scale: eff_scale,
                });
            }
        }

        None
    }

    /// Atomically persist `geom` under `window_name` using `config::merge_write`,
    /// preserving all sibling window entries in `windows.json`.
    pub fn save(&self, window_name: &str, geom: SavedGeom) -> Result<(), String> {
        if window_name.is_empty() || geom.w == 0 || geom.h == 0 {
            return Ok(());
        }
        let eff_scale = if geom.scale.is_finite() && geom.scale >= 0.5 {
            geom.scale
        } else {
            1.0
        };
        let lx = ((geom.x as f32) / eff_scale).round() as i32;
        let ly = ((geom.y as f32) / eff_scale).round() as i32;
        let lw = (((geom.w as f32) / eff_scale).round() as u32).max(1);
        let lh = (((geom.h as f32) / eff_scale).round() as u32).max(1);
        let scale_rounded = ((f64::from(eff_scale)) * 100.0).round() / 100.0;

        let mut changes = Map::new();
        changes.insert(
            window_name.to_string(),
            json!({
                "x": lx,
                "y": ly,
                "w": lw,
                "h": lh,
                "max": geom.maximized,
                "px": {
                    "x": geom.x,
                    "y": geom.y,
                    "w": geom.w,
                    "h": geom.h,
                    "scale": scale_rounded,
                }
            }),
        );
        config::merge_write(&self.path, &changes, &[], true).map(|_| ())
    }

    /// Remove a stored window entry atomically.
    pub fn remove(&self, window_name: &str) -> Result<(), String> {
        let empty = Map::new();
        config::merge_write(&self.path, &empty, &[window_name], true).map(|_| ())
    }
}

fn json_i32(v: Option<&Value>) -> Option<i32> {
    match v? {
        Value::Number(n) => n
            .as_i64()
            .and_then(|i| i32::try_from(i).ok())
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.round() as i32)),
        _ => None,
    }
}

fn json_u32(v: Option<&Value>) -> Option<u32> {
    match v? {
        Value::Number(n) => n
            .as_u64()
            .and_then(|u| u32::try_from(u).ok())
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f.round() as u32)
            }),
        _ => None,
    }
}

fn intern_atom<C: Connection>(conn: &C, name: &[u8]) -> Option<Atom> {
    conn.intern_atom(false, name)
        .ok()?
        .reply()
        .ok()
        .map(|r| r.atom)
}

/// Read `_NET_FRAME_EXTENTS` `(left, right, top, bottom)` on `win` (returns `(0, 0, 0, 0)` if absent).
pub fn read_frame_extents<C: Connection>(conn: &C, win: Window) -> (i32, i32, i32, i32) {
    let Some(atom) = intern_atom(conn, b"_NET_FRAME_EXTENTS") else {
        return (0, 0, 0, 0);
    };
    let Ok(cookie) = conn.get_property(false, win, atom, AtomEnum::CARDINAL, 0, 4) else {
        return (0, 0, 0, 0);
    };
    let Ok(reply) = cookie.reply() else {
        return (0, 0, 0, 0);
    };
    let Some(mut vals) = reply.value32() else {
        return (0, 0, 0, 0);
    };
    let l = vals.next().unwrap_or(0) as i32;
    let r = vals.next().unwrap_or(0) as i32;
    let t = vals.next().unwrap_or(0) as i32;
    let b = vals.next().unwrap_or(0) as i32;
    (l, r, t, b)
}

/// Walk `query_tree` up to find the top-level WM frame window whose direct parent is `root`.
fn find_reparented_frame<C: Connection>(conn: &C, win: Window, root: Window) -> Option<Window> {
    let mut cur = win;
    for _ in 0..8 {
        let tree = conn.query_tree(cur).ok()?.reply().ok()?;
        if tree.parent == root {
            return if cur == win { None } else { Some(cur) };
        }
        if tree.parent == 0 || tree.parent == cur {
            return None;
        }
        cur = tree.parent;
    }
    None
}

/// Query exact outer frame `(outer_x, outer_y)` and client `(width, height)` in physical pixels.
///
/// Uses `translate_coordinates(win, root, 0, 0)`, `get_geometry(win)`, and `_NET_FRAME_EXTENTS`
/// (falling back to the reparented WM frame parent's root position if extents are unset, and
/// `(0, 0, 0, 0)` on unframed Xvfb displays) so WM titlebar height never drifts across restores.
pub fn query_outer_geometry<C: Connection>(
    conn: &C,
    root: Window,
    win: Window,
) -> Option<(i32, i32, u32, u32)> {
    let geom = conn.get_geometry(win).ok()?.reply().ok()?;
    let w = u32::from(geom.width);
    let h = u32::from(geom.height);
    if w == 0 || h == 0 {
        return None;
    }
    let tr = conn.translate_coordinates(win, root, 0, 0).ok()?.reply().ok()?;
    let root_x = i32::from(tr.dst_x);
    let root_y = i32::from(tr.dst_y);

    let (fl, fr, ft, fb) = read_frame_extents(conn, win);
    let (outer_x, outer_y) = if fl != 0 || fr != 0 || ft != 0 || fb != 0 {
        (root_x - fl, root_y - ft)
    } else if let Some(frame_win) = find_reparented_frame(conn, win, root) {
        if let Ok(Ok(fg)) = conn.get_geometry(frame_win).map(|c| c.reply()) {
            (i32::from(fg.x), i32::from(fg.y))
        } else {
            (root_x, root_y)
        }
    } else {
        (root_x, root_y)
    };

    Some((outer_x, outer_y, w, h))
}

/// Check whether `_NET_WM_STATE` currently marks `win` as maximized (horizontally and vertically).
pub fn is_maximized<C: Connection>(conn: &C, win: Window) -> bool {
    let (Some(state_atom), Some(max_h), Some(max_v)) = (
        intern_atom(conn, b"_NET_WM_STATE"),
        intern_atom(conn, b"_NET_WM_STATE_MAXIMIZED_HORZ"),
        intern_atom(conn, b"_NET_WM_STATE_MAXIMIZED_VERT"),
    ) else {
        return false;
    };
    let Ok(Ok(rep)) = conn
        .get_property(false, win, state_atom, AtomEnum::ATOM, 0, 32)
        .map(|c| c.reply())
    else {
        return false;
    };
    let Some(vals) = rep.value32() else {
        return false;
    };
    let mut h = false;
    let mut v = false;
    for a in vals {
        if a == max_h {
            h = true;
        } else if a == max_v {
            v = true;
        }
    }
    h && v
}

/// Default WM frame margin reserved when clamping a framed top-level window's initial client
/// dimensions to `_NET_WORKAREA` so the titlebar and window borders never push bottom action
/// buttons under the taskbar on `1366x768 @ 100%` or `1920x1080 @ 150%` viewports.
pub const WM_FRAME_MARGIN_W: i32 = 16;
pub const WM_FRAME_MARGIN_H: i32 = 36;

/// Pure workarea clamping helper (unit-testable without an X server).
pub fn clamp_rect_to_workarea(
    wa: Rect,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    min_w: u32,
    min_h: u32,
) -> (i32, i32, u32, u32) {
    let min_w = min_w.max(1);
    let min_h = min_h.max(1);
    let wa_w = (wa.width.max(1)) as u32;
    let wa_h = (wa.height.max(1)) as u32;
    let eff_min_w = min_w.min(wa_w);
    let eff_min_h = min_h.min(wa_h);
    let cw = w.clamp(eff_min_w, wa_w);
    let ch = h.clamp(eff_min_h, wa_h);
    let max_x = wa.x + (wa.width - cw as i32).max(0);
    let max_y = wa.y + (wa.height - ch as i32).max(0);
    let cx = x.clamp(wa.x, max_x);
    let cy = y.clamp(wa.y, max_y);
    (cx, cy, cw, ch)
}

/// Pure workarea clamping helper for framed top-level client windows: reserves
/// `(WM_FRAME_MARGIN_W, WM_FRAME_MARGIN_H)` (`16px` horizontal borders, `36px` titlebar + bottom
/// border) so initial windows never overflow `_NET_WORKAREA` once reparented by the WM.
pub fn clamp_client_rect_to_workarea(
    wa: Rect,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    min_w: u32,
    min_h: u32,
) -> (i32, i32, u32, u32) {
    let margin_w = if wa.width > WM_FRAME_MARGIN_W + 64 {
        WM_FRAME_MARGIN_W
    } else {
        0
    };
    let margin_h = if wa.height > WM_FRAME_MARGIN_H + 64 {
        WM_FRAME_MARGIN_H
    } else {
        0
    };
    let avail = Rect {
        x: wa.x,
        y: wa.y,
        width: (wa.width - margin_w).max(1),
        height: (wa.height - margin_h).max(1),
    };
    clamp_rect_to_workarea(avail, x, y, w, h, min_w, min_h)
}

/// Clamp `(x, y, w, h)` to the screen's `_NET_WORKAREA` (respecting `min_w`, `min_h`).
#[allow(clippy::too_many_arguments)]
pub fn clamp_to_workarea<C: Connection>(
    conn: &C,
    screen_num: usize,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    min_w: u32,
    min_h: u32,
) -> (i32, i32, u32, u32) {
    let screen = &conn.setup().roots[screen_num];
    let fallback = Rect {
        x: 0,
        y: 0,
        width: i32::from(screen.width_in_pixels),
        height: i32::from(screen.height_in_pixels),
    };
    let wa = x11::workarea(conn, screen.root, fallback);
    clamp_rect_to_workarea(wa, x, y, w, h, min_w, min_h)
}

/// Clamp a framed top-level client window `(x, y, w, h)` to `_NET_WORKAREA` minus WM frame
/// margins (`16px` width, `36px` height) so titlebars and bottom buttons never clip off-screen
/// or hide under the taskbar on `1366x768 @ 100%` or `1920x1080 @ 150%`.
#[allow(clippy::too_many_arguments)]
pub fn clamp_client_to_workarea<C: Connection>(
    conn: &C,
    screen_num: usize,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    min_w: u32,
    min_h: u32,
) -> (i32, i32, u32, u32) {
    let screen = &conn.setup().roots[screen_num];
    let fallback = Rect {
        x: 0,
        y: 0,
        width: i32::from(screen.width_in_pixels),
        height: i32::from(screen.height_in_pixels),
    };
    let wa = x11::workarea(conn, screen.root, fallback);
    clamp_client_rect_to_workarea(wa, x, y, w, h, min_w, min_h)
}

/// Build the 18-u32 ICCCM `WM_NORMAL_HINTS` payload (`USPosition | PPosition | USSize | PSize |
/// PMinSize | PWinGravity(NorthWest)` + optional `PMaxSize`).
pub fn build_normal_hints(
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    min_w: u32,
    min_h: u32,
    max_size: Option<(u32, u32)>,
) -> [u32; 18] {
    let mut flags = US_POSITION | P_POSITION | US_SIZE | P_SIZE | P_MIN_SIZE | P_WIN_GRAVITY;
    let (max_w, max_h) = if let Some((mw, mh)) = max_size {
        flags |= P_MAX_SIZE;
        (mw.max(1), mh.max(1))
    } else {
        (0, 0)
    };
    let mut hints = [0u32; 18];
    hints[0] = flags;
    hints[1] = x as u32;
    hints[2] = y as u32;
    hints[3] = w.max(1);
    hints[4] = h.max(1);
    hints[5] = min_w.max(1);
    hints[6] = min_h.max(1);
    hints[7] = max_w;
    hints[8] = max_h;
    hints[17] = u32::from(Gravity::NORTH_WEST);
    hints
}

/// Set full 18-u32 ICCCM `WM_NORMAL_HINTS` (`NorthWestGravity`) on `win` before `map_window`.
#[allow(clippy::too_many_arguments)]
pub fn apply_normal_hints<C: Connection>(
    conn: &C,
    win: Window,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    min_w: u32,
    min_h: u32,
    max_size: Option<(u32, u32)>,
) {
    let hints = build_normal_hints(x, y, w, h, min_w, min_h, max_size);
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    );
}

/// Toggle `_NET_WM_STATE_ABOVE` (always-on-top) both via `_NET_WM_STATE` property (pre-map)
/// and via EWMH `ClientMessage` to `root` (post-map).
pub fn set_always_on_top<C: Connection>(conn: &C, root: Window, win: Window, on: bool) {
    let (Some(state_atom), Some(above_atom)) = (
        intern_atom(conn, b"_NET_WM_STATE"),
        intern_atom(conn, b"_NET_WM_STATE_ABOVE"),
    ) else {
        return;
    };

    // Update property directly (works before map_window and on un-WM'd Xvfb displays).
    let mut atoms: Vec<u32> = conn
        .get_property(false, win, state_atom, AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default();
    if on {
        if !atoms.contains(&above_atom) {
            atoms.push(above_atom);
        }
    } else {
        atoms.retain(|&a| a != above_atom);
    }
    if atoms.is_empty() {
        let _ = conn.delete_property(win, state_atom);
    } else {
        let _ = conn.change_property32(PropMode::REPLACE, win, state_atom, AtomEnum::ATOM, &atoms);
    }

    // Send EWMH ClientMessage for live mapped windows managed by a WM.
    let action: u32 = if on { 1 } else { 0 };
    let ev = ClientMessageEvent::new(32, win, state_atom, [action, above_atom, 0, 1, 0]);
    let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    let _ = conn.send_event(false, root, mask, ev);
    let _ = conn.flush();
}

/// Raise `win` to the top of the stack and request WM activation (`_NET_ACTIVE_WINDOW`).
pub fn raise_and_activate<C: Connection>(conn: &C, root: Window, win: Window) {
    let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
    if let Some(active_atom) = intern_atom(conn, b"_NET_ACTIVE_WINDOW") {
        let ev = ClientMessageEvent::new(32, win, active_atom, [1, 0, 0, 0, 0]);
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = conn.send_event(false, root, mask, ev);
    }
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();
}

/// Set both `WM_NAME` and UTF-8 `_NET_WM_NAME` on `win`.
pub fn set_window_title<C: Connection>(conn: &C, win: Window, title: &str) {
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    );
    if let (Some(net_wm_name), Some(utf8_string)) = (
        intern_atom(conn, b"_NET_WM_NAME"),
        intern_atom(conn, b"UTF8_STRING"),
    ) {
        let _ = conn.change_property8(
            PropMode::REPLACE,
            win,
            net_wm_name,
            utf8_string,
            title.as_bytes(),
        );
    }
}

/// Set `_NET_WM_PID` (`AtomEnum::CARDINAL`, 32-bit) on `win` to `std::process::id()`.
pub fn set_wm_pid<C: Connection>(conn: &C, win: Window) {
    if let Some(atom) = intern_atom(conn, b"_NET_WM_PID") {
        let pid = std::process::id();
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atom,
            AtomEnum::CARDINAL,
            &[pid],
        );
    }
}

/// Set `WM_CLASS` (`instance\0class_name\0`) and `_NET_WM_PID` on `win`.
pub fn set_wm_class<C: Connection>(conn: &C, win: Window, instance: &str, class_name: &str) {
    let mut val = Vec::with_capacity(instance.len() + class_name.len() + 2);
    val.extend_from_slice(instance.as_bytes());
    val.push(0);
    val.extend_from_slice(class_name.as_bytes());
    val.push(0);
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        &val,
    );
    set_wm_pid(conn, win);
}

/// Handle returned by [`create_zero_flicker_window`].
#[derive(Debug, Clone, Copy)]
pub struct ZeroFlickerWindow {
    pub window: Window,
    pub gc: u32,
    pub depth: u8,
    pub root: Window,
    pub wm_protocols: Atom,
    pub wm_delete_window: Atom,
}

/// Create a top-level X11 window configured for zero-flicker uncomposited presentation:
/// `BackPixmap::NONE`, `Gravity::NORTH_WEST`, `graphics_exposures(0)`, `WM_DELETE_WINDOW`,
/// and `WM_NORMAL_HINTS`.
///
/// The window is returned **unmapped** so the caller can render its initial frame into a
/// [`crate::shm_surface::ShmSurface`] before calling `map_window` + `present`.
#[allow(clippy::too_many_arguments)]
pub fn create_zero_flicker_window<C: Connection>(
    conn: &C,
    screen_num: usize,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    min_w: u32,
    min_h: u32,
    max_size: Option<(u32, u32)>,
    event_mask: EventMask,
) -> Result<ZeroFlickerWindow, String> {
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let cw = w.max(1);
    let ch = h.max(1);

    let win = conn.generate_id().map_err(|e| format!("generate_id: {e}"))?;
    let gc = conn.generate_id().map_err(|e| format!("generate_id gc: {e}"))?;

    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .event_mask(event_mask);

    conn.create_window(
        depth,
        win,
        root,
        x.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        y.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        cw.min(u16::MAX as u32) as u16,
        ch.min(u16::MAX as u32) as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &aux,
    )
    .map_err(|e| format!("create_window: {e}"))?;

    conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0))
        .map_err(|e| format!("create_gc: {e}"))?;

    let wm_protocols = intern_atom(conn, b"WM_PROTOCOLS")
        .ok_or_else(|| "intern WM_PROTOCOLS failed".to_string())?;
    let wm_delete_window = intern_atom(conn, b"WM_DELETE_WINDOW")
        .ok_or_else(|| "intern WM_DELETE_WINDOW failed".to_string())?;

    conn.change_property32(
        PropMode::REPLACE,
        win,
        wm_protocols,
        AtomEnum::ATOM,
        &[wm_delete_window],
    )
    .map_err(|e| format!("set WM_PROTOCOLS: {e}"))?;

    let eff_min_w = min_w.min(cw);
    let eff_min_h = min_h.min(ch);
    apply_normal_hints(conn, win, x, y, cw, ch, eff_min_w, eff_min_h, max_size);
    // Explicitly declare ICCCM WM_HINTS InputHint=True so X11 WMs (e.g. xfwm4) always grant
    // keyboard focus reliably to frameless windows.
    let wm_hints: [u32; 9] = [1, 1, 0, 0, 0, 0, 0, 0, 0];
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_HINTS,
        AtomEnum::WM_HINTS,
        &wm_hints,
    );
    let default_cls = paths::self_applet_name().unwrap_or_else(|| "nfua-dialog".to_string());
    set_wm_class(conn, win, &default_cls, &default_cls);

    Ok(ZeroFlickerWindow {
        window: win,
        gc,
        depth,
        root,
        wm_protocols,
        wm_delete_window,
    })
}

/// Build the exact scanline X11 `Rectangle` list matching `modern_ui::fill_rounded_rect`
/// for a `(w × h)` window with corner radius `radius`.
pub fn rounded_shape_rects(w: u32, h: u32, radius: i32) -> Vec<Rectangle> {
    let wi = w as i32;
    let hi = h as i32;
    if wi <= 0 || hi <= 0 {
        return Vec::new();
    }
    let r = radius.clamp(0, (wi.min(hi) / 2).max(0));
    if r <= 0 {
        return vec![Rectangle {
            x: 0,
            y: 0,
            width: w.min(u16::MAX as u32) as u16,
            height: h.min(u16::MAX as u32) as u16,
        }];
    }
    let rf = r as f32;
    let mut rects = Vec::with_capacity((r as usize) * 2 + 1);
    for row in 0..r {
        let dy = rf - (row as f32 + 0.5);
        let dx = (rf * rf - dy * dy).max(0.0).sqrt();
        let inset = (rf - dx - 0.5).ceil().max(0.0) as i32;
        let rw = (wi - inset * 2).max(1);
        rects.push(Rectangle {
            x: inset as i16,
            y: row as i16,
            width: rw as u16,
            height: 1,
        });
    }
    let mid_h = hi - r * 2;
    if mid_h > 0 {
        rects.push(Rectangle {
            x: 0,
            y: r as i16,
            width: wi as u16,
            height: mid_h as u16,
        });
    }
    for row in 0..r {
        let py = hi - r + row;
        let dy = row as f32 + 0.5;
        let dx = (rf * rf - dy * dy).max(0.0).sqrt();
        let inset = (rf - dx - 0.5).ceil().max(0.0) as i32;
        let rw = (wi - inset * 2).max(1);
        rects.push(Rectangle {
            x: inset as i16,
            y: py as i16,
            width: rw as u16,
            height: 1,
        });
    }
    rects
}

/// Apply an X11 `SHAPE` rounded-rectangle bounding mask to `win` so uncomposited X11
/// popups and flyouts never show dark square corner artifacts outside rounded borders.
/// Pass `radius <= 0` to restore a crisp rectangular window shape (e.g. Classic mode).
pub fn apply_rounded_window_shape<C: Connection>(
    conn: &C,
    win: Window,
    w: u32,
    h: u32,
    radius: i32,
) {
    let rects = rounded_shape_rects(w, h, radius);
    if rects.is_empty() {
        return;
    }
    let _ = shape::rectangles(
        conn,
        ShapeOp::SET,
        ShapeKind::BOUNDING,
        ClipOrdering::YX_BANDED,
        win,
        0,
        0,
        &rects,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_store(name: &str) -> (PathBuf, WindowGeomStore) {
        let dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-wgeom-{}-{}-{}",
            name,
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("windows.json");
        (dir, WindowGeomStore::from_path(path))
    }

    #[test]
    fn test_window_geom_store_hidpi_zero_drift_and_siblings() {
        let (dir, store) = temp_store("hidpi");

        // Odd physical pixels at 200% scale: logical rounds to 121/91/551/351,
        // but physical `px` block must round-trip with ZERO drift!
        let main = SavedGeom::new(241, 181, 1101, 701, false, 2.0);
        let props = SavedGeom::new(600, 320, 480, 540, true, 2.0);
        store.save("main", main).unwrap();
        store.save("properties", props).unwrap();

        let loaded_main = store.load("main", 2.0).unwrap();
        assert_eq!(loaded_main, main);
        let loaded_props = store.load("properties", 2.0).unwrap();
        assert_eq!(loaded_props, props);

        // When desktop scale changes to 1.0, falls back cleanly to logical coords.
        let scaled_down = store.load("main", 1.0).unwrap();
        assert_eq!(scaled_down.x, 121);
        assert_eq!(scaled_down.y, 91);
        assert_eq!(scaled_down.w, 551);
        assert_eq!(scaled_down.h, 351);
        assert!(!scaled_down.maximized);

        store.remove("properties").unwrap();
        assert!(store.load("properties", 2.0).is_none());
        assert_eq!(store.load("main", 2.0), Some(main));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_window_geom_store_legacy_array_format() {
        let (dir, store) = temp_store("legacy");
        fs::write(store.path(), r#"{"main": [100, 80, 640, 480, true]}"#).unwrap();
        let g = store.load("main", 2.0).unwrap();
        assert_eq!(g.x, 200);
        assert_eq!(g.y, 160);
        assert_eq!(g.w, 1280);
        assert_eq!(g.h, 960);
        assert!(g.maximized);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_clamp_rect_to_workarea() {
        let wa = Rect {
            x: 0,
            y: 40,
            width: 3840,
            height: 2040,
        };
        assert_eq!(
            clamp_rect_to_workarea(wa, 240, 180, 1100, 700, 320, 240),
            (240, 180, 1100, 700)
        );
        // Oversized & out-of-bounds clamped cleanly
        assert_eq!(
            clamp_rect_to_workarea(wa, 5000, -100, 4500, 100, 320, 240),
            (0, 40, 3840, 240)
        );
    }

    #[test]
    fn test_clamp_client_rect_to_workarea_laptop_and_fractional() {
        // 1366x768 @ 100% with 40px taskbar -> workarea 1366x728 -> client <= 1350x692
        let wa_laptop = Rect {
            x: 0,
            y: 0,
            width: 1366,
            height: 728,
        };
        assert_eq!(
            clamp_client_rect_to_workarea(wa_laptop, 80, 60, 1480, 920, 900, 560),
            (0, 0, 1350, 692)
        );
        // Window taller than (728 - 36) = 692 gets clamped cleanly
        assert_eq!(
            clamp_client_rect_to_workarea(wa_laptop, 80, 60, 1130, 800, 500, 400),
            (80, 0, 1130, 692)
        );

        // 1920x1080 @ 150% with 60px taskbar -> workarea 1920x1020 -> client <= 1904x984
        let wa_1080_150 = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1020,
        };
        assert_eq!(
            clamp_client_rect_to_workarea(wa_1080_150, 80, 60, 2220, 1380, 1350, 840),
            (0, 0, 1904, 984)
        );
        // 4K @ 200% with 80px taskbar -> workarea 3840x2080 -> normal defaults untouched
        let wa_4k = Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2080,
        };
        assert_eq!(
            clamp_client_rect_to_workarea(wa_4k, 160, 120, 2260, 1600, 1000, 800),
            (160, 120, 2260, 1600)
        );
    }

    #[test]
    fn test_build_normal_hints_flags_and_gravity() {
        let h = build_normal_hints(120, 80, 900, 600, 320, 240, Some((1600, 1000)));
        let expected_flags =
            US_POSITION | P_POSITION | US_SIZE | P_SIZE | P_MIN_SIZE | P_MAX_SIZE | P_WIN_GRAVITY;
        assert_eq!(h[0], expected_flags);
        assert_eq!(h[1], 120);
        assert_eq!(h[2], 80);
        assert_eq!(h[3], 900);
        assert_eq!(h[4], 600);
        assert_eq!(h[5], 320);
        assert_eq!(h[6], 240);
        assert_eq!(h[7], 1600);
        assert_eq!(h[8], 1000);
        assert_eq!(h[17], u32::from(Gravity::NORTH_WEST));

        let h_nomax = build_normal_hints(10, 20, 400, 300, 200, 150, None);
        assert_eq!(h_nomax[0] & P_MAX_SIZE, 0);
        assert_eq!(h_nomax[7], 0);
        assert_eq!(h_nomax[8], 0);
    }
}
