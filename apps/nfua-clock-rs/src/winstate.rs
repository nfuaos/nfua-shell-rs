//! Window geometry `(x, y, w, h)` and active tab persistence for `nfua-clock-rs`.
//!
//! Stores outer frame coordinates in `~/.config/nfua/clock/windows.json` under `"main"`
//! (compatible with `nfua_common/winstate.py`), accounts for `_NET_FRAME_EXTENTS` on
//! reparenting window managers, clamps cleanly to `_NET_WORKAREA`, and applies
//! `WM_NORMAL_HINTS` (`USPosition | PPosition | PSize | PMinSize | PWinGravity(NorthWest)`).

use crate::engine::SHORT;
use crate::ui::ClockTab;
use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::PathBuf;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConfigureWindowAux, ConnectionExt,
    EventMask, PropMode, Screen, StackMode, Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const US_POSITION: u32 = 1 << 0;
const P_POSITION: u32 = 1 << 2;
const P_SIZE: u32 = 1 << 3;
const P_MIN_SIZE: u32 = 1 << 4;
const P_WIN_GRAVITY: u32 = 1 << 9;
const NORTH_WEST_GRAVITY: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedGeometry {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub max: bool,
    pub tab: Option<ClockTab>,
}

pub fn windows_file() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join(SHORT)
        .join("windows.json")
}

pub fn load_geometry() -> Option<SavedGeometry> {
    let map = config::read(&windows_file());
    let main_v = map.get("main")?;
    parse_geometry(main_v)
}

pub fn parse_geometry(v: &Value) -> Option<SavedGeometry> {
    let obj = v.as_object()?;
    let x = obj.get("x")?.as_i64()? as i32;
    let y = obj.get("y")?.as_i64()? as i32;
    let w = obj.get("w")?.as_i64()? as i32;
    let h = obj.get("h")?.as_i64()? as i32;
    if w <= 0 || h <= 0 {
        return None;
    }
    let max = obj.get("max").and_then(Value::as_bool).unwrap_or(false);
    let tab = obj
        .get("tab")
        .and_then(Value::as_str)
        .and_then(ClockTab::from_str);
    Some(SavedGeometry {
        x,
        y,
        w,
        h,
        max,
        tab,
    })
}

pub fn save_geometry(g: &SavedGeometry) {
    let p = windows_file();
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut entry = Map::new();
    entry.insert("x".into(), json!(g.x));
    entry.insert("y".into(), json!(g.y));
    entry.insert("w".into(), json!(g.w));
    entry.insert("h".into(), json!(g.h));
    entry.insert("max".into(), json!(g.max));
    if let Some(t) = g.tab {
        entry.insert("tab".into(), json!(t.as_str()));
    }
    let mut patch = Map::new();
    patch.insert("main".into(), Value::Object(entry));
    let _ = config::merge_write(&p, &patch, &[], true);
}

/// Work area `(x, y, w, h)` in device pixels.
pub fn query_work_area(conn: &RustConnection, screen: &Screen, net_workarea: Atom) -> (i32, i32, i32, i32) {
    if net_workarea != 0 {
        if let Ok(cookie) = conn.get_property(false, screen.root, net_workarea, AtomEnum::CARDINAL, 0, 4) {
            if let Ok(reply) = cookie.reply() {
                if let Some(mut it) = reply.value32() {
                    if let (Some(x), Some(y), Some(w), Some(h)) =
                        (it.next(), it.next(), it.next(), it.next())
                    {
                        if w > 0 && h > 0 {
                            return (x as i32, y as i32, w as i32, h as i32);
                        }
                    }
                }
            }
        }
    }
    (
        0,
        0,
        screen.width_in_pixels as i32,
        screen.height_in_pixels as i32,
    )
}

/// Fit saved (or default) geometry cleanly inside the screen work area.
pub fn fit_geometry(
    saved: Option<&SavedGeometry>,
    work_area: (i32, i32, i32, i32),
    min_w: i32,
    min_h: i32,
    default_w: i32,
    default_h: i32,
) -> (i32, i32, u32, u32) {
    let (wx, wy, ww, wh) = work_area;
    let max_w = ww.max(min_w);
    let max_h = wh.max(min_h);

    match saved {
        Some(g) => {
            let w = g.w.clamp(min_w, max_w);
            let h = g.h.clamp(min_h, max_h);
            let x = g.x.clamp(wx, (wx + ww - w).max(wx));
            let y = g.y.clamp(wy, (wy + wh - h).max(wy));
            (x, y, w as u32, h as u32)
        }
        None => {
            let w = default_w.clamp(min_w, max_w);
            let h = default_h.clamp(min_h, max_h);
            let x = wx + (ww - w).max(0) / 2;
            let y = wy + (wh - h).max(0) / 2;
            (x, y, w as u32, h as u32)
        }
    }
}

/// Query current outer `(x, y)` (root-space top-left minus `_NET_FRAME_EXTENTS`) and client `(w, h)`.
pub fn query_outer_geometry(
    conn: &RustConnection,
    root: Window,
    win: Window,
    net_frame_extents: Atom,
) -> Option<(i32, i32, i32, i32)> {
    let geom = conn.get_geometry(win).ok()?.reply().ok()?;
    let tr = conn.translate_coordinates(win, root, 0, 0).ok()?.reply().ok()?;
    let (mut left, mut top) = (0i32, 0i32);
    if net_frame_extents != 0 {
        if let Ok(cookie) = conn.get_property(false, win, net_frame_extents, AtomEnum::CARDINAL, 0, 4) {
            if let Ok(reply) = cookie.reply() {
                if let Some(mut it) = reply.value32() {
                    if let (Some(l), Some(_r), Some(t), Some(_b)) =
                        (it.next(), it.next(), it.next(), it.next())
                    {
                        left = l as i32;
                        top = t as i32;
                    }
                }
            }
        }
    }
    Some((
        tr.dst_x as i32 - left,
        tr.dst_y as i32 - top,
        geom.width as i32,
        geom.height as i32,
    ))
}

/// Write `WM_NORMAL_HINTS` with `USPosition | PPosition | PSize | PMinSize | PWinGravity(NorthWest)`.
#[allow(clippy::too_many_arguments)]
pub fn apply_normal_hints(
    conn: &RustConnection,
    win: Window,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    min_w: i32,
    min_h: i32,
) {
    // XSizeHints layout (18 CARD32s per ICCCM 4.1.2.3):
    // [0]=flags, [1]=x, [2]=y, [3]=width, [4]=height, [5]=min_width, [6]=min_height, ..., [17]=win_gravity
    let mut hints = [0u32; 18];
    hints[0] = US_POSITION | P_POSITION | P_SIZE | P_MIN_SIZE | P_WIN_GRAVITY;
    hints[1] = x as u32;
    hints[2] = y as u32;
    hints[3] = w;
    hints[4] = h;
    hints[5] = min_w.max(1) as u32;
    hints[6] = min_h.max(1) as u32;
    hints[17] = NORTH_WEST_GRAVITY;
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    );
}

/// Configure position & size and raise/activate the window cleanly.
#[allow(clippy::too_many_arguments)]
pub fn position_and_raise(
    conn: &RustConnection,
    root: Window,
    win: Window,
    net_active_window: Atom,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    min_w: i32,
    min_h: i32,
) {
    apply_normal_hints(conn, win, x, y, w, h, min_w, min_h);
    let _ = conn.configure_window(
        win,
        &ConfigureWindowAux::new()
            .x(x)
            .y(y)
            .width(w)
            .height(h)
            .stack_mode(StackMode::ABOVE),
    );
    if net_active_window != 0 {
        let ev = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: win,
            type_: net_active_window,
            data: ClientMessageData::from([1u32, x11rb::CURRENT_TIME, 0, 0, 0]),
        };
        let _ = conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fit_geometry_clamping_and_default_centering() {
        let work = (0, 0, 3840, 2080);
        // Default: centered
        let (x, y, w, h) = fit_geometry(None, work, 960, 720, 1280, 1120);
        assert_eq!((w, h), (1280, 1120));
        assert_eq!(x, (3840 - 1280) / 2);
        assert_eq!(y, (2080 - 1120) / 2);

        // Valid saved geometry preserved
        let saved = SavedGeometry {
            x: 420,
            y: 260,
            w: 1400,
            h: 1180,
            max: false,
            tab: Some(ClockTab::Alarm),
        };
        assert_eq!(
            fit_geometry(Some(&saved), work, 960, 720, 1280, 1120),
            (420, 260, 1400, 1180)
        );

        // Off-screen saved geometry clamped back inside work area
        let off = SavedGeometry {
            x: 9999,
            y: -500,
            w: 1280,
            h: 1120,
            max: false,
            tab: None,
        };
        let (cx, cy, cw, ch) = fit_geometry(Some(&off), work, 960, 720, 1280, 1120);
        assert_eq!((cw, ch), (1280, 1120));
        assert_eq!(cx, 3840 - 1280);
        assert_eq!(cy, 0);
    }

    #[test]
    fn test_geometry_json_roundtrip() {
        let v = json!({"x": 310, "y": 140, "w": 1360, "h": 1150, "max": false, "tab": "alarm"});
        let g = parse_geometry(&v).unwrap();
        assert_eq!(g.x, 310);
        assert_eq!(g.y, 140);
        assert_eq!(g.w, 1360);
        assert_eq!(g.h, 1150);
        assert_eq!(g.tab, Some(ClockTab::Alarm));
    }
}
