//! Taskbar geometry reader and panel placement mirroring `nfua-osd/bar.py`.

use nfua_common_rs::paths;
use nfua_common_rs::x11::Rect;
use serde_json::Value;
use std::env;
use std::fs;
use std::path::PathBuf;

/// Taskbar geometry snapshot from `$XDG_RUNTIME_DIR/nfua/taskbar/geometry.json`.
#[derive(Debug, Clone)]
pub struct TaskbarGeometry {
    pub edge: Option<String>,
    pub workarea: Option<Rect>,
}

pub fn geometry_file() -> PathBuf {
    if let Ok(over) = env::var("NFUA_TASKBAR_GEOMETRY_FILE") {
        if !over.is_empty() {
            return PathBuf::from(over);
        }
    }
    paths::runtime_dir()
        .join("nfua")
        .join("taskbar")
        .join("geometry.json")
}

fn pid_alive(pid: i64) -> bool {
    if pid <= 0 || pid > i64::from(i32::MAX) {
        return false;
    }
    // SAFETY: `kill(pid, 0)` sends no signal; returns 0 or EPERM if process exists.
    let rc = unsafe { libc::kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn parse_rect(v: Option<&Value>) -> Option<Rect> {
    let arr = v?.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    let x = arr[0].as_i64()? as i32;
    let y = arr[1].as_i64()? as i32;
    let w = arr[2].as_i64()? as i32;
    let h = arr[3].as_i64()? as i32;
    if w > 0 && h > 0 {
        Some(Rect {
            x,
            y,
            width: w,
            height: h,
        })
    } else {
        None
    }
}

/// Read live taskbar geometry, returning `None` if missing, invalid, wrong version,
/// or written by a dead PID.
pub fn read_geometry() -> Option<TaskbarGeometry> {
    let raw = fs::read_to_string(geometry_file()).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;
    if obj.get("version").and_then(Value::as_i64) != Some(1) {
        return None;
    }
    if let Some(pid) = obj.get("pid").and_then(Value::as_i64) {
        if !pid_alive(pid) {
            return None;
        }
    }
    Some(TaskbarGeometry {
        edge: obj.get("edge").and_then(Value::as_str).map(String::from),
        workarea: parse_rect(obj.get("workarea")),
    })
}

/// The panel's work area when no taskbar geometry file is live: `_NET_WORKAREA` spans the
/// whole virtual desktop (every monitor), so clip it to the primary monitor; if the two do
/// not overlap (stale or bogus hint), use the monitor itself.
pub fn monitor_workarea(net_workarea: Rect, monitor: Rect) -> Rect {
    let x0 = net_workarea.x.max(monitor.x);
    let y0 = net_workarea.y.max(monitor.y);
    let x1 = (net_workarea.x + net_workarea.width).min(monitor.x + monitor.width);
    let y1 = (net_workarea.y + net_workarea.height).min(monitor.y + monitor.height);
    if x1 > x0 && y1 > y0 {
        Rect {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        }
    } else {
        monitor
    }
}

/// Place a panel of `(w, h)` at `pos` corner of `area` inset by `(mx, my)`.
pub fn place(pos: &str, size: (i32, i32), area: Rect, margin: (i32, i32)) -> (i32, i32) {
    let (w, h) = size;
    let (mx, my) = margin;
    let x = if pos.ends_with("right") {
        area.x + area.width - mx - w
    } else if pos == "top-center" {
        area.x + (area.width - w) / 2
    } else {
        area.x + mx
    };
    let y = if pos.starts_with("bottom") {
        area.y + area.height - my - h
    } else {
        area.y + my
    };
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_place_all_corners() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
        };
        assert_eq!(place("top-left", (130, 280), area, (112, 120)), (112, 120));
        assert_eq!(
            place("top-right", (130, 280), area, (112, 120)),
            (3840 - 112 - 130, 120)
        );
        assert_eq!(
            place("top-center", (130, 280), area, (112, 120)),
            ((3840 - 130) / 2, 120)
        );
        assert_eq!(
            place("bottom-left", (130, 280), area, (112, 120)),
            (112, 2160 - 120 - 280)
        );
        assert_eq!(
            place("bottom-right", (130, 280), area, (112, 120)),
            (3840 - 112 - 130, 2160 - 120 - 280)
        );
    }

    #[test]
    fn test_fallback_workarea_is_clipped_to_the_primary_monitor() {
        let r = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        // Two 4K monitors side by side, primary on the left, a 80 px bottom panel:
        // _NET_WORKAREA spans both, so top-right must land on the primary's right edge.
        let net = r(0, 0, 7680, 2080);
        let primary = r(0, 0, 3840, 2160);
        let area = monitor_workarea(net, primary);
        assert_eq!(area, r(0, 0, 3840, 2080));
        assert_eq!(
            place("top-right", (130, 280), area, (112, 120)),
            (3840 - 112 - 130, 120)
        );
        assert_eq!(
            place("top-center", (130, 280), area, (112, 120)),
            ((3840 - 130) / 2, 120)
        );
        // Primary on the right of a 1080p monitor: the panel stays on the primary.
        let area = monitor_workarea(r(0, 0, 5760, 2160), r(1920, 0, 3840, 2160));
        assert_eq!(area, r(1920, 0, 3840, 2160));
        assert_eq!(place("top-left", (130, 280), area, (112, 120)), (1920 + 112, 120));
        // Single monitor: unchanged.
        assert_eq!(monitor_workarea(r(0, 0, 3840, 2080), primary), r(0, 0, 3840, 2080));
        // No overlap (bogus hint): the monitor itself.
        assert_eq!(monitor_workarea(r(9000, 0, 10, 10), primary), primary);
    }
}
