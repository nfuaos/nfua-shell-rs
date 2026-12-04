//! X11 window geometry persistence & XFWM4-safe zero-drift restore for `nfua-terminal-rs`.
//!
//! Stores window position/size in `~/.config/nfua/terminal/windows.json` (or beside
//! `$NFUA_TERMINAL_CONFIG` as `<stem>.windows.json`, matching the reference layout).
//!
//! Zero-drift X11/XFWM4 contract:
//! - Tracks outer frame `(outer_x, outer_y) = (root_x - left, root_y - top)` using
//!   `translate_coordinates(win, root, 0, 0)` and `_NET_FRAME_EXTENTS` (with WM frame
//!   parent fallback when reparented, and `(0, 0)` fallback when unframed).
//! - Restores with `WM_NORMAL_HINTS` (`USPosition | PPosition | USSize | PSize |
//!   PMinSize | PWinGravity(NorthWest)`) + `configure_window` before `map_window`, plus
//!   a bounded one-shot post-map check so WMs honor exact coordinates with zero vertical
//!   titlebar drift across repeated open/close cycles.

use std::env;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::x11::Rect;
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, Gravity, PropMode, Window,
};
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub const MIN_WIN_W: i32 = 280;
pub const MIN_WIN_H: i32 = 180;

const US_POSITION: u32 = 1 << 0;
const US_SIZE: u32 = 1 << 1;
const P_POSITION: u32 = 1 << 2;
const P_SIZE: u32 = 1 << 3;
const P_MIN_SIZE: u32 = 1 << 4;
const P_WIN_GRAVITY: u32 = 1 << 9;

const DEBOUNCE_MS: u64 = 400;
const RESTORE_VERIFY_WINDOW_MS: u64 = 600;

/// Stored/restored window geometry in physical X11 device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowGeom {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub maximized: bool,
}

/// Parsed CLI `--geometry` specification (`[WxH][{+-}X{+-}Y]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CliGeometry {
    pub w: Option<i32>,
    pub h: Option<i32>,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub x_from_right: bool,
    pub y_from_bottom: bool,
}

/// Live queried X11 geometry snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueriedGeom {
    pub outer_x: i32,
    pub outer_y: i32,
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
    /// True when fullscreen, hidden/minimized, or maximized (do not overwrite normal spot).
    pub skip_normal: bool,
}

/// Interned EWMH atoms used for geometry queries and maximized state.
#[derive(Debug, Clone, Copy)]
pub struct GeomAtoms {
    pub net_frame_extents: u32,
    pub net_wm_state: u32,
    pub net_wm_state_max_h: u32,
    pub net_wm_state_max_v: u32,
    pub net_wm_state_fullscreen: u32,
    pub net_wm_state_hidden: u32,
}

impl GeomAtoms {
    pub fn intern<C: Connection>(conn: &C) -> Self {
        let atom = |name: &[u8]| {
            conn.intern_atom(false, name)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.atom)
                .unwrap_or(0)
        };
        Self {
            net_frame_extents: atom(b"_NET_FRAME_EXTENTS"),
            net_wm_state: atom(b"_NET_WM_STATE"),
            net_wm_state_max_h: atom(b"_NET_WM_STATE_MAXIMIZED_HORZ"),
            net_wm_state_max_v: atom(b"_NET_WM_STATE_MAXIMIZED_VERT"),
            net_wm_state_fullscreen: atom(b"_NET_WM_STATE_FULLSCREEN"),
            net_wm_state_hidden: atom(b"_NET_WM_STATE_HIDDEN"),
        }
    }
}

/// Path to `windows.json` (`~/.config/nfua/terminal/windows.json` or beside `$NFUA_TERMINAL_CONFIG`).
pub fn windows_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_TERMINAL_CONFIG") {
        if !p.is_empty() {
            let pb = PathBuf::from(&p);
            let stem = pb
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("settings");
            let stem = stem.strip_suffix(".json").unwrap_or(stem);
            let stem = if stem.is_empty() { "settings" } else { stem };
            let dir = pb.parent().unwrap_or_else(|| Path::new("."));
            return dir.join(format!("{stem}.windows.json"));
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("terminal")
        .join("windows.json")
}

/// Parse an X11 `--geometry` string (`WxH`, `WxH+X+Y`, `WxH-X-Y`, `+X+Y`, etc.).
pub fn parse_cli_geometry(spec: &str) -> Result<CliGeometry, String> {
    let s = spec.trim();
    if s.is_empty() {
        return Err("--geometry requires a non-empty value (e.g. 1100x700+240+180)".into());
    }
    let pos_idx = s.find(['+', '-']);
    let (size_part, pos_part) = match pos_idx {
        Some(idx) => (&s[..idx], &s[idx..]),
        None => (s, ""),
    };

    let (w, h) = if size_part.is_empty() {
        (None, None)
    } else {
        let Some((ws, hs)) = size_part.split_once(['x', 'X']) else {
            return Err(format!("invalid --geometry size {spec:?}"));
        };
        let wv: i32 = ws
            .parse()
            .map_err(|_| format!("invalid --geometry width in {spec:?}"))?;
        let hv: i32 = hs
            .parse()
            .map_err(|_| format!("invalid --geometry height in {spec:?}"))?;
        if wv <= 0 || hv <= 0 {
            return Err(format!("--geometry width and height must be positive: {spec:?}"));
        }
        (Some(wv), Some(hv))
    };

    let (x, y, x_from_right, y_from_bottom) = if pos_part.is_empty() {
        (None, None, false, false)
    } else {
        let (xv, xr, rest) = parse_signed_offset(pos_part, spec)?;
        if rest.is_empty() {
            return Err(format!("invalid --geometry position (missing Y) in {spec:?}"));
        }
        let (yv, yb, tail) = parse_signed_offset(rest, spec)?;
        if !tail.is_empty() {
            return Err(format!("invalid trailing characters in --geometry {spec:?}"));
        }
        (Some(xv), Some(yv), xr, yb)
    };

    if w.is_none() && x.is_none() {
        return Err(format!("invalid --geometry {spec:?}"));
    }

    Ok(CliGeometry {
        w,
        h,
        x,
        y,
        x_from_right,
        y_from_bottom,
    })
}

fn parse_signed_offset<'a>(s: &'a str, full: &str) -> Result<(i32, bool, &'a str), String> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return Err(format!("invalid --geometry position in {full:?}"));
    }
    let from_end = match bytes[0] {
        b'+' => false,
        b'-' => true,
        _ => return Err(format!("invalid --geometry position in {full:?}")),
    };
    let rest = &s[1..];
    // Allow explicit negative coordinate after sign, e.g. `+-10`
    let num_start = if rest.starts_with('-') { 1 } else { 0 };
    let mut end = num_start;
    for (idx, ch) in rest[num_start..].char_indices() {
        if ch.is_ascii_digit() {
            end = num_start + idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == num_start {
        return Err(format!("invalid --geometry offset in {full:?}"));
    }
    let val: i32 = rest[..end]
        .parse()
        .map_err(|_| format!("invalid --geometry offset in {full:?}"))?;
    Ok((val, from_end, &rest[end..]))
}

/// Resolve a CLI `--geometry` against `workarea` and default physical size.
pub fn resolve_cli_geometry(
    cli: CliGeometry,
    workarea: Rect,
    default_w: i32,
    default_h: i32,
) -> (WindowGeom, bool) {
    let w = cli.w.unwrap_or(default_w);
    let h = cli.h.unwrap_or(default_h);
    let has_pos = cli.x.is_some() || cli.y.is_some();
    let raw_x = match cli.x {
        Some(xv) if cli.x_from_right => workarea.x + workarea.width - w - xv,
        Some(xv) => xv,
        None => workarea.x + (workarea.width - w) / 2,
    };
    let raw_y = match cli.y {
        Some(yv) if cli.y_from_bottom => workarea.y + workarea.height - h - yv,
        Some(yv) => yv,
        None => workarea.y + (workarea.height - h) / 2,
    };
    let clamped = clamp_to_workarea(
        WindowGeom {
            x: raw_x,
            y: raw_y,
            w,
            h,
            maximized: false,
        },
        workarea,
    );
    (clamped, has_pos)
}

/// Clamp `geom` so the window is always at least `MIN_WIN_W x MIN_WIN_H` and fits inside `wa`.
pub fn clamp_to_workarea(geom: WindowGeom, wa: Rect) -> WindowGeom {
    let max_w = wa.width.max(MIN_WIN_W);
    let max_h = wa.height.max(MIN_WIN_H);
    let w = geom.w.clamp(MIN_WIN_W, max_w);
    let h = geom.h.clamp(MIN_WIN_H, max_h);
    let max_x = (wa.x + wa.width - w).max(wa.x);
    let max_y = (wa.y + wa.height - h).max(wa.y);
    let x = geom.x.clamp(wa.x, max_x);
    let y = geom.y.clamp(wa.y, max_y);
    WindowGeom {
        x,
        y,
        w,
        h,
        maximized: geom.maximized,
    }
}

fn json_i32_strict(v: Option<&Value>) -> Option<i32> {
    match v? {
        Value::Number(n) => n.as_i64().and_then(|i| i32::try_from(i).ok()),
        _ => None,
    }
}

/// Load saved window geometry from `windows.json`, returning physical device pixels.
///
/// Supports both:
/// - Exact physical pixel block (`main.px` written by `nfua-terminal-rs` when scale matches)
/// - Reference logical pixel object (`main.{x,y,w,h,max}`) or 4-element list (`[x,y,w,h]`),
///   scaled by `scale` for seamless drop-in compatibility.
pub fn load_saved_geometry(path: &Path, scale: f32) -> Option<WindowGeom> {
    let root = config::read(path);
    let main = root.get("main")?;
    let eff_scale = scale.max(0.5);

    if let Some(obj) = main.as_object() {
        let maximized = obj.get("max").and_then(Value::as_bool).unwrap_or(false);

        // Prefer exact physical coordinates when saved at the same scale factor.
        if let Some(px) = obj.get("px").and_then(Value::as_object) {
            let scale_matches = px
                .get("scale")
                .and_then(Value::as_f64)
                .map(|s| (s - f64::from(eff_scale)).abs() < 0.05)
                .unwrap_or(true);
            if scale_matches {
                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    json_i32_strict(px.get("x")),
                    json_i32_strict(px.get("y")),
                    json_i32_strict(px.get("w")),
                    json_i32_strict(px.get("h")),
                ) {
                    if w > 0 && h > 0 {
                        return Some(WindowGeom {
                            x,
                            y,
                            w,
                            h,
                            maximized,
                        });
                    }
                }
            }
        }

        // Logical pixel object (reference GTK3 format, or scale-changed fallback).
        let x = json_i32_strict(obj.get("x"))?;
        let y = json_i32_strict(obj.get("y"))?;
        let w = json_i32_strict(obj.get("w"))?;
        let h = json_i32_strict(obj.get("h"))?;
        if w <= 0 || h <= 0 {
            return None;
        }
        return Some(WindowGeom {
            x: ((x as f32) * eff_scale).round() as i32,
            y: ((y as f32) * eff_scale).round() as i32,
            w: ((w as f32) * eff_scale).round() as i32,
            h: ((h as f32) * eff_scale).round() as i32,
            maximized,
        });
    }

    if let Some(arr) = main.as_array() {
        if arr.len() >= 4 {
            let x = json_i32_strict(arr.first())?;
            let y = json_i32_strict(arr.get(1))?;
            let w = json_i32_strict(arr.get(2))?;
            let h = json_i32_strict(arr.get(3))?;
            if w <= 0 || h <= 0 {
                return None;
            }
            let maximized = arr.get(4).and_then(Value::as_bool).unwrap_or(false);
            return Some(WindowGeom {
                x: ((x as f32) * eff_scale).round() as i32,
                y: ((y as f32) * eff_scale).round() as i32,
                w: ((w as f32) * eff_scale).round() as i32,
                h: ((h as f32) * eff_scale).round() as i32,
                maximized,
            });
        }
    }

    None
}

/// Atomically persist `geom` to `windows.json` (preserving sibling keys via `config::merge_write`).
pub fn save_window_geometry(path: &Path, geom: WindowGeom, scale: f32) {
    if geom.w <= 0 || geom.h <= 0 {
        return;
    }
    let eff_scale = scale.max(0.5);
    let lx = ((geom.x as f32) / eff_scale).round() as i32;
    let ly = ((geom.y as f32) / eff_scale).round() as i32;
    let lw = (((geom.w as f32) / eff_scale).round() as i32).max(1);
    let lh = (((geom.h as f32) / eff_scale).round() as i32).max(1);
    let scale_rounded = ((f64::from(eff_scale)) * 100.0).round() / 100.0;

    let mut changes = Map::new();
    changes.insert(
        "main".into(),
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
    let _ = config::merge_write(path, &changes, &[], true);
}

/// Build the ICCCM 18-word `WM_NORMAL_HINTS` property payload (`NorthWestGravity`).
pub fn build_wm_normal_hints(x: i32, y: i32, w: u32, h: u32, has_pos: bool) -> [u32; 18] {
    let mut flags = P_SIZE | P_MIN_SIZE | P_WIN_GRAVITY;
    if has_pos {
        flags |= US_POSITION | P_POSITION | US_SIZE;
    }
    let mut hints = [0u32; 18];
    hints[0] = flags;
    hints[1] = x as u32;
    hints[2] = y as u32;
    hints[3] = w;
    hints[4] = h;
    hints[5] = MIN_WIN_W as u32;
    hints[6] = MIN_WIN_H as u32;
    hints[17] = u32::from(Gravity::NORTH_WEST);
    hints
}

/// Set `WM_NORMAL_HINTS` (`NorthWestGravity` + `USPosition | PPosition | USSize | PSize`) on `win`.
pub fn set_wm_normal_hints<C: Connection>(
    conn: &C,
    win: Window,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    has_pos: bool,
) {
    let hints = build_wm_normal_hints(x, y, w, h, has_pos);
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    );
}

/// Set initial `_NET_WM_STATE` maximized flags before mapping the window.
pub fn set_initial_maximized<C: Connection>(conn: &C, win: Window, atoms: &GeomAtoms) {
    if atoms.net_wm_state != 0
        && atoms.net_wm_state_max_h != 0
        && atoms.net_wm_state_max_v != 0
    {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.net_wm_state,
            AtomEnum::ATOM,
            &[atoms.net_wm_state_max_h, atoms.net_wm_state_max_v],
        );
    }
}

/// Read `_NET_FRAME_EXTENTS` (`[left, right, top, bottom]`) on `win`.
pub fn read_frame_extents<C: Connection>(
    conn: &C,
    win: Window,
    atoms: &GeomAtoms,
) -> Option<(i32, i32, i32, i32)> {
    if atoms.net_frame_extents == 0 {
        return None;
    }
    let reply = conn
        .get_property(
            false,
            win,
            atoms.net_frame_extents,
            AtomEnum::CARDINAL,
            0,
            4,
        )
        .ok()?
        .reply()
        .ok()?;
    let mut vals = reply.value32()?;
    let (Some(l), Some(r), Some(t), Some(b)) =
        (vals.next(), vals.next(), vals.next(), vals.next())
    else {
        return None;
    };
    Some((l as i32, r as i32, t as i32, b as i32))
}

fn read_wm_state<C: Connection>(conn: &C, win: Window, atoms: &GeomAtoms) -> Vec<u32> {
    if atoms.net_wm_state == 0 {
        return Vec::new();
    }
    conn.get_property(false, win, atoms.net_wm_state, AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default()
}

/// Walk `query_tree` up to find the top-level WM frame window whose parent is `root`.
fn find_toplevel_frame<C: Connection>(conn: &C, win: Window, root: Window) -> Option<Window> {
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

/// Query true outer frame `(outer_x, outer_y)` and client `(width, height)` on X11.
pub fn query_window_geometry<C: Connection>(
    conn: &C,
    win: Window,
    root: Window,
    atoms: &GeomAtoms,
) -> Option<QueriedGeom> {
    let states = read_wm_state(conn, win, atoms);
    let is_fullscreen = atoms.net_wm_state_fullscreen != 0
        && states.contains(&atoms.net_wm_state_fullscreen);
    let is_hidden =
        atoms.net_wm_state_hidden != 0 && states.contains(&atoms.net_wm_state_hidden);
    let is_max_h =
        atoms.net_wm_state_max_h != 0 && states.contains(&atoms.net_wm_state_max_h);
    let is_max_v =
        atoms.net_wm_state_max_v != 0 && states.contains(&atoms.net_wm_state_max_v);
    let maximized = is_max_h && is_max_v;

    let geom = conn.get_geometry(win).ok()?.reply().ok()?;
    let width = i32::from(geom.width);
    let height = i32::from(geom.height);
    if width <= 0 || height <= 0 {
        return None;
    }

    let trans = conn.translate_coordinates(win, root, 0, 0).ok()?.reply().ok()?;
    let root_x = i32::from(trans.dst_x);
    let root_y = i32::from(trans.dst_y);

    let (outer_x, outer_y) = match read_frame_extents(conn, win, atoms) {
        Some((left, right, top, bottom))
            if left != 0 || right != 0 || top != 0 || bottom != 0 =>
        {
            (root_x - left, root_y - top)
        }
        _ => {
            // If reparented by a WM that hasn't written `_NET_FRAME_EXTENTS` yet,
            // read the outer frame's own root position to avoid titlebar drift.
            if let Some(frame_win) = find_toplevel_frame(conn, win, root) {
                if let Ok(Ok(fg)) = conn.get_geometry(frame_win).map(|c| c.reply()) {
                    (i32::from(fg.x), i32::from(fg.y))
                } else {
                    (root_x, root_y)
                }
            } else {
                (root_x, root_y)
            }
        }
    };

    Some(QueriedGeom {
        outer_x,
        outer_y,
        width,
        height,
        maximized,
        skip_normal: is_fullscreen || is_hidden || maximized,
    })
}

/// Tracks live window geometry, handles bounded post-map WM verify, debounced persistence,
/// and guaranteed atomic save on close.
pub struct GeometryTracker {
    path: PathBuf,
    scale: f32,
    enabled: bool,
    last_normal: Option<WindowGeom>,
    last_saved: Option<WindowGeom>,
    dirty: bool,
    last_change: Instant,
    pending_restore: Option<(i32, i32, u32, u32)>,
    restore_deadline: Instant,
}

impl GeometryTracker {
    pub fn new(
        path: PathBuf,
        scale: f32,
        enabled: bool,
        restored: Option<WindowGeom>,
        restore_target: Option<(i32, i32, u32, u32)>,
    ) -> Self {
        let now = Instant::now();
        Self {
            path,
            scale,
            enabled,
            last_normal: restored,
            last_saved: restored,
            dirty: false,
            last_change: now,
            pending_restore: restore_target,
            restore_deadline: now + Duration::from_millis(RESTORE_VERIFY_WINDOW_MS),
        }
    }

    pub fn last_normal(&self) -> Option<WindowGeom> {
        self.last_normal
    }

    /// Record a freshly queried live X11 geometry snapshot.
    pub fn record_queried(&mut self, q: QueriedGeom) {
        if q.width <= 0 || q.height <= 0 {
            return;
        }
        // While waiting for our one-shot post-map restore verification, do not clobber
        // `last_normal` with an intermediate WM smart-placement position.
        if self.pending_restore.is_some() && Instant::now() <= self.restore_deadline {
            return;
        }
        if q.skip_normal {
            if q.maximized {
                if let Some(mut prev) = self.last_normal {
                    if !prev.maximized {
                        prev.maximized = true;
                        self.last_normal = Some(prev);
                        self.dirty = true;
                        self.last_change = Instant::now();
                    }
                }
            }
            return;
        }
        let g = WindowGeom {
            x: q.outer_x,
            y: q.outer_y,
            w: q.width,
            h: q.height,
            maximized: false,
        };
        if self.last_normal != Some(g) {
            self.last_normal = Some(g);
            self.dirty = true;
            self.last_change = Instant::now();
        }
    }

    /// One-shot post-map verification so WMs that ignore pre-map position still place the
    /// window at the exact restored `(outer_x, outer_y, w, h)` without fighting user drags.
    pub fn maybe_verify_restore<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        root: Window,
        atoms: &GeomAtoms,
    ) {
        let Some((tx, ty, tw, th)) = self.pending_restore else {
            return;
        };
        if Instant::now() > self.restore_deadline {
            self.pending_restore = None;
            return;
        }
        if let Some(q) = query_window_geometry(conn, win, root, atoms) {
            if q.outer_x != tx || q.outer_y != ty || q.width as u32 != tw || q.height as u32 != th {
                let _ = conn.configure_window(
                    win,
                    &ConfigureWindowAux::new()
                        .x(tx)
                        .y(ty)
                        .width(tw)
                        .height(th),
                );
                let _ = conn.flush();
            }
            self.pending_restore = None;
        }
    }

    /// Next instant `tick_debounce` has work to do (debounced save / restore expiry), if any,
    /// so the event loop can sleep until then instead of polling.
    pub fn next_deadline(&self) -> Option<Instant> {
        let save = (self.enabled && self.dirty)
            .then(|| self.last_change + Duration::from_millis(DEBOUNCE_MS));
        let restore = self.pending_restore.map(|_| self.restore_deadline);
        save.into_iter().chain(restore).min()
    }

    /// Expire pending restore verification once startup window elapses, and flush debounced writes.
    pub fn tick_debounce(&mut self) {
        if self.pending_restore.is_some() && Instant::now() > self.restore_deadline {
            self.pending_restore = None;
        }
        if self.enabled
            && self.dirty
            && self.last_change.elapsed() >= Duration::from_millis(DEBOUNCE_MS)
        {
            self.save_now();
        }
    }

    /// Query live window geometry one final time (if still alive) and persist immediately.
    pub fn save_on_exit<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        root: Window,
        atoms: &GeomAtoms,
    ) {
        if !self.enabled {
            return;
        }
        self.pending_restore = None;
        if let Some(q) = query_window_geometry(conn, win, root, atoms) {
            self.record_queried(q);
        }
        self.save_now();
    }

    fn save_now(&mut self) {
        if !self.enabled {
            return;
        }
        if let Some(g) = self.last_normal {
            if self.last_saved != Some(g) || !self.path.exists() {
                save_window_geometry(&self.path, g, self.scale);
                self.last_saved = Some(g);
            }
            self.dirty = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_next_deadline_only_while_work_is_pending() {
        let path = PathBuf::from("/nonexistent/w.json");
        let mut t = GeometryTracker::new(path.clone(), 1.0, true, None, None);
        assert!(t.next_deadline().is_none(), "idle tracker must not wake the loop");
        t.record_queried(QueriedGeom {
            outer_x: 10,
            outer_y: 20,
            width: 300,
            height: 200,
            maximized: false,
            skip_normal: false,
        });
        assert!(t.next_deadline().expect("dirty geometry has a save deadline") > Instant::now());
        let disabled = GeometryTracker::new(path.clone(), 1.0, false, None, None);
        assert!(disabled.next_deadline().is_none());
        let restoring = GeometryTracker::new(path, 1.0, true, None, Some((0, 0, 10, 10)));
        assert!(restoring.next_deadline().is_some());
    }

    fn tmp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-geom-unit-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("windows.json")
    }

    #[test]
    fn test_parse_cli_geometry_variants() {
        let g = parse_cli_geometry("1100x700+240+180").unwrap();
        assert_eq!(g.w, Some(1100));
        assert_eq!(g.h, Some(700));
        assert_eq!(g.x, Some(240));
        assert_eq!(g.y, Some(180));
        assert!(!g.x_from_right);
        assert!(!g.y_from_bottom);

        let g2 = parse_cli_geometry("800x600").unwrap();
        assert_eq!(g2.w, Some(800));
        assert_eq!(g2.h, Some(600));
        assert_eq!(g2.x, None);
        assert_eq!(g2.y, None);

        let g3 = parse_cli_geometry("+100-50").unwrap();
        assert_eq!(g3.w, None);
        assert_eq!(g3.x, Some(100));
        assert_eq!(g3.y, Some(50));
        assert!(!g3.x_from_right);
        assert!(g3.y_from_bottom);

        let g4 = parse_cli_geometry("900x500+-10+20").unwrap();
        assert_eq!(g4.x, Some(-10));
        assert_eq!(g4.y, Some(20));

        assert!(parse_cli_geometry("").is_err());
        assert!(parse_cli_geometry("0x500").is_err());
        assert!(parse_cli_geometry("800x600+10").is_err());
    }

    #[test]
    fn test_clamp_to_workarea() {
        let wa = Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2080,
        };
        let inside = clamp_to_workarea(
            WindowGeom {
                x: 240,
                y: 180,
                w: 1100,
                h: 700,
                maximized: false,
            },
            wa,
        );
        assert_eq!(inside.x, 240);
        assert_eq!(inside.y, 180);
        assert_eq!(inside.w, 1100);
        assert_eq!(inside.h, 700);

        let off = clamp_to_workarea(
            WindowGeom {
                x: 5000,
                y: -200,
                w: 4500,
                h: 100,
                maximized: false,
            },
            wa,
        );
        assert_eq!(off.w, 3840);
        assert_eq!(off.h, MIN_WIN_H);
        assert_eq!(off.x, 0);
        assert_eq!(off.y, 0);
    }

    #[test]
    fn test_save_and_load_exact_physical_and_legacy_logical() {
        let p = tmp_path("roundtrip");
        let dir = p.parent().unwrap().to_path_buf();

        // 1. Legacy GTK3 logical pixels (no `px` block) at 200% scale
        fs::write(
            &p,
            r#"{"main":{"x":233,"y":277,"w":920,"h":580,"max":false}}"#,
        )
        .unwrap();
        let loaded_legacy = load_saved_geometry(&p, 2.0).unwrap();
        assert_eq!(
            loaded_legacy,
            WindowGeom {
                x: 466,
                y: 554,
                w: 1840,
                h: 1160,
                maximized: false,
            }
        );

        // 2. Odd physical pixel coordinates round-trip with 0 pixel loss at 200% scale!
        let odd = WindowGeom {
            x: 241,
            y: 183,
            w: 1101,
            h: 703,
            maximized: false,
        };
        save_window_geometry(&p, odd, 2.0);
        assert_eq!(load_saved_geometry(&p, 2.0).unwrap(), odd);

        // 3. Scale change (2.0 -> 1.0) gracefully rescales logical coordinates
        let rescaled = load_saved_geometry(&p, 1.0).unwrap();
        assert_eq!(rescaled.x, 121);
        assert_eq!(rescaled.y, 92);
        assert_eq!(rescaled.w, 551);
        assert_eq!(rescaled.h, 352);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_wm_normal_hints_encoding() {
        let h = build_wm_normal_hints(240, 180, 1100, 700, true);
        assert_eq!(
            h[0],
            US_POSITION | P_POSITION | US_SIZE | P_SIZE | P_MIN_SIZE | P_WIN_GRAVITY
        );
        assert_eq!(h[1], 240);
        assert_eq!(h[2], 180);
        assert_eq!(h[3], 1100);
        assert_eq!(h[4], 700);
        assert_eq!(h[5], MIN_WIN_W as u32);
        assert_eq!(h[6], MIN_WIN_H as u32);
        assert_eq!(h[17], u32::from(Gravity::NORTH_WEST));

        let h_nopos = build_wm_normal_hints(0, 0, 1840, 1160, false);
        assert_eq!(h_nopos[0], P_SIZE | P_MIN_SIZE | P_WIN_GRAVITY);
    }
}
