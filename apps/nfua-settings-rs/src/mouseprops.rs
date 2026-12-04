//! Classic 5-tab **Mouse Properties** dialog (`nfua-settings --mouse [--tab NAME]`).
//!
//! Pure-Rust X11 (`ShmSurface` + `TextEngine` + `tiny-skia`) standalone window with its own
//! single-instance lock & IPC socket (`nfua-mouseprops`) so it opens cleanly alongside the
//! modern Settings window.
//!
//! Tabs:
//! 1. **Buttons** — primary/secondary swap + classic visual mouse diagram, double-click speed
//!    slider + interactive double-click test folder, middle-click paste toggle.
//! 2. **Pointers** — Xcursor theme discovery (`~/.local/share/icons`, `~/.icons`,
//!    `/usr/share/icons`, `/usr/share/pixmaps`), real pure-Rust `Xcur` binary bitmap parser
//!    & live preview box, scrollable Customize cursor role list, size selector, Use Default,
//!    and live theme apply (`~/.icons/default/index.theme`, `gtk-3.0/settings.ini`,
//!    `~/.Xresources`, `xrdb -merge`, `xsetroot`, session XSETTINGS).
//! 3. **Pointer Options** — pointer speed slider (1..11), Enhance pointer precision
//!    (Adaptive vs Flat libinput accel profile), plus honest X11 Snap To / Visibility groups.
//! 4. **Wheel** — `nfua-scroll` enable/disable, vertical scroll lines stepper (`1..20`),
//!    modifier one-step-per-notch toggle, and horizontal scroll note.
//! 5. **Hardware** — live table of detected pointer devices (`xinput list` with `/sys/class/input`
//!    fallback) + Device Properties summary box and Device Manager shortcut.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, PathBuilder, Pixmap,
    Point, Rect, SpreadMode, Stroke, Transform,
};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::assets::{draw_chevron_down, fill_round_rect, stroke_round_rect};
use crate::backends;
use crate::sys_backends::{self, MOUSE_NOTCHES, PROFILE_PROP, SPEED_PROP};

pub const MP_APP_ID: &str = "nfua-mouseprops";
pub const MP_WIN_W: i32 = 436;
pub const MP_WIN_H: i32 = 504;

pub const DCLICK_MIN: i64 = 200;
pub const DCLICK_MAX: i64 = 900;
pub const WHEEL_MIN: i64 = 1;
pub const WHEEL_MAX: i64 = 20;
pub const CURSOR_SIZE_MIN: u32 = 8;
pub const CURSOR_SIZE_MAX: u32 = 256;
pub const STANDARD_CURSOR_SIZES: &[u32] = &[24, 32, 36, 48, 64];

const XK_TAB: u32 = 0xff09;
const XK_RETURN: u32 = 0xff0d;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_LEFT: u32 = 0xff51;
const XK_UP: u32 = 0xff52;
const XK_RIGHT: u32 = 0xff53;
const XK_DOWN: u32 = 0xff54;

/// Xcursor image chunk type (`0xfffd0002`).
pub const XCUR_IMAGE_TYPE: u32 = 0xfffd_0002;

/// Primary arrow cursor filenames tried in order.
pub const ARROW_NAMES: &[&str] = &["default", "left_ptr", "arrow"];

/// Classic cursor roles shown in the Pointers > Customize list.
pub const CURSOR_ROLES: &[(&str, &[&str])] = &[
    ("Normal Select", ARROW_NAMES),
    ("Help Select", &["help", "question_arrow", "left_ptr_help", "whats_this"]),
    ("Working in Background", &["progress", "left_ptr_watch", "half-busy"]),
    ("Busy", &["wait", "watch"]),
    ("Precision Select", &["crosshair", "cross", "tcross"]),
    ("Text Select", &["text", "xterm", "ibeam"]),
    ("Handwriting", &["pencil", "draft"]),
    ("Unavailable", &["not-allowed", "crossed_circle", "forbidden", "circle", "no-drop"]),
    ("Vertical Resize", &["ns-resize", "size_ver", "sb_v_double_arrow", "v_double_arrow", "row-resize"]),
    ("Horizontal Resize", &["ew-resize", "size_hor", "sb_h_double_arrow", "h_double_arrow", "col-resize"]),
    ("Diagonal Resize 1", &["nwse-resize", "size_fdiag", "bd_double_arrow", "top_left_corner"]),
    ("Diagonal Resize 2", &["nesw-resize", "size_bdiag", "fd_double_arrow", "top_right_corner"]),
    ("Move", &["move", "fleur", "all-scroll", "size_all"]),
    ("Alternate Select", &["up-arrow", "center_ptr", "sb_up_arrow"]),
    ("Link Select", &["pointer", "hand2", "hand1", "pointing_hand"]),
];

static MP_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_mp_sig(_: libc::c_int) {
    MP_STOP.store(true, Ordering::SeqCst);
}

fn install_mp_signals() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_mp_sig as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_mp_sig as *const () as usize as libc::sighandler_t,
        );
    }
}

// ---------------------------------------------------------------------------
// Tabs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseTab {
    Buttons,
    Pointers,
    Options,
    Wheel,
    Hardware,
}

impl MouseTab {
    pub const ALL: [MouseTab; 5] = [
        MouseTab::Buttons,
        MouseTab::Pointers,
        MouseTab::Options,
        MouseTab::Wheel,
        MouseTab::Hardware,
    ];

    pub fn id(self) -> &'static str {
        match self {
            MouseTab::Buttons => "buttons",
            MouseTab::Pointers => "pointers",
            MouseTab::Options => "options",
            MouseTab::Wheel => "wheel",
            MouseTab::Hardware => "hardware",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            MouseTab::Buttons => "Buttons",
            MouseTab::Pointers => "Pointers",
            MouseTab::Options => "Pointer Options",
            MouseTab::Wheel => "Wheel",
            MouseTab::Hardware => "Hardware",
        }
    }

    pub fn index(self) -> usize {
        match self {
            MouseTab::Buttons => 0,
            MouseTab::Pointers => 1,
            MouseTab::Options => 2,
            MouseTab::Wheel => 3,
            MouseTab::Hardware => 4,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "buttons" | "button" => Some(MouseTab::Buttons),
            "pointers" | "pointer" | "cursor" | "cursors" => Some(MouseTab::Pointers),
            "options" | "pointer-options" | "pointeroptions" | "motion" | "speed" => {
                Some(MouseTab::Options)
            }
            "wheel" | "scroll" => Some(MouseTab::Wheel),
            "hardware" | "devices" => Some(MouseTab::Hardware),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust Xcursor (`Xcur`) Binary Parser & Theme Discovery
// ---------------------------------------------------------------------------

/// Decoded single frame from an Xcursor (`Xcur`) file.
///
/// `bgra_premul` stores little-endian premultiplied ARGB32 (`[B, G, R, A]` per pixel),
/// matching both the on-disk Xcursor pixel format and `ShmSurface`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XcursorImage {
    pub nominal_size: u32,
    pub width: u32,
    pub height: u32,
    pub xhot: u32,
    pub yhot: u32,
    pub bgra_premul: Vec<u8>,
}

impl XcursorImage {
    /// Convert premultiplied BGRA pixels to straight RGBA (`[R, G, B, A]`) bytes.
    pub fn to_rgba_unpremul(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bgra_premul.len());
        for px in self.bgra_premul.chunks_exact(4) {
            let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
            if a == 0 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else if a == 255 {
                out.extend_from_slice(&[r, g, b, 255]);
            } else {
                let a32 = a as u32;
                let ur = (((r as u32) * 255 + a32 / 2) / a32).min(255) as u8;
                let ug = (((g as u32) * 255 + a32 / 2) / a32).min(255) as u8;
                let ub = (((b as u32) * 255 + a32 / 2) / a32).min(255) as u8;
                out.extend_from_slice(&[ur, ug, ub, a]);
            }
        }
        out
    }
}

#[inline]
fn read_u32_le(data: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// Parse the Xcursor table of contents, returning `(nominal_size, file_position)` pairs
/// for every image chunk (`0xfffd0002`).
pub fn parse_xcursor_toc(data: &[u8]) -> Vec<(u32, u32)> {
    if data.len() < 16 || &data[0..4] != b"Xcur" {
        return Vec::new();
    }
    let Some(header_size) = read_u32_le(data, 4) else {
        return Vec::new();
    };
    let Some(ntoc) = read_u32_le(data, 12) else {
        return Vec::new();
    };
    let hs = header_size as usize;
    let count = (ntoc as usize).min(4096);
    let mut out = Vec::new();
    for i in 0..count {
        let Some(off) = hs.checked_add(12 * i) else {
            break;
        };
        if off + 12 > data.len() {
            break;
        }
        let Some(chunk_type) = read_u32_le(data, off) else {
            break;
        };
        let Some(subtype) = read_u32_le(data, off + 4) else {
            break;
        };
        let Some(pos) = read_u32_le(data, off + 8) else {
            break;
        };
        if chunk_type == XCUR_IMAGE_TYPE {
            out.push((subtype, pos));
        }
    }
    out
}

/// Return sorted unique nominal sizes stored in an `Xcur` buffer.
pub fn parse_xcursor_sizes(data: &[u8]) -> Vec<u32> {
    let mut sizes: Vec<u32> = parse_xcursor_toc(data)
        .into_iter()
        .map(|(s, _)| s)
        .filter(|&s| s > 0)
        .collect();
    sizes.sort_unstable();
    sizes.dedup();
    sizes
}

/// Decode the first image chunk whose nominal size is closest to `target_size`.
pub fn parse_xcursor_image(data: &[u8], target_size: u32) -> Option<XcursorImage> {
    let toc = parse_xcursor_toc(data);
    if toc.is_empty() {
        return None;
    }
    let best_size = toc
        .iter()
        .map(|&(s, _)| s)
        .min_by_key(|&s| (s.abs_diff(target_size), Reverse(s)))?;
    let pos = toc.iter().find(|&&(s, _)| s == best_size)?.1 as usize;
    if pos.checked_add(36)? > data.len() {
        return None;
    }
    let width = read_u32_le(data, pos + 16)?;
    let height = read_u32_le(data, pos + 20)?;
    let xhot = read_u32_le(data, pos + 24)?;
    let yhot = read_u32_le(data, pos + 28)?;
    if width == 0 || height == 0 || width > 1024 || height > 1024 {
        return None;
    }
    let pixel_bytes = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    let pix_start = pos.checked_add(36)?;
    let pix_end = pix_start.checked_add(pixel_bytes)?;
    if pix_end > data.len() {
        return None;
    }
    Some(XcursorImage {
        nominal_size: best_size,
        width,
        height,
        xhot,
        yhot,
        bgra_premul: data[pix_start..pix_end].to_vec(),
    })
}

fn read_xcursor_file(path: &Path) -> Vec<u8> {
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    let Ok(meta) = fs::metadata(path) else {
        return Vec::new();
    };
    if meta.len() > MAX_BYTES {
        return Vec::new();
    }
    fs::read(path).unwrap_or_default()
}

/// Load a decoded cursor bitmap from disk at the size nearest to `target_size`.
pub fn load_xcursor_file(path: &Path, target_size: u32) -> Option<XcursorImage> {
    let data = read_xcursor_file(path);
    parse_xcursor_image(&data, target_size)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorThemeInfo {
    pub name: String,
    pub display_name: String,
    pub inherits: Vec<String>,
}

/// Standard libXcursor search directories (honouring `XDG_DATA_HOME`, `HOME`, and
/// `NFUA_SETTINGS_ROOT` for sandboxed tests).
pub fn icon_search_dirs() -> Vec<PathBuf> {
    let home = paths::home_dir();
    let data = paths::xdg_base(XdgKind::Data);
    let root = env::var("NFUA_SETTINGS_ROOT").unwrap_or_default();
    let sys_icons = if root.is_empty() {
        PathBuf::from("/usr/share/icons")
    } else {
        PathBuf::from(format!("{root}/usr/share/icons"))
    };
    let sys_pix = if root.is_empty() {
        PathBuf::from("/usr/share/pixmaps")
    } else {
        PathBuf::from(format!("{root}/usr/share/pixmaps"))
    };
    vec![data.join("icons"), home.join(".icons"), sys_icons, sys_pix]
}

fn theme_dirs_in(dirs: &[PathBuf], name: &str) -> Vec<PathBuf> {
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        return Vec::new();
    }
    dirs.iter()
        .map(|d| d.join(name))
        .filter(|p| p.is_dir())
        .collect()
}

fn parse_theme_index_in(dirs: &[PathBuf], name: &str) -> (String, Vec<String>) {
    let mut shown = String::new();
    let mut inherits = Vec::new();
    for d in theme_dirs_in(dirs, name) {
        for fname in ["index.theme", "cursor.theme"] {
            let Ok(text) = fs::read_to_string(d.join(fname)) else {
                continue;
            };
            let mut in_section = false;
            for line in text.lines() {
                let tr = line.trim();
                if tr.is_empty() || tr.starts_with('#') || tr.starts_with(';') {
                    continue;
                }
                if tr.starts_with('[') && tr.ends_with(']') {
                    in_section = tr == "[Icon Theme]";
                    continue;
                }
                if !in_section {
                    continue;
                }
                if let Some((k, v)) = tr.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    if k == "Name" && shown.is_empty() && !v.is_empty() {
                        shown = v.to_string();
                    } else if k == "Inherits" && inherits.is_empty() {
                        for part in v.split(',') {
                            let p = part.trim();
                            if !p.is_empty() {
                                inherits.push(p.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    (shown, inherits)
}

/// Resolve a theme and its transitive `Inherits` chain (BFS, cycle-safe, capped at 12).
pub fn theme_chain_in(dirs: &[PathBuf], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(name.to_string());
    while let Some(cur) = queue.pop_front() {
        if out.len() >= 12 {
            break;
        }
        if cur.is_empty() || out.contains(&cur) {
            continue;
        }
        let (_, inh) = parse_theme_index_in(dirs, &cur);
        out.push(cur);
        for parent in inh {
            if !out.contains(&parent) {
                queue.push_back(parent);
            }
        }
    }
    out
}

fn has_own_arrow_in(dirs: &[PathBuf], name: &str) -> bool {
    for d in theme_dirs_in(dirs, name) {
        let cdir = d.join("cursors");
        if ARROW_NAMES.iter().any(|an| cdir.join(an).is_file()) {
            return true;
        }
    }
    false
}

/// Discover all installed Xcursor themes under `dirs`, sorted case-insensitively by display name.
pub fn discover_themes_in(dirs: &[PathBuf]) -> Vec<CursorThemeInfo> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut themes = Vec::new();
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else {
            continue;
        };
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        for name in names {
            if name == "default" || name.starts_with('.') || seen.contains(&name) {
                continue;
            }
            if !has_own_arrow_in(dirs, &name) {
                continue;
            }
            seen.insert(name.clone());
            let (shown, inherits) = parse_theme_index_in(dirs, &name);
            let display_name = if shown.is_empty() { name.clone() } else { shown };
            themes.push(CursorThemeInfo {
                name,
                display_name,
                inherits,
            });
        }
    }
    themes.sort_by(|a, b| {
        a.display_name
            .to_ascii_lowercase()
            .cmp(&b.display_name.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    themes
}

pub fn discover_themes() -> Vec<CursorThemeInfo> {
    discover_themes_in(&icon_search_dirs())
}

/// Find the first cursor file matching any of `names` along `theme`'s inheritance chain.
pub fn find_cursor_file_in(dirs: &[PathBuf], theme: &str, names: &[&str]) -> Option<PathBuf> {
    for t in theme_chain_in(dirs, theme) {
        for d in theme_dirs_in(dirs, &t) {
            let cdir = d.join("cursors");
            for n in names {
                let p = cdir.join(n);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Nominal sizes present in a theme's primary arrow cursor file.
pub fn theme_sizes_in(dirs: &[PathBuf], theme: &str) -> Vec<u32> {
    let Some(p) = find_cursor_file_in(dirs, theme, ARROW_NAMES) else {
        return Vec::new();
    };
    parse_xcursor_sizes(&read_xcursor_file(&p))
}

/// Selectable cursor sizes for the Size dropdown: merges theme sizes, standard sizes, and `current`.
pub fn available_sizes_for(dirs: &[PathBuf], theme: &str, current: u32) -> Vec<u32> {
    let mut set: Vec<u32> = theme_sizes_in(dirs, theme);
    set.extend_from_slice(STANDARD_CURSOR_SIZES);
    if (CURSOR_SIZE_MIN..=CURSOR_SIZE_MAX).contains(&current) {
        set.push(current);
    }
    set.sort_unstable();
    set.dedup();
    set
}

#[derive(Debug, Clone)]
pub struct RolePreview {
    pub role: &'static str,
    pub file: Option<PathBuf>,
    pub image: Option<XcursorImage>,
}

/// Load decoded preview bitmaps for every classic role in `CURSOR_ROLES`.
pub fn load_role_previews_in(dirs: &[PathBuf], theme: &str, size: u32) -> Vec<RolePreview> {
    CURSOR_ROLES
        .iter()
        .map(|&(role, names)| {
            let file = find_cursor_file_in(dirs, theme, names);
            let image = file.as_deref().and_then(|p| load_xcursor_file(p, size));
            RolePreview { role, file, image }
        })
        .collect()
}

pub fn load_role_previews(theme: &str, size: u32) -> Vec<RolePreview> {
    load_role_previews_in(&icon_search_dirs(), theme, size)
}

// ---------------------------------------------------------------------------
// Hardware Pointer Device Discovery (`xinput` + `/sys/class/input` fallback)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerDeviceInfo {
    pub id: String,
    pub name: String,
    pub dev_type: String,
    pub status: String,
    pub node: String,
    pub is_mouse: bool,
    pub props_summary: String,
}

pub fn discover_pointer_devices() -> Vec<PointerDeviceInfo> {
    let xdevs = sys_backends::list_xinput_pointers();
    if !xdevs.is_empty() {
        return xdevs
            .into_iter()
            .map(|d| {
                let is_mouse = d.props.contains_key(SPEED_PROP);
                let node = d
                    .props
                    .get("Device Node")
                    .map(|s| s.trim_matches('"').to_string())
                    .unwrap_or_else(|| "unknown".into());
                let dev_type = if d.floating {
                    "Floating pointer".into()
                } else if is_mouse {
                    "Mouse (libinput)".into()
                } else {
                    "Pointing device".into()
                };
                let status = if d.floating {
                    "Disabled".into()
                } else {
                    "Working".into()
                };
                let mut parts = Vec::new();
                if let Some(spd) = d.props.get(SPEED_PROP) {
                    let v = spd
                        .split_whitespace()
                        .next()
                        .and_then(|t| t.parse::<f64>().ok())
                        .unwrap_or(0.0);
                    parts.push(format!("Speed: {v:+.2}"));
                }
                if let Some(prof) = d.props.get(PROFILE_PROP) {
                    let adaptive = prof.replace(' ', "").starts_with("1,");
                    parts.push(format!(
                        "Profile: {}",
                        if adaptive { "Adaptive" } else { "Flat" }
                    ));
                }
                if let Some(lh) = d.props.get(sys_backends::LEFT_PROP) {
                    parts.push(format!(
                        "Left-handed: {}",
                        if lh.trim() == "1" { "Yes" } else { "No" }
                    ));
                }
                let props_summary = if parts.is_empty() {
                    format!("XInput ID {} · Standard pointer", d.id)
                } else {
                    parts.join(" · ")
                };
                PointerDeviceInfo {
                    id: d.id,
                    name: d.name,
                    dev_type,
                    status,
                    node,
                    is_mouse,
                    props_summary,
                }
            })
            .collect();
    }

    // Fallback: scan /sys/class/input/mouse* when xinput has no live devices
    let root = env::var("NFUA_SETTINGS_ROOT").unwrap_or_default();
    let input_dir = if root.is_empty() {
        PathBuf::from("/sys/class/input")
    } else {
        PathBuf::from(format!("{root}/sys/class/input"))
    };
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(&input_dir) else {
        return out;
    };
    let mut entries: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("mouse") && n != "mice")
        .collect();
    entries.sort();
    for entry in entries {
        let name = fs::read_to_string(input_dir.join(&entry).join("device/name"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| format!("Input {entry}"));
        out.push(PointerDeviceInfo {
            id: entry.clone(),
            name,
            dev_type: "Mouse (evdev)".into(),
            status: "Working".into(),
            node: format!("/dev/input/{entry}"),
            is_mouse: true,
            props_summary: "Kernel input device (/sys/class/input)".into(),
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Config Files & System Apply Layer (sandbox / automation safe!)
// ---------------------------------------------------------------------------

/// True whenever mutating the live desktop is forbidden (automation or test sandbox).
pub fn is_apply_blocked() -> bool {
    paths::in_automation() || backends::is_sandboxed()
}

/// Target paths written when applying a cursor theme and size.
#[derive(Debug, Clone)]
pub struct CursorPaths {
    pub default_index_theme: PathBuf,
    pub gtk3_settings: PathBuf,
    pub gtk4_settings: PathBuf,
    pub gtk2_rc: PathBuf,
    pub xresources: PathBuf,
    pub xsessionrc: PathBuf,
    pub session_config: PathBuf,
}

impl CursorPaths {
    pub fn for_user() -> Self {
        let home = paths::home_dir();
        let cfg = paths::xdg_base(XdgKind::Config);
        Self {
            default_index_theme: home.join(".icons/default/index.theme"),
            gtk3_settings: cfg.join("gtk-3.0/settings.ini"),
            gtk4_settings: cfg.join("gtk-4.0/settings.ini"),
            gtk2_rc: home.join(".gtkrc-2.0"),
            xresources: home.join(".Xresources"),
            xsessionrc: home.join(".xsessionrc"),
            session_config: backends::app_cfg_path("session", "config.json"),
        }
    }
}

fn atomic_write_text(path: &Path, content: &str) -> Result<(), String> {
    if let Some(par) = path.parent() {
        fs::create_dir_all(par).map_err(|e| format!("{}: {e}", par.display()))?;
    }
    let tmp = path.with_extension("nfua.tmp");
    fs::write(&tmp, content).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

/// Update `~/.icons/default/index.theme` to inherit `theme`.
pub fn update_default_index_theme(path: &Path, theme: &str) -> Result<(), String> {
    let old = fs::read_to_string(path).unwrap_or_default();
    let new = if old.lines().any(|l| {
        l.trim_start()
            .strip_prefix("Inherits")
            .is_some_and(|r| r.trim_start().starts_with('='))
    }) {
        let mut lines: Vec<String> = old.lines().map(str::to_string).collect();
        for l in &mut lines {
            if l.trim_start()
                .strip_prefix("Inherits")
                .is_some_and(|r| r.trim_start().starts_with('='))
            {
                *l = format!("Inherits={theme}");
            }
        }
        let mut out = lines.join("\n");
        out.push('\n');
        out
    } else if old.contains("[Icon Theme]") {
        old.replacen("[Icon Theme]", &format!("[Icon Theme]\nInherits={theme}"), 1)
    } else {
        format!(
            "[Icon Theme]\nName=Default\nComment=Default cursor theme (set by Mouse Properties)\nInherits={theme}\n"
        )
    };
    if new != old {
        atomic_write_text(path, &new)?;
    }
    Ok(())
}

/// Update `Xcursor.theme` and `Xcursor.size` entries in an `~/.Xresources` file.
pub fn update_xresources_cursor(path: &Path, theme: &str, size: u32) -> Result<(), String> {
    let old = fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = old.lines().map(str::to_string).collect();
    let mut saw_theme = false;
    let mut saw_size = false;
    for l in &mut lines {
        let tr = l.trim();
        if let Some((k, _)) = tr.split_once(':') {
            let kt = k.trim();
            if kt == "Xcursor.theme" {
                *l = format!("Xcursor.theme: {theme}");
                saw_theme = true;
            } else if kt == "Xcursor.size" {
                *l = format!("Xcursor.size: {size}");
                saw_size = true;
            }
        }
    }
    if !saw_theme {
        lines.push(format!("Xcursor.theme: {theme}"));
    }
    if !saw_size {
        lines.push(format!("Xcursor.size: {size}"));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    if out != old {
        atomic_write_text(path, &out)?;
    }
    Ok(())
}

fn update_gtk2_cursor(path: &Path, theme: &str, size: u32) -> Result<(), String> {
    let Ok(old) = fs::read_to_string(path) else {
        return Ok(());
    };
    let mut lines: Vec<String> = old.lines().map(str::to_string).collect();
    let mut changed = false;
    for l in &mut lines {
        let tr = l.trim();
        if tr.starts_with("gtk-cursor-theme-name") && tr.contains('=') {
            *l = format!("gtk-cursor-theme-name=\"{theme}\"");
            changed = true;
        } else if tr.starts_with("gtk-cursor-theme-size") && tr.contains('=') {
            *l = format!("gtk-cursor-theme-size={size}");
            changed = true;
        }
    }
    if changed {
        let mut out = lines.join("\n");
        out.push('\n');
        atomic_write_text(path, &out)?;
    }
    Ok(())
}

fn update_xsessionrc_cursor(path: &Path, theme: &str, size: u32) -> Result<(), String> {
    let Ok(old) = fs::read_to_string(path) else {
        return Ok(());
    };
    let safe_theme = shell_quote_simple(theme);
    let mut lines: Vec<String> = old.lines().map(str::to_string).collect();
    let mut changed = false;
    for l in &mut lines {
        if let Some(pos) = l.find("XCURSOR_THEME=") {
            let prefix = &l[..pos + "XCURSOR_THEME=".len()];
            let rest = &l[pos + "XCURSOR_THEME=".len()..];
            let tail = rest
                .find(|c: char| c == ';' || c == '\n')
                .map(|i| &rest[i..])
                .unwrap_or("");
            *l = format!("{prefix}{safe_theme}{tail}");
            changed = true;
        }
        if let Some(pos) = l.find("XCURSOR_SIZE=") {
            let prefix = &l[..pos + "XCURSOR_SIZE=".len()];
            let rest = &l[pos + "XCURSOR_SIZE=".len()..];
            let digit_end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            let tail = &rest[digit_end..];
            *l = format!("{prefix}{size}{tail}");
            changed = true;
        }
    }
    if changed {
        let mut out = lines.join("\n");
        out.push('\n');
        atomic_write_text(path, &out)?;
    }
    Ok(())
}

fn shell_quote_simple(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// Write cursor theme & size configuration files to `cp`.
/// Separated from live X11 commands so unit tests can exercise all file writers in a temp dir.
pub fn apply_cursor_theme_files(cp: &CursorPaths, theme: &str, size: u32) -> Result<(), String> {
    if theme.trim().is_empty() {
        return Err("cursor theme name cannot be empty".into());
    }
    if !(CURSOR_SIZE_MIN..=CURSOR_SIZE_MAX).contains(&size) {
        return Err(format!(
            "cursor size must be between {CURSOR_SIZE_MIN} and {CURSOR_SIZE_MAX}"
        ));
    }
    update_default_index_theme(&cp.default_index_theme, theme)?;
    sys_backends::update_ini_key(&cp.gtk3_settings, "Settings", "gtk-cursor-theme-name", theme)?;
    sys_backends::update_ini_key(
        &cp.gtk3_settings,
        "Settings",
        "gtk-cursor-theme-size",
        &size.to_string(),
    )?;
    if cp.gtk4_settings.is_file() {
        let _ = sys_backends::update_ini_key(
            &cp.gtk4_settings,
            "Settings",
            "gtk-cursor-theme-name",
            theme,
        );
        let _ = sys_backends::update_ini_key(
            &cp.gtk4_settings,
            "Settings",
            "gtk-cursor-theme-size",
            &size.to_string(),
        );
    }
    let _ = update_gtk2_cursor(&cp.gtk2_rc, theme, size);
    update_xresources_cursor(&cp.xresources, theme, size)?;
    let _ = update_xsessionrc_cursor(&cp.xsessionrc, theme, size);

    // Notify nfua-sessiond (watches ~/.config/nfua/session/config.json and publishes XSETTINGS + xrdb)
    let mut changes = Map::new();
    changes.insert("cursor_theme".into(), json!(theme));
    changes.insert("cursor_size".into(), json!(size));
    config::merge_write(&cp.session_config, &changes, &[], false).map_err(|e| e.to_string())?;
    Ok(())
}

fn read_default_index_theme(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let tr = line.trim();
        if let Some((k, v)) = tr.split_once('=') {
            if k.trim() == "Inherits" {
                let first = v.split(',').next().unwrap_or("").trim();
                if !first.is_empty() {
                    return Some(first.to_string());
                }
            }
        }
    }
    None
}

fn read_gtk_ini_cursor(path: &Path) -> (Option<String>, Option<u32>) {
    let Ok(text) = fs::read_to_string(path) else {
        return (None, None);
    };
    let mut theme = None;
    let mut size = None;
    for line in text.lines() {
        let tr = line.trim();
        if let Some((k, v)) = tr.split_once('=') {
            let kt = k.trim();
            let vt = v.trim().trim_matches('"');
            if kt == "gtk-cursor-theme-name" && !vt.is_empty() {
                theme = Some(vt.to_string());
            } else if kt == "gtk-cursor-theme-size" {
                size = vt.parse::<u32>().ok().filter(|&s| s > 0);
            }
        }
    }
    (theme, size)
}

fn read_xresources_cursor(path: &Path) -> (Option<String>, Option<u32>) {
    let Ok(text) = fs::read_to_string(path) else {
        return (None, None);
    };
    let mut theme = None;
    let mut size = None;
    for line in text.lines() {
        let tr = line.trim();
        if tr.starts_with('!') {
            continue;
        }
        if let Some((k, v)) = tr.split_once(':') {
            let kt = k.trim();
            let vt = v.trim();
            if kt == "Xcursor.theme" && !vt.is_empty() {
                theme = Some(vt.to_string());
            } else if kt == "Xcursor.size" {
                size = vt.parse::<u32>().ok().filter(|&s| s > 0);
            }
        }
    }
    (theme, size)
}

fn read_qt6ct_double_click(path: &Path) -> Option<i64> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == "double_click_interval" {
                if let Ok(ms) = v.trim().parse::<i64>() {
                    return Some(ms.clamp(DCLICK_MIN, DCLICK_MAX));
                }
            }
        }
    }
    None
}

fn update_qt6ct_double_click(path: &Path, ms: i64) -> Result<(), String> {
    let Ok(old) = fs::read_to_string(path) else {
        return Ok(());
    };
    let mut lines: Vec<String> = old.lines().map(str::to_string).collect();
    let mut changed = false;
    for l in &mut lines {
        if let Some((k, _)) = l.split_once('=') {
            if k.trim() == "double_click_interval" {
                *l = format!("double_click_interval={ms}");
                changed = true;
            }
        }
    }
    if changed {
        let mut out = lines.join("\n");
        out.push('\n');
        atomic_write_text(path, &out)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// State Model, Dirty Tracking, Apply & Cancel
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MousePropsValues {
    pub left_handed: bool,
    pub double_click_ms: i64,
    pub middle_paste: bool,
    pub cursor_theme: String,
    pub cursor_size: u32,
    pub speed_notch: i64,
    pub adaptive_profile: bool,
    pub find_cursor: bool,
    pub scroll_enabled: bool,
    pub scroll_lines: i64,
    pub scroll_modifier_once: bool,
}

impl Default for MousePropsValues {
    fn default() -> Self {
        Self {
            left_handed: false,
            double_click_ms: 400,
            middle_paste: false,
            cursor_theme: String::new(),
            cursor_size: 24,
            speed_notch: 6,
            adaptive_profile: false,
            find_cursor: false,
            scroll_enabled: true,
            scroll_lines: 3,
            scroll_modifier_once: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MousePropsCapabilities {
    pub pointer_ok: bool,
    pub pointer_note: String,
    pub find_cursor_ok: bool,
    pub find_cursor_note: String,
    pub scroll_ok: bool,
    pub scroll_status: String,
    pub devmgr_available: bool,
}

impl Default for MousePropsCapabilities {
    fn default() -> Self {
        Self {
            pointer_ok: true,
            pointer_note: String::new(),
            find_cursor_ok: false,
            find_cursor_note: "Requires xfce4-find-cursor under an Xfce session.".into(),
            scroll_ok: false,
            scroll_status: "nfua-scroll is not installed".into(),
            devmgr_available: false,
        }
    }
}

/// Interactive double-click test folder timing state (tested live against current slider ms).
#[derive(Debug, Clone, Default)]
pub struct TestFolderState {
    pub open: bool,
    pub toggles: u32,
    last_press_ms: Option<u64>,
}

impl TestFolderState {
    /// Record a left-button press at `timestamp_ms` against the chosen `interval_ms`.
    /// Returns `true` if this click completed a double-click and toggled the folder.
    pub fn on_press(&mut self, timestamp_ms: u64, interval_ms: i64) -> bool {
        let limit = interval_ms.clamp(DCLICK_MIN, DCLICK_MAX) as u64;
        if let Some(prev) = self.last_press_ms {
            if timestamp_ms >= prev && timestamp_ms - prev <= limit {
                self.open = !self.open;
                self.toggles += 1;
                self.last_press_ms = None;
                return true;
            }
        }
        self.last_press_ms = Some(timestamp_ms);
        false
    }
}

pub struct MousePropsModel {
    pub applied: MousePropsValues,
    pub draft: MousePropsValues,
    pub caps: MousePropsCapabilities,
    pub themes: Vec<CursorThemeInfo>,
    pub sizes: Vec<u32>,
    pub roles: Vec<RolePreview>,
    pub devices: Vec<PointerDeviceInfo>,
    pub search_dirs: Vec<PathBuf>,
}

impl MousePropsModel {
    /// Load live system state, discovered Xcursor themes, cursor role bitmaps, and devices.
    pub fn load_live() -> Self {
        let dirs = icon_search_dirs();
        let themes = discover_themes_in(&dirs);
        let ms = sys_backends::load_mouse_state();
        let devices = discover_pointer_devices();
        let cp = CursorPaths::for_user();
        let session_map = config::read(&cp.session_config);

        // Double-click time
        let double_click_ms = if sys_backends::xfconf_in_use() {
            sys_backends::xfconf_get("xsettings", "/Net/DoubleClickTime")
                .and_then(|s| s.parse::<i64>().ok())
        } else {
            session_map
                .get("xsettings_extra")
                .and_then(|x| x.get("Net/DoubleClickTime"))
                .and_then(Value::as_i64)
        }
        .or_else(|| read_qt6ct_double_click(&paths::xdg_base(XdgKind::Config).join("qt6ct/qt6ct.conf")))
        .unwrap_or(400)
        .clamp(DCLICK_MIN, DCLICK_MAX);

        // FindCursor (Ctrl pointer ping)
        let xf_active = sys_backends::xfconf_in_use();
        let has_find_tool = sys_backends::has_tool("xfce4-find-cursor");
        let find_cursor = if xf_active {
            sys_backends::xfconf_get_bool("accessibility", "/FindCursor", false)
        } else {
            false
        };
        let find_cursor_ok = xf_active && has_find_tool;
        let find_cursor_note = if find_cursor_ok {
            String::new()
        } else if !xf_active {
            "Not available in this session (requires Xfce accessibility daemon).".into()
        } else {
            "xfce4-find-cursor is not installed.".into()
        };

        // Cursor theme & size discovery chain
        let (gtk_theme, gtk_size) = read_gtk_ini_cursor(&cp.gtk3_settings);
        let (xr_theme, xr_size) = read_xresources_cursor(&cp.xresources);
        let sess_theme = session_map
            .get("cursor_theme")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let sess_size = session_map
            .get("cursor_size")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&s| s > 0);
        let xf_theme = if xf_active {
            sys_backends::xfconf_get("xsettings", "/Gtk/CursorThemeName")
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let xf_size = if xf_active {
            sys_backends::xfconf_get("xsettings", "/Gtk/CursorThemeSize")
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&s| s > 0)
        } else {
            None
        };

        let cursor_theme = xf_theme
            .or(sess_theme)
            .or_else(|| read_default_index_theme(&cp.default_index_theme))
            .or(gtk_theme)
            .or(xr_theme)
            .or_else(|| env::var("XCURSOR_THEME").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| pick_default_theme(&themes));

        let cursor_size = xf_size
            .or(sess_size)
            .or(gtk_size)
            .or(xr_size)
            .or_else(|| {
                env::var("XCURSOR_SIZE")
                    .ok()
                    .and_then(|s| s.parse::<u32>().ok())
                    .filter(|&n| n > 0)
            })
            .unwrap_or(24)
            .clamp(CURSOR_SIZE_MIN, CURSOR_SIZE_MAX);

        let applied = MousePropsValues {
            left_handed: ms.left_handed,
            double_click_ms,
            middle_paste: ms.middle_paste,
            cursor_theme: cursor_theme.clone(),
            cursor_size,
            speed_notch: ms.notch.clamp(1, MOUSE_NOTCHES),
            adaptive_profile: ms.adaptive_profile,
            find_cursor,
            scroll_enabled: ms.scroll_enabled,
            scroll_lines: ms.scroll_lines.clamp(WHEEL_MIN, WHEEL_MAX),
            scroll_modifier_once: ms.scroll_modifier_once,
        };

        let pointer_ok = ms.mouse_count > 0 || sys_backends::has_tool("xinput");
        let pointer_note = if ms.mouse_count == 0 {
            "No libinput mouse detected; settings will be saved for the next connected mouse."
                .into()
        } else {
            String::new()
        };

        let caps = MousePropsCapabilities {
            pointer_ok,
            pointer_note,
            find_cursor_ok,
            find_cursor_note,
            scroll_ok: ms.scroll_available,
            scroll_status: ms.scroll_status,
            devmgr_available: sys_backends::has_tool("nfua-devmgr"),
        };

        let sizes = available_sizes_for(&dirs, &cursor_theme, cursor_size);
        let roles = load_role_previews_in(&dirs, &cursor_theme, cursor_size);
        let draft = applied.clone();

        Self {
            applied,
            draft,
            caps,
            themes,
            sizes,
            roles,
            devices,
            search_dirs: dirs,
        }
    }

    /// Construct an isolated model for unit tests without touching the host system.
    #[cfg(test)]
    pub fn from_parts(
        values: MousePropsValues,
        dirs: Vec<PathBuf>,
        devices: Vec<PointerDeviceInfo>,
    ) -> Self {
        let themes = discover_themes_in(&dirs);
        let sizes = available_sizes_for(&dirs, &values.cursor_theme, values.cursor_size);
        let roles = load_role_previews_in(&dirs, &values.cursor_theme, values.cursor_size);
        Self {
            applied: values.clone(),
            draft: values,
            caps: MousePropsCapabilities {
                pointer_ok: true,
                pointer_note: String::new(),
                find_cursor_ok: false,
                find_cursor_note: String::new(),
                scroll_ok: true,
                scroll_status: "Helper running · 3 lines/notch · driver patched".into(),
                devmgr_available: false,
            },
            themes,
            sizes,
            roles,
            devices,
            search_dirs: dirs,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.draft != self.applied
    }

    /// Return the list of logical setting keys that differ between `applied` and `draft`.
    pub fn diff_keys(&self) -> Vec<&'static str> {
        let mut keys = Vec::new();
        if self.draft.left_handed != self.applied.left_handed {
            keys.push("left_handed");
        }
        if self.draft.double_click_ms != self.applied.double_click_ms {
            keys.push("double_click_ms");
        }
        if self.draft.middle_paste != self.applied.middle_paste {
            keys.push("middle_paste");
        }
        if self.draft.cursor_theme != self.applied.cursor_theme {
            keys.push("cursor_theme");
        }
        if self.draft.cursor_size != self.applied.cursor_size {
            keys.push("cursor_size");
        }
        if self.draft.speed_notch != self.applied.speed_notch {
            keys.push("speed_notch");
        }
        if self.draft.adaptive_profile != self.applied.adaptive_profile {
            keys.push("adaptive_profile");
        }
        if self.draft.find_cursor != self.applied.find_cursor {
            keys.push("find_cursor");
        }
        if self.draft.scroll_enabled != self.applied.scroll_enabled {
            keys.push("scroll_enabled");
        }
        if self.draft.scroll_lines != self.applied.scroll_lines {
            keys.push("scroll_lines");
        }
        if self.draft.scroll_modifier_once != self.applied.scroll_modifier_once {
            keys.push("scroll_modifier_once");
        }
        keys
    }

    /// Discard all unapplied changes, restoring `draft` to `applied`.
    pub fn discard(&mut self) {
        let cursor_changed = self.draft.cursor_theme != self.applied.cursor_theme
            || self.draft.cursor_size != self.applied.cursor_size;
        self.draft = self.applied.clone();
        if cursor_changed {
            self.refresh_cursor_previews();
        }
    }

    pub fn refresh_cursor_previews(&mut self) {
        self.sizes = available_sizes_for(
            &self.search_dirs,
            &self.draft.cursor_theme,
            self.draft.cursor_size,
        );
        self.roles = load_role_previews_in(
            &self.search_dirs,
            &self.draft.cursor_theme,
            self.draft.cursor_size,
        );
    }

    pub fn set_cursor_theme(&mut self, theme: String) {
        self.draft.cursor_theme = theme;
        self.refresh_cursor_previews();
    }

    pub fn set_cursor_size(&mut self, size: u32) {
        self.draft.cursor_size = size.clamp(CURSOR_SIZE_MIN, CURSOR_SIZE_MAX);
        self.refresh_cursor_previews();
    }

    pub fn use_default_pointers(&mut self) {
        let def_theme = pick_default_theme(&self.themes);
        if !def_theme.is_empty() {
            self.draft.cursor_theme = def_theme;
        }
        self.draft.cursor_size = 24;
        self.refresh_cursor_previews();
    }

    /// Apply pending changes to the system (strictly dry-run under automation/sandbox).
    pub fn apply(&mut self) -> Result<String, String> {
        let changed = self.diff_keys();
        if changed.is_empty() {
            return Ok(String::new());
        }
        if is_apply_blocked() {
            self.applied = self.draft.clone();
            return Ok(format!(
                "Dry-run: would apply {}.",
                changed.join(", ")
            ));
        }

        let mut notes: Vec<String> = Vec::new();
        let mut errors: Vec<String> = Vec::new();

        if self.draft.left_handed != self.applied.left_handed {
            match sys_backends::set_mouse_left_handed(self.draft.left_handed) {
                Ok(m) => {
                    self.applied.left_handed = self.draft.left_handed;
                    notes.push(m);
                }
                Err(e) => errors.push(e),
            }
        }

        if self.draft.speed_notch != self.applied.speed_notch
            || self.draft.adaptive_profile != self.applied.adaptive_profile
        {
            match sys_backends::set_mouse_speed_notch(
                self.draft.speed_notch,
                self.draft.adaptive_profile,
            ) {
                Ok(m) => {
                    self.applied.speed_notch = self.draft.speed_notch;
                    self.applied.adaptive_profile = self.draft.adaptive_profile;
                    notes.push(m);
                }
                Err(e) => errors.push(e),
            }
        }

        if self.draft.middle_paste != self.applied.middle_paste {
            match sys_backends::set_mouse_middle_paste(self.draft.middle_paste) {
                Ok(m) => {
                    self.applied.middle_paste = self.draft.middle_paste;
                    notes.push(m);
                }
                Err(e) => errors.push(e),
            }
        }

        if self.draft.double_click_ms != self.applied.double_click_ms {
            match apply_double_click_live(self.draft.double_click_ms) {
                Ok(m) => {
                    self.applied.double_click_ms = self.draft.double_click_ms;
                    notes.push(m);
                }
                Err(e) => errors.push(e),
            }
        }

        if self.draft.find_cursor != self.applied.find_cursor {
            if sys_backends::xfconf_in_use() {
                match sys_backends::xfconf_set_bool(
                    "accessibility",
                    "/FindCursor",
                    self.draft.find_cursor,
                ) {
                    Ok(_) => {
                        self.applied.find_cursor = self.draft.find_cursor;
                        notes.push("Updated pointer location highlight.".into());
                    }
                    Err(e) => errors.push(e),
                }
            } else {
                self.applied.find_cursor = self.draft.find_cursor;
            }
        }

        if self.draft.scroll_enabled != self.applied.scroll_enabled {
            match sys_backends::set_scroll_enabled(self.draft.scroll_enabled) {
                Ok(m) => {
                    self.applied.scroll_enabled = self.draft.scroll_enabled;
                    notes.push(m);
                }
                Err(e) => errors.push(e),
            }
        }

        if self.draft.scroll_lines != self.applied.scroll_lines {
            match sys_backends::set_scroll_key("lines", &self.draft.scroll_lines.to_string()) {
                Ok(m) => {
                    self.applied.scroll_lines = self.draft.scroll_lines;
                    notes.push(m);
                }
                Err(e) => errors.push(e),
            }
        }

        if self.draft.scroll_modifier_once != self.applied.scroll_modifier_once {
            let v = if self.draft.scroll_modifier_once {
                "true"
            } else {
                "false"
            };
            match sys_backends::set_scroll_key("modifier_once", v) {
                Ok(m) => {
                    self.applied.scroll_modifier_once = self.draft.scroll_modifier_once;
                    notes.push(m);
                }
                Err(e) => errors.push(e),
            }
        }

        if self.draft.cursor_theme != self.applied.cursor_theme
            || self.draft.cursor_size != self.applied.cursor_size
        {
            match apply_cursor_live(&self.draft.cursor_theme, self.draft.cursor_size) {
                Ok(m) => {
                    self.applied.cursor_theme = self.draft.cursor_theme.clone();
                    self.applied.cursor_size = self.draft.cursor_size;
                    notes.push(m);
                }
                Err(e) => errors.push(e),
            }
        }

        if errors.is_empty() {
            Ok(if notes.is_empty() {
                "Settings applied.".into()
            } else {
                notes.join(" ")
            })
        } else {
            Err(errors.join("; "))
        }
    }
}

fn pick_default_theme(themes: &[CursorThemeInfo]) -> String {
    const PREFERRED: &[&str] = &[
        "NFUA",
        "nfua",
        "Adwaita",
        "breeze_cursors",
        "DMZ-White",
        "Yaru",
    ];
    for p in PREFERRED {
        if let Some(t) = themes.iter().find(|t| t.name.eq_ignore_ascii_case(p)) {
            return t.name.clone();
        }
    }
    themes
        .first()
        .map(|t| t.name.clone())
        .unwrap_or_else(|| "Adwaita".into())
}

fn apply_double_click_live(ms: i64) -> Result<String, String> {
    let clamped = ms.clamp(DCLICK_MIN, DCLICK_MAX);
    if sys_backends::xfconf_in_use() {
        sys_backends::xfconf_set_int("xsettings", "/Net/DoubleClickTime", clamped)?;
    }
    let session_cfg = backends::app_cfg_path("session", "config.json");
    let mut changes = Map::new();
    changes.insert("xsettings_extra.Net/DoubleClickTime".into(), json!(clamped));
    let _ = config::merge_write(&session_cfg, &changes, &[], false);

    let qt6ct = paths::xdg_base(XdgKind::Config).join("qt6ct/qt6ct.conf");
    let _ = update_qt6ct_double_click(&qt6ct, clamped);
    Ok(format!("Double-click interval set to {clamped} ms."))
}

fn apply_cursor_live(theme: &str, size: u32) -> Result<String, String> {
    let cp = CursorPaths::for_user();
    apply_cursor_theme_files(&cp, theme, size)?;

    if sys_backends::xfconf_in_use() {
        let _ = sys_backends::xfconf_set_string("xsettings", "/Gtk/CursorThemeName", theme);
        let _ = sys_backends::xfconf_set_int("xsettings", "/Gtk/CursorThemeSize", size as i64);
    }

    // Merge Xresources into the live X server
    let mut notes = Vec::new();
    if sys_backends::has_tool("xrdb") {
        let xr_path = cp.xresources.to_string_lossy().into_owned();
        if let Some((rc, _, err)) = sys_backends::run_capture("xrdb", &["-merge", &xr_path]) {
            if rc != 0 && !err.trim().is_empty() {
                notes.push(format!("xrdb: {}", err.trim()));
            }
        }
    }

    // Apply live cursor to root window immediately
    if sys_backends::has_tool("xsetroot") {
        let _ = Command::new("xsetroot")
            .args(["-cursor_name", "left_ptr"])
            .env("XCURSOR_THEME", theme)
            .env("XCURSOR_SIZE", size.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    // Update systemd/D-Bus activation environment for newly launched apps
    if sys_backends::has_tool("dbus-update-activation-environment") {
        let _ = Command::new("dbus-update-activation-environment")
            .args([
                "--systemd",
                &format!("XCURSOR_THEME={theme}"),
                &format!("XCURSOR_SIZE={size}"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    if notes.is_empty() {
        Ok(format!("Pointer scheme set to {theme} ({size} px)."))
    } else {
        Ok(format!(
            "Pointer scheme set to {theme} ({size} px) ({}).",
            notes.join("; ")
        ))
    }
}

// ---------------------------------------------------------------------------
// Visual Palette & Classic UI State
// ---------------------------------------------------------------------------

struct MpPalette {
    dialog_bg: (u8, u8, u8),
    pane_bg: (u8, u8, u8),
    tab_idle: (u8, u8, u8),
    tab_hover: (u8, u8, u8),
    border: (u8, u8, u8),
    line: (u8, u8, u8),
    field: (u8, u8, u8),
    field_border: (u8, u8, u8),
    button: (u8, u8, u8),
    button_hover: (u8, u8, u8),
    button_border: (u8, u8, u8),
    button_disabled_border: (u8, u8, u8),
    text: (u8, u8, u8),
    dim: (u8, u8, u8),
    disabled: (u8, u8, u8),
    accent: (u8, u8, u8),
    accent_text: (u8, u8, u8),
    scroll_track: (u8, u8, u8),
    scroll_thumb: (u8, u8, u8),
    err: (u8, u8, u8),
    ok: (u8, u8, u8),
}

impl MpPalette {
    fn for_theme(light: bool, accent_hex: &str) -> Self {
        let raw_accent = theme::hex_to_rgb(accent_hex).unwrap_or((0x00, 0x78, 0xd7));
        if light {
            let pane_bg = (0xf9, 0xf9, 0xf9);
            let accent = theme::ensure_visible_on_bg(raw_accent, pane_bg, 3.2);
            Self {
                dialog_bg: (0xf0, 0xf0, 0xf0),
                pane_bg,
                tab_idle: (0xe6, 0xe6, 0xe6),
                tab_hover: (0xf2, 0xf2, 0xf2),
                border: (0xbc, 0xbc, 0xbc),
                line: (0xd8, 0xd8, 0xd8),
                field: (0xff, 0xff, 0xff),
                field_border: (0x98, 0x98, 0x98),
                button: (0xe5, 0xe5, 0xe5),
                button_hover: (0xd6, 0xe7, 0xf7),
                button_border: (0xa6, 0xa6, 0xa6),
                button_disabled_border: (0xcc, 0xcc, 0xcc),
                text: (0x12, 0x12, 0x12),
                dim: (0x55, 0x55, 0x55),
                disabled: (0x92, 0x92, 0x92),
                accent,
                accent_text: (0xff, 0xff, 0xff),
                scroll_track: (0xec, 0xec, 0xec),
                scroll_thumb: (0xba, 0xba, 0xba),
                err: (0xc5, 0x0f, 0x1f),
                ok: (0x0f, 0x7b, 0x0f),
            }
        } else {
            let pane_bg = (0x26, 0x26, 0x26);
            let accent = theme::ensure_visible_on_bg(raw_accent, pane_bg, 3.2);
            Self {
                dialog_bg: (0x1c, 0x1c, 0x1c),
                pane_bg,
                tab_idle: (0x1c, 0x1c, 0x1c),
                tab_hover: (0x30, 0x30, 0x30),
                border: (0x45, 0x45, 0x45),
                line: (0x36, 0x36, 0x36),
                field: (0x14, 0x14, 0x14),
                field_border: (0x5a, 0x5a, 0x5a),
                button: (0x30, 0x30, 0x30),
                button_hover: (0x3d, 0x3d, 0x3d),
                button_border: (0x58, 0x58, 0x58),
                button_disabled_border: (0x3a, 0x3a, 0x3a),
                text: (0xf2, 0xf2, 0xf2),
                dim: (0x9e, 0x9e, 0x9e),
                disabled: (0x68, 0x68, 0x68),
                accent,
                accent_text: (0xff, 0xff, 0xff),
                scroll_track: (0x1c, 0x1c, 0x1c),
                scroll_thumb: (0x52, 0x52, 0x52),
                err: (0xff, 0x6b, 0x6b),
                ok: (0x6c, 0xcb, 0x5f),
            }
        }
    }
}

#[derive(Debug, Clone)]
struct MpHit {
    id: String,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    cursor: CursorKind,
}

impl MpHit {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone)]
struct MpSlider {
    id: &'static str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    min: i64,
    max: i64,
    step: i64,
    inverted: bool,
}

impl MpSlider {
    fn value_for_x(&self, mx: i32) -> i64 {
        let t = ((mx - self.x) as f64 / (self.w.max(1) as f64)).clamp(0.0, 1.0);
        let frac = if self.inverted { 1.0 - t } else { t };
        let span = (self.max - self.min) as f64;
        let raw = self.min as f64 + frac * span;
        let step = self.step.max(1);
        let snapped = ((raw - self.min as f64) / step as f64).round() as i64 * step + self.min;
        snapped.clamp(self.min, self.max)
    }

    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x - 6 && px < self.x + self.w + 6 && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MpDropdownKind {
    Scheme,
    Size,
}

#[derive(Debug, Clone)]
struct MpOpenDropdown {
    kind: MpDropdownKind,
    x: i32,
    y: i32,
    w: i32,
    scroll: i32,
    options: Vec<(String, String)>,
    current: String,
}

#[derive(Default)]
struct MpLayout {
    hits: Vec<MpHit>,
    sliders: Vec<MpSlider>,
    roles_rect: Option<(i32, i32, i32, i32)>,
    roles_sb: Option<VScrollbar>,
    hw_rect: Option<(i32, i32, i32, i32)>,
    hw_sb: Option<VScrollbar>,
    dd_rect: Option<(i32, i32, i32, i32)>,
    dd_sb: Option<VScrollbar>,
}

struct MpUiState {
    tab: MouseTab,
    model: MousePropsModel,
    folder: TestFolderState,
    light: bool,
    accent_hex: String,
    hover_id: Option<String>,
    selected_role: usize,
    roles_scroll: i32,
    selected_device: usize,
    hw_scroll: i32,
    open_dd: Option<MpOpenDropdown>,
    dragging_slider: Option<&'static str>,
    dragging_sb: Option<(&'static str, i32)>,
    message: String,
    message_err: bool,
}

impl MpUiState {
    fn new(tab: MouseTab, model: MousePropsModel) -> Self {
        let th = theme::current_theme();
        let selected_device = model
            .devices
            .iter()
            .position(|d| d.is_mouse)
            .unwrap_or(0);
        Self {
            tab,
            model,
            folder: TestFolderState::default(),
            light: th.apps_mode == ThemeMode::Light,
            accent_hex: th.accent,
            hover_id: None,
            selected_role: 0,
            roles_scroll: 0,
            selected_device,
            hw_scroll: 0,
            open_dd: None,
            dragging_slider: None,
            dragging_sb: None,
            message: String::new(),
            message_err: false,
        }
    }

    fn refresh_theme(&mut self) {
        let th = theme::current_theme();
        self.light = th.apps_mode == ThemeMode::Light;
        self.accent_hex = th.accent;
    }

    fn set_tab(&mut self, tab: MouseTab) {
        self.tab = tab;
        self.open_dd = None;
        self.dragging_slider = None;
        self.dragging_sb = None;
    }

    fn reload_live(&mut self) {
        let pending_diff = self.model.is_dirty();
        let prev_draft = self.model.draft.clone();
        self.model = MousePropsModel::load_live();
        if pending_diff {
            self.model.draft = prev_draft;
            self.model.refresh_cursor_previews();
        }
        self.selected_device = self
            .selected_device
            .min(self.model.devices.len().saturating_sub(1));
        self.refresh_theme();
    }

    fn do_apply(&mut self) -> bool {
        if !self.model.is_dirty() {
            return true;
        }
        match self.model.apply() {
            Ok(msg) => {
                self.message = msg;
                self.message_err = false;
                true
            }
            Err(err) => {
                self.message = format!("Not everything applied: {err}");
                self.message_err = true;
                false
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Drawing Helpers (classic widgets, tiny-skia mouse & folder, Xcursor blit)
// ---------------------------------------------------------------------------

#[inline]
fn sc(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

fn blit_skia_pixmap_clipped(
    surf: &mut ShmSurface,
    dx: i32,
    dy: i32,
    pm: &Pixmap,
    clip: Option<(i32, i32, i32, i32)>,
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let pw = pm.width() as i32;
    let ph = pm.height() as i32;
    let (cx0, cy0, cx1, cy1) = clip.unwrap_or((0, 0, sw, sh));
    let x0 = cx0.max(0);
    let y0 = cy0.max(0);
    let x1 = cx1.min(sw);
    let y1 = cy1.min(sh);
    let src = pm.data();
    let dst = surf.pixels_mut();
    for sy in 0..ph {
        let ty = dy + sy;
        if ty < y0 || ty >= y1 {
            continue;
        }
        for sx in 0..pw {
            let tx = dx + sx;
            if tx < x0 || tx >= x1 {
                continue;
            }
            let si = ((sy * pw + sx) * 4) as usize;
            let a = src[si + 3] as u32;
            if a == 0 {
                continue;
            }
            let di = ((ty * sw + tx) * 4) as usize;
            // tiny-skia pixmap is premultiplied RGBA; ShmSurface is opaque BGRA
            let (sr, sg, sb) = (src[si] as u32, src[si + 1] as u32, src[si + 2] as u32);
            if a == 255 {
                dst[di] = sb as u8;
                dst[di + 1] = sg as u8;
                dst[di + 2] = sr as u8;
                dst[di + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[di] = (sb + (dst[di] as u32 * inv + 127) / 255).min(255) as u8;
                dst[di + 1] = (sg + (dst[di + 1] as u32 * inv + 127) / 255).min(255) as u8;
                dst[di + 2] = (sr + (dst[di + 2] as u32 * inv + 127) / 255).min(255) as u8;
                dst[di + 3] = 255;
            }
        }
    }
}

/// Alpha-composite a premultiplied BGRA `XcursorImage` centered inside `(bx, by, bw, bh)`.
/// Scales down cleanly (bilinear) if the bitmap exceeds the box; otherwise renders 1:1.
fn blit_xcursor_centered(
    surf: &mut ShmSurface,
    img: &XcursorImage,
    bx: i32,
    by: i32,
    bw: i32,
    bh: i32,
) {
    if img.width == 0 || img.height == 0 || bw <= 0 || bh <= 0 {
        return;
    }
    let iw = img.width as i32;
    let ih = img.height as i32;
    let fit_scale = ((bw as f32) / (iw as f32))
        .min((bh as f32) / (ih as f32))
        .min(1.0);
    let dw = ((iw as f32) * fit_scale).round().max(1.0) as i32;
    let dh = ((ih as f32) * fit_scale).round().max(1.0) as i32;
    let ox = bx + (bw - dw) / 2;
    let oy = by + (bh - dh) / 2;

    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let cx0 = bx.max(0);
    let cy0 = by.max(0);
    let cx1 = (bx + bw).min(sw);
    let cy1 = (by + bh).min(sh);
    let dst = surf.pixels_mut();
    let src = &img.bgra_premul;

    if dw == iw && dh == ih {
        for sy in 0..ih {
            let ty = oy + sy;
            if ty < cy0 || ty >= cy1 {
                continue;
            }
            for sx in 0..iw {
                let tx = ox + sx;
                if tx < cx0 || tx >= cx1 {
                    continue;
                }
                let si = ((sy * iw + sx) * 4) as usize;
                let a = src[si + 3] as u32;
                if a == 0 {
                    continue;
                }
                let di = ((ty * sw + tx) * 4) as usize;
                let (sb, sg, sr) = (src[si] as u32, src[si + 1] as u32, src[si + 2] as u32);
                if a == 255 {
                    dst[di] = sb as u8;
                    dst[di + 1] = sg as u8;
                    dst[di + 2] = sr as u8;
                    dst[di + 3] = 255;
                } else {
                    let inv = 255 - a;
                    dst[di] = (sb + (dst[di] as u32 * inv + 127) / 255).min(255) as u8;
                    dst[di + 1] = (sg + (dst[di + 1] as u32 * inv + 127) / 255).min(255) as u8;
                    dst[di + 2] = (sr + (dst[di + 2] as u32 * inv + 127) / 255).min(255) as u8;
                    dst[di + 3] = 255;
                }
            }
        }
    } else {
        // Bilinear downscale of premultiplied BGRA
        for dy in 0..dh {
            let ty = oy + dy;
            if ty < cy0 || ty >= cy1 {
                continue;
            }
            let fy = ((dy as f32 + 0.5) * (ih as f32) / (dh as f32) - 0.5).clamp(0.0, (ih - 1) as f32);
            let y0 = fy.floor() as i32;
            let y1 = (y0 + 1).min(ih - 1);
            let wy = fy - y0 as f32;
            for dx in 0..dw {
                let tx = ox + dx;
                if tx < cx0 || tx >= cx1 {
                    continue;
                }
                let fx = ((dx as f32 + 0.5) * (iw as f32) / (dw as f32) - 0.5).clamp(0.0, (iw - 1) as f32);
                let x0 = fx.floor() as i32;
                let x1 = (x0 + 1).min(iw - 1);
                let wx = fx - x0 as f32;

                let p00 = ((y0 * iw + x0) * 4) as usize;
                let p10 = ((y0 * iw + x1) * 4) as usize;
                let p01 = ((y1 * iw + x0) * 4) as usize;
                let p11 = ((y1 * iw + x1) * 4) as usize;
                let w00 = (1.0 - wx) * (1.0 - wy);
                let w10 = wx * (1.0 - wy);
                let w01 = (1.0 - wx) * wy;
                let w11 = wx * wy;

                let sample = |ch: usize| -> u32 {
                    (src[p00 + ch] as f32 * w00
                        + src[p10 + ch] as f32 * w10
                        + src[p01 + ch] as f32 * w01
                        + src[p11 + ch] as f32 * w11)
                        .round()
                        .clamp(0.0, 255.0) as u32
                };
                let a = sample(3);
                if a == 0 {
                    continue;
                }
                let (sb, sg, sr) = (sample(0), sample(1), sample(2));
                let di = ((ty * sw + tx) * 4) as usize;
                let inv = 255 - a;
                dst[di] = (sb + (dst[di] as u32 * inv + 127) / 255).min(255) as u8;
                dst[di + 1] = (sg + (dst[di + 1] as u32 * inv + 127) / 255).min(255) as u8;
                dst[di + 2] = (sr + (dst[di + 2] as u32 * inv + 127) / 255).min(255) as u8;
                dst[di + 3] = 255;
            }
        }
    }
}

/// Classic mouse diagram with active primary button highlighted in the theme accent color.
fn draw_mouse_diagram(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size_px: i32,
    left_handed: bool,
    accent: (u8, u8, u8),
) {
    let sz = size_px.max(24) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32;
    let bx = s * 0.22;
    let by = s * 0.20;
    let bw = s * 0.56;
    let bh = s * 0.74;
    let r = s * 0.25;
    let mid_x = bx + bw * 0.5;
    let mid_y = by + bh * 0.40;
    let stroke_w = (s / 30.0).max(1.2);

    // Rounded mouse body path
    let body_path = rounded_rect_path(bx, by, bw, bh, r);
    if let Some(ref bp) = body_path {
        if let Some(shader) = LinearGradient::new(
            Point::from_xy(bx, by),
            Point::from_xy(bx + bw, by + bh),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(0xf8, 0xf8, 0xf8, 255)),
                GradientStop::new(1.0, Color::from_rgba8(0xb5, 0xb5, 0xb5, 255)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            let paint = Paint {
                shader,
                anti_alias: true,
                ..Paint::default()
            };
            pm.fill_path(bp, &paint, FillRule::Winding, Transform::identity(), None);
        }

        // Accent tint on active primary button half (clipped to mouse body mask)
        if let Some(mut mask) = tiny_skia::Mask::new(sz, sz) {
            mask.fill_path(bp, FillRule::Winding, true, Transform::identity());
            let hx = if left_handed { mid_x } else { bx };
            if let Some(half_r) = Rect::from_xywh(hx, by, bw * 0.5, mid_y - by) {
                let mut ap = Paint {
                    anti_alias: true,
                    ..Paint::default()
                };
                ap.set_color(Color::from_rgba8(accent.0, accent.1, accent.2, 255));
                pm.fill_rect(half_r, &ap, Transform::identity(), Some(&mask));
            }
        }

        // Body outline
        let mut outline = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        outline.set_color(Color::from_rgba8(0x52, 0x52, 0x52, 255));
        let st = Stroke {
            width: stroke_w,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pm.stroke_path(bp, &outline, &st, Transform::identity(), None);

        // Button divider lines
        let mut pb = PathBuilder::new();
        pb.move_to(bx, mid_y);
        pb.line_to(bx + bw, mid_y);
        pb.move_to(mid_x, by);
        pb.line_to(mid_x, mid_y);
        if let Some(lines) = pb.finish() {
            pm.stroke_path(&lines, &outline, &st, Transform::identity(), None);
        }

        // Scroll wheel
        let ww = s * 0.075;
        let wh = s * 0.16;
        if let Some(wp) = rounded_rect_path(mid_x - ww * 0.5, by + s * 0.08, ww, wh, s * 0.03) {
            let mut wp_paint = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            wp_paint.set_color(Color::from_rgba8(0x4a, 0x4a, 0x4a, 255));
            pm.fill_path(&wp, &wp_paint, FillRule::Winding, Transform::identity(), None);
        }

        // Curved cable
        let mut cb = PathBuilder::new();
        cb.move_to(mid_x, by);
        cb.cubic_to(mid_x, s * 0.06, s * 0.72, s * 0.16, s * 0.80, s * 0.04);
        if let Some(cable) = cb.finish() {
            pm.stroke_path(&cable, &outline, &st, Transform::identity(), None);
        }
    }
    blit_skia_pixmap_clipped(surf, x, y, &pm, None);
}

/// Interactive classic golden test folder (closed vs open) for testing double-click speed.
fn draw_test_folder(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, open: bool) {
    let pw = w.max(24) as u32;
    let ph = h.max(20) as u32;
    let Some(mut pm) = Pixmap::new(pw, ph) else {
        return;
    };
    let sx = pw as f32 / 64.0;
    let sy = ph as f32 / 54.0;

    let mut back = PathBuilder::new();
    back.move_to(8.0 * sx, 12.0 * sy);
    back.line_to(26.0 * sx, 12.0 * sy);
    back.line_to(31.0 * sx, 17.0 * sy);
    back.line_to(56.0 * sx, 17.0 * sy);
    back.line_to(56.0 * sx, 46.0 * sy);
    back.line_to(8.0 * sx, 46.0 * sy);
    back.close();

    let mut back_fill = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    back_fill.set_color(Color::from_rgba8(0xd9, 0xa4, 0x36, 255));
    let mut border = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    border.set_color(Color::from_rgba8(0x9a, 0x70, 0x1a, 255));
    let st = Stroke {
        width: (sx.min(sy) * 1.1).max(1.0),
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    if let Some(p) = back.finish() {
        pm.fill_path(&p, &back_fill, FillRule::Winding, Transform::identity(), None);
        pm.stroke_path(&p, &border, &st, Transform::identity(), None);
    }

    // Paper sheet peek when folder is open
    if open {
        if let Some(paper) = Rect::from_xywh(14.0 * sx, 19.0 * sy, 36.0 * sx, 14.0 * sy) {
            let mut pp = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            pp.set_color(Color::from_rgba8(0xf8, 0xf8, 0xf8, 255));
            pm.fill_rect(paper, &pp, Transform::identity(), None);
        }
    }

    let mut front = PathBuilder::new();
    if open {
        front.move_to(15.0 * sx, 28.0 * sy);
        front.line_to(61.0 * sx, 28.0 * sy);
        front.line_to(56.0 * sx, 46.0 * sy);
        front.line_to(8.0 * sx, 46.0 * sy);
    } else {
        front.move_to(8.0 * sx, 21.0 * sy);
        front.line_to(56.0 * sx, 21.0 * sy);
        front.line_to(56.0 * sx, 46.0 * sy);
        front.line_to(8.0 * sx, 46.0 * sy);
    }
    front.close();

    let mut front_fill = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    front_fill.set_color(Color::from_rgba8(0xf5, 0xd2, 0x66, 255));
    if let Some(p) = front.finish() {
        pm.fill_path(&p, &front_fill, FillRule::Winding, Transform::identity(), None);
        pm.stroke_path(&p, &border, &st, Transform::identity(), None);
    }

    blit_skia_pixmap_clipped(surf, x, y, &pm, None);
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let k = r * 0.552_284_8;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn draw_group_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &MpPalette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    title: &str,
    scale: f32,
) {
    let b = sc(1, scale).max(1);
    let top_y = y + sc(6, scale);
    surf.stroke_rect(x, top_y, w, h - sc(6, scale), b, pal.border);
    let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let tw = text.measure_width(title, 12.0, scale, FontRole::UiRegular);
    let pad = sc(4, scale);
    let tx = x + sc(8, scale);
    surf.fill_rect(tx - pad, y, tw + pad * 2, lh, pal.pane_bg);
    surf.draw_text(
        text,
        tx,
        y + asc,
        x + w - sc(8, scale),
        title,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_checkbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<MpHit>,
    pal: &MpPalette,
    id: &str,
    label: &str,
    checked: bool,
    enabled: bool,
    hovered: bool,
    x: i32,
    y: i32,
    max_w: i32,
    scale: f32,
) -> i32 {
    let box_sz = sc(14, scale);
    let b = sc(1, scale).max(1);
    let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let row_h = lh.max(box_sz);
    let by = y + (row_h - box_sz) / 2;

    if checked && enabled {
        surf.fill_rect(x, by, box_sz, box_sz, pal.accent);
        // Crisp checkmark inside box
        let mut pb = PathBuilder::new();
        let s = box_sz as f32;
        pb.move_to(s * 0.22, s * 0.52);
        pb.line_to(s * 0.42, s * 0.74);
        pb.line_to(s * 0.80, s * 0.28);
        if let (Some(path), Some(mut pm)) = (pb.finish(), Pixmap::new(box_sz as u32, box_sz as u32))
        {
            let mut paint = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            paint.set_color(Color::from_rgba8(
                pal.accent_text.0,
                pal.accent_text.1,
                pal.accent_text.2,
                255,
            ));
            let st = Stroke {
                width: (s * 0.14).max(1.5),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            pm.stroke_path(&path, &paint, &st, Transform::identity(), None);
            blit_skia_pixmap_clipped(surf, x, by, &pm, None);
        }
    } else {
        surf.fill_rect(x, by, box_sz, box_sz, pal.field);
        let bc = if !enabled {
            pal.button_disabled_border
        } else if hovered {
            pal.accent
        } else {
            pal.field_border
        };
        surf.stroke_rect(x, by, box_sz, box_sz, b, bc);
    }

    let tx = x + box_sz + sc(7, scale);
    let tc = if enabled { pal.text } else { pal.disabled };
    surf.draw_text(
        text,
        tx,
        y + (row_h - lh) / 2 + asc,
        x + max_w,
        label,
        12.0,
        scale,
        FontRole::UiRegular,
        tc,
    );

    if enabled {
        let hit_w = (box_sz + sc(10, scale) + text.measure_width(label, 12.0, scale, FontRole::UiRegular))
            .min(max_w);
        hits.push(MpHit {
            id: id.to_string(),
            x,
            y,
            w: hit_w,
            h: row_h,
            cursor: CursorKind::Pointer,
        });
    }
    row_h
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<MpHit>,
    pal: &MpPalette,
    id: &str,
    label: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    enabled: bool,
    is_default: bool,
    hovered: bool,
    scale: f32,
) {
    let b = sc(1, scale).max(1);
    let bg = if !enabled {
        pal.dialog_bg
    } else if hovered {
        pal.button_hover
    } else {
        pal.button
    };
    let bc = if !enabled {
        pal.button_disabled_border
    } else if is_default || hovered {
        pal.accent
    } else {
        pal.button_border
    };
    surf.fill_rect(x, y, w, h, bg);
    surf.stroke_rect(x, y, w, h, b, bc);
    let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let tw = text.measure_width(label, 12.0, scale, FontRole::UiRegular);
    let tx = x + ((w - tw) / 2).max(sc(4, scale));
    let ty = y + (h - lh) / 2 + asc;
    surf.draw_text(
        text,
        tx,
        ty,
        x + w - sc(4, scale),
        label,
        12.0,
        scale,
        FontRole::UiRegular,
        if enabled { pal.text } else { pal.disabled },
    );
    if enabled {
        hits.push(MpHit {
            id: id.to_string(),
            x,
            y,
            w,
            h,
            cursor: CursorKind::Pointer,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_combo_field(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<MpHit>,
    pal: &MpPalette,
    id: &str,
    label: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    enabled: bool,
    hovered: bool,
    scale: f32,
) {
    let b = sc(1, scale).max(1);
    surf.fill_rect(x, y, w, h, pal.field);
    let bc = if !enabled {
        pal.button_disabled_border
    } else if hovered {
        pal.accent
    } else {
        pal.field_border
    };
    surf.stroke_rect(x, y, w, h, b, bc);
    let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let pad = sc(6, scale);
    let arrow_w = sc(20, scale);
    surf.draw_text(
        text,
        x + pad,
        y + (h - lh) / 2 + asc,
        x + w - arrow_w,
        label,
        12.0,
        scale,
        FontRole::UiRegular,
        if enabled { pal.text } else { pal.disabled },
    );
    draw_chevron_down(
        surf,
        x + w - sc(11, scale),
        y + h / 2,
        sc(10, scale),
        if enabled { pal.dim } else { pal.disabled },
    );
    if enabled {
        hits.push(MpHit {
            id: id.to_string(),
            x,
            y,
            w,
            h,
            cursor: CursorKind::Pointer,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_slider(
    surf: &mut ShmSurface,
    hits: &mut Vec<MpHit>,
    sliders: &mut Vec<MpSlider>,
    pal: &MpPalette,
    id: &'static str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    min: i64,
    max: i64,
    step: i64,
    value: i64,
    inverted: bool,
    ticks: usize,
    enabled: bool,
    hovered: bool,
    scale: f32,
) {
    let groove_h = sc(2, scale).max(2);
    let gy = y + h / 2 - groove_h / 2 - sc(2, scale);
    surf.fill_rect(x, gy, w, groove_h, pal.dim);

    let span = (max - min).max(1) as f64;
    let raw_frac = ((value.clamp(min, max) - min) as f64 / span).clamp(0.0, 1.0);
    let frac = if inverted { 1.0 - raw_frac } else { raw_frac };
    let thumb_w = sc(9, scale).max(7);
    let thumb_h = sc(17, scale).max(13);
    let fill_w = (frac * (w as f64)).round() as i32;
    if enabled && fill_w > 0 {
        surf.fill_rect(x, gy, fill_w, groove_h, pal.accent);
    }

    // Classic tick marks underneath
    let tick_y = gy + sc(9, scale);
    let tick_h = sc(4, scale).max(3);
    let tick_w = sc(1, scale).max(1);
    if ticks >= 2 {
        for i in 0..ticks {
            let tx = x + ((i as f64 / (ticks - 1) as f64) * (w - tick_w) as f64).round() as i32;
            surf.fill_rect(tx, tick_y, tick_w, tick_h, pal.border);
        }
    }

    let thumb_x = x + ((frac * (w - thumb_w) as f64).round() as i32);
    let thumb_y = gy + groove_h / 2 - thumb_h / 2;
    let thumb_c = if !enabled {
        pal.disabled
    } else if hovered {
        pal.text
    } else {
        pal.accent
    };
    fill_round_rect(surf, thumb_x, thumb_y, thumb_w, thumb_h, sc(1, scale) as f32, thumb_c, 255);

    if enabled {
        sliders.push(MpSlider {
            id,
            x,
            y,
            w,
            h,
            min,
            max,
            step,
            inverted,
        });
        hits.push(MpHit {
            id: format!("slider:{id}"),
            x: x - sc(4, scale),
            y,
            w: w + sc(8, scale),
            h,
            cursor: CursorKind::Pointer,
        });
    }
}

fn draw_wrapped_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    content: &str,
    px: f32,
    rgb: (u8, u8, u8),
    scale: f32,
) -> i32 {
    let (asc, _, lh) = text.line_metrics(px, scale, FontRole::UiRegular);
    let mut cur_y = y;
    let mut line = String::new();
    for word in content.split_whitespace() {
        let cand = if line.is_empty() {
            word.to_string()
        } else {
            format!("{line} {word}")
        };
        if !line.is_empty() && text.measure_width(&cand, px, scale, FontRole::UiRegular) > max_w {
            surf.draw_text(text, x, cur_y + asc, x + max_w, &line, px, scale, FontRole::UiRegular, rgb);
            cur_y += lh + sc(1, scale);
            line = word.to_string();
        } else {
            line = cand;
        }
    }
    if !line.is_empty() {
        surf.draw_text(text, x, cur_y + asc, x + max_w, &line, px, scale, FontRole::UiRegular, rgb);
        cur_y += lh + sc(1, scale);
    }
    cur_y
}

// ---------------------------------------------------------------------------
// Full Window Renderer
// ---------------------------------------------------------------------------

fn render_mouseprops(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut MpUiState,
    scale: f32,
) -> MpLayout {
    let pal = MpPalette::for_theme(st.light, &st.accent_hex);
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    surf.clear(pal.dialog_bg);

    let mut lay = MpLayout::default();
    let b = sc(1, scale).max(1);
    let m = sc(8, scale);
    let tab_top = m;
    let tab_h = sc(25, scale);
    let pane_y = tab_top + tab_h - b;
    let btn_h = sc(24, scale);
    let btn_y = ph - m - btn_h;
    let msg_h = sc(22, scale);
    let msg_y = btn_y - sc(5, scale) - msg_h;
    let pane_h = (msg_y - sc(6, scale) - pane_y).max(sc(160, scale));
    let pane_x = m;
    let pane_w = pw - m * 2;

    // 1. Tab pane background & border
    surf.fill_rect(pane_x, pane_y, pane_w, pane_h, pal.pane_bg);
    surf.stroke_rect(pane_x, pane_y, pane_w, pane_h, b, pal.border);

    // 2. Classic 5-tab strip along top
    let mut tx = pane_x;
    let (t_asc, _, t_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    for tab in MouseTab::ALL {
        let title = tab.title();
        let tw = text.measure_width(title, 12.0, scale, FontRole::UiRegular) + sc(16, scale);
        let active = st.tab == tab;
        let id = format!("tab:{}", tab.id());
        let hov = st.hover_id.as_deref() == Some(id.as_str());
        let ty = if active { tab_top } else { tab_top + sc(2, scale) };
        let th = if active {
            tab_h
        } else {
            tab_h - sc(2, scale)
        };
        let bg = if active {
            pal.pane_bg
        } else if hov {
            pal.tab_hover
        } else {
            pal.tab_idle
        };
        surf.fill_rect(tx, ty, tw, th, bg);
        // Top, left, right border
        surf.fill_rect(tx, ty, tw, b, pal.border);
        surf.fill_rect(tx, ty, b, th, pal.border);
        surf.fill_rect(tx + tw - b, ty, b, th, pal.border);
        if active {
            // Erase bottom border seam into pane
            surf.fill_rect(tx + b, pane_y, tw - b * 2, b * 2, pal.pane_bg);
        }
        let text_x = tx + sc(8, scale);
        let text_y = ty + (th - t_lh) / 2 + t_asc;
        surf.draw_text(
            text,
            text_x,
            text_y,
            tx + tw - sc(4, scale),
            title,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        lay.hits.push(MpHit {
            id,
            x: tx,
            y: ty,
            w: tw,
            h: th,
            cursor: CursorKind::Pointer,
        });
        tx += tw - b;
    }

    // 3. Active tab contents
    let pad = sc(10, scale);
    let cx = pane_x + pad;
    let cy = pane_y + pad;
    let cw = pane_w - pad * 2;
    let ch = pane_h - pad * 2;

    match st.tab {
        MouseTab::Buttons => render_tab_buttons(surf, text, &pal, st, &mut lay, cx, cy, cw, scale),
        MouseTab::Pointers => {
            render_tab_pointers(surf, text, &pal, st, &mut lay, cx, cy, cw, ch, scale)
        }
        MouseTab::Options => render_tab_options(surf, text, &pal, st, &mut lay, cx, cy, cw, scale),
        MouseTab::Wheel => render_tab_wheel(surf, text, &pal, st, &mut lay, cx, cy, cw, scale),
        MouseTab::Hardware => {
            render_tab_hardware(surf, text, &pal, st, &mut lay, cx, cy, cw, ch, scale)
        }
    }

    // 4. Status message strip
    if !st.message.is_empty() {
        let (ma, _, mlh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let mc = if st.message_err { pal.err } else { pal.dim };
        let elided = text.elide_right(&st.message, pane_w, 11.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pane_x,
            msg_y + (msg_h - mlh) / 2 + ma,
            pane_x + pane_w,
            &elided,
            11.5,
            scale,
            FontRole::UiRegular,
            mc,
        );
    }

    // 5. Bottom classic OK / Cancel / Apply action strip
    let bw = sc(76, scale);
    let gap = sc(6, scale);
    let apply_x = pane_x + pane_w - bw;
    let cancel_x = apply_x - gap - bw;
    let ok_x = cancel_x - gap - bw;
    let dirty = st.model.is_dirty();
    draw_button(
        surf,
        text,
        &mut lay.hits,
        &pal,
        "btn:ok",
        "OK",
        ok_x,
        btn_y,
        bw,
        btn_h,
        true,
        true,
        st.hover_id.as_deref() == Some("btn:ok"),
        scale,
    );
    draw_button(
        surf,
        text,
        &mut lay.hits,
        &pal,
        "btn:cancel",
        "Cancel",
        cancel_x,
        btn_y,
        bw,
        btn_h,
        true,
        false,
        st.hover_id.as_deref() == Some("btn:cancel"),
        scale,
    );
    draw_button(
        surf,
        text,
        &mut lay.hits,
        &pal,
        "btn:apply",
        "Apply",
        apply_x,
        btn_y,
        bw,
        btn_h,
        dirty,
        false,
        st.hover_id.as_deref() == Some("btn:apply"),
        scale,
    );

    // 6. Open dropdown overlay (painted last on top of everything)
    if let Some(ref dd) = st.open_dd {
        render_open_dropdown(surf, text, &pal, dd, st.hover_id.as_deref(), &mut lay, ph, scale);
    }

    lay
}

#[allow(clippy::too_many_arguments)]
fn render_tab_buttons(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &MpPalette,
    st: &MpUiState,
    lay: &mut MpLayout,
    x: i32,
    y: i32,
    w: i32,
    scale: f32,
) {
    let pad = sc(10, scale);
    let gap = sc(10, scale);

    // Group 1: Button configuration
    let g1_h = sc(108, scale);
    draw_group_box(surf, text, pal, x, y, w, g1_h, "Button configuration", scale);
    let pic_sz = sc(76, scale);
    let left_w = w - pad * 3 - pic_sz;
    let mut ly = y + sc(20, scale);
    let cbh = draw_checkbox(
        surf,
        text,
        &mut lay.hits,
        pal,
        "chk:left_handed",
        "Switch primary and secondary buttons",
        st.model.draft.left_handed,
        st.model.caps.pointer_ok,
        st.hover_id.as_deref() == Some("chk:left_handed"),
        x + pad,
        ly,
        left_w,
        scale,
    );
    ly += cbh + sc(6, scale);
    draw_wrapped_text(
        surf,
        text,
        x + pad + sc(2, scale),
        ly,
        left_w - sc(2, scale),
        "Select this check box to make the button on the right the one you use for primary functions such as selecting and dragging.",
        11.0,
        pal.dim,
        scale,
    );
    draw_mouse_diagram(
        surf,
        x + w - pad - pic_sz,
        y + sc(22, scale),
        pic_sz,
        st.model.draft.left_handed,
        pal.accent,
    );

    // Group 2: Double-click speed
    let g2_y = y + g1_h + gap;
    let g2_h = sc(124, scale);
    draw_group_box(surf, text, pal, x, g2_y, w, g2_h, "Double-click speed", scale);
    let desc_end = draw_wrapped_text(
        surf,
        text,
        x + pad,
        g2_y + sc(20, scale),
        w - pad * 2,
        "Double-click the folder to test your setting. If the folder does not open or close, try using a slower setting.",
        11.0,
        pal.dim,
        scale,
    );

    let folder_w = sc(66, scale);
    let folder_h = sc(56, scale);
    let folder_x = x + w - pad - folder_w;
    let folder_y = desc_end + sc(4, scale);
    let folder_hov = st.hover_id.as_deref() == Some("test:folder");
    surf.fill_rect(folder_x, folder_y, folder_w, folder_h, pal.field);
    surf.stroke_rect(
        folder_x,
        folder_y,
        folder_w,
        folder_h,
        sc(1, scale).max(1),
        if folder_hov { pal.accent } else { pal.field_border },
    );
    draw_test_folder(
        surf,
        folder_x + sc(2, scale),
        folder_y + sc(2, scale),
        folder_w - sc(4, scale),
        folder_h - sc(4, scale),
        st.folder.open,
    );
    lay.hits.push(MpHit {
        id: "test:folder".into(),
        x: folder_x,
        y: folder_y,
        w: folder_w,
        h: folder_h,
        cursor: CursorKind::Pointer,
    });

    let sl_row_y = folder_y + sc(6, scale);
    let (la, _, llh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let slow_w = text.measure_width("Slow", 11.5, scale, FontRole::UiRegular);
    let fast_w = text.measure_width("Fast", 11.5, scale, FontRole::UiRegular);
    let sl_area_w = folder_x - (x + pad) - sc(12, scale);
    surf.draw_text(
        text,
        x + pad,
        sl_row_y + sc(2, scale) + la,
        x + pad + slow_w + sc(4, scale),
        "Slow",
        11.5,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    let sl_x = x + pad + slow_w + sc(8, scale);
    let sl_w = (sl_area_w - slow_w - fast_w - sc(16, scale)).max(sc(80, scale));
    draw_slider(
        surf,
        &mut lay.hits,
        &mut lay.sliders,
        pal,
        "dclick",
        sl_x,
        sl_row_y,
        sl_w,
        sc(22, scale),
        DCLICK_MIN,
        DCLICK_MAX,
        10,
        st.model.draft.double_click_ms,
        true,
        11,
        true,
        st.hover_id.as_deref() == Some("slider:dclick") || st.dragging_slider == Some("dclick"),
        scale,
    );
    surf.draw_text(
        text,
        sl_x + sl_w + sc(8, scale),
        sl_row_y + sc(2, scale) + la,
        folder_x - sc(6, scale),
        "Fast",
        11.5,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    let ms_txt = format!(
        "{} ms  (folder: {})",
        st.model.draft.double_click_ms,
        if st.folder.open { "open" } else { "closed" }
    );
    surf.draw_text(
        text,
        sl_x,
        sl_row_y + sc(28, scale) + la,
        folder_x - sc(6, scale),
        &ms_txt,
        11.0,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );
    let _ = llh;

    // Group 3: Middle-click paste
    let g3_y = g2_y + g2_h + gap;
    let g3_h = sc(74, scale);
    draw_group_box(surf, text, pal, x, g3_y, w, g3_h, "Middle-click paste", scale);
    let mb_h = draw_checkbox(
        surf,
        text,
        &mut lay.hits,
        pal,
        "chk:middle_paste",
        "Enable middle-click paste (primary selection)",
        st.model.draft.middle_paste,
        true,
        st.hover_id.as_deref() == Some("chk:middle_paste"),
        x + pad,
        g3_y + sc(20, scale),
        w - pad * 2,
        scale,
    );
    draw_wrapped_text(
        surf,
        text,
        x + pad + sc(2, scale),
        g3_y + sc(22, scale) + mb_h + sc(4, scale),
        w - pad * 2,
        "Paste highlighted text when clicking the middle mouse button in apps and terminals.",
        11.0,
        pal.dim,
        scale,
    );

    // Footer note
    draw_wrapped_text(
        surf,
        text,
        x + sc(2, scale),
        g3_y + g3_h + sc(8, scale),
        w - sc(4, scale),
        "ClickLock is not shown: nothing on this system holds the primary button down after a long press.",
        11.0,
        pal.dim,
        scale,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_tab_pointers(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &MpPalette,
    st: &mut MpUiState,
    lay: &mut MpLayout,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
) {
    let pad = sc(10, scale);
    let b = sc(1, scale).max(1);
    let prev_sz = sc(78, scale);
    let top_h = sc(96, scale);
    let scheme_w = w - prev_sz - sc(10, scale);

    // Group: Scheme
    draw_group_box(surf, text, pal, x, y, scheme_w, top_h, "Scheme", scale);
    let cur_theme_lbl = st
        .model
        .themes
        .iter()
        .find(|t| t.name == st.model.draft.cursor_theme)
        .map(|t| {
            if t.display_name == t.name {
                t.name.clone()
            } else {
                format!("{} ({})", t.display_name, t.name)
            }
        })
        .unwrap_or_else(|| {
            if st.model.draft.cursor_theme.is_empty() {
                "(none)".into()
            } else {
                format!("{} (not installed)", st.model.draft.cursor_theme)
            }
        });
    let dd_h = sc(24, scale);
    draw_combo_field(
        surf,
        text,
        &mut lay.hits,
        pal,
        "dd:scheme",
        &cur_theme_lbl,
        x + pad,
        y + sc(22, scale),
        scheme_w - pad * 2,
        dd_h,
        !st.model.themes.is_empty(),
        st.hover_id.as_deref() == Some("dd:scheme"),
        scale,
    );

    // Size dropdown + Use Default button
    let row2_y = y + sc(56, scale);
    let (la, _, llh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let sz_lbl = "Size:";
    let sz_lw = text.measure_width(sz_lbl, 12.0, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        x + pad,
        row2_y + (dd_h - llh) / 2 + la,
        x + pad + sz_lw + sc(4, scale),
        sz_lbl,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    let sz_dd_x = x + pad + sz_lw + sc(6, scale);
    let sz_dd_w = sc(72, scale);
    draw_combo_field(
        surf,
        text,
        &mut lay.hits,
        pal,
        "dd:size",
        &format!("{} px", st.model.draft.cursor_size),
        sz_dd_x,
        row2_y,
        sz_dd_w,
        dd_h,
        true,
        st.hover_id.as_deref() == Some("dd:size"),
        scale,
    );
    let def_w = sc(96, scale);
    let def_x = x + scheme_w - pad - def_w;
    draw_button(
        surf,
        text,
        &mut lay.hits,
        pal,
        "btn:use_default",
        "Use Default",
        def_x,
        row2_y,
        def_w,
        dd_h,
        !st.model.themes.is_empty(),
        false,
        st.hover_id.as_deref() == Some("btn:use_default"),
        scale,
    );

    // Top-right Preview box (real decoded Xcursor RGBA/BGRA bitmap!)
    let prev_x = x + w - prev_sz;
    let prev_y = y + top_h - prev_sz;
    surf.fill_rect(prev_x, prev_y, prev_sz, prev_sz, pal.field);
    surf.stroke_rect(prev_x, prev_y, prev_sz, prev_sz, b, pal.field_border);
    if let Some(rp) = st.model.roles.get(st.selected_role) {
        if let Some(ref img) = rp.image {
            blit_xcursor_centered(
                surf,
                img,
                prev_x + sc(4, scale),
                prev_y + sc(4, scale),
                prev_sz - sc(8, scale),
                prev_sz - sc(8, scale),
            );
        } else {
            let (na, _, nlh) = text.line_metrics(10.5, scale, FontRole::UiRegular);
            let msg = "N/A";
            let mw = text.measure_width(msg, 10.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                prev_x + (prev_sz - mw) / 2,
                prev_y + (prev_sz - nlh) / 2 + na,
                prev_x + prev_sz - sc(2, scale),
                msg,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.disabled,
            );
        }
    }

    // Customize label + scrollable role list
    let cust_y = y + top_h + sc(8, scale);
    surf.draw_text(
        text,
        x,
        cust_y + la,
        x + w,
        "Customize:",
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    let list_y = cust_y + llh + sc(4, scale);
    let note_h = sc(22, scale);
    let list_h = (y + h - note_h - list_y).max(sc(100, scale));
    surf.fill_rect(x, list_y, w, list_h, pal.field);
    surf.stroke_rect(x, list_y, w, list_h, b, pal.field_border);
    lay.roles_rect = Some((x, list_y, w, list_h));

    let row_h = sc(28, scale);
    let total_h = (st.model.roles.len() as i32) * row_h;
    let inner_h = list_h - b * 2;
    let max_scroll = (total_h - inner_h).max(0);
    st.roles_scroll = st.roles_scroll.clamp(0, max_scroll);

    let sb_w = sc(12, scale);
    let sb = VScrollbar::compute(
        x + w - b - sb_w,
        list_y + b,
        sb_w,
        inner_h,
        inner_h,
        total_h,
        st.roles_scroll,
        sc(22, scale),
        sc(14, scale),
    );
    let content_w = if sb.is_some() { w - b * 2 - sb_w } else { w - b * 2 };

    let mini_sz = sc(20, scale);
    let (ra, _, rlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    for (idx, rp) in st.model.roles.iter().enumerate() {
        let ry = list_y + b + (idx as i32) * row_h - st.roles_scroll;
        if ry + row_h <= list_y + b || ry >= list_y + list_h - b {
            continue;
        }
        let vis_top = ry.max(list_y + b);
        let vis_bot = (ry + row_h).min(list_y + list_h - b);
        let vis_h = vis_bot - vis_top;
        if vis_h <= 0 {
            continue;
        }
        let selected = idx == st.selected_role;
        let rid = format!("role:{idx}");
        let hov = st.hover_id.as_deref() == Some(rid.as_str());
        if selected {
            surf.fill_rect(x + b, vis_top, content_w, vis_h, pal.accent);
        } else if hov {
            surf.fill_rect(x + b, vis_top, content_w, vis_h, pal.tab_hover);
        }

        // Mini real cursor preview icon on the left
        let icon_x = x + b + sc(8, scale);
        let icon_y = ry + (row_h - mini_sz) / 2;
        if let Some(ref img) = rp.image {
            if icon_y >= list_y + b && icon_y + mini_sz <= list_y + list_h - b {
                blit_xcursor_centered(surf, img, icon_x, icon_y, mini_sz, mini_sz);
            }
        }
        let label = if rp.image.is_some() {
            rp.role.to_string()
        } else {
            format!("{}  (not in scheme)", rp.role)
        };
        let tc = if selected {
            pal.accent_text
        } else if rp.image.is_some() {
            pal.text
        } else {
            pal.disabled
        };
        let ty = ry + (row_h - rlh) / 2 + ra;
        if ty - ra >= list_y + b && ty <= list_y + list_h - b {
            surf.draw_text(
                text,
                icon_x + mini_sz + sc(8, scale),
                ty,
                x + b + content_w - sc(6, scale),
                &label,
                12.0,
                scale,
                FontRole::UiRegular,
                tc,
            );
        }
        lay.hits.push(MpHit {
            id: rid,
            x: x + b,
            y: vis_top,
            w: content_w,
            h: vis_h,
            cursor: CursorKind::Pointer,
        });
    }

    if let Some(sb) = sb {
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
        surf.fill_rect(
            sb.track_x + sc(2, scale),
            sb.thumb_y,
            (sb.track_w - sc(4, scale)).max(2),
            sb.thumb_h,
            pal.scroll_thumb,
        );
        lay.roles_sb = Some(sb);
    }

    // Footer note
    let (na, _, _) = text.line_metrics(11.0, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        x,
        list_y + list_h + sc(6, scale) + na,
        x + w,
        "Click a cursor role to inspect its real bitmap preview. Press Apply or OK to activate.",
        11.0,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_tab_options(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &MpPalette,
    st: &MpUiState,
    lay: &mut MpLayout,
    x: i32,
    y: i32,
    w: i32,
    scale: f32,
) {
    let pad = sc(10, scale);
    let gap = sc(10, scale);
    let (la, _, llh) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    // Group 1: Motion
    let g1_h = sc(140, scale);
    draw_group_box(surf, text, pal, x, y, w, g1_h, "Motion", scale);
    let mut cy = y + sc(20, scale);
    surf.draw_text(
        text,
        x + pad,
        cy + la,
        x + w - pad,
        "Select a pointer speed:",
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    cy += llh + sc(6, scale);

    let slow_w = text.measure_width("Slow", 11.5, scale, FontRole::UiRegular);
    let fast_w = text.measure_width("Fast", 11.5, scale, FontRole::UiRegular);
    let (sa, _, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        x + pad,
        cy + sc(2, scale) + sa,
        x + pad + slow_w + sc(4, scale),
        "Slow",
        11.5,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    let sl_x = x + pad + slow_w + sc(10, scale);
    let sl_w = (w - pad * 2 - slow_w - fast_w - sc(20, scale)).max(sc(100, scale));
    draw_slider(
        surf,
        &mut lay.hits,
        &mut lay.sliders,
        pal,
        "speed",
        sl_x,
        cy,
        sl_w,
        sc(22, scale),
        1,
        MOUSE_NOTCHES,
        1,
        st.model.draft.speed_notch,
        false,
        MOUSE_NOTCHES as usize,
        st.model.caps.pointer_ok,
        st.hover_id.as_deref() == Some("slider:speed") || st.dragging_slider == Some("speed"),
        scale,
    );
    surf.draw_text(
        text,
        sl_x + sl_w + sc(10, scale),
        cy + sc(2, scale) + sa,
        x + w - pad,
        "Fast",
        11.5,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    cy += sc(28, scale);

    let prec_h = draw_checkbox(
        surf,
        text,
        &mut lay.hits,
        pal,
        "chk:precision",
        "Enhance pointer precision",
        st.model.draft.adaptive_profile,
        st.model.caps.pointer_ok,
        st.hover_id.as_deref() == Some("chk:precision"),
        x + pad,
        cy,
        w - pad * 2,
        scale,
    );
    cy += prec_h + sc(6, scale);
    let spd = sys_backends::notch_to_speed(st.model.draft.speed_notch);
    let spd_desc = if !st.model.caps.pointer_note.is_empty() {
        st.model.caps.pointer_note.clone()
    } else {
        format!(
            "Speed {spd:+.1} ({}/11), {}",
            st.model.draft.speed_notch,
            if st.model.draft.adaptive_profile {
                "Adaptive acceleration (libinput)"
            } else {
                "Flat profile (no pointer acceleration)"
            }
        )
    };
    draw_wrapped_text(surf, text, x + pad, cy, w - pad * 2, &spd_desc, 11.0, pal.dim, scale);

    // Group 2: Snap To (honestly disabled on X11)
    let g2_y = y + g1_h + gap;
    let g2_h = sc(68, scale);
    draw_group_box(surf, text, pal, x, g2_y, w, g2_h, "Snap To", scale);
    let snap_h = draw_checkbox(
        surf,
        text,
        &mut lay.hits,
        pal,
        "chk:snap_disabled",
        "Automatically move pointer to the default button in a dialog",
        false,
        false,
        false,
        x + pad,
        g2_y + sc(20, scale),
        w - pad * 2,
        scale,
    );
    draw_wrapped_text(
        surf,
        text,
        x + pad + sc(21, scale),
        g2_y + sc(22, scale) + snap_h + sc(2, scale),
        w - pad * 2 - sc(21, scale),
        "Not available on X11 (the window manager does not warp pointers to dialog buttons).",
        10.5,
        pal.dim,
        scale,
    );

    // Group 3: Visibility
    let g3_y = g2_y + g2_h + gap;
    let g3_h = sc(148, scale);
    draw_group_box(surf, text, pal, x, g3_y, w, g3_h, "Visibility", scale);
    let mut vy = g3_y + sc(20, scale);
    let h1 = draw_checkbox(
        surf,
        text,
        &mut lay.hits,
        pal,
        "chk:trails_disabled",
        "Display pointer trails",
        false,
        false,
        false,
        x + pad,
        vy,
        w - pad * 2,
        scale,
    );
    vy += h1 + sc(2, scale);
    vy = draw_wrapped_text(
        surf,
        text,
        x + pad + sc(21, scale),
        vy,
        w - pad * 2 - sc(21, scale),
        "Not supported on X11 (the display server renders a single hardware cursor sprite).",
        10.5,
        pal.dim,
        scale,
    ) + sc(6, scale);

    let h2 = draw_checkbox(
        surf,
        text,
        &mut lay.hits,
        pal,
        "chk:hide_disabled",
        "Hide pointer while typing",
        false,
        false,
        false,
        x + pad,
        vy,
        w - pad * 2,
        scale,
    );
    vy += h2 + sc(2, scale);
    vy = draw_wrapped_text(
        surf,
        text,
        x + pad + sc(21, scale),
        vy,
        w - pad * 2 - sc(21, scale),
        "No pointer-hiding daemon (such as unclutter or xbanish) is managed here.",
        10.5,
        pal.dim,
        scale,
    ) + sc(6, scale);

    let h3 = draw_checkbox(
        surf,
        text,
        &mut lay.hits,
        pal,
        "chk:find_cursor",
        "Show location of pointer when I press the CTRL key",
        st.model.draft.find_cursor,
        st.model.caps.find_cursor_ok,
        st.hover_id.as_deref() == Some("chk:find_cursor"),
        x + pad,
        vy,
        w - pad * 2,
        scale,
    );
    if !st.model.caps.find_cursor_note.is_empty() {
        draw_wrapped_text(
            surf,
            text,
            x + pad + sc(21, scale),
            vy + h3 + sc(2, scale),
            w - pad * 2 - sc(21, scale),
            &st.model.caps.find_cursor_note,
            10.5,
            pal.dim,
            scale,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_tab_wheel(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &MpPalette,
    st: &MpUiState,
    lay: &mut MpLayout,
    x: i32,
    y: i32,
    w: i32,
    scale: f32,
) {
    let pad = sc(10, scale);
    let b = sc(1, scale).max(1);
    let (la, _, llh) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    // Group 1: Vertical Scrolling
    let g1_h = sc(226, scale);
    draw_group_box(surf, text, pal, x, y, w, g1_h, "Vertical Scrolling", scale);
    let wheel_ok = st.model.caps.scroll_ok;
    let mut cy = y + sc(22, scale);
    let en_h = draw_checkbox(
        surf,
        text,
        &mut lay.hits,
        pal,
        "chk:scroll_enabled",
        "Enable custom wheel scroll scaling",
        st.model.draft.scroll_enabled,
        wheel_ok,
        st.hover_id.as_deref() == Some("chk:scroll_enabled"),
        x + pad,
        cy,
        w - pad * 2,
        scale,
    );
    cy += en_h + sc(12, scale);

    let sub_en = wheel_ok && st.model.draft.scroll_enabled;
    let tc = if sub_en { pal.text } else { pal.disabled };
    surf.draw_text(
        text,
        x + pad,
        cy + la,
        x + w - pad,
        "The following number of lines at a time:",
        12.0,
        scale,
        FontRole::UiRegular,
        tc,
    );
    cy += llh + sc(8, scale);

    // Numeric stepper: [-] [ N ] [+] (1..20)
    let st_x = x + pad + sc(14, scale);
    let st_h = sc(26, scale);
    let btn_w = sc(28, scale);
    let val_w = sc(56, scale);
    draw_button(
        surf,
        text,
        &mut lay.hits,
        pal,
        "btn:wheel_dec",
        "-",
        st_x,
        cy,
        btn_w,
        st_h,
        sub_en && st.model.draft.scroll_lines > WHEEL_MIN,
        false,
        st.hover_id.as_deref() == Some("btn:wheel_dec"),
        scale,
    );
    let vx = st_x + btn_w + sc(4, scale);
    surf.fill_rect(vx, cy, val_w, st_h, pal.field);
    surf.stroke_rect(
        vx,
        cy,
        val_w,
        st_h,
        b,
        if sub_en {
            pal.field_border
        } else {
            pal.button_disabled_border
        },
    );
    let vtxt = st.model.draft.scroll_lines.to_string();
    let vw = text.measure_width(&vtxt, 12.5, scale, FontRole::UiRegular);
    let (va, _, vlh) = text.line_metrics(12.5, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        vx + (val_w - vw) / 2,
        cy + (st_h - vlh) / 2 + va,
        vx + val_w - sc(2, scale),
        &vtxt,
        12.5,
        scale,
        FontRole::UiRegular,
        tc,
    );
    draw_button(
        surf,
        text,
        &mut lay.hits,
        pal,
        "btn:wheel_inc",
        "+",
        vx + val_w + sc(4, scale),
        cy,
        btn_w,
        st_h,
        sub_en && st.model.draft.scroll_lines < WHEEL_MAX,
        false,
        st.hover_id.as_deref() == Some("btn:wheel_inc"),
        scale,
    );
    surf.draw_text(
        text,
        vx + val_w + btn_w + sc(14, scale),
        cy + (st_h - llh) / 2 + la,
        x + w - pad,
        &format!("({WHEEL_MIN}..{WHEEL_MAX} lines per notch)"),
        11.0,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );
    cy += st_h + sc(14, scale);

    let mo_h = draw_checkbox(
        surf,
        text,
        &mut lay.hits,
        pal,
        "chk:scroll_mod_once",
        "One step per notch while holding Ctrl / Alt / Shift",
        st.model.draft.scroll_modifier_once,
        sub_en,
        st.hover_id.as_deref() == Some("chk:scroll_mod_once"),
        x + pad,
        cy,
        w - pad * 2,
        scale,
    );
    cy += mo_h + sc(10, scale);

    let w_note = if st.model.caps.scroll_status.is_empty() {
        "Configured via nfua-scroll (per-application rules remain unchanged).".into()
    } else {
        format!("Wheel helper: {}.", st.model.caps.scroll_status)
    };
    draw_wrapped_text(surf, text, x + pad, cy, w - pad * 2, &w_note, 11.0, pal.dim, scale);

    // Group 2: Horizontal Scrolling
    let g2_y = y + g1_h + sc(10, scale);
    let g2_h = sc(84, scale);
    draw_group_box(surf, text, pal, x, g2_y, w, g2_h, "Horizontal Scrolling", scale);
    let hy = draw_wrapped_text(
        surf,
        text,
        x + pad,
        g2_y + sc(20, scale),
        w - pad * 2,
        "Tilt the wheel to scroll horizontally:",
        12.0,
        pal.disabled,
        scale,
    );
    draw_wrapped_text(
        surf,
        text,
        x + pad,
        hy + sc(4, scale),
        w - pad * 2,
        "Horizontal wheel tilt is passed straight through to each application; the wheel helper only scales vertical scrolling.",
        11.0,
        pal.dim,
        scale,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_tab_hardware(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &MpPalette,
    st: &mut MpUiState,
    lay: &mut MpLayout,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
) {
    let pad = sc(10, scale);
    let b = sc(1, scale).max(1);
    let (la, _, llh) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    surf.draw_text(text, x, y + la, x + w, "Devices:", 12.0, scale, FontRole::UiRegular, pal.text);
    let tbl_y = y + llh + sc(4, scale);
    let tbl_h = sc(152, scale);
    surf.fill_rect(x, tbl_y, w, tbl_h, pal.field);
    surf.stroke_rect(x, tbl_y, w, tbl_h, b, pal.field_border);
    lay.hw_rect = Some((x, tbl_y, w, tbl_h));

    // Table header
    let hdr_h = sc(22, scale);
    surf.fill_rect(x + b, tbl_y + b, w - b * 2, hdr_h, pal.pane_bg);
    surf.fill_rect(x + b, tbl_y + b + hdr_h - b, w - b * 2, b, pal.line);

    let col_name_w = sc(212, scale);
    let col_type_w = sc(108, scale);
    let col_stat_x = x + b + col_name_w + col_type_w;
    let (ha, _, hlh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let hy = tbl_y + b + (hdr_h - hlh) / 2 + ha;
    surf.draw_text(
        text,
        x + b + sc(6, scale),
        hy,
        x + b + col_name_w - sc(4, scale),
        "Name",
        11.5,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );
    surf.fill_rect(x + b + col_name_w, tbl_y + b, b, hdr_h, pal.line);
    surf.draw_text(
        text,
        x + b + col_name_w + sc(6, scale),
        hy,
        col_stat_x - sc(4, scale),
        "Type",
        11.5,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );
    surf.fill_rect(col_stat_x, tbl_y + b, b, hdr_h, pal.line);
    surf.draw_text(
        text,
        col_stat_x + sc(6, scale),
        hy,
        x + w - b - sc(4, scale),
        "Status",
        11.5,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );

    // Table rows
    let body_y = tbl_y + b + hdr_h;
    let body_h = (tbl_h - b * 2 - hdr_h).max(sc(20, scale));
    let row_h = sc(24, scale);
    let total_h = (st.model.devices.len() as i32) * row_h;
    let max_scroll = (total_h - body_h).max(0);
    st.hw_scroll = st.hw_scroll.clamp(0, max_scroll);

    let sb_w = sc(12, scale);
    let sb = VScrollbar::compute(
        x + w - b - sb_w,
        body_y,
        sb_w,
        body_h,
        body_h,
        total_h,
        st.hw_scroll,
        sc(20, scale),
        sc(14, scale),
    );
    let content_w = if sb.is_some() { w - b * 2 - sb_w } else { w - b * 2 };

    if st.model.devices.is_empty() {
        surf.draw_text(
            text,
            x + sc(8, scale),
            body_y + sc(10, scale) + ha,
            x + w - sc(8, scale),
            "No pointer devices detected.",
            11.5,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
    } else {
        for (idx, dev) in st.model.devices.iter().enumerate() {
            let ry = body_y + (idx as i32) * row_h - st.hw_scroll;
            if ry + row_h <= body_y || ry >= body_y + body_h {
                continue;
            }
            let vis_top = ry.max(body_y);
            let vis_bot = (ry + row_h).min(body_y + body_h);
            let vis_h = vis_bot - vis_top;
            if vis_h <= 0 {
                continue;
            }
            let selected = idx == st.selected_device;
            let did = format!("dev:{idx}");
            let hov = st.hover_id.as_deref() == Some(did.as_str());
            if selected {
                surf.fill_rect(x + b, vis_top, content_w, vis_h, pal.accent);
            } else if hov {
                surf.fill_rect(x + b, vis_top, content_w, vis_h, pal.tab_hover);
            }
            let tc = if selected { pal.accent_text } else { pal.text };
            let ty = ry + (row_h - hlh) / 2 + ha;
            if ty - ha >= body_y && ty <= body_y + body_h {
                let n_el = text.elide_right(
                    &dev.name,
                    col_name_w - sc(10, scale),
                    11.5,
                    scale,
                    FontRole::UiRegular,
                );
                let t_el = text.elide_right(
                    &dev.dev_type,
                    col_type_w - sc(10, scale),
                    11.5,
                    scale,
                    FontRole::UiRegular,
                );
                surf.draw_text(
                    text,
                    x + b + sc(6, scale),
                    ty,
                    x + b + col_name_w - sc(4, scale),
                    &n_el,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    tc,
                );
                surf.draw_text(
                    text,
                    x + b + col_name_w + sc(6, scale),
                    ty,
                    col_stat_x - sc(4, scale),
                    &t_el,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    tc,
                );
                let st_col = if selected {
                    pal.accent_text
                } else if dev.status == "Working" {
                    pal.ok
                } else {
                    pal.dim
                };
                surf.draw_text(
                    text,
                    col_stat_x + sc(6, scale),
                    ty,
                    x + b + content_w - sc(4, scale),
                    &dev.status,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    st_col,
                );
            }
            lay.hits.push(MpHit {
                id: did,
                x: x + b,
                y: vis_top,
                w: content_w,
                h: vis_h,
                cursor: CursorKind::Pointer,
            });
        }
    }

    if let Some(sb) = sb {
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
        surf.fill_rect(
            sb.track_x + sc(2, scale),
            sb.thumb_y,
            (sb.track_w - sc(4, scale)).max(2),
            sb.thumb_h,
            pal.scroll_thumb,
        );
        lay.hw_sb = Some(sb);
    }

    // Group: Device Properties summary
    let props_y = tbl_y + tbl_h + sc(10, scale);
    let btn_h = sc(24, scale);
    let props_h = (y + h - btn_h - sc(8, scale) - props_y).max(sc(110, scale));
    draw_group_box(surf, text, pal, x, props_y, w, props_h, "Device Properties", scale);

    let sel = st.model.devices.get(st.selected_device);
    let label_col = sc(86, scale);
    let mut py = props_y + sc(20, scale);
    let rows: [(&str, String); 4] = if let Some(d) = sel {
        [
            ("Name:", d.name.clone()),
            ("Location:", format!("{} (ID {})", d.node, d.id)),
            (
                "Device status:",
                if d.status == "Working" {
                    "This device is working properly.".into()
                } else {
                    "This device is currently disabled.".into()
                },
            ),
            ("Properties:", d.props_summary.clone()),
        ]
    } else {
        [
            ("Name:", "—".into()),
            ("Location:", "—".into()),
            ("Device status:", "No pointing device selected.".into()),
            ("Properties:", "—".into()),
        ]
    };
    for (k, v) in rows {
        if py + llh > props_y + props_h - sc(6, scale) {
            break;
        }
        surf.draw_text(
            text,
            x + pad,
            py + ha,
            x + pad + label_col,
            k,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        let vx = x + pad + label_col + sc(4, scale);
        let vw = w - pad * 2 - label_col - sc(4, scale);
        let next_y = draw_wrapped_text(surf, text, vx, py, vw, &v, 11.5, pal.text, scale);
        py = next_y + sc(4, scale);
    }

    let prop_btn_w = sc(96, scale);
    let prop_btn_y = y + h - btn_h;
    draw_button(
        surf,
        text,
        &mut lay.hits,
        pal,
        "btn:dev_props",
        "Properties...",
        x + w - prop_btn_w,
        prop_btn_y,
        prop_btn_w,
        btn_h,
        sel.is_some() && st.model.caps.devmgr_available,
        false,
        st.hover_id.as_deref() == Some("btn:dev_props"),
        scale,
    );
}

/// Rows a dropdown list shows before it scrolls.
const DD_MAX_ROWS: usize = 8;

/// Initial scroll offset of an opened dropdown: the current choice is in view (three rows
/// from the top when possible), never scrolled past the last row.
fn dd_initial_scroll(cur_idx: usize, len: usize, row_h: i32) -> i32 {
    let max_scroll = (len.saturating_sub(DD_MAX_ROWS) as i32) * row_h;
    ((cur_idx.saturating_sub(3) as i32) * row_h).clamp(0, max_scroll.max(0))
}

#[allow(clippy::too_many_arguments)]
fn render_open_dropdown(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &MpPalette,
    dd: &MpOpenDropdown,
    hover_id: Option<&str>,
    lay: &mut MpLayout,
    win_h: i32,
    scale: f32,
) {
    let b = sc(1, scale).max(1);
    let row_h = sc(24, scale);
    let vis_rows = dd.options.len().min(DD_MAX_ROWS).max(1);
    let box_h = (vis_rows as i32) * row_h + b * 2;
    let box_y = if dd.y + box_h + sc(4, scale) <= win_h {
        dd.y
    } else {
        (dd.y - box_h - sc(26, scale)).max(sc(4, scale))
    };

    surf.fill_rect(dd.x, box_y, dd.w, box_h, pal.field);
    stroke_round_rect(surf, dd.x, box_y, dd.w, box_h, 0.0, b as f32, pal.accent);
    lay.dd_rect = Some((dd.x, box_y, dd.w, box_h));

    let inner_h = box_h - b * 2;
    let total_h = (dd.options.len() as i32) * row_h;
    let sb_w = sc(10, scale);
    let sb = VScrollbar::compute(
        dd.x + dd.w - b - sb_w,
        box_y + b,
        sb_w,
        inner_h,
        inner_h,
        total_h,
        dd.scroll,
        sc(18, scale),
        sc(12, scale),
    );
    let content_w = if sb.is_some() {
        dd.w - b * 2 - sb_w
    } else {
        dd.w - b * 2
    };

    let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    for (idx, (val, lbl)) in dd.options.iter().enumerate() {
        let ry = box_y + b + (idx as i32) * row_h - dd.scroll;
        if ry + row_h <= box_y + b || ry >= box_y + box_h - b {
            continue;
        }
        let vis_top = ry.max(box_y + b);
        let vis_bot = (ry + row_h).min(box_y + box_h - b);
        let vis_h = vis_bot - vis_top;
        if vis_h <= 0 {
            continue;
        }
        let oid = format!("ddopt:{idx}");
        let selected = val == &dd.current;
        let hov = hover_id == Some(oid.as_str());
        if selected {
            surf.fill_rect(dd.x + b, vis_top, content_w, vis_h, pal.accent);
        } else if hov {
            surf.fill_rect(dd.x + b, vis_top, content_w, vis_h, pal.tab_hover);
        }
        let ty = ry + (row_h - lh) / 2 + asc;
        if ty - asc >= box_y + b && ty <= box_y + box_h - b {
            let el = text.elide_right(lbl, content_w - sc(12, scale), 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                dd.x + b + sc(6, scale),
                ty,
                dd.x + b + content_w - sc(6, scale),
                &el,
                12.0,
                scale,
                FontRole::UiRegular,
                if selected { pal.accent_text } else { pal.text },
            );
        }
        lay.hits.push(MpHit {
            id: oid,
            x: dd.x + b,
            y: vis_top,
            w: content_w,
            h: vis_h,
            cursor: CursorKind::Pointer,
        });
    }

    if let Some(sb) = sb {
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
        surf.fill_rect(
            sb.track_x + sc(2, scale),
            sb.thumb_y,
            (sb.track_w - sc(4, scale)).max(2),
            sb.thumb_h,
            pal.scroll_thumb,
        );
        lay.dd_sb = Some(sb);
    }
}

// ---------------------------------------------------------------------------
// Interaction Dispatch
// ---------------------------------------------------------------------------

fn handle_click(
    st: &mut MpUiState,
    lay: &MpLayout,
    mx: i32,
    my: i32,
    timestamp_ms: u64,
    scale: f32,
) -> (bool, bool) {
    // Returns (need_repaint, should_close)
    // 1. Open dropdown gets priority
    if st.open_dd.is_some() {
        if let Some(sb) = lay.dd_sb {
            if let Some((grab, jump)) = sb.on_press(mx, my) {
                if let (Some(j), Some(ref mut dd)) = (jump, &mut st.open_dd) {
                    dd.scroll = j;
                }
                st.dragging_sb = Some(("dd", grab));
                return (true, false);
            }
        }
        if let Some(hit) = lay
            .hits
            .iter()
            .rev()
            .find(|h| h.id.starts_with("ddopt:") && h.contains(mx, my))
        {
            if let Some(idx) = hit
                .id
                .strip_prefix("ddopt:")
                .and_then(|s| s.parse::<usize>().ok())
            {
                if let Some(dd) = st.open_dd.take() {
                    if let Some((val, _)) = dd.options.get(idx) {
                        match dd.kind {
                            MpDropdownKind::Scheme => st.model.set_cursor_theme(val.clone()),
                            MpDropdownKind::Size => {
                                if let Ok(sz) = val.parse::<u32>() {
                                    st.model.set_cursor_size(sz);
                                }
                            }
                        }
                    }
                }
                return (true, false);
            }
        }
        // Clicked outside dropdown -> close it
        st.open_dd = None;
        return (true, false);
    }

    // 2. Scrollbars
    if let Some(sb) = lay.roles_sb {
        if let Some((grab, jump)) = sb.on_press(mx, my) {
            if let Some(j) = jump {
                st.roles_scroll = j;
            }
            st.dragging_sb = Some(("roles", grab));
            return (true, false);
        }
    }
    if let Some(sb) = lay.hw_sb {
        if let Some((grab, jump)) = sb.on_press(mx, my) {
            if let Some(j) = jump {
                st.hw_scroll = j;
            }
            st.dragging_sb = Some(("hw", grab));
            return (true, false);
        }
    }

    // 3. Sliders (press + drag)
    for sl in &lay.sliders {
        if sl.contains(mx, my) {
            let v = sl.value_for_x(mx);
            match sl.id {
                "dclick" => st.model.draft.double_click_ms = v,
                "speed" => st.model.draft.speed_notch = v,
                _ => {}
            }
            st.dragging_slider = Some(sl.id);
            return (true, false);
        }
    }

    // 4. Normal hits (top-most first)
    let Some(hit) = lay.hits.iter().rev().find(|h| h.contains(mx, my)).cloned() else {
        return (false, false);
    };
    let id = hit.id.as_str();
    if let Some(t) = id.strip_prefix("tab:").and_then(MouseTab::parse) {
        st.set_tab(t);
        return (true, false);
    }
    match id {
        "chk:left_handed" => {
            st.model.draft.left_handed = !st.model.draft.left_handed;
            (true, false)
        }
        "test:folder" => {
            st.folder.on_press(timestamp_ms, st.model.draft.double_click_ms);
            (true, false)
        }
        "chk:middle_paste" => {
            st.model.draft.middle_paste = !st.model.draft.middle_paste;
            (true, false)
        }
        "chk:precision" => {
            st.model.draft.adaptive_profile = !st.model.draft.adaptive_profile;
            (true, false)
        }
        "chk:find_cursor" => {
            st.model.draft.find_cursor = !st.model.draft.find_cursor;
            (true, false)
        }
        "chk:scroll_enabled" => {
            st.model.draft.scroll_enabled = !st.model.draft.scroll_enabled;
            (true, false)
        }
        "chk:scroll_mod_once" => {
            st.model.draft.scroll_modifier_once = !st.model.draft.scroll_modifier_once;
            (true, false)
        }
        "btn:wheel_dec" => {
            st.model.draft.scroll_lines =
                (st.model.draft.scroll_lines - 1).clamp(WHEEL_MIN, WHEEL_MAX);
            (true, false)
        }
        "btn:wheel_inc" => {
            st.model.draft.scroll_lines =
                (st.model.draft.scroll_lines + 1).clamp(WHEEL_MIN, WHEEL_MAX);
            (true, false)
        }
        "dd:scheme" => {
            let options: Vec<(String, String)> = st
                .model
                .themes
                .iter()
                .map(|t| {
                    let lbl = if t.display_name == t.name {
                        t.name.clone()
                    } else {
                        format!("{} ({})", t.display_name, t.name)
                    };
                    (t.name.clone(), lbl)
                })
                .collect();
            let cur_idx = options
                .iter()
                .position(|(k, _)| k == &st.model.draft.cursor_theme)
                .unwrap_or(0);
            let scroll = dd_initial_scroll(cur_idx, options.len(), sc(24, scale));
            st.open_dd = Some(MpOpenDropdown {
                kind: MpDropdownKind::Scheme,
                x: hit.x,
                y: hit.y + hit.h,
                w: hit.w,
                scroll,
                options,
                current: st.model.draft.cursor_theme.clone(),
            });
            (true, false)
        }
        "dd:size" => {
            let options: Vec<(String, String)> = st
                .model
                .sizes
                .iter()
                .map(|&s| (s.to_string(), format!("{s} px")))
                .collect();
            let cur = st.model.draft.cursor_size.to_string();
            let cur_idx = options.iter().position(|(k, _)| *k == cur).unwrap_or(0);
            let scroll = dd_initial_scroll(cur_idx, options.len(), sc(24, scale));
            st.open_dd = Some(MpOpenDropdown {
                kind: MpDropdownKind::Size,
                x: hit.x,
                y: hit.y + hit.h,
                w: hit.w.max(sc(86, scale)),
                scroll,
                options,
                current: st.model.draft.cursor_size.to_string(),
            });
            (true, false)
        }
        "btn:use_default" => {
            st.model.use_default_pointers();
            st.message = "Reset pointer scheme to default (click Apply or OK to save).".into();
            st.message_err = false;
            (true, false)
        }
        "btn:dev_props" => {
            if let Some(dev) = st.model.devices.get(st.selected_device) {
                st.message = backends::spawn_external("nfua-devmgr", &["--device", &dev.name]);
                st.message_err = false;
            }
            (true, false)
        }
        "btn:apply" => {
            st.do_apply();
            (true, false)
        }
        "btn:ok" => {
            if st.do_apply() {
                (true, true)
            } else {
                (true, false)
            }
        }
        "btn:cancel" => {
            st.model.discard();
            (false, true)
        }
        _ => {
            if let Some(idx) = id
                .strip_prefix("role:")
                .and_then(|s| s.parse::<usize>().ok())
            {
                if idx < st.model.roles.len() {
                    st.selected_role = idx;
                    return (true, false);
                }
            }
            if let Some(idx) = id
                .strip_prefix("dev:")
                .and_then(|s| s.parse::<usize>().ok())
            {
                if idx < st.model.devices.len() {
                    st.selected_device = idx;
                    return (true, false);
                }
            }
            (false, false)
        }
    }
}

/// `dir` follows `WheelCoalescer::dir_from_button`: `> 0` = wheel up (towards the top of
/// a list), `< 0` = wheel down.
fn handle_wheel(st: &mut MpUiState, lay: &MpLayout, mx: i32, my: i32, dir: i32, scale: f32) -> bool {
    let step = -sc(32, scale) * dir.signum();
    if let (Some(ref mut dd), Some((x, y, w, h))) = (&mut st.open_dd, lay.dd_rect) {
        if mx >= x && mx < x + w && my >= y && my < y + h {
            let max_s = lay.dd_sb.map(|s| s.max_scroll).unwrap_or(0);
            let next = (dd.scroll + step).clamp(0, max_s);
            if next != dd.scroll {
                dd.scroll = next;
                return true;
            }
        }
        return false;
    }
    if let Some((x, y, w, h)) = lay.roles_rect {
        if mx >= x && mx < x + w && my >= y && my < y + h {
            let max_s = lay.roles_sb.map(|s| s.max_scroll).unwrap_or(0);
            let next = (st.roles_scroll + step).clamp(0, max_s);
            if next != st.roles_scroll {
                st.roles_scroll = next;
                return true;
            }
        }
    }
    if let Some((x, y, w, h)) = lay.hw_rect {
        if mx >= x && mx < x + w && my >= y && my < y + h {
            let max_s = lay.hw_sb.map(|s| s.max_scroll).unwrap_or(0);
            let next = (st.hw_scroll + step).clamp(0, max_s);
            if next != st.hw_scroll {
                st.hw_scroll = next;
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// CLI Hook Handling for `--mouse`
// ---------------------------------------------------------------------------

/// Handle `--status`, `--quit`, `--keys`, `--get`, `--set` for `nfua-mouseprops` when `--mouse`
/// is passed on the command line (never colliding with `nfua-settings`).
pub fn handle_mouse_cli_hooks(args: &[String]) -> Option<i32> {
    let sock = ipc::socket_path(MP_APP_ID, false);
    let cfg = backends::own_cfg_path();
    let keys = KeyTable::new();
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    cli::run_hooks(
        args,
        MP_APP_ID,
        &keys,
        Some(&sock),
        &cfg,
        false,
        || {
            let th = theme::current_theme();
            let mut m = Map::new();
            m.insert("running".into(), json!(false));
            m.insert("visible".into(), json!(false));
            m.insert("page".into(), json!("mouse-properties"));
            m.insert("resident".into(), json!(false));
            m.insert(
                "theme".into(),
                json!(if th.apps_mode == ThemeMode::Light {
                    "light"
                } else {
                    "dark"
                }),
            );
            m.insert("has_light".into(), json!(true));
            m
        },
        || ipc::lock_pid(MP_APP_ID),
        &mut out,
        &mut err,
    )
}

// ---------------------------------------------------------------------------
// Standalone X11 Event Loop Entrypoint
// ---------------------------------------------------------------------------

pub fn run_mouseprops_gui(
    initial_tab: MouseTab,
    standalone: bool,
    shot_path: Option<PathBuf>,
) -> i32 {
    shm_surface::configure_glibc_allocator();
    install_mp_signals();
    MP_STOP.store(false, Ordering::SeqCst);

    let sock_path = ipc::socket_path(MP_APP_ID, false);
    let _inst_lock: Option<InstanceLock>;
    let mut ipc_server: Option<LineServer>;

    if !standalone && shot_path.is_none() {
        match InstanceLock::acquire_app(MP_APP_ID) {
            Ok(Some(lock)) => {
                _inst_lock = Some(lock);
                ipc_server = LineServer::bind(&sock_path).ok().flatten();
            }
            Ok(None) => {
                let req = format!("SHOW\t{}", initial_tab.id());
                if let AskResult::Reply(_) = ipc::ask(&sock_path, &req, Duration::from_secs(3)) {
                    return 0;
                }
                _inst_lock = None;
                ipc_server = None;
            }
            Err(_) => {
                _inst_lock = None;
                ipc_server = None;
            }
        }
    } else {
        _inst_lock = None;
        ipc_server = None;
    }

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-mouseprops: X11 connection failed: {e}");
            return 1;
        }
    };
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let pkeys = PhysicalKeys::from_connection(&conn);

    let def_pw = sc(MP_WIN_W, scale).max(400) as u32;
    let def_ph = sc(MP_WIN_H, scale).max(440) as u32;
    let min_pw = sc(420, scale).max(380) as u32;
    let min_ph = sc(480, scale).max(420) as u32;

    let geom_store = WindowGeomStore::for_app("settings").ok();
    let saved = if shot_path.is_some() {
        SavedGeom::new(120, 90, def_pw, def_ph, false, scale)
    } else {
        geom_store
            .as_ref()
            .and_then(|gs| gs.load("mouse-properties", scale))
            .unwrap_or_else(|| SavedGeom::new(120, 90, def_pw, def_ph, false, scale))
    };
    let (wx, wy, mut cur_w, mut cur_h) = window_geom::clamp_client_to_workarea(
        &conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_pw, min_ph,
    );

    let Ok(win_ctx) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        cur_w,
        cur_h,
        min_pw,
        min_ph,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) else {
        eprintln!("nfua-mouseprops: failed to create X11 window");
        return 1;
    };
    let win = win_ctx.window;
    let root = win_ctx.root;
    let gc = win_ctx.gc;
    let depth = win_ctx.depth;
    let wm_delete = win_ctx.wm_delete_window;

    window_geom::set_window_title(&conn, win, "Mouse Properties");
    window_geom::set_wm_class(&conn, win, MP_APP_ID, MP_APP_ID);

    let font_mode = match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    };
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("nfua-settings-rs --mouse: no usable font engine (FreeType / fontconfig missing)");
        return 1;
    };
    text.set_mode(font_mode);
    let mut surface = ShmSurface::new(&conn);
    surface.ensure_size(&conn, cur_w, cur_h);

    let model = MousePropsModel::load_live();
    let mut state = MpUiState::new(initial_tab, model);
    let mut layout = render_mouseprops(&mut surface, &mut text, &mut state, scale);

    let _ = conn.map_window(win);
    let _ = surface.present(&conn, win, gc, depth);
    let _ = conn.flush();

    if let Some(ref sp) = shot_path {
        let _ = surface.save_png(sp);
        println!(
            "{}",
            json!({
                "page": "mouse-properties",
                "tab": state.tab.id(),
                "shot": sp.display().to_string(),
            })
        );
        surface.release(&conn);
        return 0;
    }

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut cur_smoothing = theme::font_smoothing();
    let mut theme_watcher = FileWatcher::new(&[theme::theme_file(), theme::fonts_file()]).ok();

    let xfd = conn.stream().as_raw_fd();
    let ipc_fd = ipc_server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);
    let watch_fd = theme_watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let empty_keys = KeyTable::new();
    let started_at = Instant::now();
    shm_surface::trim_heap();

    while !MP_STOP.load(Ordering::SeqCst) {
        let mut need_repaint = false;

        // 1. Drain IPC requests
        if let Some(ref mut srv) = ipc_server {
            let mut should_quit = false;
            let mut raise_win = false;
            let _ = srv.poll_once(|line, _pid| {
                if line.trim() == ipc::PING {
                    return None;
                }
                let cur_tab = state.tab.id().to_string();
                let is_light = state.light;
                let hook_reply = cli::serve_hook(
                    line,
                    &empty_keys,
                    Map::new,
                    |_k, _v| Ok(()),
                    || {
                        let mut m = Map::new();
                        m.insert("running".into(), json!(true));
                        m.insert("visible".into(), json!(true));
                        m.insert("page".into(), json!("mouse-properties"));
                        m.insert("tab".into(), json!(cur_tab));
                        m.insert(
                            "theme".into(),
                            json!(if is_light { "light" } else { "dark" }),
                        );
                        m.insert("has_light".into(), json!(true));
                        m
                    },
                );
                if let Some(r) = hook_reply {
                    return Some(r);
                }
                let trimmed = line.trim();
                let (cmd, arg) = trimmed
                    .split_once('\t')
                    .map(|(c, a)| (c.trim(), a.trim()))
                    .unwrap_or((trimmed, ""));
                match cmd {
                    "QUIT" => {
                        should_quit = true;
                        Some("OK".into())
                    }
                    "SHOW" => {
                        state.reload_live();
                        if let Some(t) = MouseTab::parse(arg) {
                            state.set_tab(t);
                        }
                        raise_win = true;
                        need_repaint = true;
                        Some("OK".into())
                    }
                    _ => Some("OK".into()),
                }
            });
            if raise_win {
                window_geom::raise_and_activate(&conn, root, win);
            }
            if should_quit {
                MP_STOP.store(true, Ordering::SeqCst);
            }
        }

        // 2. Drain X11 events
        let mut last_motion: Option<(i32, i32)> = None;
        while let Some(ev) = conn.poll_for_event().ok().flatten() {
            match ev {
                Event::Expose(_) => need_repaint = true,
                Event::ConfigureNotify(e) if e.window == win => {
                    let nw = (e.width as u32).max(min_pw);
                    let nh = (e.height as u32).max(min_ph);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        surface.ensure_size(&conn, cur_w, cur_h);
                        need_repaint = true;
                    }
                }
                Event::ClientMessage(cm)
                    if wm_delete != 0 && cm.data.as_data32()[0] == wm_delete =>
                {
                    MP_STOP.store(true, Ordering::SeqCst);
                }
                Event::LeaveNotify(_) => {
                    if state.hover_id.is_some() {
                        state.hover_id = None;
                        cursors.set(&conn, win, CursorKind::Arrow);
                        need_repaint = true;
                    }
                }
                Event::MotionNotify(mn) => {
                    last_motion = Some((mn.event_x as i32, mn.event_y as i32));
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    state.dragging_slider = None;
                    state.dragging_sb = None;
                }
                Event::ButtonPress(bp) => {
                    let mx = bp.event_x as i32;
                    let my = bp.event_y as i32;
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if handle_wheel(&mut state, &layout, mx, my, dir, scale) {
                            need_repaint = true;
                        }
                    } else if bp.detail == 1 {
                        let ts = if bp.time > 0 {
                            bp.time as u64
                        } else {
                            started_at.elapsed().as_millis() as u64
                        };
                        let (rep, close) = handle_click(&mut state, &layout, mx, my, ts, scale);
                        if rep {
                            need_repaint = true;
                        }
                        if close {
                            MP_STOP.store(true, Ordering::SeqCst);
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    if sym == XK_ESCAPE {
                        if state.open_dd.is_some() {
                            state.open_dd = None;
                            need_repaint = true;
                        } else {
                            state.model.discard();
                            MP_STOP.store(true, Ordering::SeqCst);
                        }
                    } else if sym == XK_RETURN || sym == XK_KP_ENTER {
                        if state.open_dd.is_some() {
                            state.open_dd = None;
                            need_repaint = true;
                        } else if state.do_apply() {
                            MP_STOP.store(true, Ordering::SeqCst);
                        } else {
                            need_repaint = true;
                        }
                    } else if ctrl && sym == XK_TAB {
                        let next = if shift {
                            state.tab.prev()
                        } else {
                            state.tab.next()
                        };
                        state.set_tab(next);
                        need_repaint = true;
                    } else if sym == XK_UP {
                        if state.tab == MouseTab::Pointers && state.selected_role > 0 {
                            state.selected_role -= 1;
                            need_repaint = true;
                        } else if state.tab == MouseTab::Hardware && state.selected_device > 0 {
                            state.selected_device -= 1;
                            need_repaint = true;
                        }
                    } else if sym == XK_DOWN {
                        if state.tab == MouseTab::Pointers
                            && state.selected_role + 1 < state.model.roles.len()
                        {
                            state.selected_role += 1;
                            need_repaint = true;
                        } else if state.tab == MouseTab::Hardware
                            && state.selected_device + 1 < state.model.devices.len()
                        {
                            state.selected_device += 1;
                            need_repaint = true;
                        }
                    } else if ctrl && sym == XK_LEFT {
                        state.set_tab(state.tab.prev());
                        need_repaint = true;
                    } else if ctrl && sym == XK_RIGHT {
                        state.set_tab(state.tab.next());
                        need_repaint = true;
                    }
                }
                _ => {}
            }
        }

        // 3. Process coalesced pointer motion
        if let Some((mx, my)) = last_motion {
            if let Some(sl_id) = state.dragging_slider {
                if let Some(sl) = layout.sliders.iter().find(|s| s.id == sl_id) {
                    let v = sl.value_for_x(mx);
                    let changed = match sl_id {
                        "dclick" => {
                            let c = state.model.draft.double_click_ms != v;
                            state.model.draft.double_click_ms = v;
                            c
                        }
                        "speed" => {
                            let c = state.model.draft.speed_notch != v;
                            state.model.draft.speed_notch = v;
                            c
                        }
                        _ => false,
                    };
                    if changed {
                        need_repaint = true;
                    }
                }
            } else if let Some((kind, grab)) = state.dragging_sb {
                match kind {
                    "roles" => {
                        if let Some(sb) = layout.roles_sb {
                            let next = sb.drag_scroll(my, grab);
                            if next != state.roles_scroll {
                                state.roles_scroll = next;
                                need_repaint = true;
                            }
                        }
                    }
                    "hw" => {
                        if let Some(sb) = layout.hw_sb {
                            let next = sb.drag_scroll(my, grab);
                            if next != state.hw_scroll {
                                state.hw_scroll = next;
                                need_repaint = true;
                            }
                        }
                    }
                    "dd" => {
                        if let (Some(sb), Some(ref mut dd)) = (layout.dd_sb, &mut state.open_dd) {
                            let next = sb.drag_scroll(my, grab);
                            if next != dd.scroll {
                                dd.scroll = next;
                                need_repaint = true;
                            }
                        }
                    }
                    _ => {}
                }
            } else {
                let hit_opt = if state.open_dd.is_some() {
                    layout
                        .hits
                        .iter()
                        .rev()
                        .find(|h| h.id.starts_with("ddopt:") && h.contains(mx, my))
                } else {
                    layout.hits.iter().rev().find(|h| h.contains(mx, my))
                };
                let new_hov = hit_opt.map(|h| h.id.clone());
                let cur_kind = hit_opt.map(|h| h.cursor).unwrap_or(CursorKind::Arrow);
                cursors.set(&conn, win, cur_kind);
                if new_hov != state.hover_id {
                    state.hover_id = new_hov;
                    need_repaint = true;
                }
            }
        }

        // 4. Theme/font live reload
        if theme_watcher
            .as_mut()
            .is_some_and(|w| !w.drain_changes().is_empty())
        {
            state.refresh_theme();
            let ns = theme::font_smoothing();
            if ns != cur_smoothing {
                cur_smoothing = ns;
                text.set_mode(match ns {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                });
            }
            need_repaint = true;
        }

        if need_repaint {
            layout = render_mouseprops(&mut surface, &mut text, &mut state, scale);
            let _ = surface.present(&conn, win, gc, depth);
            let _ = conn.flush();
        }

        if MP_STOP.load(Ordering::SeqCst) {
            break;
        }

        // 5. Block cleanly on X11 + IPC + inotify fds
        let mut pfds = Vec::with_capacity(4);
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        if ipc_fd >= 0 {
            pfds.push(libc::pollfd {
                fd: ipc_fd,
                events: libc::POLLIN,
                revents: 0,
            });
            if let Some(ref srv) = ipc_server {
                for cfd in srv.client_fds() {
                    pfds.push(libc::pollfd {
                        fd: cfd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
            }
        }
        if watch_fd >= 0 {
            pfds.push(libc::pollfd {
                fd: watch_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        unsafe {
            // Nothing here is timed: X11 / IPC / inotify fds wake the loop and SIGTERM interrupts
            // the poll, so only the rare heartbeat remains (0 % CPU while idle).
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, crate::IDLE_HEARTBEAT_MS);
        }
    }

    if let Some(ref gs) = geom_store {
        if let Some((gx, gy, _, _)) = window_geom::query_outer_geometry(&conn, root, win) {
            let _ = gs.save(
                "mouse-properties",
                SavedGeom::new(gx, gy, cur_w, cur_h, false, scale),
            );
        }
    }
    surface.release(&conn);
    0
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a valid synthetic Xcursor (`Xcur`) binary buffer containing the given image frames.
    /// Each frame is `(nominal_size, width, height, xhot, yhot, bgra_premul_pixels)`.
    fn build_synthetic_xcur(frames: &[(u32, u32, u32, u32, u32, Vec<u8>)]) -> Vec<u8> {
        let header_size = 16u32;
        let ntoc = frames.len() as u32;
        let mut buf = Vec::new();
        buf.extend_from_slice(b"Xcur");
        buf.extend_from_slice(&header_size.to_le_bytes());
        buf.extend_from_slice(&0x0001_0000u32.to_le_bytes()); // version 1.0
        buf.extend_from_slice(&ntoc.to_le_bytes());

        // Compute file offsets of each image chunk
        let mut pos = header_size + 12 * ntoc;
        for &(nom, w, h, _, _, ref pix) in frames {
            assert_eq!(pix.len(), (w * h * 4) as usize);
            buf.extend_from_slice(&XCUR_IMAGE_TYPE.to_le_bytes());
            buf.extend_from_slice(&nom.to_le_bytes());
            buf.extend_from_slice(&pos.to_le_bytes());
            pos += 36 + pix.len() as u32;
        }

        // Write image chunks
        for &(nom, w, h, xhot, yhot, ref pix) in frames {
            buf.extend_from_slice(&36u32.to_le_bytes()); // chunk header size
            buf.extend_from_slice(&XCUR_IMAGE_TYPE.to_le_bytes());
            buf.extend_from_slice(&nom.to_le_bytes());
            buf.extend_from_slice(&1u32.to_le_bytes()); // image chunk version
            buf.extend_from_slice(&w.to_le_bytes());
            buf.extend_from_slice(&h.to_le_bytes());
            buf.extend_from_slice(&xhot.to_le_bytes());
            buf.extend_from_slice(&yhot.to_le_bytes());
            buf.extend_from_slice(&50u32.to_le_bytes()); // delay
            buf.extend_from_slice(pix);
        }
        buf
    }

    fn make_solid_bgra(w: u32, h: u32, bgra: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            out.extend_from_slice(&bgra);
        }
        out
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let p = env::temp_dir().join(format!("nfua-mouseprops-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn test_xcursor_binary_parser_sizes_pixels_and_validation() {
        // Two frames: 24px (2x2 opaque blue) and 48px (3x2 semi-transparent red)
        let f24 = make_solid_bgra(2, 2, [0xff, 0x00, 0x00, 0xff]);
        let f48 = make_solid_bgra(3, 2, [0x00, 0x00, 0x80, 0x80]); // premul red (R=128, A=128)
        let raw = build_synthetic_xcur(&[
            (24, 2, 2, 1, 0, f24.clone()),
            (48, 3, 2, 2, 1, f48.clone()),
        ]);

        assert_eq!(parse_xcursor_sizes(&raw), vec![24, 48]);

        // Exact match 24
        let img24 = parse_xcursor_image(&raw, 24).expect("decode 24");
        assert_eq!((img24.nominal_size, img24.width, img24.height), (24, 2, 2));
        assert_eq!((img24.xhot, img24.yhot), (1, 0));
        assert_eq!(img24.bgra_premul, f24);
        assert_eq!(&img24.to_rgba_unpremul()[0..4], &[0x00, 0x00, 0xff, 0xff]);

        // Nearest match: 36 is equidistant between 24 and 48 -> prefers larger (48)
        let img36 = parse_xcursor_image(&raw, 36).expect("decode nearest 48");
        assert_eq!((img36.nominal_size, img36.width, img36.height), (48, 3, 2));
        assert_eq!((img36.xhot, img36.yhot), (2, 1));
        let rgba48 = img36.to_rgba_unpremul();
        assert_eq!(&rgba48[0..4], &[0xff, 0x00, 0x00, 0x80]);

        // Invalid / truncated inputs return None safely
        assert!(parse_xcursor_image(b"NOTXCUR", 24).is_none());
        assert!(parse_xcursor_image(&raw[..10], 24).is_none());
        assert!(parse_xcursor_image(&raw[..raw.len() - 4], 48).is_none());
    }

    #[test]
    fn test_theme_discovery_inheritance_and_role_mapping() {
        let root = temp_dir("themes");
        let icons = root.join("icons");

        // Parent theme "BasePack" with arrow + pointer + text
        let base_c = icons.join("BasePack/cursors");
        fs::create_dir_all(&base_c).unwrap();
        fs::write(
            icons.join("BasePack/index.theme"),
            "[Icon Theme]\nName=Base Pack\n",
        )
        .unwrap();
        let arrow_bin = build_synthetic_xcur(&[(24, 2, 2, 0, 0, make_solid_bgra(2, 2, [0xff, 0xff, 0xff, 0xff]))]);
        let hand_bin = build_synthetic_xcur(&[(24, 2, 2, 1, 0, make_solid_bgra(2, 2, [0x00, 0xff, 0x00, 0xff]))]);
        fs::write(base_c.join("left_ptr"), &arrow_bin).unwrap();
        fs::write(base_c.join("pointer"), &hand_bin).unwrap();

        // Child theme "AlphaDark" overrides arrow (with size 32) and inherits BasePack
        let alpha_c = icons.join("AlphaDark/cursors");
        fs::create_dir_all(&alpha_c).unwrap();
        fs::write(
            icons.join("AlphaDark/index.theme"),
            "[Icon Theme]\nName=Alpha Dark\nInherits=BasePack\n",
        )
        .unwrap();
        let arrow32 = build_synthetic_xcur(&[(32, 4, 4, 0, 0, make_solid_bgra(4, 4, [0x10, 0x20, 0x30, 0xff]))]);
        fs::write(alpha_c.join("default"), &arrow32).unwrap();

        // Ignored entries: "default" alias dir, and theme without arrow
        fs::create_dir_all(icons.join("default/cursors")).unwrap();
        fs::write(icons.join("default/cursors/left_ptr"), &arrow_bin).unwrap();
        fs::create_dir_all(icons.join("IconOnlyTheme/cursors")).unwrap();
        fs::write(icons.join("IconOnlyTheme/cursors/wait"), &hand_bin).unwrap();

        let dirs = vec![icons.clone()];
        let themes = discover_themes_in(&dirs);
        let names: Vec<&str> = themes.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["AlphaDark", "BasePack"]);
        assert_eq!(themes[0].display_name, "Alpha Dark");
        assert_eq!(theme_chain_in(&dirs, "AlphaDark"), vec!["AlphaDark", "BasePack"]);

        // Sizes merge theme arrow sizes (32) + standard sizes
        let sizes = available_sizes_for(&dirs, "AlphaDark", 32);
        assert!(sizes.contains(&24) && sizes.contains(&32) && sizes.contains(&64));

        // Roles: Normal Select comes from AlphaDark (4x4), Link Select inherited from BasePack (2x2)
        let roles = load_role_previews_in(&dirs, "AlphaDark", 32);
        assert_eq!(roles.len(), CURSOR_ROLES.len());
        let normal = roles.iter().find(|r| r.role == "Normal Select").unwrap();
        assert_eq!(normal.image.as_ref().unwrap().width, 4);
        let link = roles.iter().find(|r| r.role == "Link Select").unwrap();
        assert_eq!(link.image.as_ref().unwrap().width, 2);
        let busy = roles.iter().find(|r| r.role == "Busy").unwrap();
        assert!(busy.image.is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_apply_cursor_theme_files_writes_all_targets_cleanly() {
        let root = temp_dir("cursor-files");
        let cp = CursorPaths {
            default_index_theme: root.join(".icons/default/index.theme"),
            gtk3_settings: root.join(".config/gtk-3.0/settings.ini"),
            gtk4_settings: root.join(".config/gtk-4.0/settings.ini"),
            gtk2_rc: root.join(".gtkrc-2.0"),
            xresources: root.join(".Xresources"),
            xsessionrc: root.join(".xsessionrc"),
            session_config: root.join(".config/nfua/session/config.json"),
        };
        fs::create_dir_all(root.join(".config/gtk-3.0")).unwrap();
        fs::write(
            &cp.gtk3_settings,
            "[Settings]\ngtk-font-name=Sans 10\ngtk-cursor-theme-name=OldTheme\n",
        )
        .unwrap();
        fs::write(&cp.xresources, "Xft.dpi: 192\nXcursor.theme: OldTheme\n").unwrap();
        fs::write(
            &cp.xsessionrc,
            "export XCURSOR_THEME=OldTheme\nexport XCURSOR_SIZE=24\n",
        )
        .unwrap();

        apply_cursor_theme_files(&cp, "AlphaDark", 48).unwrap();

        let idx = fs::read_to_string(&cp.default_index_theme).unwrap();
        assert!(idx.contains("Inherits=AlphaDark"));

        let gtk3 = fs::read_to_string(&cp.gtk3_settings).unwrap();
        assert!(gtk3.contains("gtk-font-name=Sans 10"));
        assert!(gtk3.contains("gtk-cursor-theme-name=AlphaDark"));
        assert!(gtk3.contains("gtk-cursor-theme-size=48"));

        let xr = fs::read_to_string(&cp.xresources).unwrap();
        assert!(xr.contains("Xft.dpi: 192"));
        assert!(xr.contains("Xcursor.theme: AlphaDark"));
        assert!(xr.contains("Xcursor.size: 48"));

        let xs = fs::read_to_string(&cp.xsessionrc).unwrap();
        assert!(xs.contains("XCURSOR_THEME=AlphaDark"));
        assert!(xs.contains("XCURSOR_SIZE=48"));

        let sess = config::read(&cp.session_config);
        assert_eq!(sess.get("cursor_theme"), Some(&json!("AlphaDark")));
        assert_eq!(sess.get("cursor_size"), Some(&json!(48)));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_dirty_tracking_apply_cancel_and_test_folder() {
        let root = temp_dir("model");
        env::set_var("NFUA_SETTINGS_DRY_RUN", "1");
        let vals = MousePropsValues {
            left_handed: false,
            double_click_ms: 400,
            middle_paste: false,
            cursor_theme: "Demo".into(),
            cursor_size: 24,
            speed_notch: 6,
            adaptive_profile: false,
            find_cursor: false,
            scroll_enabled: true,
            scroll_lines: 3,
            scroll_modifier_once: true,
        };
        let mut model = MousePropsModel::from_parts(vals.clone(), vec![root.clone()], Vec::new());
        assert!(!model.is_dirty());
        assert!(model.diff_keys().is_empty());

        // Edit several fields across tabs
        model.draft.left_handed = true;
        model.draft.double_click_ms = 550;
        model.draft.speed_notch = 9;
        model.draft.adaptive_profile = true;
        model.draft.scroll_lines = 7;
        assert!(model.is_dirty());
        assert_eq!(
            model.diff_keys(),
            vec![
                "left_handed",
                "double_click_ms",
                "speed_notch",
                "adaptive_profile",
                "scroll_lines"
            ]
        );

        // Cancel discards changes cleanly
        model.discard();
        assert!(!model.is_dirty());
        assert_eq!(model.draft, vals);

        // Edit and Apply (sandboxed dry-run updates baseline without touching host)
        model.draft.middle_paste = true;
        model.draft.scroll_lines = 5;
        let msg = model.apply().unwrap();
        assert!(msg.starts_with("Dry-run:"));
        assert!(!model.is_dirty());
        assert!(model.applied.middle_paste);
        assert_eq!(model.applied.scroll_lines, 5);

        // Interactive TestFolder timing: slow gap fails, fast gap toggles open/closed
        let mut folder = TestFolderState::default();
        assert!(!folder.open);
        assert!(!folder.on_press(1000, 300)); // first click
        assert!(!folder.on_press(1500, 300)); // 500ms > 300ms -> resets anchor
        assert!(folder.on_press(1700, 300)); // 200ms <= 300ms -> opens!
        assert!(folder.open);
        assert_eq!(folder.toggles, 1);
        assert!(!folder.on_press(2000, 300)); // new first click
        assert!(folder.on_press(2250, 300)); // 250ms <= 300ms -> closes!
        assert!(!folder.open);
        assert_eq!(folder.toggles, 2);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_mouse_tab_parsing_and_aliases() {
        assert_eq!(MouseTab::parse("buttons"), Some(MouseTab::Buttons));
        assert_eq!(MouseTab::parse("button"), Some(MouseTab::Buttons));
        assert_eq!(MouseTab::parse("pointers"), Some(MouseTab::Pointers));
        assert_eq!(MouseTab::parse("cursor"), Some(MouseTab::Pointers));
        assert_eq!(MouseTab::parse("cursors"), Some(MouseTab::Pointers));
        assert_eq!(MouseTab::parse("options"), Some(MouseTab::Options));
        assert_eq!(MouseTab::parse("pointer-options"), Some(MouseTab::Options));
        assert_eq!(MouseTab::parse("motion"), Some(MouseTab::Options));
        assert_eq!(MouseTab::parse("wheel"), Some(MouseTab::Wheel));
        assert_eq!(MouseTab::parse("scroll"), Some(MouseTab::Wheel));
        assert_eq!(MouseTab::parse("hardware"), Some(MouseTab::Hardware));
        assert_eq!(MouseTab::parse("devices"), Some(MouseTab::Hardware));
        assert_eq!(MouseTab::parse("invalid-tab"), None);
    }

    #[test]
    fn test_offscreen_render_all_five_tabs_dark_and_light() {
        let root = temp_dir("render");
        let icons = root.join("icons");
        fs::create_dir_all(icons.join("Demo/cursors")).unwrap();
        let arrow = build_synthetic_xcur(&[(32, 16, 16, 1, 1, make_solid_bgra(16, 16, [0xff, 0xff, 0xff, 0xff]))]);
        fs::write(icons.join("Demo/cursors/default"), &arrow).unwrap();

        let devs = vec![PointerDeviceInfo {
            id: "11".into(),
            name: "Optical Gaming Mouse".into(),
            dev_type: "Mouse (libinput)".into(),
            status: "Working".into(),
            node: "/dev/input/event4".into(),
            is_mouse: true,
            props_summary: "Speed: +0.00 · Profile: Flat · Left-handed: No".into(),
        }];
        let vals = MousePropsValues {
            cursor_theme: "Demo".into(),
            cursor_size: 32,
            ..MousePropsValues::default()
        };
        let model = MousePropsModel::from_parts(vals, vec![icons], devs);
        let mut st = MpUiState::new(MouseTab::Buttons, model);
        let mut text = TextEngine::new(None).expect("TextEngine");
        let scale = 2.0f32;
        let mut surf = ShmSurface::new_offscreen(
            (MP_WIN_W as f32 * scale) as u32,
            (MP_WIN_H as f32 * scale) as u32,
        );

        for light in [false, true] {
            st.light = light;
            for tab in MouseTab::ALL {
                st.set_tab(tab);
                let lay = render_mouseprops(&mut surf, &mut text, &mut st, scale);
                assert!(lay.hits.iter().any(|h| h.id == "btn:ok"));
                assert!(lay.hits.iter().any(|h| h.id == "btn:cancel"));
                assert!(lay.hits.iter().any(|h| h.id == "tab:buttons"));
                assert!(lay.hits.iter().any(|h| h.id == "tab:hardware"));
                // Apply is disabled while clean
                assert!(!lay.hits.iter().any(|h| h.id == "btn:apply"));
            }
        }

        // Making a change enables Apply hit target
        st.model.draft.left_handed = true;
        st.set_tab(MouseTab::Buttons);
        let lay_dirty = render_mouseprops(&mut surf, &mut text, &mut st, scale);
        assert!(lay_dirty.hits.iter().any(|h| h.id == "btn:apply"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_wheel_down_scrolls_lists_down_and_up_scrolls_back() {
        // Regression: the wheel was inverted (wheel down moved the Customize list up).
        let root = temp_dir("wheel");
        let icons = root.join("icons");
        fs::create_dir_all(icons.join("Demo/cursors")).unwrap();
        let arrow = build_synthetic_xcur(&[(32, 16, 16, 1, 1, make_solid_bgra(16, 16, [0xff, 0xff, 0xff, 0xff]))]);
        fs::write(icons.join("Demo/cursors/default"), &arrow).unwrap();
        let vals = MousePropsValues {
            cursor_theme: "Demo".into(),
            cursor_size: 32,
            ..MousePropsValues::default()
        };
        let model = MousePropsModel::from_parts(vals, vec![icons], Vec::new());
        let mut st = MpUiState::new(MouseTab::Pointers, model);
        let mut text = TextEngine::new(None).expect("TextEngine");
        let scale = 2.0f32;
        let mut surf = ShmSurface::new_offscreen(
            (MP_WIN_W as f32 * scale) as u32,
            (MP_WIN_H as f32 * scale) as u32,
        );
        let lay = render_mouseprops(&mut surf, &mut text, &mut st, scale);
        let (x, y, w, h) = lay.roles_rect.expect("Customize list");
        assert!(lay.roles_sb.is_some_and(|sb| sb.max_scroll > 0), "the role list must overflow");
        let (mx, my) = (x + w / 2, y + h / 2);

        let down = WheelCoalescer::dir_from_button(5).unwrap();
        let up = WheelCoalescer::dir_from_button(4).unwrap();
        assert!(handle_wheel(&mut st, &lay, mx, my, down, scale));
        assert!(st.roles_scroll > 0, "wheel down must scroll the list down");
        assert!(handle_wheel(&mut st, &lay, mx, my, up, scale));
        assert_eq!(st.roles_scroll, 0, "wheel up must scroll back to the top");
        assert!(!handle_wheel(&mut st, &lay, mx, my, up, scale), "already at the top");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_dropdown_opens_with_the_current_choice_in_view() {
        let row = 48;
        assert_eq!(dd_initial_scroll(0, 12, row), 0);
        assert_eq!(dd_initial_scroll(2, 12, row), 0);
        // 64 px is the 9th of 12 sizes: scrolled so it is visible in the 8-row list.
        let s = dd_initial_scroll(8, 12, row);
        assert!(s > 0 && s <= (12 - DD_MAX_ROWS as i32) * row);
        let first_visible = s / row;
        assert!((first_visible..first_visible + DD_MAX_ROWS as i32).contains(&8));
        // Never past the end, and short lists never scroll.
        assert_eq!(dd_initial_scroll(11, 12, row), (12 - DD_MAX_ROWS as i32) * row);
        assert_eq!(dd_initial_scroll(5, 6, row), 0);
    }
}
