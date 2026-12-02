//! Taskbar-anchored placement, Full/Compact layout selection, and config loading
//! mirroring `nfua-search/placement.py` and `config.py`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::config::{self, FileSig};
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{Map, Value};

pub const DEFAULT_FULL_W: i32 = 790;
pub const DEFAULT_FULL_H: i32 = 646;
pub const COMPACT_BELOW_W: i32 = 1280;
pub const COMPACT_BELOW_H: i32 = 800;
pub const COMPACT_W: i32 = 440;
pub const COMPACT_MAX_H_FRAC: f32 = 0.78;
pub const PANE_MIN_W: i32 = 300;
/// Logical pixel floating margin away from the taskbar/edges in `UiStyle::Modern`.
pub const MODERN_FLOAT_GAP_LPX: i32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarEdge {
    Bottom,
    Top,
    Left,
    Right,
}

impl BarEdge {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "bottom" => Some(Self::Bottom),
            "top" => Some(Self::Top),
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bottom => "bottom",
            Self::Top => "top",
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutMode {
    Full,
    Compact,
}

impl LayoutMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Compact => "compact",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TaskbarGeom {
    pub edge: BarEdge,
    pub scale: f32,
    pub rect: [f64; 4],
    pub monitor: Option<[f64; 4]>,
    pub anchor: [f64; 4],
}

#[derive(Debug, Clone)]
pub struct UiConfig {
    pub path: PathBuf,
    pub sig: Option<FileSig>,
    pub full_w: i32,
    pub full_h: i32,
    pub layout_setting: String,
    pub memory_cap: String,
    pub admin_confirm: bool,
    pub web_enabled: bool,
    pub web_url: String,
    pub web_command: Vec<String>,
    pub top_apps: usize,
    pub recent: usize,
}

impl UiConfig {
    pub fn config_path() -> PathBuf {
        if let Ok(dir) = env::var("NFUA_SEARCH_CONFIG_DIR") {
            if !dir.is_empty() {
                return PathBuf::from(dir).join("config.json");
            }
        }
        paths::xdg_base(XdgKind::Config)
            .join("nfua")
            .join("search")
            .join("config.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        let mut cfg = Self {
            sig: config::signature(&path),
            path,
            full_w: DEFAULT_FULL_W,
            full_h: DEFAULT_FULL_H,
            layout_setting: "auto".into(),
            memory_cap: "auto".into(),
            admin_confirm: true,
            web_enabled: true,
            web_url: "https://www.google.com/search?q={q}".into(),
            web_command: vec!["google-chrome".into()],
            top_apps: 6,
            recent: 8,
        };
        cfg.reload_now();
        cfg
    }

    pub fn reload_if_changed(&mut self) -> bool {
        let sig = config::signature(&self.path);
        if sig != self.sig {
            self.sig = sig;
            self.reload_now();
            return true;
        }
        false
    }

    pub fn reload_now(&mut self) {
        let map = config::read(&self.path);
        self.full_w = DEFAULT_FULL_W;
        self.full_h = DEFAULT_FULL_H;
        self.layout_setting = "auto".into();
        self.memory_cap = "auto".into();
        self.admin_confirm = true;
        self.web_enabled = true;
        self.web_url = "https://www.google.com/search?q={q}".into();
        self.web_command = vec!["google-chrome".into()];
        self.top_apps = 6;
        self.recent = 8;

        if let Some(mc) = map.get("memory_cap").and_then(Value::as_str) {
            if matches!(mc, "auto" | "on" | "off") {
                self.memory_cap = mc.to_string();
            }
        }
        if let Some(fl) = map.get("flyout").and_then(Value::as_object) {
            if let Some(w) = fl.get("width").and_then(Value::as_i64) {
                self.full_w = (w as i32).clamp(520, 1200);
            }
            if let Some(h) = fl.get("height").and_then(Value::as_i64) {
                self.full_h = (h as i32).clamp(400, 960);
            }
            if let Some(l) = fl.get("layout").and_then(Value::as_str) {
                if matches!(l, "auto" | "full" | "compact") {
                    self.layout_setting = l.to_string();
                }
            }
            if let Some(ac) = fl.get("admin_confirm").and_then(Value::as_bool) {
                self.admin_confirm = ac;
            }
            if let Some(ta) = fl.get("top_apps").and_then(Value::as_u64) {
                self.top_apps = (ta as usize).clamp(1, 12);
            }
            if let Some(rc) = fl.get("recent").and_then(Value::as_u64) {
                self.recent = (rc as usize).clamp(0, 20);
            }
        }
        if let Some(web) = map.get("web").and_then(Value::as_object) {
            if let Some(en) = web.get("enabled").and_then(Value::as_bool) {
                self.web_enabled = en;
            }
            if let Some(url) = web.get("url").and_then(Value::as_str) {
                if !url.is_empty() {
                    self.web_url = url.to_string();
                }
            }
            if let Some(arr) = web.get("command").and_then(Value::as_array) {
                let cmd: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                if !cmd.is_empty() {
                    self.web_command = cmd;
                }
            }
        }
    }

    pub fn memory_cap_on(&self) -> bool {
        match self.memory_cap.as_str() {
            "on" => true,
            "off" => false,
            _ => startup_profile().as_deref() == Some("low-ram"),
        }
    }

    pub fn effective_hook_values(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("memory_cap".into(), Value::String(self.memory_cap.clone()));
        out.insert(
            "flyout.layout".into(),
            Value::String(self.layout_setting.clone()),
        );
        out
    }

    pub fn write_hook_key(path: &Path, key: &str, value: Value) -> Result<(), String> {
        let mut root = config::read(path);
        match key {
            "memory_cap" => {
                root.insert("memory_cap".into(), value);
            }
            "flyout.layout" => {
                let mut fl = root
                    .get("flyout")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                fl.insert("layout".into(), value);
                root.insert("flyout".into(), Value::Object(fl));
            }
            other => return Err(format!("unknown key: {other}")),
        }
        config::atomic_write_json(path, &root).map_err(|e| e.to_string())
    }
}

pub fn startup_profile() -> Option<String> {
    let base = paths::xdg_base(XdgKind::Config);
    let p = base.join("nfua").join("startup").join("config.json");
    let raw = fs::read_to_string(p).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    v.get("profile")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub fn taskbar_geometry_file() -> PathBuf {
    if let Ok(p) = env::var("NFUA_TASKBAR_GEOMETRY_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::runtime_dir()
        .join("nfua")
        .join("taskbar")
        .join("geometry.json")
}

fn parse_rect(v: Option<&Value>) -> Option<[f64; 4]> {
    let arr = v?.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    Some([
        arr[0].as_f64()?,
        arr[1].as_f64()?,
        arr[2].as_f64()?,
        arr[3].as_f64()?,
    ])
}

pub fn read_taskbar_geometry() -> Option<TaskbarGeom> {
    let raw = fs::read_to_string(taskbar_geometry_file()).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    if v.get("version").and_then(Value::as_i64).unwrap_or(1) != 1 {
        return None;
    }
    let edge = BarEdge::parse(v.get("edge").and_then(Value::as_str)?)?;
    let rect = parse_rect(v.get("shown_rect")).or_else(|| parse_rect(v.get("rect")))?;
    let monitor = parse_rect(v.get("monitor"));
    let parts = v.get("parts").and_then(Value::as_object);
    let anchor = parts
        .and_then(|p| parse_rect(p.get("search")).or_else(|| parse_rect(p.get("start"))))
        .unwrap_or(rect);
    let scale = v
        .get("scale")
        .and_then(Value::as_f64)
        .filter(|&s| s > 0.0 && s <= 8.0)
        .unwrap_or(1.0) as f32;
    Some(TaskbarGeom {
        edge,
        scale,
        rect,
        monitor,
        anchor,
    })
}

/// Logical work area `(x, y, w, h)` after subtracting the taskbar (if present on this screen).
pub fn work_area(scr_w: i32, scr_h: i32, scale: f32, bar: Option<&TaskbarGeom>) -> [i32; 4] {
    let d = if scale > 0.0 { scale as f64 } else { 1.0 };
    let mut x = 0.0f64;
    let mut y = 0.0f64;
    let mut w = (scr_w as f64) / d;
    let mut h = (scr_h as f64) / d;

    if let Some(b) = bar {
        let bd = if b.scale > 0.0 { b.scale as f64 } else { d };
        let (ox, oy) = b.monitor.map(|m| (m[0], m[1])).unwrap_or((0.0, 0.0));
        let bl = ox + (b.rect[0] - ox) / bd;
        let bt = oy + (b.rect[1] - oy) / bd;
        let br = bl + b.rect[2] / bd;
        let bb = bt + b.rect[3] / bd;
        if !(bl >= x + w || br <= x || bt >= y + h || bb <= y) {
            match b.edge {
                BarEdge::Bottom => {
                    h = h.min(bt - y);
                }
                BarEdge::Top => {
                    let cut = (bb - y).max(0.0);
                    h -= cut;
                    y = y.max(bb);
                }
                BarEdge::Left => {
                    let cut = (br - x).max(0.0);
                    w -= cut;
                    x = x.max(br);
                }
                BarEdge::Right => {
                    w = w.min(bl - x);
                }
            }
        }
    }
    [
        x.round() as i32,
        y.round() as i32,
        (w.max(1.0)) as i32,
        (h.max(1.0)) as i32,
    ]
}

pub fn choose_layout_mode(setting: &str, work: [i32; 4]) -> LayoutMode {
    match setting {
        "full" => LayoutMode::Full,
        "compact" => LayoutMode::Compact,
        _ => {
            if work[2] < COMPACT_BELOW_W || work[3] < COMPACT_BELOW_H {
                LayoutMode::Compact
            } else {
                LayoutMode::Full
            }
        }
    }
}

/// Returns `(w, h, list_w)` in logical pixels for Compact mode.
pub fn compact_size(work: [i32; 4], full_w: i32, full_h: i32, expanded: bool) -> (i32, i32, i32) {
    let ww = work[2].max(1);
    let wh = work[3].max(1);
    let h = full_h.min(((wh as f32) * COMPACT_MAX_H_FRAC) as i32).max(1);
    let mut lw = COMPACT_W.min(ww).max(1);
    if !expanded {
        return (lw, h, lw);
    }
    let w = full_w.min(ww).max(lw);
    if w - lw < PANE_MIN_W {
        lw = (w - PANE_MIN_W).max(lw.min(240));
    }
    (w, h, lw)
}

/// Compute exact physical top-left `(x, y)` in root screen coordinates matching `placement.py`.
pub fn place_physical(
    bar: Option<&TaskbarGeom>,
    phys_w: i32,
    phys_h: i32,
    scr_w: i32,
    scr_h: i32,
) -> (i32, i32, Option<BarEdge>) {
    if let Some(b) = bar {
        let [bx, by, bw, bh] = b.rect;
        let [ax, ay, _, _] = b.anchor;
        let nw = phys_w as f64;
        let nh = phys_h as f64;
        let (mut x, mut y) = match b.edge {
            BarEdge::Bottom => (ax, by - nh),
            BarEdge::Top => (ax, by + bh),
            BarEdge::Left => (bx + bw, ay),
            BarEdge::Right => (bx - nw, ay),
        };
        let [mx, my, mw, mh] = b.monitor.unwrap_or([0.0, 0.0, scr_w as f64, scr_h as f64]);
        x = x.clamp(mx, (mx + mw - nw).max(mx));
        y = y.clamp(my, (my + mh - nh).max(my));
        return (x.round() as i32, y.round() as i32, Some(b.edge));
    }
    // No taskbar file: bottom-left of screen (exact fallback of flyout.py)
    let y = (scr_h - phys_h).max(0);
    (0, y, None)
}

/// Compute exact physical top-left `(x, y)` with an optional floating margin `gap_px`
/// (`0` preserves exact sharp Classic docking; `> 0` floats sleekly above/beside the taskbar in Modern mode).
pub fn place_physical_with_gap(
    bar: Option<&TaskbarGeom>,
    phys_w: i32,
    phys_h: i32,
    scr_w: i32,
    scr_h: i32,
    gap_px: i32,
) -> (i32, i32, Option<BarEdge>) {
    if gap_px <= 0 {
        return place_physical(bar, phys_w, phys_h, scr_w, scr_h);
    }
    let g = gap_px as f64;
    if let Some(b) = bar {
        let [bx, by, bw, bh] = b.rect;
        let [ax, ay, _, _] = b.anchor;
        let nw = phys_w as f64;
        let nh = phys_h as f64;
        let [mx, my, mw, mh] = b.monitor.unwrap_or([0.0, 0.0, scr_w as f64, scr_h as f64]);
        let (mut x, mut y) = match b.edge {
            BarEdge::Bottom => (ax.max(mx + g), by - nh - g),
            BarEdge::Top => (ax.max(mx + g), by + bh + g),
            BarEdge::Left => (bx + bw + g, ay.max(my + g)),
            BarEdge::Right => (bx - nw - g, ay.max(my + g)),
        };
        let min_x = if mw >= nw + 2.0 * g { mx + g } else { mx };
        let max_x = if mw >= nw + 2.0 * g {
            mx + mw - nw - g
        } else {
            (mx + mw - nw).max(mx)
        };
        let min_y = if mh >= nh + 2.0 * g { my + g } else { my };
        let max_y = if mh >= nh + 2.0 * g {
            my + mh - nh - g
        } else {
            (my + mh - nh).max(my)
        };
        x = x.clamp(min_x, max_x.max(min_x));
        y = y.clamp(min_y, max_y.max(min_y));
        return (x.round() as i32, y.round() as i32, Some(b.edge));
    }
    let x = gap_px.min((scr_w - phys_w).max(0));
    let y = (scr_h - phys_h - gap_px).max(0);
    (x, y, None)
}

/// Nearest screen edge for Protocol P1 `BOX x y w h`.
pub fn box_edge(rect: [i32; 4], mon: [i32; 4]) -> BarEdge {
    let cx = rect[0] as f64 + rect[2] as f64 / 2.0;
    let cy = rect[1] as f64 + rect[3] as f64 / 2.0;
    let d_bottom = (mon[1] + mon[3]) as f64 - cy;
    let d_top = cy - mon[1] as f64;
    let d_left = cx - mon[0] as f64;
    let d_right = (mon[0] + mon[2]) as f64 - cx;
    let mut best = (d_bottom, BarEdge::Bottom);
    for cand in [
        (d_top, BarEdge::Top),
        (d_left, BarEdge::Left),
        (d_right, BarEdge::Right),
    ] {
        if cand.0 < best.0 {
            best = cand;
        }
    }
    best.1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_layout_mode_auto_full_and_compact() {
        // 4K @ 200% minus 40px bottom taskbar = 1920x1040 -> Full
        assert_eq!(choose_layout_mode("auto", [0, 0, 1920, 1040]), LayoutMode::Full);
        // 1200x760 -> Compact
        assert_eq!(choose_layout_mode("auto", [0, 0, 1200, 760]), LayoutMode::Compact);
        assert_eq!(choose_layout_mode("compact", [0, 0, 1920, 1040]), LayoutMode::Compact);
        assert_eq!(choose_layout_mode("full", [0, 0, 1024, 600]), LayoutMode::Full);
    }

    #[test]
    fn test_place_bottom_taskbar_4k_200pct() {
        let bar = TaskbarGeom {
            edge: BarEdge::Bottom,
            scale: 2.0,
            rect: [0.0, 2080.0, 3840.0, 80.0],
            monitor: Some([0.0, 0.0, 3840.0, 2160.0]),
            anchor: [96.0, 2080.0, 96.0, 80.0],
        };
        let (x, y, edge) = place_physical(Some(&bar), 1580, 1292, 3840, 2160);
        assert_eq!(edge, Some(BarEdge::Bottom));
        assert_eq!(x, 96);
        assert_eq!(y, 2080 - 1292);

        // Modern floating gap (10 lpx @ 200% = 20 phys px above bottom taskbar)
        let (mx, my, medge) = place_physical_with_gap(Some(&bar), 1580, 1292, 3840, 2160, 20);
        assert_eq!(medge, Some(BarEdge::Bottom));
        assert_eq!(mx, 96);
        assert_eq!(my, 2080 - 1292 - 20);
    }
}
