//! Screen size, monitor layout, taskbar workarea clamping, scale resolution, and browser logical
//! geometry conversion (exact 1:1 parity with `nfua-window-memory`).

use std::env;
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::paths;
use serde_json::Value;

use crate::state::{self, Frame, Spot, StatePaths};
use crate::x11;

/// Axis-aligned rectangle in physical screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Parsed fields of `<runtime>/nfua/taskbar/geometry.json`.
#[derive(Debug, Clone, Default)]
pub struct BarGeometry {
    pub workarea: Option<Rect>,
    pub monitor: Option<Rect>,
    pub scale: Option<f64>,
}

/// Parse the first positive finite number from strings like `"2"`, `"2;2"`, `"HDMI-0=2;DP-1=1.5"`.
pub fn parse_first_number(text: &str) -> Option<f64> {
    for part in text.split(|c: char| c.is_ascii_whitespace() || c == ';' || c == ',') {
        if part.is_empty() {
            continue;
        }
        let rhs = match part.rsplit_once('=') {
            Some((_, v)) => v,
            None => part,
        };
        if let Ok(v) = rhs.parse::<f64>() {
            if v.is_finite() && v > 0.0 {
                return Some(v);
            }
        }
    }
    None
}

fn parse_json_rect(v: Option<&Value>) -> Option<Rect> {
    let arr = v?.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    let vals: Option<Vec<i32>> = arr
        .iter()
        .map(|n| {
            n.as_i64()
                .and_then(|i| i32::try_from(i).ok())
                .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i32))
        })
        .collect();
    let vals = vals?;
    if vals[2] > 0 && vals[3] > 0 {
        Some(Rect {
            x: vals[0],
            y: vals[1],
            w: vals[2],
            h: vals[3],
        })
    } else {
        None
    }
}

/// Read the taskbar geometry file once (`$NFUA_TASKBAR_GEOMETRY_FILE`, else
/// `<runtime>/nfua/taskbar/geometry.json`). Returns `None` if absent or malformed.
pub fn bar_geometry() -> Option<BarGeometry> {
    let path = env::var_os("NFUA_TASKBAR_GEOMETRY_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            state::runtime_dir()
                .join("nfua")
                .join("taskbar")
                .join("geometry.json")
        });
    let text = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    let obj = val.as_object()?;
    let workarea = parse_json_rect(obj.get("workarea"));
    let monitor = parse_json_rect(obj.get("monitor"));
    let scale = obj.get("scale").and_then(|v| match v {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite() && *f > 0.0),
        Value::String(s) => parse_first_number(s),
        _ => None,
    });
    Some(BarGeometry {
        workarea,
        monitor,
        scale,
    })
}

/// Run an external command with a bounded timeout without spawning extra threads.
/// Returns `Ok((exit_code, stdout))` or `Err(reason)` if spawn fails or times out.
fn run_with_timeout(prog: &str, args: &[&str], timeout: Duration) -> Result<(i32, String), RunErr> {
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                RunErr::NotFound
            } else {
                RunErr::Other(e.to_string())
            }
        })?;

    let mut stdout = child.stdout.take().unwrap();
    let fd = stdout.as_raw_fd();
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }

    let deadline = Instant::now() + timeout;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut eof = false;

    loop {
        if !eof {
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        eof = true;
                        break;
                    }
                }
            }
        }
        if eof {
            if let Ok(Some(status)) = child.try_wait() {
                let code = status.code().unwrap_or(1);
                return Ok((code, String::from_utf8_lossy(&buf).into_owned()));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(RunErr::Timeout);
        }
        let rem_ms = (deadline - now).as_millis().clamp(1, 50) as i32;
        if !eof {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe {
                libc::poll(&mut pfd, 1, rem_ms);
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

enum RunErr {
    NotFound,
    Timeout,
    Other(String),
}

fn run_logged(sp: &StatePaths, prog: &str, args: &[&str], timeout: Duration) -> String {
    match run_with_timeout(prog, args, timeout) {
        Ok((_, out)) => out,
        Err(RunErr::NotFound) => {
            state::log_error(sp, &format!("{prog} is not installed"));
            String::new()
        }
        Err(RunErr::Timeout) => {
            let base = std::path::Path::new(prog)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(prog);
            let first_arg = args.first().copied().unwrap_or("");
            state::log_error(
                sp,
                &format!(
                    "{base} {first_arg} did not answer within {} s",
                    timeout.as_secs()
                ),
            );
            String::new()
        }
        Err(RunErr::Other(e)) => {
            let base = std::path::Path::new(prog)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(prog);
            state::log_error(sp, &format!("{base} failed: {e}"));
            String::new()
        }
    }
}

fn xfconf_prop(prop: &str) -> Option<f64> {
    let (code, out) = run_with_timeout(
        "xfconf-query",
        &["-c", "xsettings", "-p", prop],
        Duration::from_secs(1),
    )
    .ok()?;
    if code == 0 {
        parse_first_number(out.trim())
    } else {
        None
    }
}

/// Xfce's GTK scale: `/Gdk/WindowScalingFactor` * (`/Xft/DPI` / 96.0 when set and > 0).
pub fn xfce_scale() -> Option<f64> {
    let f = xfconf_prop("/Gdk/WindowScalingFactor")?;
    if f <= 0.0 {
        return None;
    }
    match xfconf_prop("/Xft/DPI") {
        Some(dpi) if dpi > 0.0 => Some(f * dpi / 96.0),
        _ => Some(f),
    }
}

fn valid_shell_scale(v: f64) -> Option<f64> {
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    let q = (v * 4.0).round() / 4.0;
    Some(q.clamp(1.0, 4.0))
}

/// Read shell scale setting (`$NFUA_SHELL_SCALE` pin, or `$NFUA_SHELL_SCALE_FILE` /
/// `~/.config/nfua/shell/scale.json` if the file exists), matching `nfua_common.scale.shell_scale_if_set()`.
pub fn shell_scale_if_set() -> Option<f64> {
    if let Ok(pin) = env::var("NFUA_SHELL_SCALE") {
        if !pin.is_empty() {
            if let Some(v) = parse_first_number(&pin).and_then(valid_shell_scale) {
                return Some(v);
            }
        }
    }
    let path = env::var_os("NFUA_SHELL_SCALE_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::shell_file("scale.json"));
    let text = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    let scale_val = val.as_object()?.get("scale")?;
    match scale_val {
        Value::Bool(_) => None,
        Value::Number(n) => n.as_f64().and_then(valid_shell_scale),
        Value::String(s) => s.trim().parse::<f64>().ok().and_then(valid_shell_scale),
        _ => None,
    }
}

/// Effective desktop scale (device px per logical px) for browser `--window-*` args.
///
/// Order: `$NFUA_WINDOW_MEMORY_SCALE` (or `$WINDOW_MEMORY_SCALE`) -> `QT_SCREEN_SCALE_FACTORS` /
/// `QT_SCALE_FACTOR` / `GDK_SCALE` -> taskbar file's `scale` -> Xfce xfconf factor * DPI/96 ->
/// shell `scale.json` -> `1.0` (clamped `1.0..=4.0` when not explicitly overridden).
pub fn desktop_scale() -> f64 {
    if let Some(s) = state::env_opt("SCALE") {
        if let Some(v) = parse_first_number(&s) {
            return v;
        }
    }
    let mut v: Option<f64> = None;
    for k in ["QT_SCREEN_SCALE_FACTORS", "QT_SCALE_FACTOR", "GDK_SCALE"] {
        if let Ok(raw) = env::var(k) {
            if let Some(n) = parse_first_number(&raw) {
                v = Some(n);
                break;
            }
        }
    }
    if v.is_none() {
        if let Some(bar) = bar_geometry() {
            v = bar.scale;
        }
    }
    if v.is_none() {
        v = xfce_scale();
    }
    if v.is_none() {
        v = shell_scale_if_set();
    }
    v.unwrap_or(1.0).clamp(1.0, 4.0)
}

/// Convert a saved screen-pixel spot `(x, y, w, h)` to browser logical `--window-position` /
/// `--window-size` at scale `k`.
///
/// Whole `k`: exact integer truncation `int(v / k)` matching legacy behavior.
/// Fractional `k` (1.25 / 1.5 / 1.75): maps each edge to the nearest enclosing logical integer so
/// every edge returns within 1 px with zero cumulative drift across repeated launches.
pub fn browser_rect(geo: Spot, k: f64) -> (i32, i32, i32, i32) {
    if (k - k.trunc()).abs() == 0.0 {
        return (
            (f64::from(geo.x) / k) as i32,
            (f64::from(geo.y) / k) as i32,
            (f64::from(geo.w) / k) as i32,
            (f64::from(geo.h) / k) as i32,
        );
    }

    let lead = |v: i32| -> i64 {
        let vf = f64::from(v);
        let n0 = (vf / k).floor() as i64;
        let n1 = (vf / k).ceil() as i64;
        let key = |n: i64| -> (i64, i64) {
            let mapped = ((n as f64) * k).floor() as i64;
            ((mapped - i64::from(v)).abs(), -n)
        };
        if key(n0) <= key(n1) { n0 } else { n1 }
    };

    let trail = |v: i32| -> i64 {
        let vf = f64::from(v);
        let n0 = (vf / k).floor() as i64;
        let n1 = (vf / k).ceil() as i64;
        let key = |n: i64| -> (i64, i64) {
            let mapped = ((n as f64) * k).ceil() as i64;
            ((mapped - i64::from(v)).abs(), n)
        };
        if key(n0) <= key(n1) { n0 } else { n1 }
    };

    let lx = lead(geo.x);
    let ly = lead(geo.y);
    let lw = (trail(geo.x + geo.w) - lx).max(1);
    let lh = (trail(geo.y + geo.h) - ly).max(1);
    (lx as i32, ly as i32, lw as i32, lh as i32)
}

/// Parse monitor rectangles from `xrandr --listmonitors` or `$NFUA_WINDOW_MEMORY_MONITORS`.
/// Matches `(\d+)(?:/\d+)?x(\d+)(?:/\d+)?\+(-?\d+)\+(-?\d+)`.
pub fn parse_monitors_text(text: &str) -> Vec<Rect> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;

    while i < len {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        let w_start = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let w_end = i;
        // Optional `/mm`
        if i < len && bytes[i] == b'/' {
            let slash = i;
            i += 1;
            let d0 = i;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == d0 {
                i = slash + 1;
                continue;
            }
        }
        if i >= len || bytes[i] != b'x' {
            continue;
        }
        i += 1; // skip 'x'
        let h_start = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let h_end = i;
        if h_end == h_start {
            continue;
        }
        // Optional `/mm`
        if i < len && bytes[i] == b'/' {
            let slash = i;
            i += 1;
            let d0 = i;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == d0 {
                i = slash + 1;
                continue;
            }
        }
        if i >= len || bytes[i] != b'+' {
            continue;
        }
        i += 1; // skip '+'
        let x_start = i;
        if i < len && bytes[i] == b'-' {
            i += 1;
        }
        let xd0 = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == xd0 {
            continue;
        }
        let x_end = i;
        if i >= len || bytes[i] != b'+' {
            continue;
        }
        i += 1; // skip '+'
        let y_start = i;
        if i < len && bytes[i] == b'-' {
            i += 1;
        }
        let yd0 = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == yd0 {
            i = start + 1;
            continue;
        }
        let y_end = i;

        if let (Ok(w), Ok(h), Ok(x), Ok(y)) = (
            text[w_start..w_end].parse::<i32>(),
            text[h_start..h_end].parse::<i32>(),
            text[x_start..x_end].parse::<i32>(),
            text[y_start..y_end].parse::<i32>(),
        ) {
            if w > 0 && h > 0 {
                let r = Rect { x, y, w, h };
                if !out.contains(&r) {
                    out.push(r);
                }
            }
        }
    }
    out
}

/// Active monitor rectangles in physical screen pixels (`[]` when unknown).
pub fn monitors(sp: &StatePaths) -> Vec<Rect> {
    if let Some(text) = state::env_opt("MONITORS") {
        return parse_monitors_text(&text);
    }
    if env::var("DISPLAY").unwrap_or_default().is_empty() {
        return Vec::new();
    }
    if let Some(custom_xrandr) = state::env_opt("XRANDR").filter(|s| !s.is_empty()) {
        let out = run_logged(sp, &custom_xrandr, &["--listmonitors"], Duration::from_secs(3));
        return parse_monitors_text(&out);
    }
    // Prefer native XRandR via x11rb (zero fork/exec), falling back to xrandr --listmonitors.
    if let Some(mons) = x11::query_randr_monitors() {
        return mons;
    }
    let out = run_logged(sp, "xrandr", &["--listmonitors"], Duration::from_secs(3));
    parse_monitors_text(&out)
}

/// Total X screen size `(width, height)` in device pixels, or `None` when unknown.
pub fn screen_size() -> Option<(i32, i32)> {
    if let Some(raw) = state::env_opt("SCREEN") {
        let trimmed = raw.trim();
        if let Some((w_s, h_s)) = trimmed.split_once('x') {
            if !w_s.is_empty()
                && !h_s.is_empty()
                && w_s.bytes().all(|b| b.is_ascii_digit())
                && h_s.bytes().all(|b| b.is_ascii_digit())
            {
                if let (Ok(w), Ok(h)) = (w_s.parse::<i32>(), h_s.parse::<i32>()) {
                    return Some((w, h));
                }
            }
        }
    }
    if env::var("DISPLAY").unwrap_or_default().is_empty() {
        return None;
    }
    x11::query_screen_size()
}

fn overlap(a: Rect, b: Rect) -> i64 {
    let w = (i64::from(a.x) + i64::from(a.w)).min(i64::from(b.x) + i64::from(b.w))
        - i64::from(a.x).max(i64::from(b.x));
    let h = (i64::from(a.y) + i64::from(a.h)).min(i64::from(b.y) + i64::from(b.h))
        - i64::from(a.y).max(i64::from(b.y));
    w.max(0) * h.max(0)
}

fn distance2(rect: Rect, area: Rect) -> f64 {
    let cx = f64::from(rect.x) + f64::from(rect.w) / 2.0;
    let cy = f64::from(rect.y) + f64::from(rect.h) / 2.0;
    let dx = (f64::from(area.x) - cx)
        .max(0.0)
        .max(cx - f64::from(area.x + area.w));
    let dy = (f64::from(area.y) - cy)
        .max(0.0)
        .max(cy - f64::from(area.y + area.h));
    dx * dx + dy * dy
}

/// Per-monitor work areas: the taskbar's monitor becomes `bar.workarea`, all other monitors stay whole.
pub fn work_areas(bar: &BarGeometry, mons: &[Rect]) -> Option<Vec<Rect>> {
    let wa = bar.workarea?;
    if wa.w < 200 || wa.h < 200 {
        return None;
    }
    if mons.is_empty() {
        return Some(vec![wa]);
    }
    // First-wins max to match Python `max(mons, key=...)`.
    let mut best_idx = 0;
    let mut best_ov = overlap(mons[0], wa);
    for (i, &m) in mons.iter().enumerate().skip(1) {
        let ov = overlap(m, wa);
        if ov > best_ov {
            best_ov = ov;
            best_idx = i;
        }
    }
    if best_ov == 0 {
        let mut combined = mons.to_vec();
        combined.push(wa);
        return Some(combined);
    }
    let home = mons[best_idx];
    Some(
        mons.iter()
            .map(|&m| if m == home { wa } else { m })
            .collect(),
    )
}

/// Keep a saved spot inside the work area of the monitor it belongs to.
pub fn fit(geo: Spot, frame: Option<Frame>, bar: Option<&BarGeometry>, mons: &[Rect]) -> Spot {
    let Some(bar) = bar else {
        return geo;
    };
    let Some(areas) = work_areas(bar, mons) else {
        return geo;
    };
    let (left, top) = frame.map(|f| (f.left, f.top)).unwrap_or((0, 0));
    let outer = Rect {
        x: geo.x,
        y: geo.y,
        w: geo.w + 2 * left,
        h: geo.h + top + left,
    };

    // First-wins max overlap.
    let mut area = areas[0];
    let mut best_ov = overlap(outer, area);
    for &a in areas.iter().skip(1) {
        let ov = overlap(outer, a);
        if ov > best_ov {
            best_ov = ov;
            area = a;
        }
    }
    if best_ov == 0 {
        if mons.is_empty() {
            if let Some(barmon) = bar.monitor {
                if overlap(outer, barmon) == 0 {
                    return geo;
                }
            }
        }
        // First-wins min distance2.
        let mut best_d = distance2(outer, areas[0]);
        area = areas[0];
        for &a in areas.iter().skip(1) {
            let d = distance2(outer, a);
            if d < best_d {
                best_d = d;
                area = a;
            }
        }
    }

    let w = geo.w.min(area.w - 2 * left).max(100);
    let h = geo.h.min(area.h - top - left).max(100);
    let fw = w + 2 * left;
    let fh = h + top + left;
    let x = geo.x.min(area.x + area.w - fw).max(area.x);
    let y = geo.y.min(area.y + area.h - fh).max(area.y);
    Spot { x, y, w, h }
}

/// Load a saved spot for `name`, clamping to screen size and monitor/taskbar work area.
pub fn load_spot(sp: &StatePaths, name: &str) -> Option<Spot> {
    let (mut spot, frame) = state::read_raw_spot(sp, name)?;
    if spot.w < 100 || spot.h < 100 {
        return None;
    }
    if let Some((sw, sh)) = screen_size() {
        spot.w = spot.w.min(sw);
        spot.h = spot.h.min(sh);
        spot.x = spot.x.min(sw - 200).max(0);
        spot.y = spot.y.min(sh - 200).max(0);
    }
    let bar = bar_geometry();
    let mons = if bar.is_some() {
        monitors(sp)
    } else {
        Vec::new()
    };
    Some(fit(spot, frame, bar.as_ref(), &mons))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chrome_px(lx: i32, ly: i32, lw: i32, lh: i32, k: f64) -> Spot {
        let x = (f64::from(lx) * k).floor() as i32;
        let y = (f64::from(ly) * k).floor() as i32;
        let w = (f64::from(lx + lw) * k).ceil() as i32 - x;
        let h = (f64::from(ly + lh) * k).ceil() as i32 - y;
        Spot { x, y, w, h }
    }

    #[test]
    fn test_browser_rect_fractional_no_creep_6_launches() {
        let spots = [
            Spot { x: 1003, y: 601, w: 1597, h: 899 },
            Spot { x: 998, y: 597, w: 1603, h: 905 },
            Spot { x: 1201, y: 333, w: 1405, h: 777 },
            Spot { x: 999, y: 1001, w: 1001, h: 999 },
        ];
        for k in [1.25, 1.5, 1.75] {
            for want in spots {
                let mut cur = want;
                for _ in 0..6 {
                    let (lx, ly, lw, lh) = browser_rect(cur, k);
                    cur = chrome_px(lx, ly, lw, lh, k);
                    assert!((cur.x - want.x).abs() <= 1);
                    assert!((cur.y - want.y).abs() <= 1);
                    assert!(((cur.x + cur.w) - (want.x + want.w)).abs() <= 1);
                    assert!(((cur.y + cur.h) - (want.y + want.h)).abs() <= 1);
                }
            }
        }
        // Specific 150% test case from edges_test.py
        assert_eq!(
            browser_rect(Spot { x: 1000, y: 600, w: 1600, h: 900 }, 1.5),
            (667, 400, 1066, 600)
        );
        // Whole scale truncation
        assert_eq!(
            browser_rect(Spot { x: 1001, y: 601, w: 1599, h: 899 }, 2.0),
            (500, 300, 799, 449)
        );
    }

    #[test]
    fn test_parse_monitors_text() {
        let text = "Monitors: 2\n 0: +*OUT-1 1920/527x1080/296+0+0  OUT-1\n 1: +OUT-2 1920/527x1080/296+1920+0  OUT-2\n";
        assert_eq!(
            parse_monitors_text(text),
            vec![
                Rect { x: 0, y: 0, w: 1920, h: 1080 },
                Rect { x: 1920, y: 0, w: 1920, h: 1080 },
            ]
        );
        assert_eq!(
            parse_monitors_text("1920x1080+-1920+0 1920x1080+0+0"),
            vec![
                Rect { x: -1920, y: 0, w: 1920, h: 1080 },
                Rect { x: 0, y: 0, w: 1920, h: 1080 },
            ]
        );
    }

    #[test]
    fn test_fit_four_edges_and_dual_monitors() {
        let bar_bottom = BarGeometry {
            workarea: Some(Rect { x: 0, y: 0, w: 3840, h: 2068 }),
            monitor: Some(Rect { x: 0, y: 0, w: 3840, h: 2160 }),
            scale: Some(2.0),
        };
        let frame = Some(Frame { left: 2, top: 60 });
        let g = fit(
            Spot { x: 2200, y: 1090, w: 1636, h: 1000 },
            frame,
            Some(&bar_bottom),
            &[],
        );
        assert_eq!(g.y + g.h + 62, 2068);
        assert_eq!((g.w, g.h), (1636, 1000));

        // Dual monitors: bar on monitor 1, window on monitor 2 stays untouched
        let mon1 = Rect { x: 0, y: 0, w: 1920, h: 1080 };
        let mon2 = Rect { x: 1920, y: 0, w: 1920, h: 1080 };
        let bar_dual = BarGeometry {
            workarea: Some(Rect { x: 40, y: 0, w: 1880, h: 1080 }),
            monitor: Some(mon1),
            scale: Some(1.0),
        };
        let s2 = Spot { x: 2400, y: 200, w: 1000, h: 600 };
        assert_eq!(fit(s2, frame, Some(&bar_dual), &[mon1, mon2]), s2);
        // Unknown monitors: spot off bar's monitor is left alone
        assert_eq!(fit(s2, frame, Some(&bar_dual), &[]), s2);
    }

    #[test]
    fn test_parse_first_number() {
        assert_eq!(parse_first_number("2"), Some(2.0));
        assert_eq!(parse_first_number("2;2"), Some(2.0));
        assert_eq!(parse_first_number("HDMI-0=1.5;DP-1=2"), Some(1.5));
        assert_eq!(parse_first_number(""), None);
        assert_eq!(parse_first_number("0"), None);
    }
}
