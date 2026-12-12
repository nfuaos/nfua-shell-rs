//! Flyout placement matching `nfua-clipboard/bargeo.py` + `clipboard.py::_placement`
//! and `nfua_common_rs::window_geom`.
//!
//! Supports all four `position` setting modes:
//! - `"tray"` (default): flush against the taskbar near the tray icon (or saved `tray.json` / bottom-right)
//! - `"screen"`: centered on the active screen work area
//! - `"window"`: centered on the previously active non-desktop window (falls back to screen center)
//! - `"mouse"`: anchored at the pointer `(mx, my + 8)` (flipped above if no room below)

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::paths;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::x11::{self, Rect};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

#[derive(Debug, Clone)]
pub struct BarGeometry {
    pub popups_open: String,
    pub workarea: Rect,
    pub monitor: Rect,
    pub tray_center: Option<(i32, i32)>,
}

fn json_rect(v: Option<&Value>) -> Option<Rect> {
    let a = v?.as_array()?;
    if a.len() < 4 {
        return None;
    }
    Some(Rect {
        x: a[0].as_i64()? as i32,
        y: a[1].as_i64()? as i32,
        width: a[2].as_i64()? as i32,
        height: a[3].as_i64()? as i32,
    })
}

/// Read the taskbar's geometry contract (`$NFUA_TASKBAR_GEOMETRY_FILE` or
/// `$XDG_RUNTIME_DIR/nfua/taskbar/geometry.json`) in physical device pixels.
pub fn read_bar_geometry() -> Option<BarGeometry> {
    let path = env::var("NFUA_TASKBAR_GEOMETRY_FILE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::runtime_dir().join("nfua").join("taskbar").join("geometry.json"));
    let raw = fs::read_to_string(path).ok()?;
    let g: Value = serde_json::from_str(&raw).ok()?;
    let edge = g.get("edge")?.as_str()?;
    if !matches!(edge, "bottom" | "top" | "left" | "right") {
        return None;
    }
    let popups_open = g
        .get("popups_open")
        .and_then(Value::as_str)
        .unwrap_or(match edge {
            "top" => "down",
            "left" => "right",
            "right" => "left",
            _ => "up",
        })
        .to_string();
    let monitor = json_rect(g.get("monitor"))?;
    let workarea = json_rect(g.get("workarea"))?;
    let parts = g.get("parts").and_then(Value::as_object);
    let mut tray_center = None;
    if let Some(pobj) = parts {
        for key in ["tray", "network", "clock", "solarclock"] {
            if let Some(r) = json_rect(pobj.get(key)) {
                if r.width > 0 && r.height > 0 {
                    tray_center = Some((r.x + r.width / 2, r.y + r.height / 2));
                    break;
                }
            }
        }
    }
    Some(BarGeometry {
        popups_open,
        workarea,
        monitor,
        tray_center,
    })
}

/// Query effective workarea in physical pixels (`_NET_WORKAREA` intersected with taskbar contract).
pub fn effective_workarea(conn: &RustConnection, screen_num: usize) -> Rect {
    let scr = &conn.setup().roots[screen_num];
    let fallback = Rect {
        x: 0,
        y: 0,
        width: i32::from(scr.width_in_pixels),
        height: i32::from(scr.height_in_pixels),
    };
    let base = x11::workarea(conn, scr.root, fallback);
    if let Some(bar) = read_bar_geometry() {
        if bar.workarea.width > 0 && bar.workarea.height > 0 {
            let intersects = bar.monitor.x < base.x + base.width
                && bar.monitor.x + bar.monitor.width > base.x
                && bar.monitor.y < base.y + base.height
                && bar.monitor.y + bar.monitor.height > base.y;
            if intersects {
                return bar.workarea;
            }
        }
    }
    base
}

/// Top edge for a flyout of height `h` whose top is `y`, moved up just enough to keep its
/// bottom inside the work area (and never above the work area's top).
pub fn keep_inside_workarea(y: i32, h: i32, wa: Rect) -> i32 {
    y.min(wa.y + wa.height - h).max(wa.y)
}

fn pointer_pos(conn: &RustConnection, root: Window) -> Option<(i32, i32)> {
    let rep = conn.query_pointer(root).ok()?.reply().ok()?;
    Some((i32::from(rep.root_x), i32::from(rep.root_y)))
}

fn is_desktop_window(conn: &RustConnection, win: Window, win_type_atom: Atom, desktop_atom: Atom) -> bool {
    if win == 0 {
        return false;
    }
    conn.get_property(false, win, win_type_atom, AtomEnum::ATOM, 0, 4)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|mut it| it.any(|a| a == desktop_atom)))
        .unwrap_or(false)
}

fn saved_tray_point(data_root: &Path, scale: f32) -> Option<(i32, i32)> {
    let raw = fs::read_to_string(data_root.join("tray.json")).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let x = v.get("x")?.as_i64()? as f32;
    let y = v.get("y")?.as_i64()? as f32;
    Some(((x * scale).round() as i32, (y * scale).round() as i32))
}

/// Compute top-left `(x, y)` in physical pixels for a popup of size `(w, h)` physical pixels.
#[allow(clippy::too_many_arguments)]
pub fn compute_flyout_pos(
    conn: &RustConnection,
    _screen_num: usize,
    root: Window,
    area: Rect,
    mode: &str,
    prev_window: Window,
    win_type_atom: Atom,
    desktop_atom: Atom,
    data_root: &Path,
    geom_store: Option<&WindowGeomStore>,
    w: i32,
    h: i32,
    scale: f32,
) -> (i32, i32) {
    let m = if mode == "tray" {
        0
    } else {
        (8.0 * scale).round() as i32
    };

    let (raw_x, raw_y) = match mode {
        "mouse" => {
            let (mx, my) = pointer_pos(conn, root)
                .unwrap_or((area.x + area.width / 2, area.y + area.height / 2));
            let gap = (8.0 * scale).round() as i32;
            let mut y = my + gap;
            if y + h > area.y + area.height - gap {
                y = my - h - gap;
            }
            (mx, y)
        }
        "window" => {
            let mut chosen = None;
            if prev_window != 0 && !is_desktop_window(conn, prev_window, win_type_atom, desktop_atom)
            {
                if let Some((wx, wy, ww, wh)) =
                    window_geom::query_outer_geometry(conn, root, prev_window)
                {
                    if ww > 1 && wh > 1 {
                        chosen = Some((wx + (ww as i32 - w) / 2, wy + (wh as i32 - h) / 2));
                    }
                }
            }
            chosen.unwrap_or((
                area.x + (area.width - w) / 2,
                area.y + (area.height - h) / 2,
            ))
        }
        "screen" => (
            area.x + (area.width - w) / 2,
            area.y + (area.height - h) / 2,
        ),
        _ => {
            // "tray" (default): flush against taskbar near tray icon, or remembered tray/geom pos
            let bar = read_bar_geometry();
            let tray = saved_tray_point(data_root, scale)
                .or_else(|| bar.as_ref().and_then(|b| b.tray_center))
                .or_else(|| {
                    geom_store
                        .and_then(|s| s.load("tray_anchor", scale))
                        .map(|g| (g.x, g.y))
                })
                .unwrap_or((
                    area.x + area.width - (150.0 * scale).round() as i32,
                    area.y + area.height,
                ));
            let way = bar
                .as_ref()
                .map(|b| b.popups_open.as_str())
                .unwrap_or("up");
            match way {
                "right" => (area.x, tray.1 - h / 2),
                "left" => (area.x + area.width - w, tray.1 - h / 2),
                "down" => (tray.0 - w / 2, area.y),
                _ => {
                    let y = if tray.1 >= area.y + area.height / 2 || bar.is_some() {
                        area.y + area.height - h
                    } else {
                        area.y
                    };
                    (tray.0 - w / 2, y)
                }
            }
        }
    };

    let min_x = area.x + m;
    let max_x = (area.x + area.width - w - m).max(min_x);
    let min_y = area.y + m;
    let max_y = (area.y + area.height - h - m).max(min_y);
    (raw_x.clamp(min_x, max_x), raw_y.clamp(min_y, max_y))
}

/// Persist the last flyout geometry into `WindowGeomStore` (zero-drift HiDPI persistence).
pub fn save_flyout_geom(store: &WindowGeomStore, x: i32, y: i32, w: u32, h: u32, scale: f32) {
    let _ = store.save("flyout", SavedGeom::new(x, y, w, h, false, scale));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_growing_tray_flyout_stays_on_screen() {
        let wa = Rect { x: 0, y: 0, width: 3840, height: 2160 };
        // Small tray flyout flush on the bottom edge grows from 256 to 1040 px (Restore).
        assert_eq!(keep_inside_workarea(1904, 1040, wa), 1120);
        // A flyout that still fits keeps its top edge.
        assert_eq!(keep_inside_workarea(560, 1040, wa), 560);
        assert_eq!(keep_inside_workarea(1904, 256, wa), 1904);
        // Taller than the work area: pinned to the top, never above it.
        assert_eq!(keep_inside_workarea(500, 2400, wa), 0);
        let top_bar = Rect { x: 0, y: 80, width: 3840, height: 2080 };
        assert_eq!(keep_inside_workarea(40, 300, top_bar), 80);
    }
}
