//! `nfua-desktop-rs`: 1:1 Drop-in Rust 4K Desktop Shell + Live Wallpapers Phase 2.
//!
//! - Exact `_NET_WM_WINDOW_TYPE_DESKTOP` surface (`BELOW`/`STICKY`/`SKIP_TASKBAR`/`SKIP_PAGER`)
//!   on a single zero-flicker MIT-SHM 4K backbuffer (`background_pixmap=None`, `NorthWestGravity`).
//! - 1:1 HiDPI desktop icon grid (`positions.json` layout persistence, `labels.rs` wrapping,
//!   real `IconLoader` + NFUA Explorer PNG icons, 3-pass soft drop shadows, cyan 45°-cut shortcut
//!   badges, active/inactive selection frames, marquee rubber-band drag, drag-to-reposition with
//!   grid snapping & folder/trash drops, `F2` inline rename, `Alt+C` hide/show, `Ctrl+wheel` icon
//!   sizing, `XdndTarget` external drops, `ClipboardManager` copy/cut/paste, `CursorManager`, and
//!   zero-ghost `show_context_menu_with_expose` right-click menus).
//! - Live Wallpapers Phase 2: Static (`picture`/`color`/`slideshow`), R18 Slow Ambient Hue-Shift,
//!   4K `aurora-silk`, 4K `starfield`, and `mpv --wid` hardware video loops with strict `0.00%` CPU
//!   auto-pause when covered by a maximized/fullscreen window, Game Mode, Lock Screen, or battery.

mod drag_ghost;
mod icons;
mod idle_park;
mod item_dialogs;
mod item_ops;
use item_ops::unique_path;
mod keytext;
mod labels;
mod lasso;
mod layout;
mod live_engine;
mod menu_order;
mod personalize;
mod snapshots;
mod tile_store;
mod wallpaper;

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, ConfirmOpts};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE,
    XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xdnd::{XdndEvent, XdndSource, XdndTarget};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, BackPixmap, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt,
    CreateWindowAux, EventMask, Gravity, KeyButMask, MapState, PropMode, StackMode, Window,
    WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::drag_ghost::{DragGhostPayload, DragGhostPopup, GhostBadge};
use crate::icons::{
    blend_fill, blend_stroke_rect, blit_icon_centered_alpha, discover_explorer_icons_dir, draw_dotted_focus_rect,
    draw_fallback_glyph, draw_shortcut_arrow, explorer_folder_style, load_desktop_icon,
    local_trash_has_items, LabelRasterScratch, DIM_EDGE, DIM_FILL, HOT_EDGE,
    HOT_FILL, SELHOT_EDGE, SELHOT_FILL, SEL_EDGE, SEL_FILL,
};
use crate::labels::wrap_label;
use crate::lasso::PxRect;
use crate::layout::{layout_key, sort_ids, Layout, LayoutStore, SortMeta};
use crate::live_engine::{
    is_game_mode_active, is_on_battery_power, is_session_locked_full, AuroraEngine, LiveScene,
    MpvWallpaperGuard, StarfieldEngine,
};
use crate::tile_store::CleanTile;
use crate::wallpaper::{
    hue_interval_and_step, is_picture_path, render_wallpaper_into_surface, HueBboxCache,
    SlideshowState,
};

const APP: &str = "nfua-desktop";
const ID: &str = "desktop";
const LABEL_BASE: f64 = 14.5;
const LABEL_PAD: f64 = 0.5;
const SIZES: &[i32] = &[32, 48, 64, 96, 128, 256];

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_F2: u32 = 0xffbf;
const XK_F5: u32 = 0xffc2;
const XK_F10: u32 = 0xffc7;
const XK_MENU: u32 = 0xff67;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_signals() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_signal as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_signal as *const () as usize as libc::sighandler_t,
        );
    }
}

fn display_tag() -> String {
    let raw = env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
    raw.split('.').next().unwrap_or(":0").replace('/', "_")
}

pub(crate) fn socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_DESKTOP_SERVER") {
        if !s.is_empty() {
            return if s.starts_with('/') {
                PathBuf::from(s)
            } else {
                paths::runtime_dir().join(format!("{s}{}.sock", display_tag()))
            };
        }
    }
    paths::runtime_dir().join(format!("{APP}{}.sock", display_tag()))
}

fn lock_path() -> PathBuf {
    let s = socket_path();
    let base = s.to_string_lossy();
    let stem = base.strip_suffix(".sock").unwrap_or(&base);
    PathBuf::from(format!("{stem}.lock"))
}

fn config_dir() -> PathBuf {
    if let Ok(s) = env::var("NFUA_DESKTOP_CONFIG_DIR") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    paths::app_dir(XdgKind::Config, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(ID))
}

fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

fn positions_path() -> PathBuf {
    config_dir().join("positions.json")
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "wallpaper.mode",
        KeySpec::word(
            "",
            &["", "picture", "color", "slideshow"],
            "Background mode: picture, color, slideshow",
        ),
    );
    t.insert(
        "wallpaper.style",
        KeySpec::word(
            "fill",
            &["fill", "fit", "stretch", "center", "tile", "span"],
            "Wallpaper fit style",
        ),
    );
    t.insert(
        "wallpaper.image",
        KeySpec::text("", 4096, true, "Background picture path"),
    );
    t.insert(
        "wallpaper.color",
        KeySpec::text("#000000", 16, false, "Solid background colour (#rrggbb)"),
    );
    t.insert(
        "wallpaper.slideshow.folder",
        KeySpec::text("", 4096, true, "Slideshow folder of pictures"),
    );
    t.insert(
        "wallpaper.slideshow.interval_min",
        KeySpec::int(30, 1, 1440, "Slideshow interval in minutes"),
    );
    t.insert(
        "wallpaper.slideshow.shuffle",
        KeySpec::bool(false, "Slideshow random order"),
    );
    t.insert(
        "wallpaper_hue_shift",
        KeySpec::word(
            "off",
            &["off", "slow", "medium", "fast"],
            "R18 slow ambient hue-shift wallpaper rotation (off/slow/medium/fast)",
        ),
    );
    t.insert(
        "wallpaper.live",
        KeySpec::text(
            "off",
            1024,
            false,
            "Live wallpaper engine: off, hue-shift, aurora-silk, starfield, or video:/path/to/loop.mp4",
        ),
    );
    t.insert(
        "wallpaper.live_fps",
        KeySpec::int(20, 1, 240, "Procedural live wallpaper FPS cap (1..240, default 20)"),
    );
    t.insert(
        "wallpaper.pause_on_covered",
        KeySpec::bool(
            true,
            "Auto-pause live/video wallpapers when covered by maximized or fullscreen windows",
        ),
    );
    t.insert(
        "wallpaper.pause_on_battery",
        KeySpec::bool(
            true,
            "Auto-pause live/video wallpapers while discharging on battery",
        ),
    );
    t.insert(
        "special.pc",
        KeySpec::bool(true, "Show My PC icon on desktop"),
    );
    t.insert(
        "special.home",
        KeySpec::bool(true, "Show User's Files icon on desktop"),
    );
    t.insert(
        "special.trash",
        KeySpec::bool(true, "Show Recycle Bin icon on desktop"),
    );
    t.insert(
        "special.network",
        KeySpec::bool(false, "Show Network icon on desktop"),
    );
    t.insert(
        "special.control_panel",
        KeySpec::bool(false, "Show Control Panel icon on desktop"),
    );
    t.insert(
        "thumbnails",
        KeySpec::bool(true, "Show image file thumbnails on desktop"),
    );
    t.insert(
        "drop_text",
        KeySpec::bool(true, "Allow dropping plain text onto desktop"),
    );
    t.insert(
        "icon_size",
        KeySpec::int(48, 8, 512, "Desktop icon size in logical px"),
    );
    t.insert(
        "show_icons",
        KeySpec::bool(true, "Show desktop icons (Alt+C toggles)"),
    );
    t.insert(
        "auto_arrange",
        KeySpec::bool(false, "Auto arrange desktop icons"),
    );
    t.insert(
        "align_to_grid",
        KeySpec::bool(true, "Align desktop icons to grid"),
    );
    t.insert(
        "label.font",
        KeySpec::text("", 100, true, "Font of the icon names"),
    );
    t.insert(
        "label.size_pt",
        KeySpec::text("9.375", 16, false, "Size of icon names in points"),
    );
    t.insert(
        "label.smooth",
        KeySpec::bool(true, "Icon names antialiased"),
    );
    t.insert(
        "label.shadow",
        KeySpec::bool(true, "Draw soft drop shadow under desktop icon labels"),
    );
    t.insert(
        "label.lines",
        KeySpec::int(2, 1, 6, "Most lines of an unselected icon name"),
    );
    t.insert(
        "label.line_height",
        KeySpec::int(16, 6, 80, "Line height of icon names, logical px"),
    );
    t.insert(
        "shortcut_arrow",
        KeySpec::bool(true, "Show cyan shortcut badge on links and launchers"),
    );
    t.insert(
        "single_click",
        KeySpec::bool(false, "Single-click to open items"),
    );
    t.insert(
        "middle_click",
        KeySpec::text(
            "nfua-presets --wheel",
            1000,
            true,
            "Command run on middle click of empty desktop",
        ),
    );
    t.insert(
        "display_settings",
        KeySpec::text("", 1000, true, "Command for Display settings"),
    );
    t
}

#[derive(Debug, Clone)]
struct DesktopConfig {
    desktop_dir: PathBuf,
    show_icons: bool,
    icon_size: i32,
    auto_arrange: bool,
    align_to_grid: bool,
    sort_by: String,
    sort_desc: bool,
    special_pc: bool,
    special_home: bool,
    special_trash: bool,
    special_network: bool,
    special_control_panel: bool,
    special_names: HashMap<String, String>,
    hide_duplicates: bool,
    wp_mode: String,
    wp_style: String,
    wp_image: String,
    wp_color: (u8, u8, u8),
    wp_color_hex: String,
    slide_folder: String,
    slide_interval_min: u32,
    slide_shuffle: bool,
    hue_shift: String,
    live_mode: String,
    live_fps: u32,
    pause_on_covered: bool,
    pause_on_battery: bool,
    thumbnails: bool,
    drop_text: bool,
    label_size_pt: f32,
    label_smooth: bool,
    label_shadow: bool,
    label_lines: usize,
    label_line_height: f64,
    grid_overrides: HashMap<i32, (f64, f64, f64)>,
    margin_x: f64,
    margin_y: f64,
    shortcut_arrow: bool,
    single_click: bool,
    middle_click: String,
    display_settings: String,
}

impl DesktopConfig {
    fn grid_for(&self, icon_size: i32) -> (f64, f64, f64) {
        if let Some(&g) = self.grid_overrides.get(&icon_size) {
            return g;
        }
        match icon_size {
            32 => (76.0, 85.0, 3.5),
            48 => (76.0, 101.0, 3.5),
            64 => (92.0, 117.0, 3.5),
            96 => (124.0, 149.0, 3.5),
            128 => (156.0, 181.0, 3.5),
            256 => (284.0, 309.0, 3.5),
            other => {
                let grow = other as f64 - 48.0;
                (
                    (76.0 + grow.max(0.0)).max(24.0),
                    (101.0 + grow).max(24.0),
                    3.5,
                )
            }
        }
    }

    fn label_logical_px(&self) -> f32 {
        (self.label_size_pt * 96.0 / 72.0).clamp(6.0, 64.0)
    }

    fn effective_wp_mode(&self) -> &str {
        if !self.wp_mode.is_empty() {
            return &self.wp_mode;
        }
        if !self.wp_image.is_empty() {
            "picture"
        } else {
            "color"
        }
    }
}

fn parse_hex_rgb(hex: &str) -> (u8, u8, u8) {
    let h = hex.trim().trim_start_matches('#');
    if h.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&h[0..2], 16),
            u8::from_str_radix(&h[2..4], 16),
            u8::from_str_radix(&h[4..6], 16),
        ) {
            return (r, g, b);
        }
    }
    (0, 0, 0)
}

fn current_username() -> String {
    env::var("USER")
        .or_else(|_| env::var("LOGNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Home".into())
}

fn load_config() -> DesktopConfig {
    let raw = config::read(&config_path());
    let get_str = |k: &str, def: &str| -> String {
        config::get_in(&raw, k)
            .and_then(|v| v.as_str())
            .unwrap_or(def)
            .to_string()
    };
    let get_bool = |k: &str, def: bool| -> bool {
        config::get_in(&raw, k)
            .and_then(|v| v.as_bool())
            .unwrap_or(def)
    };
    let get_i32 = |k: &str, def: i32| -> i32 {
        config::get_in(&raw, k)
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
            .map(|n| n as i32)
            .unwrap_or(def)
    };
    let get_f64 = |k: &str, def: f64| -> f64 {
        config::get_in(&raw, k)
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_i64().map(|i| i as f64))
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
            })
            .unwrap_or(def)
    };

    let ddir_s = get_str("desktop_dir", "");
    let desktop_dir = if !ddir_s.is_empty() {
        if let Some(rest) = ddir_s.strip_prefix("~/") {
            paths::home_dir().join(rest)
        } else {
            PathBuf::from(ddir_s)
        }
    } else if let Ok(xd) = env::var("XDG_DESKTOP_DIR") {
        if !xd.is_empty() {
            PathBuf::from(xd)
        } else {
            paths::home_dir().join("Desktop")
        }
    } else {
        paths::home_dir().join("Desktop")
    };

    let (mx, my) = config::get_in(&raw, "margin")
        .and_then(|v| v.as_array())
        .map(|a| {
            (
                a.first().and_then(|x| x.as_f64()).unwrap_or(0.0),
                a.get(1).and_then(|x| x.as_f64()).unwrap_or(0.0),
            )
        })
        .unwrap_or((0.0, 0.0));

    let (sort_by, sort_desc) = config::get_in(&raw, "sort")
        .and_then(|v| v.as_array())
        .map(|a| {
            (
                a.first()
                    .and_then(|x| x.as_str())
                    .unwrap_or("name")
                    .to_string(),
                a.get(1).and_then(|x| x.as_bool()).unwrap_or(false),
            )
        })
        .unwrap_or_else(|| ("name".into(), false));

    let mut special_names = HashMap::new();
    if let Some(Value::Object(sn)) = config::get_in(&raw, "special_names") {
        for (k, v) in sn {
            if let Some(s) = v.as_str() {
                if !s.trim().is_empty() {
                    special_names.insert(k.clone(), s.trim().to_string());
                }
            }
        }
    }

    let mut grid_overrides = HashMap::new();
    if let Some(Value::Object(gm)) = config::get_in(&raw, "grid") {
        for (k, v) in gm {
            if let (Ok(sz), Some(arr)) = (k.parse::<i32>(), v.as_array()) {
                if let (Some(cw), Some(ch), Some(top)) = (
                    arr.first().and_then(Value::as_f64),
                    arr.get(1).and_then(Value::as_f64),
                    arr.get(2).and_then(Value::as_f64),
                ) {
                    if cw >= 16.0 && ch >= 16.0 {
                        grid_overrides.insert(sz, (cw, ch, top));
                    }
                }
            }
        }
    }

    let wp_color_hex = get_str("wallpaper.color", "#000000");

    DesktopConfig {
        desktop_dir,
        show_icons: get_bool("show_icons", true),
        icon_size: get_i32("icon_size", 48).clamp(8, 512),
        auto_arrange: get_bool("auto_arrange", false),
        align_to_grid: get_bool("align_to_grid", true),
        sort_by,
        sort_desc,
        special_pc: get_bool("special.pc", true),
        special_home: get_bool("special.home", true),
        special_trash: get_bool("special.trash", true),
        special_network: get_bool("special.network", false),
        special_control_panel: get_bool("special.control_panel", false),
        special_names,
        hide_duplicates: get_bool("hide_duplicates", true),
        wp_mode: get_str("wallpaper.mode", ""),
        wp_style: get_str("wallpaper.style", "fill"),
        wp_image: get_str("wallpaper.image", ""),
        wp_color: parse_hex_rgb(&wp_color_hex),
        wp_color_hex,
        slide_folder: get_str("wallpaper.slideshow.folder", ""),
        slide_interval_min: get_i32("wallpaper.slideshow.interval_min", 30).clamp(1, 1440) as u32,
        slide_shuffle: get_bool("wallpaper.slideshow.shuffle", false),
        hue_shift: get_str("wallpaper_hue_shift", "off"),
        live_mode: get_str("wallpaper.live", "off"),
        live_fps: get_i32("wallpaper.live_fps", 20).clamp(1, 240) as u32,
        pause_on_covered: get_bool("wallpaper.pause_on_covered", true),
        pause_on_battery: get_bool("wallpaper.pause_on_battery", true),
        thumbnails: get_bool("thumbnails", true),
        drop_text: get_bool("drop_text", true),
        label_size_pt: (get_f64("label.size_pt", 9.375) as f32).clamp(4.0, 40.0),
        label_smooth: get_bool("label.smooth", true),
        label_shadow: get_bool("label.shadow", true),
        label_lines: get_i32("label.lines", 2).clamp(1, 6) as usize,
        label_line_height: get_f64("label.line_height", 16.0).clamp(6.0, 80.0),
        grid_overrides,
        margin_x: mx.clamp(0.0, 1000.0),
        margin_y: my.clamp(0.0, 1000.0),
        shortcut_arrow: get_bool("shortcut_arrow", true),
        single_click: get_bool("single_click", false),
        middle_click: get_str("middle_click", "nfua-presets --wheel"),
        display_settings: get_str("display_settings", ""),
    }
}

fn persist_config_key(key: &str, val: Value) {
    let mut root = config::read(&config_path());
    config::set_in(&mut root, key, val);
    let _ = config::atomic_write_json(&config_path(), &root);
}

// ---------------------------------------------------------------------------
// Desktop Items & Launcher Parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct LauncherInfo {
    name: String,
    exec: Option<String>,
    url: Option<String>,
    icon: Option<String>,
    is_link: bool,
    #[allow(dead_code)]
    comment: String,
}

#[derive(Debug, Clone)]
struct DesktopItem {
    id: String,
    label: String,
    is_special: bool,
    is_dir: bool,
    #[allow(dead_code)]
    is_link: bool,
    is_hidden: bool,
    arrow: bool,
    size: u64,
    mtime: i64,
    type_name: String,
    path: Option<PathBuf>,
    launcher: Option<LauncherInfo>,
}

fn parse_desktop_entry(path: &Path) -> Option<LauncherInfo> {
    let txt = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut map: HashMap<String, String> = HashMap::new();
    for ln in txt.lines() {
        let l = ln.trim();
        if l.starts_with('[') {
            if in_entry {
                break;
            }
            in_entry = l == "[Desktop Entry]";
            continue;
        }
        if in_entry && !l.starts_with('#') {
            if let Some((k, v)) = l.split_once('=') {
                map.entry(k.trim().to_string())
                    .or_insert_with(|| v.trim().to_string());
            }
        }
    }
    let kind = map.get("Type").map(|s| s.as_str()).unwrap_or("");
    if !matches!(kind, "Application" | "Link" | "Directory") && !map.contains_key("Exec") {
        return None;
    }
    if map
        .get("Hidden")
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
        || map
            .get("NoDisplay")
            .map(|s| s.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    {
        return None;
    }
    let fallback = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("App")
        .to_string();
    let name = map
        .get("Name")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or(fallback);
    Some(LauncherInfo {
        name,
        exec: map.get("Exec").filter(|s| !s.is_empty()).cloned(),
        url: map.get("URL").filter(|s| !s.is_empty()).cloned(),
        icon: map.get("Icon").filter(|s| !s.is_empty()).cloned(),
        is_link: kind == "Link",
        comment: map.get("Comment").cloned().unwrap_or_default(),
    })
}

fn is_builtin_twin(info: &LauncherInfo) -> Option<&'static str> {
    if info.is_link {
        let u = info.url.as_deref().unwrap_or("").trim_end_matches('/');
        if u == "trash:" || u == "trash://" {
            return Some("::trash");
        }
        let home_s = paths::home_dir().to_string_lossy().to_string();
        if u == home_s || u == format!("file://{home_s}") {
            return Some("::home");
        }
        return None;
    }
    let ex = info.exec.as_deref().unwrap_or("").trim().to_lowercase();
    if ex == "nfua-explorer"
        || ex == "nfua-explorer \"my pc\""
        || ex == "nfua-explorer 'my pc'"
        || ex == "nfua-explorer \"this pc\""
        || ex == "nfua-explorer 'this pc'"
        || ex.ends_with("/nfua-explorer")
    {
        return Some("::pc");
    }
    None
}

fn rename_desktop_entry_name(path: &Path, new_name: &str) -> io::Result<()> {
    let txt = fs::read_to_string(path)?;
    let mut out = Vec::new();
    let mut inside = false;
    let mut done = false;
    for line in txt.split('\n') {
        let s = line.trim();
        if s.starts_with('[') {
            if inside && !done {
                out.push(format!("Name={new_name}"));
                done = true;
            }
            inside = s == "[Desktop Entry]";
            out.push(line.to_string());
            continue;
        }
        if inside && (s.starts_with("Name=") || s.starts_with("Name[")) {
            if !done {
                out.push(format!("Name={new_name}"));
                done = true;
            }
            continue;
        }
        out.push(line.to_string());
    }
    if !done {
        return Err(io::Error::other("missing [Desktop Entry]"));
    }
    let tmp = path.with_extension(format!("desktop.{}.tmp", std::process::id()));
    fs::write(&tmp, out.join("\n"))?;
    if let Ok(md) = fs::metadata(path) {
        let _ = fs::set_permissions(&tmp, md.permissions());
    }
    fs::rename(&tmp, path)
}

fn scan_desktop_items(cfg: &DesktopConfig) -> Vec<DesktopItem> {
    let mut items = Vec::new();
    let mut want_special = HashSet::new();

    if cfg.special_pc {
        want_special.insert("::pc");
        let label = cfg
            .special_names
            .get("pc")
            .cloned()
            .unwrap_or_else(|| "My PC".into());
        items.push(DesktopItem {
            id: "::pc".into(),
            label,
            is_special: true,
            is_dir: false,
            is_link: false,
            is_hidden: false,
            arrow: false,
            size: 0,
            mtime: 0,
            type_name: "System Folder".into(),
            path: None,
            launcher: None,
        });
    }
    if cfg.special_home {
        want_special.insert("::home");
        let label = cfg
            .special_names
            .get("home")
            .cloned()
            .unwrap_or_else(current_username);
        items.push(DesktopItem {
            id: "::home".into(),
            label,
            is_special: true,
            is_dir: false,
            is_link: false,
            is_hidden: false,
            arrow: false,
            size: 0,
            mtime: 0,
            type_name: "System Folder".into(),
            path: Some(paths::home_dir()),
            launcher: None,
        });
    }
    if cfg.special_network {
        want_special.insert("::network");
        let label = cfg
            .special_names
            .get("network")
            .cloned()
            .unwrap_or_else(|| "Network".into());
        items.push(DesktopItem {
            id: "::network".into(),
            label,
            is_special: true,
            is_dir: false,
            is_link: false,
            is_hidden: false,
            arrow: false,
            size: 0,
            mtime: 0,
            type_name: "System Folder".into(),
            path: None,
            launcher: None,
        });
    }
    if cfg.special_control_panel {
        want_special.insert("::control_panel");
        let label = cfg
            .special_names
            .get("control_panel")
            .cloned()
            .unwrap_or_else(|| "Control Panel".into());
        items.push(DesktopItem {
            id: "::control_panel".into(),
            label,
            is_special: true,
            is_dir: false,
            is_link: false,
            is_hidden: false,
            arrow: false,
            size: 0,
            mtime: 0,
            type_name: "System Folder".into(),
            path: None,
            launcher: None,
        });
    }
    if cfg.special_trash {
        want_special.insert("::trash");
        let label = cfg
            .special_names
            .get("trash")
            .cloned()
            .unwrap_or_else(|| "Recycle Bin".into());
        items.push(DesktopItem {
            id: "::trash".into(),
            label,
            is_special: true,
            is_dir: false,
            is_link: false,
            is_hidden: false,
            arrow: false,
            size: 0,
            mtime: 0,
            type_name: "System Folder".into(),
            path: None,
            launcher: None,
        });
    }

    let mut hidden: HashSet<String> = HashSet::new();
    if let Ok(h) = fs::read_to_string(cfg.desktop_dir.join(".hidden")) {
        for ln in h.lines() {
            let t = ln.trim();
            if !t.is_empty() {
                hidden.insert(t.to_string());
            }
        }
    }

    let mut seen_twins = HashSet::new();
    if let Ok(rd) = fs::read_dir(&cfg.desktop_dir) {
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let nm = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                !nm.is_empty() && !nm.starts_with('.') && !hidden.contains(nm)
            })
            .collect();
        files.sort_by(|a, b| {
            let an = a.file_name().unwrap_or_default().to_string_lossy();
            let bn = b.file_name().unwrap_or_default().to_string_lossy();
            crate::layout::natural_cmp(&an, &bn)
        });

        for p in files {
            let fname = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let sym_md = fs::symlink_metadata(&p).ok();
            let is_link = sym_md
                .as_ref()
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            let md = fs::metadata(&p).ok().or(sym_md);
            let is_dir = md.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let size = md.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = md.as_ref().map(|m| m.mtime()).unwrap_or(0);

            if !is_dir && fname.to_lowercase().ends_with(".desktop") {
                if let Some(info) = parse_desktop_entry(&p) {
                    if let Some(twin) = is_builtin_twin(&info) {
                        if cfg.hide_duplicates
                            && want_special.contains(twin)
                            && seen_twins.insert(twin)
                        {
                            continue;
                        }
                    }
                    items.push(DesktopItem {
                        id: fname,
                        label: info.name.clone(),
                        is_special: false,
                        is_dir: false,
                        is_link,
                        is_hidden: false,
                        arrow: true,
                        size,
                        mtime,
                        type_name: "Application".into(),
                        path: Some(p),
                        launcher: Some(info),
                    });
                    continue;
                }
            }

            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_uppercase();
            let type_name = if is_dir {
                "File folder".into()
            } else if ext.is_empty() {
                "File".into()
            } else {
                format!("{ext} File")
            };

            items.push(DesktopItem {
                id: fname.clone(),
                label: fname,
                is_special: false,
                is_dir,
                is_link,
                is_hidden: false,
                arrow: is_link,
                size,
                mtime,
                type_name,
                path: Some(p),
                launcher: None,
            });
        }
    }
    items
}

// ---------------------------------------------------------------------------
// File Operations (Unique names, Copy/Move, Freedesktop Trash)
// ---------------------------------------------------------------------------

fn copy_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    let md = fs::symlink_metadata(src)?;
    if md.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        std::os::unix::fs::symlink(target, dst)
    } else if md.is_dir() {
        fs::create_dir_all(dst)?;
        for ent in fs::read_dir(src)? {
            let ent = ent?;
            copy_recursive(&ent.path(), &dst.join(ent.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(src, dst)?;
        Ok(())
    }
}

fn move_path(src: &Path, dst: &Path) -> io::Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_recursive(src, dst)?;
    if src.is_dir() && !fs::symlink_metadata(src).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        fs::remove_dir_all(src)
    } else {
        fs::remove_file(src)
    }
}

fn percent_encode_path(p: &Path) -> String {
    let mut out = String::new();
    for &b in p.as_os_str().as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn move_to_trash_tracked(path: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let trash_root = paths::xdg_base(XdgKind::Data).join("Trash");
    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    fs::create_dir_all(&files_dir)?;
    fs::create_dir_all(&info_dir)?;

    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("item");
    let dst = unique_path(&files_dir, base);
    let dst_name = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("item");
    let info_path = info_dir.join(format!("{dst_name}.trashinfo"));
    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let enc = percent_encode_path(path);
    let info_txt = format!("[Trash Info]\nPath={enc}\nDeletionDate=1970-01-01T00:00:00\n# ts={now_s}\n");
    fs::write(&info_path, info_txt)?;
    if let Err(e) = move_path(path, &dst) {
        let _ = fs::remove_file(&info_path);
        return Err(e);
    }
    Ok((dst, info_path))
}

/// The proprietary GPU driver's own settings tool (looked up by its real executable name, which
/// is functional and never shown; the menu label stays generic).
fn find_gpu_driver_settings() -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join("nvidia-settings");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn empty_local_trash() {
    let trash_root = paths::xdg_base(XdgKind::Data).join("Trash");
    for sub in ["files", "info"] {
        let dir = trash_root.join(sub);
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                let is_real_dir = fs::symlink_metadata(&p)
                    .map(|m| m.is_dir() && !m.file_type().is_symlink())
                    .unwrap_or(false);
                if is_real_dir {
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }
}

fn format_uri_list(paths_list: &[PathBuf]) -> String {
    paths_list
        .iter()
        .map(|p| format!("file://{}", percent_encode_path(p)))
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// Safety fence: in test/automation mode, ONLY permit disk mutations inside a temporary directory
/// (`/tmp/...`), NEVER touching the user's real `~/Desktop`!
fn allow_file_mutation(desktop_dir: &Path, test_mode: bool) -> bool {
    if !test_mode && !paths::in_automation() {
        return true;
    }
    desktop_dir.starts_with("/tmp")
}

// ---------------------------------------------------------------------------
// Geometry & Workarea (Taskbar Geometry File + _NET_WORKAREA)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
struct RectF {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl RectF {
    fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    fn intersects(&self, o: &RectF) -> bool {
        self.x < o.x + o.w && self.x + self.w > o.x && self.y < o.y + o.h && self.y + self.h > o.y
    }

    fn center(&self) -> (f64, f64) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    fn united(&self, o: &RectF) -> RectF {
        let x0 = self.x.min(o.x);
        let y0 = self.y.min(o.y);
        let x1 = (self.x + self.w).max(o.x + o.w);
        let y1 = (self.y + self.h).max(o.y + o.h);
        RectF {
            x: x0,
            y: y0,
            w: (x1 - x0).max(0.0),
            h: (y1 - y0).max(0.0),
        }
    }
}

fn read_free_area_logical(
    conn: &RustConnection,
    screen_num: usize,
    scr_w: u32,
    scr_h: u32,
    scale: f32,
    cfg: &DesktopConfig,
) -> RectF {
    let dpr = scale.max(0.5) as f64;
    let mut area = RectF {
        x: 0.0,
        y: 0.0,
        w: scr_w as f64 / dpr,
        h: scr_h as f64 / dpr,
    };

    // 1. Prefer taskbar's live geometry file (~/.config/nfua/taskbar/geometry.json)
    let tb_geom = paths::app_dir(XdgKind::Config, "taskbar")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("taskbar"))
        .join("geometry.json");
    let mut got_tb = false;
    if let Ok(txt) = fs::read_to_string(&tb_geom) {
        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
            if let Some(arr) = v.get("workarea").and_then(Value::as_array) {
                if arr.len() == 4 {
                    if let (Some(x), Some(y), Some(w), Some(h)) = (
                        arr[0].as_f64(),
                        arr[1].as_f64(),
                        arr[2].as_f64(),
                        arr[3].as_f64(),
                    ) {
                        if w > 0.0 && h > 0.0 {
                            area = RectF {
                                x: x / dpr,
                                y: y / dpr,
                                w: w / dpr,
                                h: h / dpr,
                            };
                            got_tb = true;
                        }
                    }
                }
            }
        }
    }

    // 2. Else query EWMH _NET_WORKAREA
    if !got_tb {
        let root = conn.setup().roots[screen_num].root;
        if let Ok(Ok(atom_rep)) = conn.intern_atom(false, b"_NET_WORKAREA").map(|c| c.reply()) {
            if let Ok(Ok(prop)) = conn
                .get_property(false, root, atom_rep.atom, AtomEnum::CARDINAL, 0, 4)
                .map(|c| c.reply())
            {
                if let Some(mut it) = prop.value32() {
                    if let (Some(x), Some(y), Some(w), Some(h)) =
                        (it.next(), it.next(), it.next(), it.next())
                    {
                        if w > 0 && h > 0 {
                            area = RectF {
                                x: x as f64 / dpr,
                                y: y as f64 / dpr,
                                w: w as f64 / dpr,
                                h: h as f64 / dpr,
                            };
                        }
                    }
                }
            }
        }
    }

    area.x += cfg.margin_x;
    area.y += cfg.margin_y;
    area.w = (area.w - cfg.margin_x).max(64.0);
    area.h = (area.h - cfg.margin_y).max(64.0);
    area
}

// ---------------------------------------------------------------------------
// Inline Rename State (`F2` / Slow Second Click)
// ---------------------------------------------------------------------------

/// An inline rename that hit a name already in use (kept so the user can pick what to do).
#[derive(Debug, Clone)]
struct RenameConflict {
    edit: InlineRename,
    old_path: PathBuf,
    taken: String,
    suggested: String,
}

#[derive(Debug, Clone)]
struct InlineRename {
    item_id: String,
    text: String,
    cursor: usize,     // char index
    sel_anchor: usize, // char index (selection = min..max)
}

impl InlineRename {
    /// Same edit, with the part before the extension selected again (after a refused name).
    fn reopened(mut self) -> Self {
        let total = self.text.chars().count();
        let stem = match self.text.rfind('.') {
            Some(b) if b > 0 => self.text[..b].chars().count(),
            _ => total,
        };
        self.sel_anchor = 0;
        self.cursor = stem;
        self
    }

    fn start(it: &DesktopItem) -> Self {
        let text = if it.launcher.is_some() || it.is_special {
            it.label.clone()
        } else {
            it.id.clone()
        };
        let total = text.chars().count();
        let select_to = if it.launcher.is_some() || it.is_special || it.is_dir {
            total
        } else if let Some(dot_byte) = text.rfind('.') {
            if dot_byte > 0 {
                text[..dot_byte].chars().count()
            } else {
                total
            }
        } else {
            total
        };
        Self {
            item_id: it.id.clone(),
            text,
            cursor: select_to,
            sel_anchor: 0,
        }
    }

    fn sel_range(&self) -> (usize, usize) {
        (self.cursor.min(self.sel_anchor), self.cursor.max(self.sel_anchor))
    }

    fn delete_selection(&mut self) -> bool {
        let (a, b) = self.sel_range();
        if a == b {
            return false;
        }
        let mut chars: Vec<char> = self.text.chars().collect();
        chars.drain(a..b);
        self.text = chars.into_iter().collect();
        self.cursor = a;
        self.sel_anchor = a;
        true
    }

    fn insert_str(&mut self, s: &str) {
        self.delete_selection();
        let mut chars: Vec<char> = self.text.chars().collect();
        let idx = self.cursor.min(chars.len());
        let added: Vec<char> = s.chars().filter(|&c| c != '\n' && c != '\r').collect();
        let n = added.len();
        chars.splice(idx..idx, added);
        self.text = chars.into_iter().collect();
        self.cursor = idx + n;
        self.sel_anchor = self.cursor;
    }

    fn backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor > 0 {
            let mut chars: Vec<char> = self.text.chars().collect();
            let idx = (self.cursor - 1).min(chars.len().saturating_sub(1));
            chars.remove(idx);
            self.text = chars.into_iter().collect();
            self.cursor = idx;
            self.sel_anchor = idx;
        }
    }

    fn delete_forward(&mut self) {
        if self.delete_selection() {
            return;
        }
        let mut chars: Vec<char> = self.text.chars().collect();
        if self.cursor < chars.len() {
            chars.remove(self.cursor);
            self.text = chars.into_iter().collect();
        }
    }

    fn selected_text(&self) -> String {
        let (a, b) = self.sel_range();
        if a == b {
            return self.text.clone();
        }
        self.text.chars().skip(a).take(b - a).collect()
    }
}

// ---------------------------------------------------------------------------
// Desktop State & Metrics Helpers
// ---------------------------------------------------------------------------

struct UndoArrange {
    pos: HashMap<String, (f64, f64)>,
    layout_key: String,
}

#[derive(Debug, Clone)]
struct DragState {
    ids: Vec<String>,
    start_x: f64,
    start_y: f64,
    cur_x: f64,
    cur_y: f64,
    active: bool,
    over_external: bool,
}

#[derive(Debug, Clone)]
enum DesktopUndoAction {
    Delete {
        items: Vec<(PathBuf, PathBuf, PathBuf)>, // (orig, trashed_file, info_path)
    },
    Create {
        path: PathBuf,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    Arrange {
        pos: HashMap<String, (f64, f64)>,
        layout_key: String,
    },
}

impl DesktopUndoAction {
    fn label(&self) -> &'static str {
        match self {
            Self::Delete { .. } => "Delete",
            Self::Create { .. } => "Create",
            Self::Rename { .. } => "Rename",
            Self::Arrange { .. } => "Arrange",
        }
    }
}

#[derive(Debug, Default, Clone)]
struct DesktopUndoStack {
    done: Vec<DesktopUndoAction>,
    undone: Vec<DesktopUndoAction>,
}

impl DesktopUndoStack {
    fn push(&mut self, act: DesktopUndoAction) {
        self.done.push(act);
        if self.done.len() > 32 {
            self.done.remove(0);
        }
        self.undone.clear();
    }

    fn undo_label(&self) -> String {
        self.done
            .last()
            .map(|a| format!("Undo {}", a.label()))
            .unwrap_or_else(|| "Undo".into())
    }

    fn redo_label(&self) -> String {
        self.undone
            .last()
            .map(|a| format!("Redo {}", a.label()))
            .unwrap_or_else(|| "Redo".into())
    }
}

struct DesktopState {
    cfg: DesktopConfig,
    scale: f32,
    area: RectF,
    cw: f64,
    ch: f64,
    icon_top: f64,
    items: Vec<DesktopItem>,
    by_id: HashMap<String, usize>,
    layout: Layout,
    store: LayoutStore,
    selected: HashSet<String>,
    current: Option<String>,
    anchor: Option<String>,
    hover: Option<String>,
    drop_hot: Option<String>,
    kbd_focus: bool,
    window_active: bool,
    cut_paths: HashSet<PathBuf>,
    rename: Option<InlineRename>,
    lasso: Option<(f64, f64, f64, f64)>, // logical (sx, sy, cx, cy)
    lasso_base: HashSet<String>,
    drag: Option<DragState>,
    last_click: Option<(String, Instant)>,
    pending_slow_rename: Option<(String, Instant)>,
    typed: String,
    typed_at: Instant,
    undo_arrange: Option<UndoArrange>,
    undo: DesktopUndoStack,
    menu_custom: menu_order::MenuCustomization,
    arranged_by: Option<String>,
    explorer_icons: Option<PathBuf>,
    folder_style: String,
    trash_full: bool,
    slideshow: SlideshowState,
    label_cache: HashMap<(String, bool), Vec<String>>,
    label_scratch: LabelRasterScratch,
}

impl DesktopState {
    fn new(
        conn: &RustConnection,
        screen_num: usize,
        scr_w: u32,
        scr_h: u32,
        scale: f32,
        cfg: DesktopConfig,
    ) -> Self {
        let (cw, ch, icon_top) = cfg.grid_for(cfg.icon_size);
        let area = read_free_area_logical(conn, screen_num, scr_w, scr_h, scale, &cfg);
        let cols = ((area.w + 0.01) / cw).floor().max(1.0) as i32;
        let rows = ((area.h + 0.01) / ch).floor().max(1.0) as i32;
        let store = LayoutStore::load(&positions_path());
        let key = layout_key(cols, rows, cw, ch);
        let layout = store.layout(&key, cols, rows);

        let mut slideshow = SlideshowState::default();
        if cfg.effective_wp_mode() == "slideshow" {
            slideshow.configure(&cfg.slide_folder, cfg.slide_interval_min, cfg.slide_shuffle);
        }

        let mut st = Self {
            cfg,
            scale,
            area,
            cw,
            ch,
            icon_top,
            items: Vec::new(),
            by_id: HashMap::new(),
            layout,
            store,
            selected: HashSet::new(),
            current: None,
            anchor: None,
            hover: None,
            drop_hot: None,
            kbd_focus: false,
            window_active: true,
            cut_paths: HashSet::new(),
            rename: None,
            lasso: None,
            lasso_base: HashSet::new(),
            drag: None,
            last_click: None,
            pending_slow_rename: None,
            typed: String::new(),
            typed_at: Instant::now(),
            undo_arrange: None,
            undo: DesktopUndoStack::default(),
            menu_custom: menu_order::MenuCustomization::load_from(&config_path()),
            arranged_by: None,
            explorer_icons: discover_explorer_icons_dir(),
            folder_style: explorer_folder_style(),
            trash_full: local_trash_has_items(),
            slideshow,
            label_cache: HashMap::new(),
            label_scratch: LabelRasterScratch::new(),
        };
        st.rescan();
        st
    }

    fn live_positions(&self) -> HashMap<String, (f64, f64)> {
        self.layout
            .live
            .iter()
            .filter_map(|id| self.layout.pos.get(id).map(|&p| (id.clone(), p)))
            .collect()
    }

    fn snapshot(&self, reason: &str, name: Option<&str>) -> Option<PathBuf> {
        let pos = self.live_positions();
        if pos.is_empty() {
            return None;
        }
        snapshots::take_snapshot(
            &config_dir(),
            &self.layout.key,
            self.layout.cols,
            self.layout.rows,
            &pos,
            reason,
            name,
        )
    }

    fn apply_geometry(&mut self, conn: &RustConnection, screen_num: usize, scr_w: u32, scr_h: u32) -> bool {
        let old_area = self.area;
        let old_cw = self.cw;
        let old_ch = self.ch;
        let old_key = self.layout.key.clone();
        let (cw, ch, icon_top) = self.cfg.grid_for(self.cfg.icon_size);
        self.cw = cw;
        self.ch = ch;
        self.icon_top = icon_top;
        self.area = read_free_area_logical(conn, screen_num, scr_w, scr_h, self.scale, &self.cfg);
        let cols = ((self.area.w + 0.01) / cw).floor().max(1.0) as i32;
        let rows = ((self.area.h + 0.01) / ch).floor().max(1.0) as i32;
        let key = layout_key(cols, rows, cw, ch);
        if self.layout.key != key {
            self.snapshot("Before screen change", None);
            let _ = self.store.save(&self.layout);
            self.layout = self.store.layout(&key, cols, rows);
            let ids = self.sorted_ids("name", false);
            self.layout.sync(&ids);
            let any_oob = self.layout.live.iter().any(|id| {
                self.layout.pos.get(id).is_some_and(|&(gx, gy)| {
                    gx < 0.0 || gy < 0.0 || gx > (cols - 1) as f64 || gy > (rows - 1) as f64
                })
            });
            if self.layout.fresh || any_oob {
                self.layout.refit(cols, rows);
            }
            if self.cfg.auto_arrange {
                let ord = self.live_order();
                self.layout.arrange(&ord);
            }
            let _ = self.store.save(&self.layout);
        } else {
            let any_oob = self.layout.live.iter().any(|id| {
                self.layout.pos.get(id).is_some_and(|&(gx, gy)| {
                    gx < 0.0 || gy < 0.0 || gx > (cols - 1) as f64 || gy > (rows - 1) as f64
                })
            });
            if any_oob && self.layout.refit(cols, rows) {
                let _ = self.store.save(&self.layout);
            }
        }
        let changed = (self.area.x - old_area.x).abs() > 0.01
            || (self.area.y - old_area.y).abs() > 0.01
            || (self.area.w - old_area.w).abs() > 0.01
            || (self.area.h - old_area.h).abs() > 0.01
            || (self.cw - old_cw).abs() > 0.01
            || (self.ch - old_ch).abs() > 0.01
            || self.layout.key != old_key;
        if changed {
            self.label_cache.clear();
        }
        changed
    }

    fn sorted_ids(&self, by: &str, desc: bool) -> Vec<String> {
        let meta: Vec<SortMeta<'_>> = self
            .items
            .iter()
            .map(|it| SortMeta {
                id: &it.id,
                label: &it.label,
                is_dir: it.is_dir,
                size: it.size,
                mtime: it.mtime,
                type_name: &it.type_name,
            })
            .collect();
        sort_ids(&meta, by, desc)
    }

    fn live_order(&self) -> Vec<String> {
        self.layout
            .order()
            .into_iter()
            .filter(|id| self.by_id.contains_key(id))
            .collect()
    }

    fn rescan(&mut self) {
        self.trash_full = local_trash_has_items();
        self.folder_style = explorer_folder_style();
        self.items = scan_desktop_items(&self.cfg);
        self.by_id.clear();
        for (i, it) in self.items.iter().enumerate() {
            self.by_id.insert(it.id.clone(), i);
        }
        self.selected.retain(|id| self.by_id.contains_key(id));
        if self
            .current
            .as_ref()
            .is_some_and(|c| !self.by_id.contains_key(c))
        {
            self.current = None;
        }
        if self
            .hover
            .as_ref()
            .is_some_and(|h| !self.by_id.contains_key(h))
        {
            self.hover = None;
        }
        self.label_cache.clear();

        let ids = self.sorted_ids("name", false);
        let mut changed = self.layout.sync(&ids);
        if self.cfg.auto_arrange {
            let ord = self.live_order();
            changed = self.layout.arrange(&ord) || changed;
        }
        if changed {
            let _ = self.store.save(&self.layout);
        }
    }

    fn cell_rect(&self, id: &str, override_pos: Option<(f64, f64)>) -> RectF {
        let (gx, gy) = override_pos
            .or_else(|| self.layout.pos.get(id).copied())
            .unwrap_or((0.0, 0.0));
        RectF {
            x: self.area.x + gx * self.cw,
            y: self.area.y + gy * self.ch,
            w: self.cw,
            h: self.ch,
        }
    }

    fn icon_rect(&self, id: &str, override_pos: Option<(f64, f64)>) -> RectF {
        let c = self.cell_rect(id, override_pos);
        let isz = self.cfg.icon_size as f64;
        RectF {
            x: c.x + (self.cw - isz) * 0.5,
            y: c.y + self.icon_top,
            w: isz,
            h: isz,
        }
    }

    fn grid_pos(&self, lx: f64, ly: f64) -> (f64, f64) {
        ((lx - self.area.x) / self.cw, (ly - self.area.y) / self.ch)
    }

    fn lines_for(&mut self, id: &str, full: bool, eng: Option<&mut TextEngine>) -> Vec<String> {
        let key = (id.to_string(), full);
        if let Some(cached) = self.label_cache.get(&key) {
            return cached.clone();
        }
        let Some(&idx) = self.by_id.get(id) else {
            return vec![];
        };
        let label = self.items[idx].label.clone();
        let max_w_phys = ((self.cw - 2.0 * LABEL_PAD) * self.scale as f64).round() as i32;
        let max_lines = if full {
            None
        } else {
            Some(self.cfg.label_lines)
        };
        let lines = if let Some(e) = eng {
            let lpx = self.cfg.label_logical_px();
            let scale = self.scale;
            let mut adv = |s: &str| e.measure_width(s, lpx, scale, FontRole::UiRegular);
            wrap_label(&label, &mut adv, max_w_phys.max(16), max_lines)
        } else {
            vec![label]
        };
        self.label_cache.insert(key, lines.clone());
        lines
    }

    /// Items whose label is shown untruncated: a lone selected item, or with a multi-selection
    /// only the focused one. Expanding every selected long name (e.g. after Ctrl+A) piled the
    /// labels over the icons below them.
    fn full_ids(&self) -> HashSet<String> {
        let mut s = HashSet::new();
        if self.selected.len() == 1 {
            s.extend(self.selected.iter().cloned());
        } else if let Some(c) = self.current.as_ref().filter(|c| self.selected.contains(*c)) {
            s.insert(c.clone());
        }
        if self.kbd_focus {
            if let Some(ref c) = self.current {
                s.insert(c.clone());
            }
        }
        s
    }

    fn frame_rect(
        &mut self,
        id: &str,
        full: bool,
        override_pos: Option<(f64, f64)>,
        eng: Option<&mut TextEngine>,
    ) -> RectF {
        let c = self.cell_rect(id, override_pos);
        let n = self.lines_for(id, full, eng).len().max(1);
        let top = c.y + self.icon_top - 0.5;
        let bottom = c.y
            + self.icon_top
            + self.cfg.icon_size as f64
            + LABEL_BASE
            + (n as f64 - 1.0) * self.cfg.label_line_height
            + 3.5;
        RectF {
            x: c.x + 0.5,
            y: top,
            w: self.cw - 1.0,
            h: (bottom - top).max(1.0),
        }
    }

    fn hit_rect(&mut self, id: &str, full: bool, eng: Option<&mut TextEngine>) -> RectF {
        let c = self.cell_rect(id, None);
        let f = self.frame_rect(id, full, None, eng);
        c.united(&f)
    }

    fn item_at(&mut self, lx: f64, ly: f64, mut eng: Option<&mut TextEngine>) -> Option<String> {
        if !self.cfg.show_icons {
            return None;
        }
        let full = self.full_ids();
        let order = self.live_order();
        let mut hit = None;
        for id in &order {
            if !full.contains(id) && self.hit_rect(id, false, eng.as_deref_mut()).contains(lx, ly) {
                hit = Some(id.clone());
            }
        }
        for id in &order {
            if full.contains(id) && self.hit_rect(id, true, eng.as_deref_mut()).contains(lx, ly) {
                hit = Some(id.clone());
            }
        }
        hit
    }

    fn drop_target_at(
        &mut self,
        lx: f64,
        ly: f64,
        dragged: &[String],
        eng: Option<&mut TextEngine>,
    ) -> Option<String> {
        let id = self.item_at(lx, ly, eng)?;
        if dragged.iter().any(|d| d == &id) {
            return None;
        }
        if id == "::trash" || id == "::home" {
            return Some(id);
        }
        let it = self.by_id.get(&id).and_then(|&i| self.items.get(i))?;
        if it.is_dir {
            return Some(id);
        }
        if let Some(ref l) = it.launcher {
            if !l.is_link && l.exec.is_some() {
                return Some(id);
            }
        }
        None
    }

    fn moved_ghost_positions(&self, drag: &DragState) -> Vec<(String, (f64, f64))> {
        let mut tmp = self.layout.clone();
        if self.cfg.auto_arrange {
            let (gx, gy) = self.grid_pos(drag.cur_x, drag.cur_y);
            let idx = tmp.index_at(gx - 0.5, gy - 0.5);
            tmp.reinsert(&drag.ids, idx);
            tmp.live
                .iter()
                .filter_map(|id| {
                    let np = tmp.pos.get(id).copied()?;
                    if Some(np) != self.layout.pos.get(id).copied() {
                        Some((id.clone(), np))
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            let dx = (drag.cur_x - drag.start_x) / self.cw;
            let dy = (drag.cur_y - drag.start_y) / self.ch;
            tmp.move_ids(&drag.ids, dx, dy, self.cfg.align_to_grid);
            drag.ids
                .iter()
                .filter_map(|id| tmp.pos.get(id).copied().map(|p| (id.clone(), p)))
                .collect()
        }
    }

    fn effective_wallpaper_image(&self) -> String {
        match self.cfg.effective_wp_mode() {
            "slideshow" => self
                .slideshow
                .current()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default(),
            "picture" => self.cfg.wp_image.clone(),
            _ => String::new(),
        }
    }

    /// The rubber band in device pixels, `None` while it has no area.
    fn lasso_px(&self) -> Option<PxRect> {
        let (sx, sy, cx, cy) = self.lasso?;
        let dpr = self.scale as f64;
        let r = PxRect::sized(
            (sx.min(cx) * dpr).round() as i32,
            (sy.min(cy) * dpr).round() as i32,
            ((cx - sx).abs() * dpr).round() as i32,
            ((cy - sy).abs() * dpr).round() as i32,
        );
        (!r.is_empty()).then_some(r)
    }

    /// Border width of the rubber band in device pixels.
    fn band_px(&self) -> i32 {
        self.scale.round().max(1.0) as i32
    }

    /// Move the rubber band's loose corner and select what it touches.
    fn move_lasso(&mut self, lx: f64, ly: f64, toggle: bool, mut eng: Option<&mut TextEngine>) {
        let Some((sx, sy, _, _)) = self.lasso else {
            return;
        };
        self.lasso = Some((sx, sy, lx, ly));
        let band = RectF {
            x: sx.min(lx),
            y: sy.min(ly),
            w: (lx - sx).abs(),
            h: (ly - sy).abs(),
        };
        let mut hit_set = HashSet::new();
        for id in self.live_order() {
            if self.frame_rect(&id, false, None, eng.as_deref_mut()).intersects(&band) {
                hit_set.insert(id);
            }
        }
        self.selected = if toggle {
            self.lasso_base.symmetric_difference(&hit_set).cloned().collect()
        } else {
            self.lasso_base.union(&hit_set).cloned().collect()
        };
    }

    fn label_mode(&self) -> TextMode {
        if self.cfg.label_smooth {
            TextMode::Smooth
        } else {
            TextMode::HardPixel
        }
    }

    /// The pixels an item paints when selected or not, a few to spare. Much less than
    /// [`Self::paint_rect`], so neighbours seldom touch. The engine must be in [`Self::label_mode`].
    fn ink_rect(&mut self, id: &str, selected: bool, mut eng: Option<&mut TextEngine>) -> PxRect {
        // Beyond the frame: descenders and shadow. Beyond the text: bearings and shadow.
        const SPARE: i32 = 4;
        let dpr = self.scale as f64;
        let f = self.frame_rect(id, selected, None, eng.as_deref_mut());
        let mut r = PxRect {
            x0: (f.x * dpr).floor() as i32,
            y0: (f.y * dpr).floor() as i32,
            x1: ((f.x + f.w) * dpr).ceil() as i32,
            y1: ((f.y + f.h) * dpr).ceil() as i32 + SPARE,
        };
        let lines = self.lines_for(id, selected, eng.as_deref_mut());
        if let Some(e) = eng {
            let cell = self.cell_rect(id, None);
            let mid = (cell.x + cell.w * 0.5) * dpr;
            for line in &lines {
                let half = e.measure_width(line, self.cfg.label_logical_px(), self.scale, FontRole::UiRegular) as f64 / 2.0;
                r.x0 = r.x0.min((mid - half).floor() as i32 - SPARE);
                r.x1 = r.x1.max((mid + half).ceil() as i32 + SPARE);
            }
        }
        r
    }

    /// Every pixel an item can paint: cell, full label, frame and shadow.
    fn paint_rect(&mut self, id: &str, eng: Option<&mut TextEngine>) -> PxRect {
        let r = self.hit_rect(id, true, eng);
        let dpr = self.scale as f64;
        let pad = (8.0 * dpr).round() as i32;
        PxRect {
            x0: (r.x * dpr).floor() as i32 - pad,
            y0: (r.y * dpr).floor() as i32 - pad,
            x1: ((r.x + r.w) * dpr).ceil() as i32 + pad,
            y1: ((r.y + r.h) * dpr).ceil() as i32 + pad,
        }
    }

    /// Where the open inline rename box is and how its text is wrapped.
    fn rename_layout(&self, eng: Option<&mut TextEngine>) -> Option<RenameLayout> {
        let ren = self.rename.as_ref()?;
        let cell = self.cell_rect(&ren.item_id, None);
        let top = cell.y + self.icon_top + self.cfg.icon_size as f64 + 2.0;
        let dpr = self.scale as f64;
        let lpx = self.cfg.label_logical_px();
        let scale = self.scale;
        let mut eng = eng;
        let measure = |s: &str| match eng.as_deref_mut() {
            Some(e) => e.measure_width(s, lpx, scale, FontRole::UiRegular) as f64 / dpr,
            None => s.chars().count() as f64 * lpx as f64 * 0.55,
        };
        Some(compute_rename_layout(
            &ren.text,
            ren.cursor,
            &cell,
            top,
            &self.area,
            self.cfg.label_line_height,
            measure,
        ))
    }

    fn active_rename_box(&self, eng: Option<&mut TextEngine>) -> Option<RectF> {
        self.rename_layout(eng).map(|l| l.rect)
    }

    /// The item whose label is replaced by the inline rename box. No drawing pass may paint that label.
    fn editing_id(&self) -> Option<&str> {
        self.rename.as_ref().map(|r| r.item_id.as_str())
    }

    fn arrange(&mut self, by: Option<&str>, explicit_desc: Option<bool>) {
        let reason_key = by.unwrap_or(self.cfg.sort_by.as_str());
        self.snapshot(&format!("Before Sort by {reason_key}"), None);
        let prev_pos = self.layout.pos.clone();
        let prev_key = self.layout.key.clone();
        self.undo_arrange = Some(UndoArrange {
            pos: prev_pos.clone(),
            layout_key: prev_key.clone(),
        });
        self.undo.push(DesktopUndoAction::Arrange {
            pos: prev_pos,
            layout_key: prev_key,
        });
        if let Some(b) = by {
            let desc = match explicit_desc {
                Some(d) => d,
                None => {
                    if self.cfg.sort_by == b && self.arranged_by.as_deref() == Some(b) {
                        !self.cfg.sort_desc
                    } else {
                        false
                    }
                }
            };
            self.arranged_by = Some(b.to_string());
            self.cfg.sort_by = b.to_string();
            self.cfg.sort_desc = desc;
            persist_config_key("sort", json!([b, desc]));
        }
        let ordered = self.sorted_ids(&self.cfg.sort_by, self.cfg.sort_desc);
        if self.layout.arrange(&ordered) {
            let _ = self.store.save(&self.layout);
        }
    }

    /// Rename a plain desktop file/folder on disk and carry its grid spot, selection and an
    /// undo entry over to the new name. Returns true when the rename happened.
    fn apply_file_rename(&mut self, old_id: &str, old_p: &Path, new_p: &Path) -> bool {
        let Some(new_name) = new_p.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
            return false;
        };
        if fs::rename(old_p, new_p).is_err() {
            return false;
        }
        self.undo.push(DesktopUndoAction::Rename {
            from: old_p.to_path_buf(),
            to: new_p.to_path_buf(),
        });
        self.layout.rename(old_id, &new_name);
        let _ = self.store.save(&self.layout);
        self.selected.clear();
        self.selected.insert(new_name.clone());
        self.current = Some(new_name);
        true
    }

    fn undo_last(&mut self) -> bool {
        let Some(act) = self.undo.done.pop() else {
            return self.undo_arrange();
        };
        match act {
            DesktopUndoAction::Delete { items } => {
                let mut restored = Vec::new();
                for (orig, trashed, info) in items {
                    if trashed.exists() {
                        if let Some(par) = orig.parent() {
                            let _ = fs::create_dir_all(par);
                        }
                        if move_path(&trashed, &orig).is_ok() {
                            let _ = fs::remove_file(&info);
                            restored.push(orig);
                        }
                    }
                }
                if !restored.is_empty() {
                    if restored.len() == 1 {
                        self.undo.undone.push(DesktopUndoAction::Create {
                            path: restored.remove(0),
                        });
                    }
                    self.rescan();
                    return true;
                }
                false
            }
            DesktopUndoAction::Create { path } => {
                if path.exists() {
                    if let Ok((trashed, info)) = move_to_trash_tracked(&path) {
                        self.undo.undone.push(DesktopUndoAction::Delete {
                            items: vec![(path, trashed, info)],
                        });
                        self.rescan();
                        return true;
                    }
                }
                false
            }
            DesktopUndoAction::Rename { from, to } => {
                if to.exists() && !from.exists() && fs::rename(&to, &from).is_ok() {
                    self.undo.undone.push(DesktopUndoAction::Rename { from, to });
                    self.rescan();
                    return true;
                }
                false
            }
            DesktopUndoAction::Arrange { pos, layout_key } => {
                if layout_key != self.layout.key {
                    return false;
                }
                let cur_pos = self.layout.pos.clone();
                if self.cfg.auto_arrange {
                    self.cfg.auto_arrange = false;
                    persist_config_key("auto_arrange", json!(false));
                }
                let live: Vec<String> = self.layout.live.clone();
                for id in live {
                    if let Some(&(gx, gy)) = pos.get(&id) {
                        self.layout.set_pos(&id, gx, gy);
                    }
                }
                self.layout.take_changed();
                let _ = self.store.save(&self.layout);
                self.undo.undone.push(DesktopUndoAction::Arrange {
                    pos: cur_pos,
                    layout_key,
                });
                true
            }
        }
    }

    fn redo_last(&mut self) -> bool {
        let Some(act) = self.undo.undone.pop() else {
            return false;
        };
        match act {
            DesktopUndoAction::Delete { items } => {
                let mut restored = Vec::new();
                for (orig, trashed, info) in items {
                    if trashed.exists() && move_path(&trashed, &orig).is_ok() {
                        let _ = fs::remove_file(&info);
                        restored.push(orig);
                    }
                }
                if let Some(p) = restored.into_iter().next() {
                    self.undo.done.push(DesktopUndoAction::Create { path: p });
                    self.rescan();
                    return true;
                }
                false
            }
            DesktopUndoAction::Create { path } => {
                if path.exists() {
                    if let Ok((trashed, info)) = move_to_trash_tracked(&path) {
                        self.undo.done.push(DesktopUndoAction::Delete {
                            items: vec![(path, trashed, info)],
                        });
                        self.rescan();
                        return true;
                    }
                }
                false
            }
            DesktopUndoAction::Rename { from, to } => {
                if from.exists() && !to.exists() && fs::rename(&from, &to).is_ok() {
                    self.undo.done.push(DesktopUndoAction::Rename { from, to });
                    self.rescan();
                    return true;
                }
                false
            }
            DesktopUndoAction::Arrange { pos, layout_key } => {
                if layout_key != self.layout.key {
                    return false;
                }
                let cur_pos = self.layout.pos.clone();
                let live: Vec<String> = self.layout.live.clone();
                for id in live {
                    if let Some(&(gx, gy)) = pos.get(&id) {
                        self.layout.set_pos(&id, gx, gy);
                    }
                }
                self.layout.take_changed();
                let _ = self.store.save(&self.layout);
                self.undo.done.push(DesktopUndoAction::Arrange {
                    pos: cur_pos,
                    layout_key,
                });
                true
            }
        }
    }

    fn undo_arrange(&mut self) -> bool {
        let Some(u) = self.undo_arrange.take() else {
            return false;
        };
        if u.layout_key != self.layout.key {
            return false;
        }
        if self.cfg.auto_arrange {
            self.cfg.auto_arrange = false;
            persist_config_key("auto_arrange", json!(false));
        }
        let live: Vec<String> = self.layout.live.clone();
        for id in live {
            if let Some(&(gx, gy)) = u.pos.get(&id) {
                self.layout.set_pos(&id, gx, gy);
            }
        }
        self.layout.take_changed();
        let _ = self.store.save(&self.layout);
        true
    }

    fn navigate(&mut self, key: u32, ctrl: bool, shift: bool) {
        let order = self.live_order();
        if order.is_empty() {
            return;
        }
        let cur = self.current.clone();
        let target: Option<String> = if cur.as_deref().is_none_or(|c| !self.by_id.contains_key(c)) {
            order.first().cloned()
        } else if key == XK_HOME {
            order.first().cloned()
        } else if key == XK_END {
            order.last().cloned()
        } else {
            let cur_id = cur.as_ref().unwrap();
            let (cx, cy) = self.layout.pos.get(cur_id).copied().unwrap_or((0.0, 0.0));
            let mut best: Option<(f64, String)> = None;
            for id in &order {
                if id == cur_id {
                    continue;
                }
                let (x, y) = self.layout.pos.get(id).copied().unwrap_or((0.0, 0.0));
                let (dx, dy) = (x - cx, y - cy);
                let (along, across) = match key {
                    XK_RIGHT => (dx, dy.abs()),
                    XK_LEFT => (-dx, dy.abs()),
                    XK_DOWN => (dy, dx.abs()),
                    XK_UP => (-dy, dx.abs()),
                    _ => continue,
                };
                if along <= 0.01 || across > along + 0.5 {
                    continue;
                }
                let score = if across > 0.01 {
                    along + across * 3.0
                } else {
                    along
                };
                if best.as_ref().is_none_or(|b| score < b.0) {
                    best = Some((score, id.clone()));
                }
            }
            best.map(|b| b.1)
        };

        let Some(tgt) = target else {
            return;
        };
        self.kbd_focus = true;
        self.pending_slow_rename = None;
        if shift {
            let anchor = self
                .anchor
                .clone()
                .filter(|a| self.by_id.contains_key(a))
                .or_else(|| cur.filter(|c| self.by_id.contains_key(c)))
                .unwrap_or_else(|| tgt.clone());
            self.anchor = Some(anchor.clone());
            let ra = self.cell_rect(&anchor, None);
            let rb = self.cell_rect(&tgt, None);
            let box_r = ra.united(&rb);
            self.selected.clear();
            for id in &order {
                let (cx, cy) = self.cell_rect(id, None).center();
                if box_r.contains(cx, cy) {
                    self.selected.insert(id.clone());
                }
            }
            self.current = Some(tgt);
        } else if ctrl {
            self.current = Some(tgt);
        } else {
            self.selected.clear();
            self.selected.insert(tgt.clone());
            self.current = Some(tgt.clone());
            self.anchor = Some(tgt);
        }
    }

    fn type_ahead(&mut self, ch: char) {
        let now = Instant::now();
        if now.duration_since(self.typed_at) > Duration::from_secs(1) {
            self.typed.clear();
        }
        self.typed_at = now;
        let order = self.live_order();
        if order.is_empty() {
            return;
        }
        let start = self
            .current
            .as_ref()
            .and_then(|c| order.iter().position(|id| id == c))
            .map(|i| i as isize)
            .unwrap_or(-1);
        for lc in ch.to_lowercase() {
            self.typed.push(lc);
        }
        let chars: Vec<char> = self.typed.chars().collect();
        let all_same = chars.len() > 1 && chars.iter().all(|&c| c == chars[0]);
        let (probe, begin): (String, usize) = if all_same {
            (chars[0].to_string(), (start + 1).max(0) as usize)
        } else {
            (self.typed.clone(), start.max(0) as usize)
        };
        for n in 0..order.len() {
            let id = &order[(begin + n) % order.len()];
            if let Some(&idx) = self.by_id.get(id) {
                if self.items[idx].label.to_lowercase().starts_with(&probe) {
                    self.kbd_focus = true;
                    self.selected.clear();
                    self.selected.insert(id.clone());
                    self.current = Some(id.clone());
                    self.anchor = Some(id.clone());
                    return;
                }
            }
        }
    }

    fn status_items_json(&mut self, mut eng: Option<&mut TextEngine>) -> Value {
        let dpr = self.scale as f64;
        let full = self.full_ids();
        let order = self.live_order();
        let mut arr = Vec::with_capacity(order.len());
        for id in order {
            let Some(&idx) = self.by_id.get(&id) else {
                continue;
            };
            let is_sel = self.selected.contains(&id);
            let is_full = full.contains(&id);
            let lines = self.lines_for(&id, is_full, eng.as_deref_mut());
            let ic = self.icon_rect(&id, None);
            let (cx, cy) = ic.center();
            let fr = self.frame_rect(&id, is_full, None, eng.as_deref_mut());
            let pos = self.layout.pos.get(&id).copied().unwrap_or((0.0, 0.0));
            let it = &self.items[idx];
            arr.push(json!({
                "id": it.id,
                "label": it.label,
                "cell": [pos.0, pos.1],
                "x": (cx * dpr).round() as i32,
                "y": (cy * dpr).round() as i32,
                "frame": [
                    (fr.x * dpr).round() as i32,
                    (fr.y * dpr).round() as i32,
                    (fr.w * dpr).round() as i32,
                    (fr.h * dpr).round() as i32,
                ],
                "label_y": ((fr.y + fr.h - 6.0) * dpr).round() as i32,
                "lines": lines,
                "selected": is_sel,
                "dir": it.is_dir,
                "launcher": it.launcher.is_some(),
            }));
        }
        Value::Array(arr)
    }
}

// ---------------------------------------------------------------------------
// Desktop Icon + Overlay Rendering
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_single_item(
    surface: &mut ShmSurface,
    st: &mut DesktopState,
    eng: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    id: &str,
    selected: bool,
    hot: bool,
    drop_hot: bool,
    editing: bool,
    override_pos: Option<(f64, f64)>,
    ghost: bool,
    full: bool,
) {
    let Some(&idx) = st.by_id.get(id) else {
        return;
    };
    let scale = st.scale;
    let dpr = scale as f64;
    let to_px = |v: f64| (v * dpr).round() as i32;
    let border_t = scale.round().max(1.0) as i32;

    let lines = st.lines_for(id, full && !ghost, eng.as_mut());
    let mut fr = st.frame_rect(id, full && !ghost, override_pos, eng.as_mut());
    let ic = st.icon_rect(id, override_pos);
    let cell = st.cell_rect(id, override_pos);
    if editing {
        // The rename box stands in for the label: only the icon keeps its highlight.
        fr.h = ic.y + ic.h + 2.0 - fr.y;
    }

    if !ghost && (selected || hot || drop_hot) {
        let (fill, edge) = if selected || drop_hot {
            if !st.window_active && !drop_hot {
                (DIM_FILL, DIM_EDGE)
            } else if hot || drop_hot {
                (SELHOT_FILL, SELHOT_EDGE)
            } else {
                (SEL_FILL, SEL_EDGE)
            }
        } else {
            (HOT_FILL, HOT_EDGE)
        };
        let fx = to_px(fr.x);
        let fy = to_px(fr.y);
        let fw = to_px(fr.w);
        let fh = to_px(fr.h);
        blend_fill(surface, fx, fy, fw, fh, fill.0, fill.1);
        blend_stroke_rect(surface, fx, fy, fw, fh, border_t, edge.0, edge.1);
    }

    let it = st.items[idx].clone();
    let faded = ghost
        || it.is_hidden
        || it
            .path
            .as_ref()
            .is_some_and(|p| st.cut_paths.contains(p));
    let opacity: u8 = if faded { 128 } else { 255 };

    let ix = to_px(ic.x);
    let iy = to_px(ic.y);
    let isz = to_px(ic.w).max(16);
    let special_id = if it.is_special {
        Some(it.id.as_str())
    } else {
        None
    };
    let l_icon = it.launcher.as_ref().and_then(|l| l.icon.as_deref());
    let l_link = it.launcher.as_ref().map(|l| l.is_link).unwrap_or(false);
    let exp_dir = st.explorer_icons.as_deref();
    if let Some(pix) = load_desktop_icon(
        icon_loader,
        exp_dir,
        &st.folder_style,
        st.trash_full,
        st.cfg.thumbnails,
        special_id,
        it.is_dir,
        l_icon,
        l_link,
        it.path.as_deref(),
        isz as u32,
    ) {
        blit_icon_centered_alpha(surface, ix, iy, isz, pix, opacity);
    } else {
        draw_fallback_glyph(
            surface,
            special_id,
            it.is_dir,
            it.launcher.is_some(),
            ix,
            iy,
            isz,
        );
    }

    if it.arrow && st.cfg.shortcut_arrow {
        draw_shortcut_arrow(surface, ix, iy, isz, opacity);
    }

    if !editing {
        if let Some(e) = eng.as_mut() {
            let lpx = st.cfg.label_logical_px();
            let base = cell.y + st.icon_top + st.cfg.icon_size as f64 + LABEL_BASE;
            let cell_x_px = cell.x * dpr;
            let cell_w_px = st.cw * dpr;
            let clip_x = (cell_x_px + cell_w_px).round() as i32 + 2;
            let fg_alpha = if ghost { 140 } else { 255 };
            let shadow = st.cfg.label_shadow && !ghost;
            for (n, line) in lines.iter().enumerate() {
                let tw = e.measure_width(line, lpx, scale, FontRole::UiRegular);
                let tx = (cell_x_px + (cell_w_px - tw as f64) * 0.5).round() as i32;
                let ty = ((base + n as f64 * st.cfg.label_line_height) * dpr).round() as i32;
                st.label_scratch.draw_shadowed_line(
                    surface,
                    e,
                    tx,
                    ty,
                    clip_x,
                    line,
                    lpx,
                    scale,
                    shadow,
                    (255, 255, 255),
                    fg_alpha,
                );
            }
        }
    }

    if st.kbd_focus
        && st.window_active
        && !ghost
        && st.current.as_deref() == Some(id)
    {
        draw_dotted_focus_rect(surface, to_px(fr.x), to_px(fr.y), to_px(fr.w), to_px(fr.h), scale);
    }
}

fn draw_desktop_base_icons(
    surface: &mut ShmSurface,
    st: &mut DesktopState,
    eng: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    shell_text_mode: TextMode,
    include_hover: bool,
    only: Option<&HashSet<String>>,
) {
    if !st.cfg.show_icons {
        return;
    }
    if let Some(e) = eng.as_mut() {
        e.set_mode(st.label_mode());
    }

    let full_set = st.full_ids();
    let mut order = st.live_order();
    if let Some(only) = only {
        order.retain(|id| only.contains(id));
    }
    let editing_id = st.editing_id().map(str::to_string);
    let mut late = Vec::new();

    for id in &order {
        if full_set.contains(id) {
            late.push(id.clone());
            continue;
        }
        // Selected items of a multi-selection keep their highlight even with a short label.
        let sel = st.selected.contains(id);
        let hot = include_hover && st.hover.as_deref() == Some(id.as_str());
        let drop_hot = include_hover && st.drop_hot.as_deref() == Some(id.as_str());
        let editing = editing_id.as_deref() == Some(id.as_str());
        draw_single_item(
            surface,
            st,
            eng,
            icon_loader,
            id,
            sel,
            hot,
            drop_hot,
            editing,
            None,
            false,
            false,
        );
    }

    for id in &late {
        let sel = st.selected.contains(id);
        let hot = include_hover && st.hover.as_deref() == Some(id.as_str());
        let drop_hot = include_hover && st.drop_hot.as_deref() == Some(id.as_str());
        let editing = editing_id.as_deref() == Some(id.as_str());
        draw_single_item(
            surface,
            st,
            eng,
            icon_loader,
            id,
            sel,
            hot,
            drop_hot,
            editing,
            None,
            false,
            true,
        );
    }

    if let Some(e) = eng.as_mut() {
        e.set_mode(shell_text_mode);
    }
}

fn draw_desktop_dynamic_overlay(
    surface: &mut ShmSurface,
    st: &mut DesktopState,
    eng: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    shell_text_mode: TextMode,
    draw_hover_frames: bool,
) {
    if !st.cfg.show_icons {
        return;
    }
    if let Some(e) = eng.as_mut() {
        e.set_mode(st.label_mode());
    }

    if draw_hover_frames {
        let dpr = st.scale as f64;
        let to_px = |v: f64| (v * dpr).round() as i32;
        let border_t = st.scale.round().max(1.0) as i32;
        let full_set = st.full_ids();
        let mut draw_hot_frame = |id: &str, drop_hot: bool, st: &mut DesktopState, eng: &mut Option<TextEngine>| {
            if !st.by_id.contains_key(id) {
                return;
            }
            let sel = st.selected.contains(id);
            let full = full_set.contains(id);
            let fr = st.frame_rect(id, full, None, eng.as_mut());
            let (fill, edge) = if sel || drop_hot {
                (SELHOT_FILL, SELHOT_EDGE)
            } else {
                (HOT_FILL, HOT_EDGE)
            };
            let fx = to_px(fr.x);
            let fy = to_px(fr.y);
            let fw = to_px(fr.w);
            let fh = to_px(fr.h);
            blend_fill(surface, fx, fy, fw, fh, fill.0, fill.1);
            blend_stroke_rect(surface, fx, fy, fw, fh, border_t, edge.0, edge.1);
        };
        if let Some(hid) = st.hover.clone() {
            draw_hot_frame(&hid, false, st, eng);
        }
        if let Some(did) = st.drop_hot.clone() {
            draw_hot_frame(&did, true, st, eng);
        }
    }

    // Drag ghost preview at target snapped grid cell (only when over desktop, not external windows)!
    if let Some(drag) = st.drag.clone() {
        if drag.active && !drag.over_external && st.drop_hot.is_none() {
            let ghosts = st.moved_ghost_positions(&drag);
            for (gid, gpos) in ghosts {
                draw_single_item(
                    surface,
                    st,
                    eng,
                    icon_loader,
                    &gid,
                    false,
                    false,
                    false,
                    false,
                    Some(gpos),
                    true,
                    false,
                );
            }
        }
    }

    // Inline F2 rename editor box
    if let Some(e) = eng.as_mut() {
        e.set_mode(shell_text_mode);
    }
    if let (Some(ren), Some(lay), Some(e)) =
        (st.rename.clone(), st.rename_layout(eng.as_mut()), eng.as_mut())
    {
        draw_rename_box(surface, st, e, &ren, &lay);
    }

    // Marquee rubber-band selection rectangle
    if let Some(r) = st.lasso_px() {
        lasso::draw_band(surface, r, st.band_px(), r);
    }

    if let Some(e) = eng.as_mut() {
        e.set_mode(shell_text_mode);
    }
}

fn draw_rename_box(
    surface: &mut ShmSurface,
    st: &DesktopState,
    e: &mut TextEngine,
    ren: &InlineRename,
    lay: &RenameLayout,
) {
    let th = theme::current_theme();
    let light = th.apps_mode == ThemeMode::Light;
    let accent = theme::hex_to_rgb(&th.accent).unwrap_or((0, 120, 215));
    let edit_bg = if light { (255, 255, 255) } else { (32, 32, 32) };
    let edit_fg = if light { (0, 0, 0) } else { (255, 255, 255) };
    let dpr = st.scale as f64;
    let px = |v: f64| (v * dpr).round() as i32;
    let (bx, by, bw, bh) = (px(lay.rect.x), px(lay.rect.y), px(lay.rect.w), px(lay.rect.h));
    let t = st.scale.round().max(1.0) as i32;
    surface.fill_rect(bx, by, bw, bh, edit_bg);
    surface.stroke_rect(bx, by, bw, bh, t, accent);

    let lpx = st.cfg.label_logical_px();
    let scale = st.scale;
    let (asc, desc, _) = e.line_metrics(lpx, scale, FontRole::UiRegular);
    let chars: Vec<char> = ren.text.chars().collect();
    let part = |a: usize, b: usize| chars[a..b].iter().collect::<String>();
    let (sa, sb) = ren.sel_range();
    let caret_line = rename_caret_line(&lay.lines, ren.cursor);
    let right = bx + bw - t;
    for (n, &(a, b)) in lay.lines.iter().enumerate() {
        let y0 = by + px(RENAME_VPAD * 0.5 + n as f64 * lay.line_h);
        let y1 = by + px(RENAME_VPAD * 0.5 + (n + 1) as f64 * lay.line_h);
        let baseline = y0 + (y1 - y0 + asc - desc) / 2;
        let line_w = e.measure_width(part(a, b).trim_end(), lpx, scale, FontRole::UiRegular);
        let tx = bx + ((bw - line_w) / 2).max(t);

        // Before, inside and after the selection, each in its own colour.
        let (ia, ib) = (sa.clamp(a, b), sb.clamp(a, b));
        let mut x = tx;
        for (from, to, selected) in [(a, ia, false), (ia, ib, true), (ib, b, false)] {
            if from == to {
                continue;
            }
            let s = part(from, to);
            let w = e.measure_width(&s, lpx, scale, FontRole::UiRegular);
            if selected {
                surface.fill_rect(x, y0, w.min(right - x), y1 - y0, accent);
            }
            let fg = if selected { (255, 255, 255) } else { edit_fg };
            surface.draw_text(e, x, baseline, right, &s, lpx, scale, FontRole::UiRegular, fg);
            x += w;
        }
        if n == caret_line {
            let to = ren.cursor.clamp(a, b);
            let cx = tx + e.measure_width(&part(a, to), lpx, scale, FontRole::UiRegular);
            surface.fill_rect(cx.min(right - t).max(bx + t), y0, t, y1 - y0, edit_fg);
        }
    }
}

/// Copy the changed parts of the surface to the window and wait until the server has read them.
fn present_dirty(
    conn: &RustConnection,
    surface: &ShmSurface,
    win: Window,
    gc: u32,
    depth: u8,
    rects: &[PxRect],
) {
    if surface.uses_shm() {
        for r in rects {
            let _ = surface.present_rect(conn, win, gc, depth, r.x0, r.y0, r.x1 - r.x0, r.y1 - r.y0);
        }
        let _ = conn.sync();
    } else if !rects.is_empty() {
        let _ = surface.present(conn, win, gc, depth);
        let _ = conn.flush();
    }
}

fn draw_desktop_overlay(
    surface: &mut ShmSurface,
    st: &mut DesktopState,
    eng: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    shell_text_mode: TextMode,
) {
    draw_desktop_base_icons(surface, st, eng, icon_loader, shell_text_mode, true, None);
    draw_desktop_dynamic_overlay(surface, st, eng, icon_loader, shell_text_mode, false);
}

// ---------------------------------------------------------------------------
// Context Menus (1:1 with Python `menus.py` + Live Wallpapers Phase 2)
// ---------------------------------------------------------------------------

const PAGE_DISPLAY_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32"><g fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="butt" stroke-linejoin="miter"><rect x="3.2" y="6.2" width="25.6" height="16.4"/><line x1="16.0" y1="22.6" x2="16.0" y2="26.2"/><line x1="10.4" y1="26.2" x2="21.6" y2="26.2"/></g></svg>"##;

const SETTINGS_PERSONALISATION_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32"><g fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="butt" stroke-linejoin="miter"><polyline points="17.0,9.4 3.0,9.4 3.0,22.2 22.4,22.2 22.4,16.8"/><line x1="3.0" y1="19.2" x2="22.4" y2="19.2" stroke-width="1.15"/><line x1="12.6" y1="22.2" x2="12.6" y2="26.0"/><line x1="8.0" y1="26.0" x2="17.2" y2="26.0"/><polygon points="27.4,4.6 29.0,6.2 20.6,14.6 19.0,13.0"/><polygon points="19.0,13.0 20.6,14.6 17.6,17.2 15.0,18.0 16.0,15.6"/></g></svg>"##;

fn build_desktop_empty_menu_raw(
    st: &DesktopState,
    has_clip: bool,
    _live_scene: &LiveScene,
    has_gpu_tool: bool,
) -> Vec<MenuItem> {
    let mut view_sub = vec![
        MenuItem::action("view_large", "Large icons").with_mark(if st.cfg.icon_size == 96 {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
        MenuItem::action("view_medium", "Medium icons").with_mark(if st.cfg.icon_size == 48 {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
        MenuItem::action("view_small", "Small icons").with_mark(if st.cfg.icon_size == 32 {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
        MenuItem::Separator,
        MenuItem::action("auto_arrange", "Auto arrange icons").with_mark(if st.cfg.auto_arrange {
            MenuMark::Check
        } else {
            MenuMark::None
        }),
        MenuItem::action("align_grid", "Align icons to grid").with_mark(if st.cfg.align_to_grid {
            MenuMark::Check
        } else {
            MenuMark::None
        }),
        MenuItem::Separator,
        MenuItem::action("toggle_icons", "Show desktop icons").with_mark(if st.cfg.show_icons {
            MenuMark::Check
        } else {
            MenuMark::None
        }),
        MenuItem::Separator,
        MenuItem::action("save_layout", "Save icon layout..."),
    ];
    let snaps = snapshots::list_snapshots(&config_dir());
    let mut restore_sub: Vec<MenuItem> = Vec::new();
    for snap in snaps.iter().take(10) {
        if let Some(fname) = snap.path.file_name().and_then(|s| s.to_str()) {
            restore_sub.push(MenuItem::action(
                format!("restore_layout:{fname}"),
                snapshots::menu_label(snap),
            ));
        }
    }
    if !restore_sub.is_empty() {
        restore_sub.push(MenuItem::Separator);
    }
    restore_sub.push(MenuItem::action("restore_layout_more", "More..."));
    view_sub.push(MenuItem::submenu("Restore icon layout", restore_sub));
    if st.undo_arrange.is_some() {
        view_sub.push(MenuItem::action("undo_arrange", "Undo arrange").with_shortcut("Ctrl+Z"));
    }

    let sb = st.cfg.sort_by.as_str();
    let sort_sub = vec![
        MenuItem::action("sort_name", "Name").with_mark(if sb == "name" {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
        MenuItem::action("sort_size", "Size").with_mark(if sb == "size" {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
        MenuItem::action("sort_type", "Item type").with_mark(if sb == "type" {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
        MenuItem::action("sort_date", "Date modified").with_mark(if sb == "date" {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
    ];

    let can_undo = !st.undo.done.is_empty() || st.undo_arrange.is_some();
    let undo_label = if !st.undo.done.is_empty() {
        st.undo.undo_label()
    } else if st.undo_arrange.is_some() {
        "Undo Arrange".to_string()
    } else {
        "Undo".to_string()
    };
    let can_redo = !st.undo.undone.is_empty();
    let redo_label = st.undo.redo_label();

    let accent = theme::current_theme().accent;

    let mut out = vec![
        MenuItem::submenu("View", view_sub),
        MenuItem::submenu("Sort by", sort_sub),
        MenuItem::action("refresh", "Refresh"),
        MenuItem::Separator,
        MenuItem::action("paste", "Paste")
            .with_shortcut("Ctrl+V")
            .with_enabled(has_clip),
        MenuItem::action("paste_shortcut", "Paste shortcut").with_enabled(has_clip),
        MenuItem::Separator,
        MenuItem::action("undo", undo_label)
            .with_shortcut("Ctrl+Z")
            .with_enabled(can_undo),
        MenuItem::action("redo", redo_label)
            .with_shortcut("Ctrl+Y")
            .with_enabled(can_redo),
        MenuItem::Separator,
        MenuItem::action("terminal", "Open in Terminal"),
        MenuItem::action("arrange_menu", menu_order::TOOL_ARRANGE),
    ];
    if has_gpu_tool {
        out.push(MenuItem::Separator);
        out.push(
            MenuItem::action("gpu_driver_settings", "Graphics Driver Settings")
                .with_icon("nvidia-settings"),
        );
    }
    out.push(MenuItem::Separator);
    let mut new_sub = vec![
        MenuItem::action("new_folder", "Folder").with_icon("folder"),
        MenuItem::action("new_shortcut", "Shortcut").with_icon("application-x-executable"),
        MenuItem::Separator,
        MenuItem::action("new_text", "Text Document").with_icon("nfua-notepad"),
    ];
    if let Some(tdir) = templates_dir() {
        for tpl in list_template_files(&tdir) {
            if let Some(fname) = tpl.file_name().and_then(|n| n.to_str()) {
                let stem = tpl
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(fname);
                new_sub.push(
                    MenuItem::action(format!("new_template:{fname}"), stem)
                        .with_icon("text-x-generic"),
                );
            }
        }
    }
    out.push(MenuItem::submenu("New", new_sub));
    out.push(MenuItem::Separator);
    if st.cfg.effective_wp_mode() == "slideshow" && !st.slideshow.list.is_empty() {
        out.push(MenuItem::action("next_bg", "Next desktop background"));
    }
    out.push(
        MenuItem::action("display", "Display settings")
            .with_icon(resolve_desktop_menu_icon_tinted("page-display", &accent)),
    );
    out.push(
        MenuItem::action("personalize", "Personalize")
            .with_icon(resolve_desktop_menu_icon_tinted("settings-personalisation", &accent)),
    );
    out
}

fn build_desktop_empty_menu_opts(
    st: &DesktopState,
    has_clip: bool,
    live_scene: &LiveScene,
    has_gpu_tool: bool,
    show_tools: bool,
) -> Vec<MenuItem> {
    let raw = build_desktop_empty_menu_raw(st, has_clip, live_scene, has_gpu_tool);
    menu_order::apply_menu_order(
        raw,
        st.menu_custom.order_for("desktop"),
        st.menu_custom.hidden_for("desktop"),
        show_tools,
    )
}

fn build_desktop_empty_menu(st: &DesktopState, has_clip: bool, live_scene: &LiveScene) -> Vec<MenuItem> {
    build_desktop_empty_menu_opts(st, has_clip, live_scene, find_gpu_driver_settings().is_some(), false)
}

/// Background the desktop's context menu is drawn on (same rule as the common menu renderer).
fn desktop_menu_bg() -> (u8, u8, u8) {
    let th = theme::current_theme();
    let light = th.apps_mode == ThemeMode::Light;
    if theme::ui_style().is_modern() {
        ModernTokens::from_mode_accent(light, &th.accent).card
    } else if light {
        (242, 242, 242)
    } else {
        (43, 43, 43)
    }
}

/// Accent as `#rrggbb` for a menu icon, lifted or darkened when it would blend into `menu_bg`.
fn visible_menu_tint(accent_hex: &str, menu_bg: (u8, u8, u8)) -> String {
    let accent = theme::hex_to_rgb(accent_hex)
        .or_else(|| theme::hex_to_rgb(theme::DEFAULT_ACCENT))
        .unwrap_or((0, 120, 215));
    let (r, g, b) = theme::ensure_visible_on_bg(accent, menu_bg, 3.5);
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn resolve_desktop_menu_icon_tinted(stem: &str, accent_hex: &str) -> String {
    let norm = visible_menu_tint(accent_hex, desktop_menu_bg());
    let fname = format!("{stem}.svg");
    for cand in [
        paths::xdg_base(XdgKind::Data).join("nfua/desktop/assets/menu").join(&fname),
        PathBuf::from("/usr/share/nfua/desktop/assets/menu").join(&fname),
        PathBuf::from("/usr/local/share/nfua/desktop/assets/menu").join(&fname),
    ] {
        if cand.is_file() {
            if let Some(s) = cand.to_str() {
                return format!("tinted:{norm}:{s}");
            }
        }
    }
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors().take(5) {
            let p = anc.join("nfua-desktop/assets/menu").join(&fname);
            if p.is_file() {
                if let Some(s) = p.to_str() {
                    return format!("tinted:{norm}:{s}");
                }
            }
        }
    }
    let inline = match stem {
        "page-display" => PAGE_DISPLAY_SVG,
        _ => SETTINGS_PERSONALISATION_SVG,
    };
    format!("tinted:{norm}:{inline}")
}

fn selected_regular_items<'a>(st: &'a DesktopState, it: &'a DesktopItem) -> Vec<&'a DesktopItem> {
    let mut out: Vec<&'a DesktopItem> = st
        .live_order()
        .into_iter()
        .filter(|id| !id.starts_with("::") && st.selected.contains(id))
        .filter_map(|id| st.by_id.get(&id).and_then(|&i| st.items.get(i)))
        .collect();
    if out.is_empty() && !it.is_special {
        out.push(it);
    }
    out
}

fn build_desktop_item_menu_raw(
    st: &DesktopState,
    it: &DesktopItem,
    has_clip: bool,
    light_menu: bool,
) -> Vec<MenuItem> {
    let glyph = |name: &str| item_ops::menu_glyph(name, light_menu);

    if it.is_special {
        match it.id.as_str() {
            "::pc" => {
                return vec![
                    MenuItem::action("item_open", "Open"),
                    MenuItem::Separator,
                    MenuItem::action("pc_manage", "Manage"),
                    MenuItem::action("pc_map_drive", "Map network drive..."),
                    MenuItem::action("pc_disconnect_drive", "Disconnect network drive..."),
                    MenuItem::Separator,
                    MenuItem::action("pc_pin_start", "Pin to Start"),
                    MenuItem::action("item_delete", "Delete").with_icon(glyph("delete")),
                    MenuItem::action("item_rename", "Rename").with_icon(glyph("rename")),
                    MenuItem::Separator,
                    MenuItem::action("item_props", "Properties").with_icon(glyph("properties")),
                ];
            }
            "::trash" => {
                return vec![
                    MenuItem::action("item_open", "Open"),
                    MenuItem::Separator,
                    MenuItem::action("empty_trash", "Empty Recycle Bin").with_enabled(st.trash_full),
                    MenuItem::Separator,
                    MenuItem::action("item_props", "Properties").with_icon(glyph("properties")),
                ];
            }
            "::home" => {
                return vec![
                    MenuItem::action("item_open", "Open"),
                    MenuItem::action("home_terminal", "Open in Terminal").with_icon("utilities-terminal"),
                    MenuItem::Separator,
                    MenuItem::action("home_paste", "Paste").with_enabled(has_clip),
                    MenuItem::Separator,
                    MenuItem::action("item_delete", "Delete").with_icon(glyph("delete")),
                    MenuItem::action("item_rename", "Rename").with_icon(glyph("rename")),
                    MenuItem::Separator,
                    MenuItem::action("item_props", "Properties").with_icon(glyph("properties")),
                ];
            }
            "::network" => {
                return vec![
                    MenuItem::action("item_open", "Open"),
                    MenuItem::Separator,
                    MenuItem::action("pc_map_drive", "Map network drive..."),
                    MenuItem::Separator,
                    MenuItem::action("item_delete", "Delete").with_icon(glyph("delete")),
                    MenuItem::action("item_rename", "Rename").with_icon(glyph("rename")),
                    MenuItem::Separator,
                    MenuItem::action("item_props", "Properties").with_icon(glyph("properties")),
                ];
            }
            "::control_panel" => {
                return vec![
                    MenuItem::action("item_open", "Open"),
                    MenuItem::Separator,
                    MenuItem::action("item_delete", "Delete").with_icon(glyph("delete")),
                ];
            }
            _ => {
                return vec![
                    MenuItem::action("item_open", "Open"),
                    MenuItem::Separator,
                    MenuItem::action("item_delete", "Delete").with_icon(glyph("delete")),
                    MenuItem::action("item_rename", "Rename").with_icon(glyph("rename")),
                    MenuItem::Separator,
                    MenuItem::action("item_props", "Properties").with_icon(glyph("properties")),
                ];
            }
        }
    }

    let sel = selected_regular_items(st, it);
    let single = sel.len() <= 1;
    let first = sel.first().copied().unwrap_or(it);
    let first_path = first.path.as_deref();
    let first_fname = first_path
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or(&first.id);
    let first_ext = item_ops::ext_of(first_fname);

    // 1. Open (default item — no noisy "Enter" shortcut clutter!)
    let mut items = vec![MenuItem::action("item_open", "Open")];

    // 2. Open with ▸
    if single && !first.is_dir {
        if let Some(p) = first_path {
            let mut ow_items: Vec<MenuItem> = item_ops::discover_open_with_apps(p)
                .into_iter()
                .map(|(lbl, cmd)| MenuItem::action(format!("open_with:{cmd}"), lbl))
                .collect();
            if !ow_items.is_empty() {
                ow_items.push(MenuItem::Separator);
            }
            ow_items.push(MenuItem::action("item_open_with_choose", "Choose another app..."));
            items.push(MenuItem::submenu("Open with", ow_items));
        }
    }

    // 3. Quick Look (Ctrl+Space)
    if single {
        items.push(
            MenuItem::action("item_quick_look", "Quick Look")
                .with_shortcut("Ctrl+Space")
                .with_icon(glyph("preview")),
        );
    }

    // 4. Context-specific primary actions: Images / Text & .desktop / Archives / Disk images
    if single && !first.is_dir {
        if let Some(p) = first_path {
            if item_ops::is_image_ext(&first_ext) || is_picture_path(p) {
                items.push(
                    MenuItem::action("set_wallpaper", "Set as desktop background")
                        .with_icon(glyph("wallpaper")),
                );
                items.push(
                    MenuItem::action("item_edit_paint", "Edit with Paint").with_icon("nfua-paint"),
                );
            } else if item_ops::is_text_like(p) {
                items.push(
                    MenuItem::action("item_edit_notepad", "Edit with Notepad")
                        .with_icon("nfua-notepad"),
                );
            }
        }
    }

    // Archive extraction entries
    let any_archive = sel.iter().any(|e| {
        !e.is_dir
            && e.path
                .as_deref()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .is_some_and(item_ops::is_archive_name)
    });
    if any_archive {
        items.push(MenuItem::action("item_extract_all", "Extract All..."));
        items.push(MenuItem::action("item_extract_here", "Extract here"));
        let to_lbl = if single {
            format!("Extract to \"{}/\"", item_ops::archive_stem(first_fname))
        } else {
            "Extract each to its own folder".to_string()
        };
        items.push(MenuItem::action("item_extract_folder", to_lbl));
    }

    // Disk image (.iso / .img): Mount / Unmount & Write to USB...
    if single && !first.is_dir && item_ops::is_disk_image_name(first_fname) {
        if let Some(p) = first_path {
            if item_ops::image_loop_devices(p).is_empty() {
                items.push(MenuItem::action("item_iso_mount", "Mount"));
            } else {
                items.push(MenuItem::action("item_iso_unmount", "Unmount"));
            }
            items.push(MenuItem::action("item_iso_write_usb", "Write to USB..."));
        }
    }

    // 5. Actions ▸ submenu
    let mut act_sub = vec![
        MenuItem::action("item_terminal", "Open Terminal here").with_icon("utilities-terminal"),
    ];
    if single && !first.is_dir {
        act_sub.push(MenuItem::action("item_checksums", "Checksums (SHA-256 / MD5)..."));
    }
    act_sub.push(MenuItem::Separator);
    act_sub.push(MenuItem::action("item_compress_zip", "Compress to ZIP"));
    act_sub.push(MenuItem::action("item_compress_targz", "Compress to tar.gz"));
    act_sub.push(MenuItem::action("item_compress_7z", "Compress to 7z"));
    if single {
        act_sub.push(MenuItem::Separator);
        act_sub.push(MenuItem::action("item_share", "Give access to..."));
    }
    if single && !first.is_dir {
        if let Some(p) = first_path {
            if item_ops::is_shell_or_exec(p) {
                act_sub.push(MenuItem::Separator);
                act_sub.push(MenuItem::action("item_run_terminal", "Run in Terminal"));
                if !item_ops::is_executable(p) {
                    act_sub.push(MenuItem::action("item_make_exec", "Make executable"));
                }
            }
        }
    }
    items.push(MenuItem::submenu("Actions", act_sub));

    items.push(MenuItem::Separator);

    // 6. Send to ▸ submenu
    let home = paths::home_dir();
    let mut send_sub = vec![
        MenuItem::action("item_shortcut_desktop", "Desktop (create shortcut)"),
        MenuItem::action(
            format!("item_copy_to:{}", home.join("Documents").display()),
            "Documents",
        ),
        MenuItem::action(
            format!("item_copy_to:{}", home.join("Downloads").display()),
            "Downloads",
        ),
        MenuItem::action("item_compress_zip", "Compressed (zipped) folder"),
    ];
    let removables = item_ops::list_mounted_removable_drives();
    if !removables.is_empty() {
        send_sub.push(MenuItem::Separator);
        for (lbl, mp) in removables {
            send_sub.push(
                MenuItem::action(format!("item_copy_to:{}", mp.display()), lbl)
                    .with_icon("drive-removable-media"),
            );
        }
    }
    items.push(MenuItem::submenu("Send to", send_sub));

    // 7. Rating ▸ submenu
    let cur_rating = if single {
        first_path.map(item_ops::get_rating).unwrap_or(0)
    } else {
        0
    };
    let mut rate_sub = vec![
        MenuItem::action("item_rate:0", "Clear rating").with_mark(if single && cur_rating == 0 {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
    ];
    for stars in 1u8..=5 {
        rate_sub.push(
            MenuItem::action(format!("item_rate:{stars}"), "★".repeat(stars as usize)).with_mark(
                if single && cur_rating == stars {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                },
            ),
        );
    }
    items.push(MenuItem::submenu("Rating", rate_sub));

    items.push(MenuItem::Separator);

    // 8. Cut / Copy / Copy to ▸ / Move to ▸
    items.push(MenuItem::action("item_cut", "Cut").with_icon(glyph("cut")));
    items.push(MenuItem::action("item_copy", "Copy").with_icon(glyph("copy")));
    if single && first.is_dir {
        items.push(MenuItem::action("item_paste_into", "Paste").with_enabled(has_clip));
    }

    let cm_targets = item_ops::list_copy_move_targets();
    let mut copy_to_sub: Vec<MenuItem> = cm_targets
        .iter()
        .map(|(lbl, p)| MenuItem::action(format!("item_copy_to:{}", p.display()), lbl.clone()))
        .collect();
    copy_to_sub.push(MenuItem::Separator);
    copy_to_sub.push(MenuItem::action("item_copy_to_choose", "Choose location..."));
    items.push(MenuItem::submenu("Copy to", copy_to_sub));

    let mut move_to_sub: Vec<MenuItem> = cm_targets
        .iter()
        .map(|(lbl, p)| MenuItem::action(format!("item_move_to:{}", p.display()), lbl.clone()))
        .collect();
    move_to_sub.push(MenuItem::Separator);
    move_to_sub.push(MenuItem::action("item_move_to_choose", "Choose location..."));
    items.push(MenuItem::submenu("Move to", move_to_sub));

    items.push(MenuItem::Separator);

    // 9. Duplicate, Create link in..., Create shortcut, Delete, Rename, Edit/Arrange menu
    items.push(MenuItem::action("item_duplicate", "Duplicate").with_shortcut("Ctrl+D"));
    items.push(MenuItem::action("item_create_link_in", "Create link in..."));
    items.push(MenuItem::action("item_create_shortcut", "Create shortcut"));
    items.push(MenuItem::action("item_delete", "Delete").with_icon(glyph("delete")));
    items.push(
        MenuItem::action("item_rename", "Rename")
            .with_icon(glyph("rename"))
            .with_enabled(single),
    );
    items.push(MenuItem::action("item_edit_menu", menu_order::TOOL_EDIT));
    items.push(MenuItem::action("item_arrange_menu", menu_order::TOOL_ARRANGE));

    items.push(MenuItem::Separator);

    // 10. Copy as path & Properties
    items.push(MenuItem::action("item_copy_path", "Copy as path"));
    items.push(MenuItem::action("item_props", "Properties").with_icon(glyph("properties")));
    items
}

fn build_desktop_item_menu_opts(
    st: &DesktopState,
    it: &DesktopItem,
    has_clip: bool,
    light_menu: bool,
    show_tools: bool,
) -> Vec<MenuItem> {
    let raw = build_desktop_item_menu_raw(st, it, has_clip, light_menu);
    if it.is_special {
        return raw;
    }
    menu_order::apply_menu_order(
        raw,
        st.menu_custom.order_for("items"),
        st.menu_custom.hidden_for("items"),
        show_tools,
    )
}

#[cfg(test)]
fn build_desktop_item_menu(st: &DesktopState, it: &DesktopItem, has_clip: bool) -> Vec<MenuItem> {
    let light_menu = theme::current_theme().apps_mode == ThemeMode::Light;
    build_desktop_item_menu_opts(st, it, has_clip, light_menu, false)
}

// ---------------------------------------------------------------------------
// Launching & Occlusion Checks
// ---------------------------------------------------------------------------

fn spawn_detached(cmd: &str, args: &[&str], cwd: Option<&Path>) {
    let mut c = Command::new(cmd);
    c.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = cwd {
        c.current_dir(dir);
    }
    if let Ok(mut child) = c.spawn() {
        let hint = if cmd == "xdg-open" {
            args.first().copied().unwrap_or(cmd)
        } else {
            cmd
        };
        nfua_common_rs::x11::notify_app_starting(nfua_common_rs::x11::app_starting_timeout_ms(hint));
        // Reap every detached child cleanly so zero <defunct> zombies accumulate.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

#[derive(Debug, Default)]
struct BgJobDone {
    need_rescan: bool,
    undo_creates: Vec<PathBuf>,
    /// `(original, trashed file, .trashinfo)` of one finished delete, for a single Undo step.
    undo_deletes: Vec<(PathBuf, PathBuf, PathBuf)>,
    hint_spot: Option<(String, (f64, f64))>,
    select_and_rename: Option<String>,
}

static BG_FILE_JOBS: AtomicUsize = AtomicUsize::new(0);
/// Delete jobs run one after another: two of them must never pick the same free name in the
/// Recycle Bin (the second rename would silently replace the first file).
static BG_FILE_QUEUE: Mutex<()> = Mutex::new(());

/// Run `work` off the X11 thread and wake the desktop with its result.
fn spawn_bg_file_job(wake: &BgWakeHandle, work: impl FnOnce() -> BgJobDone + Send + 'static) {
    struct Running;
    impl Drop for Running {
        fn drop(&mut self) {
            BG_FILE_JOBS.fetch_sub(1, Ordering::SeqCst);
        }
    }
    BG_FILE_JOBS.fetch_add(1, Ordering::SeqCst);
    let running = Running;
    let wake = wake.clone();
    std::thread::spawn(move || {
        let _running = running;
        let _turn = BG_FILE_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        wake.notify(work());
    });
}

/// Give running delete jobs a moment before the process ends or re-executes itself.
fn wait_bg_file_jobs(limit: Duration) {
    let t0 = Instant::now();
    while BG_FILE_JOBS.load(Ordering::SeqCst) > 0 && t0.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn format_trash_confirm_body(targets: &[PathBuf]) -> String {
    if targets.len() == 1 {
        let fname = targets[0]
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| targets[0].display().to_string());
        format!("Are you sure you want to move '{fname}' to the Recycle Bin?")
    } else {
        format!(
            "Are you sure you want to move these {} items to the Recycle Bin?",
            targets.len()
        )
    }
}

/// Space between the rename box's border and its text (logical px).
const RENAME_PAD: f64 = 4.0;
/// Extra height around the text lines of the rename box (logical px).
const RENAME_VPAD: f64 = 6.0;
const RENAME_MIN_W: f64 = 32.0;

/// Geometry and wrapped text of the inline rename box.
#[derive(Debug, Clone, PartialEq)]
struct RenameLayout {
    rect: RectF,
    /// Char ranges of the visible lines.
    lines: Vec<(usize, usize)>,
    line_h: f64,
}

/// Split `text` into lines of at most `width` without losing a character: the ranges follow each other,
/// so every caret position has a place. Breaks where the icon's label breaks.
fn wrap_rename_lines(text: &str, width: f64, measure: &mut dyn FnMut(&str) -> f64) -> Vec<(usize, usize)> {
    let chars: Vec<char> = text.chars().collect();
    let mut lines = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let mut fit = start;
        let mut line = String::new();
        while fit < chars.len() {
            line.push(chars[fit]);
            if measure(line.trim_end()) > width {
                break;
            }
            fit += 1;
        }
        if fit == chars.len() {
            lines.push((start, fit));
            break;
        }
        let fit = fit.max(start + 1);
        // A space stays at the end of its line; other breaks must keep the line half full.
        let end = (start + 1..=fit)
            .rev()
            .find(|&i| {
                chars[i - 1] == ' '
                    || (labels::soft_break_kind(&chars, i) == 1 && 2 * (i - start) >= fit - start)
            })
            .unwrap_or(fit);
        lines.push((start, end));
        start = end;
    }
    if lines.is_empty() {
        lines.push((0, 0));
    }
    lines
}

/// Line that shows the caret: at a line break it belongs to the following line.
fn rename_caret_line(lines: &[(usize, usize)], cursor: usize) -> usize {
    lines.iter().rposition(|&(a, _)| a <= cursor).unwrap_or(0)
}

/// The box hugs its text, stays centered under the icon, never leaves the icon's cell sideways (so it
/// cannot cut a neighbour's label) and grows downward. `top` is its place right below the icon.
fn compute_rename_layout(
    text: &str,
    cursor: usize,
    cell: &RectF,
    top: f64,
    area: &RectF,
    line_h: f64,
    mut measure: impl FnMut(&str) -> f64,
) -> RenameLayout {
    let max_w = cell.w.max(RENAME_MIN_W);
    let mut lines = wrap_rename_lines(text, max_w - 2.0 * RENAME_PAD, &mut measure);
    let chars: Vec<char> = text.chars().collect();
    let widest = lines
        .iter()
        .map(|&(a, b)| measure(chars[a..b].iter().collect::<String>().trim_end()))
        .fold(0.0, f64::max);
    let w = (widest + 2.0 * RENAME_PAD).clamp(RENAME_MIN_W, max_w);

    // A name taller than the desktop scrolls with the caret.
    let room = (((area.h - RENAME_VPAD) / line_h).floor() as usize).max(1);
    if lines.len() > room {
        let first = (rename_caret_line(&lines, cursor) + 1).saturating_sub(room);
        lines = lines[first..first + room].to_vec();
    }
    let h = lines.len() as f64 * line_h + RENAME_VPAD;
    let x = cell.x + (cell.w - w) * 0.5;
    let y = top.min(area.y + area.h - h).max(area.y);
    RenameLayout { rect: RectF { x, y, w, h }, lines, line_h }
}

/// Move `targets` to the Recycle Bin on a worker (from another drive this copies every byte).
fn trash_in_background(targets: Vec<PathBuf>, record_undo: bool, wake: &BgWakeHandle) {
    spawn_bg_file_job(wake, move || {
        let mut undo_deletes = Vec::new();
        for p in targets {
            if let Ok((dst, info)) = move_to_trash_tracked(&p) {
                if record_undo {
                    undo_deletes.push((p, dst, info));
                }
            }
        }
        BgJobDone {
            need_rescan: true,
            undo_deletes,
            ..BgJobDone::default()
        }
    });
}

/// Empty the Recycle Bin on a worker; the receiver fires (or disconnects) when it is done.
fn empty_trash_in_background(wake: &BgWakeHandle) -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    spawn_bg_file_job(wake, move || {
        empty_local_trash();
        let _ = tx.send(());
        BgJobDone {
            need_rescan: true,
            ..BgJobDone::default()
        }
    });
    rx
}

#[derive(Clone)]
struct BgWakeHandle {
    tx: mpsc::Sender<BgJobDone>,
    write_end: Option<Arc<File>>,
}

impl BgWakeHandle {
    fn notify(&self, done: BgJobDone) {
        let _ = self.tx.send(done);
        if let Some(ref wf) = self.write_end {
            let _ = (&**wf).write(&[1u8]);
        }
    }
}

struct BgWakeChannel {
    rx: mpsc::Receiver<BgJobDone>,
    tx: mpsc::Sender<BgJobDone>,
    read_end: Option<File>,
    write_end: Option<Arc<File>>,
}

impl BgWakeChannel {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let mut fds = [-1i32; 2];
        let (read_end, write_end) = unsafe {
            if libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) == 0 {
                (
                    Some(File::from_raw_fd(fds[0])),
                    Some(Arc::new(File::from_raw_fd(fds[1]))),
                )
            } else {
                (None, None)
            }
        };
        Self {
            rx,
            tx,
            read_end,
            write_end,
        }
    }

    fn handle(&self) -> BgWakeHandle {
        BgWakeHandle {
            tx: self.tx.clone(),
            write_end: self.write_end.clone(),
        }
    }

    fn read_fd(&self) -> RawFd {
        self.read_end.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1)
    }

    fn write_end_handle(&self) -> Option<Arc<File>> {
        self.write_end.clone()
    }

    fn drain(&self) -> Vec<BgJobDone> {
        if let Some(ref rf) = self.read_end {
            let mut buf = [0u8; 64];
            loop {
                match (&*rf).read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
        let mut out = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            out.push(item);
        }
        out
    }
}

/// Build the exact CLI argument list for `nfua-explorer --copy-job <copy|move> <DEST_DIR> <SRCS...>`.
pub fn build_copy_job_argv(is_move: bool, dest_dir: &Path, sources: &[PathBuf]) -> Vec<String> {
    let mut argv = Vec::with_capacity(3 + sources.len());
    argv.push("--copy-job".to_string());
    argv.push(if is_move { "move" } else { "copy" }.to_string());
    argv.push(dest_dir.to_string_lossy().into_owned());
    for s in sources {
        argv.push(s.to_string_lossy().into_owned());
    }
    argv
}

fn build_copy_job_os_argv(is_move: bool, dest_dir: &Path, sources: &[PathBuf]) -> Vec<OsString> {
    let mut argv = Vec::with_capacity(3 + sources.len());
    argv.push(OsString::from("--copy-job"));
    argv.push(OsString::from(if is_move { "move" } else { "copy" }));
    argv.push(dest_dir.as_os_str().to_os_string());
    for s in sources {
        argv.push(s.as_os_str().to_os_string());
    }
    argv
}

fn resolve_explorer_bin() -> PathBuf {
    if let Some(arg0) = env::args_os().next() {
        let p0 = PathBuf::from(arg0);
        if let Some(dir) = p0.parent() {
            if !dir.as_os_str().is_empty() {
                let sibling = dir.join("nfua-explorer");
                if sibling.is_file() {
                    return sibling;
                }
            }
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("nfua-explorer");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    let local_bin = paths::home_dir().join(".local/bin/nfua-explorer");
    if local_bin.is_file() {
        return local_bin;
    }
    PathBuf::from("nfua-explorer")
}

/// Dispatch a non-blocking Copy or Move job off Desktop's main X11 thread.
///
/// Spawns `nfua-explorer --copy-job <copy|move> <dest_dir> <sources...>` detached (with a
/// tiny waiter thread that reaps the child and wakes Desktop to rescan). If `nfua-explorer`
/// cannot be spawned (or in isolated test/automation mode), runs the operation on a background
/// `std::thread::spawn` and wakes Desktop over the `BgWakeHandle` channel so the X11 loop
/// never blocks for even 1 ms.
fn dispatch_copy_move_job(
    is_move: bool,
    dest_dir: &Path,
    sources: Vec<PathBuf>,
    wake: &BgWakeHandle,
    test_mode: bool,
) -> bool {
    let sources: Vec<PathBuf> = sources
        .into_iter()
        .filter(|s| !s.as_os_str().is_empty())
        .collect();
    if sources.is_empty() || !allow_file_mutation(dest_dir, test_mode) {
        return false;
    }

    if !test_mode && !paths::in_automation() {
        let bin = resolve_explorer_bin();
        let argv = build_copy_job_os_argv(is_move, dest_dir, &sources);
        let mut cmd = Command::new(&bin);
        cmd.args(&argv)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            let wake_c = wake.clone();
            std::thread::spawn(move || {
                let _ = child.wait();
                wake_c.notify(BgJobDone {
                    need_rescan: true,
                    ..BgJobDone::default()
                });
            });
            return true;
        }
    }

    // Background-thread fallback (isolated unit tests or if nfua-explorer isn't installed yet)
    let dest = dest_dir.to_path_buf();
    let wake_c = wake.clone();
    std::thread::spawn(move || {
        let _ = fs::create_dir_all(&dest);
        let mut undo_creates = Vec::new();
        for src in &sources {
            if !src.exists() && fs::symlink_metadata(src).is_err() {
                continue;
            }
            if is_move && src.parent() == Some(dest.as_path()) {
                continue;
            }
            let base = src.file_name().and_then(|s| s.to_str()).unwrap_or("item");
            let dst = unique_path(&dest, base);
            let ok = if is_move {
                move_path(src, &dst).is_ok()
            } else {
                copy_recursive(src, &dst).is_ok()
            };
            if ok && !is_move {
                undo_creates.push(dst);
            }
        }
        wake_c.notify(BgJobDone {
            need_rescan: true,
            undo_creates,
            ..BgJobDone::default()
        });
    });
    true
}

/// Ask what to do when an inline rename targets a name already in use: "Yes" renames to the
/// next free `name (N).ext`, "No" reopens the rename box with the typed text so it can be fixed.
/// Returns (redraw, rescan).
fn resolve_rename_conflict(
    st: &mut DesktopState,
    conflict: RenameConflict,
    ui: &mut DesktopOpenUi<'_>,
) -> (bool, bool) {
    let accept = if let Some(ref mut eng) = ui.text_engine {
        eng.set_mode(ui.shell_text_mode);
        let light = theme::current_theme().apps_mode == ThemeMode::Light;
        let (conn, win, gc, depth) = (ui.conn, ui.win, ui.gc, ui.depth);
        let surface = &mut *ui.surface;
        let mut repaint = || {
            let _ = surface.present(conn, win, gc, depth);
            let _ = conn.flush();
        };
        let body = rename_conflict_body(&conflict.edit.item_id, &conflict.taken, &conflict.suggested);
        dialogs::show_confirm_dialog(
            conn,
            ui.screen_num,
            win,
            eng,
            ui.scale,
            light,
            &ConfirmOpts {
                title: "Rename File",
                heading: "This name is already in use",
                body: &body,
                confirm_label: "Yes",
                cancel_label: "No",
                danger: false,
            },
            &mut repaint,
        )
    } else {
        false
    };
    if accept {
        let new_p = st.cfg.desktop_dir.join(&conflict.suggested);
        let done = st.apply_file_rename(&conflict.edit.item_id, &conflict.old_path, &new_p);
        return (true, done);
    }
    st.rename = Some(conflict.edit.reopened());
    (true, false)
}

fn rename_conflict_body(old: &str, taken: &str, suggested: &str) -> String {
    format!("'{taken}' is already in use. Would you like to rename '{old}' to '{suggested}' instead?")
}

struct DesktopOpenUi<'a> {
    conn: &'a RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surface: &'a mut ShmSurface,
    text_engine: &'a mut Option<TextEngine>,
    scale: f32,
    shell_text_mode: TextMode,
}

fn open_desktop_file_path(p: &Path, is_dir: bool, ui: &mut DesktopOpenUi<'_>, test_mode: bool) {
    if test_mode || paths::in_automation() {
        return;
    }
    let ps = p.to_string_lossy().to_string();
    if is_dir {
        spawn_detached("nfua-explorer", &[&ps], Some(&paths::home_dir()));
        return;
    }
    let name = p
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();
    match item_ops::classify_file_open(p) {
        item_ops::FileOpenKind::AppImage => {
            let install_bin = item_ops::find_nfua_binary(&["nfua-install", "nfua-install-rs"]);
            match item_ops::plan_appimage_open(
                p,
                item_ops::is_executable(p),
                install_bin.as_deref(),
            ) {
                item_ops::AppImageOpenPlan::RunDirectly(path) => {
                    let _ = item_ops::launch_executable_direct(&path);
                }
                item_ops::AppImageOpenPlan::OpenInInstaller { file, .. } => {
                    let _ = item_ops::launch_app_installer_file(&file);
                }
                item_ops::AppImageOpenPlan::PromptRunOnce(path) => {
                    let ok = if let Some(ref mut eng) = ui.text_engine {
                        eng.set_mode(ui.shell_text_mode);
                        let light = theme::current_theme().apps_mode == ThemeMode::Light;
                        let conn = ui.conn;
                        let win = ui.win;
                        let gc = ui.gc;
                        let depth = ui.depth;
                        let surface = &mut *ui.surface;
                        let mut repaint = || {
                            let _ = surface.present(conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        dialogs::show_confirm_dialog(
                            conn,
                            ui.screen_num,
                            win,
                            eng,
                            ui.scale,
                            light,
                            &ConfirmOpts {
                                title: "Run AppImage",
                                heading: &format!("Run {name}?"),
                                body: "This AppImage is not marked executable yet. Only run AppImages from sources you trust.",
                                confirm_label: "Run once",
                                cancel_label: "Cancel",
                                danger: false,
                            },
                            &mut repaint,
                        )
                    } else {
                        false
                    };
                    if ok && item_ops::make_executable(&path).is_ok() {
                        let _ = item_ops::launch_executable_direct(&path);
                    }
                }
            }
        }
        item_ops::FileOpenKind::ExecutableInstaller => {
            let ext = item_ops::ext_of(&name);
            let query = item_ops::clean_installer_search_query(&name);
            let choice = if let Some(ref mut eng) = ui.text_engine {
                eng.set_mode(ui.shell_text_mode);
                let conn = ui.conn;
                let win = ui.win;
                let gc = ui.gc;
                let depth = ui.depth;
                let surface = &mut *ui.surface;
                let mut repaint = || {
                    let _ = surface.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                item_dialogs::show_exe_installer_dialog(
                    conn,
                    ui.screen_num,
                    win,
                    eng,
                    ui.scale,
                    &name,
                    &ext,
                    &query,
                    &mut repaint,
                )
            } else {
                item_dialogs::ExeInstallerChoice::Cancel
            };
            match choice {
                item_dialogs::ExeInstallerChoice::SearchAppInstaller => {
                    let _ = item_ops::launch_app_installer_search(&query);
                }
                item_dialogs::ExeInstallerChoice::OpenWith => {
                    if let Some(ref mut eng) = ui.text_engine {
                        eng.set_mode(ui.shell_text_mode);
                        let conn = ui.conn;
                        let win = ui.win;
                        let gc = ui.gc;
                        let depth = ui.depth;
                        let surface = &mut *ui.surface;
                        let mut repaint = || {
                            let _ = surface.present(conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        if let Some(cmd) = item_dialogs::show_path_prompt_dialog(
                            conn,
                            ui.screen_num,
                            win,
                            eng,
                            ui.scale,
                            "Open with",
                            "Command or application binary to open with:",
                            "",
                            "Open",
                            &mut repaint,
                        ) {
                            let _ = item_ops::launch_command_with_path(&cmd, p);
                        }
                    }
                }
                item_dialogs::ExeInstallerChoice::Cancel => {}
            }
        }
        item_ops::FileOpenKind::Normal => {
            spawn_detached("xdg-open", &[&ps], Some(&paths::home_dir()));
        }
    }
}

fn open_desktop_item(it: &DesktopItem, ui: &mut DesktopOpenUi<'_>, test_mode: bool) {
    if test_mode || paths::in_automation() {
        return;
    }
    if it.id == "::pc" {
        spawn_detached("nfua-explorer", &["My PC"], Some(&paths::home_dir()));
    } else if it.id == "::home" {
        let h = paths::home_dir();
        let hs = h.to_string_lossy().to_string();
        spawn_detached("nfua-explorer", &[&hs], Some(&h));
    } else if it.id == "::trash" {
        spawn_detached("nfua-explorer", &["trash:///"], Some(&paths::home_dir()));
    } else if it.id == "::network" {
        spawn_detached("nfua-explorer", &["network:///"], Some(&paths::home_dir()));
    } else if it.id == "::control_panel" {
        spawn_detached("nfua-settings", &["--control"], Some(&paths::home_dir()));
    } else if let Some(ref l) = it.launcher {
        if l.is_link {
            if let Some(ref url) = l.url {
                spawn_detached("xdg-open", &[url], Some(&paths::home_dir()));
            }
        } else if let Some(ref ex) = l.exec {
            let parts: Vec<&str> = ex
                .split_whitespace()
                .filter(|t| !matches!(*t, "%f" | "%F" | "%u" | "%U" | "%i" | "%c" | "%k"))
                .collect();
            if let Some((cmd, rest)) = parts.split_first() {
                spawn_detached(cmd, rest, Some(&paths::home_dir()));
            }
        }
    } else if let Some(ref p) = it.path {
        open_desktop_file_path(p, it.is_dir, ui, test_mode);
    }
}

#[allow(clippy::too_many_arguments)]
fn paste_from_clipboard(
    conn: &RustConnection,
    win: Window,
    st: &mut DesktopState,
    clip: &mut Option<ClipboardManager>,
    dest_dir: &Path,
    spot: Option<(f64, f64)>,
    as_shortcut: bool,
    bg_wake: &BgWakeHandle,
    test_mode: bool,
) -> bool {
    if !allow_file_mutation(dest_dir, test_mode) {
        return false;
    }
    let Some(cm) = clip.as_mut() else {
        return false;
    };
    let Some((src_paths, is_cut)) = cm.read_file_uris(conn, win, Duration::from_millis(200)) else {
        return false;
    };
    if src_paths.is_empty() {
        return false;
    }
    if let Some((gx, gy)) = spot {
        if dest_dir == st.cfg.desktop_dir {
            st.layout.hint_next(gx, gy, src_paths.len(), 60);
        }
    }
    if as_shortcut {
        let mut changed = false;
        for src in &src_paths {
            if src.as_os_str().is_empty() {
                continue;
            }
            let base = src.file_name().and_then(|s| s.to_str()).unwrap_or("item");
            let dst = unique_path(dest_dir, &format!("{base} - Shortcut"));
            if std::os::unix::fs::symlink(src, &dst).is_ok() {
                changed = true;
            }
        }
        return changed;
    }

    let is_move = is_cut || src_paths.iter().any(|s| st.cut_paths.contains(s));
    let dispatched = dispatch_copy_move_job(is_move, dest_dir, src_paths, bg_wake, test_mode);
    if dispatched && is_move {
        st.cut_paths.clear();
    }
    // Shortcuts return true to trigger immediate rescan; async jobs wake via bg_wake on completion.
    false
}

#[derive(Default)]
struct ItemActionOutcome {
    need_rescan: bool,
    cfg_changed: bool,
}

fn collect_selected_paths(st: &DesktopState, hit_id: Option<&str>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = st
        .live_order()
        .into_iter()
        .filter(|id| !id.starts_with("::") && st.selected.contains(id))
        .filter_map(|id| st.by_id.get(&id).and_then(|&i| st.items[i].path.clone()))
        .collect();
    if out.is_empty() {
        if let Some(hid) = hit_id {
            if !hid.starts_with("::") {
                if let Some(&idx) = st.by_id.get(hid) {
                    if let Some(ref p) = st.items[idx].path {
                        out.push(p.clone());
                    }
                }
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn dispatch_item_menu_action(
    act: &str,
    hit_id: Option<&str>,
    st: &mut DesktopState,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surface: &mut ShmSurface,
    text_engine: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    clipboard: &mut Option<ClipboardManager>,
    cursors: &mut CursorManager,
    scale: f32,
    shell_text_mode: TextMode,
    has_clip: bool,
    bg_wake: &BgWakeHandle,
    test_mode: bool,
) -> ItemActionOutcome {
    let mut out = ItemActionOutcome::default();
    let allow_mut = allow_file_mutation(&st.cfg.desktop_dir, test_mode);
    let allow_spawn = !test_mode && !paths::in_automation();
    let light_menu = theme::current_theme().apps_mode == ThemeMode::Light;
    let paths_sel = collect_selected_paths(st, hit_id);

    if let Some(cmd) = act.strip_prefix("open_with:") {
        if allow_spawn {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::launch_command_with_path(cmd, p);
            }
        }
        return out;
    }

    if let Some(stars_s) = act.strip_prefix("item_rate:") {
        if allow_mut {
            if let Ok(stars) = stars_s.parse::<u8>() {
                for p in &paths_sel {
                    let _ = item_ops::set_rating(p, stars);
                }
            }
        }
        return out;
    }

    if let Some(dest_s) = act.strip_prefix("item_copy_to:") {
        let dest_dir = PathBuf::from(dest_s);
        dispatch_copy_move_job(false, &dest_dir, paths_sel, bg_wake, test_mode);
        return out;
    }

    if let Some(dest_s) = act.strip_prefix("item_move_to:") {
        let dest_dir = PathBuf::from(dest_s);
        if allow_mut {
            dispatch_copy_move_job(true, &dest_dir, paths_sel, bg_wake, test_mode);
        }
        return out;
    }

    match act {
        "item_open" => {
            if let Some(hid) = hit_id {
                if let Some(&idx) = st.by_id.get(hid) {
                    let mut open_ui = DesktopOpenUi {
                        conn,
                        screen_num,
                        win,
                        gc,
                        depth,
                        surface,
                        text_engine,
                        scale,
                        shell_text_mode,
                    };
                    open_desktop_item(&st.items[idx], &mut open_ui, test_mode);
                }
            }
        }
        "item_open_with_choose" => {
            if let (Some(p), Some(eng)) = (paths_sel.first(), text_engine.as_mut()) {
                eng.set_mode(shell_text_mode);
                let mut repaint = || {
                    let _ = surface.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(cmd) = item_dialogs::show_path_prompt_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    "Open with",
                    "Command or application binary to open with:",
                    "",
                    "Open",
                    &mut repaint,
                ) {
                    if allow_spawn {
                        let _ = item_ops::launch_command_with_path(&cmd, p);
                    }
                }
            }
        }
        "item_quick_look" => {
            if !paths_sel.is_empty() {
                if let Some(eng) = text_engine.as_mut() {
                    eng.set_mode(shell_text_mode);
                    let quick_open = {
                        let mut repaint = || {
                            let _ = surface.present(conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        item_dialogs::show_quick_look_dialog(
                            conn,
                            screen_num,
                            win,
                            eng,
                            icon_loader,
                            st.explorer_icons.as_deref(),
                            &st.folder_style,
                            scale,
                            &paths_sel,
                            0,
                            &mut repaint,
                        )
                    };
                    if let Some(open_p) = quick_open {
                        let mut open_ui = DesktopOpenUi {
                            conn,
                            screen_num,
                            win,
                            gc,
                            depth,
                            surface,
                            text_engine,
                            scale,
                            shell_text_mode,
                        };
                        open_desktop_file_path(&open_p, open_p.is_dir(), &mut open_ui, test_mode);
                    }
                }
            }
        }
        "item_edit_notepad" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::launch_editor_notepad(p);
            }
        }
        "item_edit_paint" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::launch_editor_paint(p);
            }
        }
        "set_wallpaper" => {
            if let Some(p) = paths_sel.first() {
                let ps = p.to_string_lossy().to_string();
                persist_config_key("wallpaper.image", json!(ps));
                persist_config_key("wallpaper.mode", json!("picture"));
                persist_config_key("wallpaper.live", json!("off"));
                out.cfg_changed = true;
            }
        }
        "item_extract_here" if allow_mut => {
            for p in &paths_sel {
                if p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(item_ops::is_archive_name)
                {
                    let parent_d = p.parent().unwrap_or(&st.cfg.desktop_dir);
                    let dest = item_ops::smart_extract_here_dest(p, parent_d);
                    if item_ops::run_extract_sync(p, &dest).is_ok() {
                        if dest != parent_d {
                            st.undo.push(DesktopUndoAction::Create { path: dest });
                        }
                        out.need_rescan = true;
                    }
                }
            }
        }
        "item_extract_folder" if allow_mut => {
            for p in &paths_sel {
                if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                    if item_ops::is_archive_name(fname) {
                        let parent_d = p.parent().unwrap_or(&st.cfg.desktop_dir);
                        let dest = unique_path(parent_d, &item_ops::archive_stem(fname));
                        if item_ops::run_extract_sync(p, &dest).is_ok() {
                            st.undo.push(DesktopUndoAction::Create { path: dest });
                            out.need_rescan = true;
                        }
                    }
                }
            }
        }
        "item_extract_all" if allow_mut => {
            if let (Some(p), Some(eng)) = (paths_sel.first(), text_engine.as_mut()) {
                let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("archive");
                let parent_d = p.parent().unwrap_or(&st.cfg.desktop_dir);
                let def_dest = parent_d.join(item_ops::archive_stem(fname));
                eng.set_mode(shell_text_mode);
                let mut repaint = || {
                    let _ = surface.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(dest_s) = item_dialogs::show_path_prompt_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    "Extract All",
                    "Files will be extracted to this folder:",
                    &def_dest.display().to_string(),
                    "Extract",
                    &mut repaint,
                ) {
                    let dest = PathBuf::from(dest_s);
                    if allow_file_mutation(&dest, test_mode)
                        && item_ops::run_extract_sync(p, &dest).is_ok()
                    {
                        out.need_rescan = true;
                    }
                }
            }
        }
        "item_iso_mount" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                if let Ok(mp) = item_ops::mount_disk_image(p) {
                    let mps = mp.to_string_lossy().to_string();
                    spawn_detached("nfua-explorer", &[&mps], Some(&paths::home_dir()));
                }
            }
        }
        "item_iso_unmount" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::unmount_disk_image(p);
            }
        }
        "item_iso_write_usb" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::launch_write_to_usb(p);
            }
        }
        "item_terminal" if allow_spawn => {
            let cwd = paths_sel
                .first()
                .map(|p| if p.is_dir() { p.as_path() } else { p.parent().unwrap_or(&st.cfg.desktop_dir) })
                .unwrap_or(&st.cfg.desktop_dir);
            spawn_detached("nfua-terminal", &[], Some(cwd));
        }
        "item_checksums" => {
            if let (Some(p), Some(eng)) = (paths_sel.first(), text_engine.as_mut()) {
                eng.set_mode(shell_text_mode);
                let mut repaint = || {
                    let _ = surface.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(hash_to_copy) = item_dialogs::show_checksums_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    p,
                    &mut repaint,
                ) {
                    if let Some(cm) = clipboard.as_mut() {
                        cm.set_text(conn, win, hash_to_copy);
                    }
                }
            }
        }
        "item_compress_zip" | "item_compress_targz" | "item_compress_7z" if allow_mut => {
            if let Some(first_p) = paths_sel.first() {
                let (fmt, ext) = match act {
                    "item_compress_targz" => ("tar.gz", "tar.gz"),
                    "item_compress_7z" => ("7z", "7z"),
                    _ => ("zip", "zip"),
                };
                let stem = if paths_sel.len() == 1 {
                    first_p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Archive")
                        .to_string()
                } else {
                    "Archive".to_string()
                };
                let out_arc = unique_path(&st.cfg.desktop_dir, &format!("{stem}.{ext}"));
                if item_ops::run_compress_sync(fmt, &paths_sel, &out_arc).is_ok() {
                    st.undo.push(DesktopUndoAction::Create { path: out_arc });
                    out.need_rescan = true;
                }
            }
        }
        "item_share" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::launch_sharing(p, false);
            }
        }
        "item_run_terminal" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::launch_run_in_terminal(p);
            }
        }
        "item_make_exec" if allow_mut => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::make_executable(p);
            }
        }
        "item_shortcut_desktop" | "item_create_shortcut" if allow_mut => {
            for src in &paths_sel {
                if let Ok(dst) = item_ops::create_shortcut_in(src, &st.cfg.desktop_dir) {
                    st.undo.push(DesktopUndoAction::Create { path: dst });
                    out.need_rescan = true;
                }
            }
        }
        "item_create_link_in" if allow_mut => {
            if let Some(eng) = text_engine.as_mut() {
                eng.set_mode(shell_text_mode);
                let mut repaint = || {
                    let _ = surface.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(dest_s) = item_dialogs::show_path_prompt_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    "Create link in...",
                    "Target folder for symbolic link:",
                    &st.cfg.desktop_dir.display().to_string(),
                    "Create",
                    &mut repaint,
                ) {
                    let dest_dir = PathBuf::from(dest_s);
                    if allow_file_mutation(&dest_dir, test_mode) {
                        let _ = fs::create_dir_all(&dest_dir);
                        for src in &paths_sel {
                            if let Ok(dst) = item_ops::create_symlink_in(src, &dest_dir) {
                                if dest_dir == st.cfg.desktop_dir {
                                    st.undo.push(DesktopUndoAction::Create { path: dst });
                                    out.need_rescan = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        "item_copy_to_choose" => {
            if let Some(eng) = text_engine.as_mut() {
                eng.set_mode(shell_text_mode);
                let mut repaint = || {
                    let _ = surface.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(dest_s) = item_dialogs::show_path_prompt_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    "Copy to...",
                    "Destination folder:",
                    &paths::home_dir().display().to_string(),
                    "Copy",
                    &mut repaint,
                ) {
                    let dest_dir = PathBuf::from(dest_s);
                    dispatch_copy_move_job(false, &dest_dir, paths_sel, bg_wake, test_mode);
                }
            }
        }
        "item_move_to_choose" if allow_mut => {
            if let Some(eng) = text_engine.as_mut() {
                eng.set_mode(shell_text_mode);
                let mut repaint = || {
                    let _ = surface.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(dest_s) = item_dialogs::show_path_prompt_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    "Move to...",
                    "Destination folder:",
                    &paths::home_dir().display().to_string(),
                    "Move",
                    &mut repaint,
                ) {
                    let dest_dir = PathBuf::from(dest_s);
                    dispatch_copy_move_job(true, &dest_dir, paths_sel, bg_wake, test_mode);
                }
            }
        }
        "item_duplicate" if allow_mut => {
            if !paths_sel.is_empty() {
                let dest_dir = paths_sel[0]
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| st.cfg.desktop_dir.clone());
                if !test_mode && !paths::in_automation() {
                    dispatch_copy_move_job(false, &dest_dir, paths_sel, bg_wake, test_mode);
                } else {
                    let wake_c = bg_wake.clone();
                    std::thread::spawn(move || {
                        let mut undo_creates = Vec::new();
                        for src in &paths_sel {
                            if let Ok(dst) = item_ops::duplicate_path(src) {
                                undo_creates.push(dst);
                            }
                        }
                        wake_c.notify(BgJobDone {
                            need_rescan: true,
                            undo_creates,
                            ..BgJobDone::default()
                        });
                    });
                }
            }
        }
        "item_copy" | "item_cut" => {
            if !paths_sel.is_empty() {
                let is_cut = act == "item_cut";
                if let Some(cm) = clipboard.as_mut() {
                    cm.set_file_uris(conn, win, format_uri_list(&paths_sel), is_cut);
                }
                if is_cut {
                    st.cut_paths = paths_sel.into_iter().collect();
                } else {
                    st.cut_paths.clear();
                }
            }
        }
        "item_paste_into" => {
            if let Some(dir) = paths_sel.first().filter(|p| p.is_dir()).cloned() {
                let _ = paste_from_clipboard(conn, win, st, clipboard, &dir, None, false, bg_wake, test_mode);
            }
        }
        "item_copy_path" => {
            if !paths_sel.is_empty() {
                let txt = item_ops::format_copy_as_path(&paths_sel);
                if let Some(cm) = clipboard.as_mut() {
                    cm.set_text(conn, win, txt);
                }
            }
        }
        "item_rename" => {
            if let Some(hid) = hit_id {
                if let Some(&idx) = st.by_id.get(hid) {
                    st.rename = Some(InlineRename::start(&st.items[idx]));
                    cursors.set(conn, win, CursorKind::Text);
                }
            }
        }
        "item_edit_menu" | "item_arrange_menu" => {
            if let (Some(hid), Some(eng)) = (hit_id, text_engine.as_mut()) {
                if let Some(&idx) = st.by_id.get(hid) {
                    let it_clone = st.items[idx].clone();
                    eng.set_mode(shell_text_mode);
                    let raw = build_desktop_item_menu_raw(st, &it_clone, has_clip, light_menu);
                    let defaults = menu_order::default_menu_keys(&raw);
                    let start = menu_order::merge_order_keys(
                        st.menu_custom.order_for("items"),
                        &defaults,
                    );
                    let mut repaint = || {
                        let _ = surface.present(conn, win, gc, depth);
                        let _ = conn.flush();
                    };
                    if let Some(res) = menu_order::show_menu_arranger_dialog_titled(
                        conn,
                        screen_num,
                        win,
                        eng,
                        scale,
                        "Arrange menu — Desktop Items",
                        "Arrange Desktop item right-click menu",
                        &start,
                        &defaults,
                        st.menu_custom.hidden_for("items"),
                        &mut repaint,
                    ) {
                        if res.reset_default {
                            st.menu_custom.set_surface("items", Vec::new(), Vec::new());
                        } else {
                            st.menu_custom.set_surface("items", res.order, res.hidden);
                        }
                        let _ = st.menu_custom.save_to(&config_path());
                    }
                }
            }
        }
        "item_delete" => {
            if let Some(hid) = hit_id {
                if hid.starts_with("::") {
                    let ok = if let Some(eng) = text_engine.as_mut() {
                        eng.set_mode(shell_text_mode);
                        let mut repaint = || {
                            let _ = surface.present(conn, win, gc, depth);
                        };
                        let lbl = st
                            .by_id
                            .get(hid)
                            .map(|&i| st.items[i].label.clone())
                            .unwrap_or_default();
                        let body = format!("Remove the {lbl} icon from your desktop?");
                        dialogs::show_confirm_dialog(
                            conn,
                            screen_num,
                            win,
                            eng,
                            scale,
                            light_menu,
                            &ConfirmOpts {
                                title: "Confirm Delete",
                                heading: "Hide built-in desktop icon?",
                                body: &body,
                                confirm_label: "Remove",
                                cancel_label: "Cancel",
                                danger: true,
                            },
                            &mut repaint,
                        )
                    } else {
                        false
                    };
                    if ok {
                        let k = match hid {
                            "::pc" => "special.pc",
                            "::home" => "special.home",
                            "::trash" => "special.trash",
                            "::network" => "special.network",
                            "::control_panel" => "special.control_panel",
                            _ => "",
                        };
                        if !k.is_empty() {
                            persist_config_key(k, json!(false));
                            out.cfg_changed = true;
                        }
                    }
                } else if allow_mut && !paths_sel.is_empty() {
                    let ok = if let Some(eng) = text_engine.as_mut() {
                        eng.set_mode(shell_text_mode);
                        let mut repaint = || {
                            let _ = surface.present(conn, win, gc, depth);
                        };
                        let body = format_trash_confirm_body(&paths_sel);
                        dialogs::show_confirm_dialog(
                            conn,
                            screen_num,
                            win,
                            eng,
                            scale,
                            light_menu,
                            &ConfirmOpts {
                                title: "Delete File",
                                heading: "Move to Recycle Bin?",
                                body: &body,
                                confirm_label: "Move to Recycle Bin",
                                cancel_label: "Cancel",
                                danger: false,
                            },
                            &mut repaint,
                        )
                    } else {
                        false
                    };
                    if ok {
                        trash_in_background(paths_sel, true, bg_wake);
                    }
                }
            }
        }
        "empty_trash" if allow_mut => {
            let ok = if let Some(eng) = text_engine.as_mut() {
                eng.set_mode(shell_text_mode);
                let mut repaint = || {
                    let _ = surface.present(conn, win, gc, depth);
                };
                dialogs::show_confirm_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    light_menu,
                    &ConfirmOpts {
                        title: "Empty Recycle Bin",
                        heading: "Permanently delete all items in Recycle Bin?",
                        body: "This action cannot be undone.",
                        confirm_label: "Empty",
                        cancel_label: "Cancel",
                        danger: true,
                    },
                    &mut repaint,
                )
            } else {
                false
            };
            if ok {
                let _ = empty_trash_in_background(bg_wake);
            }
        }
        "home_terminal" if allow_spawn => {
            spawn_detached("nfua-terminal", &[], Some(&paths::home_dir()));
        }
        "home_paste" => {
            let home_d = paths::home_dir();
            let _ = paste_from_clipboard(conn, win, st, clipboard, &home_d, None, false, bg_wake, test_mode);
        }
        "pc_manage" if allow_spawn => {
            spawn_detached("nfua-compmgmt", &[], Some(&paths::home_dir()));
        }
        "pc_map_drive" if allow_spawn => {
            spawn_detached("nfua-explorer", &["--map-drive"], Some(&paths::home_dir()));
        }
        "pc_disconnect_drive" if allow_spawn => {
            spawn_detached("nfua-explorer", &["--disconnect-drive"], Some(&paths::home_dir()));
        }
        "pc_pin_start" if !test_mode && !paths::in_automation() => {
            let _ = item_ops::pin_to_start("nfua-explorer");
        }
        "item_props" => {
            if let Some(hid) = hit_id {
                if let Some(&idx) = st.by_id.get(hid) {
                    let it = st.items[idx].clone();
                    if it.id == "::pc" {
                        if allow_spawn {
                            spawn_detached("nfua-settings", &["--system"], Some(&paths::home_dir()));
                        }
                    } else if it.id == "::network" {
                        if allow_spawn {
                            if let Some(bin) = item_ops::find_nfua_binary(&["nfua-network-rs", "nfua-network"]) {
                                spawn_detached(&bin.to_string_lossy(), &[], Some(&paths::home_dir()));
                            } else {
                                spawn_detached("nfua-settings", &["--page", "network"], Some(&paths::home_dir()));
                            }
                        }
                    } else if it.id == "::trash" {
                        if let Some(eng) = text_engine.as_mut() {
                            eng.set_mode(shell_text_mode);
                            let mut repaint = || {
                                let _ = surface.present(conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            let mut do_empty = || empty_trash_in_background(bg_wake);
                            if item_dialogs::show_recycle_bin_properties_dialog(
                                conn,
                                screen_num,
                                win,
                                eng,
                                icon_loader,
                                st.explorer_icons.as_deref(),
                                &st.folder_style,
                                scale,
                                allow_mut,
                                &mut do_empty,
                                &mut repaint,
                            ) {
                                out.need_rescan = true;
                            }
                        }
                    } else {
                        let prop_paths = if it.id == "::home" {
                            vec![paths::home_dir()]
                        } else if !paths_sel.is_empty() {
                            paths_sel
                        } else if let Some(p) = it.path {
                            vec![p]
                        } else {
                            Vec::new()
                        };
                        if !prop_paths.is_empty() {
                            if let Some(eng) = text_engine.as_mut() {
                                eng.set_mode(shell_text_mode);
                                let mut repaint = || {
                                    let _ = surface.present(conn, win, gc, depth);
                                    let _ = conn.flush();
                                };
                                let can_mod = prop_paths
                                    .iter()
                                    .all(|p| allow_file_mutation(p, test_mode));
                                let res = item_dialogs::show_file_properties_dialog(
                                    conn,
                                    screen_num,
                                    win,
                                    eng,
                                    icon_loader,
                                    st.explorer_icons.as_deref(),
                                    &st.folder_style,
                                    scale,
                                    &prop_paths,
                                    can_mod,
                                    &mut repaint,
                                );
                                if let Some((from, to)) = res.renamed {
                                    st.undo.push(DesktopUndoAction::Rename { from, to });
                                    out.need_rescan = true;
                                } else if res.shortcut_changed || res.perms_changed {
                                    out.need_rescan = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out
}

struct DesktopAtoms {
    wm_type: Atom,
    wm_type_desktop: Atom,
    wm_type_dock: Atom,
    wm_state: Atom,
    state_below: Atom,
    state_sticky: Atom,
    state_skip_taskbar: Atom,
    state_skip_pager: Atom,
    state_fullscreen: Atom,
    state_max_h: Atom,
    state_max_v: Atom,
    state_hidden: Atom,
    wm_desktop: Atom,
    client_list: Atom,
    net_workarea: Atom,
}

impl DesktopAtoms {
    fn intern(conn: &RustConnection) -> Result<Self, String> {
        let a = |n: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, n)
                .map_err(|e| format!("{e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("{e}"))
        };
        Ok(Self {
            wm_type: a(b"_NET_WM_WINDOW_TYPE")?,
            wm_type_desktop: a(b"_NET_WM_WINDOW_TYPE_DESKTOP")?,
            wm_type_dock: a(b"_NET_WM_WINDOW_TYPE_DOCK")?,
            wm_state: a(b"_NET_WM_STATE")?,
            state_below: a(b"_NET_WM_STATE_BELOW")?,
            state_sticky: a(b"_NET_WM_STATE_STICKY")?,
            state_skip_taskbar: a(b"_NET_WM_STATE_SKIP_TASKBAR")?,
            state_skip_pager: a(b"_NET_WM_STATE_SKIP_PAGER")?,
            state_fullscreen: a(b"_NET_WM_STATE_FULLSCREEN")?,
            state_max_h: a(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            state_max_v: a(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            state_hidden: a(b"_NET_WM_STATE_HIDDEN")?,
            wm_desktop: a(b"_NET_WM_DESKTOP")?,
            client_list: a(b"_NET_CLIENT_LIST")?,
            net_workarea: a(b"_NET_WORKAREA")?,
        })
    }
}

/// Evaluate all auto-pause reasons (`game_mode`, `locked`, `battery`, `fullscreen`, `maximized`,
/// `covered`) in cheapest-first order -> `Option<&'static str>`.
#[allow(clippy::too_many_arguments)]
fn detect_pause_reason(
    conn: &RustConnection,
    root: Window,
    self_win: Window,
    atoms: &DesktopAtoms,
    scr_w: i32,
    scr_h: i32,
    pause_on_covered: bool,
    pause_on_battery: bool,
) -> Option<&'static str> {
    if is_game_mode_active() {
        return Some("game_mode");
    }
    if is_session_locked_full() {
        return Some("locked");
    }
    if pause_on_battery && is_on_battery_power() {
        return Some("battery");
    }
    if !pause_on_covered {
        return None;
    }

    let mut wins: Vec<Window> = conn
        .get_property(false, root, atoms.client_list, AtomEnum::ANY, 0, 2048)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 32)
        .and_then(|r| r.value32().map(|it| it.filter(|&w| w != 0).collect()))
        .unwrap_or_default();
    if wins.is_empty() {
        if let Ok(Ok(rep)) = conn.query_tree(root).map(|c| c.reply()) {
            wins = rep.children;
        }
    }
    for w in wins {
        if w == self_win || w == 0 {
            continue;
        }
        let Ok(c_attr) = conn.get_window_attributes(w) else {
            continue;
        };
        let Ok(c_geom) = conn.get_geometry(w) else {
            continue;
        };
        let Ok(c_state) = conn.get_property(false, w, atoms.wm_state, AtomEnum::ANY, 0, 16) else {
            continue;
        };
        let Ok(c_type) = conn.get_property(false, w, atoms.wm_type, AtomEnum::ANY, 0, 8) else {
            continue;
        };
        let Ok(attr) = c_attr.reply() else {
            continue;
        };
        if attr.map_state != MapState::VIEWABLE {
            continue;
        }
        let types: Vec<u32> = c_type
            .reply()
            .ok()
            .filter(|r| r.format == 32)
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();
        if types.contains(&atoms.wm_type_desktop) || types.contains(&atoms.wm_type_dock) {
            continue;
        }
        let states: Vec<u32> = c_state
            .reply()
            .ok()
            .filter(|r| r.format == 32)
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();
        if states.contains(&atoms.state_hidden) {
            continue;
        }
        if states.contains(&atoms.state_fullscreen) {
            return Some("fullscreen");
        }
        if states.contains(&atoms.state_max_h) && states.contains(&atoms.state_max_v) {
            return Some("maximized");
        }
        if let Ok(g) = c_geom.reply() {
            if (g.width as i32) >= (scr_w * 95 / 100) && (g.height as i32) >= (scr_h * 95 / 100) {
                return Some("covered");
            }
        }
    }
    None
}

fn save_surface_png(surface: &ShmSurface, path: &Path) -> Result<(), String> {
    if surface.width() == 0 || surface.height() == 0 {
        return Err("surface empty".into());
    }
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let file = File::create(path).map_err(|e| format!("create png: {e}"))?;
    let mut enc = png::Encoder::new(BufWriter::new(file), surface.width(), surface.height());
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let mut writer = enc.write_header().map_err(|e| format!("png header: {e}"))?;
    let bgra = surface.pixels();
    let mut rgba = vec![0u8; bgra.len()];
    for (dst, src) in rgba.chunks_exact_mut(4).zip(bgra.chunks_exact(4)) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 255;
    }
    writer
        .write_image_data(&rgba)
        .map_err(|e| format!("png write: {e}"))
}

// ---------------------------------------------------------------------------
// Lazy Clean Wallpaper Tile Cache (Sub-ms Redraws Without 4K PNG Re-decode!)
// ---------------------------------------------------------------------------

const TILE_SZ: u32 = 128;

/// Freed heap bytes after which the next idle moment calls `malloc_trim(0)`.
const TRIM_AFTER_FREED: usize = 1 << 20;

/// Compact premultiplied-alpha cache of the desktop icons/labels/selection overlay, extracted via
/// exact 2-pass black/white difference matting. Rebuilt ONLY when icons/hover/selection/marquee
/// change, allowing 4K procedural live wallpapers (`aurora-silk` / `starfield`) to composite 200+
/// desktop icons + 3-pass drop shadows in < 0.8 ms (enabling silky 144 FPS at native 4K!).
#[derive(Clone, Copy)]
struct OverlayPx {
    off: u32,
    pb: u8,
    pg: u8,
    pr: u8,
    inv_a: u8,
}

struct SparseOverlayCache {
    valid: bool,
    w: u32,
    h: u32,
    thumb_gen: u64,
    static_sig: u64,
    pixels: Vec<OverlayPx>,
}

impl SparseOverlayCache {
    fn new() -> Self {
        Self {
            valid: false,
            w: 0,
            h: 0,
            thumb_gen: 0,
            static_sig: 0,
            pixels: Vec::new(),
        }
    }

    fn clear_ram(&mut self) {
        self.valid = false;
        self.pixels.clear();
        self.pixels.shrink_to_fit();
    }

    fn compute_static_sig(st: &DesktopState) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        let mut mix = |v: u64| {
            h ^= v;
            h = h.wrapping_mul(0x100000001b3);
        };
        mix(st.cfg.show_icons as u64);
        mix(st.cfg.icon_size as u64);
        mix(st.cfg.shortcut_arrow as u64);
        mix(st.cfg.label_shadow as u64);
        mix(st.cfg.label_smooth as u64);
        mix(st.cfg.thumbnails as u64);
        mix(st.window_active as u64);
        mix(st.kbd_focus as u64);
        mix(st.trash_full as u64);
        mix(st.items.len() as u64);
        mix(st.selected.len() as u64);
        mix(st.cut_paths.len() as u64);
        for b in st.editing_id().unwrap_or("").bytes() {
            mix(u64::from(b));
        }
        mix(0xfd);
        mix(st.area.x.to_bits());
        mix(st.area.y.to_bits());
        mix(st.area.w.to_bits());
        mix(st.area.h.to_bits());
        mix(st.cw.to_bits());
        mix(st.ch.to_bits());
        mix(st.icon_top.to_bits());
        mix(st.cfg.label_lines as u64);
        mix(st.cfg.label_size_pt.to_bits() as u64);
        mix(st.cfg.label_line_height.to_bits());
        if let Some(ref cur) = st.current {
            for b in cur.as_bytes() {
                mix(*b as u64);
            }
        }
        for it in &st.items {
            for b in it.id.as_bytes() {
                mix(*b as u64);
            }
            mix(0xff);
            for b in it.label.as_bytes() {
                mix(*b as u64);
            }
            mix(0xfe);
            if let Some(&(gx, gy)) = st.layout.pos.get(&it.id) {
                mix(gx.to_bits());
                mix(gy.to_bits());
            }
            if st.selected.contains(&it.id) {
                mix(0x9e3779b97f4a7c15);
            }
        }
        h
    }

    fn ensure_built(
        &mut self,
        surface: &mut ShmSurface,
        st: &mut DesktopState,
        eng: &mut Option<TextEngine>,
        icon_loader: &mut IconLoader,
        shell_text_mode: TextMode,
    ) {
        let cur_gen = crate::icons::video_thumb_generation();
        let sig = Self::compute_static_sig(st);
        if self.valid
            && self.w == surface.width()
            && self.h == surface.height()
            && self.thumb_gen == cur_gen
            && self.static_sig == sig
        {
            return;
        }
        self.w = surface.width();
        self.h = surface.height();
        self.thumb_gen = cur_gen;
        self.static_sig = sig;
        self.pixels.clear();
        if !st.cfg.show_icons {
            self.valid = true;
            return;
        }
        // Pass 1: render static icons (no hover/drag/lasso!) over solid black -> C_black = alpha * C_fg
        surface.clear((0, 0, 0));
        draw_desktop_base_icons(surface, st, eng, icon_loader, shell_text_mode, false, None);
        let over_black = surface.pixels().to_vec();

        // Pass 2: render static icons over solid white -> C_white = alpha * C_fg + (1 - alpha) * 255
        surface.clear((255, 255, 255));
        draw_desktop_base_icons(surface, st, eng, icon_loader, shell_text_mode, false, None);
        let over_white = surface.pixels();

        let len = over_black.len().min(over_white.len());
        let mut off = 0usize;
        while off + 3 < len {
            let bb = over_black[off];
            let bg = over_black[off + 1];
            let br = over_black[off + 2];
            let wb = over_white[off];
            let wg = over_white[off + 1];
            let wr = over_white[off + 2];
            if bb != 0 || bg != 0 || br != 0 || wb != 255 || wg != 255 || wr != 255 {
                let inv_b = wb.saturating_sub(bb) as u16;
                let inv_g = wg.saturating_sub(bg) as u16;
                let inv_r = wr.saturating_sub(br) as u16;
                let inv_a = ((inv_b + inv_g + inv_r + 1) / 3).min(255) as u8;
                self.pixels.push(OverlayPx {
                    off: off as u32,
                    pb: bb,
                    pg: bg,
                    pr: br,
                    inv_a,
                });
            }
            off += 4;
        }
        drop(over_black);
        self.valid = true;
    }

    fn composite_into(&self, dst: &mut [u8]) {
        let len = dst.len();
        for p in &self.pixels {
            let o = p.off as usize;
            if o + 3 >= len {
                continue;
            }
            if p.inv_a == 0 {
                dst[o] = p.pb;
                dst[o + 1] = p.pg;
                dst[o + 2] = p.pr;
                dst[o + 3] = 255;
            } else {
                let ia = p.inv_a as u32;
                dst[o] = p.pb.saturating_add(((dst[o] as u32 * ia + 127) / 255) as u8);
                dst[o + 1] = p.pg.saturating_add(((dst[o + 1] as u32 * ia + 127) / 255) as u8);
                dst[o + 2] = p.pr.saturating_add(((dst[o + 2] as u32 * ia + 127) / 255) as u8);
                dst[o + 3] = 255;
            }
        }
    }
}

/// Keys of the tiles `r` touches (`r` already clipped to the surface).
fn tiles_of(r: PxRect) -> impl Iterator<Item = (u32, u32)> {
    let span = |a: i32, b: i32| if a < b { a as u32 / TILE_SZ..(b as u32).div_ceil(TILE_SZ) } else { 0..0 };
    let xs = span(r.x0, r.x1);
    span(r.y0, r.y1).flat_map(move |ty| xs.clone().map(move |tx| (tx, ty)))
}

/// Events a parked desktop can sleep through: the X server repaints exposures from the parked
/// pixmap itself, and other windows moving only matter to live wallpapers, which never park.
fn parked_noop_event(ev: &Event, win: Window, root: Window, workarea: u32, ghost: Option<Window>) -> bool {
    match ev {
        Event::Expose(e) => e.window == win,
        Event::ConfigureNotify(c) => c.window != win && Some(c.window) != ghost,
        Event::MapNotify(m) => m.window != win && Some(m.window) != ghost,
        Event::UnmapNotify(u) => u.window != win && Some(u.window) != ghost,
        Event::DestroyNotify(d) => d.window != win && Some(d.window) != ghost,
        Event::PropertyNotify(p) => p.window == root && p.atom != workarea,
        // Root substructure noise the loop never handles.
        Event::CreateNotify(_) | Event::ReparentNotify(_) | Event::GravityNotify(_) | Event::CirculateNotify(_) => true,
        _ => false,
    }
}

struct CleanTileCache {
    tiles: HashMap<(u32, u32), CleanTile>,
    dirty: HashSet<(u32, u32)>,
}

impl CleanTileCache {
    fn new() -> Self {
        Self {
            tiles: HashMap::new(),
            dirty: HashSet::new(),
        }
    }

    fn clear(&mut self) {
        self.tiles = HashMap::new();
        self.dirty = HashSet::new();
    }

    /// Pixel bytes the cached tiles keep on the heap.
    fn heap_bytes(&self) -> usize {
        self.tiles.values().map(CleanTile::heap_bytes).sum()
    }

    /// Drop every tile that is not dirty: right after [`Self::mark_overlay_regions`] on a clean
    /// surface those are the tiles nothing covers any more (an old rubber band, a moved icon).
    /// Returns the pixel bytes freed.
    fn retain_dirty(&mut self) -> usize {
        let before = self.heap_bytes();
        let dirty = &self.dirty;
        self.tiles.retain(|k, _| dirty.contains(k));
        if self.tiles.capacity() > self.tiles.len() * 2 + 16 {
            self.tiles.shrink_to_fit();
        }
        before - self.heap_bytes()
    }

    fn restore_dirty(&mut self, surface: &mut ShmSurface) {
        if self.dirty.is_empty() {
            return;
        }
        let sw = surface.width() as usize;
        let dst = surface.pixels_mut();
        for (tx, ty) in self.dirty.drain() {
            let Some(tile) = self.tiles.get(&(tx, ty)) else {
                continue;
            };
            let x0 = (tx * TILE_SZ) as usize;
            let y0 = (ty * TILE_SZ) as usize;
            let row_bytes = (tile.width() as usize) * 4;
            for r in 0..(tile.height() as usize) {
                let d_off = ((y0 + r) * sw + x0) * 4;
                if d_off + row_bytes <= dst.len() {
                    tile.read_span(r, 0, &mut dst[d_off..d_off + row_bytes]);
                }
            }
        }
    }

    /// Put the cached pixels inside `r` back. Tiles that were never captured stay as they are.
    fn restore_rect(&self, surface: &mut ShmSurface, r: PxRect) {
        let sw = surface.width() as usize;
        let r = r.clip(surface.width() as i32, surface.height() as i32);
        let dst = surface.pixels_mut();
        for key @ (tx, ty) in tiles_of(r) {
            let Some(tile) = self.tiles.get(&key) else {
                continue;
            };
            let (tx0, ty0) = ((tx * TILE_SZ) as i32, (ty * TILE_SZ) as i32);
            let x0 = r.x0.max(tx0);
            let len = (r.x1.min(tx0 + tile.width() as i32) - x0) as usize * 4;
            for y in r.y0.max(ty0)..r.y1.min(ty0 + tile.height() as i32) {
                let d = (y as usize * sw + x0 as usize) * 4;
                tile.read_span((y - ty0) as usize, (x0 - tx0) as usize, &mut dst[d..d + len]);
            }
        }
    }

    /// Take the pixels inside `r` from the surface into the captured tiles.
    fn update_rect(&mut self, surface: &ShmSurface, r: PxRect) {
        let sw = surface.width() as usize;
        let r = r.clip(surface.width() as i32, surface.height() as i32);
        let src = surface.pixels();
        for key @ (tx, ty) in tiles_of(r) {
            let Some(tile) = self.tiles.get_mut(&key) else {
                continue;
            };
            let (tx0, ty0) = ((tx * TILE_SZ) as i32, (ty * TILE_SZ) as i32);
            let x0 = r.x0.max(tx0);
            let len = (r.x1.min(tx0 + tile.width() as i32) - x0) as usize * 4;
            for y in r.y0.max(ty0)..r.y1.min(ty0 + tile.height() as i32) {
                let s = (y as usize * sw + x0 as usize) * 4;
                tile.write_span((y - ty0) as usize, (x0 - tx0) as usize, &src[s..s + len]);
            }
        }
    }

    fn mark_rect(&mut self, surface: &ShmSurface, x0: i32, y0: i32, x1: i32, y1: i32) {
        let sw = surface.width() as i32;
        let sh = surface.height() as i32;
        if sw <= 0 || sh <= 0 {
            return;
        }
        let cx0 = x0.clamp(0, sw);
        let cy0 = y0.clamp(0, sh);
        let cx1 = x1.clamp(0, sw);
        let cy1 = y1.clamp(0, sh);
        if cx0 >= cx1 || cy0 >= cy1 {
            return;
        }
        let tx0 = (cx0 as u32) / TILE_SZ;
        let ty0 = (cy0 as u32) / TILE_SZ;
        let tx1 = ((cx1 - 1) as u32) / TILE_SZ;
        let ty1 = ((cy1 - 1) as u32) / TILE_SZ;
        let src = surface.pixels();
        let stride = sw as usize;

        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                if !self.tiles.contains_key(&(tx, ty)) {
                    let px0 = tx * TILE_SZ;
                    let py0 = ty * TILE_SZ;
                    let tw = TILE_SZ.min(surface.width() - px0);
                    let th = TILE_SZ.min(surface.height() - py0);
                    let tile = CleanTile::capture(src, stride, px0 as usize, py0 as usize, tw, th);
                    self.tiles.insert((tx, ty), tile);
                }
                self.dirty.insert((tx, ty));
            }
        }
    }

    fn mark_overlay_regions(
        &mut self,
        surface: &ShmSurface,
        st: &mut DesktopState,
        eng: &mut Option<TextEngine>,
    ) {
        if !st.cfg.show_icons {
            return;
        }
        let dpr = st.scale as f64;
        let pad = (8.0 * dpr).round() as i32;
        for id in &st.live_order() {
            let r = st.paint_rect(id, eng.as_mut());
            self.mark_rect(surface, r.x0, r.y0, r.x1, r.y1);
        }
        if let Some(drag) = st.drag.clone() {
            if drag.active && !drag.over_external {
                for (gid, gpos) in st.moved_ghost_positions(&drag) {
                    let c = st.cell_rect(&gid, Some(gpos));
                    self.mark_rect(
                        surface,
                        (c.x * dpr).floor() as i32 - pad,
                        (c.y * dpr).floor() as i32 - pad,
                        ((c.x + c.w) * dpr).ceil() as i32 + pad,
                        ((c.y + c.h) * dpr).ceil() as i32 + pad * 4,
                    );
                }
            }
        }
        if let Some(r) = st.active_rename_box(eng.as_mut()) {
            self.mark_rect(
                surface,
                (r.x * dpr).floor() as i32 - pad,
                (r.y * dpr).floor() as i32 - pad,
                ((r.x + r.w) * dpr).ceil() as i32 + pad,
                ((r.y + r.h) * dpr).ceil() as i32 + pad,
            );
        }
        if let Some((sx, sy, cx, cy)) = st.lasso {
            self.mark_rect(
                surface,
                (sx.min(cx) * dpr).floor() as i32 - pad,
                (sy.min(cy) * dpr).floor() as i32 - pad,
                (sx.max(cx) * dpr).ceil() as i32 + pad,
                (sy.max(cy) * dpr).ceil() as i32 + pad,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Directory inotify watcher
// ---------------------------------------------------------------------------

struct DirAnyWatcher {
    fd: OwnedFd,
}

impl DirAnyWatcher {
    fn new(dirs: &[PathBuf]) -> Option<Self> {
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mask = libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_CLOSE_WRITE;
        let mut added = false;
        for dir in dirs {
            let _ = fs::create_dir_all(dir);
            if let Ok(c_dir) = CString::new(dir.as_os_str().as_bytes()) {
                let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c_dir.as_ptr(), mask) };
                if wd >= 0 {
                    added = true;
                }
            }
        }
        if added { Some(Self { fd }) } else { None }
    }

    fn as_raw_fd(&self) -> libc::c_int {
        self.fd.as_raw_fd()
    }

    fn drain_any(&self) -> bool {
        let mut buf = [0u8; 4096];
        let mut any = false;
        loop {
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                any = true;
            } else {
                break;
            }
        }
        any
    }
}

// ---------------------------------------------------------------------------
// Daemon Loop
// ---------------------------------------------------------------------------
// External XDND drag-out + floating drag-ghost helpers
// ---------------------------------------------------------------------------

/// Collect our own desktop window, any WM frame ancestors, and optional ghost popup window
/// so XDND hit-testing never matches our own windows.
fn desktop_ignore_windows(
    conn: &RustConnection,
    root: Window,
    win: Window,
    ghost_win: Option<Window>,
) -> Vec<Window> {
    let mut ignore = vec![win];
    if let Some(gw) = ghost_win {
        if gw != 0 && !ignore.contains(&gw) {
            ignore.push(gw);
        }
    }
    let mut cur = win;
    for _ in 0..8 {
        let Ok(Ok(tree)) = conn.query_tree(cur).map(|c| c.reply()) else {
            break;
        };
        if tree.parent == 0 || tree.parent == root {
            break;
        }
        if !ignore.contains(&tree.parent) {
            ignore.push(tree.parent);
        }
        cur = tree.parent;
    }
    ignore
}

/// Returns `true` if a viewable InputOutput window other than our desktop/ghost windows
/// sits above the desktop at `(rx, ry)`.
fn is_pointer_over_external_window(
    conn: &RustConnection,
    root: Window,
    desktop_wins: &[Window],
    ghost_win: Option<Window>,
    rx: i32,
    ry: i32,
) -> bool {
    let Ok(Ok(tree)) = conn.query_tree(root).map(|c| c.reply()) else {
        return false;
    };
    for &child in tree.children.iter().rev() {
        if Some(child) == ghost_win {
            continue;
        }
        if desktop_wins.contains(&child) {
            return false;
        }
        let Ok(Ok(attrs)) = conn.get_window_attributes(child).map(|c| c.reply()) else {
            continue;
        };
        if attrs.map_state != MapState::VIEWABLE || attrs.class == WindowClass::INPUT_ONLY {
            continue;
        }
        let Ok(Ok(geom)) = conn.get_geometry(child).map(|c| c.reply()) else {
            continue;
        };
        let cx = i32::from(geom.x);
        let cy = i32::from(geom.y);
        let cw = i32::from(geom.width);
        let ch = i32::from(geom.height);
        if rx >= cx && rx < cx + cw && ry >= cy && ry < cy + ch {
            return true;
        }
    }
    false
}

/// Collect real filesystem `PathBuf`s for an outgoing XDND drag (skipping virtual-only
/// special icons like My PC / Recycle Bin / Network that have no filesystem path).
fn collect_drag_paths(st: &DesktopState, ids: &[String]) -> Vec<PathBuf> {
    ids.iter()
        .filter_map(|id| {
            st.by_id
                .get(id)
                .and_then(|&i| st.items.get(i))
                .and_then(|it| it.path.clone())
        })
        .collect()
}

/// Snapshot the lead dragged item metadata needed to render the floating drag ghost card.
fn build_drag_ghost_payload(st: &DesktopState, ids: &[String]) -> Option<DragGhostPayload> {
    let lead_id = ids.first()?;
    let idx = *st.by_id.get(lead_id)?;
    let it = st.items.get(idx)?;
    Some(DragGhostPayload {
        special_id: if it.is_special {
            Some(it.id.clone())
        } else {
            None
        },
        is_dir: it.is_dir,
        is_launcher: it.launcher.is_some(),
        launcher_icon: it.launcher.as_ref().and_then(|l| l.icon.clone()),
        launcher_is_link: it.launcher.as_ref().map(|l| l.is_link).unwrap_or(false),
        path: it.path.clone(),
        arrow: it.arrow,
        count: ids.len().max(1),
        icon_size_lpx: st.cfg.icon_size,
        explorer_icons: st.explorer_icons.clone(),
        folder_style: st.folder_style.clone(),
        trash_full: st.trash_full,
        thumbnails: st.cfg.thumbnails,
        shortcut_arrow: st.cfg.shortcut_arrow,
    })
}

// ---------------------------------------------------------------------------

fn run_daemon(standalone: bool) -> i32 {
    shm_surface::configure_glibc_allocator();
    install_signals();

    let sock = socket_path();
    let lpath = lock_path();
    let lock = if standalone {
        None
    } else {
        match InstanceLock::acquire_at(&lpath, Duration::from_secs(2)) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                println!("{APP}: already running on this display");
                return 0;
            }
            Err(e) => {
                eprintln!("{APP}: lock error: {e}");
                return 1;
            }
        }
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: X11 connect failed: {e}");
            return 75;
        }
    };
    keytext::announce_xkb(&conn);
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let scr_w = screen.width_in_pixels as u32;
    let scr_h = screen.height_in_pixels as u32;

    let atoms = match DesktopAtoms::intern(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{APP}: atoms: {e}");
            return 1;
        }
    };

    // Watch root SubstructureNotify + PropertyChange for instant auto-pause + _NET_WORKAREA updates
    let _ = conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new()
            .event_mask(EventMask::SUBSTRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE),
    );

    let (win, gc) = match (conn.generate_id(), conn.generate_id()) {
        (Ok(w), Ok(g)) => (w, g),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("{APP}: X11 id allocation failed: {e}");
            return 1;
        }
    };
    let _ = conn.create_window(
        depth,
        win,
        root,
        0,
        0,
        scr_w as u16,
        scr_h as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixmap(BackPixmap::NONE)
            .bit_gravity(Gravity::NORTH_WEST)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW
                    | EventMask::FOCUS_CHANGE
                    | EventMask::PROPERTY_CHANGE,
            ),
    );
    let _ = conn.create_gc(
        gc,
        win,
        &x11rb::protocol::xproto::CreateGCAux::new().graphics_exposures(0),
    );

    window_geom::set_window_title(&conn, win, "Desktop");
    window_geom::set_wm_class(&conn, win, APP, APP);

    let _ = conn.change_property(
        PropMode::REPLACE,
        win,
        atoms.wm_type,
        AtomEnum::ATOM,
        32,
        1,
        &atoms.wm_type_desktop.to_ne_bytes(),
    );
    let states = [
        atoms.state_below,
        atoms.state_sticky,
        atoms.state_skip_taskbar,
        atoms.state_skip_pager,
    ];
    let st_raw: Vec<u8> = states.iter().flat_map(|a| a.to_ne_bytes()).collect();
    let _ = conn.change_property(
        PropMode::REPLACE,
        win,
        atoms.wm_state,
        AtomEnum::ATOM,
        32,
        states.len() as u32,
        &st_raw,
    );
    let _ = conn.change_property(
        PropMode::REPLACE,
        win,
        atoms.wm_desktop,
        AtomEnum::CARDINAL,
        32,
        1,
        &0xFFFF_FFFFu32.to_ne_bytes(),
    );

    let mut xdnd = XdndTarget::new(&conn).ok();
    if let Some(ref dnd) = xdnd {
        let _ = dnd.advertise(&conn, win);
    }
    let mut xdnd_source = XdndSource::new(&conn).ok();
    let mut drag_ghost = DragGhostPopup::new(&conn);
    let mut clipboard = ClipboardManager::new(&conn).ok();
    let mut wheel = WheelCoalescer::new();

    let mut server = match LineServer::bind(&sock) {
        Ok(Some(s)) => Some(s),
        Ok(None) if standalone => None,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("{APP}: bind socket: {e}");
            return 1;
        }
    };

    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let phys_keys = PhysicalKeys::from_connection(&conn);
    let mut text_keys = keytext::TextKeymap::from_connection(&conn);
    let keys = key_table();
    let cfg = load_config();
    let _ = fs::create_dir_all(&cfg.desktop_dir);

    let tb_geom_file = paths::app_dir(XdgKind::Config, "taskbar")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("taskbar"))
        .join("geometry.json");
    let mut watcher = FileWatcher::new(&[
        paths::shell_file("theme.json"),
        paths::shell_file("fonts.json"),
        config_path(),
        tb_geom_file,
    ])
    .ok();

    let trash_files_dir = paths::xdg_base(XdgKind::Data).join("Trash").join("files");
    let desk_dir_watch = DirAnyWatcher::new(&[cfg.desktop_dir.clone(), trash_files_dir]);

    let mut shell_text_mode = match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    };
    let mut text_engine = TextEngine::new(None);
    if let Some(ref mut eng) = text_engine {
        eng.set_mode(shell_text_mode);
    }

    let mut st = DesktopState::new(&conn, screen_num, scr_w, scr_h, scale, cfg);
    let mut surface = ShmSurface::new(&conn);
    surface.ensure_size(&conn, scr_w, scr_h);

    let mut live_scene = LiveScene::parse(&st.cfg.live_mode, &st.cfg.hue_shift);
    let aurora_engine = AuroraEngine::new();
    let starfield_engine = StarfieldEngine::new();
    let mut mpv_guard: Option<MpvWallpaperGuard> = None;
    let mut mpv_error = String::new();
    let mut live_phase: f32 = 0.0;
    let mut live_frames: u64 = 0;
    let mut last_live_ms: f64 = 0.0;
    let mut last_live_tick = Instant::now();

    let mut hue_cache: Option<HueBboxCache> = None;
    let mut wp_loaded = match &live_scene {
        LiveScene::AuroraSilk => {
            aurora_engine.render_bgra(surface.pixels_mut(), scr_w, scr_h, live_phase);
            true
        }
        LiveScene::Starfield => {
            starfield_engine.render_bgra(surface.pixels_mut(), scr_w, scr_h, live_phase);
            true
        }
        LiveScene::Video(vpath) => {
            let img = st.effective_wallpaper_image();
            let ok = render_wallpaper_into_surface(
                &mut surface,
                st.cfg.effective_wp_mode(),
                &img,
                &st.cfg.wp_style,
                st.cfg.wp_color,
            )
            .unwrap_or(false);
            match MpvWallpaperGuard::spawn(win, vpath, &paths::runtime_dir()) {
                Ok(g) => mpv_guard = Some(g),
                Err(e) => mpv_error = e,
            }
            ok
        }
        _ => {
            let img = st.effective_wallpaper_image();
            let ok = render_wallpaper_into_surface(
                &mut surface,
                st.cfg.effective_wp_mode(),
                &img,
                &st.cfg.wp_style,
                st.cfg.wp_color,
            )
            .unwrap_or(false);
            if matches!(live_scene, LiveScene::HueShift) {
                hue_cache = HueBboxCache::extract_from_bgra(surface.pixels(), scr_w, scr_h);
            }
            ok
        }
    };

    let mut hue_deg: f64 = 0.0;
    let mut hue_frames: u64 = 0;
    let mut last_hue_ms: f64 = 0.0;
    let mut last_hue_tick = Instant::now();
    let mut pause_reason = detect_pause_reason(
        &conn,
        root,
        win,
        &atoms,
        scr_w as i32,
        scr_h as i32,
        st.cfg.pause_on_covered,
        st.cfg.pause_on_battery,
    );
    let mut live_paused = pause_reason.is_some();
    let mut need_pause_recheck = false;
    let mut last_pause_check = Instant::now();
    let mut drag_pause_until: Option<Instant> = None;
    if let Some(ref mut g) = mpv_guard {
        g.set_paused(live_paused);
    }

    let xfd = conn.stream().as_raw_fd();
    let sfd = server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);
    let ifd = watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let dfd = desk_dir_watch.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let bg_wake = BgWakeChannel::new();
    let bg_wake_handle = bg_wake.handle();
    let wfd = bg_wake.read_fd();
    let _thumb_wake_guard = crate::icons::install_thumb_wake(bg_wake.write_end_handle());
    let mut last_seen_thumb_gen = crate::icons::video_thumb_generation();

    let mut icon_loader = IconLoader::new();
    let mut clean_tiles = CleanTileCache::new();
    let mut idle_park = idle_park::IdlePark::new();
    let park_after = idle_park::park_after();
    // The parked frame could not be read back: paint everything again.
    let mut repaint_after_unpark = false;
    // Big buffers were freed: give the heap pages back at the next idle moment.
    let mut trim_pending = false;
    let mut sparse_overlay = SparseOverlayCache::new();
    let mut lasso_layer = lasso::LassoLayer::new();
    if matches!(live_scene, LiveScene::Off | LiveScene::Video(_)) {
        clean_tiles.mark_overlay_regions(&surface, &mut st, &mut text_engine);
    }
    draw_desktop_overlay(
        &mut surface,
        &mut st,
        &mut text_engine,
        &mut icon_loader,
        shell_text_mode,
    );
    let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::BELOW));
    let _ = conn.map_window(win);
    let _ = surface.present(&conn, win, gc, depth);
    let _ = conn.sync();
    shm_surface::trim_heap();

    let test_mode = env::var("NFUA_DESKTOP_TEST").as_deref() == Ok("1")
        || env::var("NFUA_COMMON_RESTART_TEST")
            .map(|v| !v.is_empty())
            .unwrap_or(false);

    // Track last XDND hover position for external drop placement
    let mut xdnd_hover_logical: Option<(f64, f64)> = None;
    let mut deferred_events: Vec<Event> = Vec::new();
    let mut restart_after = false;

    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        let mut need_full_redraw = false;
        let mut need_lasso_redraw = false;
        let mut need_wp_reload = false;
        let mut need_rescan = false;
        let mut cfg_changed = false;
        if std::mem::take(&mut repaint_after_unpark) {
            need_wp_reload = true;
        }

        // Drain completed background copy/move/duplicate/template jobs without blocking X11!
        for done in bg_wake.drain() {
            for p in done.undo_creates {
                st.undo.push(DesktopUndoAction::Create { path: p });
            }
            if !done.undo_deletes.is_empty() {
                st.undo.push(DesktopUndoAction::Delete { items: done.undo_deletes });
            }
            if let Some((df, spot)) = done.hint_spot {
                st.layout.hint(&df, spot.0, spot.1, 30);
            }
            if let Some(df) = done.select_and_rename {
                st.rescan();
                if let Some(&idx) = st.by_id.get(&df) {
                    st.selected.clear();
                    st.selected.insert(df.clone());
                    st.current = Some(df);
                    st.rename = Some(InlineRename::start(&st.items[idx]));
                    cursors.set(&conn, win, CursorKind::Text);
                }
                need_full_redraw = true;
            } else if done.need_rescan {
                need_rescan = true;
            }
        }

        // Repaint automatically when async folder previews or video thumbnails finish!
        let cur_thumb_gen = crate::icons::video_thumb_generation();
        if cur_thumb_gen != last_seen_thumb_gen {
            last_seen_thumb_gen = cur_thumb_gen;
            need_full_redraw = true;
            // A thumbnail batch finished: its decode buffers are free now.
            if !crate::icons::has_pending_thumb_work() {
                trim_pending = true;
            }
        }

        // Fire pending slow second-click rename timer
        if let Some((rid, fire_at)) = st.pending_slow_rename.clone() {
            if Instant::now() >= fire_at {
                st.pending_slow_rename = None;
                if st.rename.is_none()
                    && st.selected.len() == 1
                    && st.selected.contains(&rid)
                    && st.window_active
                {
                    if let Some(&idx) = st.by_id.get(&rid) {
                        st.rename = Some(InlineRename::start(&st.items[idx]));
                        cursors.set(&conn, win, CursorKind::Text);
                        need_full_redraw = true;
                    }
                }
            }
        }

        // Helper: commit active inline rename
        // Returns (redraw, rescan, conflict): `conflict` carries the closed rename box plus the
        // taken name and a free suggestion so the caller can ask instead of silently dropping it.
        let commit_rename = |st: &mut DesktopState| -> (bool, bool, Option<RenameConflict>) {
            let Some(ren) = st.rename.take() else {
                return (false, false, None);
            };
            let new_name = ren.text.trim().replace('/', " ");
            if new_name.is_empty() {
                return (true, false, None);
            }
            let Some(&idx) = st.by_id.get(&ren.item_id) else {
                return (true, false, None);
            };
            let it = st.items[idx].clone();
            if it.is_special {
                let key = match it.id.as_str() {
                    "::pc" => "pc",
                    "::home" => "home",
                    "::trash" => "trash",
                    "::network" => "network",
                    "::control_panel" => "control_panel",
                    _ => return (true, false, None),
                };
                if new_name != it.label {
                    st.cfg.special_names.insert(key.into(), new_name.clone());
                    let mut obj = Map::new();
                    for (k, v) in &st.cfg.special_names {
                        obj.insert(k.clone(), json!(v));
                    }
                    persist_config_key("special_names", Value::Object(obj));
                    return (true, true, None);
                }
                return (true, false, None);
            }
            if !allow_file_mutation(&st.cfg.desktop_dir, test_mode) {
                return (true, false, None);
            }
            if it.launcher.is_some() {
                if let Some(ref p) = it.path {
                    if new_name != it.label && rename_desktop_entry_name(p, &new_name).is_ok() {
                        return (true, true, None);
                    }
                }
                return (true, false, None);
            }
            if let Some(ref old_p) = it.path {
                let dir = st.cfg.desktop_dir.clone();
                match item_ops::plan_rename(&dir, &it.id, &new_name) {
                    item_ops::RenamePlan::Rename(new_p) => {
                        return (true, st.apply_file_rename(&it.id, old_p, &new_p), None);
                    }
                    item_ops::RenamePlan::Conflict { name, suggested } => {
                        let mut kept = ren.clone();
                        kept.text = new_name.clone();
                        return (
                            true,
                            false,
                            Some(RenameConflict {
                                edit: kept,
                                old_path: old_p.clone(),
                                taken: name,
                                suggested,
                            }),
                        );
                    }
                    item_ops::RenamePlan::Invalid(_) | item_ops::RenamePlan::Unchanged => {}
                }
            }
            (true, false, None)
        };

        // Helper: paste files from clipboard (copy or cut) into dest_dir (non-blocking!)
        let do_paste = |st: &mut DesktopState,
                        clip: &mut Option<ClipboardManager>,
                        dest_dir: &Path,
                        spot: Option<(f64, f64)>,
                        as_shortcut: bool|
         -> bool {
            paste_from_clipboard(
                &conn,
                win,
                st,
                clip,
                dest_dir,
                spot,
                as_shortcut,
                &bg_wake_handle,
                test_mode,
            )
        };

        // Coalesce rapid MotionNotify so uncomposited X11 stays silky-smooth at 160 Hz!
        // Tuple: (event_x, event_y, root_x, root_y, state, time)
        let mut pending_motion: Option<(i32, i32, i32, i32, KeyButMask, u32)> = None;
        let mut expose_bbox: Option<(i32, i32, i32, i32)> = None;

        while let Ok(Some(ev)) = conn.poll_for_event() {
            deferred_events.push(ev);
        }
        for ev in deferred_events.drain(..) {
            match ev {
                Event::Expose(e) if e.window == win => {
                    let x0 = i32::from(e.x);
                    let y0 = i32::from(e.y);
                    let x1 = x0 + i32::from(e.width);
                    let y1 = y0 + i32::from(e.height);
                    expose_bbox = Some(match expose_bbox {
                        Some((bx0, by0, bx1, by1)) => {
                            (bx0.min(x0), by0.min(y0), bx1.max(x1), by1.max(y1))
                        }
                        None => (x0, y0, x1, y1),
                    });
                }
                Event::Expose(e) if Some(e.window) == drag_ghost.window() && e.count == 0 => {
                    drag_ghost.present_if_visible(&conn, depth);
                }
                Event::FocusIn(e) if e.event == win => {
                    if !st.window_active {
                        st.window_active = true;
                        need_full_redraw = true;
                    }
                }
                Event::FocusOut(e) if e.event == win => {
                    if st.window_active {
                        st.window_active = false;
                        need_full_redraw = true;
                    }
                }
                Event::LeaveNotify(e) if e.event == win => {
                    if st.hover.is_some() {
                        st.hover = None;
                        need_full_redraw = true;
                    }
                }
                Event::ConfigureNotify(cn) => {
                    if cn.window != win && Some(cn.window) != drag_ghost.window() {
                        // Pause live wallpaper briefly during foreground window drags on uncomposited
                        // X11 AND never run heavy synchronous pause checks on 160 Hz ConfigureNotify storms!
                        drag_pause_until = Some(Instant::now() + Duration::from_millis(180));
                        need_pause_recheck = true;
                        if drag_ghost.is_visible() {
                            drag_ghost.raise(&conn);
                        }
                    }
                }
                Event::MapNotify(mn) => {
                    if Some(mn.window) != drag_ghost.window() {
                        need_pause_recheck = true;
                        if drag_ghost.is_visible() {
                            drag_ghost.raise(&conn);
                        }
                    }
                }
                Event::UnmapNotify(un) => {
                    if Some(un.window) != drag_ghost.window() {
                        need_pause_recheck = true;
                    }
                }
                Event::DestroyNotify(dn) => {
                    if Some(dn.window) != drag_ghost.window() {
                        need_pause_recheck = true;
                    }
                }
                Event::PropertyNotify(pn) => {
                    need_pause_recheck = true;
                    if pn.window == root && pn.atom == atoms.net_workarea {
                        if st.apply_geometry(&conn, screen_num, scr_w, scr_h) {
                            need_full_redraw = true;
                        }
                    }
                }
                Event::SelectionRequest(req) => {
                    let handled_xdnd = xdnd_source
                        .as_ref()
                        .is_some_and(|src| src.handle_selection_request(&conn, &req));
                    if !handled_xdnd {
                        if let Some(ref cm) = clipboard {
                            cm.handle_selection_request(&conn, &req);
                        }
                    }
                }
                Event::SelectionClear(ev_sc) => {
                    if let Some(ref mut cm) = clipboard {
                        cm.handle_selection_clear(&ev_sc);
                        if ev_sc.selection == cm.clipboard && !st.cut_paths.is_empty() {
                            st.cut_paths.clear();
                            need_full_redraw = true;
                        }
                    }
                }
                Event::ClientMessage(cm_ev) => {
                    let mut xdnd_status_changed = false;
                    if let Some(ref mut src) = xdnd_source {
                        let prev_accepts = src.target_accepts();
                        if src.handle_client_message(&cm_ev)
                            && src.target_accepts() != prev_accepts
                        {
                            xdnd_status_changed = true;
                        }
                    }
                    if xdnd_status_changed && drag_ghost.is_visible() {
                        let new_badge = if xdnd_source
                            .as_ref()
                            .is_some_and(|s| s.current_target().is_some())
                        {
                            if xdnd_source.as_ref().is_some_and(|s| s.target_accepts()) {
                                GhostBadge::OpenInApp
                            } else {
                                GhostBadge::Copy
                            }
                        } else {
                            GhostBadge::None
                        };
                        drag_ghost.update_badge(
                            &conn,
                            screen_num,
                            depth,
                            scr_w as i32,
                            scr_h as i32,
                            scale,
                            new_badge,
                            &mut icon_loader,
                            text_engine.as_mut(),
                            shell_text_mode,
                        );
                    }
                    if let Some(ref mut dnd) = xdnd {
                        match dnd.handle_client_message(&conn, win, &cm_ev) {
                            XdndEvent::Hover { root_x, root_y } => {
                                let lx = root_x as f64 / scale as f64;
                                let ly = root_y as f64 / scale as f64;
                                xdnd_hover_logical = Some((lx, ly));
                                let hot = st.drop_target_at(lx, ly, &[], text_engine.as_mut());
                                if hot != st.drop_hot {
                                    st.drop_hot = hot;
                                    need_full_redraw = true;
                                }
                            }
                            XdndEvent::Leave => {
                                xdnd_hover_logical = None;
                                if st.drop_hot.is_some() {
                                    st.drop_hot = None;
                                    need_full_redraw = true;
                                }
                            }
                            XdndEvent::DropRequested | XdndEvent::None => {}
                        }
                    }
                }
                Event::SelectionNotify(sn_ev) => {
                    if let Some(ref mut dnd) = xdnd {
                        if let Some(dropped_paths) = dnd.handle_selection_notify(&conn, win, &sn_ev) {
                            let target_id = st.drop_hot.take();
                            let drop_pt = xdnd_hover_logical.take();
                            if !dropped_paths.is_empty()
                                && allow_file_mutation(&st.cfg.desktop_dir, test_mode)
                            {
                                if target_id.as_deref() == Some("::trash") {
                                    trash_in_background(dropped_paths, false, &bg_wake_handle);
                                } else {
                                    let dest_dir = match target_id.as_deref() {
                                        Some("::home") => paths::home_dir(),
                                        Some(tid) => st
                                            .by_id
                                            .get(tid)
                                            .and_then(|&i| st.items[i].path.clone())
                                            .filter(|p| p.is_dir())
                                            .unwrap_or_else(|| st.cfg.desktop_dir.clone()),
                                        None => st.cfg.desktop_dir.clone(),
                                    };
                                    if dest_dir == st.cfg.desktop_dir {
                                        if let Some((lx, ly)) = drop_pt {
                                            let (gx, gy) = st.grid_pos(lx, ly);
                                            let spot = if st.cfg.align_to_grid {
                                                (gx.floor(), gy.floor())
                                            } else {
                                                (gx - 0.5, gy - 0.5)
                                            };
                                            st.layout.hint_next(
                                                spot.0,
                                                spot.1,
                                                dropped_paths.len(),
                                                60,
                                            );
                                        }
                                    }
                                    let to_copy: Vec<PathBuf> = dropped_paths
                                        .into_iter()
                                        .filter(|p| p.parent() != Some(dest_dir.as_path()))
                                        .collect();
                                    dispatch_copy_move_job(
                                        false,
                                        &dest_dir,
                                        to_copy,
                                        &bg_wake_handle,
                                        test_mode,
                                    );
                                }
                            }
                            need_full_redraw = true;
                        }
                    }
                }
                Event::ButtonPress(e) if e.event == win => {
                    st.window_active = true;
                    st.pending_slow_rename = None;
                    let lx = e.event_x as f64 / scale as f64;
                    let ly = e.event_y as f64 / scale as f64;
                    let ctrl = e.state.contains(KeyButMask::CONTROL);
                    let shift = e.state.contains(KeyButMask::SHIFT);

                    // Ctrl+MouseWheel -> icon size step via WheelCoalescer
                    if let Some(dir) = WheelCoalescer::dir_from_button(e.detail) {
                        if ctrl && wheel.accept(dir, e.time) {
                            let cur_idx = SIZES
                                .iter()
                                .enumerate()
                                .min_by_key(|&(_, &sz)| (sz - st.cfg.icon_size).abs())
                                .map(|(i, _)| i)
                                .unwrap_or(1);
                            let next_idx = (cur_idx as i32 + dir)
                                .clamp(0, (SIZES.len() - 1) as i32)
                                as usize;
                            let next_sz = SIZES[next_idx];
                            if next_sz != st.cfg.icon_size {
                                st.snapshot("Before icon size change", None);
                                st.cfg.icon_size = next_sz;
                                persist_config_key("icon_size", json!(next_sz));
                                st.apply_geometry(&conn, screen_num, scr_w, scr_h);
                                need_full_redraw = true;
                            }
                        }
                        continue;
                    }

                    // If inline rename is open and click is outside it -> commit it!
                    if st.rename.is_some() {
                        let inside_box = st
                            .active_rename_box(text_engine.as_mut())
                            .is_some_and(|r| r.contains(lx, ly));
                        if !inside_box {
                            let (redr, resc, conflict) = commit_rename(&mut st);
                            cursors.set(&conn, win, CursorKind::Arrow);
                            need_full_redraw |= redr;
                            need_rescan |= resc;
                            if let Some(c) = conflict {
                                let mut ui = DesktopOpenUi {
                                    conn: &conn,
                                    screen_num,
                                    win,
                                    gc,
                                    depth,
                                    surface: &mut surface,
                                    text_engine: &mut text_engine,
                                    scale,
                                    shell_text_mode,
                                };
                                let (r2, s2) = resolve_rename_conflict(&mut st, c, &mut ui);
                                need_full_redraw |= r2;
                                need_rescan |= s2;
                                if st.rename.is_some() {
                                    // Back to editing: this click only closed the question.
                                    cursors.set(&conn, win, CursorKind::Text);
                                    continue;
                                }
                            }
                        } else {
                            continue;
                        }
                    }

                    if st.kbd_focus {
                        st.kbd_focus = false;
                        need_full_redraw = true;
                    }

                    let hit = st.item_at(lx, ly, text_engine.as_mut());

                    if e.detail == 2 {
                        if hit.is_none()
                            && !st.cfg.middle_click.is_empty()
                            && !paths::in_automation()
                            && !test_mode
                        {
                            spawn_detached(
                                "/bin/sh",
                                &["-c", &st.cfg.middle_click],
                                Some(&paths::home_dir()),
                            );
                        }
                    } else if e.detail == 3 {
                        if st.drag.as_ref().is_some_and(|d| d.active) {
                            st.drag = None;
                            st.drop_hot = None;
                            drag_ghost.hide(&conn);
                            if let Some(ref mut src) = xdnd_source {
                                src.cancel(&conn, win);
                            }
                            cursors.set(&conn, win, CursorKind::Arrow);
                            need_full_redraw = true;
                            continue;
                        }
                        if let Some(ref hid) = hit {
                            if !st.selected.contains(hid) {
                                st.selected.clear();
                                st.selected.insert(hid.clone());
                                st.current = Some(hid.clone());
                                st.anchor = Some(hid.clone());
                            }
                        } else {
                            st.selected.clear();
                            st.current = None;
                        }
                        // Paint selection state before popping up modal context menu
                        if !matches!(live_scene, LiveScene::Video(_)) {
                            let img = st.effective_wallpaper_image();
                            match live_scene {
                                LiveScene::AuroraSilk => aurora_engine.render_bgra(
                                    surface.pixels_mut(),
                                    scr_w,
                                    scr_h,
                                    live_phase,
                                ),
                                LiveScene::Starfield => starfield_engine.render_bgra(
                                    surface.pixels_mut(),
                                    scr_w,
                                    scr_h,
                                    live_phase,
                                ),
                                LiveScene::HueShift => {
                                    if let Some(ref hc) = hue_cache {
                                        hc.apply_hue_to_bgra(surface.pixels_mut(), scr_w, hue_deg);
                                    } else {
                                        let _ = render_wallpaper_into_surface(
                                            &mut surface,
                                            st.cfg.effective_wp_mode(),
                                            &img,
                                            &st.cfg.wp_style,
                                            st.cfg.wp_color,
                                        );
                                    }
                                }
                                _ => {
                                    clean_tiles.restore_dirty(&mut surface);
                                    clean_tiles.mark_overlay_regions(&surface, &mut st, &mut text_engine);
                                }
                            }
                            draw_desktop_overlay(
                                &mut surface,
                                &mut st,
                                &mut text_engine,
                                &mut icon_loader,
                                shell_text_mode,
                            );
                            let _ = surface.present(&conn, win, gc, depth);
                            let _ = conn.sync();
                        }

                        let has_clip = clipboard
                            .as_ref()
                            .map(|cm| cm.has_owner(&conn, win))
                            .unwrap_or(false);
                        let has_gpu_tool = find_gpu_driver_settings().is_some();
                        let shift_held = (u16::from(e.state) & 1) != 0;
                        let light_menu = theme::current_theme().apps_mode == ThemeMode::Light;
                        let menu_items = if let Some(ref hid) = hit {
                            if let Some(&idx) = st.by_id.get(hid) {
                                build_desktop_item_menu_opts(&st, &st.items[idx], has_clip, light_menu, shift_held)
                            } else {
                                build_desktop_empty_menu_opts(&st, has_clip, &live_scene, has_gpu_tool, shift_held)
                            }
                        } else {
                            build_desktop_empty_menu_opts(&st, has_clip, &live_scene, has_gpu_tool, shift_held)
                        };

                        let (gx, gy) = st.grid_pos(lx, ly);
                        let click_spot = if st.cfg.align_to_grid {
                            (gx.floor(), gy.floor())
                        } else {
                            (gx - 0.5, gy - 0.5)
                        };

                        let picked = if let Some(ref mut eng) = text_engine {
                            eng.set_mode(shell_text_mode);
                            let mut repaint = || {
                                let _ = surface.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            let light_menu = theme::current_theme().apps_mode == ThemeMode::Light;
                            context_menu::show_context_menu_with_expose(
                                &conn,
                                screen_num,
                                eng,
                                &mut icon_loader,
                                &menu_items,
                                e.root_x as i32,
                                e.root_y as i32,
                                scale,
                                None,
                                Some(light_menu),
                                Some(&mut repaint),
                            )
                        } else {
                            None
                        };

                        if let Some(act) = picked {
                            match act.as_str() {
                                "refresh" => {
                                    icon_loader.clear();
                                    need_wp_reload = true;
                                    need_rescan = true;
                                }
                                "view_large" => {
                                    if st.cfg.icon_size != 96 {
                                        st.snapshot("Before icon size change", None);
                                    }
                                    st.cfg.icon_size = 96;
                                    persist_config_key("icon_size", json!(96));
                                    st.apply_geometry(&conn, screen_num, scr_w, scr_h);
                                }
                                "view_medium" => {
                                    if st.cfg.icon_size != 48 {
                                        st.snapshot("Before icon size change", None);
                                    }
                                    st.cfg.icon_size = 48;
                                    persist_config_key("icon_size", json!(48));
                                    st.apply_geometry(&conn, screen_num, scr_w, scr_h);
                                }
                                "view_small" => {
                                    if st.cfg.icon_size != 32 {
                                        st.snapshot("Before icon size change", None);
                                    }
                                    st.cfg.icon_size = 32;
                                    persist_config_key("icon_size", json!(32));
                                    st.apply_geometry(&conn, screen_num, scr_w, scr_h);
                                }
                                "auto_arrange" => {
                                    let on = !st.cfg.auto_arrange;
                                    if on {
                                        st.snapshot("Before Auto arrange", None);
                                        st.undo_arrange = Some(UndoArrange {
                                            pos: st.layout.pos.clone(),
                                            layout_key: st.layout.key.clone(),
                                        });
                                    }
                                    st.cfg.auto_arrange = on;
                                    persist_config_key("auto_arrange", json!(on));
                                    if on {
                                        let ord = st.live_order();
                                        if st.layout.arrange(&ord) {
                                            let _ = st.store.save(&st.layout);
                                        }
                                    }
                                }
                                "align_grid" => {
                                    let on = !st.cfg.align_to_grid;
                                    if on {
                                        st.snapshot("Before Align to grid", None);
                                        st.undo_arrange = Some(UndoArrange {
                                            pos: st.layout.pos.clone(),
                                            layout_key: st.layout.key.clone(),
                                        });
                                    }
                                    st.cfg.align_to_grid = on;
                                    persist_config_key("align_to_grid", json!(on));
                                    if on && st.layout.snap_all() {
                                        let _ = st.store.save(&st.layout);
                                    }
                                }
                                "toggle_icons" => {
                                    st.cfg.show_icons = !st.cfg.show_icons;
                                    persist_config_key("show_icons", json!(st.cfg.show_icons));
                                }
                                "save_layout" => {
                                    if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let mut repaint = || {
                                            let _ = surface.present(&conn, win, gc, depth);
                                            let _ = conn.flush();
                                        };
                                        if let Some(name) = item_dialogs::show_path_prompt_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            eng,
                                            scale,
                                            "Save icon layout",
                                            "Name of this layout:",
                                            "My layout",
                                            "Save",
                                            &mut repaint,
                                        ) {
                                            let trimmed = name.trim();
                                            if !trimmed.is_empty() {
                                                st.snapshot("Saved", Some(trimmed));
                                            }
                                        }
                                    }
                                }
                                "restore_layout_more" => {
                                    if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let mut repaint = || {
                                            let _ = surface.present(&conn, win, gc, depth);
                                            let _ = conn.flush();
                                        };
                                        if let Some(snap) = item_dialogs::show_layouts_manager_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            eng,
                                            scale,
                                            &config_dir(),
                                            &mut repaint,
                                        ) {
                                            st.snapshot("Before restore", None);
                                            let prev_pos = st.layout.pos.clone();
                                            let prev_key = st.layout.key.clone();
                                            st.undo_arrange = Some(UndoArrange {
                                                pos: prev_pos.clone(),
                                                layout_key: prev_key.clone(),
                                            });
                                            st.undo.push(DesktopUndoAction::Arrange {
                                                pos: prev_pos,
                                                layout_key: prev_key,
                                            });
                                            if st.cfg.auto_arrange {
                                                st.cfg.auto_arrange = false;
                                                persist_config_key("auto_arrange", json!(false));
                                            }
                                            let live: Vec<String> = st.layout.live.clone();
                                            snapshots::restore_snapshot(&snap, &mut st.layout, &live);
                                            let _ = st.store.save(&st.layout);
                                        }
                                    }
                                }
                                other if other.starts_with("restore_layout:") => {
                                    if let Some(fname) = other.strip_prefix("restore_layout:") {
                                        let snaps = snapshots::list_snapshots(&config_dir());
                                        if let Some(snap) = snaps.into_iter().find(|s| {
                                            s.path.file_name().and_then(|f| f.to_str()) == Some(fname)
                                        }) {
                                            st.snapshot("Before restore", None);
                                            let prev_pos = st.layout.pos.clone();
                                            let prev_key = st.layout.key.clone();
                                            st.undo_arrange = Some(UndoArrange {
                                                pos: prev_pos.clone(),
                                                layout_key: prev_key.clone(),
                                            });
                                            st.undo.push(DesktopUndoAction::Arrange {
                                                pos: prev_pos,
                                                layout_key: prev_key,
                                            });
                                            if st.cfg.auto_arrange {
                                                st.cfg.auto_arrange = false;
                                                persist_config_key("auto_arrange", json!(false));
                                            }
                                            let live: Vec<String> = st.layout.live.clone();
                                            snapshots::restore_snapshot(&snap, &mut st.layout, &live);
                                            let _ = st.store.save(&st.layout);
                                        }
                                    }
                                }
                                "undo_arrange" => {
                                    st.undo_arrange();
                                }
                                "undo" => {
                                    if st.undo_last() {
                                        need_rescan = true;
                                    }
                                }
                                "redo" => {
                                    if st.redo_last() {
                                        need_rescan = true;
                                    }
                                }
                                "arrange_menu" => {
                                    if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let raw = build_desktop_empty_menu_raw(&st, has_clip, &live_scene, has_gpu_tool);
                                        let defaults = menu_order::default_menu_keys(&raw);
                                        let start = menu_order::merge_order_keys(
                                            st.menu_custom.order_for("desktop"),
                                            &defaults,
                                        );
                                        let mut repaint = || {
                                            let _ = surface.present(&conn, win, gc, depth);
                                            let _ = conn.flush();
                                        };
                                        if let Some(out) = menu_order::show_menu_arranger_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            eng,
                                            scale,
                                            &start,
                                            &defaults,
                                            st.menu_custom.hidden_for("desktop"),
                                            &mut repaint,
                                        ) {
                                            if out.reset_default {
                                                st.menu_custom.set_surface("desktop", Vec::new(), Vec::new());
                                            } else {
                                                st.menu_custom.set_surface("desktop", out.order, out.hidden);
                                            }
                                            let _ = st.menu_custom.save_to(&config_path());
                                        }
                                    }
                                }
                                "gpu_driver_settings" if !test_mode && !paths::in_automation() => {
                                    if let Some(nv) = find_gpu_driver_settings() {
                                        spawn_detached(&nv.to_string_lossy(), &[], Some(&paths::home_dir()));
                                    }
                                }
                                "sort_name" => st.arrange(Some("name"), None),
                                "sort_size" => st.arrange(Some("size"), None),
                                "sort_type" => st.arrange(Some("type"), None),
                                "sort_date" => st.arrange(Some("date"), None),
                                "paste" => {
                                    let desk_dir = st.cfg.desktop_dir.clone();
                                    if do_paste(&mut st, &mut clipboard, &desk_dir, Some(click_spot), false) {
                                        need_rescan = true;
                                    }
                                }
                                "paste_shortcut" => {
                                    let desk_dir = st.cfg.desktop_dir.clone();
                                    if do_paste(&mut st, &mut clipboard, &desk_dir, Some(click_spot), true) {
                                        need_rescan = true;
                                    }
                                }
                                "new_folder" if allow_file_mutation(&st.cfg.desktop_dir, test_mode) => {
                                    let p = unique_path(&st.cfg.desktop_dir, "New folder");
                                    if fs::create_dir(&p).is_ok() {
                                        st.undo.push(DesktopUndoAction::Create { path: p.clone() });
                                        let fname = p.file_name().unwrap().to_string_lossy().to_string();
                                        st.layout.hint(&fname, click_spot.0, click_spot.1, 30);
                                        st.rescan();
                                        if let Some(&idx) = st.by_id.get(&fname) {
                                            st.selected.clear();
                                            st.selected.insert(fname.clone());
                                            st.current = Some(fname);
                                            st.rename = Some(InlineRename::start(&st.items[idx]));
                                            cursors.set(&conn, win, CursorKind::Text);
                                        }
                                    }
                                }
                                "new_shortcut" if allow_file_mutation(&st.cfg.desktop_dir, test_mode) => {
                                    if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let mut repaint = || {
                                            let _ = surface.present(&conn, win, gc, depth);
                                            let _ = conn.flush();
                                        };
                                        if let Some(target) = item_dialogs::show_path_prompt_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            eng,
                                            scale,
                                            "Create Shortcut",
                                            "Target path or URL:",
                                            "",
                                            "Next",
                                            &mut repaint,
                                        ) {
                                            let suggested = suggest_shortcut_name(&target);
                                            if let Some(name) = item_dialogs::show_path_prompt_dialog(
                                                &conn,
                                                screen_num,
                                                win,
                                                eng,
                                                scale,
                                                "Create Shortcut",
                                                "Shortcut name:",
                                                &suggested,
                                                "Create",
                                                &mut repaint,
                                            ) {
                                                if let Ok(p) = create_desktop_shortcut(
                                                    &st.cfg.desktop_dir,
                                                    &target,
                                                    Some(&name),
                                                ) {
                                                    st.undo.push(DesktopUndoAction::Create {
                                                        path: p.clone(),
                                                    });
                                                    if let Some(fname) =
                                                        p.file_name().and_then(|s| s.to_str())
                                                    {
                                                        st.layout.hint(
                                                            fname,
                                                            click_spot.0,
                                                            click_spot.1,
                                                            30,
                                                        );
                                                        st.rescan();
                                                        st.selected.clear();
                                                        st.selected.insert(fname.to_string());
                                                        st.current = Some(fname.to_string());
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                other if other.starts_with("new_template:")
                                    && allow_file_mutation(&st.cfg.desktop_dir, test_mode) =>
                                {
                                    if let (Some(fname), Some(tdir)) =
                                        (other.strip_prefix("new_template:"), templates_dir())
                                    {
                                        if !fname.contains('/') && !fname.contains("..") {
                                            let src = tdir.join(fname);
                                            if src.is_file() {
                                                let dst = unique_path(&st.cfg.desktop_dir, fname);
                                                let df = dst
                                                    .file_name()
                                                    .and_then(|s| s.to_str())
                                                    .map(str::to_string);
                                                let wake_c = bg_wake_handle.clone();
                                                let spot = click_spot;
                                                std::thread::spawn(move || {
                                                    if fs::copy(&src, &dst).is_ok() {
                                                        wake_c.notify(BgJobDone {
                                                            need_rescan: true,
                                                            undo_creates: vec![dst],
                                                            hint_spot: df.as_ref().map(|n| (n.clone(), spot)),
                                                            select_and_rename: df,
                                                            ..BgJobDone::default()
                                                        });
                                                    }
                                                });
                                            }
                                        }
                                    }
                                }
                                "new_text" if allow_file_mutation(&st.cfg.desktop_dir, test_mode) => {
                                    let p = unique_path(&st.cfg.desktop_dir, "New Text Document.txt");
                                    if fs::write(&p, b"").is_ok() {
                                        st.undo.push(DesktopUndoAction::Create { path: p.clone() });
                                        let fname = p.file_name().unwrap().to_string_lossy().to_string();
                                        st.layout.hint(&fname, click_spot.0, click_spot.1, 30);
                                        st.rescan();
                                        if let Some(&idx) = st.by_id.get(&fname) {
                                            st.selected.clear();
                                            st.selected.insert(fname.clone());
                                            st.current = Some(fname);
                                            st.rename = Some(InlineRename::start(&st.items[idx]));
                                            cursors.set(&conn, win, CursorKind::Text);
                                        }
                                    }
                                }
                                "next_bg" => {
                                    if st.slideshow.advance() {
                                        need_wp_reload = true;
                                    }
                                }
                                "live_off" => {
                                    persist_config_key("wallpaper.live", json!("off"));
                                    persist_config_key("wallpaper_hue_shift", json!("off"));
                                    cfg_changed = true;
                                }
                                "live_hue" => {
                                    persist_config_key("wallpaper.live", json!("hue-shift"));
                                    persist_config_key("wallpaper_hue_shift", json!("slow"));
                                    cfg_changed = true;
                                }
                                "live_aurora" => {
                                    persist_config_key("wallpaper.live", json!("aurora-silk"));
                                    cfg_changed = true;
                                }
                                "live_starfield" => {
                                    persist_config_key("wallpaper.live", json!("starfield"));
                                    cfg_changed = true;
                                }
                                "terminal" if !test_mode && !paths::in_automation() => {
                                    spawn_detached("nfua-terminal", &[], Some(&st.cfg.desktop_dir));
                                }
                                "display" if !test_mode && !paths::in_automation() => {
                                    if !st.cfg.display_settings.is_empty() {
                                        spawn_detached(
                                            "/bin/sh",
                                            &["-c", &st.cfg.display_settings],
                                            Some(&paths::home_dir()),
                                        );
                                    } else {
                                        spawn_detached("nfua-settings", &["--page", "display"], Some(&paths::home_dir()));
                                    }
                                }
                                "personalize" => {
                                    if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let mut on_ev = |ev: personalize::PersonalizeEvent,
                                                         dlg_eng: &mut TextEngine| {
                                            match ev {
                                                personalize::PersonalizeEvent::RepaintParent => {
                                                    let _ = surface.present(&conn, win, gc, depth);
                                                    let _ = conn.flush();
                                                }
                                                personalize::PersonalizeEvent::DesktopChanged => {
                                                    st.cfg = load_config();
                                                    st.folder_style = explorer_folder_style();
                                                    st.apply_geometry(&conn, screen_num, scr_w, scr_h);
                                                    st.rescan();
                                                    icon_loader.clear();
                                                    st.label_cache.clear();
                                                    live_scene = LiveScene::parse(
                                                        &st.cfg.live_mode,
                                                        &st.cfg.hue_shift,
                                                    );
                                                    let img = st.effective_wallpaper_image();
                                                    match live_scene {
                                                        LiveScene::AuroraSilk => {
                                                            aurora_engine.render_bgra(
                                                                surface.pixels_mut(),
                                                                scr_w,
                                                                scr_h,
                                                                live_phase,
                                                            );
                                                        }
                                                        LiveScene::Starfield => {
                                                            starfield_engine.render_bgra(
                                                                surface.pixels_mut(),
                                                                scr_w,
                                                                scr_h,
                                                                live_phase,
                                                            );
                                                        }
                                                        _ => {
                                                            let _ = render_wallpaper_into_surface(
                                                                &mut surface,
                                                                st.cfg.effective_wp_mode(),
                                                                &img,
                                                                &st.cfg.wp_style,
                                                                st.cfg.wp_color,
                                                            );
                                                        }
                                                    }
                                                    clean_tiles.clear();
                                                    if st.cfg.show_icons {
                                                        let label_mode = if st.cfg.label_smooth {
                                                            TextMode::Smooth
                                                        } else {
                                                            TextMode::HardPixel
                                                        };
                                                        dlg_eng.set_mode(label_mode);
                                                        let dpr = st.scale as f64;
                                                        let lpx = st.cfg.label_logical_px();
                                                        let order = st.live_order();
                                                        for id in &order {
                                                            if let Some(&idx) = st.by_id.get(id) {
                                                                let it = st.items[idx].clone();
                                                                let ir = st.icon_rect(id, None);
                                                                let ix = (ir.x * dpr).round() as i32;
                                                                let iy = (ir.y * dpr).round() as i32;
                                                                let iw = (ir.w * dpr).round() as i32;
                                                                let special_id = if it.is_special {
                                                                    Some(it.id.as_str())
                                                                } else {
                                                                    None
                                                                };
                                                                let l_icon = it.launcher.as_ref().and_then(|l| l.icon.as_deref());
                                                                let l_link = it.launcher.as_ref().map(|l| l.is_link).unwrap_or(false);
                                                                if let Some(pix) = load_desktop_icon(
                                                                    &mut icon_loader,
                                                                    st.explorer_icons.as_deref(),
                                                                    &st.folder_style,
                                                                    st.trash_full,
                                                                    st.cfg.thumbnails,
                                                                    special_id,
                                                                    it.is_dir,
                                                                    l_icon,
                                                                    l_link,
                                                                    it.path.as_deref(),
                                                                    iw.max(16) as u32,
                                                                ) {
                                                                    blit_icon_centered_alpha(&mut surface, ix, iy, iw, pix, 255);
                                                                }
                                                                if it.arrow && st.cfg.shortcut_arrow {
                                                                    draw_shortcut_arrow(&mut surface, ix, iy, iw.max(16), 255);
                                                                }
                                                                let cell = st.cell_rect(id, None);
                                                                let lines = st.lines_for(id, false, Some(dlg_eng));
                                                                let base = cell.y + st.icon_top + st.cfg.icon_size as f64 + LABEL_BASE;
                                                                let cell_x_px = cell.x * dpr;
                                                                let cell_w_px = st.cw * dpr;
                                                                let clip_x = (cell_x_px + cell_w_px).round() as i32 + 2;
                                                                for (n, line) in lines.iter().enumerate() {
                                                                    let tw = dlg_eng.measure_width(line, lpx, scale, FontRole::UiRegular);
                                                                    let tx = (cell_x_px + (cell_w_px - tw as f64) * 0.5).round() as i32;
                                                                    let ty = ((base + n as f64 * st.cfg.label_line_height) * dpr).round() as i32;
                                                                    st.label_scratch.draw_shadowed_line(
                                                                        &mut surface,
                                                                        dlg_eng,
                                                                        tx,
                                                                        ty,
                                                                        clip_x,
                                                                        line,
                                                                        lpx,
                                                                        scale,
                                                                        st.cfg.label_shadow,
                                                                        (255, 255, 255),
                                                                        255,
                                                                    );
                                                                }
                                                            }
                                                        }
                                                        dlg_eng.set_mode(shell_text_mode);
                                                    }
                                                    let _ = surface.present(&conn, win, gc, depth);
                                                    let _ = conn.flush();
                                                }
                                            }
                                        };
                                        personalize::show_personalize_dialog(
                                            &conn,
                                            screen_num,
                                            Some(win),
                                            eng,
                                            scale,
                                            &mut on_ev,
                                        );
                                        cfg_changed = true;
                                        need_wp_reload = true;
                                        need_rescan = true;
                                    }
                                }
                                "open_settings" if !test_mode && !paths::in_automation() => {
                                    spawn_detached("nfua-settings", &[], Some(&paths::home_dir()));
                                }
                                other => {
                                    let res = dispatch_item_menu_action(
                                        other,
                                        hit.as_deref(),
                                        &mut st,
                                        &conn,
                                        screen_num,
                                        win,
                                        gc,
                                        depth,
                                        &mut surface,
                                        &mut text_engine,
                                        &mut icon_loader,
                                        &mut clipboard,
                                        &mut cursors,
                                        scale,
                                        shell_text_mode,
                                        has_clip,
                                        &bg_wake_handle,
                                        test_mode,
                                    );
                                    if res.need_rescan {
                                        need_rescan = true;
                                    }
                                    if res.cfg_changed {
                                        cfg_changed = true;
                                    }
                                }
                            }
                        }
                        need_full_redraw = true;
                    } else if e.detail == 1 {
                        if let Some(hid) = hit {
                            // Double-click check!
                            let is_dbl = st.last_click.as_ref().is_some_and(|(lid, t)| {
                                lid == &hid && t.elapsed() <= Duration::from_millis(400)
                            });
                            if is_dbl && !ctrl && !shift {
                                st.last_click = None;
                                st.drag = None;
                                drag_ghost.hide(&conn);
                                if let Some(ref mut src) = xdnd_source {
                                    if src.is_active() {
                                        src.cancel(&conn, win);
                                    }
                                }
                                st.selected.clear();
                                st.selected.insert(hid.clone());
                                st.current = Some(hid.clone());
                                if let Some(&idx) = st.by_id.get(&hid) {
                                    let mut open_ui = DesktopOpenUi {
                                        conn: &conn,
                                        screen_num,
                                        win,
                                        gc,
                                        depth,
                                        surface: &mut surface,
                                        text_engine: &mut text_engine,
                                        scale,
                                        shell_text_mode,
                                    };
                                    open_desktop_item(&st.items[idx], &mut open_ui, test_mode);
                                }
                                need_full_redraw = true;
                                continue;
                            }
                            st.last_click = Some((hid.clone(), Instant::now()));

                            let was_only_selected =
                                st.selected.len() == 1 && st.selected.contains(&hid);
                            let on_label = {
                                let c = st.cell_rect(&hid, None);
                                ly >= c.y + st.icon_top + st.cfg.icon_size as f64
                            };

                            if shift {
                                let anchor = st
                                    .anchor
                                    .clone()
                                    .filter(|a| st.by_id.contains_key(a))
                                    .unwrap_or_else(|| hid.clone());
                                let ra = st.cell_rect(&anchor, None);
                                let rb = st.cell_rect(&hid, None);
                                let box_r = ra.united(&rb);
                                if !ctrl {
                                    st.selected.clear();
                                }
                                for id in st.live_order() {
                                    let (cx, cy) = st.cell_rect(&id, None).center();
                                    if box_r.contains(cx, cy) {
                                        st.selected.insert(id);
                                    }
                                }
                                st.current = Some(hid.clone());
                            } else if ctrl {
                                if st.selected.contains(&hid) {
                                    st.selected.remove(&hid);
                                } else {
                                    st.selected.insert(hid.clone());
                                }
                                st.current = Some(hid.clone());
                                st.anchor = Some(hid.clone());
                            } else {
                                if !st.selected.contains(&hid) {
                                    st.selected.clear();
                                    st.selected.insert(hid.clone());
                                } else if was_only_selected && on_label && !st.cfg.single_click {
                                    st.pending_slow_rename = Some((
                                        hid.clone(),
                                        Instant::now() + Duration::from_millis(480),
                                    ));
                                }
                                st.current = Some(hid.clone());
                                st.anchor = Some(hid.clone());
                            }

                            // Prepare drag state for all selected icons (lead = clicked icon)
                            let mut drag_ids: Vec<String> = st
                                .live_order()
                                .into_iter()
                                .filter(|id| st.selected.contains(id))
                                .collect();
                            drag_ids.retain(|id| id != &hid);
                            drag_ids.insert(0, hid);
                            st.drag = Some(DragState {
                                ids: drag_ids,
                                start_x: lx,
                                start_y: ly,
                                cur_x: lx,
                                cur_y: ly,
                                active: false,
                                over_external: false,
                            });
                            st.lasso = None;
                        } else {
                            st.last_click = None;
                            st.drag = None;
                            drag_ghost.hide(&conn);
                            if let Some(ref mut src) = xdnd_source {
                                if src.is_active() {
                                    src.cancel(&conn, win);
                                }
                            }
                            if !ctrl && !shift {
                                st.selected.clear();
                                st.current = None;
                            }
                            st.lasso_base = if ctrl || shift {
                                st.selected.clone()
                            } else {
                                HashSet::new()
                            };
                            st.lasso = Some((lx, ly, lx, ly));
                        }
                        need_full_redraw = true;
                    }
                }
                Event::MotionNotify(e) if e.event == win => {
                    pending_motion = Some((
                        e.event_x as i32,
                        e.event_y as i32,
                        e.root_x as i32,
                        e.root_y as i32,
                        e.state,
                        e.time,
                    ));
                }
                Event::ButtonRelease(e) if e.event == win && e.detail == 1 => {
                    let lx = e.event_x as f64 / scale as f64;
                    let ly = e.event_y as f64 / scale as f64;
                    let rx = e.root_x as i32;
                    let ry = e.root_y as i32;
                    let rel_time = e.time;
                    // Flush any coalesced MotionNotify before finalizing drag / marquee!
                    if let Some((pmx, pmy, prx, pry, pstate, ptime)) = pending_motion.take() {
                        let plx = pmx as f64 / scale as f64;
                        let ply = pmy as f64 / scale as f64;
                        if st.lasso.is_some() {
                            let toggle = pstate.contains(KeyButMask::CONTROL);
                            st.move_lasso(plx, ply, toggle, text_engine.as_mut());
                        } else if let Some(ref mut drag) = st.drag {
                            drag.cur_x = plx;
                            drag.cur_y = ply;
                            if (plx - drag.start_x).abs() + (ply - drag.start_y).abs() >= 6.0 {
                                drag.active = true;
                            }
                            if drag.active {
                                if let Some(ref mut src) = xdnd_source {
                                    if src.is_active() {
                                        src.update_motion(&conn, root, win, prx, pry, ptime);
                                    }
                                }
                            }
                        }
                    }
                    let ghost_win_before_hide = drag_ghost.window();
                    drag_ghost.hide(&conn);
                    if let Some(mut drag) = st.drag.take() {
                        cursors.set(&conn, win, CursorKind::Arrow);
                        if !drag.active
                            && (lx - drag.start_x).abs() + (ly - drag.start_y).abs() >= 6.0
                        {
                            drag.cur_x = lx;
                            drag.cur_y = ly;
                            drag.active = true;
                        }
                        let drop_tgt = st.drop_hot.take();
                        if drag.active {
                            st.pending_slow_rename = None;
                            let has_xdnd_target = xdnd_source
                                .as_ref()
                                .is_some_and(|s| s.is_active() && s.current_target().is_some());
                            if has_xdnd_target {
                                let _dropped_externally = xdnd_source
                                    .as_mut()
                                    .is_some_and(|s| s.finish_drop(&conn, win, rel_time));
                                // Released over an external XdndAware window (Taskbar or app):
                                // never move/teleport the desktop icon on the grid!
                                need_full_redraw = true;
                            } else {
                                if let Some(ref mut src) = xdnd_source {
                                    if src.is_active() {
                                        src.cancel(&conn, win);
                                    }
                                }
                                let desktop_wins = desktop_ignore_windows(&conn, root, win, None);
                                let over_external = is_pointer_over_external_window(
                                    &conn,
                                    root,
                                    &desktop_wins,
                                    ghost_win_before_hide,
                                    rx,
                                    ry,
                                );
                                if over_external {
                                    // Released over a non-XdndAware external window: cancel cleanly
                                    // without moving the desktop icon!
                                    need_full_redraw = true;
                                } else if let Some(tid) = drop_tgt {
                                    // Drop real files into folder / ::home / ::trash
                                    if allow_file_mutation(&st.cfg.desktop_dir, test_mode) {
                                        let file_paths: Vec<PathBuf> = drag
                                            .ids
                                            .iter()
                                            .filter(|id| !id.starts_with("::"))
                                            .filter_map(|id| {
                                                st.by_id
                                                    .get(id)
                                                    .and_then(|&i| st.items[i].path.clone())
                                            })
                                            .collect();
                                        if !file_paths.is_empty() {
                                            if tid == "::trash" {
                                                // Undoable like Delete: otherwise Ctrl+Z would skip
                                                // this and revert an older, unrelated action.
                                                trash_in_background(file_paths, true, &bg_wake_handle);
                                            } else {
                                                let dest = if tid == "::home" {
                                                    Some(paths::home_dir())
                                                } else {
                                                    st.by_id
                                                        .get(&tid)
                                                        .and_then(|&i| st.items[i].path.clone())
                                                        .filter(|p| p.is_dir())
                                                };
                                                if let Some(dest_dir) = dest {
                                                    dispatch_copy_move_job(
                                                        true,
                                                        &dest_dir,
                                                        file_paths,
                                                        &bg_wake_handle,
                                                        test_mode,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    need_full_redraw = true;
                                } else {
                                    // Reposition icons on the desktop grid!
                                    st.undo_arrange = None;
                                    if st.cfg.auto_arrange {
                                        let (gx, gy) = st.grid_pos(lx, ly);
                                        let idx = st.layout.index_at(gx - 0.5, gy - 0.5);
                                        st.layout.reinsert(&drag.ids, idx);
                                    } else {
                                        let dx = (lx - drag.start_x) / st.cw;
                                        let dy = (ly - drag.start_y) / st.ch;
                                        st.layout.move_ids(&drag.ids, dx, dy, st.cfg.align_to_grid);
                                    }
                                    let _ = st.store.save(&st.layout);
                                    need_full_redraw = true;
                                }
                            }
                        } else {
                            if let Some(ref mut src) = xdnd_source {
                                if src.is_active() {
                                    src.cancel(&conn, win);
                                }
                            }
                            if st.cfg.single_click
                                && !e.state.contains(KeyButMask::CONTROL)
                                && !e.state.contains(KeyButMask::SHIFT)
                            {
                                if let Some(first) = drag.ids.first() {
                                    if let Some(&idx) = st.by_id.get(first) {
                                        let mut open_ui = DesktopOpenUi {
                                            conn: &conn,
                                            screen_num,
                                            win,
                                            gc,
                                            depth,
                                            surface: &mut surface,
                                            text_engine: &mut text_engine,
                                            scale,
                                            shell_text_mode,
                                        };
                                        open_desktop_item(&st.items[idx], &mut open_ui, test_mode);
                                    }
                                }
                            }
                        }
                    } else if let Some(ref mut src) = xdnd_source {
                        if src.is_active() {
                            src.cancel(&conn, win);
                        }
                    }
                    if st.lasso.is_some() {
                        st.lasso = None;
                        if !st.selected.is_empty()
                            && st.current.as_ref().is_none_or(|c| !st.selected.contains(c))
                        {
                            st.current = st.selected.iter().next().cloned();
                        }
                        need_lasso_redraw = true;
                    }
                }
                ref ev if keytext::is_keymap_change(ev) => {
                    // Layouts changed at runtime (e.g. a second layout added): re-read the full
                    // keymap so typed text keeps following the active layout.
                    text_keys = keytext::TextKeymap::from_connection(&conn);
                }
                Event::KeyPress(e) if e.event == win => {
                    let kc = e.detail;
                    let ctrl = e.state.contains(KeyButMask::CONTROL);
                    let shift = e.state.contains(KeyButMask::SHIFT);
                    let alt = e.state.contains(KeyButMask::MOD1);
                    let sym0 = phys_keys.group0_keysym(kc);

                    // Active inline F2 rename mode!
                    if st.rename.is_some() {
                        if phys_keys.is_keycode(kc, XK_RETURN) || sym0 == XK_KP_ENTER {
                            let (redr, resc, conflict) = commit_rename(&mut st);
                            cursors.set(&conn, win, CursorKind::Arrow);
                            need_full_redraw |= redr;
                            need_rescan |= resc;
                            if let Some(c) = conflict {
                                let mut ui = DesktopOpenUi {
                                    conn: &conn,
                                    screen_num,
                                    win,
                                    gc,
                                    depth,
                                    surface: &mut surface,
                                    text_engine: &mut text_engine,
                                    scale,
                                    shell_text_mode,
                                };
                                let (r2, s2) = resolve_rename_conflict(&mut st, c, &mut ui);
                                need_full_redraw |= r2;
                                need_rescan |= s2;
                                if st.rename.is_some() {
                                    cursors.set(&conn, win, CursorKind::Text);
                                }
                            }
                        } else if phys_keys.is_keycode(kc, XK_ESCAPE) {
                            st.rename = None;
                            cursors.set(&conn, win, CursorKind::Arrow);
                            need_full_redraw = true;
                        } else if sym0 == XK_BACKSPACE {
                            if let Some(ref mut ren) = st.rename {
                                ren.backspace();
                            }
                            need_full_redraw = true;
                        } else if phys_keys.is_keycode(kc, XK_DELETE) {
                            if let Some(ref mut ren) = st.rename {
                                ren.delete_forward();
                            }
                            need_full_redraw = true;
                        } else if phys_keys.is_keycode(kc, XK_LEFT) {
                            if let Some(ref mut ren) = st.rename {
                                ren.cursor = ren.cursor.saturating_sub(1);
                                if !shift {
                                    ren.sel_anchor = ren.cursor;
                                }
                            }
                            need_full_redraw = true;
                        } else if phys_keys.is_keycode(kc, XK_RIGHT) {
                            if let Some(ref mut ren) = st.rename {
                                let len = ren.text.chars().count();
                                ren.cursor = (ren.cursor + 1).min(len);
                                if !shift {
                                    ren.sel_anchor = ren.cursor;
                                }
                            }
                            need_full_redraw = true;
                        } else if phys_keys.is_keycode(kc, XK_HOME) {
                            if let Some(ref mut ren) = st.rename {
                                ren.cursor = 0;
                                if !shift {
                                    ren.sel_anchor = 0;
                                }
                            }
                            need_full_redraw = true;
                        } else if phys_keys.is_keycode(kc, XK_END) {
                            if let Some(ref mut ren) = st.rename {
                                let len = ren.text.chars().count();
                                ren.cursor = len;
                                if !shift {
                                    ren.sel_anchor = len;
                                }
                            }
                            need_full_redraw = true;
                        } else if ctrl && (sym0 == b'a' as u32 || sym0 == b'A' as u32) {
                            if let Some(ref mut ren) = st.rename {
                                ren.sel_anchor = 0;
                                ren.cursor = ren.text.chars().count();
                            }
                            need_full_redraw = true;
                        } else if ctrl && (sym0 == b'c' as u32 || sym0 == b'C' as u32) {
                            if let (Some(ref ren), Some(ref mut cm)) = (&st.rename, &mut clipboard) {
                                cm.set_text(&conn, win, ren.selected_text());
                            }
                        } else if ctrl && (sym0 == b'v' as u32 || sym0 == b'V' as u32) {
                            if let Some(ref mut cm) = clipboard {
                                if let Some(txt) = cm.read_text(&conn, win, false, Duration::from_millis(150)) {
                                    if let Some(ref mut ren) = st.rename {
                                        ren.insert_str(&txt);
                                        need_full_redraw = true;
                                    }
                                }
                            }
                        } else if !ctrl && !alt {
                            if let Some(ch) = text_keys.typed_char(kc, u16::from(e.state)) {
                                if let Some(ref mut ren) = st.rename {
                                    let mut buf = [0u8; 4];
                                    ren.insert_str(ch.encode_utf8(&mut buf));
                                    need_full_redraw = true;
                                }
                            }
                        }
                        continue;
                    }

                    // Global Alt+C: toggle show desktop icons!
                    if alt && (sym0 == b'c' as u32 || sym0 == b'C' as u32) {
                        st.cfg.show_icons = !st.cfg.show_icons;
                        persist_config_key("show_icons", json!(st.cfg.show_icons));
                        need_full_redraw = true;
                        continue;
                    }

                    if ctrl && !shift && (sym0 == b'z' as u32 || sym0 == b'Z' as u32) {
                        if st.undo_last() {
                            need_full_redraw = true;
                        }
                        continue;
                    }
                    if ctrl && ((shift && (sym0 == b'z' as u32 || sym0 == b'Z' as u32)) || (!shift && (sym0 == b'y' as u32 || sym0 == b'Y' as u32))) {
                        if st.redo_last() {
                            need_full_redraw = true;
                        }
                        continue;
                    }

                    if phys_keys.is_keycode(kc, XK_F5)
                        || (ctrl && (sym0 == b'r' as u32 || sym0 == b'R' as u32))
                    {
                        icon_loader.clear();
                        need_wp_reload = true;
                        need_rescan = true;
                        continue;
                    }

                    if !st.cfg.show_icons {
                        continue;
                    }

                    if phys_keys.is_keycode(kc, XK_ESCAPE) {
                        if st.drag.is_some() {
                            st.drag = None;
                            st.drop_hot = None;
                            drag_ghost.hide(&conn);
                            if let Some(ref mut src) = xdnd_source {
                                src.cancel(&conn, win);
                            }
                            cursors.set(&conn, win, CursorKind::Arrow);
                            need_full_redraw = true;
                        } else {
                            st.typed.clear();
                            st.cut_paths.clear();
                            st.selected.clear();
                            st.kbd_focus = false;
                            need_full_redraw = true;
                        }
                    } else if matches!(
                        sym0,
                        XK_LEFT | XK_RIGHT | XK_UP | XK_DOWN | XK_HOME | XK_END
                    ) && !alt
                    {
                        st.navigate(sym0, ctrl, shift);
                        need_full_redraw = true;
                    } else if phys_keys.is_keycode(kc, XK_SPACE) && !alt {
                        if ctrl {
                            let cur_id = st
                                .current
                                .clone()
                                .or_else(|| st.selected.iter().next().cloned());
                            let _ = dispatch_item_menu_action(
                                "item_quick_look",
                                cur_id.as_deref(),
                                &mut st,
                                &conn,
                                screen_num,
                                win,
                                gc,
                                depth,
                                &mut surface,
                                &mut text_engine,
                                &mut icon_loader,
                                &mut clipboard,
                                &mut cursors,
                                scale,
                                shell_text_mode,
                                false,
                                &bg_wake_handle,
                                test_mode,
                            );
                            need_full_redraw = true;
                        } else if let Some(cur) = st.current.clone() {
                            st.kbd_focus = true;
                            st.selected.clear();
                            st.selected.insert(cur);
                            need_full_redraw = true;
                        }
                    } else if ctrl && !shift && (sym0 == b'd' as u32 || sym0 == b'D' as u32) {
                        let cur_id = st
                            .current
                            .clone()
                            .or_else(|| st.selected.iter().next().cloned());
                        let res = dispatch_item_menu_action(
                            "item_duplicate",
                            cur_id.as_deref(),
                            &mut st,
                            &conn,
                            screen_num,
                            win,
                            gc,
                            depth,
                            &mut surface,
                            &mut text_engine,
                            &mut icon_loader,
                            &mut clipboard,
                            &mut cursors,
                            scale,
                            shell_text_mode,
                            false,
                            &bg_wake_handle,
                            test_mode,
                        );
                        if res.need_rescan {
                            need_rescan = true;
                        }
                        need_full_redraw = true;
                    } else if alt && (phys_keys.is_keycode(kc, XK_RETURN) || sym0 == XK_KP_ENTER) {
                        let cur_id = st
                            .current
                            .clone()
                            .or_else(|| st.selected.iter().next().cloned());
                        let res = dispatch_item_menu_action(
                            "item_props",
                            cur_id.as_deref(),
                            &mut st,
                            &conn,
                            screen_num,
                            win,
                            gc,
                            depth,
                            &mut surface,
                            &mut text_engine,
                            &mut icon_loader,
                            &mut clipboard,
                            &mut cursors,
                            scale,
                            shell_text_mode,
                            false,
                            &bg_wake_handle,
                            test_mode,
                        );
                        if res.need_rescan {
                            need_rescan = true;
                        }
                        if res.cfg_changed {
                            cfg_changed = true;
                        }
                        need_full_redraw = true;
                    } else if ctrl && (sym0 == b'a' as u32 || sym0 == b'A' as u32) {
                        st.selected = st.live_order().into_iter().collect();
                        need_full_redraw = true;
                    } else if ctrl && shift && (sym0 == b'n' as u32 || sym0 == b'N' as u32) {
                        if allow_file_mutation(&st.cfg.desktop_dir, test_mode) {
                            let p = unique_path(&st.cfg.desktop_dir, "New folder");
                            if fs::create_dir(&p).is_ok() {
                                let fname = p.file_name().unwrap().to_string_lossy().to_string();
                                st.rescan();
                                if let Some(&idx) = st.by_id.get(&fname) {
                                    st.selected.clear();
                                    st.selected.insert(fname.clone());
                                    st.current = Some(fname);
                                    st.rename = Some(InlineRename::start(&st.items[idx]));
                                    cursors.set(&conn, win, CursorKind::Text);
                                    need_full_redraw = true;
                                }
                            }
                        }
                    } else if ctrl && (sym0 == b'c' as u32 || sym0 == b'C' as u32) {
                        let paths_sel: Vec<PathBuf> = st
                            .selected
                            .iter()
                            .filter_map(|id| {
                                st.by_id
                                    .get(id)
                                    .and_then(|&i| st.items[i].path.clone())
                                    .filter(|_| !id.starts_with("::"))
                            })
                            .collect();
                        if !paths_sel.is_empty() {
                            if let Some(ref mut cm) = clipboard {
                                cm.set_file_uris(&conn, win, format_uri_list(&paths_sel), false);
                            }
                            st.cut_paths.clear();
                            need_full_redraw = true;
                        }
                    } else if ctrl && (sym0 == b'x' as u32 || sym0 == b'X' as u32) {
                        let paths_sel: Vec<PathBuf> = st
                            .selected
                            .iter()
                            .filter_map(|id| {
                                st.by_id
                                    .get(id)
                                    .and_then(|&i| st.items[i].path.clone())
                                    .filter(|_| !id.starts_with("::"))
                            })
                            .collect();
                        if !paths_sel.is_empty() {
                            if let Some(ref mut cm) = clipboard {
                                cm.set_file_uris(&conn, win, format_uri_list(&paths_sel), true);
                            }
                            st.cut_paths = paths_sel.into_iter().collect();
                            need_full_redraw = true;
                        }
                    } else if ctrl && (sym0 == b'v' as u32 || sym0 == b'V' as u32) {
                        let desk_dir = st.cfg.desktop_dir.clone();
                        if do_paste(&mut st, &mut clipboard, &desk_dir, None, false) {
                            need_rescan = true;
                            need_full_redraw = true;
                        }
                    } else if sym0 == XK_F2 {
                        let target = if st.selected.len() == 1 {
                            st.selected.iter().next().cloned()
                        } else {
                            st.current.clone()
                        };
                        if let Some(tid) = target {
                            if let Some(&idx) = st.by_id.get(&tid) {
                                st.selected.clear();
                                st.selected.insert(tid.clone());
                                st.current = Some(tid);
                                st.rename = Some(InlineRename::start(&st.items[idx]));
                                cursors.set(&conn, win, CursorKind::Text);
                                need_full_redraw = true;
                            }
                        }
                    } else if phys_keys.is_keycode(kc, XK_DELETE) {
                        if allow_file_mutation(&st.cfg.desktop_dir, test_mode) {
                            let targets: Vec<PathBuf> = st
                                .selected
                                .iter()
                                .filter_map(|id| {
                                    st.by_id
                                        .get(id)
                                        .and_then(|&i| st.items[i].path.clone())
                                        .filter(|_| !id.starts_with("::"))
                                })
                                .collect();
                            if !targets.is_empty() {
                                if shift {
                                    let ok = if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let light = theme::current_theme().apps_mode == ThemeMode::Light;
                                        let mut repaint = || {
                                            let _ = surface.present(&conn, win, gc, depth);
                                        };
                                        let body = format!(
                                            "Permanently delete {} selected item(s)?",
                                            targets.len()
                                        );
                                        dialogs::show_confirm_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            eng,
                                            scale,
                                            light,
                                            &ConfirmOpts {
                                                title: "Delete Permanently",
                                                heading: "Permanently delete?",
                                                body: &body,
                                                confirm_label: "Delete",
                                                cancel_label: "Cancel",
                                                danger: true,
                                            },
                                            &mut repaint,
                                        )
                                    } else {
                                        false
                                    };
                                    if ok {
                                        spawn_bg_file_job(&bg_wake_handle, move || {
                                            for p in targets {
                                                if p.is_dir() && !fs::symlink_metadata(&p).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                                                    let _ = fs::remove_dir_all(&p);
                                                } else {
                                                    let _ = fs::remove_file(&p);
                                                }
                                            }
                                            BgJobDone {
                                                need_rescan: true,
                                                ..BgJobDone::default()
                                            }
                                        });
                                    }
                                } else {
                                    let ok = if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let light = theme::current_theme().apps_mode == ThemeMode::Light;
                                        let mut repaint = || {
                                            let _ = surface.present(&conn, win, gc, depth);
                                        };
                                        let body = format_trash_confirm_body(&targets);
                                        dialogs::show_confirm_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            eng,
                                            scale,
                                            light,
                                            &ConfirmOpts {
                                                title: "Delete File",
                                                heading: "Move to Recycle Bin?",
                                                body: &body,
                                                confirm_label: "Move to Recycle Bin",
                                                cancel_label: "Cancel",
                                                danger: false,
                                            },
                                            &mut repaint,
                                        )
                                    } else {
                                        false
                                    };
                                    if ok {
                                        trash_in_background(targets, true, &bg_wake_handle);
                                    }
                                }
                            }
                        }
                    } else if (phys_keys.is_keycode(kc, XK_RETURN) || sym0 == XK_KP_ENTER) && !alt {
                        let to_open: Vec<DesktopItem> = st
                            .live_order()
                            .into_iter()
                            .filter(|id| st.selected.contains(id))
                            .filter_map(|id| st.by_id.get(&id).map(|&i| st.items[i].clone()))
                            .collect();
                        for it in &to_open {
                            let mut open_ui = DesktopOpenUi {
                                conn: &conn,
                                screen_num,
                                win,
                                gc,
                                depth,
                                surface: &mut surface,
                                text_engine: &mut text_engine,
                                scale,
                                shell_text_mode,
                            };
                            open_desktop_item(it, &mut open_ui, test_mode);
                        }
                    } else if sym0 == XK_MENU || (shift && sym0 == XK_F10) {
                        // Keyboard context menu at current item
                        if let Some(cur) = st.current.clone() {
                            if let Some(&idx) = st.by_id.get(&cur) {
                                let (cx, cy) = st.icon_rect(&cur, None).center();
                                let has_clip = clipboard
                                    .as_ref()
                                    .map(|cm| cm.has_owner(&conn, win))
                                    .unwrap_or(false);
                                let light_menu =
                                    theme::current_theme().apps_mode == ThemeMode::Light;
                                let menu_items = build_desktop_item_menu_opts(
                                    &st,
                                    &st.items[idx],
                                    has_clip,
                                    light_menu,
                                    shift,
                                );
                                let picked = if let Some(ref mut eng) = text_engine {
                                    eng.set_mode(shell_text_mode);
                                    let mut repaint = || {
                                        let _ = surface.present(&conn, win, gc, depth);
                                    };
                                    context_menu::show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        eng,
                                        &mut icon_loader,
                                        &menu_items,
                                        (cx * scale as f64).round() as i32,
                                        (cy * scale as f64).round() as i32,
                                        scale,
                                        None,
                                        Some(light_menu),
                                        Some(&mut repaint),
                                    )
                                } else {
                                    None
                                };
                                if let Some(act) = picked {
                                    let res = dispatch_item_menu_action(
                                        &act,
                                        Some(cur.as_str()),
                                        &mut st,
                                        &conn,
                                        screen_num,
                                        win,
                                        gc,
                                        depth,
                                        &mut surface,
                                        &mut text_engine,
                                        &mut icon_loader,
                                        &mut clipboard,
                                        &mut cursors,
                                        scale,
                                        shell_text_mode,
                                        has_clip,
                                        &bg_wake_handle,
                                        test_mode,
                                    );
                                    if res.need_rescan {
                                        need_rescan = true;
                                    }
                                    if res.cfg_changed {
                                        cfg_changed = true;
                                    }
                                }
                                need_full_redraw = true;
                            }
                        }
                    } else if !ctrl && !alt {
                        if let Some(ch) = text_keys.typed_char(kc, u16::from(e.state)) {
                            if !ch.is_control() {
                                st.type_ahead(ch);
                                need_full_redraw = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Handle coalesced pointer motion (zero drag/hover flicker!)
        if let Some((mx, my, rx, ry, state, time)) = pending_motion {
            let lx = mx as f64 / scale as f64;
            let ly = my as f64 / scale as f64;
            let left_down = state.contains(KeyButMask::BUTTON1);

            if st.lasso.is_some() {
                if left_down {
                    let toggle = state.contains(KeyButMask::CONTROL);
                    st.move_lasso(lx, ly, toggle, text_engine.as_mut());
                    need_lasso_redraw = true;
                }
            } else if st.drag.is_some() {
                if left_down {
                    let (just_started, is_active, dragged_ids, prev_over_external) = {
                        let drag = st.drag.as_mut().unwrap();
                        drag.cur_x = lx;
                        drag.cur_y = ly;
                        let dist = (lx - drag.start_x).abs() + (ly - drag.start_y).abs();
                        let js = !drag.active && dist >= 6.0;
                        if js {
                            drag.active = true;
                        }
                        (js, drag.active, drag.ids.clone(), drag.over_external)
                    };
                    if just_started {
                        st.pending_slow_rename = None;
                        cursors.set(&conn, win, CursorKind::Grabbing);
                        if let Some(payload) = build_drag_ghost_payload(&st, &dragged_ids) {
                            drag_ghost.begin(
                                &conn,
                                screen_num,
                                depth,
                                scr_w as i32,
                                scr_h as i32,
                                scale,
                                rx,
                                ry,
                                payload,
                                &mut icon_loader,
                                text_engine.as_mut(),
                                shell_text_mode,
                            );
                        }
                        if let Some(ref mut src) = xdnd_source {
                            let drag_paths = collect_drag_paths(&st, &dragged_ids);
                            if !drag_paths.is_empty() {
                                let ignore =
                                    desktop_ignore_windows(&conn, root, win, drag_ghost.window());
                                src.begin(&conn, win, &drag_paths, ignore, time);
                            }
                        }
                    }
                    if is_active {
                        let ext_target = if let Some(ref mut src) = xdnd_source {
                            if src.is_active() {
                                if let Some(gw) = drag_ghost.window() {
                                    src.add_ignore_window(gw);
                                }
                                src.update_motion(&conn, root, win, rx, ry, time)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let ext_accepts = xdnd_source.as_ref().is_some_and(|s| s.target_accepts());
                        let desktop_wins = desktop_ignore_windows(&conn, root, win, None);
                        let over_external = ext_target.is_some()
                            || is_pointer_over_external_window(
                                &conn,
                                root,
                                &desktop_wins,
                                drag_ghost.window(),
                                rx,
                                ry,
                            );
                        let hot = if over_external {
                            None
                        } else {
                            st.drop_target_at(lx, ly, &dragged_ids, text_engine.as_mut())
                        };
                        let badge = if ext_target.is_some() {
                            if ext_accepts {
                                GhostBadge::OpenInApp
                            } else {
                                GhostBadge::Copy
                            }
                        } else if let Some(ref tid) = hot {
                            if tid == "::trash" {
                                GhostBadge::Trash
                            } else {
                                GhostBadge::Move
                            }
                        } else {
                            GhostBadge::None
                        };
                        drag_ghost.update_motion(
                            &conn,
                            screen_num,
                            depth,
                            scr_w as i32,
                            scr_h as i32,
                            scale,
                            rx,
                            ry,
                            badge,
                            &mut icon_loader,
                            text_engine.as_mut(),
                            shell_text_mode,
                        );
                        let prev_drop_hot = st.drop_hot.clone();
                        st.drop_hot = hot;
                        if let Some(ref mut drag) = st.drag {
                            drag.over_external = over_external;
                        }
                        if !over_external
                            || prev_over_external != over_external
                            || prev_drop_hot != st.drop_hot
                            || just_started
                        {
                            need_full_redraw = true;
                        }
                    }
                }
            } else if st.rename.is_some() {
                let over_box = st
                    .active_rename_box(text_engine.as_mut())
                    .is_some_and(|r| r.contains(lx, ly));
                cursors.set(
                    &conn,
                    win,
                    if over_box {
                        CursorKind::Text
                    } else {
                        CursorKind::Arrow
                    },
                );
            } else {
                let new_hover = st.item_at(lx, ly, text_engine.as_mut());
                if new_hover != st.hover {
                    st.hover = new_hover;
                    need_full_redraw = true;
                }
            }
        }

        // Refresh live pause status before answering socket commands so STATUS is always current!
        // Not during a rubber band over a still wallpaper: asking every window costs more than the frame.
        let band_only = need_lasso_redraw && !need_full_redraw && matches!(live_scene, LiveScene::Off);
        if !band_only {
            pause_reason = detect_pause_reason(
                &conn,
                root,
                win,
                &atoms,
                scr_w as i32,
                scr_h as i32,
                st.cfg.pause_on_covered,
                st.cfg.pause_on_battery,
            );
            let pre_paused = pause_reason.is_some();
            if pre_paused != live_paused {
                live_paused = pre_paused;
                if let Some(ref mut g) = mpv_guard {
                    g.set_paused(live_paused);
                }
            }
        }

        // Socket commands
        let mut quit_after = false;
        if let Some(ref mut srv) = server {
            let _ = srv.poll_once(|line, _peer| {
                let trimmed = line.trim();
                if let Some(r) = cli::serve_hook(
                    trimmed,
                    &keys,
                    || keys.effective(&config::read(&config_path())),
                    |k, v| {
                        let mut root_map = config::read(&config_path());
                        config::set_in(&mut root_map, k, v);
                        config::atomic_write_json(&config_path(), &root_map)
                            .map_err(|e| e.to_string())?;
                        cfg_changed = true;
                        Ok(())
                    },
                    || {
                        let items_json = st.status_items_json(text_engine.as_mut());
                        let mut m = Map::new();
                        m.insert("items".into(), items_json);
                        m.insert("item_count".into(), json!(st.items.len()));
                        let mut sel_vec: Vec<String> = st.selected.iter().cloned().collect();
                        sel_vec.sort();
                        m.insert("selected".into(), json!(sel_vec));
                        m.insert("current".into(), json!(st.current));
                        m.insert("icons_shown".into(), json!(st.cfg.show_icons));
                        m.insert("show_icons".into(), json!(st.cfg.show_icons));
                        m.insert("icon_size".into(), json!(st.cfg.icon_size));
                        m.insert(
                            "grid".into(),
                            json!({
                                "cols": st.layout.cols,
                                "rows": st.layout.rows,
                                "cell": [st.cw, st.ch],
                                "key": st.layout.key,
                                "area": [st.area.x, st.area.y, st.area.w, st.area.h],
                            }),
                        );
                        m.insert("scale".into(), json!(scale));
                        m.insert("editing".into(), json!(st.rename.is_some()));
                        m.insert("auto_arrange".into(), json!(st.cfg.auto_arrange));
                        m.insert("align_to_grid".into(), json!(st.cfg.align_to_grid));
                        m.insert("sort".into(), json!([st.cfg.sort_by, st.cfg.sort_desc]));
                        m.insert(
                            "wallpaper".into(),
                            json!({
                                "mode": st.cfg.wp_mode,
                                "mode_in_force": st.cfg.effective_wp_mode(),
                                "style": st.cfg.wp_style,
                                "image": st.cfg.wp_image,
                                "shown": st.effective_wallpaper_image(),
                                "color": st.cfg.wp_color_hex,
                                "loaded": wp_loaded,
                            }),
                        );
                        m.insert("wallpaper_image".into(), json!(st.cfg.wp_image));
                        m.insert("wallpaper_hue_shift".into(), json!(st.cfg.hue_shift));
                        m.insert("live_mode".into(), json!(live_scene.label()));
                        m.insert("live_fps".into(), json!(st.cfg.live_fps));
                        m.insert("live_paused".into(), json!(live_paused));
                        m.insert("pause_reason".into(), json!(pause_reason));
                        m.insert("pause_on_covered".into(), json!(st.cfg.pause_on_covered));
                        m.insert("thumbnails".into(), json!(st.cfg.thumbnails));
                        m.insert("drop_text".into(), json!(st.cfg.drop_text));
                        m.insert("live_frames".into(), json!(live_frames));
                        m.insert("last_live_ms".into(), json!(last_live_ms));
                        m.insert(
                            "mpv_running".into(),
                            json!(mpv_guard.as_mut().map(|g| g.is_alive()).unwrap_or(false)),
                        );
                        m.insert(
                            "mpv_paused".into(),
                            json!(mpv_guard.as_ref().map(|g| g.is_paused()).unwrap_or(false)),
                        );
                        m.insert("mpv_error".into(), json!(mpv_error));
                        m.insert("hue_paused".into(), json!(live_paused));
                        m.insert("hue_frames".into(), json!(hue_frames));
                        m.insert("last_hue_ms".into(), json!(last_hue_ms));
                        m.insert(
                            "memory".into(),
                            json!({
                                "surface_bytes": surface.pixels().len(),
                                "tile_cache_bytes": clean_tiles.heap_bytes(),
                                "hue_cache_bytes": hue_cache.as_ref().map_or(0, HueBboxCache::heap_bytes),
                                "parked": idle_park.is_parked(),
                                "parks": idle_park.parks(),
                                "park_after_ms": park_after.map(|d| d.as_millis() as u64),
                            }),
                        );
                        m.insert("socket".into(), json!(sock.to_string_lossy()));
                        m.insert("window".into(), json!(win));
                        m
                    },
                ) {
                    return Some(r);
                }

                let mut parts = trimmed.splitn(2, ' ');
                let cmd = parts.next().unwrap_or("");
                let arg = parts.next().unwrap_or("").trim();
                match cmd {
                    "PING" | "ping" => Some("PONG".into()),
                    "QUIT" | "quit" => {
                        let _force = arg == "force" || arg == "--force";
                        quit_after = true;
                        Some("ok".into())
                    }
                    "restart" => {
                        let _force = arg == "force" || arg == "--force";
                        restart_after = true;
                        quit_after = true;
                        Some("ok".into())
                    }
                    "import" => {
                        let xfce_dir = xfce_desktop_dir();
                        let imported = layout::import_xfdesktop_from_dir(
                            &xfce_dir,
                            &st.cfg.desktop_dir,
                            &paths::home_dir(),
                            Some(scr_w),
                            Some(scr_h),
                        );
                        if imported.is_empty() {
                            Some("error: no xfdesktop icon layout found".into())
                        } else {
                            st.snapshot("Before xfdesktop import", None);
                            let mut count = 0usize;
                            let live_set: HashSet<String> =
                                st.layout.live.iter().cloned().collect();
                            for (id, (gx, gy)) in imported {
                                if live_set.contains(&id) {
                                    let (cx, cy) = st.layout.clamp(gx, gy);
                                    st.layout.set_pos(&id, cx, cy);
                                    count += 1;
                                }
                            }
                            let _ = st.store.save(&st.layout);
                            need_full_redraw = true;
                            Some(format!("ok: imported {count} icons"))
                        }
                    }
                    "reload" => {
                        cfg_changed = true;
                        need_rescan = true;
                        Some("ok".into())
                    }
                    "refresh" => {
                        icon_loader.clear();
                        need_wp_reload = true;
                        need_rescan = true;
                        Some("ok".into())
                    }
                    "personalize" => {
                        if !test_mode && !paths::in_automation() {
                            let _ = paths::spawn_reaped(
                                paths::self_command(APP)
                                    .arg("--personalize")
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null()),
                            );
                        }
                        Some("ok".into())
                    }
                    "icons" => {
                        st.cfg.show_icons = match arg {
                            "on" => true,
                            "off" => false,
                            _ => !st.cfg.show_icons,
                        };
                        persist_config_key("show_icons", json!(st.cfg.show_icons));
                        need_full_redraw = true;
                        Some(if st.cfg.show_icons {
                            "shown".into()
                        } else {
                            "hidden".into()
                        })
                    }
                    "arrange" => {
                        let by = if arg.is_empty() { None } else { Some(arg) };
                        if let Some(b) = by {
                            if !matches!(b, "name" | "size" | "type" | "date") {
                                return Some("error: name, size, type or date".into());
                            }
                        }
                        st.arrange(by, by.map(|_| false));
                        need_full_redraw = true;
                        Some("ok".into())
                    }
                    "select" => {
                        if let Ok(names) = serde_json::from_str::<Vec<String>>(arg) {
                            st.selected.clear();
                            for n in &names {
                                if st.by_id.contains_key(n) {
                                    st.selected.insert(n.clone());
                                }
                            }
                            if let Some(first) = names.first().filter(|n| st.by_id.contains_key(*n)) {
                                st.current = Some(first.clone());
                                st.anchor = Some(first.clone());
                            }
                            need_full_redraw = true;
                            Some("ok".into())
                        } else {
                            Some("error: bad arguments".into())
                        }
                    }
                    "nextbg" => {
                        if st.cfg.effective_wp_mode() == "slideshow" && st.slideshow.advance() {
                            need_wp_reload = true;
                            Some("ok".into())
                        } else {
                            Some("error: no slideshow running".into())
                        }
                    }
                    "wallpaper" => {
                        if arg.starts_with('{') {
                            if let Ok(v) = serde_json::from_str::<Value>(arg) {
                                if let Some(img) = v.get("image").and_then(Value::as_str) {
                                    st.cfg.wp_image = img.to_string();
                                    st.cfg.wp_mode = if img.is_empty() {
                                        "color".into()
                                    } else {
                                        "picture".into()
                                    };
                                    persist_config_key("wallpaper.image", json!(img));
                                    persist_config_key("wallpaper.mode", json!(st.cfg.wp_mode));
                                }
                                if let Some(stl) = v.get("style").and_then(Value::as_str) {
                                    if !stl.is_empty() {
                                        st.cfg.wp_style = stl.to_string();
                                        persist_config_key("wallpaper.style", json!(stl));
                                    }
                                }
                                if let Some(col) = v.get("color").and_then(Value::as_str) {
                                    if !col.is_empty() {
                                        st.cfg.wp_color = parse_hex_rgb(col);
                                        st.cfg.wp_color_hex = col.to_string();
                                        persist_config_key("wallpaper.color", json!(col));
                                    }
                                }
                                need_wp_reload = true;
                                Some("ok".into())
                            } else {
                                Some("error: bad arguments".into())
                            }
                        } else {
                            let mut wp_parts = arg.split_whitespace();
                            if let Some(img) = wp_parts.next() {
                                st.cfg.wp_image = img.to_string();
                                st.cfg.wp_mode = "picture".into();
                                if let Some(stl) = wp_parts.next() {
                                    st.cfg.wp_style = stl.to_string();
                                }
                                need_wp_reload = true;
                                Some("ok".into())
                            } else {
                                Some("error: missing wallpaper path".into())
                            }
                        }
                    }
                    "hue-bench" => {
                        if hue_cache.is_none() {
                            clean_tiles.restore_dirty(&mut surface);
                            clean_tiles.clear();
                            hue_cache = HueBboxCache::extract_from_bgra(surface.pixels(), scr_w, scr_h);
                        }
                        let t0 = Instant::now();
                        let mut compute_ms = 0.0;
                        if let Some(ref hc) = hue_cache {
                            hue_deg = (hue_deg + 15.0) % 360.0;
                            surface.clear(st.cfg.wp_color);
                            hc.apply_hue_to_bgra(surface.pixels_mut(), scr_w, hue_deg);
                            compute_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                            draw_desktop_overlay(
                                &mut surface,
                                &mut st,
                                &mut text_engine,
                                &mut icon_loader,
                                shell_text_mode,
                            );
                            let _ = surface.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        }
                        let dt = t0.elapsed().as_secs_f64() * 1000.0;
                        last_hue_ms = (dt * 100.0).round() / 100.0;
                        hue_frames += 1;
                        let bbox_px = hue_cache.as_ref().map(|h| h.w * h.h).unwrap_or(0);
                        Some(
                            json!({
                                "ok": true,
                                "frame_ms": last_hue_ms,
                                "compute_ms": compute_ms,
                                "bbox_pixels": bbox_px,
                                "full_pixels": scr_w * scr_h,
                            })
                            .to_string(),
                        )
                    }
                    "live-bench" => {
                        let scene_name = if arg.is_empty() { "aurora-silk" } else { arg };
                        let t0 = Instant::now();
                        live_phase += 0.12;
                        match scene_name {
                            "starfield" => starfield_engine.render_bgra(
                                surface.pixels_mut(),
                                scr_w,
                                scr_h,
                                live_phase,
                            ),
                            _ => aurora_engine.render_bgra(
                                surface.pixels_mut(),
                                scr_w,
                                scr_h,
                                live_phase,
                            ),
                        }
                        let compute_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                        draw_desktop_overlay(
                            &mut surface,
                            &mut st,
                            &mut text_engine,
                            &mut icon_loader,
                            shell_text_mode,
                        );
                        let _ = surface.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                        let dt = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                        last_live_ms = dt;
                        live_frames += 1;
                        Some(
                            json!({
                                "ok": true,
                                "scene": scene_name,
                                "frame_ms": dt,
                                "compute_ms": compute_ms,
                                "width": scr_w,
                                "height": scr_h,
                            })
                            .to_string(),
                        )
                    }
                    "menu-shot" if test_mode => {
                        let mut mp = arg.splitn(2, ' ');
                        let kind = mp.next().unwrap_or("empty");
                        if let Some(out) = mp.next().map(str::trim).filter(|s| !s.is_empty()) {
                            let has_clip = clipboard
                                .as_ref()
                                .map(|cm| cm.has_owner(&conn, win))
                                .unwrap_or(false);
                            let light_menu = theme::current_theme().apps_mode == ThemeMode::Light;
                            let m = if let Some(want_id) = kind.strip_prefix("item:") {
                                if let Some(&idx) = st.by_id.get(want_id) {
                                    build_desktop_item_menu_opts(&st, &st.items[idx], has_clip, light_menu, false)
                                } else if let Some(it) = st.items.iter().find(|i| !i.is_special) {
                                    build_desktop_item_menu_opts(&st, it, has_clip, light_menu, false)
                                } else {
                                    build_desktop_empty_menu(&st, has_clip, &live_scene)
                                }
                            } else if kind == "item" && !st.items.is_empty() {
                                let target = st
                                    .items
                                    .iter()
                                    .find(|i| !i.is_special)
                                    .unwrap_or(&st.items[0]);
                                build_desktop_item_menu_opts(&st, target, has_clip, light_menu, false)
                            } else {
                                build_desktop_empty_menu(&st, has_clip, &live_scene)
                            };
                            if let Some(ref mut eng) = text_engine {
                                eng.set_mode(shell_text_mode);
                                match context_menu::save_menu_png_themed(
                                    &conn,
                                    eng,
                                    &mut icon_loader,
                                    &m,
                                    None,
                                    scale,
                                    Some(light_menu),
                                    Path::new(out),
                                ) {
                                    Ok(()) => Some("ok".into()),
                                    Err(e) => Some(format!("error: {e}")),
                                }
                            } else {
                                Some("error: no text engine".into())
                            }
                        } else {
                            Some("error: missing path".into())
                        }
                    }
                    "shot" if test_mode => {
                        if !arg.is_empty() {
                            match save_surface_png(&surface, Path::new(arg)) {
                                Ok(()) => Some("ok".into()),
                                Err(e) => Some(format!("error: {e}")),
                            }
                        } else {
                            Some("error: missing path".into())
                        }
                    }
                    _ => Some("error: unknown command".into()),
                }
            });
        }

        if quit_after {
            break;
        }

        // Inotify watches (config, theme/fonts, taskbar geometry, Desktop & Trash dirs)
        if let Some(ref mut w) = watcher {
            let changed = w.drain_changes();
            if !changed.is_empty() {
                cfg_changed = true;
                need_rescan = true;
                let new_mode = match theme::font_smoothing() {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                };
                if new_mode != shell_text_mode {
                    shell_text_mode = new_mode;
                    if let Some(ref mut eng) = text_engine {
                        eng.set_mode(new_mode);
                    }
                }
            }
        }
        if let Some(ref dw) = desk_dir_watch {
            if dw.drain_any() {
                need_rescan = true;
            }
        }

        if cfg_changed {
            let old_img = st.cfg.wp_image.clone();
            let old_style = st.cfg.wp_style.clone();
            let old_col = st.cfg.wp_color;
            let old_mode = st.cfg.wp_mode.clone();
            let old_hue = st.cfg.hue_shift.clone();
            let old_live = live_scene.clone();
            let old_icon_sz = st.cfg.icon_size;
            st.cfg = load_config();
            if st.cfg.effective_wp_mode() == "slideshow" {
                st.slideshow.configure(
                    &st.cfg.slide_folder,
                    st.cfg.slide_interval_min,
                    st.cfg.slide_shuffle,
                );
            }
            if st.cfg.icon_size != old_icon_sz {
                st.snapshot("Before icon size change", None);
            }
            if st.apply_geometry(&conn, screen_num, scr_w, scr_h) {
                st.label_cache.clear();
            }
            st.label_cache.clear();
            live_scene = LiveScene::parse(&st.cfg.live_mode, &st.cfg.hue_shift);
            if st.cfg.wp_image != old_img
                || st.cfg.wp_style != old_style
                || st.cfg.wp_color != old_col
                || st.cfg.wp_mode != old_mode
            {
                need_wp_reload = true;
            }
            if live_scene != old_live {
                let keep_mpv = match (&live_scene, &mpv_guard) {
                    (LiveScene::Video(p), Some(g)) => g.video_path() == p.as_path(),
                    _ => false,
                };
                if !keep_mpv {
                    mpv_guard = None;
                    mpv_error.clear();
                }
                match &live_scene {
                    LiveScene::Video(vpath) => {
                        if mpv_guard.is_none() {
                            match MpvWallpaperGuard::spawn(win, vpath, &paths::runtime_dir()) {
                                Ok(mut g) => {
                                    g.set_paused(live_paused);
                                    mpv_guard = Some(g);
                                }
                                Err(e) => mpv_error = e,
                            }
                        }
                    }
                    LiveScene::HueShift => {
                        if hue_cache.is_none() {
                            hue_cache =
                                HueBboxCache::extract_from_bgra(surface.pixels(), scr_w, scr_h);
                        }
                    }
                    LiveScene::Off => {
                        hue_cache = None;
                        need_wp_reload = true;
                    }
                    LiveScene::AuroraSilk | LiveScene::Starfield => {
                        hue_cache = None;
                    }
                }
            } else if st.cfg.hue_shift != old_hue {
                if st.cfg.hue_shift == "off" && st.cfg.live_mode == "off" {
                    hue_cache = None;
                    need_wp_reload = true;
                } else if hue_cache.is_none() {
                    hue_cache = HueBboxCache::extract_from_bgra(surface.pixels(), scr_w, scr_h);
                }
            }
            need_full_redraw = true;
        }

        if st.cfg.effective_wp_mode() == "slideshow" && st.slideshow.tick() {
            need_wp_reload = true;
        }

        if need_rescan {
            st.rescan();
            need_full_redraw = true;
        }

        if need_wp_reload {
            clean_tiles.clear();
            let img = st.effective_wallpaper_image();
            wp_loaded = render_wallpaper_into_surface(
                &mut surface,
                st.cfg.effective_wp_mode(),
                &img,
                &st.cfg.wp_style,
                st.cfg.wp_color,
            )
            .unwrap_or(false);
            hue_cache = if matches!(live_scene, LiveScene::HueShift) {
                HueBboxCache::extract_from_bgra(surface.pixels(), scr_w, scr_h)
            } else {
                None
            };
            trim_pending = true;
            need_full_redraw = true;
        }

        // Re-check coverage + Game Mode + LockWatch + battery auto-pause contract!
        if !band_only {
            pause_reason = detect_pause_reason(
                &conn,
                root,
                win,
                &atoms,
                scr_w as i32,
                scr_h as i32,
                st.cfg.pause_on_covered,
                st.cfg.pause_on_battery,
            );
            let next_paused = pause_reason.is_some();
            if next_paused != live_paused {
                live_paused = next_paused;
                if let Some(ref mut g) = mpv_guard {
                    g.set_paused(live_paused);
                }
            }
        }

        // Only the rubber band moved: repaint what it changed. Moving wallpapers draw every frame whole.
        if need_lasso_redraw
            && (need_full_redraw
                || !matches!(live_scene, LiveScene::Off)
                || !lasso_layer.advance(
                    &mut surface,
                    &mut st,
                    &mut text_engine,
                    &mut icon_loader,
                    shell_text_mode,
                    &mut clean_tiles,
                ))
        {
            need_full_redraw = true;
        }
        if !need_full_redraw && need_lasso_redraw {
            present_dirty(&conn, &surface, win, gc, depth, lasso_layer.dirty());
        }

        let drag_active = drag_pause_until.is_some_and(|until| Instant::now() < until);
        if !drag_active {
            drag_pause_until = None;
        }

        // Throttled auto-pause recheck (at most once per 350 ms, deferred while actively dragging
        // so synchronous X11 queries never stall 160 Hz window drags!)
        if need_pause_recheck && !drag_active && last_pause_check.elapsed() >= Duration::from_millis(350) {
            need_pause_recheck = false;
            last_pause_check = Instant::now();
            pause_reason = detect_pause_reason(
                &conn,
                root,
                win,
                &atoms,
                scr_w as i32,
                scr_h as i32,
                st.cfg.pause_on_covered,
                st.cfg.pause_on_battery,
            );
            live_paused = pause_reason.is_some();
            if let Some(ref mut g) = mpv_guard {
                g.set_paused(live_paused);
            }
        }

        let mut presented_this_iter = false;

        // Procedural Live Wallpaper tick (`aurora-silk` / `starfield`) — keeps animating smoothly
        // even during window drags (capped to <= 60 FPS during active drag + partial-rect Expose blits!)
        if matches!(live_scene, LiveScene::AuroraSilk | LiveScene::Starfield) && !live_paused {
            let base_fps = st.cfg.live_fps.clamp(1, 240) as u64;
            let fps = if drag_active { base_fps.min(60) } else { base_fps };
            let frame_interval = Duration::from_micros(1_000_000 / fps);
            if last_live_tick.elapsed() >= frame_interval || need_full_redraw {
                let dt_s = last_live_tick.elapsed().as_secs_f32().min(0.25);
                last_live_tick = Instant::now();
                live_phase = (live_phase + dt_s * 0.45) % 1000.0;
                let t0 = Instant::now();
                sparse_overlay.ensure_built(
                    &mut surface,
                    &mut st,
                    &mut text_engine,
                    &mut icon_loader,
                    shell_text_mode,
                );
                match live_scene {
                    LiveScene::AuroraSilk => {
                        aurora_engine.render_bgra(surface.pixels_mut(), scr_w, scr_h, live_phase);
                    }
                    LiveScene::Starfield => {
                        starfield_engine.render_bgra(surface.pixels_mut(), scr_w, scr_h, live_phase);
                    }
                    _ => {}
                }
                sparse_overlay.composite_into(surface.pixels_mut());
                draw_desktop_dynamic_overlay(
                    &mut surface,
                    &mut st,
                    &mut text_engine,
                    &mut icon_loader,
                    shell_text_mode,
                    true,
                );
                let _ = surface.present(&conn, win, gc, depth);
                let _ = conn.flush();
                last_live_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                live_frames += 1;
                need_full_redraw = false;
                presented_this_iter = true;
            }
        } else {
            sparse_overlay.clear_ram();
        }

        // R18 Slow Ambient Hue-Shift tick
        if matches!(live_scene, LiveScene::HueShift) {
            let mode_key = if st.cfg.hue_shift == "off" {
                "slow"
            } else {
                st.cfg.hue_shift.as_str()
            };
            if let Some((interval, step_deg)) = hue_interval_and_step(mode_key) {
                if !live_paused && last_hue_tick.elapsed() >= interval {
                    last_hue_tick = Instant::now();
                    if hue_cache.is_none() {
                        hue_cache = HueBboxCache::extract_from_bgra(surface.pixels(), scr_w, scr_h);
                    }
                    if let Some(ref hc) = hue_cache {
                        let t0 = Instant::now();
                        hue_deg = (hue_deg + step_deg) % 360.0;
                        surface.clear(st.cfg.wp_color);
                        hc.apply_hue_to_bgra(surface.pixels_mut(), scr_w, hue_deg);
                        draw_desktop_overlay(
                            &mut surface,
                            &mut st,
                            &mut text_engine,
                            &mut icon_loader,
                            shell_text_mode,
                        );
                        let _ = surface.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                        last_hue_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                        last_live_ms = last_hue_ms;
                        hue_frames += 1;
                        live_frames += 1;
                        need_full_redraw = false;
                    }
                }
            }
        }

        if need_full_redraw {
            if !need_wp_reload {
                let img = st.effective_wallpaper_image();
                match live_scene {
                    LiveScene::AuroraSilk => {
                        clean_tiles.clear();
                        aurora_engine.render_bgra(surface.pixels_mut(), scr_w, scr_h, live_phase);
                    }
                    LiveScene::Starfield => {
                        clean_tiles.clear();
                        starfield_engine.render_bgra(surface.pixels_mut(), scr_w, scr_h, live_phase);
                    }
                    LiveScene::HueShift => {
                        clean_tiles.clear();
                        if let Some(ref hc) = hue_cache {
                            surface.clear(st.cfg.wp_color);
                            hc.apply_hue_to_bgra(surface.pixels_mut(), scr_w, hue_deg);
                        } else {
                            let _ = render_wallpaper_into_surface(
                                &mut surface,
                                st.cfg.effective_wp_mode(),
                                &img,
                                &st.cfg.wp_style,
                                st.cfg.wp_color,
                            );
                        }
                    }
                    LiveScene::Off => {
                        clean_tiles.restore_dirty(&mut surface);
                    }
                    LiveScene::Video(_) => {
                        clean_tiles.restore_dirty(&mut surface);
                    }
                }
            }
            if matches!(live_scene, LiveScene::Off | LiveScene::Video(_)) {
                clean_tiles.mark_overlay_regions(&surface, &mut st, &mut text_engine);
                // Tiles an old rubber band or a moved icon left behind: give them back.
                if st.lasso.is_none() && clean_tiles.retain_dirty() >= TRIM_AFTER_FREED {
                    trim_pending = true;
                }
            }
            // The band goes on last, over a desktop the following frames can restore.
            let band = st.lasso.take();
            draw_desktop_overlay(
                &mut surface,
                &mut st,
                &mut text_engine,
                &mut icon_loader,
                shell_text_mode,
            );
            st.lasso = band;
            lasso_layer.restart(&mut surface, &st, matches!(live_scene, LiveScene::Off));
            let _ = surface.present(&conn, win, gc, depth);
            let _ = conn.flush();
            presented_this_iter = true;
        }
        if !presented_this_iter {
            if let Some((ex0, ey0, ex1, ey1)) = expose_bbox {
                let _ = surface.present_rect(&conn, win, gc, depth, ex0, ey0, ex1 - ex0, ey1 - ey0);
                let _ = conn.flush();
            }
        }

        // Strict 0.00% CPU contract: infinite poll(-1) whenever paused or static!
        let mut timeout_ms = if live_paused {
            if need_pause_recheck { 120 } else { -1 }
        } else {
            match live_scene {
                LiveScene::AuroraSilk | LiveScene::Starfield => {
                    let base_fps = st.cfg.live_fps.clamp(1, 240) as u64;
                    let fps = if drag_active { base_fps.min(60) } else { base_fps };
                    let interval = Duration::from_micros(1_000_000 / fps);
                    let rem = interval.saturating_sub(last_live_tick.elapsed());
                    (rem.as_millis() as i32).clamp(1, 1000)
                }
                LiveScene::HueShift => {
                    let mode_key = if st.cfg.hue_shift == "off" {
                        "slow"
                    } else {
                        st.cfg.hue_shift.as_str()
                    };
                    hue_interval_and_step(mode_key)
                        .map(|(d, _)| d.as_millis() as i32)
                        .unwrap_or(-1)
                }
                LiveScene::Off | LiveScene::Video(_) => {
                    if let Some(until) = drag_pause_until {
                        (until.saturating_duration_since(Instant::now()).as_millis() as i32).clamp(16, 200)
                    } else if need_pause_recheck {
                        120
                    } else {
                        -1
                    }
                }
            }
        };
        if let Some((_, fire_at)) = st.pending_slow_rename {
            let rem = fire_at.saturating_duration_since(Instant::now()).as_millis() as i32;
            timeout_ms = if timeout_ms < 0 {
                rem.max(10)
            } else {
                timeout_ms.min(rem.max(10))
            };
        }

        // Never block in poll if an async folder preview / video thumbnail just finished,
        // and cap poll timeout to 100 ms while background thumbnail workers are in flight.
        if crate::icons::video_thumb_generation() != last_seen_thumb_gen {
            continue;
        }
        if crate::icons::has_pending_thumb_work() {
            timeout_ms = if timeout_ms < 0 {
                100
            } else {
                timeout_ms.min(100)
            };
        }

        // Never block in poll(xfd) if synchronous X11 replies already buffered events in x11rb!
        while let Ok(Some(ev)) = conn.poll_for_event() {
            deferred_events.push(ev);
        }
        if !deferred_events.is_empty() {
            continue;
        }

        let mut pfds = [
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sfd,
                events: if sfd >= 0 { libc::POLLIN } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: ifd,
                events: if ifd >= 0 { libc::POLLIN } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: dfd,
                events: if dfd >= 0 { libc::POLLIN } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: wfd,
                events: if wfd >= 0 { libc::POLLIN } else { 0 },
                revents: 0,
            },
        ];
        if std::mem::take(&mut trim_pending) {
            shm_surface::trim_heap();
        }
        // A still desktop waits `park_after` first: if nothing comes, its frame moves into an X
        // pixmap and the 4K backbuffer goes back to the OS until something needs drawing.
        let park_wait = match park_after {
            Some(d) if timeout_ms < 0 && matches!(live_scene, LiveScene::Off) && surface.is_allocated() => {
                Some(d.as_millis().min(i32::MAX as u128) as i32)
            }
            _ => None,
        };
        let ready = unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, park_wait.unwrap_or(timeout_ms))
        };
        if park_wait.is_some() && ready == 0 && idle_park.park(&conn, win, gc, depth, &mut surface) {
            loop {
                for p in pfds.iter_mut() {
                    p.revents = 0;
                }
                let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
                if n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    break;
                }
                if STOP_REQUESTED.load(Ordering::Relaxed) || pfds[1..].iter().any(|p| p.revents != 0) {
                    break;
                }
                if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    break;
                }
                let mut dropped = false;
                loop {
                    match conn.poll_for_event() {
                        Ok(Some(ev)) => {
                            if parked_noop_event(&ev, win, root, atoms.net_workarea, drag_ghost.window()) {
                                dropped = true;
                            } else {
                                deferred_events.push(ev);
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            STOP_REQUESTED.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
                // Window stacking changed under a parked desktop: re-check the pause state later.
                need_pause_recheck |= dropped;
                if !deferred_events.is_empty() || STOP_REQUESTED.load(Ordering::Relaxed) {
                    break;
                }
            }
            if !idle_park.unpark(&conn, win, &mut surface) {
                repaint_after_unpark = true;
            }
        }
    }

    let _ = st.store.save(&st.layout);
    if let Some(ref mut src) = xdnd_source {
        if src.is_active() {
            src.cancel(&conn, win);
        }
    }
    drag_ghost.destroy(&conn);
    drop(mpv_guard);
    cursors.release(&conn);
    surface.release(&conn);
    let _ = conn.destroy_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.flush();
    drop(server);
    drop(lock);

    wait_bg_file_jobs(Duration::from_secs(10));
    if restart_after {
        use std::os::unix::process::CommandExt;
        let flag = if standalone { "--standalone" } else { "--daemon" };
        // By applet name, never by the raw executable: `exec` keeps the pid, so the multi-call
        // binary could not recognise its own applet from the inherited environment.
        let err = paths::self_command(APP).arg(flag).exec();
        eprintln!("{APP}: restart exec failed: {err}");
        return 1;
    }
    0
}

fn xfce_desktop_dir() -> PathBuf {
    if let Ok(ov) = env::var("NFUA_XFDESKTOP_DIR") {
        if !ov.is_empty() {
            return PathBuf::from(ov);
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("xfce4")
        .join("desktop")
}

/// Resolve XDG `TEMPLATES` dir (`~/.config/user-dirs.dirs` `XDG_TEMPLATES_DIR`, fallback `~/Templates`).
pub(crate) fn templates_dir() -> Option<PathBuf> {
    let home = paths::home_dir();
    let mut cand = home.join("Templates");
    let ud = paths::xdg_base(XdgKind::Config).join("user-dirs.dirs");
    if let Ok(raw) = fs::read_to_string(&ud) {
        for line in raw.lines() {
            let s = line.trim();
            if let Some(rest) = s.strip_prefix("XDG_TEMPLATES_DIR=") {
                let v = rest.trim().trim_matches('"');
                if !v.is_empty() {
                    let expanded = if let Some(rel) = v.strip_prefix("$HOME/") {
                        home.join(rel)
                    } else if v == "$HOME" {
                        home.clone()
                    } else {
                        PathBuf::from(v)
                    };
                    cand = expanded;
                }
            }
        }
    }
    if cand.is_dir() {
        let real_c = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
        let real_h = fs::canonicalize(&home).unwrap_or(home);
        if real_c != real_h {
            return Some(cand);
        }
    }
    None
}

pub(crate) fn list_template_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    files.sort_by(|a, b| {
        let an = a.file_name().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
        let bn = b.file_name().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
        an.cmp(&bn)
    });
    files.truncate(20);
    files
}

fn sanitize_shortcut_filename(raw: &str) -> String {
    let mut s: String = raw
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
                || c.is_control()
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    s = s.trim_matches(|c| c == '.' || c == ' ' || c == '_').to_string();
    if s.is_empty() {
        "Shortcut".to_string()
    } else {
        s.chars().take(80).collect()
    }
}

pub(crate) fn suggest_shortcut_name(target_raw: &str) -> String {
    let t = target_raw.trim().trim_matches('"');
    if let Some((_, rest)) = t.split_once("://") {
        let host = rest.trim_end_matches('/').split('/').next().unwrap_or("Link");
        return sanitize_shortcut_filename(host);
    }
    let expanded = expand_tilde_path(t);
    let base = expanded
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Shortcut");
    sanitize_shortcut_filename(base)
}

pub(crate) fn expand_tilde_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        paths::home_dir()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        paths::home_dir().join(rest)
    } else {
        PathBuf::from(trimmed)
    }
}

/// Expand `~` and resolve canonical absolute path for `--set-wallpaper FILE`.
pub(crate) fn expand_wallpaper_path(raw: &str) -> String {
    let p = expand_tilde_path(raw);
    let abs = if p.is_absolute() {
        p
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(&p))
            .unwrap_or(p)
    };
    fs::canonicalize(&abs)
        .unwrap_or(abs)
        .to_string_lossy()
        .into_owned()
}

/// Create a `.desktop` shortcut launcher on `desktop_dir` for a target URL or local file/folder path.
pub(crate) fn create_desktop_shortcut(
    desktop_dir: &Path,
    target_raw: &str,
    name_override: Option<&str>,
) -> Result<PathBuf, String> {
    let target = target_raw.trim().trim_matches('"');
    if target.is_empty() {
        return Err("empty target".into());
    }
    let display_name = name_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| suggest_shortcut_name(target));
    let fname_stem = sanitize_shortcut_filename(&display_name);
    let dest = unique_path(desktop_dir, &format!("{fname_stem}.desktop"));

    let is_url = target.contains("://") && !target.starts_with("file://");
    let content = if is_url {
        format!(
            "[Desktop Entry]\nType=Link\nName={display_name}\nURL={target}\nIcon=text-html\n"
        )
    } else {
        let local_str = target.strip_prefix("file://").unwrap_or(target);
        let resolved = expand_tilde_path(local_str);
        let abs = fs::canonicalize(&resolved).unwrap_or(resolved);
        let icon = if abs.is_dir() {
            "folder"
        } else {
            "application-x-executable"
        };
        let url_encoded = abs.to_string_lossy().replace(' ', "%20");
        format!(
            "[Desktop Entry]\nType=Link\nName={display_name}\nURL=file://{url_encoded}\nIcon={icon}\n"
        )
    };

    fs::write(&dest, content).map_err(|e| e.to_string())?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
    }
    Ok(dest)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DesktopCliAction {
    Help,
    Hooks,
    Daemon,
    Standalone,
    Personalize,
    PersonalizeShot(PathBuf),
    Quit { force: bool },
    Restart { force: bool },
    ImportXfdesktop,
    Reload,
    Refresh,
    ToggleIcons,
    Icons(String),
    SetWallpaper { file: String, style: Option<String> },
    Color(String),
    Arrange(String),
    Select(Vec<String>),
    NextBackground,
    Unknown(String),
}

fn parse_desktop_cli(args: &[String]) -> Result<DesktopCliAction, String> {
    let a0 = args.first().map(|s| s.as_str()).unwrap_or("--daemon");
    if a0 == "-h" || a0 == "--help" {
        return Ok(DesktopCliAction::Help);
    }
    if matches!(a0, "--status" | "--get" | "--set" | "--keys") {
        return Ok(DesktopCliAction::Hooks);
    }
    match a0 {
        "--daemon" => Ok(DesktopCliAction::Daemon),
        "--standalone" => Ok(DesktopCliAction::Standalone),
        "--personalize" => Ok(DesktopCliAction::Personalize),
        "--personalize-shot" => {
            let Some(out) = args.get(1) else {
                return Err(format!("{APP}: --personalize-shot requires FILE"));
            };
            Ok(DesktopCliAction::PersonalizeShot(PathBuf::from(out)))
        }
        "--quit" => {
            let force = args.iter().skip(1).any(|a| a == "--force");
            Ok(DesktopCliAction::Quit { force })
        }
        "--restart" => {
            let force = args.iter().skip(1).any(|a| a == "--force");
            Ok(DesktopCliAction::Restart { force })
        }
        "--import-xfdesktop" => Ok(DesktopCliAction::ImportXfdesktop),
        "--reload" => Ok(DesktopCliAction::Reload),
        "--refresh" => Ok(DesktopCliAction::Refresh),
        "--toggle-icons" => Ok(DesktopCliAction::ToggleIcons),
        "--icons" => Ok(DesktopCliAction::Icons(
            args.get(1).cloned().unwrap_or_else(|| "toggle".into()),
        )),
        "--set-wallpaper" => {
            let Some(file) = args.get(1) else {
                return Err(format!("{APP}: --set-wallpaper requires FILE"));
            };
            let style = if args.get(2).map(|s| s.as_str()) == Some("--style") {
                match args.get(3) {
                    Some(s) if !s.is_empty() => Some(s.clone()),
                    _ => return Err(format!("{APP}: --style requires a style name")),
                }
            } else {
                None
            };
            Ok(DesktopCliAction::SetWallpaper {
                file: expand_wallpaper_path(file),
                style,
            })
        }
        "--color" => {
            let Some(col) = args.get(1) else {
                return Err(format!("{APP}: --color requires '#rrggbb'"));
            };
            Ok(DesktopCliAction::Color(col.clone()))
        }
        "--arrange" => Ok(DesktopCliAction::Arrange(
            args.get(1).cloned().unwrap_or_default(),
        )),
        "--select" => {
            if args.len() < 2 {
                return Err(format!("{APP}: --select requires at least one ID"));
            }
            Ok(DesktopCliAction::Select(args[1..].to_vec()))
        }
        "--next-background" => Ok(DesktopCliAction::NextBackground),
        other => Ok(DesktopCliAction::Unknown(other.to_string())),
    }
}

fn send_ipc_command(sock: &Path, cmd: &str, timeout: Duration, print_reply: bool) -> i32 {
    match ipc::ask(sock, cmd, timeout) {
        ipc::AskResult::Reply(r) => {
            if r.starts_with("error:") || r.starts_with("ERR") {
                eprintln!("{APP}: {r}");
                1
            } else {
                if print_reply && !r.is_empty() {
                    println!("{r}");
                }
                0
            }
        }
        ipc::AskResult::NoServer => {
            eprintln!("{APP}: not running");
            1
        }
        ipc::AskResult::NoReply => {
            eprintln!("{APP}: daemon did not reply in time");
            1
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let action = match parse_desktop_cli(&args) {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };

    let keys = key_table();
    let sock = socket_path();

    match action {
        DesktopCliAction::Help => {
            println!(
                "usage: nfua-desktop-rs [--daemon | --standalone | --personalize | --status | --get K | --set K=V | --keys [--json] | --reload | --refresh | --restart [--force] | --import-xfdesktop | --toggle-icons | --icons on|off|toggle | --set-wallpaper FILE [--style S] | --color '#rrggbb' | --arrange [name|size|type|date] | --select ID... | --next-background | --quit [--force]]"
            );
            std::process::exit(0);
        }
        DesktopCliAction::Hooks => {
            let mut out = io::stdout();
            let mut err = io::stderr();
            let rc = cli::run_hooks(
                &args,
                APP,
                &keys,
                Some(&sock),
                &config_path(),
                true,
                || {
                    let mut m = Map::new();
                    m.insert("items".into(), json!([]));
                    m.insert("item_count".into(), json!(0));
                    m.insert("socket".into(), json!(sock.to_string_lossy()));
                    m
                },
                || ipc::lock_pid_at(&lock_path()),
                &mut out,
                &mut err,
            )
            .unwrap_or(2);
            std::process::exit(rc);
        }
        DesktopCliAction::Daemon => std::process::exit(run_daemon(false)),
        DesktopCliAction::Standalone => std::process::exit(run_daemon(true)),
        DesktopCliAction::Personalize => {
            std::process::exit(personalize::run_personalize_standalone(None))
        }
        DesktopCliAction::PersonalizeShot(path) => {
            std::process::exit(personalize::run_personalize_standalone(Some(&path)))
        }
        DesktopCliAction::Quit { force } => {
            let cmd = if force { "quit force" } else { "quit" };
            std::process::exit(send_ipc_command(&sock, cmd, Duration::from_secs(3), false));
        }
        DesktopCliAction::Restart { force } => {
            let cmd = if force { "restart force" } else { "restart" };
            std::process::exit(send_ipc_command(&sock, cmd, Duration::from_secs(4), false));
        }
        DesktopCliAction::ImportXfdesktop => {
            std::process::exit(send_ipc_command(&sock, "import", Duration::from_secs(4), true));
        }
        DesktopCliAction::Reload => {
            std::process::exit(send_ipc_command(&sock, "reload", Duration::from_secs(3), false));
        }
        DesktopCliAction::Refresh => {
            std::process::exit(send_ipc_command(&sock, "refresh", Duration::from_secs(3), false));
        }
        DesktopCliAction::ToggleIcons => {
            std::process::exit(send_ipc_command(
                &sock,
                "icons toggle",
                Duration::from_secs(2),
                true,
            ));
        }
        DesktopCliAction::Icons(arg) => {
            std::process::exit(send_ipc_command(
                &sock,
                &format!("icons {arg}"),
                Duration::from_secs(2),
                true,
            ));
        }
        DesktopCliAction::SetWallpaper { file, style } => {
            let mut obj = Map::new();
            obj.insert("image".into(), json!(file));
            if let Some(s) = style {
                obj.insert("style".into(), json!(s));
            }
            let payload = Value::Object(obj).to_string();
            std::process::exit(send_ipc_command(
                &sock,
                &format!("wallpaper {payload}"),
                Duration::from_secs(4),
                false,
            ));
        }
        DesktopCliAction::Color(col) => {
            let payload = json!({"image": "", "color": col}).to_string();
            std::process::exit(send_ipc_command(
                &sock,
                &format!("wallpaper {payload}"),
                Duration::from_secs(4),
                false,
            ));
        }
        DesktopCliAction::Arrange(by) => {
            let msg = if by.is_empty() {
                "arrange".to_string()
            } else {
                format!("arrange {by}")
            };
            std::process::exit(send_ipc_command(&sock, &msg, Duration::from_secs(3), false));
        }
        DesktopCliAction::Select(ids) => {
            let payload = json!(&ids).to_string();
            std::process::exit(send_ipc_command(
                &sock,
                &format!("select {payload}"),
                Duration::from_secs(3),
                false,
            ));
        }
        DesktopCliAction::NextBackground => {
            std::process::exit(send_ipc_command(&sock, "nextbg", Duration::from_secs(3), false));
        }
        DesktopCliAction::Unknown(other) => {
            eprintln!("{APP}: unknown argument: {other}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn make_test_desktop_state(dir: &Path) -> DesktopState {
        let mut cfg = load_config();
        cfg.desktop_dir = dir.to_path_buf();
        let store = LayoutStore::load(&dir.join("positions.json"));
        let layout = store.layout("test-key", 16, 10);
        DesktopState {
            cfg,
            scale: 2.0,
            area: RectF {
                x: 0.0,
                y: 0.0,
                w: 1920.0,
                h: 1040.0,
            },
            cw: 100.0,
            ch: 100.0,
            icon_top: 8.0,
            items: Vec::new(),
            by_id: HashMap::new(),
            layout,
            store,
            selected: HashSet::new(),
            current: None,
            anchor: None,
            hover: None,
            drop_hot: None,
            kbd_focus: false,
            window_active: true,
            cut_paths: HashSet::new(),
            rename: None,
            lasso: None,
            lasso_base: HashSet::new(),
            drag: None,
            last_click: None,
            pending_slow_rename: None,
            typed: String::new(),
            typed_at: Instant::now(),
            undo_arrange: None,
            undo: DesktopUndoStack::default(),
            menu_custom: menu_order::MenuCustomization::default(),
            arranged_by: None,
            explorer_icons: None,
            folder_style: "classic".into(),
            trash_full: false,
            slideshow: SlideshowState::default(),
            label_cache: HashMap::new(),
            label_scratch: LabelRasterScratch::new(),
        }
    }

    fn top_labels(items: &[MenuItem]) -> Vec<String> {
        items
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => {
                    Some(label.clone())
                }
                MenuItem::Separator => None,
            })
            .collect()
    }

    #[test]
    fn test_desktop_bg_menu_has_undo_redo_arrange_and_gpu_driver_settings() {
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-menu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut st = make_test_desktop_state(&dir);
        let menu = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, true, false);
        let labels = top_labels(&menu);
        for req in [
            "View",
            "Sort by",
            "Refresh",
            "Paste",
            "Paste shortcut",
            "Undo",
            "Redo",
            "Open in Terminal",
            "Arrange this menu...",
            "Graphics Driver Settings",
            "New",
            "Display settings",
            "Personalize",
        ] {
            assert!(
                labels.iter().any(|l| l == req),
                "desktop background menu missing '{req}': {labels:?}"
            );
        }

        // Empty stack -> Undo and Redo MUST be disabled
        for it in &menu {
            if let MenuItem::Action { id, enabled, .. } = it {
                if id == "undo" || id == "redo" {
                    assert!(!enabled, "'{id}' should be disabled when stack is empty");
                }
            }
        }

        // With a Delete action on stack -> "Undo Delete" enabled!
        st.undo.push(DesktopUndoAction::Delete { items: Vec::new() });
        let menu2 = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, false, false);
        let labels2 = top_labels(&menu2);
        assert!(labels2.iter().any(|l| l == "Undo Delete"), "expected 'Undo Delete': {labels2:?}");
        assert!(
            !labels2.iter().any(|l| l == "Graphics Driver Settings"),
            "driver settings entry should be omitted when its tool is absent"
        );
        for it in &menu2 {
            if let MenuItem::Action { id, enabled, .. } = it {
                if id == "undo" {
                    assert!(*enabled, "'undo' should be enabled when undo stack is non-empty");
                }
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desktop_menu_arranger_persistence_reorder_and_hide() {
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-arranger-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("config.json");

        let mut custom = menu_order::MenuCustomization::default();
        custom.set_surface(
            "desktop",
            vec![
                "Personalize".into(),
                "Display settings".into(),
                "---".into(),
                "Refresh".into(),
                "View".into(),
            ],
            vec!["Paste shortcut".into(), "Arrange this menu...".into()],
        );
        custom.save_to(&cfg_file).unwrap();
        assert!(dir.join("menu_order.json").is_file());

        let mut st = make_test_desktop_state(&dir);
        st.menu_custom = menu_order::MenuCustomization::load_from(&cfg_file);

        let arranged = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, true, false);
        let labels = top_labels(&arranged);
        let p_pers = labels.iter().position(|l| l == "Personalize").unwrap();
        let p_disp = labels.iter().position(|l| l == "Display settings").unwrap();
        let p_ref = labels.iter().position(|l| l == "Refresh").unwrap();
        let p_view = labels.iter().position(|l| l == "View").unwrap();
        assert!(
            p_pers < p_disp && p_disp < p_ref && p_ref < p_view,
            "desktop custom order not applied: {labels:?}"
        );
        assert!(!labels.iter().any(|l| l == "Paste shortcut"), "hidden item leaked: {labels:?}");
        assert!(
            !labels.iter().any(|l| l == "Arrange this menu..."),
            "hidden arrange tool leaked without Shift: {labels:?}"
        );

        // Shift+right-click (show_tools = true) MUST reveal "Arrange this menu..."
        let shifted = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, true, true);
        assert!(
            top_labels(&shifted).iter().any(|l| l == "Arrange this menu..."),
            "Shift+right-click failed to show 'Arrange this menu...'"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desktop_menu_icon_parity_and_no_live_wallpaper_clutter() {
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-icons-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let st = make_test_desktop_state(&dir);
        let menu = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, true, false);
        let labels = top_labels(&menu);

        // No raw Live Wallpaper top-level clutter (belongs inside Personalize!)
        assert!(
            !labels.iter().any(|l| l == "Live Wallpaper"),
            "top-level Live Wallpaper clutter should be removed: {labels:?}"
        );

        // Exact icon parity checks
        let mut loader = IconLoader::new();
        let mut saw_terminal = false;
        let mut saw_display = false;
        let mut saw_personalize = false;
        for it in &menu {
            if let MenuItem::Action { id, icon, shortcut, .. } = it {
                match id.as_str() {
                    "refresh" => {
                        assert!(shortcut.is_none(), "Refresh should not display F5 shortcut");
                    }
                    "terminal" => {
                        saw_terminal = true;
                        assert!(
                            icon.is_none(),
                            "Open in Terminal must NOT carry a stray icon, got: {icon:?}"
                        );
                    }
                    "display" => {
                        saw_display = true;
                        let ic = icon.as_deref().expect("Display settings must have an icon");
                        assert!(
                            ic.starts_with("tinted:#"),
                            "Display settings icon must be accent-tinted, got: {ic}"
                        );
                        let pix = loader
                            .load(ic, 32)
                            .expect("Display settings tinted SVG must decode cleanly");
                        let has_colored = pix
                            .rgba
                            .chunks_exact(4)
                            .any(|px| px[3] > 64 && (px[0] > 0 || px[1] > 0 || px[2] > 0));
                        assert!(
                            has_colored,
                            "Display settings icon must have visible accent pixels (not black)"
                        );
                    }
                    "personalize" => {
                        saw_personalize = true;
                        let ic = icon.as_deref().expect("Personalize must have an icon");
                        assert!(
                            ic.starts_with("tinted:#"),
                            "Personalize icon must be accent-tinted, got: {ic}"
                        );
                        let pix = loader
                            .load(ic, 32)
                            .expect("Personalize tinted SVG must decode cleanly");
                        let has_colored = pix
                            .rgba
                            .chunks_exact(4)
                            .any(|px| px[3] > 64 && (px[0] > 0 || px[1] > 0 || px[2] > 0));
                        assert!(
                            has_colored,
                            "Personalize icon must have visible accent pixels (not black)"
                        );
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_terminal && saw_display && saw_personalize);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cli_personalize_flag_and_settings_audit_keys() {
        assert_eq!(
            parse_desktop_cli(&["--personalize".into()]).unwrap(),
            DesktopCliAction::Personalize
        );
        assert_eq!(
            parse_desktop_cli(&["--personalize-shot".into(), "/tmp/p.png".into()]).unwrap(),
            DesktopCliAction::PersonalizeShot(PathBuf::from("/tmp/p.png"))
        );

        let kt = key_table();
        assert!(kt.parse("special.network", &json!(true)).is_ok());
        assert!(kt.parse("wallpaper.pause_on_covered", &json!(false)).is_ok());
        assert!(kt.parse("thumbnails", &json!(false)).is_ok());
        assert!(kt.parse("drop_text", &json!(false)).is_ok());

        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-net-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut cfg = load_config();
        cfg.desktop_dir = dir.clone();
        cfg.special_network = true;
        let items = scan_desktop_items(&cfg);
        assert!(
            items.iter().any(|it| it.id == "::network"),
            "special.network=true must expose ::network desktop item"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desktop_item_menu_desktop_file_and_monochrome_icons() {
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-item-menu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let desk_file = dir.join("Notes App.desktop");
        fs::write(
            &desk_file,
            "[Desktop Entry]\nType=Application\nName=Notes App\nExec=nfua-notepad\nIcon=nfua-notepad\n",
        )
        .unwrap();

        let mut st = make_test_desktop_state(&dir);
        st.rescan();
        let it = st
            .items
            .iter()
            .find(|i| i.id == "Notes App.desktop")
            .expect(".desktop item must be scanned")
            .clone();
        st.selected.clear();
        st.selected.insert(it.id.clone());

        let menu = build_desktop_item_menu_opts(&st, &it, false, false, false);
        let labels = top_labels(&menu);
        for req in [
            "Open",
            "Open with",
            "Quick Look",
            "Edit with Notepad",
            "Actions",
            "Send to",
            "Rating",
            "Cut",
            "Copy",
            "Copy to",
            "Move to",
            "Duplicate",
            "Create link in...",
            "Create shortcut",
            "Delete",
            "Rename",
            "Edit this menu",
            "Arrange this menu...",
            "Copy as path",
            "Properties",
        ] {
            assert!(
                labels.iter().any(|l| l == req),
                ".desktop item menu missing '{req}': {labels:?}"
            );
        }

        // Verify exact shortcut discipline & crisp monochrome icons (NEVER black-on-dark!)
        let mut loader = IconLoader::new();
        for item in &menu {
            if let MenuItem::Action {
                id,
                shortcut,
                icon,
                danger,
                ..
            } = item
            {
                match id.as_str() {
                    "item_open" | "item_cut" | "item_copy" | "item_delete" | "item_rename"
                    | "item_props" | "item_copy_path" => {
                        assert!(
                            shortcut.is_none(),
                            "'{id}' must NOT show noisy shortcut clutter, got {shortcut:?}"
                        );
                    }
                    "item_quick_look" => {
                        assert_eq!(shortcut.as_deref(), Some("Ctrl+Space"));
                    }
                    "item_duplicate" => {
                        assert_eq!(shortcut.as_deref(), Some("Ctrl+D"));
                    }
                    _ => {}
                }
                if id == "item_delete" {
                    assert!(!danger, "Delete must use normal text color, NOT jarring red danger");
                }
                if matches!(
                    id.as_str(),
                    "item_quick_look" | "item_cut" | "item_copy" | "item_delete" | "item_rename"
                        | "item_props"
                ) {
                    let ic = icon.as_deref().unwrap_or("");
                    assert!(
                        ic.starts_with("tinted:#c8c8c8:"),
                        "dark mode monochrome glyph '{id}' must use #c8c8c8 tint, got: {ic}"
                    );
                    let pix = loader.load(ic, 32).expect("glyph SVG must decode cleanly");
                    let has_bright = pix
                        .rgba
                        .chunks_exact(4)
                        .any(|px| px[3] > 64 && px[0] >= 180 && px[1] >= 180 && px[2] >= 180);
                    assert!(
                        has_bright,
                        "dark mode monochrome glyph '{id}' must have crisp light-gray pixels"
                    );
                }
                if id == "item_edit_notepad" {
                    assert_eq!(icon.as_deref(), Some("nfua-notepad"));
                }
            }
        }

        // Light mode glyphs use #444444
        let menu_light = build_desktop_item_menu_opts(&st, &it, false, true, false);
        let cut_ic = menu_light
            .iter()
            .find_map(|m| match m {
                MenuItem::Action { id, icon, .. } if id == "item_cut" => icon.clone(),
                _ => None,
            })
            .unwrap();
        assert!(cut_ic.starts_with("tinted:#444444:"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desktop_item_menu_variants_archive_iso_image_folder_and_specials() {
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-variants-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Projects")).unwrap();
        fs::write(dir.join("pack.tar.gz"), b"fake").unwrap();
        fs::write(dir.join("linux.iso"), b"fake").unwrap();
        fs::write(dir.join("photo.png"), b"fake").unwrap();

        let mut st = make_test_desktop_state(&dir);
        st.cfg.special_pc = true;
        st.cfg.special_trash = true;
        st.cfg.special_home = true;
        st.cfg.special_network = true;
        st.cfg.special_control_panel = true;
        st.rescan();

        // 1. Archive
        let arc = st.items.iter().find(|i| i.id == "pack.tar.gz").unwrap().clone();
        st.selected = [arc.id.clone()].into_iter().collect();
        let arc_labels = top_labels(&build_desktop_item_menu(&st, &arc, false));
        for req in ["Extract All...", "Extract here", "Extract to \"pack/\""] {
            assert!(arc_labels.iter().any(|l| l == req), "archive menu missing '{req}': {arc_labels:?}");
        }

        // 2. ISO
        let iso = st.items.iter().find(|i| i.id == "linux.iso").unwrap().clone();
        st.selected = [iso.id.clone()].into_iter().collect();
        let iso_labels = top_labels(&build_desktop_item_menu(&st, &iso, false));
        for req in ["Mount", "Write to USB...", "Quick Look", "Properties"] {
            assert!(iso_labels.iter().any(|l| l == req), "ISO menu missing '{req}': {iso_labels:?}");
        }

        // 3. Image
        let img = st.items.iter().find(|i| i.id == "photo.png").unwrap().clone();
        st.selected = [img.id.clone()].into_iter().collect();
        let img_labels = top_labels(&build_desktop_item_menu(&st, &img, false));
        assert!(img_labels.iter().any(|l| l == "Set as desktop background"));
        assert!(img_labels.iter().any(|l| l == "Edit with Paint"));
        assert!(!img_labels.iter().any(|l| l == "Edit with Notepad"));

        // 4. Folder
        let fld = st.items.iter().find(|i| i.id == "Projects").unwrap().clone();
        st.selected = [fld.id.clone()].into_iter().collect();
        let fld_labels = top_labels(&build_desktop_item_menu(&st, &fld, true));
        for req in ["Open", "Quick Look", "Actions", "Paste", "Copy to", "Move to", "Duplicate", "Properties"] {
            assert!(fld_labels.iter().any(|l| l == req), "folder menu missing '{req}': {fld_labels:?}");
        }
        assert!(!fld_labels.iter().any(|l| l == "Open with"));

        // 5. Special icons
        let pc = st.items.iter().find(|i| i.id == "::pc").unwrap().clone();
        let pc_labels = top_labels(&build_desktop_item_menu(&st, &pc, false));
        for req in [
            "Open",
            "Manage",
            "Map network drive...",
            "Disconnect network drive...",
            "Pin to Start",
            "Delete",
            "Properties",
        ] {
            assert!(pc_labels.iter().any(|l| l == req), "My PC menu missing '{req}': {pc_labels:?}");
        }

        let trash = st.items.iter().find(|i| i.id == "::trash").unwrap().clone();
        let trash_labels = top_labels(&build_desktop_item_menu(&st, &trash, false));
        assert_eq!(trash_labels, vec!["Open", "Empty Recycle Bin", "Properties"]);

        let home = st.items.iter().find(|i| i.id == "::home").unwrap().clone();
        let home_labels = top_labels(&build_desktop_item_menu(&st, &home, true));
        for req in ["Open", "Open in Terminal", "Paste", "Delete", "Properties"] {
            assert!(home_labels.iter().any(|l| l == req), "Home menu missing '{req}': {home_labels:?}");
        }

        let net = st.items.iter().find(|i| i.id == "::network").unwrap().clone();
        let net_labels = top_labels(&build_desktop_item_menu(&st, &net, false));
        for req in ["Open", "Map network drive...", "Delete", "Properties"] {
            assert!(net_labels.iter().any(|l| l == req), "Network menu missing '{req}': {net_labels:?}");
        }

        let cp = st.items.iter().find(|i| i.id == "::control_panel").unwrap().clone();
        let cp_labels = top_labels(&build_desktop_item_menu(&st, &cp, false));
        assert_eq!(cp_labels, vec!["Open", "Delete"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_duplicate_rating_copy_as_path_shortcut_edit_and_item_menu_arranger() {
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-ops-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. Duplicate + unique naming + DesktopUndoStack
        let src = dir.join("notes.txt");
        fs::write(&src, b"hello world").unwrap();
        let dup1 = item_ops::duplicate_path(&src).unwrap();
        assert_eq!(dup1.file_name().unwrap().to_str().unwrap(), "notes (copy).txt");
        let dup2 = item_ops::duplicate_path(&src).unwrap();
        assert_eq!(dup2.file_name().unwrap().to_str().unwrap(), "notes (copy 2).txt");

        let mut st = make_test_desktop_state(&dir);
        st.undo.push(DesktopUndoAction::Create { path: dup1.clone() });
        assert_eq!(st.undo.undo_label(), "Undo Create");

        // 2. Rating roundtrip (xattr / sidecar)
        item_ops::set_rating(&src, 4).unwrap();
        assert_eq!(item_ops::get_rating(&src), 4);
        item_ops::set_rating(&src, 0).unwrap();
        assert_eq!(item_ops::get_rating(&src), 0);

        // 3. Copy as path formatting
        let quoted = item_ops::format_copy_as_path(&[src.clone(), dup2.clone()]);
        assert_eq!(quoted, format!("\"{}\"\n\"{}\"", src.display(), dup2.display()));

        // 4. .desktop Shortcut Properties read/write roundtrip
        let dfile = dir.join("App.desktop");
        fs::write(
            &dfile,
            "[Desktop Entry]\nType=Application\nName=Old App\nExec=/usr/bin/old\nIcon=old-icon\nTerminal=false\n",
        )
        .unwrap();
        let mut flds = item_ops::read_desktop_entry_fields(&dfile).unwrap();
        assert_eq!(flds.name, "Old App");
        flds.name = "New App".into();
        flds.exec = "/usr/bin/new --flag".into();
        flds.path = "/tmp".into();
        flds.comment = "Fast tool".into();
        flds.terminal = true;
        item_ops::write_desktop_entry_fields(&dfile, &flds).unwrap();
        let flds2 = item_ops::read_desktop_entry_fields(&dfile).unwrap();
        assert_eq!(flds2, flds);

        // 5. Item menu arranger ordering + hiding + Shift reveal
        st.rescan();
        let it = st.items.iter().find(|i| i.id == "notes.txt").unwrap().clone();
        st.selected = [it.id.clone()].into_iter().collect();
        st.menu_custom.set_surface(
            "items",
            vec!["Properties".into(), "Duplicate".into(), "Open".into()],
            vec!["Create shortcut".into(), "Arrange this menu...".into()],
        );
        let arranged = build_desktop_item_menu_opts(&st, &it, false, false, false);
        let al = top_labels(&arranged);
        assert!(al.iter().position(|l| l == "Properties").unwrap() < al.iter().position(|l| l == "Duplicate").unwrap());
        assert!(al.iter().position(|l| l == "Duplicate").unwrap() < al.iter().position(|l| l == "Open").unwrap());
        assert!(!al.iter().any(|l| l == "Create shortcut"));
        assert!(!al.iter().any(|l| l == "Arrange this menu..."));
        let shifted = build_desktop_item_menu_opts(&st, &it, false, false, true);
        assert!(top_labels(&shifted).iter().any(|l| l == "Arrange this menu..."));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_my_pc_label_view_snapshots_and_overlay_sig_hardening() {
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-polish-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut st = make_test_desktop_state(&dir);
        st.cfg.special_pc = true;
        st.cfg.special_names.remove("pc");
        st.cfg.special_names.remove("::pc");
        st.rescan();
        let pc = st.items.iter().find(|i| i.id == "::pc").unwrap();
        assert_eq!(pc.label, "My PC");

        // View submenu exposes Save icon layout... + Restore icon layout
        let menu = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, false, false);
        let view_items = menu
            .iter()
            .find_map(|it| match it {
                MenuItem::Submenu { label, items, .. } if label == "View" => Some(items),
                _ => None,
            })
            .expect("View submenu present");
        let vlabels = top_labels(view_items);
        assert!(vlabels.iter().any(|l| l == "Save icon layout..."));
        assert!(vlabels.iter().any(|l| l == "Restore icon layout"));

        // SparseOverlayCache::compute_static_sig reacts to label, area.w/h, label_lines, label_size_pt
        let s0 = SparseOverlayCache::compute_static_sig(&st);
        st.area.w += 40.0;
        let s_w = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s0, s_w, "sig must change on area.w change");

        st.area.h -= 48.0;
        let s_h = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s_w, s_h, "sig must change on area.h change");

        st.cfg.label_lines = 3;
        let s_lines = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s_h, s_lines, "sig must change on label_lines change");

        st.cfg.label_size_pt = 11.0;
        let s_pt = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s_lines, s_pt, "sig must change on label_size_pt change");

        st.items[0].label = "Renamed Special".into();
        let s_lbl = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s_pt, s_lbl, "sig must change on item label change");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cli_restart_quit_force_import_wallpaper_preserve_style_and_ipc_exit_code() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        assert_eq!(
            parse_desktop_cli(&s(&["--restart"])).unwrap(),
            DesktopCliAction::Restart { force: false }
        );
        assert_eq!(
            parse_desktop_cli(&s(&["--restart", "--force"])).unwrap(),
            DesktopCliAction::Restart { force: true }
        );
        assert_eq!(
            parse_desktop_cli(&s(&["--quit"])).unwrap(),
            DesktopCliAction::Quit { force: false }
        );
        assert_eq!(
            parse_desktop_cli(&s(&["--quit", "--force"])).unwrap(),
            DesktopCliAction::Quit { force: true }
        );
        assert_eq!(
            parse_desktop_cli(&s(&["--import-xfdesktop"])).unwrap(),
            DesktopCliAction::ImportXfdesktop
        );

        // --set-wallpaper without --style must leave style = None (preserve current style) and expand ~
        match parse_desktop_cli(&s(&["--set-wallpaper", "~/wall.png"])).unwrap() {
            DesktopCliAction::SetWallpaper { file, style } => {
                assert!(style.is_none(), "style must be None when --style is omitted");
                assert!(file.starts_with('/'), "tilde must be expanded to absolute path: {file}");
                assert!(file.ends_with("/wall.png"));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        match parse_desktop_cli(&s(&["--set-wallpaper", "/tmp/w.jpg", "--style", "fit"])).unwrap() {
            DesktopCliAction::SetWallpaper { file, style } => {
                assert_eq!(style.as_deref(), Some("fit"));
                assert!(file.ends_with("/w.jpg"));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // send_ipc_command on missing socket must return exit code 1 (non-zero!)
        let missing = PathBuf::from(format!("/tmp/nfua-desktop-no-sock-{}.sock", std::process::id()));
        assert_eq!(send_ipc_command(&missing, "reload", Duration::from_millis(50), false), 1);
    }

    #[test]
    fn test_xfdesktop_import_shortcuts_templates_and_snapshot_rename_delete() {
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-p2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let desk = dir.join("Desktop");
        let xfce = dir.join("xfce");
        fs::create_dir_all(&desk).unwrap();
        fs::create_dir_all(&xfce).unwrap();

        // 1. xfdesktop icons.screen0.rc parsing & mapping
        let rc = format!(
            "[trash:/]\nrow=0\ncol=0\n\n[{}/report.txt]\nrow=3\ncol=2\n\n[{}]\nrow=1\ncol=0\n",
            desk.display(),
            dir.display()
        );
        fs::write(xfce.join("icons.screen0-1920x1080.rc"), rc).unwrap();
        let imported = layout::import_xfdesktop_from_dir(&xfce, &desk, &dir, Some(1920), Some(1080));
        assert_eq!(imported.get("::trash"), Some(&(0.0, 0.0)));
        assert_eq!(imported.get("::home"), Some(&(0.0, 1.0)));
        assert_eq!(imported.get("report.txt"), Some(&(2.0, 3.0)));

        // 2. New > Shortcut creates clean .desktop launcher for URL & local path
        let url_sc = create_desktop_shortcut(&desk, "https://example.org/docs", Some("Docs")).unwrap();
        assert_eq!(url_sc.file_name().unwrap().to_str().unwrap(), "Docs.desktop");
        let txt = fs::read_to_string(&url_sc).unwrap();
        assert!(txt.contains("Type=Link"));
        assert!(txt.contains("URL=https://example.org/docs"));

        let local_target = desk.join("notes.txt");
        fs::write(&local_target, "hi").unwrap();
        let file_sc = create_desktop_shortcut(&desk, &local_target.to_string_lossy(), None).unwrap();
        assert!(file_sc.to_string_lossy().ends_with(".desktop"));
        let ftxt = fs::read_to_string(&file_sc).unwrap();
        assert!(ftxt.contains("URL=file://"));

        // 3. New > menu includes Shortcut + Restore icon layout > More...
        let st = make_test_desktop_state(&desk);
        let menu = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, false, false);
        let new_items = menu
            .iter()
            .find_map(|it| match it {
                MenuItem::Submenu { label, items, .. } if label == "New" => Some(items),
                _ => None,
            })
            .expect("New submenu");
        assert!(top_labels(new_items).iter().any(|l| l == "Shortcut"));
        let view_items = menu
            .iter()
            .find_map(|it| match it {
                MenuItem::Submenu { label, items, .. } if label == "View" => Some(items),
                _ => None,
            })
            .expect("View submenu");
        let restore_items = view_items
            .iter()
            .find_map(|it| match it {
                MenuItem::Submenu { label, items, .. } if label == "Restore icon layout" => Some(items),
                _ => None,
            })
            .expect("Restore icon layout submenu");
        assert!(top_labels(restore_items).iter().any(|l| l == "More..."));

        // 4. Snapshot rename & delete
        let mut pos = HashMap::new();
        pos.insert("::pc".to_string(), (0.0, 0.0));
        snapshots::take_snapshot(&dir, "16x10@76x101", 16, 10, &pos, "Auto", None).unwrap();
        let mut snaps = snapshots::list_snapshots(&dir);
        assert_eq!(snaps.len(), 1);
        assert!(snapshots::rename_snapshot(&mut snaps[0], "Work Setup"));
        assert!(snaps[0].path.to_string_lossy().ends_with("-named.json"));
        let snaps2 = snapshots::list_snapshots(&dir);
        assert_eq!(snaps2[0].name.as_deref(), Some("Work Setup"));
        assert!(snapshots::delete_snapshot(&snaps2[0]));
        assert!(snapshots::list_snapshots(&dir).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desktop_copy_job_argv_and_bg_wake_channel() {
        let dest = Path::new("/tmp/nfua-desktop-target");
        let srcs = vec![
            PathBuf::from("/mnt/share/movie.mkv"),
            PathBuf::from("/mnt/share/notes.txt"),
        ];

        let copy_argv = build_copy_job_argv(false, dest, &srcs);
        assert_eq!(
            copy_argv,
            vec![
                "--copy-job",
                "copy",
                "/tmp/nfua-desktop-target",
                "/mnt/share/movie.mkv",
                "/mnt/share/notes.txt",
            ]
        );

        let move_argv = build_copy_job_argv(true, dest, &srcs);
        assert_eq!(
            move_argv,
            vec![
                "--copy-job",
                "move",
                "/tmp/nfua-desktop-target",
                "/mnt/share/movie.mkv",
                "/mnt/share/notes.txt",
            ]
        );

        let wake = BgWakeChannel::new();
        assert!(wake.read_fd() >= 0);
        let handle = wake.handle();
        let t = std::thread::spawn(move || {
            handle.notify(BgJobDone {
                need_rescan: true,
                undo_creates: vec![PathBuf::from("/tmp/nfua-desktop-target/movie.mkv")],
                ..BgJobDone::default()
            });
        });
        t.join().unwrap();

        let mut pfd = libc::pollfd {
            fd: wake.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 200) };
        assert!(ready > 0 && (pfd.revents & libc::POLLIN) != 0);
        let drained = wake.drain();
        assert_eq!(drained.len(), 1);
        assert!(drained[0].need_rescan);
        assert_eq!(drained[0].undo_creates.len(), 1);
    }

    #[test]
    fn test_background_trash_reports_undo_and_empties_off_thread() {
        let root = env::temp_dir().join(format!("nfua-desk-bgtrash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let victim = root.join("victim.txt");
        fs::write(&victim, b"x").unwrap();
        let wake = BgWakeChannel::new();
        let gone = victim.clone();
        spawn_bg_file_job(&wake.handle(), move || {
            fs::remove_file(&gone).unwrap();
            BgJobDone {
                need_rescan: true,
                undo_deletes: vec![(gone, PathBuf::from("t"), PathBuf::from("i"))],
                ..BgJobDone::default()
            }
        });
        wait_bg_file_jobs(Duration::from_secs(5));
        let done = wake.drain();
        assert_eq!(done.len(), 1);
        assert!(done[0].need_rescan && done[0].undo_deletes.len() == 1);
        assert!(!victim.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_menu_icon_tint_is_visible_for_extreme_accents() {
        for (accent, bg) in [
            ("#000000", (43, 43, 43)),
            ("#ffffff", (242, 242, 242)),
            ("not a colour", (43, 43, 43)),
        ] {
            let tint = theme::hex_to_rgb(&visible_menu_tint(accent, bg)).unwrap();
            assert!(theme::contrast_ratio_rgb(tint, bg) >= 3.5, "{accent} on {bg:?}");
        }
    }

    #[test]
    fn test_trash_confirm_prompt_formatting() {
        let single = vec![PathBuf::from("/tmp/Desktop/New Text Document.txt")];
        assert_eq!(
            format_trash_confirm_body(&single),
            "Are you sure you want to move 'New Text Document.txt' to the Recycle Bin?"
        );
        let multi = vec![
            PathBuf::from("/tmp/Desktop/a.txt"),
            PathBuf::from("/tmp/Desktop/b.txt"),
            PathBuf::from("/tmp/Desktop/c.txt"),
        ];
        assert_eq!(
            format_trash_confirm_body(&multi),
            "Are you sure you want to move these 3 items to the Recycle Bin?"
        );
    }

    const CELL: RectF = RectF { x: 152.0, y: 101.0, w: 76.0, h: 101.0 };
    const AREA: RectF = RectF { x: 0.0, y: 0.0, w: 1920.0, h: 1040.0 };

    fn rename_at(text: &str, cursor: usize, cell: &RectF, area: &RectF) -> RenameLayout {
        compute_rename_layout(text, cursor, cell, cell.y + 53.5, area, 15.0, |s| s.chars().count() as f64 * 6.0)
    }

    #[test]
    fn rename_box_hugs_its_text_inside_the_icon_cell() {
        // Short name: one line, 4 px beside the text, centered under the icon.
        let short = rename_at("a-b.txt", 3, &CELL, &AREA);
        assert_eq!(short.lines, [(0, 7)]);
        assert_eq!(short.rect.w, 7.0 * 6.0 + 2.0 * RENAME_PAD);
        assert_eq!(short.rect.x + short.rect.w / 2.0, CELL.x + CELL.w / 2.0);
        assert_eq!(short.rect.y, CELL.y + 53.5);
        assert_eq!(rename_at("", 0, &CELL, &AREA).rect.w, RENAME_MIN_W);

        // Long name: never wider than the cell, so no neighbour's label is cut; it grows downward.
        let text = "1-BEFORE-Beta1.3-Python.png";
        let long = rename_at(text, 23, &CELL, &AREA);
        assert!(long.rect.w <= CELL.w && long.rect.x >= CELL.x);
        assert!(long.rect.x + long.rect.w <= CELL.x + CELL.w);
        assert!(long.lines.len() >= 3, "{:?}", long.lines);
        assert_eq!(long.rect.h, long.lines.len() as f64 * 15.0 + RENAME_VPAD);

        // Every character keeps its place, so every caret position exists.
        for name in [text, "two words and more.txt", "ЗвітЗаГрудень_2026 фінал.docx", "x", "WWWWWWWWWWWWWWWWWWWWWWWWW"] {
            let l = rename_at(name, 0, &CELL, &AREA);
            let mut at = 0;
            for &(a, b) in &l.lines {
                assert!(a == at && b > a, "{name}: {:?}", l.lines);
                at = b;
            }
            assert_eq!(at, name.chars().count());
        }
        assert_eq!(rename_caret_line(&[(0, 9), (9, 18), (18, 27)], 9), 1);
        assert_eq!(rename_caret_line(&[(0, 9), (9, 18), (18, 27)], 27), 2);
    }

    #[test]
    fn rename_box_stays_on_the_desktop() {
        let low = RectF { y: 960.0, ..CELL };
        let l = rename_at("1-BEFORE-Beta1.3-Python.png", 0, &low, &AREA);
        assert_eq!(l.rect.y + l.rect.h, AREA.h);
        // Taller than the desktop: shows the part with the caret.
        let tiny = RectF { h: 60.0, ..AREA };
        let name = "word ".repeat(30);
        let n = name.chars().count();
        let end = rename_at(&name, n, &CELL, &tiny);
        assert_eq!((end.lines.len(), end.lines.last().unwrap().1), (3, n));
        assert_eq!(rename_at(&name, 0, &CELL, &tiny).lines[0].0, 0);
    }

    /// While an item is renamed no pass may paint its label: not the still desktop, not the cached
    /// overlay of the moving wallpapers.
    #[test]
    fn file_rename_keeps_spot_selection_and_undo() {
        let dir = env::temp_dir().join(format!("nfua-desktop-apply-rename-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("readme.txt"), "x").unwrap();
        let mut st = make_test_desktop_state(&dir);
        st.rescan();
        let spot = st.layout.pos.get("readme.txt").copied();
        assert!(spot.is_some());
        assert!(st.apply_file_rename("readme.txt", &dir.join("readme.txt"), &dir.join("notes (2).txt")));
        assert!(dir.join("notes (2).txt").exists() && !dir.join("readme.txt").exists());
        assert_eq!(st.layout.pos.get("notes (2).txt").copied(), spot);
        assert!(st.selected.contains("notes (2).txt"));
        assert_eq!(st.current.as_deref(), Some("notes (2).txt"));
        assert!(st.undo_last());
        assert!(dir.join("readme.txt").exists());
        // A failing rename (source gone) changes nothing.
        assert!(!st.apply_file_rename("ghost", &dir.join("ghost"), &dir.join("x")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_focused_item_of_a_multi_selection_shows_its_full_label() {
        let dir = env::temp_dir().join(format!("nfua-desktop-fullids-{}", std::process::id()));
        let mut st = make_test_desktop_state(&dir);
        st.selected = HashSet::from(["a".to_string()]);
        st.current = Some("a".into());
        assert_eq!(st.full_ids(), HashSet::from(["a".to_string()]));
        st.selected = HashSet::from(["a".to_string(), "b".to_string(), "c".to_string()]);
        st.current = Some("b".into());
        assert_eq!(st.full_ids(), HashSet::from(["b".to_string()]));
        st.current = None;
        assert!(st.full_ids().is_empty());
        // Keyboard focus on an unselected item still shows that item's full name.
        st.kbd_focus = true;
        st.current = Some("z".into());
        assert_eq!(st.full_ids(), HashSet::from(["z".to_string()]));
    }

    #[test]
    fn every_item_of_a_multi_selection_keeps_its_highlight() {
        let dir = env::temp_dir().join(format!("nfua-desktop-multisel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "a").unwrap();
        fs::write(dir.join("b.txt"), "b").unwrap();
        let mut st = make_test_desktop_state(&dir);
        st.cfg.show_icons = true;
        st.rescan();
        let mut eng = TextEngine::new(None);
        let mut icons = IconLoader::new();
        let probe = |st: &mut DesktopState, eng: &mut Option<TextEngine>, icons: &mut IconLoader| -> [u8; 4] {
            let fr = st.frame_rect("b.txt", false, None, eng.as_mut());
            let (x, y) = (((fr.x + 2.0) * 2.0) as usize, ((fr.y + 2.0) * 2.0) as usize);
            let mut s = ShmSurface::new_offscreen(1920, 1000);
            s.clear((10, 20, 30));
            draw_desktop_base_icons(&mut s, st, eng, icons, TextMode::HardPixel, false, None);
            let i = (y * 1920 + x) * 4;
            s.pixels()[i..i + 4].try_into().unwrap()
        };
        let plain = probe(&mut st, &mut eng, &mut icons);
        st.selected = HashSet::from(["a.txt".to_string(), "b.txt".to_string()]);
        st.current = Some("a.txt".into());
        st.label_cache.clear();
        let selected = probe(&mut st, &mut eng, &mut icons);
        assert_ne!(plain, selected, "b.txt is selected (not focused) and must still be highlighted");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refused_rename_reopens_with_typed_text_and_stem_selected() {
        let ren = InlineRename {
            item_id: "readme.txt".into(),
            text: "big.bin".into(),
            cursor: 7,
            sel_anchor: 7,
        }
        .reopened();
        assert_eq!(ren.text, "big.bin");
        assert_eq!((ren.sel_anchor, ren.cursor), (0, 3));
        let body = rename_conflict_body("readme.txt", "big.bin", "big (2).bin");
        assert!(body.contains("'big.bin'") && body.contains("'readme.txt'") && body.contains("'big (2).bin'"));
    }

    #[test]
    fn renamed_item_never_shows_its_label() {
        let dir = env::temp_dir().join(format!("nfua-desktop-rename-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let name = "1-BEFORE-Beta1.3-Python.txt";
        fs::write(dir.join(name), "x").unwrap();
        let mut st = make_test_desktop_state(&dir);
        st.cfg.show_icons = true;
        (st.cw, st.ch, st.icon_top, st.cfg.icon_size) = (76.0, 101.0, 3.5, 48);
        st.rescan();
        let mut eng = TextEngine::new(None);
        if eng.is_none() {
            return;
        }
        let mut icons = IconLoader::new();
        let cell = st.cell_rect(name, None);
        let below = ((cell.y + st.icon_top + 48.0 + 2.0) * 2.0).ceil() as usize;
        let painted_below = |st: &mut DesktopState, eng: &mut Option<TextEngine>, icons: &mut IconLoader, hover| {
            let mut s = ShmSurface::new_offscreen(1920, 1000);
            s.clear((10, 20, 30));
            draw_desktop_base_icons(&mut s, st, eng, icons, TextMode::HardPixel, hover, Some(&HashSet::from([name.to_string()])));
            let from = (below + 2) * 1920 * 4;
            s.pixels()[from..].chunks_exact(4).any(|p| p[..3] != [30, 20, 10])
        };
        let idle = SparseOverlayCache::compute_static_sig(&st);
        for selected in [false, true] {
            if selected {
                st.selected.insert(name.to_string());
            }
            for hover in [true, false] {
                st.rename = None;
                assert!(painted_below(&mut st, &mut eng, &mut icons, hover), "label expected");
                st.rename = Some(InlineRename::start(&st.items[st.by_id[name]]));
                assert!(!painted_below(&mut st, &mut eng, &mut icons, hover), "label under the rename box");
            }
        }
        st.selected.clear();
        assert_ne!(SparseOverlayCache::compute_static_sig(&st), idle, "cached overlay must be rebuilt");
        let _ = fs::remove_dir_all(&dir);
    }
}
