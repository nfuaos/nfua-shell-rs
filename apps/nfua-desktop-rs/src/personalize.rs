//! Built-in `Personalization` dialog for `nfua-desktop-rs`.
//!
//! Styled with the official NFUA OS **C6 — Titanium Neon** (Code C Shapes) design
//! system via `nfua_common_rs::modern_ui` at 100–200% HiDPI in both Dark and Light themes:
//! - Card 1: `Background & Live Wallpaper` (`Picture` / `Solid color` / `Slideshow` / `Live wallpaper`)
//!   - 24-swatch 8x3 rounded solid color grid + `Custom color...` hex picker
//!   - Picture thumbnail grid (bundled 4K + recent history) + `Browse...` + `Choose a fit` + `Ambient hue shift`
//!   - Slideshow folder picker + interval + `Shuffle` pill switch + `Next picture`
//!   - Live wallpaper pill selector (`Off` | `Aurora Silk` | `Starfield` | `Ambient Hue-Shift`) + pill auto-pause toggles
//! - Card 2: `Colors & Theme`
//!   - `Light` | `Dark` | `Custom` pill selector (with shell/app split)
//!   - Unified 3-way pill target switcher (`Accent colour` | `Window frames` | `Taskbar`) with colored swatch dots
//!   - Exact 37-swatch rounded grid (9x4 + Pure Black) + `Custom colour...` + `Follow accent` + `Reset to default`
//! - Card 3: `Shell & Window Style`
//!   - `Menu & Flyout Style` 1-click pill switcher (`Classic` | `Modern (Titanium Neon)`) -> `theme.json` `ui_style`
//!   - `Taskbar` full-pill segmented selectors (`Classic | Modern`, `Left | Centered`)
//!   - `Look presets` full-pill buttons (`Classic Desktop`, `Modern Centered`, `Left-Control Dock`)
//!   - Pill toggle switches for `Rounded window corners` & `Window buttons on left` + `More color settings`
//! - Card 4: `Desktop Icons & Quick Links`
//!   - Rounded size dropdown + pill toggle switches (`Show desktop icons`, `Auto arrange`, `Align to grid`)
//!   - `Icon & folder style` full-pill toggle (`Classic / Rounded` | `Esports`)
//!   - Pill action buttons (`Desktop icon settings`, `NFUA Studio`, `Start button & wheel`, `Lock screen background`)
//! - Sleek pinned bottom footer with right-aligned full-pill `Close` button.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::BufWriter;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use nfua_common_rs::config;
use nfua_common_rs::icon_loader::{decode_png_bytes, IconPixmap};
use nfua_common_rs::ipc;
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode, UiStyle, DEFAULT_ACCENT};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;
use nfua_common_rs::window_icon;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const DEFAULT_RADIUS: i32 = 8;

/// Exact 24 solid background swatches (8x3 grid), matching `wallpaper.py` `COLORS`.
pub const BG_COLORS: [&str; 24] = [
    "#ff8c00", "#e81123", "#d13438", "#c30052", "#bf0077", "#9a0089", "#881798", "#744da9",
    "#10893e", "#107c10", "#018574", "#2d7d9a", "#0063b1", "#6b69d6", "#8e8cd8", "#8764b8",
    "#038387", "#486860", "#525e54", "#7e735f", "#4c4a48", "#515c6b", "#4a5459", "#000000",
];

/// Exact 37 unified color palette swatches (9x4 + Pure Black), matching `colours.py` `SWATCHES`.
pub const PALETTE_SWATCHES: [&str; 37] = [
    "#0078d7", "#0063b1", "#8e8cd8", "#6b69d6", "#8764b8", "#744da9", "#b146c2", "#881798",
    "#e3008c", "#bf0077", "#c30052", "#e81123", "#ea005e", "#d13438", "#ca5010", "#da3b01",
    "#ef6950", "#ff8c00", "#f7630c", "#ffb900", "#10893e", "#107c10", "#00cc6a", "#00b294",
    "#018574", "#038387", "#00b7c3", "#0099bc", "#2d7d9a", "#567c73", "#486860", "#498205",
    "#69797e", "#515c6b", "#4c4a48", "#7a7574", "#000000",
];

pub const WP_MODES: [(&str, &str); 4] = [
    ("picture", "Picture"),
    ("color", "Solid color"),
    ("slideshow", "Slideshow"),
    ("live", "Live wallpaper"),
];

pub const WP_STYLES: [(&str, &str); 6] = [
    ("fill", "Fill"),
    ("fit", "Fit"),
    ("stretch", "Stretch"),
    ("tile", "Tile"),
    ("center", "Center"),
    ("span", "Span"),
];

pub const SLIDE_INTERVALS: [(u32, &str); 6] = [
    (1, "1 minute"),
    (10, "10 minutes"),
    (30, "30 minutes"),
    (60, "1 hour"),
    (360, "6 hours"),
    (1440, "1 day"),
];

pub const HUE_SHIFT_MODES: [(&str, &str); 4] = [
    ("off", "Off"),
    ("slow", "Slow"),
    ("medium", "Medium"),
    ("fast", "Fast"),
];

pub const LIVE_PRESETS: [(&str, &str); 4] = [
    ("off", "Off"),
    ("aurora-silk", "Aurora Silk"),
    ("starfield", "Starfield"),
    ("hue-shift", "Ambient Hue-Shift"),
];

pub const ICON_SIZES: [(i32, &str); 3] = [
    (96, "Large icons"),
    (48, "Medium icons"),
    (32, "Small icons"),
];

pub const FOLDER_STYLES: [(&str, &str); 2] = [
    ("classic", "Classic / Rounded"),
    ("esports", "Esports"),
];

const BUNDLED_NAMES: [&str; 5] = [
    "nfua-crimson-chevron-4k",
    "nfua-midnight-silk-4k",
    "nfua-ember-ridge-4k",
    "nfua-emerald-blade-4k",
    "nfua-amethyst-eclipse-4k",
];

const BUNDLED_EXTS: [&str; 5] = [".jpg", ".jpeg", ".png", ".webp", ".bmp"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteTarget {
    Accent,
    Frames,
    Taskbar,
}

impl PaletteTarget {
    pub fn label(self) -> &'static str {
        match self {
            Self::Accent => "Accent colour",
            Self::Frames => "Window frames",
            Self::Taskbar => "Taskbar",
        }
    }
}

/// Returns `true` when external helper commands (`nfua-theme`, `nfua-taskbar`, `nfua-frames`, etc.)
/// must NOT be spawned (unit tests, `NFUA_DESKTOP_TEST=1`, or automated agent session).
pub fn is_external_spawn_blocked() -> bool {
    cfg!(test)
        || env::var("NFUA_DESKTOP_TEST").ok().as_deref() == Some("1")
        || paths::in_automation()
}

fn app_cfg_path(app_id: &str) -> PathBuf {
    if app_id == "desktop" {
        if let Ok(s) = env::var("NFUA_DESKTOP_CONFIG_DIR") {
            if !s.is_empty() {
                return PathBuf::from(s).join("config.json");
            }
        }
    }
    paths::app_dir(XdgKind::Config, app_id)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(app_id))
        .join("config.json")
}

fn corners_path() -> PathBuf {
    app_cfg_path("desktop")
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("corners.json")
}

fn read_remembered_radius() -> Option<i32> {
    let m = config::read(&corners_path());
    let v = m.get("corner_radius").and_then(Value::as_i64)? as i32;
    if v > 0 && v <= 12 {
        Some(v)
    } else {
        None
    }
}

fn write_remembered_radius(val: i32) {
    if val > 0 && val <= 12 {
        let mut m = Map::new();
        m.insert("corner_radius".into(), json!(val));
        let _ = config::atomic_write_json(&corners_path(), &m);
    }
}

fn write_dotted(path: &Path, key: &str, val: Value) -> Result<(), String> {
    let mut root = config::read(path);
    config::set_in(&mut root, key, val);
    config::atomic_write_json(path, &root).map_err(|e| e.to_string())
}

fn write_dotted_batch(path: &Path, pairs: &[(&str, Value)]) -> Result<(), String> {
    let mut root = config::read(path);
    for (k, v) in pairs {
        config::set_in(&mut root, k, v.clone());
    }
    config::atomic_write_json(path, &root).map_err(|e| e.to_string())
}

fn spawn_detached_safe(prog: &str, args: &[&str]) {
    if is_external_spawn_blocked() {
        return;
    }
    let _ = paths::spawn_reaped(
        Command::new(prog)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
}

fn notify_desktop_daemon_reload() {
    if is_external_spawn_blocked() {
        return;
    }
    let sock = crate::socket_path();
    let _ = ipc::ask(&sock, "reload", Duration::from_millis(200));
}

pub fn discover_bundled_wallpapers() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(d) = env::var("NFUA_DESKTOP_BACKGROUNDS_DIR") {
        if !d.is_empty() {
            dirs.push(PathBuf::from(d));
        }
    }
    dirs.push(PathBuf::from("/usr/share/backgrounds/nfua"));
    dirs.push(paths::xdg_base(XdgKind::Data).join("backgrounds/nfua"));
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors().take(5) {
            dirs.push(anc.join("nfua-backgrounds/artwork"));
        }
    }
    for d in dirs {
        if !d.is_dir() {
            continue;
        }
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        for stem in BUNDLED_NAMES {
            for ext in BUNDLED_EXTS {
                let p = d.join(format!("{stem}{ext}"));
                if p.is_file() {
                    if let Some(bn) = p.file_name().and_then(|s| s.to_str()) {
                        seen.insert(bn.to_ascii_lowercase());
                    }
                    found.push(p);
                    break;
                }
            }
        }
        if !found.is_empty() {
            if let Ok(rd) = fs::read_dir(&d) {
                let mut extra: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_file()
                            && p.file_name()
                                .and_then(|s| s.to_str())
                                .map(|n| {
                                    let low = n.to_ascii_lowercase();
                                    !n.starts_with('.')
                                        && !seen.contains(&low)
                                        && BUNDLED_EXTS.iter().any(|e| low.ends_with(e))
                                })
                                .unwrap_or(false)
                    })
                    .collect();
                extra.sort();
                found.extend(extra);
            }
            return found;
        }
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// PersonalizeState (100% pure & unit-testable state + config writers)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PersonalizeState {
    // Section 1: Background
    pub wp_mode: String,
    pub wp_color: String,
    pub wp_image: String,
    pub wp_style: String,
    pub wp_history: Vec<String>,
    pub slide_folder: String,
    pub slide_interval_min: u32,
    pub slide_shuffle: bool,
    pub hue_shift: String,
    pub live_mode: String,
    pub pause_on_covered: bool,
    pub pause_on_battery: bool,
    pub avail_pictures: Vec<PathBuf>,

    // Section 2: Colors & Shell Style
    pub apps_mode: ThemeMode,
    pub shell_mode: ThemeMode,
    pub ui_style: UiStyle,
    pub custom_mode_open: bool,
    pub accent: String,
    pub palette_target: PaletteTarget,
    pub frames_title_active: String,
    pub frames_follow_accent: bool,
    pub frames_corner_radius: i32,
    pub frames_button_side: String,
    pub taskbar_accent_on: bool,
    pub taskbar_accent_color: Option<String>,
    pub taskbar_style: String,
    pub taskbar_alignment: String,

    // Section 3: Desktop icons
    pub icon_size: i32,
    pub show_icons: bool,
    pub auto_arrange: bool,
    pub align_to_grid: bool,
    pub folder_style: String,
    pub special_pc: bool,
    pub special_home: bool,
    pub special_trash: bool,
    pub special_network: bool,
    pub special_control_panel: bool,
    pub hide_duplicates: bool,
    pub shortcut_arrow: bool,

    // Transient UI status message
    pub status_msg: String,
}

impl PersonalizeState {
    pub fn load() -> Self {
        let dmap = config::read(&app_cfg_path("desktop"));
        let get_s = |m: &Map<String, Value>, k: &str, def: &str| -> String {
            config::get_in(m, k)
                .and_then(Value::as_str)
                .unwrap_or(def)
                .to_string()
        };
        let get_b = |m: &Map<String, Value>, k: &str, def: bool| -> bool {
            config::get_in(m, k).and_then(Value::as_bool).unwrap_or(def)
        };
        let get_i = |m: &Map<String, Value>, k: &str, def: i32| -> i32 {
            config::get_in(m, k)
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
                .map(|n| n as i32)
                .unwrap_or(def)
        };

        let wp_image = get_s(&dmap, "wallpaper.image", "");
        let wp_color = theme::parse_hex(&get_s(&dmap, "wallpaper.color", "#000000"))
            .unwrap_or_else(|| "#000000".into());
        let wp_style = get_s(&dmap, "wallpaper.style", "fill");
        let hue_shift = get_s(&dmap, "wallpaper_hue_shift", "off");
        let live_mode = get_s(&dmap, "wallpaper.live", "off");
        let raw_mode = get_s(&dmap, "wallpaper.mode", "");
        let wp_mode = if live_mode != "off" && !live_mode.is_empty() && live_mode != "hue-shift" {
            "live".to_string()
        } else if !raw_mode.is_empty() {
            raw_mode
        } else if !wp_image.is_empty() {
            "picture".to_string()
        } else {
            "color".to_string()
        };

        let wp_history: Vec<String> = config::get_in(&dmap, "wallpaper_history")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        // Available pictures (bundled + current + history, deduplicated, max 10)
        let mut avail_pictures = Vec::new();
        let mut seen = HashSet::new();
        let mut add_pic = |p: PathBuf| {
            if !p.is_file() {
                return;
            }
            let canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            if seen.insert(canon) && avail_pictures.len() < 10 {
                avail_pictures.push(p);
            }
        };
        for p in discover_bundled_wallpapers() {
            add_pic(p);
        }
        if !wp_image.is_empty() {
            add_pic(PathBuf::from(&wp_image));
        }
        for p in &wp_history {
            add_pic(PathBuf::from(p));
        }

        // Theme & global shell UI style
        let th = theme::current_theme();
        let ui_style = theme::ui_style();
        let custom_mode_open = th.apps_mode != th.shell_mode;

        // Window frames config
        let fmap = config::read(&app_cfg_path("frames"));
        let frames_follow_accent = get_b(&fmap, "title_follow_accent", false);
        let raw_title = get_s(&fmap, "title_active", "#000000");
        let frames_title_active = if raw_title == "default" || raw_title.is_empty() {
            "#000000".to_string()
        } else {
            theme::parse_hex(&raw_title).unwrap_or_else(|| "#000000".into())
        };
        let frames_corner_radius = get_i(&fmap, "corner_radius", 0).clamp(0, 24);
        let frames_button_side = {
            let s = get_s(&fmap, "button_side", "right");
            if s == "left" {
                "left".to_string()
            } else {
                "right".to_string()
            }
        };

        // Taskbar config
        let tmap = config::read(&app_cfg_path("taskbar"));
        let taskbar_accent_on = get_b(&tmap, "accent", false);
        let taskbar_accent_color = config::get_in(&tmap, "colors.accent")
            .and_then(Value::as_str)
            .and_then(theme::parse_hex);
        let taskbar_style = {
            let s = get_s(&tmap, "style", "classic");
            if s == "modern" {
                "modern".to_string()
            } else {
                "classic".to_string()
            }
        };
        let taskbar_alignment = {
            let s = get_s(&tmap, "alignment", "left");
            if s == "center" {
                "center".to_string()
            } else {
                "left".to_string()
            }
        };

        // Explorer folder style
        let emap = config::read(&app_cfg_path("explorer"));
        let folder_style = {
            let s = get_s(&emap, "folder_icons", "classic");
            if s == "esports" {
                "esports".to_string()
            } else {
                "classic".to_string()
            }
        };

        Self {
            wp_mode,
            wp_color,
            wp_image,
            wp_style,
            wp_history,
            slide_folder: get_s(&dmap, "wallpaper.slideshow.folder", ""),
            slide_interval_min: get_i(&dmap, "wallpaper.slideshow.interval_min", 30).clamp(1, 1440)
                as u32,
            slide_shuffle: get_b(&dmap, "wallpaper.slideshow.shuffle", false),
            hue_shift,
            live_mode,
            pause_on_covered: get_b(&dmap, "wallpaper.pause_on_covered", true),
            pause_on_battery: get_b(&dmap, "wallpaper.pause_on_battery", true),
            avail_pictures,
            apps_mode: th.apps_mode,
            shell_mode: th.shell_mode,
            ui_style,
            custom_mode_open,
            accent: th.accent,
            palette_target: PaletteTarget::Accent,
            frames_title_active,
            frames_follow_accent,
            frames_corner_radius,
            frames_button_side,
            taskbar_accent_on,
            taskbar_accent_color,
            taskbar_style,
            taskbar_alignment,
            icon_size: get_i(&dmap, "icon_size", 48).clamp(8, 512),
            show_icons: get_b(&dmap, "show_icons", true),
            auto_arrange: get_b(&dmap, "auto_arrange", false),
            align_to_grid: get_b(&dmap, "align_to_grid", true),
            folder_style,
            special_pc: get_b(&dmap, "special.pc", true),
            special_home: get_b(&dmap, "special.home", true),
            special_trash: get_b(&dmap, "special.trash", true),
            special_network: get_b(&dmap, "special.network", false),
            special_control_panel: get_b(&dmap, "special.control_panel", false),
            hide_duplicates: get_b(&dmap, "hide_duplicates", true),
            shortcut_arrow: get_b(&dmap, "shortcut_arrow", true),
            status_msg: String::new(),
        }
    }

    pub fn is_light(&self) -> bool {
        self.apps_mode == ThemeMode::Light
    }

    pub fn color_mode_index(&self) -> usize {
        if self.custom_mode_open || self.apps_mode != self.shell_mode {
            2
        } else if self.apps_mode == ThemeMode::Light {
            0
        } else {
            1
        }
    }

    pub fn target_bar_color(&self, target: PaletteTarget) -> (u8, u8, u8) {
        let hex = match target {
            PaletteTarget::Accent => self.accent.as_str(),
            PaletteTarget::Frames => {
                if self.frames_follow_accent {
                    self.accent.as_str()
                } else {
                    self.frames_title_active.as_str()
                }
            }
            PaletteTarget::Taskbar => {
                if !self.taskbar_accent_on {
                    "#000000"
                } else if let Some(ref c) = self.taskbar_accent_color {
                    c.as_str()
                } else {
                    self.accent.as_str()
                }
            }
        };
        theme::hex_to_rgb(hex).unwrap_or((0, 0, 0))
    }

    pub fn target_current_color(&self) -> Option<String> {
        match self.palette_target {
            PaletteTarget::Accent => Some(self.accent.clone()),
            PaletteTarget::Frames => Some(if self.frames_follow_accent {
                self.accent.clone()
            } else {
                self.frames_title_active.clone()
            }),
            PaletteTarget::Taskbar => {
                if !self.taskbar_accent_on {
                    None
                } else if let Some(ref c) = self.taskbar_accent_color {
                    Some(c.clone())
                } else {
                    Some(self.accent.clone())
                }
            }
        }
    }

    pub fn target_subtitle(&self) -> String {
        match self.palette_target {
            PaletteTarget::Accent => format!(
                "Shell accent ({}): highlights, links, switches, and menu icons.",
                self.accent
            ),
            PaletteTarget::Frames => {
                let col = if self.frames_follow_accent {
                    self.accent.as_str()
                } else {
                    self.frames_title_active.as_str()
                };
                if self.frames_follow_accent {
                    format!("Active window titlebar ({col} · following shell accent).")
                } else {
                    format!("Active window titlebar ({col}).")
                }
            }
            PaletteTarget::Taskbar => {
                if !self.taskbar_accent_on {
                    "Taskbar colour (default · shell theme).".to_string()
                } else if let Some(ref c) = self.taskbar_accent_color {
                    format!("Taskbar colour ({c}).")
                } else {
                    format!("Taskbar colour ({} · following shell accent).", self.accent)
                }
            }
        }
    }

    pub fn can_follow_target(&self) -> bool {
        match self.palette_target {
            PaletteTarget::Accent => false,
            PaletteTarget::Frames => !self.frames_follow_accent,
            PaletteTarget::Taskbar => !(self.taskbar_accent_on && self.taskbar_accent_color.is_none()),
        }
    }

    pub fn can_reset_target(&self) -> bool {
        match self.palette_target {
            PaletteTarget::Accent => self.accent != DEFAULT_ACCENT,
            PaletteTarget::Frames => self.frames_follow_accent || self.frames_title_active != "#000000",
            PaletteTarget::Taskbar => self.taskbar_accent_on || self.taskbar_accent_color.is_some(),
        }
    }

    pub fn active_preset(&self) -> Option<&'static str> {
        let rounded = self.frames_corner_radius > 0;
        if self.taskbar_style == "classic"
            && self.taskbar_alignment == "left"
            && self.frames_button_side == "right"
            && !rounded
        {
            Some("classic")
        } else if self.taskbar_style == "modern"
            && self.taskbar_alignment == "center"
            && self.frames_button_side == "right"
            && rounded
        {
            Some("modern")
        } else if self.taskbar_style == "modern"
            && self.taskbar_alignment == "center"
            && self.frames_button_side == "left"
            && rounded
        {
            Some("left_dock")
        } else {
            None
        }
    }

    // ---- Section 1 mutations ----

    pub fn set_wp_mode(&mut self, mode: &str) {
        self.wp_mode = mode.to_string();
        let dpath = app_cfg_path("desktop");
        match mode {
            "color" => {
                self.live_mode = "off".into();
                let _ = write_dotted_batch(
                    &dpath,
                    &[
                        ("wallpaper.mode", json!("color")),
                        ("wallpaper.image", json!("")),
                        ("wallpaper.live", json!("off")),
                    ],
                );
            }
            "picture" => {
                self.live_mode = "off".into();
                if self.wp_image.is_empty() {
                    if let Some(first) = self.avail_pictures.first() {
                        self.wp_image = first.to_string_lossy().to_string();
                    }
                }
                let _ = write_dotted_batch(
                    &dpath,
                    &[
                        ("wallpaper.mode", json!("picture")),
                        ("wallpaper.image", json!(self.wp_image)),
                        ("wallpaper.live", json!("off")),
                    ],
                );
            }
            "slideshow" => {
                self.live_mode = "off".into();
                let _ = write_dotted_batch(
                    &dpath,
                    &[
                        ("wallpaper.mode", json!("slideshow")),
                        ("wallpaper.live", json!("off")),
                    ],
                );
            }
            "live" => {
                if self.live_mode == "off" || self.live_mode.is_empty() {
                    self.live_mode = "aurora-silk".into();
                }
                let _ = write_dotted(&dpath, "wallpaper.live", json!(self.live_mode));
            }
            _ => {}
        }
        notify_desktop_daemon_reload();
    }

    pub fn set_bg_color(&mut self, hex: &str) {
        if let Some(norm) = theme::parse_hex(hex) {
            self.wp_color = norm.clone();
            self.wp_mode = "color".into();
            self.live_mode = "off".into();
            let _ = write_dotted_batch(
                &app_cfg_path("desktop"),
                &[
                    ("wallpaper.color", json!(norm)),
                    ("wallpaper.mode", json!("color")),
                    ("wallpaper.image", json!("")),
                    ("wallpaper.live", json!("off")),
                ],
            );
            notify_desktop_daemon_reload();
        }
    }

    pub fn set_picture(&mut self, path: &str) {
        self.wp_image = path.to_string();
        self.wp_mode = "picture".into();
        self.live_mode = "off".into();
        self.wp_history.retain(|p| p != path);
        self.wp_history.insert(0, path.to_string());
        self.wp_history.truncate(5);
        let pbuf = PathBuf::from(path);
        if pbuf.is_file() && !self.avail_pictures.iter().any(|x| x == &pbuf) {
            self.avail_pictures.push(pbuf);
            self.avail_pictures.truncate(10);
        }
        let _ = write_dotted_batch(
            &app_cfg_path("desktop"),
            &[
                ("wallpaper.mode", json!("picture")),
                ("wallpaper.image", json!(path)),
                ("wallpaper.live", json!("off")),
                ("wallpaper_history", json!(self.wp_history)),
            ],
        );
        notify_desktop_daemon_reload();
    }

    pub fn set_wp_style(&mut self, style: &str) {
        self.wp_style = style.to_string();
        let _ = write_dotted(&app_cfg_path("desktop"), "wallpaper.style", json!(style));
        notify_desktop_daemon_reload();
    }

    pub fn set_hue_shift(&mut self, mode: &str) {
        self.hue_shift = mode.to_string();
        let live_val = if mode == "off" { "off" } else { "hue-shift" };
        self.live_mode = live_val.into();
        let _ = write_dotted_batch(
            &app_cfg_path("desktop"),
            &[
                ("wallpaper_hue_shift", json!(mode)),
                ("wallpaper.live", json!(live_val)),
            ],
        );
        notify_desktop_daemon_reload();
    }

    pub fn set_live_mode(&mut self, preset: &str) {
        self.live_mode = preset.to_string();
        if preset == "aurora-silk" || preset == "starfield" {
            self.wp_mode = "live".into();
        }
        let mut pairs = vec![("wallpaper.live", json!(preset))];
        if preset == "hue-shift" {
            if self.hue_shift == "off" {
                self.hue_shift = "slow".into();
            }
            pairs.push(("wallpaper_hue_shift", json!(self.hue_shift)));
        } else if preset == "off" {
            self.hue_shift = "off".into();
            pairs.push(("wallpaper_hue_shift", json!("off")));
        }
        let _ = write_dotted_batch(&app_cfg_path("desktop"), &pairs);
        notify_desktop_daemon_reload();
    }

    pub fn set_slide_folder(&mut self, folder: &str) {
        self.slide_folder = folder.to_string();
        self.wp_mode = "slideshow".into();
        let _ = write_dotted_batch(
            &app_cfg_path("desktop"),
            &[
                ("wallpaper.mode", json!("slideshow")),
                ("wallpaper.slideshow.folder", json!(folder)),
                ("wallpaper.slideshow.source", json!("folder")),
            ],
        );
        notify_desktop_daemon_reload();
    }

    pub fn set_slide_interval(&mut self, mins: u32) {
        self.slide_interval_min = mins.clamp(1, 1440);
        let _ = write_dotted(
            &app_cfg_path("desktop"),
            "wallpaper.slideshow.interval_min",
            json!(self.slide_interval_min),
        );
        notify_desktop_daemon_reload();
    }

    pub fn set_slide_shuffle(&mut self, on: bool) {
        self.slide_shuffle = on;
        let _ = write_dotted(
            &app_cfg_path("desktop"),
            "wallpaper.slideshow.shuffle",
            json!(on),
        );
        notify_desktop_daemon_reload();
    }

    pub fn set_pause_on_covered(&mut self, on: bool) {
        self.pause_on_covered = on;
        let _ = write_dotted(
            &app_cfg_path("desktop"),
            "wallpaper.pause_on_covered",
            json!(on),
        );
        notify_desktop_daemon_reload();
    }

    pub fn set_pause_on_battery(&mut self, on: bool) {
        self.pause_on_battery = on;
        let _ = write_dotted(
            &app_cfg_path("desktop"),
            "wallpaper.pause_on_battery",
            json!(on),
        );
        notify_desktop_daemon_reload();
    }

    // ---- Section 2 mutations ----

    fn write_theme_file(&self) {
        let mut obj = Map::new();
        obj.insert("apps".into(), json!(self.apps_mode.as_str()));
        obj.insert("shell".into(), json!(self.shell_mode.as_str()));
        obj.insert("accent".into(), json!(self.accent));
        let _ = config::merge_write(&theme::theme_file(), &obj, &[], true);
        spawn_detached_safe("nfua-theme", &["--apply"]);
    }

    /// Atomically update `"ui_style"` (`"classic"` | `"modern"`) in `theme.json`,
    /// preserving `apps`, `shell`, `accent`, and any sibling keys, then notify live daemons.
    pub fn set_ui_style(&mut self, style: UiStyle) {
        self.ui_style = style;
        let mut obj = Map::new();
        obj.insert("ui_style".into(), json!(style.as_str()));
        let _ = config::merge_write(&theme::theme_file(), &obj, &[], true);
        spawn_detached_safe("nfua-theme", &["--apply"]);
        spawn_detached_safe("nfua-frames", &["--sync-accent"]);
        notify_desktop_daemon_reload();
    }

    pub fn set_color_mode(&mut self, idx: usize) {
        match idx {
            0 => {
                self.custom_mode_open = false;
                self.apps_mode = ThemeMode::Light;
                self.shell_mode = ThemeMode::Light;
                self.write_theme_file();
            }
            1 => {
                self.custom_mode_open = false;
                self.apps_mode = ThemeMode::Dark;
                self.shell_mode = ThemeMode::Dark;
                self.write_theme_file();
            }
            _ => {
                self.custom_mode_open = true;
            }
        }
    }

    pub fn set_shell_mode(&mut self, mode: ThemeMode) {
        self.custom_mode_open = true;
        self.shell_mode = mode;
        self.write_theme_file();
    }

    pub fn set_apps_mode(&mut self, mode: ThemeMode) {
        self.custom_mode_open = true;
        self.apps_mode = mode;
        self.write_theme_file();
    }

    pub fn set_palette_target(&mut self, target: PaletteTarget) {
        self.palette_target = target;
        self.status_msg.clear();
    }

    /// Pick a color for the active `palette_target`:
    /// - `None` => Reset to default
    /// - `Some("follow")` => Follow shell accent (Frames / Taskbar)
    /// - `Some("#rrggbb")` => Set explicit hex color
    pub fn pick_palette_color(&mut self, choice: Option<&str>) {
        match self.palette_target {
            PaletteTarget::Accent => {
                let next = choice
                    .and_then(theme::parse_hex)
                    .unwrap_or_else(|| DEFAULT_ACCENT.to_string());
                self.accent = next;
                self.write_theme_file();
                spawn_detached_safe("nfua-frames", &["--sync-accent"]);
            }
            PaletteTarget::Frames => {
                let fpath = app_cfg_path("frames");
                match choice {
                    Some("follow") => {
                        self.frames_follow_accent = true;
                        let _ = write_dotted(&fpath, "title_follow_accent", json!(true));
                        spawn_detached_safe("nfua-frames", &["--set", "title_follow_accent", "true"]);
                    }
                    None => {
                        self.frames_follow_accent = false;
                        self.frames_title_active = "#000000".into();
                        let _ = write_dotted_batch(
                            &fpath,
                            &[
                                ("title_follow_accent", json!(false)),
                                ("title_active", json!("#000000")),
                            ],
                        );
                        spawn_detached_safe(
                            "nfua-frames",
                            &["--set", "title_follow_accent", "false", "title_active", "default"],
                        );
                    }
                    Some(hex) => {
                        if let Some(norm) = theme::parse_hex(hex) {
                            self.frames_follow_accent = false;
                            self.frames_title_active = norm.clone();
                            let _ = write_dotted_batch(
                                &fpath,
                                &[
                                    ("title_follow_accent", json!(false)),
                                    ("title_active", json!(norm)),
                                ],
                            );
                            spawn_detached_safe(
                                "nfua-frames",
                                &[
                                    "--set",
                                    "title_follow_accent",
                                    "false",
                                    "title_active",
                                    &self.frames_title_active,
                                ],
                            );
                        }
                    }
                }
            }
            PaletteTarget::Taskbar => {
                let tpath = app_cfg_path("taskbar");
                match choice {
                    None => {
                        self.taskbar_accent_on = false;
                        self.taskbar_accent_color = None;
                        let _ = write_dotted_batch(
                            &tpath,
                            &[("accent", json!(false)), ("colors.accent", Value::Null)],
                        );
                        spawn_detached_safe(
                            "nfua-taskbar",
                            &["--set", "accent=false", "colors.accent=null"],
                        );
                    }
                    Some("follow") => {
                        self.taskbar_accent_on = true;
                        self.taskbar_accent_color = None;
                        let _ = write_dotted_batch(
                            &tpath,
                            &[("accent", json!(true)), ("colors.accent", Value::Null)],
                        );
                        spawn_detached_safe(
                            "nfua-taskbar",
                            &["--set", "accent=true", "colors.accent=null"],
                        );
                    }
                    Some(hex) => {
                        if let Some(norm) = theme::parse_hex(hex) {
                            self.taskbar_accent_on = true;
                            self.taskbar_accent_color = Some(norm.clone());
                            let _ = write_dotted_batch(
                                &tpath,
                                &[("accent", json!(true)), ("colors.accent", json!(norm))],
                            );
                            let arg = format!("colors.accent={norm}");
                            spawn_detached_safe("nfua-taskbar", &["--set", "accent=true", &arg]);
                        }
                    }
                }
            }
        }
    }

    pub fn set_rounded_corners(&mut self, on: bool) {
        if !on && self.frames_corner_radius > 0 {
            write_remembered_radius(self.frames_corner_radius);
        }
        let val = if on {
            read_remembered_radius().unwrap_or(DEFAULT_RADIUS)
        } else {
            0
        };
        self.frames_corner_radius = val;
        let _ = write_dotted(&app_cfg_path("frames"), "corner_radius", json!(val));
        let s = val.to_string();
        spawn_detached_safe("nfua-frames", &["--set", "corner_radius", &s]);
    }

    pub fn set_buttons_left(&mut self, on: bool) {
        let side = if on { "left" } else { "right" };
        self.frames_button_side = side.into();
        let _ = write_dotted(&app_cfg_path("frames"), "button_side", json!(side));
        spawn_detached_safe("nfua-frames", &["--set", "button_side", side]);
    }

    pub fn set_taskbar_style(&mut self, style: &str) {
        if style != "classic" && style != "modern" {
            return;
        }
        self.taskbar_style = style.into();
        let _ = write_dotted(&app_cfg_path("taskbar"), "style", json!(style));
        let arg = format!("style={style}");
        spawn_detached_safe("nfua-taskbar", &["--set", &arg]);
    }

    pub fn set_taskbar_alignment(&mut self, align: &str) {
        if align != "left" && align != "center" {
            return;
        }
        self.taskbar_alignment = align.into();
        let _ = write_dotted(&app_cfg_path("taskbar"), "alignment", json!(align));
        let arg = format!("alignment={align}");
        spawn_detached_safe("nfua-taskbar", &["--set", &arg]);
    }

    pub fn apply_look_preset(&mut self, preset_id: &str) {
        let (tb_style, tb_align, btn_side, want_round) = match preset_id {
            "classic" => ("classic", "left", "right", false),
            "modern" => ("modern", "center", "right", true),
            "left_dock" => ("modern", "center", "left", true),
            _ => return,
        };
        self.taskbar_style = tb_style.into();
        self.taskbar_alignment = tb_align.into();
        self.frames_button_side = btn_side.into();
        let rad = if !want_round {
            if self.frames_corner_radius > 0 {
                write_remembered_radius(self.frames_corner_radius);
            }
            0
        } else if self.frames_corner_radius > 0 && self.frames_corner_radius <= 12 {
            self.frames_corner_radius
        } else {
            read_remembered_radius().unwrap_or(DEFAULT_RADIUS)
        };
        self.frames_corner_radius = rad;

        let _ = write_dotted_batch(
            &app_cfg_path("taskbar"),
            &[("style", json!(tb_style)), ("alignment", json!(tb_align))],
        );
        let _ = write_dotted_batch(
            &app_cfg_path("frames"),
            &[
                ("button_side", json!(btn_side)),
                ("corner_radius", json!(rad)),
            ],
        );
        let s1 = format!("style={tb_style}");
        let s2 = format!("alignment={tb_align}");
        spawn_detached_safe("nfua-taskbar", &["--set", &s1, &s2]);
        let rstr = rad.to_string();
        spawn_detached_safe(
            "nfua-frames",
            &["--set", "button_side", btn_side, "corner_radius", &rstr],
        );
    }

    // ---- Section 3 mutations ----

    pub fn set_icon_size(&mut self, px: i32) {
        self.icon_size = px.clamp(8, 512);
        let _ = write_dotted(&app_cfg_path("desktop"), "icon_size", json!(self.icon_size));
        notify_desktop_daemon_reload();
    }

    pub fn set_show_icons(&mut self, on: bool) {
        self.show_icons = on;
        let _ = write_dotted(&app_cfg_path("desktop"), "show_icons", json!(on));
        notify_desktop_daemon_reload();
    }

    pub fn set_auto_arrange(&mut self, on: bool) {
        self.auto_arrange = on;
        let _ = write_dotted(&app_cfg_path("desktop"), "auto_arrange", json!(on));
        notify_desktop_daemon_reload();
    }

    pub fn set_align_to_grid(&mut self, on: bool) {
        self.align_to_grid = on;
        let _ = write_dotted(&app_cfg_path("desktop"), "align_to_grid", json!(on));
        notify_desktop_daemon_reload();
    }

    pub fn set_folder_style(&mut self, style: &str) {
        if style != "classic" && style != "esports" {
            return;
        }
        self.folder_style = style.into();
        let _ = write_dotted(&app_cfg_path("explorer"), "folder_icons", json!(style));
        let settings_icon = if style == "esports" { "sharp" } else { "line" };
        let _ = write_dotted(&app_cfg_path("settings"), "icon_style", json!(settings_icon));
        let earg = format!("folder_icons={style}");
        spawn_detached_safe("nfua-explorer", &["--set", &earg]);
        let sarg = format!("icon_style={settings_icon}");
        spawn_detached_safe("nfua-settings", &["--set", &sarg]);
        notify_desktop_daemon_reload();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_desktop_icon_settings(
        &mut self,
        pc: bool,
        home: bool,
        trash: bool,
        network: bool,
        control_panel: bool,
        hide_duplicates: bool,
        shortcut_arrow: bool,
    ) {
        self.special_pc = pc;
        self.special_home = home;
        self.special_trash = trash;
        self.special_network = network;
        self.special_control_panel = control_panel;
        self.hide_duplicates = hide_duplicates;
        self.shortcut_arrow = shortcut_arrow;
        let _ = write_dotted_batch(
            &app_cfg_path("desktop"),
            &[
                ("special.pc", json!(pc)),
                ("special.home", json!(home)),
                ("special.trash", json!(trash)),
                ("special.network", json!(network)),
                ("special.control_panel", json!(control_panel)),
                ("hide_duplicates", json!(hide_duplicates)),
                ("shortcut_arrow", json!(shortcut_arrow)),
            ],
        );
        notify_desktop_daemon_reload();
    }
}

// ---------------------------------------------------------------------------
// Modern Design Tokens (C6 — Titanium Neon) & Code C Drawing Primitives
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

fn sp(logical: i32, scale: f32) -> i32 {
    ((logical as f32) * scale).round() as i32
}

fn clamp_hit(r: Rect, top: i32, bot: i32) -> Option<Rect> {
    let y0 = r.y.max(top);
    let y1 = (r.y + r.h).min(bot);
    if y1 > y0 && r.w > 0 {
        Some(Rect::new(r.x, y0, r.w, y1 - y0))
    } else {
        None
    }
}

fn push_hit(hits: &mut Vec<(HitId, Rect)>, id: HitId, r: Rect, view_h: i32, dry_run: bool) {
    if !dry_run {
        if let Some(cr) = clamp_hit(r, 0, view_h) {
            hits.push((id, cr));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DropdownKind {
    BgMode,
    WpStyle,
    SlideInterval,
    IconSize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitId {
    Dropdown(DropdownKind),
    PopupOption(DropdownKind, usize),
    BgSwatch(usize),
    BgCustomColor,
    PictureThumb(usize),
    PictureBrowse,
    HueShift(usize),
    SlideBrowseFolder,
    SlideShuffle,
    SlideNext,
    LivePreset(usize),
    PauseCovered,
    PauseBattery,
    ColorMode(usize),
    ShellMode(usize),
    AppsMode(usize),
    PaletteTarget(PaletteTarget),
    PaletteSwatch(usize),
    PaletteCustom,
    PaletteFollow,
    PaletteReset,
    UiStyle(usize),
    RoundedCorners,
    ButtonsLeft,
    TaskbarStyle(usize),
    TaskbarAlign(usize),
    LookPreset(usize),
    MoreColorSettings,
    ShowIcons,
    AutoArrange,
    AlignGrid,
    FolderStyle(usize),
    DesktopIconSettings,
    FooterLink(usize),
    CloseBtn,
}

#[derive(Debug, Clone)]
struct OpenDropdown {
    kind: DropdownKind,
    anchor: Rect,
    options: Vec<String>,
    selected: usize,
}

#[derive(Clone, Copy)]
struct FrameStyle<'a> {
    tok: &'a ModernTokens,
    scale: f32,
    view_h: i32,
    hover: Option<HitId>,
    open_dd: Option<&'a OpenDropdown>,
}

struct SegItem<'a> {
    label: &'a str,
    hit: HitId,
    active: bool,
    dot: Option<(u8, u8, u8)>,
}

fn draw_chevron(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: (u8, u8, u8), up: bool) {
    let half = (3.5 * scale).round().max(2.0) as i32;
    for d in 0..=half {
        let span = if up { d } else { half - d };
        let w = span * 2 + 1;
        surf.fill_rect(cx - span, cy - half / 2 + d, w.max(1), 1, col);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_swatch_dot(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    diam: i32,
    dot: (u8, u8, u8),
    bg_is_accent: bool,
    tok: &ModernTokens,
    scale: f32,
) {
    let r = diam / 2;
    let dx = cx - r;
    let dy = cy - r;
    fill_rounded_rect(surf, dx, dy, diam, diam, r, dot);
    let t1 = sp(1, scale).max(1);
    let luma = 0.2126 * (dot.0 as f32) + 0.7152 * (dot.1 as f32) + 0.0722 * (dot.2 as f32);
    let ring = if bg_is_accent {
        Some(tok.accent_ink)
    } else if !tok.is_light && luma < 36.0 {
        Some(tok.border_strong)
    } else if tok.is_light && luma > 224.0 {
        Some(tok.border_strong)
    } else {
        None
    };
    if let Some(rc) = ring {
        stroke_rounded_rect(surf, dx, dy, diam, diam, r, t1, rc);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_label_line(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    lpx: f32,
    role: FontRole,
    s: &str,
    col: (u8, u8, u8),
    fs: &FrameStyle<'_>,
    dry_run: bool,
) -> i32 {
    let (asc, _, lh) = text.line_metrics(lpx, fs.scale, role);
    if !dry_run && y + lh > 0 && y < fs.view_h {
        let el = text.elide_right(s, max_w, lpx, fs.scale, role);
        surf.draw_text(text, x, y + asc, x + max_w, &el, lpx, fs.scale, role, col);
    }
    lh
}

#[allow(clippy::too_many_arguments)]
fn draw_card_header(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    inner_w: i32,
    title: &str,
    subtitle: &str,
    fs: &FrameStyle<'_>,
    dry_run: bool,
) -> i32 {
    let scale = fs.scale;
    let bar_w = sp(3, scale).max(2);
    let bar_gap = sp(9, scale);
    let (asc, _, title_lh) = text.line_metrics(14.5, scale, FontRole::UiBold);
    if !dry_run && y + title_lh > 0 && y < fs.view_h {
        let bar_h = (title_lh - sp(4, scale)).max(sp(12, scale));
        let bar_y = y + (title_lh - bar_h) / 2;
        fill_rounded_rect(surf, x, bar_y, bar_w, bar_h, bar_w / 2, fs.tok.accent);
        let tx = x + bar_w + bar_gap;
        let el = text.elide_right(title, inner_w - bar_w - bar_gap, 14.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            tx,
            y + asc,
            x + inner_w,
            &el,
            14.5,
            scale,
            FontRole::UiBold,
            fs.tok.text,
        );
    }
    let sub_y = y + title_lh + sp(2, scale);
    let sub_lh = draw_label_line(
        surf,
        text,
        x + bar_w + bar_gap,
        sub_y,
        inner_w - bar_w - bar_gap,
        11.0,
        FontRole::UiRegular,
        subtitle,
        fs.tok.muted,
        fs,
        dry_run,
    );
    title_lh + sp(2, scale) + sub_lh + sp(12, scale)
}

fn draw_divider(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    fs: &FrameStyle<'_>,
    dry_run: bool,
) -> i32 {
    let h = sp(18, fs.scale);
    let t1 = sp(1, fs.scale).max(1);
    let ly = y + h / 2;
    if !dry_run && ly + t1 > 0 && ly < fs.view_h {
        surf.fill_rect(x, ly, w, t1, fs.tok.border);
    }
    h
}

#[allow(clippy::too_many_arguments)]
fn draw_modern_combo(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    value: &str,
    fs: &FrameStyle<'_>,
    hovered: bool,
    open: bool,
    dry_run: bool,
) {
    if dry_run || r.y + r.h <= 0 || r.y >= fs.view_h {
        return;
    }
    let scale = fs.scale;
    let tok = fs.tok;
    let rad = ModernTokens::radius_px(tok.r_input, r.w, r.h, scale);
    let t1 = sp(1, scale).max(1);
    let t2 = sp(2, scale).max(2);
    let bg = if hovered || open { tok.hover } else { tok.card2 };
    let bdr = if open {
        tok.accent
    } else if hovered {
        tok.border_strong
    } else {
        tok.border
    };
    let bw = if open { t2 } else { t1 };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bdr);

    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let ty = r.y + (r.h + asc - desc) / 2;
    let pad_l = sp(12, scale);
    let pad_r = sp(28, scale);
    let el = text.elide_right(value, (r.w - pad_l - pad_r).max(16), 12.0, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        r.x + pad_l,
        ty,
        r.x + r.w - pad_r + sp(4, scale),
        &el,
        12.0,
        scale,
        FontRole::UiRegular,
        tok.text,
    );
    draw_chevron(
        surf,
        r.x + r.w - sp(14, scale),
        r.y + r.h / 2,
        scale,
        if open { tok.accent } else { tok.muted },
        open,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    tok: &ModernTokens,
    scale: f32,
    hovered: bool,
    active: bool,
    enabled: bool,
    dot_col: Option<(u8, u8, u8)>,
    clip_top: i32,
    clip_bot: i32,
    dry_run: bool,
) {
    if dry_run || r.y + r.h <= clip_top || r.y >= clip_bot {
        return;
    }
    let rad = ModernTokens::radius_px(tok.r_pill, r.w, r.h, scale);
    let t1 = sp(1, scale).max(1);
    let (bg, bdr, fg) = if !enabled {
        (
            mix_rgb(tok.card, tok.canvas, 0.35),
            tok.border,
            mix_rgb(tok.muted, tok.card, 0.45),
        )
    } else if active {
        let fill = if hovered {
            mix_rgb(tok.accent, (255, 255, 255), 0.14)
        } else {
            tok.accent
        };
        (fill, fill, tok.accent_ink)
    } else if hovered {
        (tok.hover, tok.border_strong, tok.text)
    } else {
        (tok.card2, tok.border, tok.text)
    };

    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if !active || !enabled {
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, t1, bdr);
    }

    let role = if active && enabled {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let (asc, desc, _) = text.line_metrics(11.5, scale, role);
    let tw = text.measure_width(label, 11.5, scale, role);
    let diam = sp(10, scale);
    let dot_gap = sp(7, scale);
    let content_w = tw + if dot_col.is_some() { diam + dot_gap } else { 0 };
    let mut cx = r.x + ((r.w - content_w) / 2).max(sp(10, scale));
    if let Some(dc) = dot_col {
        draw_swatch_dot(surf, cx + diam / 2, r.y + r.h / 2, diam, dc, active && enabled, tok, scale);
        cx += diam + dot_gap;
    }
    let ty = r.y + (r.h + asc - desc) / 2;
    let el = text.elide_right(label, (r.x + r.w - sp(8, scale) - cx).max(12), 11.5, scale, role);
    surf.draw_text(
        text,
        cx,
        ty,
        r.x + r.w - sp(6, scale),
        &el,
        11.5,
        scale,
        role,
        fg,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_segmented_pills(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<(HitId, Rect)>,
    x: i32,
    y: i32,
    max_w: i32,
    items: &[SegItem<'_>],
    fs: &FrameStyle<'_>,
    dry_run: bool,
) -> (i32, i32) {
    let scale = fs.scale;
    let tok = fs.tok;
    let seg_h = sp(26, scale);
    let pad = sp(3, scale);
    let gap = sp(3, scale);
    let diam = sp(10, scale);
    let dot_gap = sp(6, scale);

    let widths: Vec<i32> = items
        .iter()
        .map(|it| {
            let tw = text.measure_width(it.label, 11.5, scale, FontRole::UiBold);
            let extra = if it.dot.is_some() { diam + dot_gap } else { 0 };
            (tw + extra + sp(22, scale)).max(sp(46, scale))
        })
        .collect();
    let total_w: i32 =
        pad * 2 + widths.iter().sum::<i32>() + gap * (items.len().saturating_sub(1) as i32);

    if total_w <= max_w {
        let track_h = seg_h + pad * 2;
        let track_r = Rect::new(x, y, total_w, track_h);
        if !dry_run && track_r.y + track_r.h > 0 && track_r.y < fs.view_h {
            let rad = ModernTokens::radius_px(tok.r_pill, track_r.w, track_r.h, scale);
            let track_bg = if tok.is_light { tok.card2 } else { tok.sidebar };
            let t1 = sp(1, scale).max(1);
            fill_rounded_rect(surf, track_r.x, track_r.y, track_r.w, track_r.h, rad, track_bg);
            stroke_rounded_rect(surf, track_r.x, track_r.y, track_r.w, track_r.h, rad, t1, tok.border);
        }
        let mut sx = x + pad;
        let sy = y + pad;
        for (it, &sw) in items.iter().zip(widths.iter()) {
            let sr = Rect::new(sx, sy, sw, seg_h);
            let is_hov = fs.hover == Some(it.hit);
            if !dry_run && sr.y + sr.h > 0 && sr.y < fs.view_h {
                let srad = ModernTokens::radius_px(tok.r_pill, sr.w, sr.h, scale);
                if it.active {
                    let fill = if is_hov {
                        mix_rgb(tok.accent, (255, 255, 255), 0.12)
                    } else {
                        tok.accent
                    };
                    fill_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, srad, fill);
                } else if is_hov {
                    fill_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, srad, tok.hover);
                }
                let role = if it.active {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                };
                let fg = if it.active {
                    tok.accent_ink
                } else if is_hov || it.dot.is_some() {
                    tok.text
                } else {
                    tok.muted
                };
                let (asc, desc, _) = text.line_metrics(11.5, scale, role);
                let tw = text.measure_width(it.label, 11.5, scale, role);
                let cw = tw + if it.dot.is_some() { diam + dot_gap } else { 0 };
                let mut cx = sr.x + ((sr.w - cw) / 2).max(sp(8, scale));
                if let Some(dc) = it.dot {
                    draw_swatch_dot(surf, cx + diam / 2, sr.y + sr.h / 2, diam, dc, it.active, tok, scale);
                    cx += diam + dot_gap;
                }
                surf.draw_text(
                    text,
                    cx,
                    sr.y + (sr.h + asc - desc) / 2,
                    sr.x + sr.w - sp(6, scale),
                    it.label,
                    11.5,
                    scale,
                    role,
                    fg,
                );
            }
            push_hit(hits, it.hit, sr, fs.view_h, dry_run);
            sx += sw + gap;
        }
        (total_w, track_h)
    } else {
        // Wrap cleanly onto multiple rows of full-pill buttons when narrow
        let btn_h = sp(28, scale);
        let wgap = sp(6, scale);
        let mut rx = x;
        let mut ry = y;
        let mut max_rx = x;
        for (it, &bw) in items.iter().zip(widths.iter()) {
            let clamped_w = bw.min(max_w);
            if rx > x && rx + clamped_w > x + max_w {
                rx = x;
                ry += btn_h + wgap;
            }
            let r = Rect::new(rx, ry, clamped_w, btn_h);
            draw_pill_button(
                surf,
                text,
                r,
                it.label,
                tok,
                scale,
                fs.hover == Some(it.hit),
                it.active,
                true,
                it.dot,
                0,
                fs.view_h,
                dry_run,
            );
            push_hit(hits, it.hit, r, fs.view_h, dry_run);
            rx += clamped_w + wgap;
            max_rx = max_rx.max(rx - wgap);
        }
        (max_rx - x, (ry - y) + btn_h)
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_toggle_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<(HitId, Rect)>,
    x: i32,
    y: i32,
    w: i32,
    label: &str,
    on: bool,
    hit: HitId,
    fs: &FrameStyle<'_>,
    dry_run: bool,
) -> i32 {
    let scale = fs.scale;
    let tok = fs.tok;
    let row_h = sp(30, scale);
    let sw_w = sp(38, scale);
    let sw_h = sp(20, scale);
    let row_r = Rect::new(x, y, w, row_h);
    let is_hov = fs.hover == Some(hit);

    if !dry_run && row_r.y + row_r.h > 0 && row_r.y < fs.view_h {
        if is_hov {
            let rad = ModernTokens::radius_px(8, row_r.w, row_r.h, scale);
            let hbg = mix_rgb(tok.card, tok.hover, 0.72);
            fill_rounded_rect(
                surf,
                row_r.x - sp(6, scale),
                row_r.y,
                row_r.w + sp(12, scale),
                row_r.h,
                rad,
                hbg,
            );
        }
        let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let ty = row_r.y + (row_r.h + asc - desc) / 2;
        let max_tw = (w - sw_w - sp(14, scale)).max(40);
        let el = text.elide_right(label, max_tw, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x,
            ty,
            x + max_tw,
            &el,
            12.0,
            scale,
            FontRole::UiRegular,
            tok.text,
        );
        let sx = x + w - sw_w;
        let sy = row_r.y + (row_r.h - sw_h) / 2;
        draw_toggle_switch(surf, sx, sy, sw_w, sw_h, on, tok);
    }
    push_hit(hits, hit, row_r, fs.view_h, dry_run);
    row_h
}

#[allow(clippy::too_many_arguments)]
fn draw_color_swatch(
    surf: &mut ShmSurface,
    r: Rect,
    rgb: (u8, u8, u8),
    is_cur: bool,
    is_hov: bool,
    fs: &FrameStyle<'_>,
    dry_run: bool,
) {
    if dry_run || r.y + r.h <= 0 || r.y >= fs.view_h {
        return;
    }
    let scale = fs.scale;
    let tok = fs.tok;
    let t1 = sp(1, scale).max(1);
    let t2 = sp(2, scale).max(2);
    let rad = ModernTokens::radius_px(6, r.w, r.h, scale);
    let dark_on_dark = !tok.is_light && rgb.0 < 24 && rgb.1 < 24 && rgb.2 < 24;
    let light_on_light = tok.is_light && rgb.0 > 236 && rgb.1 > 236 && rgb.2 > 236;

    if is_cur {
        // Outer accent ring + crisp bright white inner halo + rounded swatch fill
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, t2, tok.accent);
        let mid_in = t2;
        let mid_r = (rad - mid_in).max(2);
        stroke_rounded_rect(
            surf,
            r.x + mid_in,
            r.y + mid_in,
            r.w - mid_in * 2,
            r.h - mid_in * 2,
            mid_r,
            t1,
            (255, 255, 255),
        );
        let fill_in = t2 + t1;
        let fill_r = (rad - fill_in).max(1);
        fill_rounded_rect(
            surf,
            r.x + fill_in,
            r.y + fill_in,
            r.w - fill_in * 2,
            r.h - fill_in * 2,
            fill_r,
            rgb,
        );
    } else {
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, rgb);
        if is_hov {
            let hov_ring = if tok.is_light { tok.text } else { (255, 255, 255) };
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, t2, hov_ring);
        } else if dark_on_dark || light_on_light {
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, t1, tok.border_strong);
        }
    }
}

fn blit_thumb_rounded(
    surf: &mut ShmSurface,
    r: Rect,
    rad: i32,
    pix: &IconPixmap,
    view_h: i32,
) {
    if pix.w == 0 || pix.h == 0 || r.w <= 0 || r.h <= 0 {
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let max_y = view_h.min(sh);
    let rf = rad.clamp(0, (r.w.min(r.h) / 2).max(0)) as f32;
    let cx_l = r.x as f32 + rf;
    let cx_r = (r.x + r.w) as f32 - rf;
    let cy_t = r.y as f32 + rf;
    let cy_b = (r.y + r.h) as f32 - rf;
    let dst = surf.pixels_mut();

    // Aspect-fill (center-crop) so 16:9, 4:3, and portrait wallpapers never stretch or distort
    let src_w = pix.w as f32;
    let src_h = pix.h as f32;
    let dst_aspect = r.w as f32 / r.h as f32;
    let src_aspect = src_w / src_h;
    let (crop_x, crop_y, crop_w, crop_h) = if src_aspect > dst_aspect {
        let cw = src_h * dst_aspect;
        ((src_w - cw) * 0.5, 0.0, cw, src_h)
    } else {
        let ch = src_w / dst_aspect;
        (0.0, (src_h - ch) * 0.5, src_w, ch)
    };

    for dy in 0..r.h {
        let py = r.y + dy;
        if py < 0 || py >= max_y {
            continue;
        }
        let fy = py as f32 + 0.5;
        let cdy = if fy < cy_t {
            cy_t - fy
        } else if fy > cy_b {
            fy - cy_b
        } else {
            0.0
        };
        let sy = (crop_y + ((dy as f32 + 0.5) / r.h as f32) * crop_h)
            .clamp(0.0, src_h - 1.0) as u32;
        for dx in 0..r.w {
            let px = r.x + dx;
            if px < 0 || px >= sw {
                continue;
            }
            if cdy > 0.0 {
                let fx = px as f32 + 0.5;
                let cdx = if fx < cx_l {
                    cx_l - fx
                } else if fx > cx_r {
                    fx - cx_r
                } else {
                    0.0
                };
                if cdx > 0.0 && (cdx * cdx + cdy * cdy).sqrt() > rf {
                    continue;
                }
            }
            let sx = (crop_x + ((dx as f32 + 0.5) / r.w as f32) * crop_w)
                .clamp(0.0, src_w - 1.0) as u32;
            let si = ((sy * pix.w + sx) * 4) as usize;
            let di = ((py as usize) * (sw as usize) + (px as usize)) * 4;
            if di + 3 < dst.len() && si + 3 < pix.rgba.len() {
                dst[di] = pix.rgba[si + 2];
                dst[di + 1] = pix.rgba[si + 1];
                dst[di + 2] = pix.rgba[si];
                dst[di + 3] = 255;
            }
        }
    }
}

fn load_thumb_cached<'a>(
    cache: &'a mut HashMap<PathBuf, Option<IconPixmap>>,
    path: &Path,
    w: u32,
    h: u32,
) -> Option<&'a IconPixmap> {
    if !cache.contains_key(path) {
        let target = w.max(h).max(64);
        let pix = fs::read(path)
            .ok()
            .and_then(|bytes| decode_png_bytes(&bytes, target))
            .or_else(|| {
                crate::wallpaper::decode_thumbnail_rgba(path, target).map(|(pw, ph, rgba)| {
                    IconPixmap {
                        w: pw,
                        h: ph,
                        rgba,
                    }
                })
            });
        cache.insert(path.to_path_buf(), pix);
    }
    cache.get(path).and_then(|o| o.as_ref())
}

// ---------------------------------------------------------------------------
// 4 Elevated Cards (Dry-Run Measure + Crisp Render)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_card_background(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &PersonalizeState,
    thumbs: &mut HashMap<PathBuf, Option<IconPixmap>>,
    hits: &mut Vec<(HitId, Rect)>,
    fs: &FrameStyle<'_>,
    x: i32,
    y_start: i32,
    inner_w: i32,
    dry_run: bool,
) -> i32 {
    let scale = fs.scale;
    let tok = fs.tok;
    let mut y = y_start;

    y += draw_card_header(
        surf,
        text,
        x,
        y,
        inner_w,
        "Background & Live Wallpaper",
        "Wallpaper source, display fit, and zero-overhead live desktop scenes",
        fs,
        dry_run,
    );

    let combo_w = sp(240, scale).min(inner_w);
    let combo_h = sp(30, scale);
    let btn_h = sp(28, scale);

    // Background mode dropdown
    y += draw_label_line(
        surf,
        text,
        x,
        y,
        inner_w,
        11.5,
        FontRole::UiRegular,
        "Background mode",
        tok.muted,
        fs,
        dry_run,
    ) + sp(5, scale);

    let bg_mode_r = Rect::new(x, y, combo_w, combo_h);
    let bg_mode_label = WP_MODES
        .iter()
        .find(|(k, _)| *k == st.wp_mode.as_str())
        .map(|(_, l)| *l)
        .unwrap_or("Solid color");
    draw_modern_combo(
        surf,
        text,
        bg_mode_r,
        bg_mode_label,
        fs,
        fs.hover == Some(HitId::Dropdown(DropdownKind::BgMode)),
        fs.open_dd.is_some_and(|d| d.kind == DropdownKind::BgMode),
        dry_run,
    );
    push_hit(hits, HitId::Dropdown(DropdownKind::BgMode), bg_mode_r, fs.view_h, dry_run);
    y += combo_h + sp(12, scale);

    match st.wp_mode.as_str() {
        "color" => {
            y += draw_label_line(
                surf,
                text,
                x,
                y,
                inner_w,
                11.5,
                FontRole::UiRegular,
                "Choose your background color",
                tok.muted,
                fs,
                dry_run,
            ) + sp(6, scale);

            let sw_gap = sp(5, scale);
            let sw_sz = sp(32, scale).min((inner_w - 7 * sw_gap) / 8).max(sp(20, scale));
            for (i, hex) in BG_COLORS.iter().enumerate() {
                let col_i = (i % 8) as i32;
                let row_i = (i / 8) as i32;
                let r = Rect::new(
                    x + col_i * (sw_sz + sw_gap),
                    y + row_i * (sw_sz + sw_gap),
                    sw_sz,
                    sw_sz,
                );
                let chosen = st.wp_color.eq_ignore_ascii_case(hex);
                let is_hov = fs.hover == Some(HitId::BgSwatch(i));
                let rgb = theme::hex_to_rgb(hex).unwrap_or((0, 0, 0));
                draw_color_swatch(surf, r, rgb, chosen, is_hov, fs, dry_run);
                push_hit(hits, HitId::BgSwatch(i), r, fs.view_h, dry_run);
            }
            y += 3 * sw_sz + 2 * sw_gap + sp(10, scale);

            let btn_w = sp(124, scale);
            let btn_r = Rect::new(x, y, btn_w, btn_h);
            draw_pill_button(
                surf,
                text,
                btn_r,
                "Custom color...",
                tok,
                scale,
                fs.hover == Some(HitId::BgCustomColor),
                false,
                true,
                theme::hex_to_rgb(&st.wp_color),
                0,
                fs.view_h,
                dry_run,
            );
            push_hit(hits, HitId::BgCustomColor, btn_r, fs.view_h, dry_run);
            y += btn_h + sp(6, scale);
        }
        "picture" => {
            y += draw_label_line(
                surf,
                text,
                x,
                y,
                inner_w,
                11.5,
                FontRole::UiRegular,
                "Choose your picture",
                tok.muted,
                fs,
                dry_run,
            ) + sp(6, scale);

            let tgap = sp(6, scale);
            let tw = ((inner_w - 4 * tgap) / 5).clamp(sp(60, scale), sp(128, scale));
            let th_px = (tw * 9 / 16).max(sp(44, scale));
            let count = st.avail_pictures.len().min(10);
            if count > 0 {
                let rows = count.div_ceil(5) as i32;
                let t1 = sp(1, scale).max(1);
                let t2 = sp(2, scale).max(2);
                let rad = ModernTokens::radius_px(8, tw, th_px, scale);
                for (idx, p) in st.avail_pictures.iter().take(10).enumerate() {
                    let c = (idx % 5) as i32;
                    let rw = (idx / 5) as i32;
                    let r = Rect::new(x + c * (tw + tgap), y + rw * (th_px + tgap), tw, th_px);
                    let chosen = !st.wp_image.is_empty() && Path::new(&st.wp_image) == p.as_path();
                    let is_hov = fs.hover == Some(HitId::PictureThumb(idx));
                    if !dry_run && r.y + r.h > 0 && r.y < fs.view_h {
                        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, tok.card2);
                        if let Some(pix) = load_thumb_cached(thumbs, p, tw as u32, th_px as u32) {
                            blit_thumb_rounded(surf, r, rad, pix, fs.view_h);
                        } else {
                            let stem = p
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("Image");
                            let el = text.elide_right(stem, r.w - sp(10, scale), 9.5, scale, FontRole::UiRegular);
                            let (a, d, _) = text.line_metrics(9.5, scale, FontRole::UiRegular);
                            surf.draw_text(
                                text,
                                r.x + sp(5, scale),
                                r.y + (r.h + a - d) / 2,
                                r.x + r.w - sp(5, scale),
                                &el,
                                9.5,
                                scale,
                                FontRole::UiRegular,
                                tok.muted,
                            );
                        }
                        if chosen {
                            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, t2, tok.accent);
                            stroke_rounded_rect(
                                surf,
                                r.x + t2,
                                r.y + t2,
                                r.w - t2 * 2,
                                r.h - t2 * 2,
                                (rad - t2).max(2),
                                t1,
                                (255, 255, 255),
                            );
                        } else if is_hov {
                            let hc = if tok.is_light { tok.text } else { (255, 255, 255) };
                            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, t2, hc);
                        } else {
                            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, t1, tok.border);
                        }
                    }
                    push_hit(hits, HitId::PictureThumb(idx), r, fs.view_h, dry_run);
                }
                y += rows * th_px + (rows - 1).max(0) * tgap + sp(10, scale);
            }

            // Browse... + Choose a fit side-by-side (wrap if narrow)
            let br_w = sp(104, scale);
            let fit_lbl_w = text.measure_width("Fit", 11.5, scale, FontRole::UiRegular);
            let fit_w = sp(148, scale);
            let br_r = Rect::new(x, y, br_w, combo_h);
            draw_pill_button(
                surf,
                text,
                br_r,
                "Browse...",
                tok,
                scale,
                fs.hover == Some(HitId::PictureBrowse),
                false,
                true,
                None,
                0,
                fs.view_h,
                dry_run,
            );
            push_hit(hits, HitId::PictureBrowse, br_r, fs.view_h, dry_run);

            let fit_lbl = WP_STYLES
                .iter()
                .find(|(k, _)| *k == st.wp_style.as_str())
                .map(|(_, l)| *l)
                .unwrap_or("Fill");
            if br_w + sp(14, scale) + fit_lbl_w + sp(8, scale) + fit_w <= inner_w {
                let fx = x + br_w + sp(14, scale);
                let (a, d, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
                if !dry_run && y + combo_h > 0 && y < fs.view_h {
                    surf.draw_text(
                        text,
                        fx,
                        y + (combo_h + a - d) / 2,
                        fx + fit_lbl_w + 4,
                        "Fit",
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        tok.muted,
                    );
                }
                let fit_r = Rect::new(fx + fit_lbl_w + sp(8, scale), y, fit_w, combo_h);
                draw_modern_combo(
                    surf,
                    text,
                    fit_r,
                    fit_lbl,
                    fs,
                    fs.hover == Some(HitId::Dropdown(DropdownKind::WpStyle)),
                    fs.open_dd.is_some_and(|d| d.kind == DropdownKind::WpStyle),
                    dry_run,
                );
                push_hit(hits, HitId::Dropdown(DropdownKind::WpStyle), fit_r, fs.view_h, dry_run);
                y += combo_h + sp(10, scale);
            } else {
                y += combo_h + sp(8, scale);
                y += draw_label_line(
                    surf,
                    text,
                    x,
                    y,
                    inner_w,
                    11.5,
                    FontRole::UiRegular,
                    "Choose a fit",
                    tok.muted,
                    fs,
                    dry_run,
                ) + sp(4, scale);
                let fit_r = Rect::new(x, y, combo_w, combo_h);
                draw_modern_combo(
                    surf,
                    text,
                    fit_r,
                    fit_lbl,
                    fs,
                    fs.hover == Some(HitId::Dropdown(DropdownKind::WpStyle)),
                    fs.open_dd.is_some_and(|d| d.kind == DropdownKind::WpStyle),
                    dry_run,
                );
                push_hit(hits, HitId::Dropdown(DropdownKind::WpStyle), fit_r, fs.view_h, dry_run);
                y += combo_h + sp(10, scale);
            }

            // Ambient hue shift pill bar
            y += draw_label_line(
                surf,
                text,
                x,
                y,
                inner_w,
                11.5,
                FontRole::UiRegular,
                "Ambient hue shift",
                tok.muted,
                fs,
                dry_run,
            ) + sp(5, scale);
            let hue_items: Vec<SegItem<'_>> = HUE_SHIFT_MODES
                .iter()
                .enumerate()
                .map(|(idx, (k, lbl))| SegItem {
                    label: lbl,
                    hit: HitId::HueShift(idx),
                    active: st.hue_shift == *k,
                    dot: None,
                })
                .collect();
            let (_, sh) = draw_segmented_pills(surf, text, hits, x, y, inner_w, &hue_items, fs, dry_run);
            y += sh + sp(6, scale);
        }
        "slideshow" => {
            let folder_txt = if st.slide_folder.is_empty() {
                "No folder selected"
            } else {
                st.slide_folder.as_str()
            };
            let btn_w = sp(124, scale);
            let path_r = Rect::new(x, y, (inner_w - btn_w - sp(8, scale)).max(sp(120, scale)), combo_h);
            if !dry_run && path_r.y + path_r.h > 0 && path_r.y < fs.view_h {
                let rad = ModernTokens::radius_px(tok.r_input, path_r.w, path_r.h, scale);
                let t1 = sp(1, scale).max(1);
                fill_rounded_rect(surf, path_r.x, path_r.y, path_r.w, path_r.h, rad, tok.card2);
                stroke_rounded_rect(surf, path_r.x, path_r.y, path_r.w, path_r.h, rad, t1, tok.border);
                let (a, d, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
                let el = text.elide_right(folder_txt, path_r.w - sp(18, scale), 11.5, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    path_r.x + sp(10, scale),
                    path_r.y + (path_r.h + a - d) / 2,
                    path_r.x + path_r.w - sp(8, scale),
                    &el,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
            }
            let fb_r = Rect::new(x + inner_w - btn_w, y, btn_w, combo_h);
            draw_pill_button(
                surf,
                text,
                fb_r,
                "Browse folder...",
                tok,
                scale,
                fs.hover == Some(HitId::SlideBrowseFolder),
                false,
                true,
                None,
                0,
                fs.view_h,
                dry_run,
            );
            push_hit(hits, HitId::SlideBrowseFolder, fb_r, fs.view_h, dry_run);
            y += combo_h + sp(10, scale);

            // Interval dropdown + Next picture pill
            let iv_w = sp(148, scale).min(inner_w - sp(120, scale));
            let iv_r = Rect::new(x, y, iv_w, combo_h);
            let iv_lbl = SLIDE_INTERVALS
                .iter()
                .find(|(m, _)| *m == st.slide_interval_min)
                .map(|(_, l)| l.to_string())
                .unwrap_or_else(|| format!("{} min", st.slide_interval_min));
            draw_modern_combo(
                surf,
                text,
                iv_r,
                &iv_lbl,
                fs,
                fs.hover == Some(HitId::Dropdown(DropdownKind::SlideInterval)),
                fs.open_dd.is_some_and(|d| d.kind == DropdownKind::SlideInterval),
                dry_run,
            );
            push_hit(hits, HitId::Dropdown(DropdownKind::SlideInterval), iv_r, fs.view_h, dry_run);

            let np_w = sp(112, scale);
            let np_r = Rect::new(iv_r.x + iv_r.w + sp(8, scale), y, np_w, combo_h);
            draw_pill_button(
                surf,
                text,
                np_r,
                "Next picture",
                tok,
                scale,
                fs.hover == Some(HitId::SlideNext),
                false,
                !st.slide_folder.is_empty(),
                None,
                0,
                fs.view_h,
                dry_run,
            );
            if !st.slide_folder.is_empty() {
                push_hit(hits, HitId::SlideNext, np_r, fs.view_h, dry_run);
            }
            y += combo_h + sp(8, scale);

            // Shuffle toggle row
            y += draw_toggle_row(
                surf,
                text,
                hits,
                x,
                y,
                inner_w,
                "Shuffle slideshow order",
                st.slide_shuffle,
                HitId::SlideShuffle,
                fs,
                dry_run,
            ) + sp(8, scale);

            y += draw_label_line(
                surf,
                text,
                x,
                y,
                inner_w,
                11.5,
                FontRole::UiRegular,
                "Choose a fit",
                tok.muted,
                fs,
                dry_run,
            ) + sp(5, scale);
            let fit_r = Rect::new(x, y, combo_w, combo_h);
            let fit_lbl = WP_STYLES
                .iter()
                .find(|(k, _)| *k == st.wp_style.as_str())
                .map(|(_, l)| *l)
                .unwrap_or("Fill");
            draw_modern_combo(
                surf,
                text,
                fit_r,
                fit_lbl,
                fs,
                fs.hover == Some(HitId::Dropdown(DropdownKind::WpStyle)),
                fs.open_dd.is_some_and(|d| d.kind == DropdownKind::WpStyle),
                dry_run,
            );
            push_hit(hits, HitId::Dropdown(DropdownKind::WpStyle), fit_r, fs.view_h, dry_run);
            y += combo_h + sp(6, scale);
        }
        _ => {}
    }

    // Live wallpaper scene selector & auto-pause pill toggles (always accessible inside Card 1)
    if st.wp_mode != "live" {
        y += draw_divider(surf, x, y, inner_w, fs, dry_run);
    }

    y += draw_label_line(
        surf,
        text,
        x,
        y,
        inner_w,
        11.5,
        FontRole::UiRegular,
        "Live wallpaper scene",
        tok.muted,
        fs,
        dry_run,
    ) + sp(6, scale);

    let live_items: Vec<SegItem<'_>> = LIVE_PRESETS
        .iter()
        .enumerate()
        .map(|(idx, (k, lbl))| SegItem {
            label: lbl,
            hit: HitId::LivePreset(idx),
            active: st.live_mode == *k,
            dot: None,
        })
        .collect();
    let (_, lh_seg) = draw_segmented_pills(surf, text, hits, x, y, inner_w, &live_items, fs, dry_run);
    y += lh_seg + sp(8, scale);

    y += draw_toggle_row(
        surf,
        text,
        hits,
        x,
        y,
        inner_w,
        "Pause when covered",
        st.pause_on_covered,
        HitId::PauseCovered,
        fs,
        dry_run,
    ) + sp(2, scale);

    y += draw_toggle_row(
        surf,
        text,
        hits,
        x,
        y,
        inner_w,
        "Pause on battery",
        st.pause_on_battery,
        HitId::PauseBattery,
        fs,
        dry_run,
    ) + sp(6, scale);

    y += draw_label_line(
        surf,
        text,
        x,
        y,
        inner_w,
        10.5,
        FontRole::UiRegular,
        "Auto-pauses at 0.00% CPU in fullscreen, Game Mode, Lock Screen, or covered windows.",
        tok.muted,
        fs,
        dry_run,
    );

    y - y_start
}

#[allow(clippy::too_many_arguments)]
fn draw_card_colors(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &PersonalizeState,
    hits: &mut Vec<(HitId, Rect)>,
    fs: &FrameStyle<'_>,
    x: i32,
    y_start: i32,
    inner_w: i32,
    dry_run: bool,
) -> i32 {
    let scale = fs.scale;
    let tok = fs.tok;
    let mut y = y_start;

    y += draw_card_header(
        surf,
        text,
        x,
        y,
        inner_w,
        "Colors & Theme",
        "Appearance mode, accent palette, and active surface tints",
        fs,
        dry_run,
    );

    // Light | Dark | Custom segmented selector
    y += draw_label_line(
        surf,
        text,
        x,
        y,
        inner_w,
        11.5,
        FontRole::UiRegular,
        "Choose your color",
        tok.muted,
        fs,
        dry_run,
    ) + sp(6, scale);

    let cm_idx = st.color_mode_index();
    let mode_items = [
        SegItem {
            label: "Light",
            hit: HitId::ColorMode(0),
            active: cm_idx == 0,
            dot: None,
        },
        SegItem {
            label: "Dark",
            hit: HitId::ColorMode(1),
            active: cm_idx == 1,
            dot: None,
        },
        SegItem {
            label: "Custom",
            hit: HitId::ColorMode(2),
            active: cm_idx == 2,
            dot: None,
        },
    ];
    let (_, mh) = draw_segmented_pills(surf, text, hits, x, y, inner_w, &mode_items, fs, dry_run);
    y += mh + sp(10, scale);

    if st.custom_mode_open {
        let shell_items = [
            SegItem {
                label: "Light",
                hit: HitId::ShellMode(0),
                active: st.shell_mode == ThemeMode::Light,
                dot: None,
            },
            SegItem {
                label: "Dark",
                hit: HitId::ShellMode(1),
                active: st.shell_mode == ThemeMode::Dark,
                dot: None,
            },
        ];
        let apps_items = [
            SegItem {
                label: "Light",
                hit: HitId::AppsMode(0),
                active: st.apps_mode == ThemeMode::Light,
                dot: None,
            },
            SegItem {
                label: "Dark",
                hit: HitId::AppsMode(1),
                active: st.apps_mode == ThemeMode::Dark,
                dot: None,
            },
        ];

        for (lbl, items) in [
            ("Default shell mode", &shell_items[..]),
            ("Default app mode", &apps_items[..]),
        ] {
            let lw = text.measure_width(lbl, 11.5, scale, FontRole::UiRegular);
            let seg_est = sp(140, scale);
            if lw + sp(12, scale) + seg_est <= inner_w {
                let (_, sh) = draw_segmented_pills(
                    surf,
                    text,
                    hits,
                    x + lw + sp(12, scale),
                    y,
                    inner_w - lw - sp(12, scale),
                    items,
                    fs,
                    dry_run,
                );
                let (a, d, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
                if !dry_run && y + sh > 0 && y < fs.view_h {
                    surf.draw_text(
                        text,
                        x,
                        y + (sh + a - d) / 2,
                        x + lw + 4,
                        lbl,
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        tok.text,
                    );
                }
                y += sh + sp(6, scale);
            } else {
                y += draw_label_line(surf, text, x, y, inner_w, 11.5, FontRole::UiRegular, lbl, tok.text, fs, dry_run)
                    + sp(4, scale);
                let (_, sh) = draw_segmented_pills(surf, text, hits, x, y, inner_w, items, fs, dry_run);
                y += sh + sp(8, scale);
            }
        }
        y += sp(4, scale);
    }

    // Pill segmented target switcher (Accent colour | Window frames | Taskbar) with swatch dots
    y += draw_label_line(
        surf,
        text,
        x,
        y,
        inner_w,
        11.5,
        FontRole::UiRegular,
        "Colour palette target",
        tok.muted,
        fs,
        dry_run,
    ) + sp(6, scale);

    let tgt_items = [
        SegItem {
            label: "Accent colour",
            hit: HitId::PaletteTarget(PaletteTarget::Accent),
            active: st.palette_target == PaletteTarget::Accent,
            dot: Some(st.target_bar_color(PaletteTarget::Accent)),
        },
        SegItem {
            label: "Window frames",
            hit: HitId::PaletteTarget(PaletteTarget::Frames),
            active: st.palette_target == PaletteTarget::Frames,
            dot: Some(st.target_bar_color(PaletteTarget::Frames)),
        },
        SegItem {
            label: "Taskbar",
            hit: HitId::PaletteTarget(PaletteTarget::Taskbar),
            active: st.palette_target == PaletteTarget::Taskbar,
            dot: Some(st.target_bar_color(PaletteTarget::Taskbar)),
        },
    ];
    let (_, th) = draw_segmented_pills(surf, text, hits, x, y, inner_w, &tgt_items, fs, dry_run);
    y += th + sp(6, scale);

    // Live target subtitle
    let sub = st.target_subtitle();
    y += draw_label_line(
        surf,
        text,
        x,
        y,
        inner_w,
        11.0,
        FontRole::UiRegular,
        &sub,
        tok.muted,
        fs,
        dry_run,
    ) + sp(10, scale);

    // 37-swatch rounded grid (9 cols x 4 rows + Pure Black)
    let pgap = sp(5, scale);
    let psw = sp(34, scale).min((inner_w - 8 * pgap) / 9).max(sp(20, scale));
    let cur_col = st.target_current_color();
    for (i, hex) in PALETTE_SWATCHES.iter().enumerate() {
        let col_i = (i % 9) as i32;
        let row_i = (i / 9) as i32;
        let r = Rect::new(
            x + col_i * (psw + pgap),
            y + row_i * (psw + pgap),
            psw,
            psw,
        );
        let is_cur = cur_col
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(hex));
        let is_hov = fs.hover == Some(HitId::PaletteSwatch(i));
        let rgb = theme::hex_to_rgb(hex).unwrap_or((0, 0, 0));
        draw_color_swatch(surf, r, rgb, is_cur, is_hov, fs, dry_run);
        push_hit(hits, HitId::PaletteSwatch(i), r, fs.view_h, dry_run);
    }
    y += 5 * psw + 4 * pgap + sp(12, scale);

    // Action row: Custom colour... | [Follow accent] | Reset to default (wrapped full pills)
    let btn_h = sp(28, scale);
    let bgap = sp(8, scale);
    let mut actions: Vec<(&str, HitId, bool, Option<(u8, u8, u8)>)> = vec![(
        "Custom colour...",
        HitId::PaletteCustom,
        true,
        Some(st.target_bar_color(st.palette_target)),
    )];
    if st.palette_target != PaletteTarget::Accent {
        actions.push(("Follow accent", HitId::PaletteFollow, st.can_follow_target(), None));
    }
    actions.push(("Reset to default", HitId::PaletteReset, st.can_reset_target(), None));

    let mut bx = x;
    let mut by = y;
    for (lbl, hid, en, dot) in actions {
        let extra = if dot.is_some() { sp(16, scale) } else { 0 };
        let bw = (text.measure_width(lbl, 11.5, scale, FontRole::UiRegular) + sp(28, scale) + extra)
            .min(inner_w);
        if bx > x && bx + bw > x + inner_w {
            bx = x;
            by += btn_h + bgap;
        }
        let r = Rect::new(bx, by, bw, btn_h);
        draw_pill_button(
            surf,
            text,
            r,
            lbl,
            tok,
            scale,
            fs.hover == Some(hid),
            false,
            en,
            dot,
            0,
            fs.view_h,
            dry_run,
        );
        if en {
            push_hit(hits, hid, r, fs.view_h, dry_run);
        }
        bx += bw + bgap;
    }
    y = by + btn_h;

    y - y_start
}

#[allow(clippy::too_many_arguments)]
fn draw_card_shell_style(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &PersonalizeState,
    hits: &mut Vec<(HitId, Rect)>,
    fs: &FrameStyle<'_>,
    x: i32,
    y_start: i32,
    inner_w: i32,
    dry_run: bool,
) -> i32 {
    let scale = fs.scale;
    let tok = fs.tok;
    let mut y = y_start;

    y += draw_card_header(
        surf,
        text,
        x,
        y,
        inner_w,
        "Shell & Window Style",
        "Menu & flyout surface style, taskbar layout, presets, and window chrome",
        fs,
        dry_run,
    );

    // NEW: Menu & Flyout Style 1-click pill switcher: Classic | Modern (Titanium Neon)
    y += draw_label_line(
        surf,
        text,
        x,
        y,
        inner_w,
        11.5,
        FontRole::UiRegular,
        "Menu & Flyout Style",
        tok.muted,
        fs,
        dry_run,
    ) + sp(6, scale);

    let style_items = [
        SegItem {
            label: "Classic",
            hit: HitId::UiStyle(0),
            active: st.ui_style == UiStyle::Classic,
            dot: None,
        },
        SegItem {
            label: "Modern (Titanium Neon)",
            hit: HitId::UiStyle(1),
            active: st.ui_style == UiStyle::Modern,
            dot: None,
        },
    ];
    let (_, sth) = draw_segmented_pills(surf, text, hits, x, y, inner_w, &style_items, fs, dry_run);
    y += sth + sp(5, scale);

    y += draw_label_line(
        surf,
        text,
        x,
        y,
        inner_w,
        10.5,
        FontRole::UiRegular,
        "Switches context menus, flyouts, Search, and Action Center live.",
        tok.muted,
        fs,
        dry_run,
    ) + sp(12, scale);

    // Taskbar full-pill segmented selectors: [Classic | Modern]  [Left | Centered]
    y += draw_label_line(
        surf,
        text,
        x,
        y,
        inner_w,
        11.5,
        FontRole::UiRegular,
        "Taskbar",
        tok.muted,
        fs,
        dry_run,
    ) + sp(6, scale);

    let tb_style_items = [
        SegItem {
            label: "Classic",
            hit: HitId::TaskbarStyle(0),
            active: st.taskbar_style == "classic",
            dot: None,
        },
        SegItem {
            label: "Modern",
            hit: HitId::TaskbarStyle(1),
            active: st.taskbar_style == "modern",
            dot: None,
        },
    ];
    let tb_align_items = [
        SegItem {
            label: "Left",
            hit: HitId::TaskbarAlign(0),
            active: st.taskbar_alignment == "left",
            dot: None,
        },
        SegItem {
            label: "Centered",
            hit: HitId::TaskbarAlign(1),
            active: st.taskbar_alignment == "center",
            dot: None,
        },
    ];
    let (w1, h1) = draw_segmented_pills(surf, text, hits, x, y, inner_w, &tb_style_items, fs, dry_run);
    let gap_tb = sp(10, scale);
    let align_est = sp(156, scale);
    if w1 + gap_tb + align_est <= inner_w {
        let (_, h2) = draw_segmented_pills(
            surf,
            text,
            hits,
            x + w1 + gap_tb,
            y,
            inner_w - w1 - gap_tb,
            &tb_align_items,
            fs,
            dry_run,
        );
        y += h1.max(h2) + sp(12, scale);
    } else {
        y += h1 + sp(6, scale);
        let (_, h2) = draw_segmented_pills(surf, text, hits, x, y, inner_w, &tb_align_items, fs, dry_run);
        y += h2 + sp(12, scale);
    }

    // Look presets full-pill buttons
    y += draw_label_line(
        surf,
        text,
        x,
        y,
        inner_w,
        11.5,
        FontRole::UiRegular,
        "Look presets",
        tok.muted,
        fs,
        dry_run,
    ) + sp(6, scale);

    let act_p = st.active_preset();
    let btn_h = sp(28, scale);
    let bgap = sp(8, scale);
    let mut px = x;
    let mut py = y;
    for (idx, (pid, lbl)) in [
        ("classic", "Classic Desktop"),
        ("modern", "Modern Centered"),
        ("left_dock", "Left-Control Dock"),
    ]
    .iter()
    .enumerate()
    {
        let bw = (text.measure_width(lbl, 11.5, scale, FontRole::UiBold) + sp(26, scale)).min(inner_w);
        if px > x && px + bw > x + inner_w {
            px = x;
            py += btn_h + bgap;
        }
        let r = Rect::new(px, py, bw, btn_h);
        draw_pill_button(
            surf,
            text,
            r,
            lbl,
            tok,
            scale,
            fs.hover == Some(HitId::LookPreset(idx)),
            act_p == Some(*pid),
            true,
            None,
            0,
            fs.view_h,
            dry_run,
        );
        push_hit(hits, HitId::LookPreset(idx), r, fs.view_h, dry_run);
        px += bw + bgap;
    }
    y = py + btn_h + sp(10, scale);

    // Modern pill toggle switches: Rounded window corners & Window buttons on left
    y += draw_toggle_row(
        surf,
        text,
        hits,
        x,
        y,
        inner_w,
        "Rounded window corners",
        st.frames_corner_radius > 0,
        HitId::RoundedCorners,
        fs,
        dry_run,
    ) + sp(2, scale);

    y += draw_toggle_row(
        surf,
        text,
        hits,
        x,
        y,
        inner_w,
        "Window buttons on left",
        st.frames_button_side == "left",
        HitId::ButtonsLeft,
        fs,
        dry_run,
    ) + sp(10, scale);

    // Pill button: More color settings
    let mcs_lbl = "More color settings";
    let mcs_w = (text.measure_width(mcs_lbl, 11.5, scale, FontRole::UiRegular) + sp(28, scale)).min(inner_w);
    let mcs_r = Rect::new(x, y, mcs_w, btn_h);
    draw_pill_button(
        surf,
        text,
        mcs_r,
        mcs_lbl,
        tok,
        scale,
        fs.hover == Some(HitId::MoreColorSettings),
        false,
        true,
        None,
        0,
        fs.view_h,
        dry_run,
    );
    push_hit(hits, HitId::MoreColorSettings, mcs_r, fs.view_h, dry_run);
    y += btn_h;

    y - y_start
}

#[allow(clippy::too_many_arguments)]
fn draw_card_desktop_icons(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &PersonalizeState,
    hits: &mut Vec<(HitId, Rect)>,
    fs: &FrameStyle<'_>,
    x: i32,
    y_start: i32,
    inner_w: i32,
    dry_run: bool,
) -> i32 {
    let scale = fs.scale;
    let tok = fs.tok;
    let mut y = y_start;

    y += draw_card_header(
        surf,
        text,
        x,
        y,
        inner_w,
        "Desktop Icons & Quick Links",
        "Icon sizing, grid behaviour, folder artwork, and related pages",
        fs,
        dry_run,
    );

    // Icon size dropdown
    let combo_h = sp(30, scale);
    let sz_w = sp(200, scale).min(inner_w);
    y += draw_label_line(
        surf,
        text,
        x,
        y,
        inner_w,
        11.5,
        FontRole::UiRegular,
        "Icon size",
        tok.muted,
        fs,
        dry_run,
    ) + sp(5, scale);

    let sz_r = Rect::new(x, y, sz_w, combo_h);
    let sz_lbl = ICON_SIZES
        .iter()
        .find(|(px, _)| *px == st.icon_size)
        .map(|(_, l)| l.to_string())
        .unwrap_or_else(|| format!("{} px icons", st.icon_size));
    draw_modern_combo(
        surf,
        text,
        sz_r,
        &sz_lbl,
        fs,
        fs.hover == Some(HitId::Dropdown(DropdownKind::IconSize)),
        fs.open_dd.is_some_and(|d| d.kind == DropdownKind::IconSize),
        dry_run,
    );
    push_hit(hits, HitId::Dropdown(DropdownKind::IconSize), sz_r, fs.view_h, dry_run);
    y += combo_h + sp(8, scale);

    // Modern pill toggle switches
    y += draw_toggle_row(
        surf,
        text,
        hits,
        x,
        y,
        inner_w,
        "Show desktop icons",
        st.show_icons,
        HitId::ShowIcons,
        fs,
        dry_run,
    ) + sp(2, scale);

    y += draw_toggle_row(
        surf,
        text,
        hits,
        x,
        y,
        inner_w,
        "Auto arrange",
        st.auto_arrange,
        HitId::AutoArrange,
        fs,
        dry_run,
    ) + sp(2, scale);

    y += draw_toggle_row(
        surf,
        text,
        hits,
        x,
        y,
        inner_w,
        "Align to grid",
        st.align_to_grid,
        HitId::AlignGrid,
        fs,
        dry_run,
    ) + sp(10, scale);

    // Icon & folder style full-pill segmented toggle: Classic / Rounded | Esports
    y += draw_label_line(
        surf,
        text,
        x,
        y,
        inner_w,
        11.5,
        FontRole::UiRegular,
        "Icon & folder style",
        tok.muted,
        fs,
        dry_run,
    ) + sp(6, scale);

    let folder_items: Vec<SegItem<'_>> = FOLDER_STYLES
        .iter()
        .enumerate()
        .map(|(idx, (k, lbl))| SegItem {
            label: lbl,
            hit: HitId::FolderStyle(idx),
            active: st.folder_style == *k,
            dot: None,
        })
        .collect();
    let (_, fsh) = draw_segmented_pills(surf, text, hits, x, y, inner_w, &folder_items, fs, dry_run);
    y += fsh + sp(12, scale);

    y += draw_divider(surf, x, y, inner_w, fs, dry_run);

    // Quick action pills (replacing raw underlined links)
    let btn_h = sp(28, scale);
    let bgap = sp(8, scale);
    let mut bx = x;
    let mut by = y;
    for (lbl, hid) in [
        ("Desktop icon settings", HitId::DesktopIconSettings),
        ("NFUA Studio", HitId::FooterLink(0)),
        ("Start button & wheel", HitId::FooterLink(1)),
        ("Lock screen background", HitId::FooterLink(2)),
    ] {
        let bw = (text.measure_width(lbl, 11.5, scale, FontRole::UiRegular) + sp(26, scale)).min(inner_w);
        if bx > x && bx + bw > x + inner_w {
            bx = x;
            by += btn_h + bgap;
        }
        let r = Rect::new(bx, by, bw, btn_h);
        draw_pill_button(
            surf,
            text,
            r,
            lbl,
            tok,
            scale,
            fs.hover == Some(hid),
            false,
            true,
            None,
            0,
            fs.view_h,
            dry_run,
        );
        push_hit(hits, hid, r, fs.view_h, dry_run);
        bx += bw + bgap;
    }
    y = by + btn_h;

    y - y_start
}

// ---------------------------------------------------------------------------
// Core Layout + Renderer (used by both live dialog and deterministic PNG tests)
// ---------------------------------------------------------------------------

struct RenderOut {
    hits: Vec<(HitId, Rect)>,
    content_h: i32,
    sb_track: Option<Rect>,
    sb_thumb: Option<Rect>,
}

const FOOTER_LPX: i32 = 52;

#[allow(clippy::too_many_arguments)]
fn render_personalize_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &PersonalizeState,
    thumbs: &mut HashMap<PathBuf, Option<IconPixmap>>,
    scale: f32,
    scroll_y: i32,
    hover: Option<HitId>,
    open_dd: Option<&OpenDropdown>,
) -> RenderOut {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let tok = ModernTokens::from_mode_accent(st.is_light(), &st.accent);
    let t1 = sp(1, scale).max(1);

    let footer_h = sp(FOOTER_LPX, scale);
    let view_h = (h - footer_h).max(sp(80, scale));
    let sb_w = sp(12, scale);
    let pad_x = sp(16, scale);
    let card_w = (w - pad_x * 2 - sb_w).max(sp(240, scale));
    let card_pad_x = sp(16, scale);
    let card_pad_y = sp(14, scale);
    let inner_w = (card_w - card_pad_x * 2).max(sp(200, scale));
    let card_gap = sp(12, scale);

    surf.fill_rect(0, 0, w, h, tok.canvas);

    let fs = FrameStyle {
        tok: &tok,
        scale,
        view_h,
        hover,
        open_dd,
    };

    let mut hits: Vec<(HitId, Rect)> = Vec::with_capacity(112);
    let y0 = sp(14, scale) - scroll_y;
    let mut y = y0;

    // Top dialog header
    let (h_asc, _, h_lh) = text.line_metrics(20.0, scale, FontRole::UiBold);
    if y + h_lh > 0 && y < view_h {
        surf.draw_text(
            text,
            pad_x + sp(2, scale),
            y + h_asc,
            pad_x + card_w,
            "Personalization",
            20.0,
            scale,
            FontRole::UiBold,
            tok.text,
        );
    }
    y += h_lh + sp(12, scale);

    // Card 1: Background & Live Wallpaper
    let c1_inner = draw_card_background(
        surf,
        text,
        st,
        thumbs,
        &mut hits,
        &fs,
        pad_x + card_pad_x,
        y + card_pad_y,
        inner_w,
        true,
    );
    let c1_h = card_pad_y * 2 + c1_inner;
    if y + c1_h > 0 && y < view_h {
        draw_card(surf, pad_x, y, card_w, c1_h, scale, &tok);
        let _ = draw_card_background(
            surf,
            text,
            st,
            thumbs,
            &mut hits,
            &fs,
            pad_x + card_pad_x,
            y + card_pad_y,
            inner_w,
            false,
        );
    }
    y += c1_h + card_gap;

    // Card 2: Colors & Theme
    let c2_inner = draw_card_colors(
        surf,
        text,
        st,
        &mut hits,
        &fs,
        pad_x + card_pad_x,
        y + card_pad_y,
        inner_w,
        true,
    );
    let c2_h = card_pad_y * 2 + c2_inner;
    if y + c2_h > 0 && y < view_h {
        draw_card(surf, pad_x, y, card_w, c2_h, scale, &tok);
        let _ = draw_card_colors(
            surf,
            text,
            st,
            &mut hits,
            &fs,
            pad_x + card_pad_x,
            y + card_pad_y,
            inner_w,
            false,
        );
    }
    y += c2_h + card_gap;

    // Card 3: Shell & Window Style
    let c3_inner = draw_card_shell_style(
        surf,
        text,
        st,
        &mut hits,
        &fs,
        pad_x + card_pad_x,
        y + card_pad_y,
        inner_w,
        true,
    );
    let c3_h = card_pad_y * 2 + c3_inner;
    if y + c3_h > 0 && y < view_h {
        draw_card(surf, pad_x, y, card_w, c3_h, scale, &tok);
        let _ = draw_card_shell_style(
            surf,
            text,
            st,
            &mut hits,
            &fs,
            pad_x + card_pad_x,
            y + card_pad_y,
            inner_w,
            false,
        );
    }
    y += c3_h + card_gap;

    // Card 4: Desktop Icons & Quick Links
    let c4_inner = draw_card_desktop_icons(
        surf,
        text,
        st,
        &mut hits,
        &fs,
        pad_x + card_pad_x,
        y + card_pad_y,
        inner_w,
        true,
    );
    let c4_h = card_pad_y * 2 + c4_inner;
    if y + c4_h > 0 && y < view_h {
        draw_card(surf, pad_x, y, card_w, c4_h, scale, &tok);
        let _ = draw_card_desktop_icons(
            surf,
            text,
            st,
            &mut hits,
            &fs,
            pad_x + card_pad_x,
            y + card_pad_y,
            inner_w,
            false,
        );
    }
    y += c4_h + sp(16, scale);

    let content_h = (y - y0 + sp(14, scale)).max(view_h);

    // Sleek pill-rounded right scrollbar (when content exceeds viewport)
    let (sb_track, sb_thumb) = if content_h > view_h {
        let track = Rect::new(w - sb_w, sp(6, scale), sb_w, (view_h - sp(12, scale)).max(sp(24, scale)));
        let max_scroll = (content_h - view_h).max(1);
        let thumb_h = ((track.h as i64 * view_h as i64) / content_h as i64)
            .clamp(0, i64::from(i32::MAX)) as i32;
        // A short window gives a track below the 30 px minimum thumb: never `min > max`.
        let thumb_h = nfua_common_rs::scrollbar::clamp_len(thumb_h, sp(30, scale), track.h);
        let thumb_y =
            track.y + ((scroll_y as i64 * (track.h - thumb_h) as i64) / max_scroll as i64) as i32;
        let thumb_w = sp(6, scale).max(4);
        let thumb = Rect::new(
            track.x + (track.w - thumb_w) / 2,
            thumb_y,
            thumb_w,
            thumb_h,
        );
        fill_rounded_rect(surf, thumb.x, thumb.y, thumb.w, thumb.h, thumb_w / 2, tok.border_strong);
        (Some(track), Some(thumb))
    } else {
        (None, None)
    };

    // Sleek pinned bottom footer (occludes scrolled overflow cleanly)
    surf.fill_rect(0, view_h, w, footer_h, tok.sidebar);
    surf.fill_rect(0, view_h, w, t1, tok.border);

    let close_w = sp(96, scale);
    let close_h = sp(32, scale);
    let close_r = Rect::new(
        w - pad_x - close_w,
        view_h + (footer_h - close_h) / 2,
        close_w,
        close_h,
    );

    if !st.status_msg.is_empty() {
        let (a, d, _) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        let max_sw = (close_r.x - pad_x - sp(12, scale)).max(40);
        let el = text.elide_right(&st.status_msg, max_sw, 11.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad_x,
            view_h + (footer_h + a - d) / 2,
            pad_x + max_sw,
            &el,
            11.0,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );
    }

    draw_pill_button(
        surf,
        text,
        close_r,
        "Close",
        &tok,
        scale,
        hover == Some(HitId::CloseBtn),
        false,
        true,
        None,
        0,
        h,
        false,
    );
    hits.push((HitId::CloseBtn, close_r));

    // Open dropdown popup overlay (Code C rounded card on top of everything, zero extra X11 window)
    if let Some(dd) = open_dd {
        let pad_pop = sp(4, scale);
        let item_h = sp(28, scale);
        let pop_h = (dd.options.len() as i32) * item_h + pad_pop * 2;
        let mut pop_y = dd.anchor.y + dd.anchor.h + sp(4, scale);
        if pop_y + pop_h > h - sp(8, scale) {
            pop_y = (dd.anchor.y - pop_h - sp(4, scale)).max(sp(4, scale));
        }
        let pop_r = Rect::new(dd.anchor.x, pop_y, dd.anchor.w, pop_h);
        let pop_rad = ModernTokens::radius_px(tok.r_input, pop_r.w, pop_r.h, scale);
        fill_rounded_rect(surf, pop_r.x, pop_r.y, pop_r.w, pop_r.h, pop_rad, tok.card);
        stroke_rounded_rect(surf, pop_r.x, pop_r.y, pop_r.w, pop_r.h, pop_rad, t1, tok.border_strong);

        let item_rad = ModernTokens::radius_px(7, pop_r.w - pad_pop * 2, item_h, scale);
        for (idx, opt) in dd.options.iter().enumerate() {
            let ir = Rect::new(
                pop_r.x + pad_pop,
                pop_r.y + pad_pop + (idx as i32) * item_h,
                pop_r.w - pad_pop * 2,
                item_h,
            );
            let is_hov = hover == Some(HitId::PopupOption(dd.kind, idx));
            let is_sel = idx == dd.selected;
            if is_sel {
                let bg = if is_hov {
                    mix_rgb(tok.accent, (255, 255, 255), 0.12)
                } else {
                    tok.accent
                };
                fill_rounded_rect(surf, ir.x, ir.y, ir.w, ir.h, item_rad, bg);
            } else if is_hov {
                fill_rounded_rect(surf, ir.x, ir.y, ir.w, ir.h, item_rad, tok.hover);
            }
            let role = if is_sel {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let tc = if is_sel { tok.accent_ink } else { tok.text };
            let (a, d, _) = text.line_metrics(12.0, scale, role);
            surf.draw_text(
                text,
                ir.x + sp(10, scale),
                ir.y + (ir.h + a - d) / 2,
                ir.x + ir.w - sp(8, scale),
                opt,
                12.0,
                scale,
                role,
                tc,
            );
            hits.push((HitId::PopupOption(dd.kind, idx), ir));
        }
    }

    RenderOut {
        hits,
        content_h,
        sb_track,
        sb_thumb,
    }
}

// ---------------------------------------------------------------------------
// Built-in Sub-Dialogs: Hex Color Picker & Desktop Icon Settings
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn show_hex_color_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    title: &str,
    initial_hex: &str,
    tok: &ModernTokens,
    repaint_parent: &mut dyn FnMut(),
) -> Option<String> {
    let screen = &conn.setup().roots[screen_num];
    let w_req = sp(368, scale) as u32;
    let h_req = sp(196, scale) as u32;
    let cx = (screen.width_in_pixels as i32 - w_req as i32) / 2;
    let cy = (screen.height_in_pixels as i32 - h_req as i32) / 2;
    let (x, y, cw, ch) = window_geom::clamp_client_to_workarea(conn, screen_num, cx, cy, w_req, h_req, w_req, h_req);
    let Ok(zfw) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        cw,
        ch,
        cw,
        ch,
        Some((cw, ch)),
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::STRUCTURE_NOTIFY,
    ) else {
        return None;
    };
    let win = zfw.window;
    let gc = zfw.gc;
    let depth = zfw.depth;
    let wm_delete = zfw.wm_delete_window;
    window_geom::set_window_title(conn, win, title);
    window_geom::set_wm_class(conn, win, "nfua-desktop", "NfuaDesktopDialog");
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut input = theme::parse_hex(initial_hex).unwrap_or_else(|| "#0078d7".into());
    let mut hover_btn: u8 = 0;
    let mut mapped = false;
    let mut need_draw = true;
    let mut result: Option<String> = None;

    let t1 = sp(1, scale).max(1);
    let t2 = sp(2, scale).max(2);

    'dlg: loop {
        let w = cw as i32;
        let h = ch as i32;
        let pad = sp(14, scale);
        let footer_h = sp(50, scale);
        let btn_w = sp(88, scale);
        let btn_h = sp(30, scale);
        let btn_y = h - footer_h + (footer_h - btn_h) / 2;
        let cancel_r = Rect::new(w - pad - btn_w, btn_y, btn_w, btn_h);
        let ok_r = Rect::new(cancel_r.x - sp(8, scale) - btn_w, btn_y, btn_w, btn_h);
        let parsed = theme::parse_hex(&input);

        if need_draw {
            need_draw = false;
            surf.fill_rect(0, 0, w, h, tok.canvas);

            let card_h = (h - footer_h - pad * 2).max(sp(80, scale));
            draw_card(&mut surf, pad, pad, w - pad * 2, card_h, scale, tok);

            let ix = pad + sp(14, scale);
            let iw = w - pad * 2 - sp(28, scale);
            let iy = pad + sp(14, scale);
            let (a, _, lh) = text.line_metrics(12.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                ix,
                iy + a,
                ix + iw,
                "Enter a hex color (#rrggbb)",
                12.5,
                scale,
                FontRole::UiBold,
                tok.text,
            );

            let sw_r = Rect::new(ix, iy + lh + sp(12, scale), sp(48, scale), sp(34, scale));
            let preview_rgb = parsed
                .as_deref()
                .and_then(theme::hex_to_rgb)
                .unwrap_or(tok.card2);
            let sw_rad = ModernTokens::radius_px(8, sw_r.w, sw_r.h, scale);
            fill_rounded_rect(&mut surf, sw_r.x, sw_r.y, sw_r.w, sw_r.h, sw_rad, preview_rgb);
            stroke_rounded_rect(&mut surf, sw_r.x, sw_r.y, sw_r.w, sw_r.h, sw_rad, t1, tok.border_strong);

            let inp_r = Rect::new(
                sw_r.x + sw_r.w + sp(10, scale),
                sw_r.y,
                (iw - sw_r.w - sp(10, scale)).max(sp(120, scale)),
                sw_r.h,
            );
            let inp_rad = ModernTokens::radius_px(tok.r_input, inp_r.w, inp_r.h, scale);
            fill_rounded_rect(&mut surf, inp_r.x, inp_r.y, inp_r.w, inp_r.h, inp_rad, tok.card2);
            stroke_rounded_rect(&mut surf, inp_r.x, inp_r.y, inp_r.w, inp_r.h, inp_rad, t2, tok.accent);
            let disp = format!("{input}|");
            let (ia, id, _) = text.line_metrics(12.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                inp_r.x + sp(10, scale),
                inp_r.y + (inp_r.h + ia - id) / 2,
                inp_r.x + inp_r.w - sp(8, scale),
                &disp,
                12.5,
                scale,
                FontRole::UiRegular,
                tok.text,
            );

            let hint = if parsed.is_some() {
                "Press Enter or OK to apply."
            } else {
                "Format: #rrggbb (e.g. #0078d7)"
            };
            let (ha, _, _) = text.line_metrics(10.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                ix,
                sw_r.y + sw_r.h + sp(10, scale) + ha,
                ix + iw,
                hint,
                10.5,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );

            // Pinned bottom bar
            surf.fill_rect(0, h - footer_h, w, footer_h, tok.sidebar);
            surf.fill_rect(0, h - footer_h, w, t1, tok.border);

            draw_pill_button(
                &mut surf,
                text,
                ok_r,
                "OK",
                tok,
                scale,
                hover_btn == 1,
                parsed.is_some(),
                parsed.is_some(),
                None,
                0,
                h,
                false,
            );
            draw_pill_button(
                &mut surf,
                text,
                cancel_r,
                "Cancel",
                tok,
                scale,
                hover_btn == 2,
                false,
                true,
                None,
                0,
                h,
                false,
            );

            let _ = surf.present(conn, win, gc, depth);
            if !mapped {
                let _ = conn.map_window(win);
                let _ = surf.present(conn, win, gc, depth);
                mapped = true;
            }
            let _ = conn.flush();
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win {
                        let _ = surf.present(conn, win, gc, depth);
                        let _ = conn.flush();
                    } else if ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm) if cm.window == win && cm.data.as_data32()[0] == wm_delete => {
                    break 'dlg;
                }
                Event::MotionNotify(m) if m.event == win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if ok_r.contains(mx, my) {
                        1
                    } else if cancel_r.contains(mx, my) {
                        2
                    } else {
                        0
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if ok_r.contains(mx, my) {
                        if let Some(norm) = theme::parse_hex(&input) {
                            result = Some(norm);
                            break 'dlg;
                        }
                    } else if cancel_r.contains(mx, my) {
                        break 'dlg;
                    }
                }
                Event::KeyPress(k) if k.event == win => {
                    let kc = k.detail;
                    let shift = (u16::from(k.state) & 1) != 0;
                    let sym0 = pkeys.group0_keysym(kc);
                    let sym_s = pkeys.shifted_keysym(kc, shift);
                    if pkeys.is_keycode(kc, XK_ESCAPE) {
                        break 'dlg;
                    } else if pkeys.is_keycode(kc, XK_RETURN) || sym0 == XK_KP_ENTER {
                        if let Some(norm) = theme::parse_hex(&input) {
                            result = Some(norm);
                            break 'dlg;
                        }
                    } else if sym0 == XK_BACKSPACE {
                        if input.len() > 1 {
                            input.pop();
                            need_draw = true;
                        }
                    } else {
                        let ch = match sym_s {
                            0x23 => Some('#'),
                            0x30..=0x39 => Some((sym_s as u8) as char),
                            0x41..=0x46 => Some(((sym_s as u8) + 32) as char),
                            0x61..=0x66 => Some((sym_s as u8) as char),
                            _ => None,
                        };
                        if let Some(c) = ch {
                            if c == '#' {
                                if input.is_empty() {
                                    input.push('#');
                                    need_draw = true;
                                }
                            } else if input.len() < 7 {
                                if input.is_empty() {
                                    input.push('#');
                                }
                                input.push(c);
                                need_draw = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if need_draw {
            continue;
        }
        let xfd = conn.stream().as_raw_fd();
        let mut pfd = libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut pfd, 1, 100);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.flush();
    result
}

#[allow(clippy::too_many_arguments)]
fn show_icon_settings_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    st: &mut PersonalizeState,
    repaint_parent: &mut dyn FnMut(),
) -> bool {
    let screen = &conn.setup().roots[screen_num];
    let w_req = sp(468, scale) as u32;
    let h_req = sp(372, scale) as u32;
    let cx = (screen.width_in_pixels as i32 - w_req as i32) / 2;
    let cy = (screen.height_in_pixels as i32 - h_req as i32) / 2;
    let (x, y, cw, ch) = window_geom::clamp_client_to_workarea(conn, screen_num, cx, cy, w_req, h_req, w_req, h_req);
    let Ok(zfw) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        cw,
        ch,
        cw,
        ch,
        Some((cw, ch)),
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::STRUCTURE_NOTIFY,
    ) else {
        return false;
    };
    let win = zfw.window;
    let gc = zfw.gc;
    let depth = zfw.depth;
    let wm_delete = zfw.wm_delete_window;
    window_geom::set_window_title(conn, win, "Desktop Icon Settings");
    window_geom::set_wm_class(conn, win, "nfua-desktop", "NfuaDesktopDialog");
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let pkeys = PhysicalKeys::from_connection(conn);
    let tok = ModernTokens::from_mode_accent(st.is_light(), &st.accent);

    let mut vals = [
        st.special_pc,
        st.special_home,
        st.special_trash,
        st.special_network,
        st.special_control_panel,
        st.hide_duplicates,
        st.shortcut_arrow,
    ];
    let labels = [
        "Computer (My PC)",
        "User's Files",
        "Recycle Bin",
        "Network",
        "Control Panel",
        "Hide launcher files matching system icons",
        "Show shortcut arrow on links & launchers",
    ];

    let mut hover_btn: u8 = 0;
    let mut hover_row: Option<usize> = None;
    let mut mapped = false;
    let mut need_draw = true;
    let mut accepted = false;
    let t1 = sp(1, scale).max(1);

    'dlg: loop {
        let w = cw as i32;
        let h = ch as i32;
        let pad = sp(14, scale);
        let footer_h = sp(50, scale);
        let row_h = sp(30, scale);
        let btn_w = sp(88, scale);
        let btn_h = sp(30, scale);
        let btn_y = h - footer_h + (footer_h - btn_h) / 2;
        let cancel_r = Rect::new(w - pad - btn_w, btn_y, btn_w, btn_h);
        let ok_r = Rect::new(cancel_r.x - sp(8, scale) - btn_w, btn_y, btn_w, btn_h);

        let card_x = pad;
        let card_y = pad;
        let card_w = w - pad * 2;
        let card_h = (h - footer_h - pad * 2).max(sp(120, scale));
        let ix = card_x + sp(14, scale);
        let iw = card_w - sp(28, scale);
        let (hdr_a, _, hdr_lh) = text.line_metrics(13.5, scale, FontRole::UiBold);
        let rows_y0 = card_y + sp(14, scale) + hdr_lh + sp(10, scale);

        let mut cb_rects = [Rect::default(); 7];
        {
            let mut cy = rows_y0;
            for (i, slot) in cb_rects.iter_mut().enumerate() {
                if i == 5 {
                    cy += sp(12, scale);
                }
                *slot = Rect::new(ix, cy, iw, row_h);
                cy += row_h + sp(2, scale);
            }
        }

        if need_draw {
            need_draw = false;
            surf.fill_rect(0, 0, w, h, tok.canvas);
            draw_card(&mut surf, card_x, card_y, card_w, card_h, scale, &tok);

            let bar_w = sp(3, scale).max(2);
            let bar_h = (hdr_lh - sp(4, scale)).max(sp(12, scale));
            fill_rounded_rect(
                &mut surf,
                ix,
                card_y + sp(14, scale) + (hdr_lh - bar_h) / 2,
                bar_w,
                bar_h,
                bar_w / 2,
                tok.accent,
            );
            surf.draw_text(
                text,
                ix + bar_w + sp(8, scale),
                card_y + sp(14, scale) + hdr_a,
                ix + iw,
                "Desktop Icons",
                13.5,
                scale,
                FontRole::UiBold,
                tok.text,
            );

            let sw_w = sp(38, scale);
            let sw_h = sp(20, scale);
            let (la, ld, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            for (i, r) in cb_rects.iter().enumerate() {
                if i == 5 {
                    let div_y = r.y - sp(6, scale);
                    surf.fill_rect(ix, div_y, iw, t1, tok.border);
                }
                if hover_row == Some(i) {
                    let rad = ModernTokens::radius_px(8, r.w, r.h, scale);
                    let hbg = mix_rgb(tok.card, tok.hover, 0.72);
                    fill_rounded_rect(
                        &mut surf,
                        r.x - sp(6, scale),
                        r.y,
                        r.w + sp(12, scale),
                        r.h,
                        rad,
                        hbg,
                    );
                }
                let max_tw = (r.w - sw_w - sp(12, scale)).max(40);
                let el = text.elide_right(labels[i], max_tw, 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    r.x,
                    r.y + (r.h + la - ld) / 2,
                    r.x + max_tw,
                    &el,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    tok.text,
                );
                draw_toggle_switch(
                    &mut surf,
                    r.x + r.w - sw_w,
                    r.y + (r.h - sw_h) / 2,
                    sw_w,
                    sw_h,
                    vals[i],
                    &tok,
                );
            }

            surf.fill_rect(0, h - footer_h, w, footer_h, tok.sidebar);
            surf.fill_rect(0, h - footer_h, w, t1, tok.border);
            draw_pill_button(&mut surf, text, ok_r, "OK", &tok, scale, hover_btn == 1, true, true, None, 0, h, false);
            draw_pill_button(&mut surf, text, cancel_r, "Cancel", &tok, scale, hover_btn == 2, false, true, None, 0, h, false);

            let _ = surf.present(conn, win, gc, depth);
            if !mapped {
                let _ = conn.map_window(win);
                let _ = surf.present(conn, win, gc, depth);
                mapped = true;
            }
            let _ = conn.flush();
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win {
                        let _ = surf.present(conn, win, gc, depth);
                        let _ = conn.flush();
                    } else if ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm) if cm.window == win && cm.data.as_data32()[0] == wm_delete => {
                    break 'dlg;
                }
                Event::MotionNotify(m) if m.event == win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if ok_r.contains(mx, my) {
                        1
                    } else if cancel_r.contains(mx, my) {
                        2
                    } else {
                        0
                    };
                    let nr = cb_rects.iter().position(|r| r.contains(mx, my));
                    if nh != hover_btn || nr != hover_row {
                        hover_btn = nh;
                        hover_row = nr;
                        need_draw = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if ok_r.contains(mx, my) {
                        accepted = true;
                        break 'dlg;
                    } else if cancel_r.contains(mx, my) {
                        break 'dlg;
                    } else if let Some(i) = cb_rects.iter().position(|r| r.contains(mx, my)) {
                        vals[i] = !vals[i];
                        need_draw = true;
                    }
                }
                Event::KeyPress(k) if k.event == win => {
                    if pkeys.is_keycode(k.detail, XK_ESCAPE) {
                        break 'dlg;
                    } else if pkeys.is_keycode(k.detail, XK_RETURN) || pkeys.group0_keysym(k.detail) == XK_KP_ENTER {
                        accepted = true;
                        break 'dlg;
                    }
                }
                _ => {}
            }
        }
        if need_draw {
            continue;
        }
        let xfd = conn.stream().as_raw_fd();
        let mut pfd = libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut pfd, 1, 100);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.flush();

    if accepted {
        st.set_desktop_icon_settings(
            vals[0], vals[1], vals[2], vals[3], vals[4], vals[5], vals[6],
        );
    }
    accepted
}

fn pick_path_via_filedialog(folder: bool, start_dir: &str) -> Option<String> {
    if is_external_spawn_blocked() {
        return None;
    }
    let mut cmd = Command::new("nfua-filedialog");
    if folder {
        cmd.args(["--open", "--folder"]);
    } else {
        cmd.arg("--open");
    }
    if !start_dir.is_empty() && Path::new(start_dir).is_dir() {
        cmd.args(["--dir", start_dir]);
    }
    let out = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

// ---------------------------------------------------------------------------
// Public Interactive Window Entry Points + Deterministic Screenshot Helper
// ---------------------------------------------------------------------------

/// Render a deterministic screenshot of the `Personalization` dialog to `out_path`.
pub fn save_personalize_png(
    conn: &RustConnection,
    text: &mut TextEngine,
    st: &PersonalizeState,
    scale: f32,
    out_path: &Path,
) -> Result<(), String> {
    let w = sp(588, scale) as u32;
    let h = sp(964, scale) as u32;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let mut thumbs = HashMap::new();
    let _ = render_personalize_frame(&mut surf, text, st, &mut thumbs, scale, 0, None, None);
    let file = File::create(out_path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let src = surf.pixels();
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    for (s, d) in src.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
    }
    let res = writer.write_image_data(&rgba).map_err(|e| e.to_string());
    surf.release(conn);
    res
}

/// Callback events emitted by [`show_personalize_dialog`] to the hosting desktop window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonalizeEvent {
    /// Desktop wallpaper, icon size/flags, or theme changed on disk -> reload & repaint live.
    DesktopChanged,
    /// Parent desktop window received an `Expose` event while the dialog was open -> re-present.
    RepaintParent,
}

/// Open the built-in `Personalization` dialog inside `nfua-desktop-rs`.
#[allow(clippy::too_many_arguments)]
pub fn show_personalize_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Option<Window>,
    text: &mut TextEngine,
    scale: f32,
    on_event: &mut dyn FnMut(PersonalizeEvent, &mut TextEngine),
) {
    let mut st = PersonalizeState::load();
    let screen = &conn.setup().roots[screen_num];
    let w_req = sp(588, scale) as u32;
    let h_req = sp(940, scale) as u32;
    let min_w = sp(460, scale) as u32;
    let min_h = sp(480, scale) as u32;
    let cx = (screen.width_in_pixels as i32 - w_req as i32) / 2;
    let cy = (screen.height_in_pixels as i32 - h_req as i32) / 2;
    let (x, y, mut cw, mut ch) =
        window_geom::clamp_client_to_workarea(conn, screen_num, cx, cy, w_req, h_req, min_w, min_h);

    let Ok(zfw) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        cw,
        ch,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::STRUCTURE_NOTIFY,
    ) else {
        return;
    };
    let win = zfw.window;
    let gc = zfw.gc;
    let depth = zfw.depth;
    let wm_delete = zfw.wm_delete_window;
    window_geom::set_window_title(conn, win, "Personalization");
    window_geom::set_wm_class(conn, win, "nfua-desktop", "NfuaDesktopPersonalize");
    window_icon::set_window_icon(conn, win, "nfua-desktop");
    if let Some(p) = parent {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[p],
        );
    }

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut wheel = WheelCoalescer::new();
    let mut thumbs: HashMap<PathBuf, Option<IconPixmap>> = HashMap::new();

    let mut scroll_y: i32 = 0;
    let mut hover: Option<HitId> = None;
    let mut open_dd: Option<OpenDropdown> = None;
    let mut last_render = RenderOut {
        hits: Vec::new(),
        content_h: ch as i32,
        sb_track: None,
        sb_thumb: None,
    };
    let mut dragging_sb: Option<(i32, i32)> = None;
    let mut mapped = false;
    let mut need_draw = true;

    'dlg: loop {
        let footer_h = sp(FOOTER_LPX, scale);
        let view_h = (ch as i32 - footer_h).max(sp(80, scale));
        let max_scroll = (last_render.content_h - view_h).max(0);
        scroll_y = scroll_y.clamp(0, max_scroll);

        if need_draw {
            need_draw = false;
            surf.ensure_size(conn, cw, ch);
            last_render = render_personalize_frame(
                &mut surf,
                text,
                &st,
                &mut thumbs,
                scale,
                scroll_y,
                hover,
                open_dd.as_ref(),
            );
            let _ = surf.present(conn, win, gc, depth);
            if !mapped {
                let _ = conn.map_window(win);
                let _ = surf.present(conn, win, gc, depth);
                mapped = true;
            }
            let _ = conn.flush();
        }

        let mut pending_motion: Option<(i32, i32)> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win {
                        let _ = surf.present(conn, win, gc, depth);
                        let _ = conn.flush();
                    } else if parent == Some(ex.window) {
                        on_event(PersonalizeEvent::RepaintParent, text);
                    }
                }
                Event::ConfigureNotify(cfg) if cfg.window == win => {
                    let nw = (cfg.width as u32).max(1);
                    let nh = (cfg.height as u32).max(1);
                    if nw != cw || nh != ch {
                        cw = nw;
                        ch = nh;
                        open_dd = None;
                        need_draw = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == win && cm.data.as_data32()[0] == wm_delete => {
                    break 'dlg;
                }
                Event::MotionNotify(m) if m.event == win => {
                    pending_motion = Some((m.event_x as i32, m.event_y as i32));
                }
                Event::ButtonPress(b) if b.event == win => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if let Some(dir) = WheelCoalescer::dir_from_button(b.detail) {
                        let _ = &mut wheel;
                        open_dd = None;
                        // dir > 0 = wheel UP (Button 4) -> scroll up (-step);
                        // dir < 0 = wheel DOWN (Button 5) -> scroll down (+step).
                        // Process every event so system 3x scroll bursts (nfua-scroll) apply at full 3x speed.
                        let step = sp(38, scale);
                        let max_s = (last_render.content_h - view_h).max(0);
                        scroll_y = (scroll_y + if dir > 0 { -step } else { step }).clamp(0, max_s);
                        need_draw = true;
                    } else if b.detail == 1 {
                        if let Some(thumb) = last_render.sb_thumb {
                            if thumb.contains(mx, my) {
                                dragging_sb = Some((my, scroll_y));
                                continue;
                            }
                        }
                        if let Some(track) = last_render.sb_track {
                            if track.contains(mx, my) {
                                let max_s = (last_render.content_h - view_h).max(0);
                                let frac = ((my - track.y) as f32 / track.h.max(1) as f32).clamp(0.0, 1.0);
                                scroll_y = (frac * max_s as f32).round() as i32;
                                need_draw = true;
                                continue;
                            }
                        }
                    }
                }
                Event::ButtonRelease(b) if b.event == win && b.detail == 1 => {
                    if dragging_sb.take().is_some() {
                        continue;
                    }
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    // Search hits in reverse so popup overlay options win over underlying widgets!
                    let hit = last_render
                        .hits
                        .iter()
                        .rev()
                        .find(|(_, r)| r.contains(mx, my))
                        .map(|(id, r)| (*id, *r));

                    if open_dd.is_some() {
                        match hit {
                            Some((HitId::PopupOption(kind, idx), _)) => {
                                open_dd = None;
                                match kind {
                                    DropdownKind::BgMode => {
                                        if let Some((k, _)) = WP_MODES.get(idx) {
                                            st.set_wp_mode(k);
                                            on_event(PersonalizeEvent::DesktopChanged, text);
                                        }
                                    }
                                    DropdownKind::WpStyle => {
                                        if let Some((k, _)) = WP_STYLES.get(idx) {
                                            st.set_wp_style(k);
                                            on_event(PersonalizeEvent::DesktopChanged, text);
                                        }
                                    }
                                    DropdownKind::SlideInterval => {
                                        if let Some((m, _)) = SLIDE_INTERVALS.get(idx) {
                                            st.set_slide_interval(*m);
                                            on_event(PersonalizeEvent::DesktopChanged, text);
                                        }
                                    }
                                    DropdownKind::IconSize => {
                                        if let Some((px, _)) = ICON_SIZES.get(idx) {
                                            st.set_icon_size(*px);
                                            on_event(PersonalizeEvent::DesktopChanged, text);
                                        }
                                    }
                                }
                                need_draw = true;
                                continue;
                            }
                            _ => {
                                open_dd = None;
                                need_draw = true;
                                continue;
                            }
                        }
                    }

                    let Some((hid, hrect)) = hit else {
                        continue;
                    };
                    match hid {
                        HitId::CloseBtn => break 'dlg,
                        HitId::Dropdown(kind) => {
                            let (opts, sel) = match kind {
                                DropdownKind::BgMode => (
                                    WP_MODES.iter().map(|(_, l)| (*l).to_string()).collect(),
                                    WP_MODES
                                        .iter()
                                        .position(|(k, _)| *k == st.wp_mode.as_str())
                                        .unwrap_or(1),
                                ),
                                DropdownKind::WpStyle => (
                                    WP_STYLES.iter().map(|(_, l)| (*l).to_string()).collect(),
                                    WP_STYLES
                                        .iter()
                                        .position(|(k, _)| *k == st.wp_style.as_str())
                                        .unwrap_or(0),
                                ),
                                DropdownKind::SlideInterval => (
                                    SLIDE_INTERVALS.iter().map(|(_, l)| (*l).to_string()).collect(),
                                    SLIDE_INTERVALS
                                        .iter()
                                        .position(|(m, _)| *m == st.slide_interval_min)
                                        .unwrap_or(2),
                                ),
                                DropdownKind::IconSize => (
                                    ICON_SIZES.iter().map(|(_, l)| (*l).to_string()).collect(),
                                    ICON_SIZES
                                        .iter()
                                        .position(|(px, _)| *px == st.icon_size)
                                        .unwrap_or(1),
                                ),
                            };
                            open_dd = Some(OpenDropdown {
                                kind,
                                anchor: hrect,
                                options: opts,
                                selected: sel,
                            });
                            need_draw = true;
                        }
                        HitId::PopupOption(_, _) => {}
                        HitId::BgSwatch(idx) => {
                            if let Some(hex) = BG_COLORS.get(idx) {
                                st.set_bg_color(hex);
                                on_event(PersonalizeEvent::DesktopChanged, text);
                                need_draw = true;
                            }
                        }
                        HitId::BgCustomColor => {
                            let tok = ModernTokens::from_mode_accent(st.is_light(), &st.accent);
                            let mut noop = || {};
                            if let Some(hex) = show_hex_color_dialog(
                                conn,
                                screen_num,
                                win,
                                text,
                                scale,
                                "Pick a background color",
                                &st.wp_color,
                                &tok,
                                &mut noop,
                            ) {
                                st.set_bg_color(&hex);
                                on_event(PersonalizeEvent::DesktopChanged, text);
                            }
                            need_draw = true;
                        }
                        HitId::PictureThumb(idx) => {
                            if let Some(p) = st.avail_pictures.get(idx).cloned() {
                                st.set_picture(&p.to_string_lossy());
                                on_event(PersonalizeEvent::DesktopChanged, text);
                                need_draw = true;
                            }
                        }
                        HitId::PictureBrowse => {
                            let start = Path::new(&st.wp_image)
                                .parent()
                                .map(|p| p.to_string_lossy().to_string())
                                .unwrap_or_else(|| {
                                    paths::home_dir().join("Pictures").to_string_lossy().to_string()
                                });
                            if let Some(picked) = pick_path_via_filedialog(false, &start) {
                                st.set_picture(&picked);
                                on_event(PersonalizeEvent::DesktopChanged, text);
                                need_draw = true;
                            }
                        }
                        HitId::HueShift(idx) => {
                            if let Some((k, _)) = HUE_SHIFT_MODES.get(idx) {
                                st.set_hue_shift(k);
                                on_event(PersonalizeEvent::DesktopChanged, text);
                                need_draw = true;
                            }
                        }
                        HitId::SlideBrowseFolder => {
                            let start = if !st.slide_folder.is_empty() {
                                st.slide_folder.clone()
                            } else {
                                paths::home_dir().join("Pictures").to_string_lossy().to_string()
                            };
                            if let Some(folder) = pick_path_via_filedialog(true, &start) {
                                st.set_slide_folder(&folder);
                                on_event(PersonalizeEvent::DesktopChanged, text);
                                need_draw = true;
                            }
                        }
                        HitId::SlideShuffle => {
                            st.set_slide_shuffle(!st.slide_shuffle);
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::SlideNext => {
                            if !is_external_spawn_blocked() {
                                let _ = ipc::ask(&crate::socket_path(), "nextbg", Duration::from_millis(200));
                            }
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::LivePreset(idx) => {
                            if let Some((k, _)) = LIVE_PRESETS.get(idx) {
                                st.set_live_mode(k);
                                on_event(PersonalizeEvent::DesktopChanged, text);
                                need_draw = true;
                            }
                        }
                        HitId::PauseCovered => {
                            st.set_pause_on_covered(!st.pause_on_covered);
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::PauseBattery => {
                            st.set_pause_on_battery(!st.pause_on_battery);
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::ColorMode(idx) => {
                            st.set_color_mode(idx);
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::ShellMode(idx) => {
                            st.set_shell_mode(if idx == 0 {
                                ThemeMode::Light
                            } else {
                                ThemeMode::Dark
                            });
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::AppsMode(idx) => {
                            st.set_apps_mode(if idx == 0 {
                                ThemeMode::Light
                            } else {
                                ThemeMode::Dark
                            });
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::PaletteTarget(tgt) => {
                            st.set_palette_target(tgt);
                            need_draw = true;
                        }
                        HitId::PaletteSwatch(idx) => {
                            if let Some(hex) = PALETTE_SWATCHES.get(idx) {
                                st.pick_palette_color(Some(hex));
                                on_event(PersonalizeEvent::DesktopChanged, text);
                                need_draw = true;
                            }
                        }
                        HitId::PaletteCustom => {
                            let init = st
                                .target_current_color()
                                .unwrap_or_else(|| st.accent.clone());
                            let title = format!("Custom {}", st.palette_target.label().to_lowercase());
                            let tok = ModernTokens::from_mode_accent(st.is_light(), &st.accent);
                            let mut noop = || {};
                            if let Some(hex) = show_hex_color_dialog(
                                conn,
                                screen_num,
                                win,
                                text,
                                scale,
                                &title,
                                &init,
                                &tok,
                                &mut noop,
                            ) {
                                st.pick_palette_color(Some(&hex));
                                on_event(PersonalizeEvent::DesktopChanged, text);
                            }
                            need_draw = true;
                        }
                        HitId::PaletteFollow => {
                            st.pick_palette_color(Some("follow"));
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::PaletteReset => {
                            st.pick_palette_color(None);
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::UiStyle(idx) => {
                            let style = if idx == 0 {
                                UiStyle::Classic
                            } else {
                                UiStyle::Modern
                            };
                            st.set_ui_style(style);
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::RoundedCorners => {
                            st.set_rounded_corners(st.frames_corner_radius == 0);
                            need_draw = true;
                        }
                        HitId::ButtonsLeft => {
                            st.set_buttons_left(st.frames_button_side != "left");
                            need_draw = true;
                        }
                        HitId::TaskbarStyle(idx) => {
                            let s = if idx == 0 { "classic" } else { "modern" };
                            st.set_taskbar_style(s);
                            need_draw = true;
                        }
                        HitId::TaskbarAlign(idx) => {
                            let a = if idx == 0 { "left" } else { "center" };
                            st.set_taskbar_alignment(a);
                            need_draw = true;
                        }
                        HitId::LookPreset(idx) => {
                            let p = match idx {
                                0 => "classic",
                                1 => "modern",
                                _ => "left_dock",
                            };
                            st.apply_look_preset(p);
                            need_draw = true;
                        }
                        HitId::MoreColorSettings => {
                            spawn_detached_safe("nfua-settings", &["--page", "colours"]);
                        }
                        HitId::ShowIcons => {
                            st.set_show_icons(!st.show_icons);
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::AutoArrange => {
                            st.set_auto_arrange(!st.auto_arrange);
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::AlignGrid => {
                            st.set_align_to_grid(!st.align_to_grid);
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::FolderStyle(idx) => {
                            let fs = if idx == 0 { "classic" } else { "esports" };
                            st.set_folder_style(fs);
                            on_event(PersonalizeEvent::DesktopChanged, text);
                            need_draw = true;
                        }
                        HitId::DesktopIconSettings => {
                            let mut noop = || {};
                            if show_icon_settings_dialog(
                                conn,
                                screen_num,
                                win,
                                text,
                                scale,
                                &mut st,
                                &mut noop,
                            ) {
                                on_event(PersonalizeEvent::DesktopChanged, text);
                            }
                            need_draw = true;
                        }
                        HitId::FooterLink(idx) => match idx {
                            0 => spawn_detached_safe("nfua-studio", &[]),
                            1 => spawn_detached_safe("nfua-settings", &["--page", "start"]),
                            _ => spawn_detached_safe("nfua-settings", &["--page", "lockscreen"]),
                        },
                    }
                }
                Event::KeyPress(k) if k.event == win => {
                    let kc = k.detail;
                    if pkeys.is_keycode(kc, XK_ESCAPE) {
                        if open_dd.take().is_some() {
                            need_draw = true;
                        } else {
                            break 'dlg;
                        }
                    } else if let Some(ref mut dd) = open_dd {
                        if pkeys.is_keycode(kc, XK_UP) {
                            dd.selected = dd.selected.saturating_sub(1);
                            need_draw = true;
                        } else if pkeys.is_keycode(kc, XK_DOWN) {
                            dd.selected = (dd.selected + 1).min(dd.options.len().saturating_sub(1));
                            need_draw = true;
                        } else if pkeys.is_keycode(kc, XK_RETURN) || pkeys.group0_keysym(kc) == XK_KP_ENTER {
                            let kind = dd.kind;
                            let idx = dd.selected;
                            open_dd = None;
                            match kind {
                                DropdownKind::BgMode => {
                                    if let Some((k, _)) = WP_MODES.get(idx) {
                                        st.set_wp_mode(k);
                                        on_event(PersonalizeEvent::DesktopChanged, text);
                                    }
                                }
                                DropdownKind::WpStyle => {
                                    if let Some((k, _)) = WP_STYLES.get(idx) {
                                        st.set_wp_style(k);
                                        on_event(PersonalizeEvent::DesktopChanged, text);
                                    }
                                }
                                DropdownKind::SlideInterval => {
                                    if let Some((m, _)) = SLIDE_INTERVALS.get(idx) {
                                        st.set_slide_interval(*m);
                                        on_event(PersonalizeEvent::DesktopChanged, text);
                                    }
                                }
                                DropdownKind::IconSize => {
                                    if let Some((px, _)) = ICON_SIZES.get(idx) {
                                        st.set_icon_size(*px);
                                        on_event(PersonalizeEvent::DesktopChanged, text);
                                    }
                                }
                            }
                            need_draw = true;
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some((mx, my)) = pending_motion {
            if let Some((drag_y0, start_scroll)) = dragging_sb {
                if let (Some(track), Some(thumb)) = (last_render.sb_track, last_render.sb_thumb) {
                    let max_s = (last_render.content_h - view_h).max(1);
                    let avail = (track.h - thumb.h).max(1);
                    let dy = my - drag_y0;
                    scroll_y = (start_scroll + (dy as i64 * max_s as i64 / avail as i64) as i32)
                        .clamp(0, max_s);
                    need_draw = true;
                }
            } else {
                let nh = last_render
                    .hits
                    .iter()
                    .rev()
                    .find(|(_, r)| r.contains(mx, my))
                    .map(|(id, _)| *id);
                if nh != hover {
                    hover = nh;
                    cursors.set(
                        conn,
                        win,
                        if nh.is_some() {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        },
                    );
                    need_draw = true;
                }
            }
        }

        if need_draw {
            continue;
        }
        let xfd = conn.stream().as_raw_fd();
        let mut pfd = libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut pfd, 1, 100);
        }
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.flush();
    shm_surface::trim_heap();
}

/// Standalone entry point for `nfua-desktop --personalize` (and optional `--personalize-shot FILE`).
pub fn run_personalize_standalone(shot_path: Option<&Path>) -> i32 {
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("nfua-desktop: cannot connect to X11 display");
        return 1;
    };
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mode = match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    };
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("nfua-desktop: failed to initialize text engine");
        return 1;
    };
    text.set_mode(mode);

    if let Some(out) = shot_path {
        let st = PersonalizeState::load();
        if let Err(e) = save_personalize_png(&conn, &mut text, &st, scale, out) {
            eprintln!("nfua-desktop: personalize shot failed: {e}");
            return 1;
        }
        return 0;
    }

    let mut noop = |_ev: PersonalizeEvent, _text: &mut TextEngine| {};
    show_personalize_dialog(
        &conn,
        screen_num,
        None,
        &mut text,
        scale,
        &mut noop,
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct SandboxEnv {
        root: PathBuf,
        old_xdg: Option<String>,
        old_desk: Option<String>,
        old_theme: Option<String>,
        old_accent: Option<String>,
        old_shell_theme: Option<String>,
        old_ui_style: Option<String>,
    }

    impl SandboxEnv {
        fn new(tag: &str) -> Self {
            let root = env::temp_dir().join(format!(
                "nfua-rust-lab-pers-{tag}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let old_xdg = env::var("XDG_CONFIG_HOME").ok();
            let old_desk = env::var("NFUA_DESKTOP_CONFIG_DIR").ok();
            let old_theme = env::var("NFUA_SHELL_THEME_FILE").ok();
            let old_accent = env::var("NFUA_SHELL_ACCENT").ok();
            let old_shell_theme = env::var("NFUA_SHELL_THEME").ok();
            let old_ui_style = env::var("NFUA_SHELL_UI_STYLE").ok();
            env::set_var("XDG_CONFIG_HOME", &root);
            env::remove_var("NFUA_DESKTOP_CONFIG_DIR");
            env::set_var("NFUA_SHELL_THEME_FILE", root.join("nfua/shell/theme.json"));
            env::remove_var("NFUA_SHELL_ACCENT");
            env::remove_var("NFUA_SHELL_THEME");
            env::remove_var("NFUA_SHELL_UI_STYLE");
            Self {
                root,
                old_xdg,
                old_desk,
                old_theme,
                old_accent,
                old_shell_theme,
                old_ui_style,
            }
        }
    }

    impl Drop for SandboxEnv {
        fn drop(&mut self) {
            match &self.old_xdg {
                Some(v) => env::set_var("XDG_CONFIG_HOME", v),
                None => env::remove_var("XDG_CONFIG_HOME"),
            }
            match &self.old_desk {
                Some(v) => env::set_var("NFUA_DESKTOP_CONFIG_DIR", v),
                None => env::remove_var("NFUA_DESKTOP_CONFIG_DIR"),
            }
            match &self.old_theme {
                Some(v) => env::set_var("NFUA_SHELL_THEME_FILE", v),
                None => env::remove_var("NFUA_SHELL_THEME_FILE"),
            }
            match &self.old_accent {
                Some(v) => env::set_var("NFUA_SHELL_ACCENT", v),
                None => env::remove_var("NFUA_SHELL_ACCENT"),
            }
            match &self.old_shell_theme {
                Some(v) => env::set_var("NFUA_SHELL_THEME", v),
                None => env::remove_var("NFUA_SHELL_THEME"),
            }
            match &self.old_ui_style {
                Some(v) => env::set_var("NFUA_SHELL_UI_STYLE", v),
                None => env::remove_var("NFUA_SHELL_UI_STYLE"),
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn test_personalize_frame_renders_tiny_windows_dark_and_light_without_panic() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _sb = SandboxEnv::new("tiny");
        let Some(mut text) = TextEngine::new(None) else {
            return; // no fonts on this machine: nothing to render with
        };
        let mut st = PersonalizeState::load();
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            st.apps_mode = mode;
            for scale in [1.0f32, 2.0] {
                for (w, h) in [(1u32, 1u32), (24, 16), (120, 90), (588, 200)] {
                    let mut surf = ShmSurface::new_offscreen(w, h);
                    let mut thumbs = HashMap::new();
                    for scroll in [0, 10_000] {
                        let _ = render_personalize_frame(&mut surf, &mut text, &st, &mut thumbs, scale, scroll, None, None);
                    }
                }
            }
        }
    }

    #[test]
    fn test_personalize_swatch_counts_and_exact_colors() {
        assert_eq!(BG_COLORS.len(), 24);
        assert_eq!(BG_COLORS[0], "#ff8c00");
        assert_eq!(BG_COLORS[23], "#000000");
        assert_eq!(PALETTE_SWATCHES.len(), 37);
        assert_eq!(PALETTE_SWATCHES[0], "#0078d7");
        assert_eq!(PALETTE_SWATCHES[36], "#000000");
    }

    #[test]
    fn test_personalize_writes_desktop_theme_frames_taskbar_configs() {
        let _guard = ENV_LOCK.lock().unwrap();
        let sb = SandboxEnv::new("writes");
        let mut st = PersonalizeState::load();

        // 1. Background solid color -> desktop/config.json
        st.set_bg_color("#0063b1");
        let dcfg = config::read(&sb.root.join("nfua/desktop/config.json"));
        assert_eq!(config::get_in(&dcfg, "wallpaper.color"), Some(&json!("#0063b1")));
        assert_eq!(config::get_in(&dcfg, "wallpaper.mode"), Some(&json!("color")));

        // 2. Dark / Light + Accent -> shell/theme.json
        st.set_color_mode(0); // Light
        st.pick_palette_color(Some("#e81123"));
        let tcfg = config::read(&sb.root.join("nfua/shell/theme.json"));
        assert_eq!(tcfg.get("apps"), Some(&json!("light")));
        assert_eq!(tcfg.get("shell"), Some(&json!("light")));
        assert_eq!(tcfg.get("accent"), Some(&json!("#e81123")));

        // 3. Window frames target -> frames/config.json
        st.set_palette_target(PaletteTarget::Frames);
        st.pick_palette_color(Some("#107c10"));
        st.set_rounded_corners(true);
        st.set_buttons_left(true);
        let fcfg = config::read(&sb.root.join("nfua/frames/config.json"));
        assert_eq!(fcfg.get("title_active"), Some(&json!("#107c10")));
        assert_eq!(fcfg.get("title_follow_accent"), Some(&json!(false)));
        assert_eq!(fcfg.get("corner_radius"), Some(&json!(8)));
        assert_eq!(fcfg.get("button_side"), Some(&json!("left")));

        // 4. Taskbar target + Classic/Modern & Left/Centered -> taskbar/config.json
        st.set_palette_target(PaletteTarget::Taskbar);
        st.pick_palette_color(Some("follow"));
        st.set_taskbar_style("modern");
        st.set_taskbar_alignment("center");
        let tbcfg = config::read(&sb.root.join("nfua/taskbar/config.json"));
        assert_eq!(tbcfg.get("accent"), Some(&json!(true)));
        assert_eq!(tbcfg.get("style"), Some(&json!("modern")));
        assert_eq!(tbcfg.get("alignment"), Some(&json!("center")));
        assert_eq!(st.active_preset(), Some("left_dock"));

        // 5. Look preset Classic Desktop resets to classic/left/right/0
        st.apply_look_preset("classic");
        let tbcfg2 = config::read(&sb.root.join("nfua/taskbar/config.json"));
        let fcfg2 = config::read(&sb.root.join("nfua/frames/config.json"));
        assert_eq!(tbcfg2.get("style"), Some(&json!("classic")));
        assert_eq!(tbcfg2.get("alignment"), Some(&json!("left")));
        assert_eq!(fcfg2.get("button_side"), Some(&json!("right")));
        assert_eq!(fcfg2.get("corner_radius"), Some(&json!(0)));
        assert_eq!(st.active_preset(), Some("classic"));

        // 6. Desktop icon size, flags, and Desktop Icon Settings -> desktop/config.json
        st.set_icon_size(96);
        st.set_show_icons(false);
        st.set_auto_arrange(true);
        st.set_align_to_grid(false);
        st.set_desktop_icon_settings(true, true, true, true, false, true, false);
        let dcfg2 = config::read(&sb.root.join("nfua/desktop/config.json"));
        assert_eq!(dcfg2.get("icon_size"), Some(&json!(96)));
        assert_eq!(dcfg2.get("show_icons"), Some(&json!(false)));
        assert_eq!(dcfg2.get("auto_arrange"), Some(&json!(true)));
        assert_eq!(dcfg2.get("align_to_grid"), Some(&json!(false)));
        assert_eq!(config::get_in(&dcfg2, "special.network"), Some(&json!(true)));
        assert_eq!(dcfg2.get("shortcut_arrow"), Some(&json!(false)));

        // 7. Folder style -> explorer/config.json + settings/config.json
        st.set_folder_style("esports");
        let ecfg = config::read(&sb.root.join("nfua/explorer/config.json"));
        let scfg = config::read(&sb.root.join("nfua/settings/config.json"));
        assert_eq!(ecfg.get("folder_icons"), Some(&json!("esports")));
        assert_eq!(scfg.get("icon_style"), Some(&json!("sharp")));
    }

    #[test]
    fn test_personalize_ui_style_roundtrip_and_modern_tokens() {
        use nfua_common_rs::theme::ThemeTarget;

        let _guard = ENV_LOCK.lock().unwrap();
        let sb = SandboxEnv::new("ui_style");
        let mut st = PersonalizeState::load();
        assert_eq!(st.ui_style, UiStyle::Classic);

        // Set dark theme + accent first, then switch Menu & Flyout Style -> Modern
        st.set_color_mode(1); // Dark
        st.pick_palette_color(Some("#3898ff"));
        st.set_ui_style(UiStyle::Modern);
        assert_eq!(st.ui_style, UiStyle::Modern);
        assert_eq!(theme::ui_style(), UiStyle::Modern);

        // Verify theme.json atomically updated ui_style while preserving apps, shell, accent
        let tcfg = config::read(&sb.root.join("nfua/shell/theme.json"));
        assert_eq!(tcfg.get("ui_style"), Some(&json!("modern")));
        assert_eq!(tcfg.get("apps"), Some(&json!("dark")));
        assert_eq!(tcfg.get("shell"), Some(&json!("dark")));
        assert_eq!(tcfg.get("accent"), Some(&json!("#3898ff")));

        // Verify C6 Titanium Neon tokens from ModernTokens::current(ThemeTarget::Apps)
        let dark_tok = ModernTokens::current(ThemeTarget::Apps);
        assert_eq!(dark_tok.canvas, (0x06, 0x07, 0x09));
        assert_eq!(dark_tok.card, (0x12, 0x15, 0x1c));
        assert_eq!(dark_tok.r_card, 12);
        assert_eq!(dark_tok.r_input, 10);
        assert_eq!(dark_tok.r_pill, 999);

        // Switch to Light + back to Classic and verify sibling keys remain intact
        st.set_color_mode(0); // Light
        let light_tok = ModernTokens::current(ThemeTarget::Apps);
        assert_eq!(light_tok.canvas, (0xf5, 0xf6, 0xf9));
        assert_eq!(light_tok.card, (0xff, 0xff, 0xff));
        let tcfg_after_light = config::read(&sb.root.join("nfua/shell/theme.json"));
        assert_eq!(tcfg_after_light.get("ui_style"), Some(&json!("modern")));

        st.set_ui_style(UiStyle::Classic);
        assert_eq!(theme::ui_style(), UiStyle::Classic);
        let tcfg2 = config::read(&sb.root.join("nfua/shell/theme.json"));
        assert_eq!(tcfg2.get("ui_style"), Some(&json!("classic")));
        assert_eq!(tcfg2.get("apps"), Some(&json!("light")));
        assert_eq!(tcfg2.get("shell"), Some(&json!("light")));
        assert_eq!(tcfg2.get("accent"), Some(&json!("#3898ff")));
    }
}
