//! `nfua-taskbar-rs`: 1:1 Native Rust X11 Dock Taskbar (`x11rb` + MIT-SHM + FreeType).
//!
//! Complete 1:1 parity with Python `nfua-taskbar`:
//! - Native `_NET_WM_WINDOW_TYPE_DOCK` + `_NET_WM_STATE` (`STICKY`, `ABOVE`, `SKIP_TASKBAR`,
//!   `SKIP_PAGER`) + `_NET_WM_DESKTOP = 0xFFFFFFFF` + `_MOTIF_WM_HINTS` + `WM_HINTS(input=0)` +
//!   `WM_NORMAL_HINTS` + exact 12-element `_NET_WM_STRUT_PARTIAL` + `_NET_WM_STRUT` across all
//!   4 edges (`bottom`, `top`, `left`, `right`) + `HardEdgeGuard` (XFixes pointer barriers).
//! - Exact WCAG `accent.py` contrast-preserving color engine + all 11 `colors.*` overrides +
//!   live `inotify` reload on `shell/theme.json`, `taskbar/config.json`, and `shell/fonts.json`.
//! - Exact Classic & Modern styles, Left & Center alignment, Small/Medium/Large sizes,
//!   Classic & Modern running indicators, multi-window stacked cards, and unlocked drag-to-edge
//!   (all 4 screen edges) + drag-resize (`rows` / `vertical_width`) with RAII X11 grab guards.
//! - Start button with strict 90° sharp-corner 3×3 NFUA emblem (`rx=0` always), exact `glow.py`
//!   smooth radial neon hover/preset glow, zero `"Start"` tooltip clutter, and `Win+X` Power Menu.
//! - Signature **R25 Hidden-Process Wall**: retains withdrawn windows while `/proc/<pid>` is alive
//!   with dimmed icon (55% opacity), crisp amber dot badge, `"Window hidden — process still running"`
//!   tooltip, and right-click `Bring back` / `Force close` (enforcing `nfua_common_rs::protected`).
//! - Zero-flicker MIT-SHM popups (`WindowPreviewPopup` with XComposite frame redirection & zero
//!   recursive self-capture, `TrayOverflowPopup` with drag-to-hide/show/reorder, `ClockFlyoutPopup`
//!   for Solar Clock & Calendar, `VolumeFlyoutPopup`, and `TooltipPopup`).
//! - Full XDND v5 drag-over spring-loading (hover running button -> raise/activate or preview;
//!   hover peek strip -> show desktop; drop `.desktop` -> pin) + `.desktop` `Exec=` app launching.

mod arrange;
mod audio_route;
mod autohide;
mod battery;
// One Bluetooth A2DP stereo-lock WirePlumber helper for both the flyout and the Sound app.
#[path = "../../nfua-sound-rs/src/bt_stereo.rs"]
mod bt_stereo;
mod calendar;
mod config;
mod dbus_hooks;
mod desktop_launch;
// One scanner for the tray icon and for `nfua-devices --eject`, so both agree on every disk.
#[path = "../../nfua-devices-rs/src/removable.rs"]
mod drives;
mod edge;
mod glyphs;
mod hwkeys;
mod jump;
mod logo_patterns;
mod palette;
mod popup;
// One set of app keys and one file format for the flyout and the Sound app.
#[path = "../../nfua-sound-rs/src/routing.rs"]
mod routing;
mod sni;
mod solar;
mod sysinfo;
mod task_drag;
mod wall;
mod xdnd;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, BufWriter};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::config as common_cfg;
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch::{self, LockCheckOptions};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::session::{self, Leave};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeCache, ThemeMode, UiStyle};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, NotifyMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent,
    ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, GrabMode,
    GrabStatus, Gravity, InputFocus, NotifyMode, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::arrange::{compute_arrange_rects, ArrangeKind, ArrangeSnapshot, SavedWindowGeom};
use crate::autohide::AutoHideState;
use crate::battery::{
    draw_battery_glyph, format_tooltip_with_devices, merge_device_batteries,
    read_backlight_percent, read_battery, read_bluez_device_batteries, read_device_batteries,
    BatteryInfo, ChargeState, DeviceBattery,
};
use crate::calendar::{show_calendars_dialog, CalendarStore};
use crate::config::{
    compute_bar_rect_on_monitor, compute_layout_with_drives, config_path, flatten_for_hooks,
    gamemode_state_path, geometry_path, is_dryrun, key_table, nearest_edge, presets_state_path,
    socket_path, startmenu_state_path, switched_clock_items, taskview_state_path,
    write_nested_config, BarAlign, BarEdge, BarLayout, BarSize, BarStyle, SearchMode,
    TaskbarConfig, APP,
};
use crate::dbus_hooks::{HooksRequest, TaskbarDbusBridge};
use crate::desktop_launch::{
    apply_tray_move, command_on_path, desktop_icon_in, desktop_search_dirs, parse_desktop_exec,
    resolve_app_command, tray_drop_gap, tray_drop_indicator_rect, tray_landing_index,
};
use crate::drives::{scan as scan_removable_drives, RemovableDrive};
use crate::edge::{compute_struts, query_primary_monitor, HardEdgeGuard};
use crate::glyphs::{
    blit_straight_rgba_alpha, draw_ac_bubble_glyph, draw_chevron_glyph, draw_grip_dots,
    draw_magnifier_glyph, draw_network_glyph, draw_rounded_tile, draw_speaker_glyph,
    draw_start_logo_with_rule, draw_taskview_glyph, draw_text_centered_hv, draw_text_centered_v,
    draw_usb_eject_icon, draw_wall_dot, glyph_height, scale_rgba, IconRgba, Rgb,
};
use crate::hwkeys::{classify_hardware_keysym, keysym_for_keycode, replay_keycode_async, HardwareKeyAction};
use crate::jump::{
    load_desktop_jump_info, recent_files_for_app, DesktopAction, RecentFile,
};
use crate::logo_patterns::{
    cli_logo_render, listing_json, logo_patterns_path, program_of, read_patterns_file,
    resolve_pattern, winning_rule, GlowColor, LogoPatternsFile,
};
use crate::palette::{
    blend_over, parse_hex_color, rgb_to_hex, ResolvedPalette, DEFAULT_ACCENT,
};
use crate::popup::{
    today_ymd, BatteryFlyoutHit, BatteryFlyoutPopup, ClockFlyoutHit, ClockFlyoutPopup,
    DrivesFlyoutHit, DrivesFlyoutPopup, PreviewHit, TooltipPopup, TrayDragGhost,
    TrayOverflowPopup, VolumeFlyoutHit, VolumeFlyoutPopup, WindowPreviewPopup,
};
use crate::sni::{
    fetch_dbus_menu, try_sni_activate, ActivateResult, DbusMenuItem, SniCommand, SniItem,
    SniWatcher,
};
use crate::solar::{draw_compact_solar_sky, resolve_location, SolarState};
use crate::sysinfo::{
    format_clock_now, layout_label, read_xkb_layouts, AudioState, NetworkState, XkbHandle,
};
use crate::task_drag::{
    apply_order_by_id, canonical_pin_id, compute_drag_slot_and_pos, drag_threshold_exceeded,
    extract_pinned_order, is_pulled_off_bar, reconcile_button_order, reorder_vec, TaskDragState,
};
use crate::wall::{WallActionResult, WallEntry, WALL_TOOLTIP};
use crate::xdnd::{
    parse_desktop_pins_from_uri_list, XdndAction, XdndAtoms, XdndHoverState, XdndTarget,
};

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

// ---------------------------------------------------------------------------
// X11 Atoms
// ---------------------------------------------------------------------------

struct Atoms {
    wm_window_type: Atom,
    wm_window_type_dock: Atom,
    wm_window_type_desktop: Atom,
    wm_window_type_splash: Atom,
    wm_window_type_menu: Atom,
    wm_window_type_toolbar: Atom,
    wm_state: Atom,
    wm_state_sticky: Atom,
    wm_state_above: Atom,
    wm_state_skip_taskbar: Atom,
    wm_state_skip_pager: Atom,
    wm_state_hidden: Atom,
    wm_state_demands_attention: Atom,
    wm_state_max_horz: Atom,
    wm_state_max_vert: Atom,
    wm_state_fullscreen: Atom,
    wm_desktop: Atom,
    current_desktop: Atom,
    motif_wm_hints: Atom,
    wm_strut: Atom,
    wm_strut_partial: Atom,
    workarea: Atom,
    frame_extents: Atom,
    moveresize_window: Atom,
    client_list: Atom,
    client_list_stacking: Atom,
    active_window: Atom,
    showing_desktop: Atom,
    close_window: Atom,
    wm_change_state: Atom,
    wm_name: Atom,
    utf8_string: Atom,
    wm_pid: Atom,
    wm_icon: Atom,
    xkb_rules_names: Atom,
    xdnd: XdndAtoms,
}

impl Atoms {
    fn intern(conn: &RustConnection) -> Result<Self, String> {
        let get = |name: &str| -> Result<Atom, String> {
            conn.intern_atom(false, name.as_bytes())
                .map_err(|e| format!("intern {name}: {e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern reply {name}: {e}"))
        };
        Ok(Self {
            wm_window_type: get("_NET_WM_WINDOW_TYPE")?,
            wm_window_type_dock: get("_NET_WM_WINDOW_TYPE_DOCK")?,
            wm_window_type_desktop: get("_NET_WM_WINDOW_TYPE_DESKTOP")?,
            wm_window_type_splash: get("_NET_WM_WINDOW_TYPE_SPLASH")?,
            wm_window_type_menu: get("_NET_WM_WINDOW_TYPE_MENU")?,
            wm_window_type_toolbar: get("_NET_WM_WINDOW_TYPE_TOOLBAR")?,
            wm_state: get("_NET_WM_STATE")?,
            wm_state_sticky: get("_NET_WM_STATE_STICKY")?,
            wm_state_above: get("_NET_WM_STATE_ABOVE")?,
            wm_state_skip_taskbar: get("_NET_WM_STATE_SKIP_TASKBAR")?,
            wm_state_skip_pager: get("_NET_WM_STATE_SKIP_PAGER")?,
            wm_state_hidden: get("_NET_WM_STATE_HIDDEN")?,
            wm_state_demands_attention: get("_NET_WM_STATE_DEMANDS_ATTENTION")?,
            wm_state_max_horz: get("_NET_WM_STATE_MAXIMIZED_HORZ")?,
            wm_state_max_vert: get("_NET_WM_STATE_MAXIMIZED_VERT")?,
            wm_state_fullscreen: get("_NET_WM_STATE_FULLSCREEN")?,
            wm_desktop: get("_NET_WM_DESKTOP")?,
            current_desktop: get("_NET_CURRENT_DESKTOP")?,
            motif_wm_hints: get("_MOTIF_WM_HINTS")?,
            wm_strut: get("_NET_WM_STRUT")?,
            wm_strut_partial: get("_NET_WM_STRUT_PARTIAL")?,
            workarea: get("_NET_WORKAREA")?,
            frame_extents: get("_NET_FRAME_EXTENTS")?,
            moveresize_window: get("_NET_MOVERESIZE_WINDOW")?,
            client_list: get("_NET_CLIENT_LIST")?,
            client_list_stacking: get("_NET_CLIENT_LIST_STACKING")?,
            active_window: get("_NET_ACTIVE_WINDOW")?,
            showing_desktop: get("_NET_SHOWING_DESKTOP")?,
            close_window: get("_NET_CLOSE_WINDOW")?,
            wm_change_state: get("WM_CHANGE_STATE")?,
            wm_name: get("_NET_WM_NAME")?,
            utf8_string: get("UTF8_STRING")?,
            wm_pid: get("_NET_WM_PID")?,
            wm_icon: get("_NET_WM_ICON")?,
            xkb_rules_names: get("_XKB_RULES_NAMES")?,
            xdnd: XdndAtoms::intern(conn)?,
        })
    }
}

// ---------------------------------------------------------------------------
// App Icon Loading
// ---------------------------------------------------------------------------

fn find_no_margins_icon(name: &str, target_px: u32) -> Option<PathBuf> {
    let clean = name.strip_suffix(".desktop").unwrap_or(name).to_lowercase();
    if clean.is_empty() || clean.contains('/') || clean.contains("..") {
        return None;
    }
    let mut dirs = Vec::new();
    if let Ok(d) = env::var("NFUA_TASKBAR_ICONS_DIR") {
        if !d.is_empty() {
            dirs.push(PathBuf::from(d).join("apps"));
        }
    }
    dirs.push(
        paths::xdg_base(XdgKind::Data)
            .join("nfua")
            .join("taskbar")
            .join("icons")
            .join("apps"),
    );
    dirs.push(PathBuf::from("/usr/lib/nfua/nfua-taskbar/icons/apps"));
    dirs.push(PathBuf::from("/usr/share/nfua/taskbar/icons/apps"));
    if let Ok(exe) = env::current_exe() {
        if let Some(p) = exe.parent() {
            dirs.push(p.join("icons").join("apps"));
        }
    }
    for base in dirs {
        let folder = base.join(&clean);
        if !folder.is_dir() {
            continue;
        }
        let exact = folder.join(format!("{clean}_{target_px}.png"));
        if exact.is_file() {
            return Some(exact);
        }
        let svg = folder.join(format!("{clean}.svg"));
        if svg.is_file() {
            return Some(svg);
        }
        for sz in [48u32, 64, 32, 96, 128] {
            let cand = folder.join(format!("{clean}_{sz}.png"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn load_app_icon_exact(loader: &mut IconLoader, id: &str, target_px: u32) -> Option<IconRgba> {
    let mut candidates = vec![id.to_string()];
    let low = id.to_lowercase();
    if low != id {
        candidates.push(low.clone());
    }
    if let Some(rest) = low.strip_prefix("nfua") {
        if !rest.is_empty() && !rest.starts_with('-') {
            candidates.push(format!("nfua-{rest}"));
        }
    }
    for cand in &candidates {
        if let Some(nm_path) = find_no_margins_icon(cand, target_px) {
            if let Some(pix) = loader.load(&nm_path.to_string_lossy(), target_px) {
                return Some(IconRgba {
                    w: pix.w,
                    h: pix.h,
                    rgba: pix.rgba.clone(),
                });
            }
        }
        if let Some(pix) = loader.load(cand, target_px) {
            return Some(IconRgba {
                w: pix.w,
                h: pix.h,
                rgba: pix.rgba.clone(),
            });
        }
    }
    None
}

fn load_app_icon(loader: &mut IconLoader, id: &str, target_px: u32) -> Option<IconRgba> {
    if let Some(exact) = load_app_icon_exact(loader, id, target_px) {
        return Some(exact);
    }
    for cand in [
        "/usr/share/icons/elementary-xfce/mimetypes/48/application-x-executable.png",
        "/usr/share/icons/elementary-xfce-hidpi/mimetypes/48/application-x-executable.svg",
        "/usr/share/icons/Adwaita/scalable/mimetypes/application-x-executable.svg",
    ] {
        if Path::new(cand).is_file() {
            if let Some(pix) = loader.load(cand, target_px) {
                return Some(IconRgba {
                    w: pix.w,
                    h: pix.h,
                    rgba: pix.rgba.clone(),
                });
            }
        }
    }
    loader
        .load("application-x-executable", target_px)
        .map(|pix| IconRgba {
            w: pix.w,
            h: pix.h,
            rgba: pix.rgba.clone(),
        })
}

/// Names to look up a playing app's icon by, best first. The icon name comes last: apps built on a
/// shared web runtime send that runtime's icon name, not their own.
fn stream_icon_names(binary: &str, name: &str, icon_name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let binary = binary.trim().trim_end_matches(" (deleted)").rsplit('/').next().unwrap_or("");
    let binary = if routing::is_host_binary(binary) { "" } else { binary };
    let slug = name.split_whitespace().collect::<Vec<_>>().join("-").to_lowercase();
    for n in [binary, name.trim(), &slug, icon_name.trim()] {
        if !n.is_empty() && !out.iter().any(|o| o == n) {
            out.push(n.to_string());
        }
    }
    out
}

fn read_theme_custom_bg() -> Option<Rgb> {
    let map = common_cfg::read(&theme::theme_file());
    for key in ["taskbar_color", "taskbar_bg"] {
        if let Some(rgb) = map.get(key).and_then(Value::as_str).and_then(parse_hex_color) {
            return Some(rgb);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Tracked Windows, Task Buttons & Drag States
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TrackedWindow {
    win: Window,
    app_id: String,
    title: String,
    pid: u32,
    active: bool,
    urgent: bool,
    minimized: bool,
    icon: Option<IconRgba>,
}

/// What a plain click on a single-window taskbar button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskClickAction {
    Activate,
    Minimize,
}

/// Minimize only when the window is really the active, non-minimized one at click time.
/// `live_active` / `live_minimized` are the EWMH values read right now (`None` = unreadable:
/// fall back to the cached snapshot).
fn single_window_click_action(
    tw: &TrackedWindow,
    live_active: Option<Window>,
    live_minimized: Option<bool>,
) -> TaskClickAction {
    let active = live_active.map_or(tw.active, |a| a != 0 && a == tw.win);
    let minimized = live_minimized.unwrap_or(tw.minimized);
    if active && !minimized {
        TaskClickAction::Minimize
    } else {
        TaskClickAction::Activate
    }
}

#[derive(Clone)]
struct TaskButton {
    id: String,
    title: String,
    pinned: bool,
    windows: Vec<TrackedWindow>,
    wall_entry: Option<WallEntry>,
    active: bool,
    urgent: bool,
    icon: Option<IconRgba>,
    wall_dot_rect: Option<[i32; 4]>,
}

impl TaskButton {
    fn is_withdrawn(&self) -> bool {
        self.windows.is_empty() && self.wall_entry.is_some()
    }

    fn is_running(&self) -> bool {
        !self.windows.is_empty()
    }

    fn hover_tooltip(&self) -> Option<String> {
        if self.is_withdrawn() {
            Some(WALL_TOOLTIP.to_string())
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BarDragKind {
    Move,
    Resize,
}

struct BarDragState {
    kind: BarDragKind,
    start_root: (i32, i32),
    from_edge: BarEdge,
    from_rows: i32,
    from_vwidth: i32,
    active: bool,
    live_edge: BarEdge,
    live_rows: i32,
    live_vwidth: i32,
}

/// Icon for a tray item: a pixmap of at least `min_px` is used as sent (live icons), a smaller one
/// only when no sharp themed icon matches its icon name or, with no name, its id.
fn resolve_sni_icon_with(
    item: &SniItem,
    target_px: u32,
    min_px: u32,
    load: &mut dyn FnMut(&str, u32) -> Option<IconRgba>,
) -> Option<IconRgba> {
    if let Some(ref pm) = item.pixmap {
        // The shell's own tray icons are drawn live (graphs, counters) at every scale.
        let own_live = item.icon_name.is_empty() && item.id.starts_with("nfua-");
        if own_live || (pm.w >= min_px && pm.h >= min_px) {
            return Some(scale_rgba(&pm.rgba, pm.w, pm.h, target_px));
        }
    }
    if !item.icon_name.is_empty() {
        if !item.icon_theme_path.is_empty() {
            for ext in ["png", "svg"] {
                let cand =
                    Path::new(&item.icon_theme_path).join(format!("{}.{ext}", item.icon_name));
                if cand.is_file() {
                    if let Some(ic) = load(&cand.to_string_lossy(), target_px) {
                        return Some(ic);
                    }
                }
            }
        }
        if let Some(ic) = load(&item.icon_name, target_px) {
            return Some(ic);
        }
    }
    if let Some(ref pm) = item.pixmap {
        let id_low = item.id.trim().to_lowercase();
        if item.icon_name.is_empty() && !id_low.is_empty() {
            let cands = [
                id_low.clone(),
                format!("{id_low}-tray"),
                id_low.replace(' ', "-"),
            ];
            if let Some(ic) = cands.iter().find_map(|c| load(c, target_px)) {
                return Some(ic);
            }
        }
        return Some(scale_rgba(&pm.rgba, pm.w, pm.h, target_px));
    }
    load("application-x-executable", target_px)
}

struct TrayDragState {
    id: String,
    bus: String,
    path: String,
    #[allow(dead_code)]
    from_bar: bool,
    start_root: (i32, i32),
    active: bool,
    over_overflow: bool,
    /// Visual gap among the visible tray icons (`0..=len`), where the drop bar is painted.
    drop_bar_idx: Option<usize>,
    drop_overflow_idx: Option<usize>,
}

// ---------------------------------------------------------------------------
// Context Menu Builders (1:1 with Python Beta 1.3 & User Screenshot!)
// ---------------------------------------------------------------------------

fn build_winx_menu() -> Vec<MenuItem> {
    vec![
        MenuItem::action("apps_features", "Apps and Features").with_icon("nfua-programs"),
        MenuItem::action("power_options", "Power Options").with_icon("nfua-power"),
        MenuItem::action("event_viewer", "Event Viewer").with_icon("nfua-eventviewer"),
        MenuItem::action("system", "System").with_icon("nfua-msinfo"),
        MenuItem::action("device_mgr", "Device Manager").with_icon("nfua-devmgr"),
        MenuItem::action("network_conn", "Network Connections").with_icon("nfua-network"),
        MenuItem::action("disk_mgmt", "Disk Management").with_icon("nfua-diskmgmt"),
        MenuItem::action("comp_mgmt", "Computer Management").with_icon("nfua-compmgmt"),
        MenuItem::Separator,
        MenuItem::action("terminal", "Terminal").with_icon("utilities-terminal"),
        MenuItem::action("terminal_admin", "Terminal (Admin)").with_icon("utilities-terminal"),
        MenuItem::Separator,
        MenuItem::action("task_mgr", "Task Manager")
            .with_icon("nfua-taskmgr")
            .with_shortcut("Ctrl+Shift+Esc"),
        MenuItem::action("settings", "Settings")
            .with_icon("nfua-settings-control")
            .with_shortcut("Win+I"),
        MenuItem::action("start_settings", "Start Menu settings")
            .with_icon("nfua-settings-control"),
        MenuItem::action("explorer", "File Explorer")
            .with_icon("nfua-explorer")
            .with_shortcut("Win+E"),
        MenuItem::action("search", "Search")
            .with_icon("nfua-search")
            .with_shortcut("Win+S"),
        MenuItem::action("run", "Run")
            .with_icon("nfua-run")
            .with_shortcut("Win+R"),
        MenuItem::Separator,
        MenuItem::submenu(
            "Shut down or sign out",
            vec![
                MenuItem::action("sign_out", "Sign out"),
                MenuItem::action("lock", "Lock").with_shortcut("Win+L"),
                MenuItem::action("restart", "Restart"),
                MenuItem::action("shutdown", "Shut down").with_danger(),
            ],
        ),
        MenuItem::action("desktop", "Desktop"),
    ]
}

fn build_taskbar_empty_menu(
    cfg: &TaskbarConfig,
    showing_desktop: bool,
    has_battery: bool,
) -> Vec<MenuItem> {
    build_taskbar_empty_menu_with_undo(cfg, showing_desktop, has_battery, None)
}

fn build_taskbar_empty_menu_with_undo(
    cfg: &TaskbarConfig,
    showing_desktop: bool,
    has_battery: bool,
    undo_label: Option<&str>,
) -> Vec<MenuItem> {
    let radio = |on: bool| if on { MenuMark::Radio } else { MenuMark::None };
    let check = |on: bool| if on { MenuMark::Check } else { MenuMark::None };
    let can_center = cfg.can_center();
    let eff_align = cfg.effective_alignment();
    let mut items = vec![
        MenuItem::submenu(
            "Search",
            vec![
                MenuItem::action("search_hidden", "Hidden")
                    .with_mark(radio(cfg.search_mode == SearchMode::Hidden)),
                MenuItem::action("search_icon", "Show search icon")
                    .with_mark(radio(cfg.search_mode == SearchMode::Icon)),
                MenuItem::action("search_box", "Show search box")
                    .with_mark(radio(cfg.search_mode == SearchMode::Box)),
            ],
        ),
        MenuItem::action("toggle_taskview", "Show Task View button")
            .with_mark(check(cfg.taskview_shown)),
        MenuItem::Separator,
        MenuItem::action("arrange_cascade", "Cascade windows"),
        MenuItem::action("arrange_stacked", "Show windows stacked"),
        MenuItem::action("arrange_side", "Show windows side by side"),
    ];
    if let Some(ulabel) = undo_label {
        items.push(MenuItem::action("arrange_undo", ulabel));
    }
    items.extend([
        MenuItem::action(
            "desktop",
            if showing_desktop {
                "Show open windows"
            } else {
                "Show the desktop"
            },
        ),
        MenuItem::Separator,
        MenuItem::action("toggle_locked", "Lock the taskbar").with_mark(check(cfg.locked)),
        MenuItem::submenu(
            "Taskbar size",
            vec![
                MenuItem::action("size_small", "Small").with_mark(radio(cfg.size == BarSize::Small)),
                MenuItem::action("size_normal", "Medium")
                    .with_mark(radio(cfg.size == BarSize::Normal)),
                MenuItem::action("size_large", "Large").with_mark(radio(cfg.size == BarSize::Large)),
            ],
        ),
        MenuItem::submenu(
            "Taskbar style",
            vec![
                MenuItem::action("style_classic", "Classic")
                    .with_mark(radio(cfg.style == BarStyle::Classic)),
                MenuItem::action("style_modern", "Modern")
                    .with_mark(radio(cfg.style == BarStyle::Modern)),
            ],
        ),
        MenuItem::submenu(
            "Icon position",
            vec![
                MenuItem::action("align_left", "Left")
                    .with_mark(radio(eff_align == BarAlign::Left)),
                MenuItem::action("align_center", "Centered")
                    .with_mark(radio(eff_align == BarAlign::Center))
                    .with_enabled(can_center),
            ],
        ),
        MenuItem::submenu(
            "Running app indicator",
            vec![
                MenuItem::action("ind_classic", "Classic")
                    .with_mark(radio(!cfg.indicator_modern)),
                MenuItem::action("ind_modern", "Modern")
                    .with_mark(radio(cfg.indicator_modern)),
            ],
        ),
        MenuItem::action("tray_settings", "Customize notification area icons..."),
        MenuItem::submenu("Turn system icons on or off", {
            let mut sys_rows = vec![
                MenuItem::action("sys_clock", "Clock").with_mark(check(cfg.show_clock)),
                MenuItem::action("sys_volume", "Volume").with_mark(check(cfg.show_volume)),
                MenuItem::action("sys_network", "Network").with_mark(check(cfg.show_network)),
                MenuItem::action("sys_layout", "Input Indicator").with_mark(check(cfg.show_layout)),
                MenuItem::action("sys_ac", "Action Center")
                    .with_mark(check(cfg.show_actioncenter)),
            ];
            if has_battery {
                sys_rows.push(
                    MenuItem::action("sys_battery", "Battery").with_mark(check(cfg.show_battery)),
                );
            }
            sys_rows
        }),
        MenuItem::Separator,
        MenuItem::action("task_mgr", "Task Manager").with_icon("nfua-taskmgr"),
        MenuItem::action("taskbar_settings", "Taskbar settings").with_icon("nfua-settings-control"),
    ]);
    items
}

fn dbus_menu_to_items(items: &[DbusMenuItem]) -> Vec<MenuItem> {
    items
        .iter()
        .map(|it| {
            if it.is_separator {
                MenuItem::Separator
            } else if !it.children.is_empty() && it.enabled {
                MenuItem::submenu(&it.label, dbus_menu_to_items(&it.children))
            } else {
                let mark = match it.checked {
                    Some(true) => MenuMark::Check,
                    _ => MenuMark::None,
                };
                MenuItem::action(format!("dbusmenu:{}", it.id), &it.label)
                    .with_enabled(it.enabled)
                    .with_mark(mark)
            }
        })
        .collect()
}

fn build_clock_menu(
    cfg: &TaskbarConfig,
    showing_desktop: bool,
    has_battery: bool,
) -> Vec<MenuItem> {
    let radio = |on: bool| if on { MenuMark::Radio } else { MenuMark::None };
    let check = |on: bool| if on { MenuMark::Check } else { MenuMark::None };
    let mut items = vec![
        MenuItem::action("clock_adjust_datetime", "Adjust date/time")
            .with_icon("nfua-settings-control"),
        MenuItem::action("clock_open_app", "Open Clock").with_icon("nfua-clock"),
        MenuItem::Separator,
        MenuItem::action("clock_mode_solar", "Solar clock").with_mark(radio(cfg.use_solar_clock)),
        MenuItem::action("clock_mode_system", "System clock and calendar")
            .with_mark(radio(!cfg.use_solar_clock)),
        MenuItem::action("clock_toggle_seconds", "Show seconds")
            .with_mark(check(cfg.clock_seconds)),
        MenuItem::Separator,
        MenuItem::action("clock_calendars", "Calendars..."),
        MenuItem::action("clock_refresh_calendars", "Refresh calendar events"),
        MenuItem::Separator,
    ];
    items.extend(build_taskbar_empty_menu(cfg, showing_desktop, has_battery));
    items
}

fn build_battery_menu(cfg: &TaskbarConfig) -> Vec<MenuItem> {
    let check = |on: bool| if on { MenuMark::Check } else { MenuMark::None };
    vec![
        MenuItem::action("bat_power_options", "Power Options").with_icon("nfua-power"),
        MenuItem::action("bat_settings", "Battery settings").with_icon("nfua-settings-control"),
        MenuItem::Separator,
        MenuItem::action("bat_toggle_percent", "Show percentage")
            .with_mark(check(cfg.battery_show_percent)),
    ]
}

#[cfg(test)]
fn build_task_button_menu(btn: &TaskButton) -> Vec<MenuItem> {
    build_task_button_menu_with_jump(btn, &[], &[])
}

fn build_task_button_menu_with_jump(
    btn: &TaskButton,
    actions: &[DesktopAction],
    recent: &[RecentFile],
) -> Vec<MenuItem> {
    let mut items = Vec::new();
    if let Some(ref we) = btn.wall_entry {
        if btn.windows.is_empty() {
            items.push(MenuItem::action("bring_back", "Bring back"));
            let prot = wall::is_protected_pid(we.pid);
            let mut fc = MenuItem::action("force_close", "Force close").with_danger();
            if prot {
                fc = fc.with_enabled(false);
            }
            items.push(fc);
            items.push(MenuItem::Separator);
        }
    }
    if !recent.is_empty() {
        items.push(MenuItem::action("jump_hdr_recent", "Recent").with_enabled(false));
        for (i, rf) in recent.iter().take(6).enumerate() {
            items.push(MenuItem::action(format!("jump_recent:{i}"), &rf.name));
        }
        items.push(MenuItem::Separator);
    }
    if !actions.is_empty() {
        items.push(MenuItem::action("jump_hdr_tasks", "Tasks").with_enabled(false));
        for (i, act) in actions.iter().enumerate() {
            let mut mi = MenuItem::action(format!("jump_action:{i}"), &act.name);
            if !act.icon.is_empty() {
                mi = mi.with_icon(&act.icon);
            }
            items.push(mi);
        }
        items.push(MenuItem::Separator);
    }
    items.push(MenuItem::action("new_window", btn.title.clone()));
    items.push(MenuItem::action(
        if btn.pinned { "unpin" } else { "pin" },
        if btn.pinned {
            "Unpin from taskbar"
        } else {
            "Pin to taskbar"
        },
    ));
    if !btn.windows.is_empty() {
        items.push(MenuItem::Separator);
        let all_prot = btn
            .windows
            .iter()
            .all(|tw| tw.pid > 1 && wall::is_protected_pid(tw.pid));
        let mut et = MenuItem::action("end_task", "End task").with_danger();
        if all_prot {
            et = et.with_enabled(false);
        }
        items.push(et);
        let label = if btn.windows.len() == 1 {
            "Close window"
        } else {
            "Close all windows"
        };
        items.push(MenuItem::action("close_win", label).with_shortcut("Alt+F4"));
    }
    items
}

fn build_volume_menu(muted: bool) -> Vec<MenuItem> {
    vec![
        MenuItem::action("vol_mixer", "Open Volume mixer"),
        MenuItem::action("vol_settings", "Open Sound settings"),
        MenuItem::action("vol_sounds", "Sounds"),
        MenuItem::action("vol_playback", "Playback devices"),
        MenuItem::action("vol_recording", "Recording devices"),
        MenuItem::Separator,
        MenuItem::action("vol_mute", if muted { "Unmute" } else { "Mute" }),
    ]
}

/// A tray icon released neither over a bar slot nor over the overflow (chevron / panel) was
/// pulled off the taskbar: that cancels the drag (nothing moves, nothing is saved) instead of
/// moving the icon to the end of the tray.
fn tray_drop_is_cancel(over_overflow: bool, drop_bar_idx: Option<usize>) -> bool {
    !over_overflow && drop_bar_idx.is_none()
}

/// True when root point `(x, y)` lies inside `r = [x, y, w, h]`.
fn point_in_rect(r: [i32; 4], x: i32, y: i32) -> bool {
    x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]
}

// ---------------------------------------------------------------------------
// Flyout keyboard focus (Escape closes, focus moving to another app closes)
// ---------------------------------------------------------------------------

/// X11 `PointerRoot` focus value.
const FOCUS_POINTER_ROOT: Window = 1;

/// True when the keyboard focus now sits in another program's window: `chain` is the focus
/// window followed by its ancestors up to the root, `clients` the window manager's
/// `_NET_CLIENT_LIST`. Only a managed app window (or a child of one) counts; the window
/// manager's own fallback window, the root and the taskbar's windows never do, so a flyout
/// switching to another one (focus falls back for a moment) is not closed by mistake.
fn focus_moved_to_other_app(chain: &[Window], ours: &[Window], clients: &[Window]) -> bool {
    match chain.first() {
        None => false,
        Some(&now) if now == x11rb::NONE || now == FOCUS_POINTER_ROOT => false,
        Some(_) => {
            !chain.iter().any(|w| ours.contains(w)) && chain.iter().any(|w| clients.contains(w))
        }
    }
}

/// Where the keyboard focus goes back after a flyout that took it was closed with Escape or by
/// its own taskbar icon: the window that had it before the flyout opened, or `PointerRoot` when
/// that was none, the root or one of our own windows. Any other close by a click restores
/// nothing: the window manager focuses what was clicked (an app, or the window a task button
/// activates), and a later restore with a newer timestamp would override that choice.
fn focus_to_restore(prev: Window, root: Window, ours: &[Window]) -> Window {
    if prev == x11rb::NONE || prev == root || ours.contains(&prev) {
        FOCUS_POINTER_ROOT
    } else {
        prev
    }
}

// ---------------------------------------------------------------------------
// RAII Drag Grab Guard (owned Rc<RustConnection> so leaked grabs are impossible)
// ---------------------------------------------------------------------------

struct DragGrabGuard {
    conn: Rc<RustConnection>,
    has_ptr: bool,
    has_kbd: bool,
}

impl DragGrabGuard {
    fn acquire(conn: Rc<RustConnection>, win: Window) -> Self {
        let mask = EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let has_ptr = conn
            .grab_pointer(
                false,
                win,
                mask,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        let has_kbd = conn
            .grab_keyboard(
                false,
                win,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        let _ = conn.flush();
        Self {
            conn,
            has_ptr,
            has_kbd,
        }
    }
}

impl Drop for DragGrabGuard {
    fn drop(&mut self) {
        if self.has_ptr {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        }
        if self.has_kbd {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        }
        let _ = self.conn.flush();
    }
}

// ---------------------------------------------------------------------------
// Taskbar Daemon
// ---------------------------------------------------------------------------

struct TaskbarDaemon {
    conn: Rc<RustConnection>,
    screen_num: usize,
    root: Window,
    depth: u8,
    scale: f32,
    atoms: Atoms,
    pkeys: PhysicalKeys,
    win: Window,
    gc: u32,
    surface: ShmSurface,
    cursors: CursorManager,
    wheel: WheelCoalescer,
    table: KeyTable,
    raw_cfg: Map<String, Value>,
    cfg: TaskbarConfig,
    theme_cache: ThemeCache,
    theme_mode: ThemeMode,
    ui_style: UiStyle,
    accent_rgb: Rgb,
    theme_custom_bg: Option<Rgb>,
    smoothing: FontSmoothing,
    text_engine: Option<TextEngine>,
    mon_rect: [i32; 4],
    screen_size: (i32, i32),
    layout: BarLayout,
    bar_rect: [i32; 4],
    hard_edge: Option<HardEdgeGuard>,
    bar_drag: Option<BarDragState>,
    tray_drag: Option<TrayDragState>,
    task_drag: Option<TaskDragState>,
    xdnd_state: XdndHoverState,
    tracked_windows: HashMap<Window, TrackedWindow>,
    window_order: Vec<Window>,
    wall_entries: HashMap<Window, WallEntry>,
    last_wall_action: Option<WallActionResult>,
    buttons: Vec<TaskButton>,
    task_order: Vec<String>,
    last_pinned_canon: Vec<String>,
    icon_loader: IconLoader,
    app_icon_cache: HashMap<(String, u32), Option<IconRgba>>,
    sni: SniWatcher,
    sni_items: Vec<SniItem>,
    bar_tray_items: Vec<SniItem>,
    overflow_tray_items: Vec<SniItem>,
    sni_own_watcher: bool,
    xkb: Option<XkbHandle>,
    xkb_layouts: Vec<String>,
    xkb_group: usize,
    audio: AudioState,
    network: NetworkState,
    battery: Option<BatteryInfo>,
    device_batteries: Vec<DeviceBattery>,
    bluez_batteries: Arc<Mutex<Vec<DeviceBattery>>>,
    last_battery_poll: Instant,
    drives: Vec<RemovableDrive>,
    last_drives_poll: Instant,
    drives_popup: DrivesFlyoutPopup,
    solar_loc: (f64, f64, String),
    solar_state: Option<SolarState>,
    last_solar_min: i64,
    active_logo_states: HashMap<String, Option<Instant>>,
    logo_patterns: LogoPatternsFile,
    logo_patterns_error: Option<String>,
    logo_rule_winner: Option<(usize, String)>,
    active_preset: Option<String>,
    dbus_hooks: TaskbarDbusBridge,
    autohide: AutoHideState,
    autohide_sensor: Option<Window>,
    bar_mapped: bool,
    last_arrange: Option<ArrangeSnapshot>,
    last_jump_actions: Vec<DesktopAction>,
    last_jump_recent: Vec<RecentFile>,
    last_jump_app_id: String,
    startmenu_open: bool,
    taskview_open: bool,
    unread_count: u32,
    manual_unread: Option<u32>,
    hover_part: Option<String>,
    hover_task: Option<usize>,
    hover_tray_idx: Option<usize>,
    hover_since: Option<Instant>,
    preview_hide_at: Option<Instant>,
    pointer_in_preview: bool,
    tooltip_popup: TooltipPopup,
    preview_popup: WindowPreviewPopup,
    overflow_popup: TrayOverflowPopup,
    tray_ghost: TrayDragGhost,
    clock_popup: ClockFlyoutPopup,
    calendar: CalendarStore,
    volume_popup: VolumeFlyoutPopup,
    audio_routes: audio_route::RouteWatcher,
    battery_popup: BatteryFlyoutPopup,
    last_clock_key: String,
    last_sys_poll: Instant,
    redraw_count: u64,
    last_redraw_ms: f64,
    watcher: Option<FileWatcher>,
    last_spawned: Option<String>,
    /// Keyboard focus taken by an open click-opened flyout: `(flyout window, focus before)`.
    flyout_focus: Option<(Window, Window)>,
    /// The open flyout was closed with Escape or its own icon: hand the keyboard focus back to
    /// `flyout_focus.1`.
    flyout_restore_focus: bool,
}

impl TaskbarDaemon {
    fn new(table: KeyTable) -> Result<Self, String> {
        shm_surface::configure_glibc_allocator();
        let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("X11: {e}"))?;
        let conn = Rc::new(conn);
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let depth = screen.root_depth;
        let scale = detect_scale_strict(Some(&conn), screen_num);
        let atoms = Atoms::intern(&conn)?;
        let pkeys = PhysicalKeys::from_connection(&conn);

        let raw_cfg = common_cfg::read(&config_path());
        let cfg = TaskbarConfig::from_raw(&raw_cfg);
        let theme_cache = ThemeCache::new();
        let snap = theme_cache.snapshot().clone();
        let theme_mode = snap.shell_mode;
        let ui_style = theme_cache.ui_style();
        let accent_rgb = theme::hex_to_rgb(&snap.accent).unwrap_or(DEFAULT_ACCENT);
        let theme_custom_bg = read_theme_custom_bg();
        let smoothing = theme::font_smoothing();
        let mut text_engine = TextEngine::new(None);
        if let Some(ref mut e) = text_engine {
            e.set_mode(match smoothing {
                FontSmoothing::Off => TextMode::HardPixel,
                FontSmoothing::On => TextMode::Smooth,
            });
        }

        let (mon_rect, screen_size) = query_primary_monitor(&conn, screen_num);
        let bar_rect = compute_bar_rect_on_monitor(&cfg, mon_rect, scale);

        let win = conn.generate_id().map_err(|e| format!("gen id: {e}"))?;
        let aux = CreateWindowAux::new()
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::ENTER_WINDOW
                    | EventMask::LEAVE_WINDOW
                    | EventMask::KEY_PRESS
                    | EventMask::STRUCTURE_NOTIFY,
            )
            .background_pixmap(x11rb::NONE)
            .bit_gravity(Gravity::NORTH_WEST);
        conn.create_window(
            depth,
            win,
            root,
            bar_rect[0] as i16,
            bar_rect[1] as i16,
            bar_rect[2].max(1) as u16,
            bar_rect[3].max(1) as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &aux,
        )
        .map_err(|e| format!("create dock window: {e}"))?;

        let gc = conn.generate_id().map_err(|e| format!("gen gc: {e}"))?;
        conn.create_gc(gc, win, &CreateGCAux::new())
            .map_err(|e| format!("create gc: {e}"))?;

        let _ = conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE | EventMask::SUBSTRUCTURE_NOTIFY),
        );
        let _ = randr::select_input(
            &conn,
            root,
            NotifyMask::SCREEN_CHANGE | NotifyMask::OUTPUT_CHANGE,
        );

        let mut surface = ShmSurface::new(&conn);
        surface.ensure_size(&conn, bar_rect[2].max(1) as u32, bar_rect[3].max(1) as u32);
        let cursors = CursorManager::new(&conn, screen_num, scale);
        let preview_popup = WindowPreviewPopup::new(&conn);
        let hard_edge = HardEdgeGuard::new(&conn);

        let watch_paths = vec![
            config_path(),
            logo_patterns_path(),
            theme::theme_file(),
            theme::fonts_file(),
            startmenu_state_path(),
            taskview_state_path(),
            gamemode_state_path(),
            presets_state_path(),
        ];
        let watcher = FileWatcher::new(&watch_paths).ok();

        let (logo_patterns, logo_patterns_error) = match read_patterns_file(&logo_patterns_path()) {
            Ok(data) => (data, None),
            Err(e) => (LogoPatternsFile::default(), Some(e)),
        };

        let dbus_hooks = TaskbarDbusBridge::start();
        let autohide = AutoHideState::new(cfg.autohide);
        let drives = if cfg.drives_enabled {
            scan_removable_drives()
        } else {
            Vec::new()
        };

        let tray_ico_px = (16.0 * scale).round().max(16.0) as u32;
        let sni = SniWatcher::start(tray_ico_px);
        let xkb = XkbHandle::open();
        let xkb_layouts = read_xkb_layouts(&conn, root, atoms.xkb_rules_names);
        let xkb_group = xkb.as_ref().map(|x| x.active_group()).unwrap_or(0);

        let mut audio = AudioState::default();
        audio.refresh();
        let mut network = NetworkState::default();
        network.refresh();
        let battery = read_battery();
        let device_batteries = read_device_batteries();
        let bluez_batteries: Arc<Mutex<Vec<DeviceBattery>>> = Arc::new(Mutex::new(Vec::new()));
        if !is_dryrun() && !paths::in_test() && !paths::in_automation() {
            let slot = Arc::clone(&bluez_batteries);
            let _ = std::thread::Builder::new()
                .name("nfua-bt-bat".into())
                .spawn(move || {
                    let devs = read_bluez_device_batteries();
                    if let Ok(mut g) = slot.lock() {
                        *g = devs;
                    }
                });
        }

        let solar_loc = resolve_location(cfg.solar_lat, cfg.solar_lon);
        let solar_state = Some(SolarState::now(solar_loc.0, solar_loc.1));
        let xdnd_state = XdndHoverState::new(cfg.spring_ms);
        let mut calendar = CalendarStore::load();
        if !is_dryrun() && calendar.feed_count() > 0 {
            calendar.maybe_refresh(false);
        }

        let last_pinned_canon: Vec<String> =
            cfg.pinned.iter().map(|s| canonical_pin_id(s)).collect();

        let mut daemon = Self {
            conn,
            screen_num,
            root,
            depth,
            scale,
            atoms,
            pkeys,
            win,
            gc,
            surface,
            cursors,
            wheel: WheelCoalescer::new(),
            table,
            raw_cfg,
            cfg,
            theme_cache,
            theme_mode,
            ui_style,
            accent_rgb,
            theme_custom_bg,
            smoothing,
            text_engine,
            mon_rect,
            screen_size,
            layout: BarLayout::default(),
            bar_rect,
            hard_edge,
            bar_drag: None,
            tray_drag: None,
            task_drag: None,
            xdnd_state,
            tracked_windows: HashMap::new(),
            window_order: Vec::new(),
            wall_entries: HashMap::new(),
            last_wall_action: None,
            buttons: Vec::new(),
            task_order: Vec::new(),
            last_pinned_canon,
            icon_loader: IconLoader::new(),
            app_icon_cache: HashMap::new(),
            sni,
            sni_items: Vec::new(),
            bar_tray_items: Vec::new(),
            overflow_tray_items: Vec::new(),
            sni_own_watcher: false,
            xkb,
            xkb_layouts,
            xkb_group,
            audio,
            network,
            battery,
            device_batteries,
            bluez_batteries,
            last_battery_poll: Instant::now(),
            drives,
            last_drives_poll: Instant::now(),
            drives_popup: DrivesFlyoutPopup::new(),
            solar_loc,
            solar_state,
            last_solar_min: 0,
            active_logo_states: HashMap::new(),
            logo_patterns,
            logo_patterns_error,
            logo_rule_winner: None,
            active_preset: None,
            dbus_hooks,
            autohide,
            autohide_sensor: None,
            bar_mapped: false,
            last_arrange: None,
            last_jump_actions: Vec::new(),
            last_jump_recent: Vec::new(),
            last_jump_app_id: String::new(),
            startmenu_open: false,
            taskview_open: false,
            unread_count: 0,
            manual_unread: None,
            hover_part: None,
            hover_task: None,
            hover_tray_idx: None,
            hover_since: None,
            preview_hide_at: None,
            pointer_in_preview: false,
            tooltip_popup: TooltipPopup::new(),
            preview_popup,
            overflow_popup: TrayOverflowPopup::new(),
            tray_ghost: TrayDragGhost::new(),
            clock_popup: ClockFlyoutPopup::new(),
            calendar,
            volume_popup: VolumeFlyoutPopup::new(),
            audio_routes: Default::default(),
            battery_popup: BatteryFlyoutPopup::new(),
            last_clock_key: String::new(),
            last_sys_poll: Instant::now(),
            redraw_count: 0,
            last_redraw_ms: 0.0,
            watcher,
            last_spawned: None,
            flyout_focus: None,
            flyout_restore_focus: false,
        };

        daemon.apply_dock_properties(true);
        daemon.refresh_runtime_states();
        daemon.sync_sni();
        daemon.refresh_windows(false);
        daemon.scan_withdrawn_root_windows();
        // Zero-flicker: paint initial SHM frame BEFORE mapping!
        daemon.relayout_only();
        daemon.render_bar_pixels();
        daemon.sync_autohide_window(true);
        let _ = daemon.conn.flush();
        daemon.write_geometry_atomic();
        shm_surface::trim_heap();

        Ok(daemon)
    }

    fn current_palette(&self) -> ResolvedPalette {
        ResolvedPalette::resolve(
            self.theme_mode,
            self.cfg.style,
            self.cfg.accent,
            self.accent_rgb,
            self.theme_custom_bg,
            &self.cfg.colors,
        )
    }

    fn apply_dock_properties(&self, update_struts: bool) {
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            self.atoms.wm_window_type,
            AtomEnum::ATOM,
            &[self.atoms.wm_window_type_dock],
        );
        // Strictly match EWMH DOCK semantics (NO _NET_WM_STATE_ABOVE!):
        // In xfwm4, DOCK sits above normal windows AND automatically goes behind fullscreen games
        // (_NET_WM_STATE_FULLSCREEN). Adding ABOVE would pin the bar on top of fullscreen games!
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            self.atoms.wm_state,
            AtomEnum::ATOM,
            &[
                self.atoms.wm_state_sticky,
                self.atoms.wm_state_skip_taskbar,
                self.atoms.wm_state_skip_pager,
            ],
        );
        // Sticky on ALL workspaces (matches GTK self.stick())
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            self.atoms.wm_desktop,
            AtomEnum::CARDINAL,
            &[0xFFFF_FFFFu32],
        );
        // Undecorated (matches GTK set_decorated(False))
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            self.atoms.motif_wm_hints,
            self.atoms.motif_wm_hints,
            &[2u32, 0, 0, 0, 0],
        );
        // Never steal keyboard focus (WM_HINTS: InputHint=1, input=0)
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            AtomEnum::WM_HINTS,
            AtomEnum::WM_HINTS,
            &[1u32, 0, 0, 0, 0, 0, 0, 0, 0],
        );
        // Position & gravity hints WITHOUT locking PMinSize/PMaxSize so xfwm4 never refuses
        // live unlocked drag-move (horizontal <-> vertical) or drag-resize (rows / vertical_width)!
        let [bx, by, bw, bh] = self.bar_rect;
        let flags = 1u32 | 2 | 4 | 8 | 512; // USPos|PPos|USSize|PSize|PWinGravity
        let size_hints: [u32; 18] = [
            flags,
            bx.max(0) as u32,
            by.max(0) as u32,
            bw.max(1) as u32,
            bh.max(1) as u32,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            1, // NorthWestGravity
        ];
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            AtomEnum::WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            &size_hints,
        );
        let _ = self.conn.change_property8(
            PropMode::REPLACE,
            self.win,
            self.atoms.wm_name,
            self.atoms.utf8_string,
            b"nfua-taskbar",
        );
        let _ = self.conn.change_property8(
            PropMode::REPLACE,
            self.win,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"nfua-taskbar\0nfua-taskbar\0",
        );
        // Advertise XDND v5 for drag-over raise & .desktop drop!
        self.atoms.xdnd.advertise(&self.conn, self.win);

        if update_struts {
            let (partial, legacy) = compute_struts(
                self.cfg.edge,
                self.bar_rect,
                self.mon_rect,
                self.screen_size,
                self.cfg.autohide,
            );
            let _ = self.conn.change_property32(
                PropMode::REPLACE,
                self.win,
                self.atoms.wm_strut_partial,
                AtomEnum::CARDINAL,
                &partial,
            );
            if let Some(strut4) = legacy {
                let _ = self.conn.change_property32(
                    PropMode::REPLACE,
                    self.win,
                    self.atoms.wm_strut,
                    AtomEnum::CARDINAL,
                    &strut4,
                );
            } else {
                let _ = self.conn.delete_property(self.win, self.atoms.wm_strut);
            }
        }
        let _ = self.conn.flush();
    }

    fn assert_ewmh_dock_state(&self) {
        // Send _NET_WM_STATE_ADD (1) for STICKY + SKIP_TASKBAR + SKIP_PAGER, and explicitly
        // REMOVE (0) _NET_WM_STATE_ABOVE so fullscreen games always cover the DOCK window.
        self.send_root_client_message(
            self.atoms.wm_state,
            self.win,
            [0, self.atoms.wm_state_above, 0, 2, 0],
        );
        self.send_root_client_message(
            self.atoms.wm_state,
            self.win,
            [1, self.atoms.wm_state_sticky, 0, 2, 0],
        );
        self.send_root_client_message(
            self.atoms.wm_state,
            self.win,
            [
                1,
                self.atoms.wm_state_skip_taskbar,
                self.atoms.wm_state_skip_pager,
                2,
                0,
            ],
        );
    }

    fn enforce_hard_edge(&mut self) {
        if !self.cfg.hard_edge || self.cfg.autohide || self.bar_drag.is_some() {
            if let Some(ref mut he) = self.hard_edge {
                he.clear_barriers(&self.conn);
            }
            return;
        }
        let wins: Vec<Window> = self.tracked_windows.keys().copied().collect();
        if let Some(ref mut he) = self.hard_edge {
            he.enforce(
                &self.conn,
                self.root,
                self.cfg.edge,
                self.bar_rect,
                self.mon_rect,
                self.screen_size,
                &wins,
            );
        }
    }

    fn refresh_runtime_states(&mut self) {
        let was_start_open = self.startmenu_open;
        self.startmenu_open = fs::read_to_string(startmenu_state_path())
            .map(|s| s.trim() == "open")
            .unwrap_or(false);
        if self.startmenu_open && !was_start_open && self.cfg.autohide {
            self.autohide.reveal("startmenu", false, Instant::now());
            self.sync_autohide_window(false);
        }
        self.taskview_open = fs::read_to_string(taskview_state_path())
            .map(|s| s.trim() == "open")
            .unwrap_or(false);
        if let Ok(raw) = fs::read_to_string(gamemode_state_path()) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if v.get("on").and_then(|b| b.as_bool()).unwrap_or(false) {
                    self.active_logo_states.insert("game".into(), None);
                } else {
                    self.active_logo_states.remove("game");
                }
            }
        }
        if let Ok(raw) = fs::read_to_string(presets_state_path()) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                let act = v.get("active").and_then(|s| s.as_str()).unwrap_or("");
                if !act.is_empty() && act != "normal" {
                    self.active_preset = Some(act.to_string());
                    self.active_logo_states
                        .insert(format!("preset-{act}"), None);
                } else {
                    self.active_preset = None;
                    self.active_logo_states
                        .retain(|s, _| !s.starts_with("preset-"));
                }
            }
        }
    }

    fn set_logo_state(&mut self, name: &str, on: bool, seconds: u32) {
        if on {
            let exp = if seconds > 0 {
                Some(Instant::now() + Duration::from_secs(seconds as u64))
            } else {
                None
            };
            self.active_logo_states.insert(name.to_string(), exp);
        } else {
            self.active_logo_states.remove(name);
        }
    }

    fn expire_logo_states(&mut self) -> bool {
        let now = Instant::now();
        let before = self.active_logo_states.len();
        self.active_logo_states
            .retain(|_, exp| exp.map(|t| now < t).unwrap_or(true));
        self.active_logo_states.len() != before
    }

    fn next_logo_state_expiry_ms(&self) -> Option<i32> {
        let now = Instant::now();
        self.active_logo_states
            .values()
            .filter_map(|opt| *opt)
            .map(|t| {
                t.saturating_duration_since(now)
                    .as_millis()
                    .min(60_000) as i32
            })
            .min()
    }

    fn active_logo_state_names(&self) -> HashSet<String> {
        self.active_logo_states.keys().cloned().collect()
    }

    fn reload_logo_patterns(&mut self) {
        match read_patterns_file(&logo_patterns_path()) {
            Ok(data) => {
                self.logo_patterns = data;
                self.logo_patterns_error = None;
            }
            Err(e) => {
                self.logo_patterns_error = Some(e);
            }
        }
        self.evaluate_logo_rules();
    }

    fn evaluate_logo_rules(&mut self) {
        if self.logo_patterns.rules.is_empty() {
            self.logo_rule_winner = None;
            return;
        }
        let progs: Vec<_> = self
            .tracked_windows
            .values()
            .map(|tw| {
                let (inst, cls) = self.read_window_class_pair(tw.win);
                program_of(tw.pid, &cls, &inst, &tw.title, tw.active)
            })
            .collect();
        self.logo_rule_winner = winning_rule(&self.logo_patterns, &progs);
    }

    fn winning_logo_pattern(&self) -> Option<crate::logo_patterns::LogoPattern> {
        let (_, ref pid) = self.logo_rule_winner.as_ref()?;
        resolve_pattern(&self.logo_patterns, pid)
    }

    fn read_window_class_pair(&self, win: Window) -> (String, String) {
        let Ok(c) = self
            .conn
            .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
        else {
            return (String::new(), String::new());
        };
        let Ok(rep) = c.reply() else {
            return (String::new(), String::new());
        };
        let parts: Vec<String> = rep
            .value
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let inst = parts.first().cloned().unwrap_or_default();
        let cls = parts.get(1).cloned().unwrap_or_else(|| inst.clone());
        (inst, cls)
    }

    fn ensure_autohide_sensor(&mut self) -> Option<Window> {
        if let Some(w) = self.autohide_sensor {
            return Some(w);
        }
        let sr = AutoHideState::sensor_rect(self.mon_rect, self.cfg.edge);
        let Ok(w) = self.conn.generate_id() else {
            return None;
        };
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::ENTER_WINDOW | EventMask::POINTER_MOTION);
        if self
            .conn
            .create_window(
                0,
                w,
                self.root,
                sr[0] as i16,
                sr[1] as i16,
                sr[2].max(1) as u16,
                sr[3].max(1) as u16,
                0,
                WindowClass::INPUT_ONLY,
                x11rb::COPY_FROM_PARENT,
                &aux,
            )
            .is_ok()
        {
            self.atoms.xdnd.advertise(&self.conn, w);
            self.autohide_sensor = Some(w);
            Some(w)
        } else {
            None
        }
    }

    fn sync_autohide_window(&mut self, initial: bool) {
        if self.autohide.is_fully_hidden() {
            if self.bar_mapped {
                let _ = self.conn.unmap_window(self.win);
                self.bar_mapped = false;
            }
            if let Some(sw) = self.ensure_autohide_sensor() {
                let sr = AutoHideState::sensor_rect(self.mon_rect, self.cfg.edge);
                let _ = self.conn.configure_window(
                    sw,
                    &ConfigureWindowAux::new()
                        .x(sr[0])
                        .y(sr[1])
                        .width(sr[2].max(1) as u32)
                        .height(sr[3].max(1) as u32)
                        .stack_mode(StackMode::ABOVE),
                );
                let _ = self.conn.map_window(sw);
            }
            let _ = self.conn.flush();
            return;
        }

        if let Some(sw) = self.autohide_sensor {
            let _ = self.conn.unmap_window(sw);
        }
        let pos = self
            .autohide
            .bar_position(self.bar_rect, self.mon_rect, self.cfg.edge);
        let _ = self.conn.configure_window(
            self.win,
            &ConfigureWindowAux::new()
                .x(pos[0])
                .y(pos[1])
                .width(pos[2].max(1) as u32)
                .height(pos[3].max(1) as u32)
                .stack_mode(StackMode::ABOVE),
        );
        if !self.bar_mapped || initial {
            let _ = self.conn.map_window(self.win);
            self.bar_mapped = true;
            self.assert_ewmh_dock_state();
            let _ = self
                .surface
                .present(&self.conn, self.win, self.gc, self.depth);
        }
        let _ = self.conn.flush();
    }

    fn is_autohide_busy(&self) -> bool {
        self.startmenu_open
            || self.overflow_popup.visible()
            || self.clock_popup.visible()
            || self.volume_popup.visible()
            || self.battery_popup.visible()
            || self.drives_popup.visible()
            || self.preview_popup.visible()
            || self.bar_drag.is_some()
            || self.tray_drag.is_some()
            || self.task_drag.is_some()
            || self.buttons.iter().any(|b| b.urgent)
    }

    fn release_grabs(&mut self, why: &str) -> Vec<String> {
        let mut closed = Vec::new();
        if self.tooltip_popup.visible() {
            self.tooltip_popup.hide(&self.conn);
            closed.push("TooltipPopup".into());
        }
        if self.preview_popup.visible() {
            self.preview_popup.hide(&self.conn);
            closed.push("WindowPreviewPopup".into());
        }
        if self.overflow_popup.visible() {
            self.overflow_popup.hide(&self.conn);
            closed.push("TrayOverflowPopup".into());
        }
        if self.clock_popup.visible() {
            self.clock_popup.hide(&self.conn);
            closed.push("ClockFlyoutPopup".into());
        }
        if self.volume_popup.visible() {
            self.volume_popup.hide(&self.conn);
            closed.push("VolumeFlyoutPopup".into());
        }
        if self.battery_popup.visible() {
            self.battery_popup.hide(&self.conn);
            closed.push("BatteryFlyoutPopup".into());
        }
        if self.drives_popup.visible() {
            self.drives_popup.hide(&self.conn);
            closed.push("DrivesFlyoutPopup".into());
        }
        self.preview_hide_at = None;
        self.pointer_in_preview = false;

        if self.bar_drag.is_some() {
            let kind = self
                .bar_drag
                .as_ref()
                .map(|d| match d.kind {
                    BarDragKind::Move => "bar-drag",
                    BarDragKind::Resize => "bar-resize",
                })
                .unwrap_or("bar-drag");
            self.finish_bar_drag(false);
            closed.push(kind.into());
        }
        if self.tray_drag.is_some() {
            self.finish_tray_drag(false, 0, 0);
            closed.push("tray-drag".into());
        }
        if self.task_drag.is_some() {
            self.finish_task_drag(false, 0, 0);
            closed.push("task-drag".into());
        }

        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
        let _ = self.conn.sync();

        self.dbus_hooks.record_release(why, &closed);
        closed
    }

    fn apply_setting_pair(&mut self, key: &str, val: Value) -> Result<Value, String> {
        let Some(spec) = self.table.get(key) else {
            return Err(format!("unknown key: {key}"));
        };
        let checked = spec.parse_value(&val)?;
        if key == "size" {
            let is_small = checked.as_str() == Some("small");
            let _ = write_nested_config(&config_path(), "small_buttons", json!(is_small));
            let _ = write_nested_config(&config_path(), "height", json!("auto"));
        } else if key == "small_buttons" {
            let sz = if checked.as_bool().unwrap_or(false) {
                "small"
            } else {
                "normal"
            };
            let _ = write_nested_config(&config_path(), "size", json!(sz));
            let _ = write_nested_config(&config_path(), "height", json!("auto"));
        }
        write_nested_config(&config_path(), key, checked.clone())?;
        Ok(checked)
    }

    fn current_workarea(&self) -> [i32; 4] {
        let cur_desk = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.current_desktop,
                AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .unwrap_or(0) as usize;
        if let Ok(Ok(rep)) = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.workarea,
                AtomEnum::CARDINAL,
                0,
                64,
            )
            .map(|c| c.reply())
        {
            if let Some(vals) = rep.value32() {
                let v: Vec<i32> = vals.map(|x| x as i32).collect();
                if v.len() >= 4 * (cur_desk + 1) {
                    return [
                        v[4 * cur_desk],
                        v[4 * cur_desk + 1],
                        v[4 * cur_desk + 2],
                        v[4 * cur_desk + 3],
                    ];
                }
            }
        }
        let [mx, my, mw, mh] = self.mon_rect;
        let t = if self.cfg.autohide {
            0
        } else if self.cfg.edge.is_vertical() {
            self.bar_rect[2]
        } else {
            self.bar_rect[3]
        };
        match self.cfg.edge {
            BarEdge::Bottom => [mx, my, mw, mh - t],
            BarEdge::Top => [mx, my + t, mw, mh - t],
            BarEdge::Left => [mx + t, my, mw - t, mh],
            BarEdge::Right => [mx, my, mw - t, mh],
        }
    }

    fn read_frame_extents(&self, win: Window) -> [i32; 4] {
        if let Ok(Ok(rep)) = self
            .conn
            .get_property(
                false,
                win,
                self.atoms.frame_extents,
                AtomEnum::CARDINAL,
                0,
                4,
            )
            .map(|c| c.reply())
        {
            if let Some(vals) = rep.value32() {
                let v: Vec<i32> = vals.map(|x| x as i32).collect();
                if v.len() >= 4 {
                    return [v[0], v[1], v[2], v[3]];
                }
            }
        }
        [0, 0, 0, 0]
    }

    fn read_window_frame_rect(&self, win: Window) -> Option<[i32; 4]> {
        let geom = self.conn.get_geometry(win).ok()?.reply().ok()?;
        let trans = self
            .conn
            .translate_coordinates(win, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        let [l, r, t, b] = self.read_frame_extents(win);
        Some([
            trans.dst_x as i32 - l,
            trans.dst_y as i32 - t,
            geom.width as i32 + l + r,
            geom.height as i32 + t + b,
        ])
    }

    fn window_is_maximized_or_fullscreen(&self, win: Window) -> (bool, bool) {
        let mut max = false;
        let mut fs = false;
        if let Ok(Ok(rep)) = self
            .conn
            .get_property(false, win, self.atoms.wm_state, AtomEnum::ATOM, 0, 32)
            .map(|c| c.reply())
        {
            if let Some(atoms) = rep.value32() {
                for a in atoms {
                    if a == self.atoms.wm_state_max_horz || a == self.atoms.wm_state_max_vert {
                        max = true;
                    }
                    if a == self.atoms.wm_state_fullscreen {
                        fs = true;
                    }
                }
            }
        }
        (max, fs)
    }

    fn place_window_frame(&self, win: Window, frame: [i32; 4]) {
        let [l, r, t, b] = self.read_frame_extents(win);
        let cw = (frame[2] - l - r).max(80);
        let ch = (frame[3] - t - b).max(60);
        let flags = 1u32 | (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (2 << 12);
        self.send_root_client_message(
            self.atoms.moveresize_window,
            win,
            [
                flags,
                frame[0].max(0) as u32,
                frame[1].max(0) as u32,
                cw as u32,
                ch as u32,
            ],
        );
    }

    fn arrange_windows(&mut self, kind: ArrangeKind) {
        if is_dryrun() {
            return;
        }
        let cur_desk = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.current_desktop,
                AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .unwrap_or(0);

        let stacked: Vec<Window> = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.client_list_stacking,
                AtomEnum::WINDOW,
                0,
                256,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_else(|| self.window_order.clone());

        let mut wins: Vec<(Window, [i32; 4], bool)> = Vec::new();
        for &w in stacked.iter().rev() {
            let Some(tw) = self.tracked_windows.get(&w) else {
                continue;
            };
            if tw.minimized {
                continue;
            }
            let (is_max, is_fs) = self.window_is_maximized_or_fullscreen(w);
            if is_fs {
                continue;
            }
            if let Ok(Ok(rep)) = self
                .conn
                .get_property(false, w, self.atoms.wm_desktop, AtomEnum::CARDINAL, 0, 1)
                .map(|c| c.reply())
            {
                if let Some(d) = rep.value32().and_then(|mut it| it.next()) {
                    if d != 0xFFFF_FFFF && d != cur_desk {
                        continue;
                    }
                }
            }
            if let Some(fr) = self.read_window_frame_rect(w) {
                wins.push((w, fr, is_max));
            }
        }
        if wins.is_empty() {
            return;
        }

        let saved: Vec<SavedWindowGeom> = wins
            .iter()
            .map(|&(w, fr, was_max)| SavedWindowGeom {
                win: w,
                frame_rect: fr,
                was_maximized: was_max,
            })
            .collect();
        self.last_arrange = Some(ArrangeSnapshot { kind, saved });

        let wa = self.current_workarea();
        let rects = compute_arrange_rects(kind, wins.len(), wa, self.scale);

        // Apply back-to-front for Cascade so front-most ends up on top!
        let order: Vec<usize> = if kind == ArrangeKind::Cascade {
            (0..wins.len()).rev().collect()
        } else {
            (0..wins.len()).collect()
        };
        for i in order {
            let (w, _, is_max) = wins[i];
            if is_max {
                self.send_root_client_message(
                    self.atoms.wm_state,
                    w,
                    [0, self.atoms.wm_state_max_horz, self.atoms.wm_state_max_vert, 2, 0],
                );
            }
            self.place_window_frame(w, rects[i]);
            if kind == ArrangeKind::Cascade {
                let _ = self.conn.configure_window(
                    w,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                );
            }
        }
        let _ = self.conn.flush();
    }

    fn undo_arrange(&mut self) {
        let Some(snap) = self.last_arrange.take() else {
            return;
        };
        if is_dryrun() {
            return;
        }
        for s in snap.saved {
            if !self.tracked_windows.contains_key(&s.win) {
                continue;
            }
            self.place_window_frame(s.win, s.frame_rect);
            if s.was_maximized {
                self.send_root_client_message(
                    self.atoms.wm_state,
                    s.win,
                    [1, self.atoms.wm_state_max_horz, self.atoms.wm_state_max_vert, 2, 0],
                );
            }
        }
        let _ = self.conn.flush();
    }

    fn sync_sni(&mut self) {
        let (mut items, unread, own) = self.sni.snapshot();
        // Sort by persisted tray.order (matching Python tray.py!)
        let order = &self.cfg.tray_order;
        items.sort_by_key(|it| {
            order
                .iter()
                .position(|o| o == &it.id)
                .unwrap_or(usize::MAX)
        });
        self.sni_items = items;
        self.sni_own_watcher = own;
        if self.manual_unread.is_none() {
            self.unread_count = unread;
        }
        self.bar_tray_items.clear();
        self.overflow_tray_items.clear();
        for item in &self.sni_items {
            if item.status.eq_ignore_ascii_case("Passive") {
                continue;
            }
            let on_bar = if self.cfg.tray_show_all {
                true
            } else if let Some(ref shown) = self.cfg.tray_shown {
                shown.iter().any(|s| s == &item.id)
            } else {
                !self.cfg.tray_new_overflow
            };
            if on_bar {
                self.bar_tray_items.push(item.clone());
            } else {
                self.overflow_tray_items.push(item.clone());
            }
        }
    }

    fn resolve_sni_icon(&mut self, item: &SniItem, target_px: u32) -> Option<IconRgba> {
        // Pixmaps are stored at the bar icon size, so one that fills a bar slot is not low-res
        // even for a slightly larger target such as the drag ghost.
        let bar_px = (16.0 * self.scale).round().max(16.0) as u32;
        let loader = &mut self.icon_loader;
        resolve_sni_icon_with(item, target_px, target_px.min(bar_px), &mut |key, px| {
            loader.load(key, px).map(|p| IconRgba {
                w: p.w,
                h: p.h,
                rgba: p.rgba.clone(),
            })
        })
    }

    fn tray_owns_pid_or_app(&self, pid: u32, app_id: &str) -> bool {
        let app_low = app_id.to_lowercase();
        for item in &self.sni_items {
            if pid > 1 && item.pid == pid {
                return true;
            }
            let iid = item.id.to_lowercase();
            if !app_low.is_empty()
                && app_low.len() >= 3
                && (iid == app_low || iid.contains(&app_low) || app_low.contains(&iid))
            {
                return true;
            }
        }
        false
    }

    // ---- EWMH Window Tracking + R25 Hidden-Process Wall ----

    fn query_ewmh_window_list(&self) -> (Vec<Window>, Window) {
        let mut wins = Vec::new();
        if let Ok(cookie) = self.conn.get_property(
            false,
            self.root,
            self.atoms.client_list,
            AtomEnum::WINDOW,
            0,
            256,
        ) {
            if let Ok(reply) = cookie.reply() {
                if let Some(iter) = reply.value32() {
                    for w in iter {
                        if w != self.win && w != 0 {
                            wins.push(w);
                        }
                    }
                }
            }
        }
        (wins, self.query_active_window().unwrap_or(0))
    }

    /// Live `_NET_ACTIVE_WINDOW` (`None` when the property cannot be read).
    fn query_active_window(&self) -> Option<Window> {
        let reply = self
            .conn
            .get_property(false, self.root, self.atoms.active_window, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        Some(reply.value32().and_then(|mut it| it.next()).unwrap_or(0))
    }

    fn is_wanted_window(&self, w: Window) -> bool {
        if let Ok(c) =
            self.conn
                .get_property(false, w, self.atoms.wm_window_type, AtomEnum::ATOM, 0, 16)
        {
            if let Ok(r) = c.reply() {
                if let Some(it) = r.value32() {
                    for a in it {
                        if a == self.atoms.wm_window_type_dock
                            || a == self.atoms.wm_window_type_desktop
                            || a == self.atoms.wm_window_type_splash
                            || a == self.atoms.wm_window_type_menu
                            || a == self.atoms.wm_window_type_toolbar
                        {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    fn read_window_title(&self, w: Window) -> String {
        if let Ok(c) =
            self.conn
                .get_property(false, w, self.atoms.wm_name, self.atoms.utf8_string, 0, 128)
        {
            if let Ok(r) = c.reply() {
                if !r.value.is_empty() {
                    if let Ok(s) = String::from_utf8(r.value) {
                        let t = s.trim_end_matches('\0').trim().to_string();
                        if !t.is_empty() {
                            return t;
                        }
                    }
                }
            }
        }
        if let Ok(c) =
            self.conn
                .get_property(false, w, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 128)
        {
            if let Ok(r) = c.reply() {
                let t = String::from_utf8_lossy(&r.value)
                    .trim_end_matches('\0')
                    .trim()
                    .to_string();
                if !t.is_empty() {
                    return t;
                }
            }
        }
        "Window".into()
    }

    fn read_window_class(&self, w: Window) -> String {
        if let Ok(c) =
            self.conn
                .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)
        {
            if let Ok(r) = c.reply() {
                let parts: Vec<&str> = r
                    .value
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .filter_map(|s| std::str::from_utf8(s).ok())
                    .collect();
                // Prefer hyphenated NFUA applet instance names (e.g. "nfua-explorer", "nfua-settings")
                // and more specific channel/profile instance names (e.g. "google-chrome-canary" when
                // class is "Google-chrome") over generic PascalCase class names so pins & icons match 1:1!
                if let (Some(inst), Some(cls)) = (parts.first(), parts.last()) {
                    let inst_low = inst.to_lowercase();
                    let cls_low = cls.to_lowercase();
                    if inst_low.starts_with("nfua-")
                        || (inst_low != cls_low && inst_low.starts_with(&format!("{cls_low}-")))
                    {
                        return inst_low;
                    }
                    return cls_low;
                }
                if let Some(cls) = parts.last() {
                    return cls.to_lowercase();
                }
            }
        }
        format!("win-{w}")
    }

    fn read_window_pid(&self, w: Window) -> u32 {
        if let Ok(c) =
            self.conn
                .get_property(false, w, self.atoms.wm_pid, AtomEnum::CARDINAL, 0, 1)
        {
            if let Ok(r) = c.reply() {
                if let Some(mut it) = r.value32() {
                    return it.next().unwrap_or(0);
                }
            }
        }
        0
    }

    fn read_window_states(&self, w: Window) -> (bool, bool, bool) {
        let mut skip = false;
        let mut urgent = false;
        let mut minimized = false;
        if let Ok(c) =
            self.conn
                .get_property(false, w, self.atoms.wm_state, AtomEnum::ATOM, 0, 32)
        {
            if let Ok(r) = c.reply() {
                if let Some(it) = r.value32() {
                    for a in it {
                        if a == self.atoms.wm_state_skip_taskbar {
                            skip = true;
                        } else if a == self.atoms.wm_state_demands_attention {
                            urgent = true;
                        } else if a == self.atoms.wm_state_hidden {
                            minimized = true;
                        }
                    }
                }
            }
        }
        (skip, urgent, minimized)
    }

    fn read_window_icon(&self, w: Window, target_px: u32) -> Option<IconRgba> {
        let reply = self
            .conn
            .get_property(false, w, self.atoms.wm_icon, AtomEnum::CARDINAL, 0, 65536)
            .ok()?
            .reply()
            .ok()?;
        let data: Vec<u32> = reply.value32()?.collect();
        let mut pos = 0usize;
        let mut best_ge: Option<(u32, u32, usize)> = None;
        let mut best_lt: Option<(u32, u32, usize)> = None;
        while pos + 2 < data.len() {
            let iw = data[pos];
            let ih = data[pos + 1];
            let n = (iw as usize).saturating_mul(ih as usize);
            if iw == 0 || ih == 0 || pos + 2 + n > data.len() {
                break;
            }
            if iw >= target_px {
                if best_ge.map_or(true, |(bw, _, _)| iw < bw) {
                    best_ge = Some((iw, ih, pos + 2));
                }
            } else if best_lt.map_or(true, |(bw, _, _)| iw > bw) {
                best_lt = Some((iw, ih, pos + 2));
            }
            pos += 2 + n;
        }
        let (iw, ih, off) = best_ge.or(best_lt)?;
        let mut rgba = Vec::with_capacity((iw as usize) * (ih as usize) * 4);
        for &argb in &data[off..off + (iw as usize) * (ih as usize)] {
            rgba.push(((argb >> 16) & 0xff) as u8);
            rgba.push(((argb >> 8) & 0xff) as u8);
            rgba.push((argb & 0xff) as u8);
            rgba.push(((argb >> 24) & 0xff) as u8);
        }
        Some(scale_rgba(&rgba, iw, ih, target_px))
    }

    fn cached_exact_app_icon(&mut self, id: &str, target_px: u32) -> Option<IconRgba> {
        let key = (format!("exact:{id}"), target_px);
        if !self.app_icon_cache.contains_key(&key) {
            let loaded = load_app_icon_exact(&mut self.icon_loader, id, target_px);
            self.app_icon_cache.insert(key.clone(), loaded);
        }
        self.app_icon_cache.get(&key).and_then(|v| v.clone())
    }

    fn cached_app_icon(&mut self, id: &str, target_px: u32) -> Option<IconRgba> {
        let key = (id.to_string(), target_px);
        if !self.app_icon_cache.contains_key(&key) {
            let loaded = load_app_icon(&mut self.icon_loader, id, target_px);
            self.app_icon_cache.insert(key.clone(), loaded);
        }
        self.app_icon_cache.get(&key).and_then(|v| v.clone())
    }

    /// Startup/recovery R25 Wall scan: finds already-withdrawn normal top-level X11 windows
    /// (e.g. hanging Moonlight / SDL / Qt windows that vanished before the taskbar started)
    /// whose `/proc/<pid>` is still alive, owned by the user, and not represented on the bar or tray!
    fn scan_withdrawn_root_windows(&mut self) {
        if !self.cfg.wall_enabled {
            return;
        }
        let Ok(tree) = self.conn.query_tree(self.root).and_then(|c| Ok(c.reply())) else {
            return;
        };
        let Ok(tree) = tree else { return };
        let my_uid = unsafe { libc::getuid() };
        let my_pid = std::process::id();
        let mut live_pids: HashSet<u32> = self.tracked_windows.values().map(|t| t.pid).collect();
        for we in self.wall_entries.values() {
            live_pids.insert(we.pid);
        }
        let ico_px = (24.0 * self.scale).round().max(16.0) as u32;
        let mut added = false;

        for w in tree.children {
            if w == self.win
                || self.tracked_windows.contains_key(&w)
                || self.wall_entries.contains_key(&w)
            {
                continue;
            }
            let Ok(attrs) = self.conn.get_window_attributes(w).and_then(|c| Ok(c.reply())) else {
                continue;
            };
            let Ok(attrs) = attrs else { continue };
            if attrs.override_redirect || attrs.map_state != x11rb::protocol::xproto::MapState::UNMAPPED {
                continue;
            }
            let Ok(geom) = self.conn.get_geometry(w).and_then(|c| Ok(c.reply())) else {
                continue;
            };
            let Ok(geom) = geom else { continue };
            // Skip tiny helper / selection-owner windows (e.g. 1x1 or 3x3 Qt helpers)
            if geom.width < 64 || geom.height < 64 {
                continue;
            }
            // Only normal top-level app windows (skip docks, splashes, menus, tooltips, desktop)
            if let Ok(c) = self.conn.get_property(
                false,
                w,
                self.atoms.wm_window_type,
                AtomEnum::ATOM,
                0,
                8,
            ) {
                if let Ok(r) = c.reply() {
                    if let Some(it) = r.value32() {
                        let types: Vec<Atom> = it.collect();
                        let skip = types.iter().any(|&a| {
                            a == self.atoms.wm_window_type_dock
                                || a == self.atoms.wm_window_type_desktop
                        });
                        if skip {
                            continue;
                        }
                    }
                }
            }
            let pid = self.read_window_pid(w);
            if pid <= 1 || pid == my_pid || live_pids.contains(&pid) {
                continue;
            }
            let owned = fs::metadata(format!("/proc/{pid}"))
                .ok()
                .map(|m| std::os::unix::fs::MetadataExt::uid(&m) == my_uid)
                .unwrap_or(false);
            if !owned {
                continue;
            }
            let app_id = self.read_window_class(w);
            let title = self.read_window_title(w);
            if app_id.is_empty() || title.is_empty() {
                continue;
            }
            if wall::is_resident_shell_daemon(pid, &app_id) {
                continue;
            }
            let Some(st) = wall::read_stat(pid) else {
                continue;
            };
            if matches!(st.state, 'Z' | 'X' | 'x') {
                continue;
            }
            let gi = wall::classify_game(pid, &app_id);
            if !gi.is_game && self.tray_owns_pid_or_app(pid, &app_id) {
                continue;
            }
            let icon = self
                .read_window_icon(w, ico_px)
                .or_else(|| self.cached_exact_app_icon(&app_id, ico_px))
                .or_else(|| self.cached_app_icon(&app_id, ico_px));
            live_pids.insert(pid);
            if !self.window_order.contains(&w) {
                self.window_order.push(w);
            }
            self.wall_entries.insert(
                w,
                WallEntry {
                    xid: w,
                    pid,
                    starttime: st.starttime,
                    comm: st.comm,
                    app_id,
                    title,
                    icon,
                    is_game: gi.is_game,
                    game_reason: gi.reason,
                    steam_app_id: gi.steam_app_id,
                    pending_until: None,
                    kill_escalate_at: None,
                },
            );
            added = true;
        }
        if added {
            self.refresh_windows(false);
        }
    }

    fn refresh_windows(&mut self, flush_grace: bool) {
        let (live_list, active_win) = self.query_ewmh_window_list();
        let live_set: HashSet<Window> = live_list.iter().copied().collect();
        let ico_px = ((self.cfg.task_icon_size as f32 * self.scale).round() as u32).max(16);

        let mut live_pids: HashSet<u32> = HashSet::new();
        for &w in &live_list {
            if !self.is_wanted_window(w) {
                continue;
            }
            let (skip, urgent, minimized) = self.read_window_states(w);
            if skip {
                continue;
            }
            let title = self.read_window_title(w);
            let app_id = self.read_window_class(w);
            let pid = self.read_window_pid(w);
            if pid > 1 {
                live_pids.insert(pid);
            }
            let prev_icon = self
                .tracked_windows
                .get(&w)
                .and_then(|tw| tw.icon.as_ref().filter(|ic| ic.w == ico_px && ic.h == ico_px).cloned());
            let icon = prev_icon.or_else(|| self.read_window_icon(w, ico_px));
            if !self.window_order.contains(&w) {
                self.window_order.push(w);
            }
            let is_new_win = !self.tracked_windows.contains_key(&w);
            if is_new_win {
                let _ = self.conn.change_window_attributes(
                    w,
                    &ChangeWindowAttributesAux::new()
                        .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE),
                );
            }
            self.tracked_windows.insert(
                w,
                TrackedWindow {
                    win: w,
                    app_id: app_id.clone(),
                    title,
                    pid,
                    active: w == active_win,
                    urgent,
                    minimized,
                    icon,
                },
            );
            self.wall_entries
                .retain(|&wx, we| wx != w && !(pid > 1 && we.pid == pid));
        }

        // Detect withdrawn windows -> R25 Taskbar Wall!
        let mut departed = Vec::new();
        for &w in self.tracked_windows.keys() {
            if !live_set.contains(&w) {
                departed.push(w);
            }
        }
        let now = Instant::now();
        for w in departed {
            self.preview_popup.forget_window(&self.conn, w);
            if let Some(tw) = self.tracked_windows.remove(&w) {
                if self.cfg.wall_enabled
                    && tw.pid > 1
                    && tw.pid != std::process::id()
                    && !live_pids.contains(&tw.pid)
                    && !wall::is_resident_shell_daemon(tw.pid, &tw.app_id)
                {
                    if let Some(st) = wall::read_stat(tw.pid) {
                        if !matches!(st.state, 'Z' | 'X' | 'x') {
                            let gi = wall::classify_game(tw.pid, &tw.app_id);
                            let keep =
                                gi.is_game || !self.tray_owns_pid_or_app(tw.pid, &tw.app_id);
                            if keep {
                                let pending_until = if flush_grace || self.cfg.wall_grace_ms == 0 {
                                    None
                                } else {
                                    Some(now + Duration::from_millis(self.cfg.wall_grace_ms))
                                };
                                self.wall_entries.insert(
                                    w,
                                    WallEntry {
                                        xid: w,
                                        pid: tw.pid,
                                        starttime: st.starttime,
                                        comm: st.comm,
                                        app_id: tw.app_id,
                                        title: tw.title,
                                        icon: tw.icon,
                                        is_game: gi.is_game,
                                        game_reason: gi.reason,
                                        steam_app_id: gi.steam_app_id,
                                        pending_until,
                                        kill_escalate_at: None,
                                    },
                                );
                                continue;
                            }
                        }
                    }
                }
                self.window_order.retain(|&x| x != w);
            }
        }

        // Reap exited / tray-claimed wall entries
        let mut dead_wall = Vec::new();
        let tray_claim_check: Vec<(Window, bool)> = self
            .wall_entries
            .iter()
            .map(|(&w, we)| (w, !we.is_game && self.tray_owns_pid_or_app(we.pid, &we.app_id)))
            .collect();
        let tray_claimed: HashSet<Window> = tray_claim_check
            .into_iter()
            .filter_map(|(w, claimed)| if claimed { Some(w) } else { None })
            .collect();
        for (&w, we) in self.wall_entries.iter_mut() {
            wall::check_escalation(we);
            if !we.is_alive() || live_pids.contains(&we.pid) || tray_claimed.contains(&w) {
                dead_wall.push(w);
                continue;
            }
            if let Some(until) = we.pending_until {
                if flush_grace || now >= until {
                    we.pending_until = None;
                }
            }
        }
        for w in dead_wall {
            self.wall_entries.remove(&w);
            self.window_order.retain(|&x| x != w);
        }

        // Build combined TaskButton list
        let mut buttons: Vec<TaskButton> = Vec::new();
        let mut assigned_wins: HashSet<Window> = HashSet::new();
        let mut assigned_wall: HashSet<Window> = HashSet::new();
        let pinned_ids = self.cfg.pinned.clone();

        let norm_id = |s: &str| -> String {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect()
        };
        let pin_keys: Vec<(String, String)> = pinned_ids
            .iter()
            .map(|pin_id| {
                let pin_l = pin_id
                    .strip_suffix(".desktop")
                    .unwrap_or(pin_id)
                    .to_lowercase();
                let pin_n = norm_id(&pin_l);
                (pin_l, pin_n)
            })
            .collect();
        let mut pin_wins: Vec<Vec<TrackedWindow>> = vec![Vec::new(); pin_keys.len()];
        let mut pin_walls: Vec<Option<WallEntry>> = vec![None; pin_keys.len()];

        // Pass 1: exact (or hyphen-normalized exact) match across ALL pins first so distinct
        // channels like `google-chrome` and `google-chrome-canary` never steal each other's windows,
        // and no window is ever assigned to more than one taskbar button.
        for &w in &self.window_order {
            if let Some(tw) = self.tracked_windows.get(&w) {
                let app_n = norm_id(&tw.app_id);
                if let Some(idx) = pin_keys.iter().position(|(pin_l, pin_n)| {
                    tw.app_id == *pin_l || (!pin_n.is_empty() && app_n == *pin_n)
                }) {
                    pin_wins[idx].push(tw.clone());
                    assigned_wins.insert(w);
                }
            }
        }
        // Pass 2: reverse-DNS segment fallback (e.g. `org.mozilla.firefox` -> `firefox`) ONLY for
        // windows not already claimed by Pass 1, never cross-matching hyphenated variants.
        for &w in &self.window_order {
            if assigned_wins.contains(&w) {
                continue;
            }
            if let Some(tw) = self.tracked_windows.get(&w) {
                if let Some(idx) = pin_keys
                    .iter()
                    .position(|(pin_l, _)| pin_matches_rdns_fallback(pin_l, &tw.app_id))
                {
                    pin_wins[idx].push(tw.clone());
                    assigned_wins.insert(w);
                }
            }
        }
        // Same 2-pass matching for wall entries (only for pins with no live windows).
        for &w in &self.window_order {
            if let Some(we) = self.wall_entries.get(&w) {
                if !we.is_active() {
                    continue;
                }
                let app_n = norm_id(&we.app_id);
                if let Some(idx) = pin_keys.iter().enumerate().find_map(|(i, (pin_l, pin_n))| {
                    (pin_wins[i].is_empty()
                        && pin_walls[i].is_none()
                        && (we.app_id == *pin_l || (!pin_n.is_empty() && app_n == *pin_n)))
                    .then_some(i)
                }) {
                    pin_walls[idx] = Some(we.clone());
                    assigned_wall.insert(w);
                }
            }
        }
        for &w in &self.window_order {
            if assigned_wall.contains(&w) {
                continue;
            }
            if let Some(we) = self.wall_entries.get(&w) {
                if !we.is_active() {
                    continue;
                }
                if let Some(idx) = pin_keys.iter().enumerate().find_map(|(i, (pin_l, _))| {
                    (pin_wins[i].is_empty()
                        && pin_walls[i].is_none()
                        && pin_matches_rdns_fallback(pin_l, &we.app_id))
                    .then_some(i)
                }) {
                    pin_walls[idx] = Some(we.clone());
                    assigned_wall.insert(w);
                }
            }
        }

        let mut pinned_canon: Vec<String> = Vec::with_capacity(pin_keys.len());
        let mut by_id: HashMap<String, TaskButton> = HashMap::new();
        for (idx, (pin_l, _)) in pin_keys.into_iter().enumerate() {
            let matched = std::mem::take(&mut pin_wins[idx]);
            let matched_wall = pin_walls[idx].take();
            let active = matched.iter().any(|m| m.active);
            let urgent = matched.iter().any(|m| m.urgent);
            let title = matched
                .first()
                .map(|m| m.title.clone())
                .or_else(|| matched_wall.as_ref().map(|w| w.title.clone()))
                .unwrap_or_else(|| pretty_app_name(&pin_l));
            // Pinned buttons keep their stable pinned app icon (never morphing when
            // e.g. File Explorer navigates to This PC or a subfolder changes _NET_WM_ICON).
            let icon = self
                .cached_app_icon(&pin_l, ico_px)
                .or_else(|| matched.first().and_then(|m| m.icon.clone()))
                .or_else(|| matched_wall.as_ref().and_then(|w| w.icon.clone()));
            pinned_canon.push(pin_l.clone());
            by_id.entry(pin_l.clone()).or_insert_with(|| TaskButton {
                id: pin_l,
                title,
                pinned: true,
                windows: matched,
                wall_entry: matched_wall,
                active,
                urgent,
                icon,
                wall_dot_rect: None,
            });
        }

        let mut unpinned_order: Vec<String> = Vec::new();
        let mut unpinned_wins: HashMap<String, Vec<TrackedWindow>> = HashMap::new();
        let mut unpinned_wall: HashMap<String, WallEntry> = HashMap::new();

        for &w in &self.window_order {
            if !assigned_wins.contains(&w) {
                if let Some(tw) = self.tracked_windows.get(&w) {
                    if !unpinned_order.contains(&tw.app_id) {
                        unpinned_order.push(tw.app_id.clone());
                    }
                    unpinned_wins
                        .entry(tw.app_id.clone())
                        .or_default()
                        .push(tw.clone());
                }
            }
            if !assigned_wall.contains(&w) {
                if let Some(we) = self.wall_entries.get(&w) {
                    if we.is_active() {
                        if !unpinned_order.contains(&we.app_id) {
                            unpinned_order.push(we.app_id.clone());
                        }
                        unpinned_wall
                            .entry(we.app_id.clone())
                            .or_insert_with(|| we.clone());
                    }
                }
            }
        }

        let mut unpinned_canon: Vec<String> = Vec::with_capacity(unpinned_order.len());
        for app_id in unpinned_order {
            let list = unpinned_wins.remove(&app_id).unwrap_or_default();
            let wall_ent = if list.is_empty() {
                unpinned_wall.remove(&app_id)
            } else {
                None
            };
            if list.is_empty() && wall_ent.is_none() {
                continue;
            }
            let active = list.iter().any(|m| m.active);
            let urgent = list.iter().any(|m| m.urgent);
            let title = list
                .first()
                .map(|m| m.title.clone())
                .or_else(|| wall_ent.as_ref().map(|w| w.title.clone()))
                .unwrap_or_else(|| app_id.clone());
            let icon = self
                .cached_exact_app_icon(&app_id, ico_px)
                .or_else(|| list.first().and_then(|m| m.icon.clone()))
                .or_else(|| wall_ent.as_ref().and_then(|w| w.icon.clone()))
                .or_else(|| self.cached_app_icon(&app_id, ico_px));
            unpinned_canon.push(app_id.clone());
            by_id.entry(app_id.clone()).or_insert_with(|| TaskButton {
                id: app_id,
                title,
                pinned: false,
                windows: list,
                wall_entry: wall_ent,
                active,
                urgent,
                icon,
                wall_dot_rect: None,
            });
        }

        let pinned_config_changed = pinned_canon != self.last_pinned_canon;
        self.last_pinned_canon = pinned_canon.clone();
        let final_order = reconcile_button_order(
            &mut self.task_order,
            &pinned_canon,
            &unpinned_canon,
            pinned_config_changed,
        );
        for id in final_order {
            if let Some(btn) = by_id.remove(&id) {
                buttons.push(btn);
            }
        }

        let had_urgent = self.buttons.iter().any(|b| b.urgent);
        self.buttons = buttons;
        if let Some(ref mut td) = self.task_drag {
            if let Some(new_idx) = self.buttons.iter().position(|b| b.id == td.id) {
                td.current_idx = new_idx;
            } else {
                self.task_drag = None;
            }
        }
        let has_urgent = self.buttons.iter().any(|b| b.urgent);
        if has_urgent && !had_urgent && self.cfg.autohide {
            self.autohide.reveal("urgent", false, Instant::now());
            self.sync_autohide_window(false);
        }
        self.evaluate_logo_rules();
    }

    fn relocate_bar_window(&mut self, update_struts: bool) {
        let (mon_rect, screen_size) = query_primary_monitor(&self.conn, self.screen_num);
        self.mon_rect = mon_rect;
        self.screen_size = screen_size;
        let new_rect = compute_bar_rect_on_monitor(&self.cfg, self.mon_rect, self.scale);
        let geom_changed = new_rect != self.bar_rect;
        self.bar_rect = new_rect;
        // CRITICAL for xfwm4: update WM_NORMAL_HINTS (min=max=new_rect) BEFORE configure_window,
        // otherwise xfwm4 clamps/rejects the move & resize against the OLD min/max hints!
        self.apply_dock_properties(update_struts);
        if geom_changed {
            // Flyouts are anchored to the old bar: a new edge, size or style would leave them
            // hanging over (or away from) the moved bar, so close them.
            self.hide_click_flyouts();
            let _ = self.conn.sync();
            self.surface.ensure_size(
                &self.conn,
                new_rect[2].max(1) as u32,
                new_rect[3].max(1) as u32,
            );
            // Paint new size BEFORE configuring window for zero flash!
            self.relayout_only();
            self.render_bar_pixels();
            let _ = self.conn.configure_window(
                self.win,
                &ConfigureWindowAux::new()
                    .x(new_rect[0])
                    .y(new_rect[1])
                    .width(new_rect[2].max(1) as u32)
                    .height(new_rect[3].max(1) as u32),
            );
            // Also send _NET_MOVERESIZE_WINDOW so xfwm4 immediately moves/resizes dock windows!
            if let Ok(c) = self.conn.intern_atom(false, b"_NET_MOVERESIZE_WINDOW") {
                if let Ok(r) = c.reply() {
                    let flags = 1u32 | (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (2 << 12);
                    let ev = ClientMessageEvent {
                        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                        format: 32,
                        sequence: 0,
                        window: self.win,
                        type_: r.atom,
                        data: ClientMessageData::from([
                            flags,
                            new_rect[0] as u32,
                            new_rect[1] as u32,
                            new_rect[2].max(1) as u32,
                            new_rect[3].max(1) as u32,
                        ]),
                    };
                    let _ = self.conn.send_event(
                        false,
                        self.root,
                        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                        ev,
                    );
                }
            }
            let _ = self
                .surface
                .present(&self.conn, self.win, self.gc, self.depth);
            let _ = self.conn.flush();
        }
        if update_struts {
            self.assert_ewmh_dock_state();
        }
    }

    fn current_ui_style(&mut self) -> UiStyle {
        if self.theme_cache.refresh() {
            self.ui_style = self.theme_cache.ui_style();
        }
        self.ui_style
    }

    fn repaint_visible_popups(&mut self) {
        let pal = self.current_palette();
        let ui_style = self.ui_style;
        if self.preview_popup.visible() {
            self.preview_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                self.cfg.previews,
                ui_style,
            );
        }
        if self.overflow_popup.visible() {
            self.overflow_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
        if self.clock_popup.visible() {
            self.paint_clock_flyout();
        }
        if self.volume_popup.visible() {
            self.volume_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.audio.level,
                self.audio.muted,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
        if self.battery_popup.visible() {
            if let Some(ref info) = self.battery.clone() {
                self.battery_popup.paint(
                    &self.conn,
                    self.depth,
                    &mut self.text_engine,
                    info,
                    self.scale,
                    self.theme_mode,
                    pal.flyout_bg,
                    pal.effective_accent,
                    ui_style,
                );
            }
        }
        if self.drives_popup.visible() {
            self.drives_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
    }

    fn reload_config_and_theme(&mut self) {
        self.raw_cfg = common_cfg::read(&config_path());
        self.cfg = TaskbarConfig::from_raw(&self.raw_cfg);
        self.xdnd_state.spring_ms = self.cfg.spring_ms.max(50);
        self.autohide.set_enabled(self.cfg.autohide, Instant::now());
        self.reload_logo_patterns();
        self.drives = if self.cfg.drives_enabled {
            scan_removable_drives()
        } else {
            Vec::new()
        };
        let _ = self.theme_cache.refresh();
        let snap = theme::current_theme();
        self.theme_mode = snap.shell_mode;
        self.ui_style = theme::ui_style();
        self.accent_rgb = theme::hex_to_rgb(&snap.accent).unwrap_or((0x00, 0x78, 0xd7));
        self.theme_custom_bg = read_theme_custom_bg();
        let sm = theme::font_smoothing();
        if sm != self.smoothing {
            self.smoothing = sm;
            if let Some(ref mut e) = self.text_engine {
                e.set_mode(match sm {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                });
            }
        }
        self.solar_loc = resolve_location(self.cfg.solar_lat, self.cfg.solar_lon);
        self.solar_state = Some(SolarState::now(self.solar_loc.0, self.solar_loc.1));
        self.relocate_bar_window(true);
        self.sync_sni();
        self.refresh_windows(false);
        self.relayout_and_paint();
        self.sync_autohide_window(false);
        self.repaint_visible_popups();
        self.write_geometry_atomic();
        self.enforce_hard_edge();
    }

    fn relayout_only(&mut self) {
        let has_chevron = !self.overflow_tray_items.is_empty()
            || self.tray_drag.as_ref().is_some_and(|d| d.active);
        let has_drives = self.cfg.drives_enabled && !self.drives.is_empty();
        self.layout = compute_layout_with_drives(
            &self.cfg,
            self.bar_rect[2],
            self.bar_rect[3],
            self.scale,
            self.buttons.len(),
            self.bar_tray_items.len(),
            has_chevron,
            self.battery.is_some(),
            has_drives,
        );
        let outer = (8.0 * self.scale).round().max(6.0) as i32;
        let m_top = (4.0 * self.scale).round() as i32;
        let m_end = (5.0 * self.scale).round() as i32;
        for (btn, rect) in self.buttons.iter_mut().zip(self.layout.task_rects.iter()) {
            if btn.is_withdrawn() {
                let [bx, by, bw, _bh] = *rect;
                btn.wall_dot_rect = Some([bx + bw - m_end - outer, by + m_top, outer, outer]);
            } else {
                btn.wall_dot_rect = None;
            }
        }
    }

    fn relayout_and_paint(&mut self) {
        let t0 = Instant::now();
        self.relayout_only();
        self.render_bar_pixels();
        let _ = self
            .surface
            .present(&self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
        self.redraw_count += 1;
        self.last_redraw_ms = t0.elapsed().as_secs_f64() * 1000.0;
    }

    fn paint(&mut self) {
        let t0 = Instant::now();
        self.render_bar_pixels();
        let _ = self
            .surface
            .present(&self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
        self.redraw_count += 1;
        self.last_redraw_ms = t0.elapsed().as_secs_f64() * 1000.0;
    }

    fn paint_part_hover(&mut self, rect: [i32; 4], modern: bool, top_inset: i32, bg: Rgb) {
        let [x, y, w, h] = rect;
        if modern {
            let ins = (4.0 * self.scale).round() as i32;
            let tw = (w - (2.0 * self.scale).round() as i32 * 2).max(4);
            let th = (h - ins * 2).max(4);
            draw_rounded_tile(
                &mut self.surface,
                x + (w - tw) / 2,
                y + (h - th) / 2,
                tw,
                th,
                4.0 * self.scale,
                bg,
                None,
            );
        } else {
            let (rx, ry, rw, rh) = match self.cfg.edge {
                BarEdge::Bottom => (x, y + top_inset, w, h - top_inset),
                BarEdge::Top => (x, y, w, h - top_inset),
                BarEdge::Left => (x, y, w - top_inset, h),
                BarEdge::Right => (x + top_inset, y, w - top_inset, h),
            };
            self.surface.fill_rect(rx, ry, rw.max(1), rh.max(1), bg);
        }
    }

    fn render_bar_pixels(&mut self) {
        let pal = self.current_palette();
        let dark = pal.dark;
        let modern = self.cfg.style == BarStyle::Modern;

        let scale = self.scale;
        let p = |l: i32| (l as f32 * scale).round() as i32;
        let w = self.surface.width() as i32;
        let h = self.surface.height() as i32;
        let edge_px = p(1).max(1);
        let show_bar_hairline = modern || self.cfg.running_button_plate || self.cfg.accent;
        let edge_inset = if show_bar_hairline { edge_px } else { 0 };
        let top_inset = if show_bar_hairline && self.cfg.edge == BarEdge::Bottom {
            edge_px
        } else {
            0
        };

        self.surface.clear(pal.bar_bg);
        if show_bar_hairline {
            match self.cfg.edge {
                BarEdge::Bottom => self.surface.fill_rect(0, 0, w, edge_px, pal.bar_edge),
                BarEdge::Top => self.surface.fill_rect(0, h - edge_px, w, edge_px, pal.bar_edge),
                BarEdge::Left => self.surface.fill_rect(w - edge_px, 0, edge_px, h, pal.bar_edge),
                BarEdge::Right => self.surface.fill_rect(0, 0, edge_px, h, pal.bar_edge),
            }
        }

        let lay = self.layout.clone();
        let gh = glyph_height(scale);
        let tile_px = p(self.cfg.modern_tile_logical());

        // Unlocked grips (before tasks & before tray)
        if let Some(gr) = lay.grip_tasks {
            draw_grip_dots(&mut self.surface, gr, self.cfg.edge.is_vertical(), scale, pal.mid_line);
        }
        if let Some(gr) = lay.grip_tray {
            draw_grip_dots(&mut self.surface, gr, self.cfg.edge.is_vertical(), scale, pal.mid_line);
        }

        // 1. Start Button (Strict 90° Sharp-Corner 3×3 NFUA Logo + Exact `glow.py` Neon Glow!)
        {
            let [sx, sy, sw, sh] = lay.start;
            let logo_names = self.active_logo_state_names();
            let rule_pat = if self.cfg.logo_effects {
                self.winning_logo_pattern()
            } else {
                None
            };
            let start_hovered =
                self.hover_part.as_deref() == Some("start") || logo_names.contains("hover");
            let start_hot = self.startmenu_open || start_hovered;

            let preset_glow_col = if self.cfg.logo_effects
                && self.cfg.preset_glow
                && logo_names.iter().any(|s| s.starts_with("preset-"))
            {
                if logo_names.contains("preset-max-fps") {
                    Some((0xff, 0x37, 0x4b))
                } else if logo_names.contains("preset-smooth")
                    || logo_names.contains("preset-max-smoothness")
                {
                    Some((0xa8, 0x55, 0xf7))
                } else if logo_names.contains("preset-max-beauty") {
                    Some((0x38, 0xbd, 0xf8))
                } else {
                    Some(theme::ensure_visible_on_bg(
                        pal.effective_accent,
                        pal.bar_bg,
                        3.5,
                    ))
                }
            } else {
                None
            };
            let rule_glow = rule_pat.as_ref().and_then(|rp| {
                rp.glow.as_ref().map(|g| {
                    let c = match g.colour {
                        GlowColor::Accent => pal.effective_accent,
                        GlowColor::Fixed(rgb) => rgb,
                    };
                    (c, g.strength)
                })
            });
            let hover_glow_on = self.cfg.logo_effects && self.cfg.hover_glow && start_hovered;
            let sanitize_glow = |c: Rgb, st: u8| -> (Rgb, u8) {
                let vis = theme::ensure_visible_on_bg(c, pal.bar_bg, 3.0);
                if !pal.dark {
                    (vis, ((u32::from(st) * 45) / 100) as u8)
                } else {
                    (vis, st)
                }
            };
            let g_bounds = if modern {
                let tsz = tile_px.min(sw).min(sh);
                [sx + (sw - tsz) / 2, sy + (sh - tsz) / 2, tsz, tsz]
            } else {
                [sx, sy + top_inset, sw, (sh - edge_inset).max(4)]
            };
            let active_glow: Option<(Rgb, u8, [i32; 4])> = if hover_glow_on {
                let (gc, gs) = sanitize_glow(
                    self.cfg.glow_colour.unwrap_or(pal.effective_accent),
                    self.cfg.glow_strength,
                );
                Some((gc, gs, g_bounds))
            } else if let Some((rc, rs)) = rule_glow {
                let (gc, gs) = sanitize_glow(rc, rs);
                Some((gc, gs, g_bounds))
            } else if let Some(pc) = preset_glow_col {
                let (gc, gs) = sanitize_glow(pc, self.cfg.glow_strength);
                Some((gc, gs, g_bounds))
            } else {
                None
            };

            // CRITICAL: When Start glow is active, NEVER paint an opaque hover box behind the logo!
            if start_hot && !hover_glow_on {
                if modern {
                    // NFUA 3x3 logo rule #1: strict 90° corners, never a rounded wrapper.
                    let tsz = tile_px.min(sw).min(sh);
                    self.surface.fill_rect(
                        sx + (sw - tsz) / 2,
                        sy + (sh - tsz) / 2,
                        tsz,
                        tsz,
                        pal.hover_bg,
                    );
                } else {
                    self.paint_part_hover(lay.start, false, edge_inset, pal.hover_bg);
                }
            }
            let empty_states = HashSet::new();
            let states_ref = if self.cfg.logo_effects {
                &logo_names
            } else {
                &empty_states
            };
            draw_start_logo_with_rule(
                &mut self.surface,
                sx + sw / 2,
                sy + sh / 2,
                p(self.cfg.start_logo_px),
                pal.start_ink,
                theme::ensure_visible_on_bg(pal.effective_accent, pal.bar_bg, 3.5),
                pal.dark,
                &self.cfg.logo_pattern,
                &self.cfg.logo_colours,
                states_ref,
                rule_pat.as_ref(),
                active_glow,
            );
        }

        // 2. Search Button / Box (R13: 0 px gap right after Start!)
        if let Some([bx, by, bw, bh]) = lay.search {
            match self.cfg.search_mode {
                SearchMode::Icon => {
                    if self.hover_part.as_deref() == Some("search") {
                        if modern {
                            let tsz = tile_px.min(bw).min(bh);
                            draw_rounded_tile(
                                &mut self.surface,
                                bx + (bw - tsz) / 2,
                                by + (bh - tsz) / 2,
                                tsz,
                                tsz,
                                p(4) as f32,
                                pal.hover_bg,
                                None,
                            );
                        } else {
                            self.paint_part_hover([bx, by, bw, bh], false, edge_inset, pal.hover_bg);
                        }
                    }
                    draw_magnifier_glyph(
                        &mut self.surface,
                        bx + bw / 2,
                        by + bh / 2,
                        p(16),
                        gh,
                        pal.glyph_ink,
                    );
                }
                SearchMode::Box => {
                    let inset_y = if modern { p(7) } else { top_inset };
                    let box_y = by + inset_y;
                    let box_h = (bh - inset_y * if modern { 2 } else { 1 }).max(p(20));
                    let s_hot = self.hover_part.as_deref() == Some("search");
                    let s_bg = if modern && s_hot {
                        pal.hover_bg
                    } else {
                        pal.search_bg
                    };
                    let s_bdr = if s_hot {
                        pal.active_line
                    } else {
                        pal.search_border
                    };
                    if modern {
                        draw_rounded_tile(
                            &mut self.surface,
                            bx + p(2),
                            box_y,
                            bw - p(4),
                            box_h,
                            box_h as f32 * 0.5,
                            s_bg,
                            Some(s_bdr),
                        );
                    } else {
                        self.surface.fill_rect(bx, box_y, bw, box_h, s_bg);
                        self.surface
                            .stroke_rect(bx, box_y, bw, box_h, edge_px, s_bdr);
                    }
                    draw_magnifier_glyph(
                        &mut self.surface,
                        bx + p(18),
                        box_y + box_h / 2,
                        p(16),
                        gh,
                        pal.search_text,
                    );
                    draw_text_centered_v(
                        &mut self.surface,
                        &mut self.text_engine,
                        bx + p(34),
                        box_y,
                        box_h,
                        bx + bw - p(8),
                        &self.cfg.search_box_text,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.search_text,
                    );
                }
                SearchMode::Hidden => {}
            }
        }

        // 3. Task View Button
        if let Some([vx, vy, vw, vh]) = lay.taskview {
            let tv_hot = self.taskview_open || self.hover_part.as_deref() == Some("taskview");
            if tv_hot {
                if modern {
                    let tsz = tile_px.min(vw).min(vh);
                    draw_rounded_tile(
                        &mut self.surface,
                        vx + (vw - tsz) / 2,
                        vy + (vh - tsz) / 2,
                        tsz,
                        tsz,
                        p(4) as f32,
                        pal.hover_bg,
                        None,
                    );
                } else {
                    self.paint_part_hover([vx, vy, vw, vh], false, edge_inset, pal.hover_bg);
                }
            }
            draw_taskview_glyph(
                &mut self.surface,
                vx + vw / 2,
                vy + vh / 2,
                p(self.cfg.start_logo_px.min(20)),
                pal.glyph_ink,
            );
        }

        // 4. Task Strip (Pinned + Running + Active + Multi-Window + Urgent + R25 Hidden-Process Wall!)
        let ico_px = p(self.cfg.task_icon_size);
        let line_h = (((self.cfg.height_logical as f32 / 20.0).round() as i32).max(2) as f32 * scale)
            .round()
            .max(2.0) as i32;
        let mut dot_rects: Vec<Option<[i32; 4]>> = vec![None; self.buttons.len()];
        let buttons_clone = self.buttons.clone();
        let vert = self.cfg.edge.is_vertical();

        // During an active task drag, draw neighbors in their shifted slots first, then draw
        // the dragged button LAST on top at its live sliding position (or dimmed if pulled off).
        let visible_n = buttons_clone.len().min(lay.task_rects.len());
        let drag_lifted = self
            .task_drag
            .as_ref()
            .filter(|d| d.active && !d.pulled_off)
            .and_then(|d| {
                lay.task_rects.get(d.current_idx).map(|r| {
                    (d.current_idx, [d.visual_pos.0, d.visual_pos.1, r[2], r[3]])
                })
            });
        let drag_cancel_idx = self
            .task_drag
            .as_ref()
            .filter(|d| d.active && d.pulled_off)
            .map(|d| d.current_idx);

        let mut draw_order: Vec<(usize, [i32; 4], bool, bool)> = Vec::with_capacity(visible_n);
        for idx in 0..visible_n {
            if drag_lifted.is_some_and(|(di, _)| di == idx) {
                continue;
            }
            let cancel_ghost = drag_cancel_idx == Some(idx);
            draw_order.push((idx, lay.task_rects[idx], false, cancel_ghost));
        }
        if let Some((di, dr)) = drag_lifted {
            if di < visible_n {
                draw_order.push((di, dr, true, false));
            }
        }

        for (idx, rect, is_drag_lifted, is_cancel_ghost) in draw_order {
            let btn = &buttons_clone[idx];
            let [tx, ty, tw, th] = rect;
            let running = btn.is_running();
            let multi = btn.windows.len() > 1;
            let withdrawn = btn.is_withdrawn();
            let xdnd_hot = self.xdnd_state.target == XdndTarget::TaskButton(idx);
            let hot = is_drag_lifted
                || (self.task_drag.as_ref().is_none_or(|d| !d.active)
                    && (self.hover_task == Some(idx) || xdnd_hot));

            if modern {
                let tsz = tile_px.min(tw).min(th);
                let tile_x = tx + (tw - tsz) / 2;
                let tile_y = ty + (th - tsz) / 2;
                let tile_bg: Option<Rgb> = if is_drag_lifted {
                    Some(pal.active_hover)
                } else if btn.urgent {
                    Some(blend_over(pal.bar_bg, pal.alert_line, 0.25))
                } else if btn.active && hot {
                    Some(pal.active_hover)
                } else if btn.active {
                    Some(pal.active_bg)
                } else if hot {
                    Some(pal.hover_bg)
                } else {
                    None
                };
                let drag_bdr = is_drag_lifted.then(|| blend_over(pal.bar_bg, pal.veil, 0.35));
                if let Some(bg) = tile_bg {
                    draw_rounded_tile(
                        &mut self.surface,
                        tile_x,
                        tile_y,
                        tsz,
                        tsz,
                        p(4) as f32,
                        bg,
                        drag_bdr,
                    );
                }
                // Modern multi-window stacked edge bar (style.css lines 419-422)
                if multi {
                    let stack_len = (tsz - p(8)).max(p(12));
                    let stack_thick = p(2).max(2);
                    let stack_col = if btn.urgent {
                        blend_over(pal.bar_bg, pal.alert_line, 0.45)
                    } else {
                        blend_over(
                            tile_bg.unwrap_or(pal.bar_bg),
                            pal.veil,
                            if btn.active { 0.34 } else { 0.22 },
                        )
                    };
                    if vert {
                        self.surface.fill_rect(
                            tile_x + (tsz - stack_len) / 2,
                            tile_y + tsz - stack_thick,
                            stack_len,
                            stack_thick,
                            stack_col,
                        );
                    } else {
                        self.surface.fill_rect(
                            tile_x + tsz - stack_thick,
                            tile_y + (tsz - stack_len) / 2,
                            stack_thick,
                            stack_len,
                            stack_col,
                        );
                    }
                }
            } else {
                // Classic full-height rectangular highlight (ZERO rounding!)
                let base_bg: Option<Rgb> = if is_drag_lifted {
                    Some(pal.active_hover)
                } else if btn.urgent {
                    Some(pal.alert_bg)
                } else if btn.active && hot {
                    Some(pal.active_hover)
                } else if btn.active {
                    Some(pal.active_bg)
                } else if running && self.cfg.running_button_plate && hot {
                    Some(pal.run_hover)
                } else if running && self.cfg.running_button_plate {
                    Some(pal.run_bg)
                } else if hot {
                    Some(pal.hover_bg)
                } else {
                    None
                };
                let (rx, ry, rw, rh) = match self.cfg.edge {
                    BarEdge::Bottom => (tx, ty + edge_inset, tw, th - edge_inset),
                    BarEdge::Top => (tx, ty, tw, th - edge_inset),
                    BarEdge::Left => (tx, ty, tw - edge_inset, th),
                    BarEdge::Right => (tx + edge_inset, ty, tw - edge_inset, th),
                };
                if let Some(bg) = base_bg {
                    self.surface.fill_rect(rx, ry, rw.max(1), rh.max(1), bg);
                }
                if is_drag_lifted {
                    let bdr_col = blend_over(pal.bar_bg, pal.veil, 0.35);
                    self.surface
                        .stroke_rect(rx, ry, rw.max(1), rh.max(1), edge_px, bdr_col);
                }
                // Classic stacked multi-window card edge (style.css lines 250-273!)
                if multi {
                    let cur = base_bg.unwrap_or(pal.bar_bg);
                    let card_tint = blend_over(cur, pal.veil, if btn.active { 0.08 } else { 0.06 });
                    let edge_tint = blend_over(pal.bar_bg, pal.veil, if btn.active { 0.38 } else { 0.28 });
                    let gap_px = p(2).max(2);
                    let tab_px = p(3).max(2);
                    if vert {
                        let front_h = (rh - gap_px - tab_px).max(1);
                        self.surface.fill_rect(rx, ry, rw, front_h, card_tint);
                        self.surface.fill_rect(rx, ry + front_h, rw, gap_px, pal.bar_bg);
                        self.surface.fill_rect(rx, ry + front_h + gap_px, rw, tab_px, edge_tint);
                    } else {
                        let front_w = (rw - gap_px - tab_px).max(1);
                        self.surface.fill_rect(rx, ry, front_w, rh, card_tint);
                        self.surface.fill_rect(rx + front_w, ry, gap_px, rh, pal.bar_bg);
                        self.surface.fill_rect(rx + front_w + gap_px, ry, tab_px, rh, edge_tint);
                    }
                }
            }

            // App icon (55% opacity dimmed when R25 withdrawn or pulled-off drag cancel!)
            let ix = tx + (tw - ico_px) / 2;
            let iy = ty + (th - ico_px) / 2;
            let icon_alpha = if withdrawn || is_cancel_ghost { 0.55 } else { 1.0 };
            if let Some(ref img) = btn.icon {
                let scaled = if img.w == ico_px as u32 && img.h == ico_px as u32 {
                    img.clone()
                } else {
                    scale_rgba(&img.rgba, img.w, img.h, ico_px.max(8) as u32)
                };
                blit_straight_rgba_alpha(&mut self.surface, ix, iy, &scaled, icon_alpha);
            }

            // Running app indicator (ALL 4 EDGES + Classic & Modern styles!)
            if running {
                let ind_col = if btn.urgent {
                    pal.alert_line
                } else if btn.active {
                    pal.active_line
                } else {
                    pal.run_mark
                };

                if modern {
                    let tsz = tile_px.min(tw).min(th);
                    let tile_x = tx + (tw - tsz) / 2;
                    let pill_t = p(3).max(3);
                    let pill_len = if !self.cfg.indicator_modern {
                        // Modern style + Classic indicator: full tile width (tasks.py line 329)
                        tsz
                    } else {
                        let k = (tsz as f32) / (40.0 * scale).max(1.0);
                        let base = if btn.active || btn.urgent { 16.0 } else { 6.0 };
                        ((base * k) * scale).round().max(4.0) as i32
                    };
                    let inset = p(1).max(1);
                    let (px0, py0, pw, ph) = match self.cfg.edge {
                        BarEdge::Bottom => (
                            tx + (tw - pill_len) / 2,
                            ty + th - pill_t - inset,
                            pill_len,
                            pill_t,
                        ),
                        BarEdge::Top => (tx + (tw - pill_len) / 2, ty + inset, pill_len, pill_t),
                        BarEdge::Left => (
                            tile_x,
                            ty + (th - pill_len) / 2,
                            pill_t,
                            pill_len,
                        ),
                        BarEdge::Right => (
                            tile_x + tsz - pill_t,
                            ty + (th - pill_len) / 2,
                            pill_t,
                            pill_len,
                        ),
                    };
                    if self.cfg.indicator_modern {
                        draw_rounded_tile(
                            &mut self.surface,
                            px0,
                            py0,
                            pw,
                            ph,
                            (pill_t as f32) * 0.5,
                            ind_col,
                            None,
                        );
                    } else {
                        self.surface.fill_rect(px0, py0, pw, ph, ind_col);
                    }
                } else {
                    // Classic style: Classic line or Modern pill on all 4 edges!
                    let screen_side = self.cfg.indicator_modern || !self.cfg.running_button_plate;
                    let ind_len = if self.cfg.indicator_modern {
                        let h_l = self.cfg.height_logical as f32;
                        let base = if btn.active || btn.urgent {
                            (h_l * 16.0 / 40.0).round().max(8.0)
                        } else {
                            (h_l * 6.0 / 40.0).round().max(4.0)
                        };
                        (base * scale).round() as i32
                    } else if btn.active {
                        if vert { th } else { tw }
                    } else if self.cfg.running_button_plate {
                        (((if vert { th } else { tw }) as f32) * 0.82).round() as i32
                    } else {
                        p(self.cfg.height_logical).min(if vert { th } else { tw })
                    };
                    let (lx, ly, lw, lh) = match (self.cfg.edge, screen_side) {
                        (BarEdge::Bottom, true) | (BarEdge::Top, false) => {
                            (tx + (tw - ind_len) / 2, ty + th - line_h, ind_len, line_h)
                        }
                        (BarEdge::Top, true) | (BarEdge::Bottom, false) => {
                            (tx + (tw - ind_len) / 2, ty, ind_len, line_h)
                        }
                        (BarEdge::Left, true) | (BarEdge::Right, false) => {
                            (tx, ty + (th - ind_len) / 2, line_h, ind_len)
                        }
                        (BarEdge::Right, true) | (BarEdge::Left, false) => {
                            (tx + tw - line_h, ty + (th - ind_len) / 2, line_h, ind_len)
                        }
                    };
                    if self.cfg.indicator_modern {
                        draw_rounded_tile(
                            &mut self.surface,
                            lx,
                            ly,
                            lw,
                            lh,
                            (line_h as f32) * 0.5,
                            ind_col,
                            None,
                        );
                    } else {
                        self.surface.fill_rect(lx, ly, lw, lh, ind_col);
                    }
                }
            }

            // SIGNATURE R25 HIDDEN-PROCESS WALL: Crisp orange/amber dot badge at top-right!
            if withdrawn {
                let dot_rect = draw_wall_dot(&mut self.surface, rect, scale, pal.wall_amber, pal.bar_bg);
                dot_rects[idx] = Some(dot_rect);
            }
        }
        for (btn, dr) in self.buttons.iter_mut().zip(dot_rects.into_iter()) {
            btn.wall_dot_rect = dr;
        }

        // 5. Right-Hand Cluster (Chevron + SNI Tray + Network + Volume + Layout + Clock/Solar + AC + Peek)
        if let Some([cx, cy, cw, ch]) = lay.chevron {
            let drag_over_chev = self
                .tray_drag
                .as_ref()
                .is_some_and(|d| d.active && d.over_overflow);
            if self.hover_part.as_deref() == Some("chevron")
                || self.overflow_popup.visible()
                || drag_over_chev
            {
                let bg = if drag_over_chev {
                    blend_over(pal.bar_bg, pal.effective_accent, 0.40)
                } else {
                    pal.hover_bg
                };
                self.paint_part_hover([cx, cy, cw, ch], modern, edge_inset, bg);
            }
            draw_chevron_glyph(
                &mut self.surface,
                cx + cw / 2,
                cy + ch / 2,
                scale,
                self.cfg.edge,
                pal.glyph_ink,
            );
        }

        let tray_ico_px = p(16).max(16) as u32;
        let bar_tray_clone = self.bar_tray_items.clone();
        let active_tray_drag_id = self
            .tray_drag
            .as_ref()
            .filter(|d| d.active)
            .map(|d| d.id.clone());
        let drop_bar_idx = self
            .tray_drag
            .as_ref()
            .filter(|d| d.active && !d.over_overflow)
            .and_then(|d| d.drop_bar_idx);

        for (idx, (item, rect)) in bar_tray_clone
            .iter()
            .zip(lay.tray_icon_rects.iter())
            .enumerate()
        {
            let [tx, ty, tw, th] = *rect;
            let being_dragged = active_tray_drag_id.as_deref() == Some(item.id.as_str());
            if self.hover_tray_idx == Some(idx) || being_dragged {
                self.paint_part_hover([tx, ty, tw, th], modern, edge_inset, pal.hover_bg);
            }
            if let Some(ic) = self.resolve_sni_icon(item, tray_ico_px) {
                blit_straight_rgba_alpha(
                    &mut self.surface,
                    tx + (tw - ic.w as i32) / 2,
                    ty + (th - ic.h as i32) / 2,
                    &ic,
                    if being_dragged { 0.30 } else { 1.0 },
                );
            }
        }
        if let Some(gap) = drop_bar_idx {
            let [ix, iy, iw, ih] = tray_drop_indicator_rect(
                &lay.tray_icon_rects,
                gap,
                lay.chevron.unwrap_or([lay.tray[0], lay.tray[1], 0, lay.tray[3]]),
                vert,
                p(2).max(2),
            );
            self.surface.fill_rect(ix, iy, iw, ih, pal.effective_accent);
        }

        if let Some([dx, dy, dw, dh]) = lay.drives {
            if self.hover_part.as_deref() == Some("drives") || self.drives_popup.visible() {
                self.paint_part_hover([dx, dy, dw, dh], modern, edge_inset, pal.hover_bg);
            }
            draw_usb_eject_icon(&mut self.surface, dx + dw / 2, dy + dh / 2, gh, pal.glyph_ink);
        }

        if let Some([bx, by, bw, bh]) = lay.battery {
            if let Some(ref info) = self.battery.clone() {
                if self.hover_part.as_deref() == Some("battery") || self.battery_popup.visible() {
                    self.paint_part_hover([bx, by, bw, bh], modern, edge_inset, pal.hover_bg);
                }
                if self.cfg.battery_show_percent && !vert {
                    let icon_cx = bx + p(15);
                    draw_battery_glyph(&mut self.surface, icon_cx, by + bh / 2, scale, info, pal.glyph_ink, dark);
                    let pct_s = format!("{}%", info.percent);
                    draw_text_centered_v(
                        &mut self.surface,
                        &mut self.text_engine,
                        bx + p(28),
                        by,
                        bh,
                        bx + bw - p(2),
                        &pct_s,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_col,
                    );
                } else {
                    draw_battery_glyph(
                        &mut self.surface,
                        bx + bw / 2,
                        by + bh / 2,
                        scale,
                        info,
                        pal.glyph_ink,
                        dark,
                    );
                }
            }
        }

        if let Some([nx, ny, nw, nh]) = lay.network {
            if self.hover_part.as_deref() == Some("network") {
                self.paint_part_hover([nx, ny, nw, nh], modern, edge_inset, pal.hover_bg);
            }
            draw_network_glyph(
                &mut self.surface,
                nx + nw / 2,
                ny + nh / 2,
                gh,
                self.network.kind,
                pal.glyph_ink,
                dark,
            );
        }

        if let Some([vx, vy, vw, vh]) = lay.volume {
            if self.hover_part.as_deref() == Some("volume") || self.volume_popup.visible() {
                self.paint_part_hover([vx, vy, vw, vh], modern, edge_inset, pal.hover_bg);
            }
            draw_speaker_glyph(
                &mut self.surface,
                vx + vw / 2,
                vy + vh / 2,
                p(20),
                gh,
                self.audio.level,
                self.audio.muted,
                pal.glyph_ink,
            );
        }

        if let Some([lx, ly, lw, lh]) = lay.layout_ind {
            if self.hover_part.as_deref() == Some("layout") {
                self.paint_part_hover([lx, ly, lw, lh], modern, edge_inset, pal.hover_bg);
            }
            let lang = layout_label(&self.xkb_layouts, self.xkb_group, &self.cfg.layout_labels);
            draw_text_centered_hv(
                &mut self.surface,
                &mut self.text_engine,
                lx,
                ly,
                lw,
                lh,
                &lang,
                13.33,
                scale,
                FontRole::UiRegular,
                pal.text_col,
            );
        }

        if let Some([cx, cy, cw, ch]) = lay.clock {
            if self.hover_part.as_deref() == Some("clock") || self.clock_popup.visible() {
                self.paint_part_hover([cx, cy, cw, ch], modern, edge_inset, pal.hover_bg);
            }
            if self.cfg.use_solar_clock {
                let st = self
                    .solar_state
                    .clone()
                    .unwrap_or_else(|| SolarState::now(self.solar_loc.0, self.solar_loc.1));
                let sky_w = p(self.cfg.solar_sky_w);
                let sky_h = p(self.cfg.solar_sky_h);
                let countdown = st.countdown_hm();
                let event_s = st.event_text();
                let ev_col: Rgb = if dark {
                    if st.rise_next {
                        (0x8c, 0xbc, 0xf2)
                    } else {
                        (0xf2, 0xb2, 0x5c)
                    }
                } else if st.rise_next {
                    (0x14, 0x47, 0x85)
                } else {
                    (0x7d, 0x3f, 0x00)
                };
                if vert {
                    let sx = cx + (cw - sky_w) / 2;
                    let sy = cy + p(4);
                    draw_compact_solar_sky(&mut self.surface, sx, sy, sky_w, sky_h, &st, !dark);
                    draw_text_centered_hv(
                        &mut self.surface,
                        &mut self.text_engine,
                        cx,
                        sy + sky_h + p(2),
                        cw,
                        p(16),
                        &countdown,
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_col,
                    );
                    draw_text_centered_hv(
                        &mut self.surface,
                        &mut self.text_engine,
                        cx,
                        sy + sky_h + p(17),
                        cw,
                        p(14),
                        &event_s,
                        9.5,
                        scale,
                        FontRole::UiRegular,
                        ev_col,
                    );
                } else {
                    let sx = cx + p(6);
                    let sy = cy + (ch - sky_h) / 2;
                    draw_compact_solar_sky(&mut self.surface, sx, sy, sky_w, sky_h, &st, !dark);
                    let tx = sx + sky_w + p(5);
                    let tw = (cx + cw - p(6) - tx).max(p(20));
                    let line_h = p(16).min(ch / 2);
                    let mid_y = cy + ch / 2;
                    draw_text_centered_v(
                        &mut self.surface,
                        &mut self.text_engine,
                        tx,
                        mid_y - line_h,
                        line_h,
                        tx + tw,
                        &countdown,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_col,
                    );
                    draw_text_centered_v(
                        &mut self.surface,
                        &mut self.text_engine,
                        tx,
                        mid_y,
                        line_h,
                        tx + tw,
                        &event_s,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        ev_col,
                    );
                }
            } else {
                let (time_s, date_s) = format_clock_now(
                    &self.cfg.clock_time_fmt,
                    &self.cfg.clock_date_fmt,
                    self.cfg.clock_seconds,
                );
                self.last_clock_key = time_s.clone();
                if self.cfg.size == BarSize::Small || date_s.is_empty() {
                    draw_text_centered_hv(
                        &mut self.surface,
                        &mut self.text_engine,
                        cx,
                        cy,
                        cw,
                        ch,
                        &time_s,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_col,
                    );
                } else {
                    let line_h = p(14).min(ch / 2);
                    let mid_y = cy + ch / 2;
                    draw_text_centered_hv(
                        &mut self.surface,
                        &mut self.text_engine,
                        cx,
                        mid_y - line_h,
                        cw,
                        line_h,
                        &time_s,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_col,
                    );
                    draw_text_centered_hv(
                        &mut self.surface,
                        &mut self.text_engine,
                        cx,
                        mid_y,
                        cw,
                        line_h,
                        &date_s,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_col,
                    );
                }
            }
        }

        if let Some([ax, ay, aw, ah]) = lay.actioncenter {
            if self.hover_part.as_deref() == Some("actioncenter") {
                self.paint_part_hover([ax, ay, aw, ah], modern, edge_inset, pal.hover_bg);
            }
            draw_ac_bubble_glyph(
                &mut self.surface,
                ax + aw / 2,
                ay + ah / 2,
                p(17),
                gh,
                pal.glyph_ink,
                self.unread_count,
            );
        }

        {
            let [px, py, pw, ph] = lay.peek;
            let peek_hot = self.hover_part.as_deref() == Some("peek")
                || self.xdnd_state.target == XdndTarget::Peek;
            if peek_hot {
                self.paint_part_hover([px, py, pw, ph], false, edge_inset, pal.hover_bg);
            }
            if vert {
                self.surface.fill_rect(px, py, pw, edge_px, pal.mid_line);
            } else if modern {
                let line_h_peek = p(16);
                self.surface.fill_rect(
                    px + pw / 2,
                    py + (ph - line_h_peek) / 2,
                    edge_px,
                    line_h_peek,
                    pal.mid_line,
                );
            } else {
                self.surface
                    .fill_rect(px, py + top_inset, edge_px, ph - top_inset, pal.mid_line);
            }
        }
    }

    fn write_geometry_atomic(&self) {
        let [mx, my, mw, mh] = self.mon_rect;
        let [bx, by, bw, bh] = self.bar_rect;
        let t = if self.cfg.autohide {
            0
        } else if self.cfg.edge.is_vertical() {
            bw
        } else {
            bh
        };
        let work = match self.cfg.edge {
            BarEdge::Bottom => [mx, my, mw, mh - t],
            BarEdge::Top => [mx, my + t, mw, mh - t],
            BarEdge::Left => [mx + t, my, mw - t, mh],
            BarEdge::Right => [mx, my, mw - t, mh],
        };
        let abs = |r: [i32; 4]| [bx + r[0], by + r[1], r[2], r[3]];
        let mut parts = Map::new();
        parts.insert("start".into(), json!(abs(self.layout.start)));
        if let Some(r) = self.layout.search {
            parts.insert("search".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.taskview {
            parts.insert("taskview".into(), json!(abs(r)));
        }
        parts.insert("tasks".into(), json!(abs(self.layout.tasks_area)));
        parts.insert("tray".into(), json!(abs(self.layout.tray)));
        if let Some(r) = self.layout.chevron {
            parts.insert("chevron".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.drives {
            parts.insert("drives".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.battery {
            parts.insert("battery".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.network {
            parts.insert("network".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.volume {
            parts.insert("volume".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.layout_ind {
            parts.insert("layout".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.clock {
            let key = if self.cfg.use_solar_clock {
                "solarclock"
            } else {
                "clock"
            };
            parts.insert(key.into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.actioncenter {
            parts.insert("actioncenter".into(), json!(abs(r)));
        }
        parts.insert("peek".into(), json!(abs(self.layout.peek)));

        let data = json!({
            "version": 1,
            "pid": std::process::id(),
            "scale": self.scale,
            "monitor": self.mon_rect,
            "edge": self.cfg.edge.as_str(),
            "look": match self.cfg.style {
                BarStyle::Classic => "classic",
                BarStyle::Modern => "modern",
            },
            "alignment": match self.cfg.effective_alignment() {
                BarAlign::Left => "left",
                BarAlign::Center => "center",
            },
            "locked": self.cfg.locked,
            "small_buttons": self.cfg.size == BarSize::Small,
            "size": match self.cfg.size {
                BarSize::Small => "small",
                BarSize::Normal => "normal",
                BarSize::Large => "large",
            },
            "height": self.cfg.height_logical,
            "rows": self.cfg.rows,
            "rect": self.autohide.bar_position(self.bar_rect, self.mon_rect, self.cfg.edge),
            "shown_rect": self.bar_rect,
            "autohide": self.autohide.to_json(),
            "workarea": work,
            "popups_open": self.cfg.edge.popups_open(),
            "parts": parts,
        });

        let gpath = geometry_path();
        if let Some(parent) = gpath.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = gpath.with_extension(format!("json.{}.tmp", std::process::id()));
        if let Ok(text) = serde_json::to_string_pretty(&data) {
            if fs::write(&tmp, format!("{text}\n")).is_ok() {
                let _ = fs::rename(&tmp, &gpath);
            }
        }
    }

    // ---- X11 Window Manager Actions ----

    fn send_root_client_message(&self, msg_type: Atom, win: Window, data: [u32; 5]) {
        let ev = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: win,
            type_: msg_type,
            data: ClientMessageData::from(data),
        };
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        );
        let _ = self.conn.flush();
    }

    fn activate_window(&self, win: Window) {
        let _ = self.conn.map_window(win);
        let _ = self.conn.configure_window(
            win,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        self.send_root_client_message(
            self.atoms.active_window,
            win,
            [2, x11rb::CURRENT_TIME, 0, 0, 0],
        );
    }

    fn minimize_window(&self, win: Window) {
        self.send_root_client_message(self.atoms.wm_change_state, win, [3, 0, 0, 0, 0]);
    }

    fn close_window(&self, win: Window) {
        self.send_root_client_message(
            self.atoms.close_window,
            win,
            [x11rb::CURRENT_TIME, 2, 0, 0, 0],
        );
    }

    fn is_showing_desktop(&self) -> bool {
        if let Ok(c) = self.conn.get_property(
            false,
            self.root,
            self.atoms.showing_desktop,
            AtomEnum::CARDINAL,
            0,
            1,
        ) {
            if let Ok(r) = c.reply() {
                if let Some(mut it) = r.value32() {
                    return it.next().unwrap_or(0) != 0;
                }
            }
        }
        false
    }

    fn set_show_desktop(&self, on: bool) {
        self.send_root_client_message(
            self.atoms.showing_desktop,
            self.root,
            [if on { 1 } else { 0 }, 0, 0, 0, 0],
        );
    }

    fn toggle_show_desktop(&self) {
        self.set_show_desktop(!self.is_showing_desktop());
    }

    fn bring_wall_entry_back(&mut self, xid: Window, pid: u32) -> WallActionResult {
        if let Some(sib) = self
            .tracked_windows
            .values()
            .find(|tw| pid > 1 && tw.pid == pid)
        {
            self.activate_window(sib.win);
            return WallActionResult {
                action: "bring_back".into(),
                pid,
                ok: true,
                refused: false,
                reason: "sibling".into(),
                signals: Vec::new(),
            };
        }
        if xid != 0
            && self
                .conn
                .get_geometry(xid)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some()
        {
            self.activate_window(xid);
            return WallActionResult {
                action: "bring_back".into(),
                pid,
                ok: true,
                refused: false,
                reason: "xmap".into(),
                signals: Vec::new(),
            };
        }
        WallActionResult {
            action: "bring_back".into(),
            pid,
            ok: false,
            refused: false,
            reason: "window unavailable".into(),
            signals: Vec::new(),
        }
    }

    fn open_search_pill(&mut self, rect_arg: &str) {
        self.last_spawned = Some(format!("nfua-search --pill-rect {rect_arg}"));
        if is_dryrun() {
            return;
        }
        let sock = search_flyout_socket_path();
        let cmd = format!("PILL_RECT {rect_arg}");
        if matches!(ipc::ask(&sock, &cmd, Duration::from_millis(250)), AskResult::Reply(_)) {
            return;
        }
        self.spawn_cmd("nfua-search", &["--pill-rect", rect_arg]);
    }

    fn search_pill_root_rect(&self, sr: [i32; 4]) -> [i32; 4] {
        compute_search_pill_root_rect(self.bar_rect, sr, &self.cfg, self.scale)
    }

    fn spawn_cmd(&mut self, prog: &str, args: &[&str]) {
        let full = if args.is_empty() {
            prog.to_string()
        } else {
            format!("{prog} {}", args.join(" "))
        };
        self.last_spawned = Some(full);
        if is_dryrun() {
            return;
        }
        if let Ok(mut child) = Command::new(prog)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            nfua_common_rs::x11::notify_app_starting(nfua_common_rs::x11::app_starting_timeout_ms(prog));
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }

    fn leave_session(&mut self, how: Leave) {
        let argv = session::leave_argv(how);
        self.last_spawned = Some(argv.join(" "));
        if !is_dryrun() {
            let _ = session::leave_session(how);
        }
    }

    /// Launch a pinned/app ID by resolving `<id>.desktop`'s `Exec=` line cleanly!
    fn launch_app_id(&mut self, app_id: &str) {
        let (prog, args) = resolve_app_command(app_id);
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.spawn_cmd(&prog, &arg_refs);
    }

    /// Drop the hover highlight / tooltip when the pointer is no longer over the bar. A modal
    /// context menu runs its own event loop, so the bar never sees the LeaveNotify of a pointer
    /// that moved off it while the menu was open: without this the last hovered part (e.g. the
    /// clock) stays highlighted until the pointer crosses the bar again.
    fn clear_stale_hover(&mut self) {
        if self.hover_part.is_none() && self.hover_task.is_none() && self.hover_tray_idx.is_none() {
            return;
        }
        let Some(p) = self.conn.query_pointer(self.root).ok().and_then(|c| c.reply().ok()) else {
            return;
        };
        if point_in_rect(self.bar_rect, p.root_x as i32, p.root_y as i32) {
            return;
        }
        self.hover_part = None;
        self.hover_task = None;
        self.hover_tray_idx = None;
        self.hover_since = None;
        self.tooltip_popup.hide(&self.conn);
        self.paint();
    }

    /// The taskbar's own windows that may hold the keyboard focus (bar and flyouts).
    fn own_focus_windows(&self) -> Vec<Window> {
        let mut v = vec![self.win];
        v.extend(
            [
                self.overflow_popup.window(),
                self.clock_popup.window(),
                self.volume_popup.window(),
                self.battery_popup.window(),
                self.drives_popup.window(),
            ]
            .into_iter()
            .flatten(),
        );
        v
    }

    /// The open click-opened flyout that owns the keyboard focus while it is shown.
    fn open_flyout_window(&self) -> Option<Window> {
        [
            (self.clock_popup.visible(), self.clock_popup.window()),
            (self.volume_popup.visible(), self.volume_popup.window()),
            (self.battery_popup.visible(), self.battery_popup.window()),
            (self.drives_popup.visible(), self.drives_popup.window()),
            (self.overflow_popup.visible(), self.overflow_popup.window()),
        ]
        .into_iter()
        .find_map(|(vis, w)| if vis { w } else { None })
    }

    fn current_input_focus(&self) -> Window {
        self.conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.focus)
            .unwrap_or(x11rb::NONE)
    }

    /// The focus window followed by its ancestors up to (without) the root.
    fn focus_ancestry(&self) -> Vec<Window> {
        let mut chain = Vec::new();
        let mut w = self.current_input_focus();
        if w == x11rb::NONE || w == FOCUS_POINTER_ROOT {
            return vec![w];
        }
        while w != x11rb::NONE && w != self.root && chain.len() < 32 {
            chain.push(w);
            w = match self.conn.query_tree(w).ok().and_then(|c| c.reply().ok()) {
                Some(t) => t.parent,
                None => break,
            };
        }
        chain
    }

    /// Give the open flyout the keyboard focus (so Escape closes it) and, when Escape or its own
    /// icon closed it, hand the focus back to the window that had it.
    fn sync_flyout_focus(&mut self) {
        let want = self.open_flyout_window();
        match (want, self.flyout_focus) {
            (Some(w), Some((cur, _))) if w == cur => {}
            (Some(w), cur) => {
                let prev = match cur {
                    Some((_, p)) => p,
                    None => self.current_input_focus(),
                };
                let _ = self
                    .conn
                    .set_input_focus(InputFocus::PARENT, w, x11rb::CURRENT_TIME);
                let _ = self.conn.flush();
                self.flyout_focus = Some((w, prev));
            }
            (None, Some((_, prev))) => {
                self.flyout_focus = None;
                if !std::mem::take(&mut self.flyout_restore_focus) {
                    return;
                }
                let ours = self.own_focus_windows();
                let back = focus_to_restore(prev, self.root, &ours);
                let _ = self
                    .conn
                    .set_input_focus(InputFocus::POINTER_ROOT, back, x11rb::CURRENT_TIME);
                let _ = self.conn.flush();
            }
            (None, None) => self.flyout_restore_focus = false,
        }
    }

    /// Close the click-opened flyouts (clock, volume, battery, drives, tray overflow).
    fn hide_click_flyouts(&mut self) {
        self.overflow_popup.hide(&self.conn);
        self.clock_popup.hide(&self.conn);
        self.volume_popup.hide(&self.conn);
        self.battery_popup.hide(&self.conn);
        self.drives_popup.hide(&self.conn);
    }

    fn dismiss_popups(&mut self) {
        self.tooltip_popup.hide(&self.conn);
        self.preview_popup.hide(&self.conn);
        self.overflow_popup.hide(&self.conn);
        self.clock_popup.hide(&self.conn);
        self.volume_popup.hide(&self.conn);
        self.battery_popup.hide(&self.conn);
        self.drives_popup.hide(&self.conn);
        self.preview_hide_at = None;
        self.pointer_in_preview = false;
    }

    fn open_drives_flyout(&mut self) {
        if self.cfg.autohide {
            self.autohide.reveal("flyout", true, Instant::now());
            self.sync_autohide_window(false);
        }
        let dr = self
            .layout
            .drives
            .or(self.layout.chevron)
            .unwrap_or(self.layout.tray);
        let anchor = [
            self.bar_rect[0] + dr[0],
            self.bar_rect[1] + dr[1],
            dr[2],
            dr[3],
        ];
        if self.cfg.drives_enabled {
            self.drives = scan_removable_drives();
        }
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        self.drives_popup.show(
            &self.conn,
            self.screen_num,
            self.depth,
            &mut self.text_engine,
            self.drives.clone(),
            anchor,
            self.cfg.edge,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            ui_style,
        );
    }

    fn read_power_profile(&self) -> String {
        if is_dryrun() {
            return "balanced".into();
        }
        Command::new("powerprofilesctl")
            .arg("get")
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "balanced".into())
    }

    fn merged_device_batteries(&self) -> Vec<DeviceBattery> {
        let bt = self
            .bluez_batteries
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        merge_device_batteries(self.device_batteries.clone(), bt)
    }

    fn refresh_device_batteries(&mut self, spawn_bluez: bool) {
        self.device_batteries = read_device_batteries();
        if spawn_bluez && !is_dryrun() && !paths::in_test() && !paths::in_automation() {
            let slot = Arc::clone(&self.bluez_batteries);
            let _ = std::thread::Builder::new()
                .name("nfua-bt-bat".into())
                .spawn(move || {
                    let devs = read_bluez_device_batteries();
                    if let Ok(mut g) = slot.lock() {
                        *g = devs;
                    }
                });
        }
    }

    fn open_battery_flyout(&mut self) {
        let Some(br) = self.layout.battery else { return };
        self.battery = read_battery();
        let Some(info) = self.battery.clone() else { return };
        let anchor = [
            self.bar_rect[0] + br[0],
            self.bar_rect[1] + br[1],
            br[2],
            br[3],
        ];
        let profile = self.read_power_profile();
        let bright = read_backlight_percent();
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        self.battery_popup.show(
            &self.conn,
            self.screen_num,
            self.depth,
            &mut self.text_engine,
            &info,
            &profile,
            bright,
            anchor,
            self.cfg.edge,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            ui_style,
        );
    }

    fn open_overflow_popup(&mut self, for_drag: bool) {
        let Some(cr) = self.layout.chevron else {
            return;
        };
        let anchor = [
            self.bar_rect[0] + cr[0],
            self.bar_rect[1] + cr[1],
            cr[2],
            cr[3],
        ];
        let ico_px = (16.0 * self.scale).round().max(16.0) as u32;
        let ov_clone = self.overflow_tray_items.clone();
        let mut slots = Vec::with_capacity(ov_clone.len());
        for it in ov_clone {
            let ic = self.resolve_sni_icon(&it, ico_px);
            slots.push((it.id, it.bus, it.path, it.title, ic));
        }
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        self.overflow_popup.drop_highlight = for_drag;
        self.overflow_popup.show(
            &self.conn,
            self.screen_num,
            self.depth,
            &mut self.text_engine,
            slots,
            anchor,
            self.cfg.edge,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            ui_style,
        );
    }

    fn open_clock_flyout(&mut self) {
        let Some(cr) = self.layout.clock else { return };
        let anchor = [
            self.bar_rect[0] + cr[0],
            self.bar_rect[1] + cr[1],
            cr[2],
            cr[3],
        ];
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        if self.cfg.use_solar_clock {
            let st = SolarState::now(self.solar_loc.0, self.solar_loc.1);
            self.solar_state = Some(st.clone());
            self.clock_popup.show(
                &self.conn,
                self.screen_num,
                self.depth,
                &mut self.text_engine,
                Some(&st),
                None,
                self.cfg.clock_week_start,
                anchor,
                self.cfg.edge,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        } else {
            self.calendar.maybe_refresh(false);
            self.clock_popup.show(
                &self.conn,
                self.screen_num,
                self.depth,
                &mut self.text_engine,
                None,
                Some(&mut self.calendar),
                self.cfg.clock_week_start,
                anchor,
                self.cfg.edge,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
    }

    fn paint_clock_flyout(&mut self) {
        if !self.clock_popup.visible() {
            return;
        }
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        if self.cfg.use_solar_clock {
            let st = SolarState::now(self.solar_loc.0, self.solar_loc.1);
            self.solar_state = Some(st.clone());
            self.clock_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                Some(&st),
                None,
                self.cfg.clock_week_start,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        } else {
            self.clock_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                None,
                Some(&mut self.calendar),
                self.cfg.clock_week_start,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
    }

    fn open_calendars_dialog(&mut self) {
        self.clock_popup.hide(&self.conn);
        self.tooltip_popup.hide(&self.conn);
        if is_dryrun() {
            return;
        }
        let pal = self.current_palette();
        let conn_ref = &self.conn;
        let surf_ref = &self.surface;
        let bar_win = self.win;
        let bar_gc = self.gc;
        let bar_depth = self.depth;
        let res = show_calendars_dialog(
            conn_ref,
            self.screen_num,
            bar_win,
            &mut self.text_engine,
            self.scale,
            self.theme_mode,
            pal.effective_accent,
            &self.calendar,
            &mut || {
                let _ = surf_ref.present(conn_ref, bar_win, bar_gc, bar_depth);
                let _ = conn_ref.flush();
            },
        );
        if let Some(feeds) = res.saved_feeds {
            let _ = self.calendar.set_feeds(feeds);
        } else if res.sync_now {
            self.calendar.maybe_refresh(true);
        }
        self.paint();
    }

    /// Give every app row of the volume flyout the app's own icon: its window's, else the one of
    /// its desktop entry or icon name, else that of the program that started it. Without any the
    /// row shows the speaker glyph.
    fn resolve_stream_icons(&mut self) {
        let px = (20.0 * self.scale).round() as u32;
        let mut streams = std::mem::take(&mut self.volume_popup.streams);
        for st in &mut streams {
            let own_binary = !st.binary.is_empty() && !routing::is_host_binary(&st.binary);
            let names = stream_icon_names(&st.binary, &st.name, &st.icon_name);
            let window = self
                .tracked_windows
                .values()
                .find(|w| st.pid > 1 && w.pid == st.pid)
                .or_else(|| {
                    self.tracked_windows
                        .values()
                        .find(|w| own_binary && w.app_id.eq_ignore_ascii_case(&st.binary))
                })
                .map(|w| w.win);
            st.icon = window
                .and_then(|w| self.window_app_icon(w, px))
                .or_else(|| self.cached_stream_icon(&names, px))
                .or_else(|| {
                    let mut pid = st.pid;
                    for _ in 0..4 {
                        pid = wall::read_stat(pid)?.ppid;
                        let w = self.tracked_windows.values().find(|w| pid > 1 && w.pid == pid);
                        if let Some(w) = w.map(|w| w.win) {
                            return self.window_app_icon(w, px);
                        }
                    }
                    None
                });
        }
        self.volume_popup.streams = streams;
    }

    /// Same choice as the window's taskbar button: the app's icon, else the window's own.
    fn window_app_icon(&mut self, win: Window, px: u32) -> Option<IconRgba> {
        let app_id = self.tracked_windows.get(&win)?.app_id.clone();
        self.cached_exact_app_icon(&app_id, px)
            .or_else(|| self.read_window_icon(win, px))
    }

    fn cached_stream_icon(&mut self, names: &[String], px: u32) -> Option<IconRgba> {
        let key = (format!("stream:{}", names.join("\n")), px);
        if !self.app_icon_cache.contains_key(&key) {
            let loader = &mut self.icon_loader;
            let loaded = desktop_icon_in(names, &desktop_search_dirs())
                .and_then(|icon| load_app_icon_exact(loader, &icon, px))
                .or_else(|| names.iter().find_map(|n| load_app_icon_exact(loader, n, px)));
            self.app_icon_cache.insert(key.clone(), loaded);
        }
        self.app_icon_cache.get(&key).cloned().flatten()
    }

    fn open_volume_flyout(&mut self) {
        if self.cfg.autohide {
            self.autohide.reveal("flyout", true, Instant::now());
            self.sync_autohide_window(false);
        }
        let vr = self
            .layout
            .volume
            .or(self.layout.clock)
            .unwrap_or(self.layout.peek);
        let anchor = [
            self.bar_rect[0] + vr[0],
            self.bar_rect[1] + vr[1],
            vr[2],
            vr[3],
        ];
        self.audio.refresh();
        self.refresh_device_batteries(true);
        self.volume_popup.refresh_mixer();
        self.volume_popup
            .set_device_batteries(self.merged_device_batteries());
        self.resolve_stream_icons();
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        self.volume_popup.show(
            &self.conn,
            self.screen_num,
            self.depth,
            &mut self.text_engine,
            self.audio.level,
            self.audio.muted,
            anchor,
            self.cfg.edge,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            ui_style,
        );
    }

    fn open_winx_menu(&mut self, rx: i32, ry: i32) {
        self.dismiss_popups();
        let items = build_winx_menu();
        let light = self.theme_mode == ThemeMode::Light;
        let Some(ref mut eng) = self.text_engine else { return };
        let conn = &self.conn;
        let win = self.win;
        let gc = self.gc;
        let depth = self.depth;
        let surf = &mut self.surface;
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        };
        let chosen = context_menu::show_context_menu_with_expose(
            conn,
            self.screen_num,
            eng,
            &mut self.icon_loader,
            &items,
            rx,
            ry,
            self.scale,
            None,
            Some(light),
            Some(&mut repaint),
        );
        // The menu's own event loop swallowed the bar's LeaveNotify.
        self.clear_stale_hover();
        if let Some(act) = chosen {
            self.dispatch_menu_action(&act, None);
        }
    }

    fn dispatch_menu_action(&mut self, act: &str, task_idx: Option<usize>) {
        match act {
            "search_hidden" => {
                let _ = write_nested_config(&config_path(), "search.mode", json!("hidden"));
                self.reload_config_and_theme();
            }
            "search_icon" => {
                let _ = write_nested_config(&config_path(), "search.mode", json!("icon"));
                self.reload_config_and_theme();
            }
            "search_box" => {
                let _ = write_nested_config(&config_path(), "search.mode", json!("box"));
                self.reload_config_and_theme();
            }
            "toggle_taskview" => {
                let _ = write_nested_config(
                    &config_path(),
                    "taskview.shown",
                    json!(!self.cfg.taskview_shown),
                );
                self.reload_config_and_theme();
            }
            "toggle_locked" => {
                let _ = write_nested_config(&config_path(), "locked", json!(!self.cfg.locked));
                self.reload_config_and_theme();
            }
            "size_small" => {
                let _ = write_nested_config(&config_path(), "size", json!("small"));
                let _ = write_nested_config(&config_path(), "small_buttons", json!(true));
                let _ = write_nested_config(&config_path(), "height", json!("auto"));
                self.reload_config_and_theme();
            }
            "size_normal" => {
                let _ = write_nested_config(&config_path(), "size", json!("normal"));
                let _ = write_nested_config(&config_path(), "small_buttons", json!(false));
                let _ = write_nested_config(&config_path(), "height", json!("auto"));
                self.reload_config_and_theme();
            }
            "size_large" => {
                let _ = write_nested_config(&config_path(), "size", json!("large"));
                let _ = write_nested_config(&config_path(), "small_buttons", json!(false));
                let _ = write_nested_config(&config_path(), "height", json!("auto"));
                self.reload_config_and_theme();
            }
            "style_classic" => {
                let _ = write_nested_config(&config_path(), "style", json!("classic"));
                self.reload_config_and_theme();
            }
            "style_modern" => {
                let _ = write_nested_config(&config_path(), "style", json!("modern"));
                self.reload_config_and_theme();
            }
            "align_left" => {
                let _ = write_nested_config(&config_path(), "alignment", json!("left"));
                self.reload_config_and_theme();
            }
            "align_center" => {
                let _ = write_nested_config(&config_path(), "alignment", json!("center"));
                self.reload_config_and_theme();
            }
            "ind_classic" => {
                let _ = write_nested_config(&config_path(), "tasks.indicator", json!("classic"));
                self.reload_config_and_theme();
            }
            "ind_modern" => {
                let _ = write_nested_config(&config_path(), "tasks.indicator", json!("modern"));
                self.reload_config_and_theme();
            }
            "sys_clock" => {
                let _ = write_nested_config(
                    &config_path(),
                    "system_icons.clock",
                    json!(!self.cfg.show_clock),
                );
                self.reload_config_and_theme();
            }
            "sys_volume" => {
                let _ = write_nested_config(
                    &config_path(),
                    "system_icons.volume",
                    json!(!self.cfg.show_volume),
                );
                self.reload_config_and_theme();
            }
            "sys_network" => {
                let _ = write_nested_config(
                    &config_path(),
                    "system_icons.network",
                    json!(!self.cfg.show_network),
                );
                self.reload_config_and_theme();
            }
            "sys_layout" => {
                let _ = write_nested_config(
                    &config_path(),
                    "system_icons.layout",
                    json!(!self.cfg.show_layout),
                );
                self.reload_config_and_theme();
            }
            "sys_ac" => {
                let _ = write_nested_config(
                    &config_path(),
                    "system_icons.actioncenter",
                    json!(!self.cfg.show_actioncenter),
                );
                self.reload_config_and_theme();
            }
            "sys_battery" => {
                let _ = write_nested_config(
                    &config_path(),
                    "system_icons.battery",
                    json!(!self.cfg.show_battery),
                );
                self.reload_config_and_theme();
            }
            "bat_power_options" => self.spawn_cmd("nfua-power", &[]),
            "bat_settings" => self.spawn_cmd("nfua-settings", &["--page", "batterysaver"]),
            "bat_toggle_percent" => {
                let _ = write_nested_config(
                    &config_path(),
                    "battery.show_percent",
                    json!(!self.cfg.battery_show_percent),
                );
                self.reload_config_and_theme();
            }
            // Clock context menu actions
            "clock_mode_solar" => {
                let next = switched_clock_items(&self.cfg.items, "solarclock");
                let _ = write_nested_config(&config_path(), "items", json!(next));
                self.reload_config_and_theme();
            }
            "clock_mode_system" => {
                let next = switched_clock_items(&self.cfg.items, "clock");
                let _ = write_nested_config(&config_path(), "items", json!(next));
                self.reload_config_and_theme();
            }
            "clock_toggle_seconds" => {
                let _ = write_nested_config(
                    &config_path(),
                    "clock.seconds",
                    json!(!self.cfg.clock_seconds),
                );
                self.reload_config_and_theme();
            }
            "clock_adjust_datetime" => self.spawn_cmd("nfua-settings", &["--page", "dateandtime"]),
            "clock_open_app" => self.spawn_cmd("nfua-clock", &[]),
            "clock_calendars" => self.open_calendars_dialog(),
            "clock_refresh_calendars" => self.calendar.maybe_refresh(true),
            "arrange_cascade" => self.arrange_windows(ArrangeKind::Cascade),
            "arrange_stacked" => self.arrange_windows(ArrangeKind::Stacked),
            "arrange_side" => self.arrange_windows(ArrangeKind::SideBySide),
            "arrange_undo" => self.undo_arrange(),
            "desktop" => self.toggle_show_desktop(),
            "pin" => {
                if let Some(idx) = task_idx {
                    if let Some(id) = self.buttons.get(idx).map(|b| b.id.clone()) {
                        let canon = canonical_pin_id(&id);
                        if !self.cfg.pinned.iter().any(|p| canonical_pin_id(p) == canon) {
                            self.cfg.pinned.push(id);
                            let order: Vec<String> =
                                self.buttons.iter().map(|b| b.id.clone()).collect();
                            self.cfg.pinned = extract_pinned_order(&order, &self.cfg.pinned);
                            self.last_pinned_canon =
                                self.cfg.pinned.iter().map(|s| canonical_pin_id(s)).collect();
                            let _ = write_nested_config(
                                &config_path(),
                                "tasks.pinned",
                                json!(self.cfg.pinned),
                            );
                            self.refresh_windows(false);
                            self.relayout_and_paint();
                        }
                    }
                }
            }
            "unpin" => {
                if let Some(idx) = task_idx {
                    if let Some(id) = self.buttons.get(idx).map(|b| b.id.clone()) {
                        let canon = canonical_pin_id(&id);
                        self.cfg.pinned.retain(|p| canonical_pin_id(p) != canon);
                        self.last_pinned_canon =
                            self.cfg.pinned.iter().map(|s| canonical_pin_id(s)).collect();
                        let _ = write_nested_config(
                            &config_path(),
                            "tasks.pinned",
                            json!(self.cfg.pinned),
                        );
                        self.refresh_windows(false);
                        self.relayout_and_paint();
                    }
                }
            }
            "new_window" => {
                if let Some(idx) = task_idx {
                    if let Some(id) = self.buttons.get(idx).map(|b| b.id.clone()) {
                        self.launch_app_id(&id);
                    }
                }
            }
            "close_win" => {
                if let Some(idx) = task_idx {
                    if let Some(btn) = self.buttons.get(idx) {
                        for tw in &btn.windows {
                            self.close_window(tw.win);
                        }
                    }
                }
            }
            "end_task" => {
                if !is_dryrun() {
                    if let Some(idx) = task_idx {
                        if let Some(btn) = self.buttons.get(idx).cloned() {
                            let mut pids: Vec<u32> = Vec::new();
                            for tw in &btn.windows {
                                if tw.pid > 1 && wall::is_protected_pid(tw.pid) {
                                    continue;
                                }
                                let _ = self.conn.kill_client(tw.win);
                                if tw.pid > 1 && !pids.contains(&tw.pid) {
                                    pids.push(tw.pid);
                                }
                            }
                            let _ = self.conn.flush();
                            for pid in pids {
                                unsafe {
                                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                                }
                                let _ = std::thread::spawn(move || {
                                    std::thread::sleep(Duration::from_millis(350));
                                    if !wall::is_protected_pid(pid)
                                        && wall::read_stat(pid).is_some()
                                    {
                                        unsafe {
                                            libc::kill(pid as libc::pid_t, libc::SIGKILL);
                                        }
                                    }
                                });
                            }
                            self.refresh_windows(false);
                            self.relayout_and_paint();
                        }
                    }
                }
            }
            "bring_back" => {
                if let Some(idx) = task_idx {
                    if let Some(we) = self.buttons.get(idx).and_then(|b| b.wall_entry.clone()) {
                        let res = self.bring_wall_entry_back(we.xid, we.pid);
                        self.last_wall_action = Some(res);
                    }
                }
            }
            "force_close" => {
                if let Some(idx) = task_idx {
                    if let Some(xid) = self
                        .buttons
                        .get(idx)
                        .and_then(|b| b.wall_entry.as_ref().map(|w| w.xid))
                    {
                        if let Some(we) = self.wall_entries.get_mut(&xid) {
                            let res = wall::force_close_entry(we);
                            self.last_wall_action = Some(res);
                        }
                        self.refresh_windows(false);
                        self.relayout_and_paint();
                    }
                }
            }
            // Win+X & System App Launchers
            "apps_features" => self.spawn_cmd("nfua-programs", &[]),
            "power_options" => self.spawn_cmd("nfua-power", &[]),
            "event_viewer" => self.spawn_cmd("nfua-eventviewer", &[]),
            "system" => self.spawn_cmd("nfua-settings", &["--system"]),
            "device_mgr" => self.spawn_cmd("nfua-devmgr", &[]),
            "network_conn" => self.spawn_cmd("nfua-network", &[]),
            "disk_mgmt" => self.spawn_cmd("nfua-diskmgmt", &[]),
            "comp_mgmt" => self.spawn_cmd("nfua-compmgmt", &[]),
            "terminal" => self.spawn_cmd("nfua-terminal", &[]),
            "terminal_admin" => self.spawn_cmd(
                "xfce4-terminal",
                &["--title", "Terminal (Admin)", "-x", "sudo", "-i"],
            ),
            "task_mgr" => self.spawn_cmd("nfua-taskmgr", &["--show"]),
            "settings" => self.spawn_cmd("nfua-settings", &[]),
            "start_settings" => self.spawn_cmd("nfua-settings", &["--page", "start"]),
            "taskbar_settings" => self.spawn_cmd("nfua-settings", &["--page", "taskbar"]),
            "tray_settings" => {
                if command_on_path("nfua-tray") {
                    self.spawn_cmd("nfua-tray", &[]);
                } else {
                    self.spawn_cmd("nfua-settings", &["--page", "taskbar"]);
                }
            }
            "explorer" => self.launch_app_id("nfua-explorer"),
            "search" => self.spawn_cmd("nfua-search", &[]),
            "run" => self.spawn_cmd("nfua-run", &[]),
            "sign_out" => self.leave_session(Leave::Logout),
            "lock" => self.spawn_cmd("nfua-lockscreen", &["--lock"]),
            "restart" => self.leave_session(Leave::Reboot),
            "shutdown" => self.leave_session(Leave::Poweroff),
            // Volume menu
            "vol_mixer" => {
                self.dismiss_popups();
                self.open_volume_flyout();
                self.paint();
            }
            "vol_playback" => self.spawn_cmd("nfua-sound", &["--tab", "playback"]),
            "vol_settings" => self.spawn_cmd("nfua-settings", &["--page", "sound"]),
            "vol_sounds" => self.spawn_cmd("nfua-sound", &["--tab", "sounds"]),
            "vol_recording" => self.spawn_cmd("nfua-sound", &["--tab", "recording"]),
            "vol_mute" => {
                self.audio.toggle_mute();
                self.paint();
            }
            other => {
                if let Some(idx_s) = other.strip_prefix("jump_action:") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        if let Some(act) = self.last_jump_actions.get(idx).cloned() {
                            if let Some((prog, args)) = parse_desktop_exec(&act.exec) {
                                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                                self.spawn_cmd(&prog, &refs);
                            }
                        }
                    }
                } else if let Some(idx_s) = other.strip_prefix("jump_recent:") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        if let Some(rf) = self.last_jump_recent.get(idx).cloned() {
                            let app_id = self.last_jump_app_id.clone();
                            let (prog, mut args) = resolve_app_command(&app_id);
                            args.push(rf.path);
                            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                            self.spawn_cmd(&prog, &refs);
                        }
                    }
                }
            }
        }
    }

    fn sni_menu_info(&self, bus: &str, path: &str) -> (Option<String>, bool) {
        self.sni_items
            .iter()
            .find(|it| it.bus == bus && it.path == path)
            .map(|it| (it.menu_path.clone(), it.item_is_menu))
            .unwrap_or((None, false))
    }

    fn show_sni_dbus_menu(&mut self, bus: &str, menu_path: &str, rx: i32, ry: i32) -> bool {
        let Ok(raw_items) = fetch_dbus_menu(bus, menu_path) else {
            return false;
        };
        let items = dbus_menu_to_items(&raw_items);
        if items.is_empty() {
            return false;
        }
        let light = self.theme_mode == ThemeMode::Light;
        let Some(ref mut eng) = self.text_engine else {
            return false;
        };
        let conn = &self.conn;
        let win = self.win;
        let gc = self.gc;
        let depth = self.depth;
        let surf = &mut self.surface;
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        };
        let chosen = context_menu::show_context_menu_with_expose(
            conn,
            self.screen_num,
            eng,
            &mut self.icon_loader,
            &items,
            rx,
            ry,
            self.scale,
            None,
            Some(light),
            Some(&mut repaint),
        );
        // The menu's own event loop swallowed the bar's LeaveNotify.
        self.clear_stale_hover();
        if let Some(act) = chosen {
            if let Some(id_str) = act.strip_prefix("dbusmenu:") {
                if let Ok(id) = id_str.parse::<i32>() {
                    self.sni.activate_dbus_menu_item(bus, menu_path, id);
                }
            }
        }
        true
    }

    fn open_sni_context_menu(
        &mut self,
        bus: &str,
        path: &str,
        menu_path: Option<&str>,
        rx: i32,
        ry: i32,
    ) {
        self.dismiss_popups();
        let _ = self.conn.flush();
        if let Some(mp) = menu_path {
            if self.show_sni_dbus_menu(bus, mp, rx, ry) {
                return;
            }
        }
        self.sni.send_command(SniCommand::ContextMenu {
            bus: bus.to_string(),
            path: path.to_string(),
            x: rx,
            y: ry,
        });
    }

    fn handle_sni_left_click(
        &mut self,
        bus: &str,
        path: &str,
        menu_path: Option<&str>,
        item_is_menu: bool,
        rx: i32,
        ry: i32,
    ) {
        self.dismiss_popups();
        let _ = self.conn.flush();
        let is_ayatana = path.starts_with("/org/ayatana/");
        if let Some(mp) = menu_path {
            if item_is_menu || is_ayatana {
                if self.show_sni_dbus_menu(bus, mp, rx, ry) {
                    return;
                }
            } else {
                match try_sni_activate(bus, path, rx, ry) {
                    ActivateResult::Ok | ActivateResult::TimedOut => return,
                    ActivateResult::Unsupported(_) => {
                        let _ = self.show_sni_dbus_menu(bus, mp, rx, ry);
                        return;
                    }
                }
            }
        }
        self.sni.send_command(SniCommand::Activate {
            bus: bus.to_string(),
            path: path.to_string(),
            x: rx,
            y: ry,
        });
    }

    fn handle_right_click(&mut self, mx: i32, my: i32, rx: i32, ry: i32) {
        if self.task_drag.as_ref().is_some_and(|d| d.active) {
            return;
        }
        self.dismiss_popups();
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];

        if hit(self.layout.start) {
            let anchor_y = if self.cfg.edge == BarEdge::Bottom {
                (self.bar_rect[1] - 4).max(2)
            } else {
                ry
            };
            self.open_winx_menu(self.bar_rect[0] + self.layout.start[0], anchor_y);
            return;
        }

        // Right-click on SNI tray icon -> native com.canonical.dbusmenu (fallback: ContextMenu)
        let hit_tray = self
            .bar_tray_items
            .iter()
            .zip(self.layout.tray_icon_rects.iter())
            .find(|(_, rect)| hit(**rect))
            .map(|(item, _)| (item.bus.clone(), item.path.clone(), item.menu_path.clone()));
        if let Some((bus, path, menu_path)) = hit_tray {
            self.open_sni_context_menu(&bus, &path, menu_path.as_deref(), rx, ry);
            return;
        }

        if let Some(dr) = self.layout.drives {
            if hit(dr) {
                self.open_drives_flyout();
                self.paint();
                return;
            }
        }

        let undo_lbl = self.last_arrange.as_ref().map(|a| a.kind.undo_label());
        let (items, task_idx) = if let Some(idx) =
            self.layout.task_rects.iter().position(|r| hit(*r))
        {
            if let Some(btn) = self.buttons.get(idx).cloned() {
                let jinfo = load_desktop_jump_info(&btn.id);
                let recent = recent_files_for_app(&btn.id, &jinfo, 6);
                let menu_items = build_task_button_menu_with_jump(&btn, &jinfo.actions, &recent);
                self.last_jump_actions = jinfo.actions;
                self.last_jump_recent = recent;
                self.last_jump_app_id = btn.id;
                (menu_items, Some(idx))
            } else {
                return;
            }
        } else if self.layout.clock.map(hit).unwrap_or(false) {
            (
                build_clock_menu(&self.cfg, self.is_showing_desktop(), self.battery.is_some()),
                None,
            )
        } else if self.layout.battery.map(hit).unwrap_or(false) {
            (build_battery_menu(&self.cfg), None)
        } else if self.layout.volume.map(hit).unwrap_or(false) {
            (build_volume_menu(self.audio.muted), None)
        } else if self.layout.chevron.map(hit).unwrap_or(false) {
            (
                vec![MenuItem::action(
                    "tray_settings",
                    "Customize notification area icons...",
                )],
                None,
            )
        } else {
            (
                build_taskbar_empty_menu_with_undo(
                    &self.cfg,
                    self.is_showing_desktop(),
                    self.battery.is_some(),
                    undo_lbl,
                ),
                None,
            )
        };

        let light = self.theme_mode == ThemeMode::Light;
        let Some(ref mut eng) = self.text_engine else { return };
        let conn = &self.conn;
        let win = self.win;
        let gc = self.gc;
        let depth = self.depth;
        let surf = &mut self.surface;
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        };
        let chosen = context_menu::show_context_menu_with_expose(
            conn,
            self.screen_num,
            eng,
            &mut self.icon_loader,
            &items,
            rx,
            ry,
            self.scale,
            None,
            Some(light),
            Some(&mut repaint),
        );
        // The menu's own event loop swallowed the bar's LeaveNotify.
        self.clear_stale_hover();
        if let Some(act) = chosen {
            self.dispatch_menu_action(&act, task_idx);
        }
    }

    fn is_on_inner_resize_edge(&self, mx: i32, my: i32) -> bool {
        if self.cfg.locked {
            return false;
        }
        let handle = (6.0 * self.scale).round().max(6.0) as i32;
        match self.cfg.edge {
            BarEdge::Bottom => my >= 0 && my < handle,
            BarEdge::Top => my >= self.bar_rect[3] - handle && my < self.bar_rect[3],
            BarEdge::Left => mx >= self.bar_rect[2] - handle && mx < self.bar_rect[2],
            BarEdge::Right => mx >= 0 && mx < handle,
        }
    }

    fn handle_click(&mut self, mx: i32, my: i32, rx: i32, ry: i32, button: u8) {
        self.tooltip_popup.hide(&self.conn);
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];

        // 1. Unlocked inner-edge drag-resize (highest priority on inner 4px border!)
        if button == 1 && self.is_on_inner_resize_edge(mx, my) {
            self.dismiss_popups();
            self.bar_drag = Some(BarDragState {
                kind: BarDragKind::Resize,
                start_root: (rx, ry),
                from_edge: self.cfg.edge,
                from_rows: self.cfg.rows,
                from_vwidth: self.cfg.vertical_width,
                active: true,
                live_edge: self.cfg.edge,
                live_rows: self.cfg.rows,
                live_vwidth: self.cfg.vertical_width,
            });
            return;
        }

        if hit(self.layout.start) && button == 1 {
            self.dismiss_popups();
            self.spawn_cmd("nfua-startmenu", &[]);
            return;
        }
        if let Some(sr) = self.layout.search {
            if hit(sr) && button == 1 {
                self.dismiss_popups();
                if self.cfg.search_mode == SearchMode::Box
                    && !self.cfg.edge.is_vertical()
                    && sr[2] > sr[3]
                {
                    let [px, py, pw, ph] = self.search_pill_root_rect(sr);
                    let arg = format!("{px},{py},{pw},{ph}");
                    self.open_search_pill(&arg);
                } else {
                    self.spawn_cmd("nfua-search", &[]);
                }
                return;
            }
        }
        if let Some(tr) = self.layout.taskview {
            if hit(tr) && button == 1 {
                self.dismiss_popups();
                self.spawn_cmd("nfua-alttab", &["--taskview"]);
                return;
            }
        }
        if let Some(cr) = self.layout.chevron {
            if hit(cr) && button == 1 {
                if self.overflow_popup.visible() {
                    self.flyout_restore_focus = true; // its own icon toggled it shut
                    self.overflow_popup.hide(&self.conn);
                } else {
                    self.preview_popup.hide(&self.conn);
                    self.clock_popup.hide(&self.conn);
                    self.volume_popup.hide(&self.conn);
                    self.open_overflow_popup(false);
                }
                self.paint();
                return;
            }
        }

        // Tray icon press: button 1 initiates potential drag-to-hide/reorder (commits click on release!)
        let hit_tray = self
            .bar_tray_items
            .iter()
            .zip(self.layout.tray_icon_rects.iter())
            .find(|(_, rect)| hit(**rect))
            .map(|(item, _)| (item.id.clone(), item.bus.clone(), item.path.clone()));
        if let Some((id, bus, path)) = hit_tray {
            if button == 1 {
                self.tray_drag = Some(TrayDragState {
                    id,
                    bus,
                    path,
                    from_bar: true,
                    start_root: (rx, ry),
                    active: false,
                    over_overflow: false,
                    drop_bar_idx: None,
                    drop_overflow_idx: None,
                });
                return;
            } else if button == 2 {
                self.dismiss_popups();
                self.sni
                    .send_command(SniCommand::SecondaryActivate { bus, path, x: rx, y: ry });
                return;
            }
        }

        if let Some(dr) = self.layout.drives {
            if hit(dr) && button == 1 {
                if self.drives_popup.visible() {
                    self.flyout_restore_focus = true; // its own icon toggled it shut
                    self.drives_popup.hide(&self.conn);
                } else {
                    self.dismiss_popups();
                    self.open_drives_flyout();
                }
                self.paint();
                return;
            }
        }

        if let Some(br) = self.layout.battery {
            if hit(br) && button == 1 {
                if self.battery_popup.visible() {
                    self.flyout_restore_focus = true; // its own icon toggled it shut
                    self.battery_popup.hide(&self.conn);
                } else {
                    self.dismiss_popups();
                    self.open_battery_flyout();
                }
                self.paint();
                return;
            }
        }
        if let Some(nr) = self.layout.network {
            if hit(nr) && button == 1 {
                self.dismiss_popups();
                if command_on_path("nfua-network-agent") {
                    self.spawn_cmd("nfua-network-agent", &["--toggle"]);
                } else {
                    self.spawn_cmd("nfua-network", &[]);
                }
                return;
            }
        }
        if let Some(vr) = self.layout.volume {
            if hit(vr) {
                if button == 2 {
                    self.dismiss_popups();
                    self.audio.toggle_mute();
                    self.paint();
                } else if button == 1 {
                    if self.volume_popup.visible() {
                        self.flyout_restore_focus = true; // its own icon toggled it shut
                        self.volume_popup.hide(&self.conn);
                    } else {
                        self.dismiss_popups();
                        self.open_volume_flyout();
                    }
                    self.paint();
                }
                return;
            }
        }
        if let Some(lr) = self.layout.layout_ind {
            if hit(lr) && (button == 1 || button == 2) {
                self.dismiss_popups();
                self.cycle_layout(1);
                return;
            }
        }
        if let Some(cr) = self.layout.clock {
            if hit(cr) && button == 1 {
                if self.clock_popup.visible() {
                    self.flyout_restore_focus = true; // its own icon toggled it shut
                    self.clock_popup.hide(&self.conn);
                } else {
                    self.dismiss_popups();
                    self.open_clock_flyout();
                }
                self.paint();
                return;
            }
        }
        if let Some(ar) = self.layout.actioncenter {
            if hit(ar) && button == 1 {
                self.dismiss_popups();
                self.sni.send_command(SniCommand::ToggleActionCenter);
                self.spawn_cmd("nfua-actioncenter", &[]);
                return;
            }
        }
        if hit(self.layout.peek) && button == 1 {
            self.dismiss_popups();
            self.toggle_show_desktop();
            return;
        }

        let rects = self.layout.task_rects.clone();
        for (idx, rect) in rects.iter().enumerate() {
            if hit(*rect) {
                let Some(btn) = self.buttons.get(idx).cloned() else { return };
                if button == 2 {
                    self.dismiss_popups();
                    self.launch_app_id(&btn.id);
                    return;
                }
                if button != 1 {
                    return;
                }
                // Record drag candidate on press; a plain click without crossing the drag
                // threshold activates/minimizes/launches normally on ButtonRelease.
                self.hover_since = None;
                // A task button never shares the screen with an open clock / volume / tray
                // flyout (the preview list would stack on top of it).
                self.hide_click_flyouts();
                if self.preview_popup.visible() && self.preview_popup.group_id != btn.id {
                    self.preview_popup.hide(&self.conn);
                }
                let origin_order: Vec<String> =
                    self.buttons.iter().map(|b| b.id.clone()).collect();
                self.task_drag = Some(TaskDragState {
                    id: btn.id,
                    origin_idx: idx,
                    origin_order,
                    current_idx: idx,
                    start_root: (rx, ry),
                    cur_root: (rx, ry),
                    grab_offset: (mx - rect[0], my - rect[1]),
                    visual_pos: (rect[0], rect[1]),
                    active: false,
                    pulled_off: false,
                });
                return;
            }
        }

        // Empty bar area: if unlocked and button 1 -> begin 4-edge drag-move!
        self.dismiss_popups();
        if button == 1 && !self.cfg.locked {
            self.bar_drag = Some(BarDragState {
                kind: BarDragKind::Move,
                start_root: (rx, ry),
                from_edge: self.cfg.edge,
                from_rows: self.cfg.rows,
                from_vwidth: self.cfg.vertical_width,
                active: false,
                live_edge: self.cfg.edge,
                live_rows: self.cfg.rows,
                live_vwidth: self.cfg.vertical_width,
            });
        }
    }

    fn handle_bar_drag_motion(&mut self, rx: i32, ry: i32) {
        let Some(ref mut d) = self.bar_drag else {
            return;
        };
        let threshold = (8.0 * self.scale).round() as i32;
        if !d.active {
            if (rx - d.start_root.0).abs() + (ry - d.start_root.1).abs() < threshold {
                return;
            }
            d.active = true;
        }
        let mon = self.mon_rect;
        match d.kind {
            BarDragKind::Move => {
                let edge = nearest_edge(rx, ry, mon);
                if edge != d.live_edge {
                    d.live_edge = edge;
                    self.cfg.edge = edge;
                    self.cfg.rows = if edge.is_vertical() { 1 } else { d.from_rows };
                    self.relocate_bar_window(false);
                    self.relayout_and_paint();
                }
            }
            BarDragKind::Resize => {
                let [mx, my, mw, mh] = mon;
                let dist_px = match d.from_edge {
                    BarEdge::Bottom => my + mh - ry,
                    BarEdge::Top => ry - my,
                    BarEdge::Left => rx - mx,
                    BarEdge::Right => mx + mw - rx,
                };
                let dist_lpx = (dist_px as f32 / self.scale).round() as i32;
                if d.from_edge.is_vertical() {
                    let max_w = ((mw as f32 / self.scale / 2.0) as i32).clamp(60, 960);
                    let vw = dist_lpx.clamp(60, max_w);
                    if vw != d.live_vwidth {
                        d.live_vwidth = vw;
                        self.cfg.vertical_width = vw;
                        self.relocate_bar_window(false);
                        self.relayout_and_paint();
                    }
                } else {
                    let row_h = self.cfg.height_logical.max(24);
                    let max_r = ((mh as f32 / self.scale / 2.0) as i32 / row_h).clamp(1, 4);
                    let rows = ((dist_lpx as f32 / row_h as f32).round() as i32).clamp(1, max_r);
                    if rows != d.live_rows {
                        d.live_rows = rows;
                        self.cfg.rows = rows;
                        self.relocate_bar_window(false);
                        self.relayout_and_paint();
                    }
                }
            }
        }
    }

    fn finish_bar_drag(&mut self, keep: bool) {
        let Some(d) = self.bar_drag.take() else {
            return;
        };
        if !d.active {
            return;
        }
        if keep {
            match d.kind {
                BarDragKind::Move if d.live_edge != d.from_edge => {
                    let _ = write_nested_config(
                        &config_path(),
                        "edge",
                        json!(d.live_edge.as_str()),
                    );
                    self.reload_config_and_theme();
                    return;
                }
                BarDragKind::Resize => {
                    if d.from_edge.is_vertical() && d.live_vwidth != d.from_vwidth {
                        let _ = write_nested_config(
                            &config_path(),
                            "vertical_width",
                            json!(d.live_vwidth),
                        );
                        self.reload_config_and_theme();
                        return;
                    } else if !d.from_edge.is_vertical() && d.live_rows != d.from_rows {
                        let _ = write_nested_config(&config_path(), "rows", json!(d.live_rows));
                        self.reload_config_and_theme();
                        return;
                    }
                }
                _ => {}
            }
        }
        // Cancel / unchanged: restore original edge/size
        self.cfg.edge = d.from_edge;
        self.cfg.rows = d.from_rows;
        self.cfg.vertical_width = d.from_vwidth;
        self.relocate_bar_window(true);
        self.relayout_and_paint();
        self.write_geometry_atomic();
    }

    fn compute_tray_bar_insert_idx(&self, rx: i32, ry: i32) -> usize {
        tray_drop_gap(
            &self.layout.tray_icon_rects,
            rx - self.bar_rect[0],
            ry - self.bar_rect[1],
            self.cfg.edge.is_vertical(),
        )
    }

    fn handle_tray_drag_motion(&mut self, rx: i32, ry: i32) {
        let threshold = (6.0 * self.scale).round() as i32;
        let just_activated = if let Some(ref mut td) = self.tray_drag {
            if !td.active {
                if (rx - td.start_root.0).abs() + (ry - td.start_root.1).abs() < threshold {
                    return;
                }
                td.active = true;
                true
            } else {
                false
            }
        } else {
            return;
        };

        if just_activated {
            // Hide tooltip immediately so it never covers the overflow popup during drag!
            self.tooltip_popup.hide(&self.conn);
            self.hover_since = None;
            // Show ^ chevron immediately even when 0 icons are hidden so user can drop onto it!
            self.relayout_only();
            let (drag_id, from_bar) = match self.tray_drag.as_ref() {
                Some(td) => (td.id.clone(), td.from_bar),
                None => return,
            };
            self.overflow_popup.dragging_id = Some(drag_id.clone());
            self.overflow_popup.show_extra_drop_slot = from_bar;
            self.open_overflow_popup(true);
            let ghost_ico = self
                .sni_items
                .iter()
                .find(|it| it.id == drag_id)
                .cloned()
                .and_then(|it| self.resolve_sni_icon(&it, (18.0 * self.scale).round().max(16.0) as u32));
            let pal = self.current_palette();
            self.tray_ghost.show(
                &self.conn,
                self.screen_num,
                self.depth,
                ghost_ico.as_ref(),
                rx,
                ry,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                self.ui_style,
            );
        } else {
            self.tray_ghost
                .move_to(&self.conn, self.screen_num, rx, ry, self.scale);
        }

        let lx = rx - self.bar_rect[0];
        let ly = ry - self.bar_rect[1];
        let in_bar = lx >= 0 && lx < self.bar_rect[2] && ly >= 0 && ly < self.bar_rect[3];
        let over_chevron = in_bar
            && self
                .layout
                .chevron
                .map(|r| lx >= r[0] && lx < r[0] + r[2] && ly >= r[1] && ly < r[1] + r[3])
                .unwrap_or(false);
        let over_left_of_tray = in_bar
            && !self.cfg.edge.is_vertical()
            && lx < self.layout.tray[0] + (12.0 * self.scale).round() as i32
            && lx > self.layout.tray[0] - (48.0 * self.scale).round() as i32;
        let over_ov_win = self.overflow_popup.contains_root(rx, ry);
        let over_overflow = over_chevron || over_ov_win || over_left_of_tray;
        let drop_ov_idx = self.overflow_popup.hit_slot_index_root(rx, ry);
        let drop_bar_idx = if in_bar && !over_overflow {
            Some(self.compute_tray_bar_insert_idx(rx, ry))
        } else {
            None
        };

        let mut changed = just_activated;
        if let Some(ref mut td) = self.tray_drag {
            if td.over_overflow != over_overflow
                || td.drop_bar_idx != drop_bar_idx
                || td.drop_overflow_idx != drop_ov_idx
            {
                td.over_overflow = over_overflow;
                td.drop_bar_idx = drop_bar_idx;
                td.drop_overflow_idx = drop_ov_idx;
                changed = true;
            }
        }
        if changed {
            if self.overflow_popup.visible() {
                let pal = self.current_palette();
                self.overflow_popup.drop_highlight = over_overflow;
                self.overflow_popup.drop_slot_idx = drop_ov_idx;
                self.overflow_popup.paint(
                    &self.conn,
                    self.depth,
                    &mut self.text_engine,
                    self.scale,
                    self.theme_mode,
                    pal.flyout_bg,
                    pal.effective_accent,
                    self.ui_style,
                );
            }
            self.paint();
        }
    }

    fn finish_tray_drag(&mut self, keep: bool, rx: i32, ry: i32) {
        self.tray_ghost.hide(&self.conn);
        let Some(td) = self.tray_drag.take() else {
            return;
        };
        self.overflow_popup.dragging_id = None;
        self.overflow_popup.drop_highlight = false;
        self.overflow_popup.show_extra_drop_slot = false;
        self.overflow_popup.drop_slot_idx = None;

        if !td.active {
            // Normal click (< 6 px drag) -> activate SNI icon (or open native dbusmenu)!
            let (menu_path, item_is_menu) = self.sni_menu_info(&td.bus, &td.path);
            self.handle_sni_left_click(
                &td.bus,
                &td.path,
                menu_path.as_deref(),
                item_is_menu,
                rx,
                ry,
            );
            return;
        }

        if keep && !tray_drop_is_cancel(td.over_overflow, td.drop_bar_idx) {
            let all_ids: Vec<String> = self.sni_items.iter().map(|i| i.id.clone()).collect();
            let bar_ids: Vec<String> = self.bar_tray_items.iter().map(|i| i.id.clone()).collect();
            let ov_ids: Vec<String> = self
                .overflow_tray_items
                .iter()
                .map(|i| i.id.clone())
                .collect();
            let target_shown = !td.over_overflow;
            let target_idx = if target_shown {
                let own = bar_ids.iter().position(|id| *id == td.id);
                td.drop_bar_idx.map(|gap| tray_landing_index(gap, own))
            } else {
                td.drop_overflow_idx
            };
            apply_tray_move(
                &all_ids,
                &bar_ids,
                &ov_ids,
                &mut self.cfg.tray_shown,
                &mut self.cfg.tray_order,
                &td.id,
                target_shown,
                target_idx,
            );
            if let Some(ref shown) = self.cfg.tray_shown {
                let _ = write_nested_config(&config_path(), "tray.shown", json!(shown));
            }
            let _ = write_nested_config(&config_path(), "tray.order", json!(self.cfg.tray_order));
            self.sync_sni();
        }

        // Lay the bar out first: the moved icon shifts the chevron, and the overflow panel must
        // anchor to where the chevron is now, not where it was during the drag.
        self.relayout_and_paint();
        if self.overflow_tray_items.is_empty() || !td.over_overflow {
            self.overflow_popup.hide(&self.conn);
        } else {
            self.open_overflow_popup(false);
        }
        self.write_geometry_atomic();
    }

    fn activate_task_button(&mut self, idx: usize) {
        let Some(btn) = self.buttons.get(idx).cloned() else {
            return;
        };
        if let Some(we) = btn.wall_entry {
            if btn.windows.is_empty() {
                let res = self.bring_wall_entry_back(we.xid, we.pid);
                self.last_wall_action = Some(res);
                return;
            }
        }
        if btn.windows.is_empty() {
            self.dismiss_popups();
            self.launch_app_id(&btn.id);
        } else if btn.windows.len() == 1 {
            self.preview_popup.hide(&self.conn);
            let tw = &btn.windows[0];
            // Decide from the LIVE EWMH state: the cached `tw.active` is only refreshed after the
            // whole X event batch, so a quick 2nd click (< ~1 s after activating) that lands in
            // the same batch as the `_NET_ACTIVE_WINDOW` change would read it stale and
            // re-activate instead of minimizing.
            let live_active = self.query_active_window();
            let live_minimized = live_active.map(|_| self.read_window_states(tw.win).2);
            match single_window_click_action(tw, live_active, live_minimized) {
                TaskClickAction::Minimize => self.minimize_window(tw.win),
                TaskClickAction::Activate => self.activate_window(tw.win),
            }
        } else if self.preview_popup.visible() && self.preview_popup.group_id == btn.id {
            self.preview_popup.hide(&self.conn);
        } else {
            self.show_preview_for_task(idx);
        }
    }

    fn handle_task_drag_motion(&mut self, rx: i32, ry: i32) {
        let vert = self.cfg.edge.is_vertical();
        let multi_row = !vert && self.cfg.rows > 1;
        let threshold = (self.cfg.drag_threshold as f32 * self.scale)
            .round()
            .max(1.0) as i32;

        let just_activated = if let Some(ref mut td) = self.task_drag {
            td.cur_root = (rx, ry);
            if !td.active {
                if !drag_threshold_exceeded(td.start_root, (rx, ry), threshold, vert, multi_row) {
                    return;
                }
                td.active = true;
                true
            } else {
                false
            }
        } else {
            return;
        };

        if just_activated {
            self.tooltip_popup.hide(&self.conn);
            self.preview_popup.hide(&self.conn);
            self.hover_since = None;
            self.hover_task = None;
        }

        let lx = rx - self.bar_rect[0];
        let ly = ry - self.bar_rect[1];
        let cancel_dist = (120.0 * self.scale).round().max(60.0) as i32;
        let pulled_off = is_pulled_off_bar(
            (lx, ly),
            (self.bar_rect[2], self.bar_rect[3]),
            vert,
            cancel_dist,
        );

        if pulled_off {
            let need_restore = self
                .task_drag
                .as_ref()
                .is_some_and(|td| !td.pulled_off || just_activated);
            if need_restore {
                let (origin_order, drag_id, origin_idx) = match self.task_drag.as_ref() {
                    Some(td) => (td.origin_order.clone(), td.id.clone(), td.origin_idx),
                    None => return,
                };
                apply_order_by_id(&mut self.buttons, &origin_order, |b| b.id.as_str());
                self.task_order = self.buttons.iter().map(|b| b.id.clone()).collect();
                let restored_idx = self
                    .buttons
                    .iter()
                    .position(|b| b.id == drag_id)
                    .unwrap_or(origin_idx);
                if let Some(ref mut td) = self.task_drag {
                    td.pulled_off = true;
                    td.current_idx = restored_idx;
                }
                self.paint();
            }
            return;
        }

        let visible_n = self.layout.task_rects.len().min(self.buttons.len());
        let (grab_offset, cur_idx, prev_pos, was_pulled_off) = match self.task_drag.as_ref() {
            Some(td) => (td.grab_offset, td.current_idx, td.visual_pos, td.pulled_off),
            None => return,
        };

        let Some((target_idx, vis_pos)) = compute_drag_slot_and_pos(
            &self.layout.task_rects[..visible_n],
            (lx, ly),
            grab_offset,
            vert,
            multi_row,
        ) else {
            return;
        };

        let swapped = if target_idx != cur_idx && cur_idx < visible_n && target_idx < visible_n {
            reorder_vec(&mut self.buttons, cur_idx, target_idx)
        } else {
            false
        };
        if swapped {
            self.task_order = self.buttons.iter().map(|b| b.id.clone()).collect();
        }
        if let Some(ref mut td) = self.task_drag {
            td.pulled_off = false;
            td.visual_pos = vis_pos;
            if swapped {
                td.current_idx = target_idx;
            }
        }
        if swapped || vis_pos != prev_pos || was_pulled_off || just_activated {
            self.paint();
        }
    }

    fn finish_task_drag(&mut self, keep: bool, rx: i32, ry: i32) {
        let Some(td) = self.task_drag.take() else {
            return;
        };

        if !td.active {
            // Plain click (< drag_threshold): activate only if released on the button and not cancelled.
            if keep {
                let lx = rx - self.bar_rect[0];
                let ly = ry - self.bar_rect[1];
                if let Some(cur_idx) = self.buttons.iter().position(|b| b.id == td.id) {
                    if let Some(&r) = self.layout.task_rects.get(cur_idx) {
                        if lx >= r[0] && lx < r[0] + r[2] && ly >= r[1] && ly < r[1] + r[3] {
                            self.activate_task_button(cur_idx);
                        }
                    }
                }
            }
            return;
        }

        if !keep || td.pulled_off {
            // Cancelled (Escape, lockscreen, ReleaseGrabs, or released far off taskbar).
            apply_order_by_id(&mut self.buttons, &td.origin_order, |b| b.id.as_str());
            self.task_order = self.buttons.iter().map(|b| b.id.clone()).collect();
            self.relayout_and_paint();
            self.write_geometry_atomic();
            return;
        }

        // Completed drag: settle order (no accidental click/minimize/launch!) and persist pinned order.
        self.task_order = self.buttons.iter().map(|b| b.id.clone()).collect();
        let new_pinned = extract_pinned_order(&self.task_order, &self.cfg.pinned);
        if new_pinned != self.cfg.pinned {
            self.cfg.pinned = new_pinned;
            self.last_pinned_canon = self
                .cfg
                .pinned
                .iter()
                .map(|s| canonical_pin_id(s))
                .collect();
            let _ = write_nested_config(&config_path(), "tasks.pinned", json!(self.cfg.pinned));
        }
        self.relayout_and_paint();
        self.write_geometry_atomic();
    }

    fn cycle_layout(&mut self, delta: isize) {
        let n = self.xkb_layouts.len().max(1) as isize;
        let next = ((self.xkb_group as isize + delta).rem_euclid(n)) as usize;
        self.xkb_group = next;
        if let Some(ref xkb) = self.xkb {
            xkb.set_group(next);
        }
        self.paint();
    }

    fn handle_wheel(&mut self, mx: i32, my: i32, step_sign: i32, vertical: bool) {
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        if self.layout.volume.map(hit).unwrap_or(false) {
            self.audio.step(step_sign * self.cfg.volume_step);
            self.paint();
            if self.volume_popup.visible() {
                let pal = self.current_palette();
                self.volume_popup.paint(
                    &self.conn,
                    self.depth,
                    &mut self.text_engine,
                    self.audio.level,
                    self.audio.muted,
                    self.scale,
                    self.theme_mode,
                    pal.flyout_bg,
                    pal.effective_accent,
                    self.ui_style,
                );
            }
            return;
        }
        if self.layout.layout_ind.map(hit).unwrap_or(false) {
            self.cycle_layout(if step_sign > 0 { -1 } else { 1 });
            return;
        }
        for (item, rect) in self
            .bar_tray_items
            .iter()
            .zip(self.layout.tray_icon_rects.iter())
        {
            if hit(*rect) {
                self.sni.send_command(SniCommand::Scroll {
                    bus: item.bus.clone(),
                    path: item.path.clone(),
                    delta: if step_sign > 0 { -120 } else { 120 },
                    vertical,
                });
                return;
            }
        }
        let live_wins: Vec<Window> = self
            .buttons
            .iter()
            .flat_map(|b| b.windows.iter().map(|w| w.win))
            .collect();
        if !live_wins.is_empty() && hit(self.layout.tasks_area) {
            let cur_pos = self
                .buttons
                .iter()
                .flat_map(|b| b.windows.iter())
                .position(|w| w.active)
                .unwrap_or(0) as isize;
            let n = live_wins.len() as isize;
            let next = ((cur_pos + if step_sign > 0 { -1 } else { 1 }).rem_euclid(n)) as usize;
            self.activate_window(live_wins[next]);
        }
    }

    fn show_preview_for_task(&mut self, idx: usize) {
        let Some(btn) = self.buttons.get(idx).cloned() else { return };
        let Some(&rect) = self.layout.task_rects.get(idx) else { return };
        if btn.windows.is_empty() {
            return;
        }
        self.tooltip_popup.hide(&self.conn);
        self.preview_hide_at = None;
        let anchor = [
            self.bar_rect[0] + rect[0],
            self.bar_rect[1] + rect[1],
            rect[2],
            rect[3],
        ];
        let items: Vec<(Window, String, bool, Option<IconRgba>)> = btn
            .windows
            .iter()
            .map(|tw| {
                (
                    tw.win,
                    tw.title.clone(),
                    tw.active,
                    tw.icon.clone().or_else(|| btn.icon.clone()),
                )
            })
            .collect();
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        self.preview_popup.show(
            &self.conn,
            self.screen_num,
            self.depth,
            &mut self.text_engine,
            &btn.id,
            &items,
            anchor,
            self.cfg.edge,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            self.cfg.previews,
            Some(self.atoms.xdnd.aware),
            ui_style,
        );
    }

    fn update_hover_popups(&mut self, force_immediate: bool) {
        // Never show hover tooltips or previews while dragging OR while a click-opened flyout is visible!
        if self.bar_drag.is_some()
            || self.tray_drag.is_some()
            || self.task_drag.is_some()
            || self.overflow_popup.visible()
            || self.clock_popup.visible()
            || self.volume_popup.visible()
            || self.battery_popup.visible()
            || self.drives_popup.visible()
        {
            self.tooltip_popup.hide(&self.conn);
            return;
        }
        // Bulletproof pointer watchdog: if preview_popup (or tooltip_popup) is visible and the
        // pointer has left BOTH the taskbar and the preview window, clear stale hover state so
        // `same_open` below can NEVER cancel `preview_hide_at`, and dismiss cleanly!
        if self.preview_popup.visible() || self.tooltip_popup.visible() {
            if let Ok(c) = self.conn.query_pointer(self.root) {
                if let Ok(p) = c.reply() {
                    let rx = p.root_x as i32;
                    let ry = p.root_y as i32;
                    let pad = (6.0 * self.scale).round() as i32;
                    let in_rect = |r: [i32; 4], m: i32| {
                        rx >= r[0] - m && rx < r[0] + r[2] + m && ry >= r[1] - m && ry < r[1] + r[3] + m
                    };
                    let in_bar = in_rect(self.bar_rect, 1);
                    if !in_bar {
                        self.hover_task = None;
                        self.hover_tray_idx = None;
                        self.hover_since = None;
                        self.tooltip_popup.hide(&self.conn);
                    }
                    if self.preview_popup.visible() {
                        let in_preview = in_rect(self.preview_popup.rect, pad);
                        let in_bar_task = in_bar
                            && self.hover_task.is_some_and(|idx| {
                                self.layout.task_rects.get(idx).is_some_and(|r| {
                                    in_rect(
                                        [
                                            self.bar_rect[0] + r[0],
                                            self.bar_rect[1] + r[1],
                                            r[2],
                                            r[3],
                                        ],
                                        2,
                                    )
                                })
                            });
                        if in_preview {
                            self.pointer_in_preview = true;
                            self.preview_hide_at = None;
                        } else if !in_bar_task {
                            self.pointer_in_preview = false;
                            let btn_down = (p.mask.bits() & 0x0700) != 0;
                            if btn_down {
                                self.preview_hide_at = None;
                                self.preview_popup.hide(&self.conn);
                            } else if self.preview_hide_at.is_none() {
                                let delay = self.cfg.hover_hide_ms.min(140);
                                self.preview_hide_at =
                                    Some(Instant::now() + Duration::from_millis(delay));
                            }
                        }
                    }
                }
            }
        }
        // Stable hide-debounce timer for WindowPreviewPopup (ZERO hover transition jitter!)
        if let Some(hide_at) = self.preview_hide_at {
            if !self.pointer_in_preview && Instant::now() >= hide_at {
                self.preview_hide_at = None;
                self.preview_popup.hide(&self.conn);
            }
        }

        let Some(since) = self.hover_since else { return };
        let elapsed_ms = since.elapsed().as_millis() as u64;
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();

        // Task button hover
        if let Some(idx) = self.hover_task {
            let Some(btn) = self.buttons.get(idx).cloned() else { return };
            let Some(&rect) = self.layout.task_rects.get(idx) else { return };
            let anchor = [
                self.bar_rect[0] + rect[0],
                self.bar_rect[1] + rect[1],
                rect[2],
                rect[3],
            ];
            if let Some(tip) = btn.hover_tooltip() {
                if force_immediate || btn.is_withdrawn() || elapsed_ms >= 220 {
                    self.preview_popup.hide(&self.conn);
                    self.tooltip_popup.show(
                        &self.conn,
                        self.screen_num,
                        self.depth,
                        &mut self.text_engine,
                        &tip,
                        anchor,
                        self.cfg.edge,
                        self.scale,
                        self.theme_mode,
                        pal.flyout_bg,
                        pal.effective_accent,
                        ui_style,
                    );
                }
            } else if btn.windows.is_empty() {
                // Brushing past an unrunning pinned icon while moving diagonally toward an
                // open preview must NOT kill the preview immediately; use smooth grace hide.
                if self.preview_popup.visible() && self.preview_hide_at.is_none() {
                    self.preview_hide_at =
                        Some(Instant::now() + Duration::from_millis(self.cfg.hover_hide_ms));
                }
            } else if self.cfg.hover_list {
                let same_open =
                    self.preview_popup.visible() && self.preview_popup.group_id == btn.id;
                if same_open {
                    self.preview_hide_at = None;
                } else {
                    // Initial hover-in uses hover_delay_ms (250ms); switching from an open preview
                    // to a different running button uses a 140ms dwell so diagonal transit across
                    // an adjacent button never flickers/switches prematurely!
                    let needed_ms = if self.preview_popup.visible() {
                        140u64.min(self.cfg.hover_delay_ms)
                    } else {
                        self.cfg.hover_delay_ms
                    };
                    if force_immediate || elapsed_ms >= needed_ms {
                        self.show_preview_for_task(idx);
                    }
                }
            }
            return;
        }

        // Tray icon tooltip
        if let Some(tidx) = self.hover_tray_idx {
            if (force_immediate || elapsed_ms >= 220) && tidx < self.bar_tray_items.len() {
                if let Some(&rect) = self.layout.tray_icon_rects.get(tidx) {
                    let tip = self.bar_tray_items[tidx].title.clone();
                    let anchor = [
                        self.bar_rect[0] + rect[0],
                        self.bar_rect[1] + rect[1],
                        rect[2],
                        rect[3],
                    ];
                    self.tooltip_popup.show(
                        &self.conn,
                        self.screen_num,
                        self.depth,
                        &mut self.text_engine,
                        &tip,
                        anchor,
                        self.cfg.edge,
                        self.scale,
                        self.theme_mode,
                        pal.flyout_bg,
                        pal.effective_accent,
                        ui_style,
                    );
                }
            }
            return;
        }

        // Built-in part tooltips (NO "Start" tooltip unless user explicitly configured one!)
        if let Some(ref part) = self.hover_part {
            if !force_immediate && elapsed_ms < 260 {
                return;
            }
            let (tip, rect_opt) = match part.as_str() {
                "start" => {
                    let t = self.cfg.start_tooltip.trim().to_string();
                    (t, Some(self.layout.start))
                }
                "search" if self.cfg.search_mode == SearchMode::Icon => {
                    ("Search (Win+S)".into(), self.layout.search)
                }
                "taskview" => ("Task View".into(), self.layout.taskview),
                "volume" => {
                    let devs = self.merged_device_batteries();
                    (
                        format_tooltip_with_devices(&self.audio.tooltip(), &devs),
                        self.layout.volume,
                    )
                }
                "battery" => {
                    let base = self
                        .battery
                        .as_ref()
                        .map(|b| b.describe())
                        .unwrap_or_default();
                    let devs = self.merged_device_batteries();
                    (
                        format_tooltip_with_devices(&base, &devs),
                        self.layout.battery,
                    )
                }
                "network" => (self.network.label.clone(), self.layout.network),
                "layout" => ("Keyboard layout (Ctrl+Shift)".into(), self.layout.layout_ind),
                "chevron" => ("Show hidden icons".into(), self.layout.chevron),
                "drives" => (
                    "Safely Remove Hardware and Eject Media".into(),
                    self.layout.drives,
                ),
                "clock" if !self.cfg.use_solar_clock => {
                    let evs = self.calendar.occurrences_on(today_ymd());
                    if evs.is_empty() {
                        (String::new(), None)
                    } else {
                        let lines: Vec<String> = evs
                            .iter()
                            .take(3)
                            .map(|o| {
                                let w = if o.all_day {
                                    "All day".to_string()
                                } else {
                                    format!("{:02}:{:02}", o.start.hour, o.start.minute)
                                };
                                format!("{w}  {}", o.title.lines().next().unwrap_or(&o.title))
                            })
                            .collect();
                        (lines.join(" · "), self.layout.clock)
                    }
                }
                _ => (String::new(), None),
            };
            if let Some(rect) = rect_opt {
                if !tip.is_empty() {
                    let anchor = [
                        self.bar_rect[0] + rect[0],
                        self.bar_rect[1] + rect[1],
                        rect[2],
                        rect[3],
                    ];
                    self.tooltip_popup.show(
                        &self.conn,
                        self.screen_num,
                        self.depth,
                        &mut self.text_engine,
                        &tip,
                        anchor,
                        self.cfg.edge,
                        self.scale,
                        self.theme_mode,
                        pal.flyout_bg,
                        pal.effective_accent,
                        ui_style,
                    );
                }
            }
        }
    }

    // ---- XDND v5 Protocol Handlers ----

    fn handle_xdnd_message(&mut self, cm: &ClientMessageEvent) {
        let data = cm.data.as_data32();
        if cm.type_ == self.atoms.xdnd.enter {
            let source = data[0];
            let has_more = (data[1] & 1) != 0;
            let mut has_uri = data[2..5].contains(&self.atoms.xdnd.uri_list);
            if !has_uri && has_more {
                if let Ok(c) = self.conn.get_property(
                    false,
                    source,
                    self.atoms.xdnd.type_list,
                    AtomEnum::ATOM,
                    0,
                    64,
                ) {
                    if let Ok(r) = c.reply() {
                        if let Some(mut it) = r.value32() {
                            has_uri = it.any(|a| a == self.atoms.xdnd.uri_list);
                        }
                    }
                }
            }
            self.xdnd_state.on_enter(source, has_uri);
        } else if cm.type_ == self.atoms.xdnd.position {
            let source = data[0];
            let rx = ((data[2] >> 16) & 0xffff) as i16 as i32;
            let ry = (data[2] & 0xffff) as i16 as i32;

            let target = if let Some(w) = self.preview_popup.card_window_at_root(rx, ry) {
                XdndTarget::PreviewCard(w)
            } else {
                let lx = rx - self.bar_rect[0];
                let ly = ry - self.bar_rect[1];
                let hit =
                    |r: [i32; 4]| lx >= r[0] && lx < r[0] + r[2] && ly >= r[1] && ly < r[1] + r[3];
                if let Some(idx) = self.layout.task_rects.iter().position(|r| hit(*r)) {
                    XdndTarget::TaskButton(idx)
                } else if hit(self.layout.peek) {
                    XdndTarget::Peek
                } else {
                    XdndTarget::None
                }
            };
            let prev_t = self.xdnd_state.target;
            self.xdnd_state.on_position(source, target, Instant::now());
            let accept = self.xdnd_state.has_uri_list;
            self.atoms.xdnd.send_status(
                &self.conn,
                source,
                cm.window,
                accept,
                self.atoms.xdnd.action_copy,
            );
            if prev_t != target {
                self.paint();
            }
        } else if cm.type_ == self.atoms.xdnd.leave {
            self.xdnd_state.on_leave();
            self.paint();
        } else if cm.type_ == self.atoms.xdnd.drop_msg {
            let source = data[0];
            let ts = data[2];
            if self.xdnd_state.has_uri_list {
                let _ = self.conn.convert_selection(
                    self.win,
                    self.atoms.xdnd.selection,
                    self.atoms.xdnd.uri_list,
                    self.atoms.xdnd.prop_dest,
                    ts,
                );
                let _ = self.conn.flush();
            } else {
                self.atoms
                    .xdnd
                    .send_finished(&self.conn, source, cm.window, false, 0);
                self.xdnd_state.on_leave();
                self.paint();
            }
        }
    }

    fn handle_xdnd_selection_notify(&mut self, property: Atom) {
        let source = self.xdnd_state.source_win;
        let mut accepted = false;
        let prop_bytes: Option<Vec<u8>> = if property != x11rb::NONE {
            self.conn
                .get_property(true, self.win, property, AtomEnum::ANY, 0, 4096)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.value)
        } else {
            None
        };
        if let Some(bytes) = prop_bytes {
            let raw = String::from_utf8_lossy(&bytes);
            let pins = parse_desktop_pins_from_uri_list(&raw);
            if !pins.is_empty() {
                let mut changed = false;
                for id in pins {
                    if !self.cfg.pinned.contains(&id) {
                        self.cfg.pinned.push(id);
                        changed = true;
                    }
                }
                if changed {
                    let _ = write_nested_config(
                        &config_path(),
                        "tasks.pinned",
                        json!(self.cfg.pinned),
                    );
                    self.refresh_windows(false);
                    self.relayout_and_paint();
                }
                accepted = true;
            }
        }
        if source != 0 {
            self.atoms.xdnd.send_finished(
                &self.conn,
                source,
                self.win,
                accepted,
                if accepted {
                    self.atoms.xdnd.action_copy
                } else {
                    0
                },
            );
        }
        self.xdnd_state.on_leave();
        self.paint();
    }

    fn poll_xdnd_spring(&mut self) {
        if let Some(action) = self.xdnd_state.poll_due(Instant::now()) {
            match action {
                XdndAction::SpringTask(idx) => {
                    if let Some(btn) = self.buttons.get(idx).cloned() {
                        if btn.windows.len() == 1 {
                            self.activate_window(btn.windows[0].win);
                        } else if btn.windows.len() > 1 {
                            self.show_preview_for_task(idx);
                        }
                    }
                }
                XdndAction::ActivateWindow(w) => {
                    self.activate_window(w);
                    self.preview_popup.hide(&self.conn);
                }
                XdndAction::ShowDesktop => {
                    if !self.is_showing_desktop() {
                        self.set_show_desktop(true);
                    }
                }
            }
        }
    }

    fn save_surface_png(&self, out_path: &Path) -> Result<(), String> {
        let w = self.surface.width();
        let h = self.surface.height();
        let bgra = self.surface.pixels();
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        for i in 0..(w as usize * h as usize) {
            rgba[i * 4] = bgra[i * 4 + 2];
            rgba[i * 4 + 1] = bgra[i * 4 + 1];
            rgba[i * 4 + 2] = bgra[i * 4];
            rgba[i * 4 + 3] = 255;
        }
        if let Some(p) = out_path.parent() {
            let _ = fs::create_dir_all(p);
        }
        let file = fs::File::create(out_path).map_err(|e| format!("create png: {e}"))?;
        let mut enc = png::Encoder::new(BufWriter::new(file), w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().map_err(|e| format!("png hdr: {e}"))?;
        wr.write_image_data(&rgba)
            .map_err(|e| format!("png write: {e}"))?;
        Ok(())
    }

    fn state_map(&self) -> Map<String, Value> {
        let pal = self.current_palette();
        let wall_wins: Vec<Value> = self
            .wall_entries
            .values()
            .filter(|w| w.is_active())
            .map(|w| w.to_json())
            .collect();
        let abs = |r: [i32; 4]| [self.bar_rect[0] + r[0], self.bar_rect[1] + r[1], r[2], r[3]];

        let mut parts_obj = Map::new();
        parts_obj.insert("start".into(), json!(abs(self.layout.start)));
        if let Some(r) = self.layout.search {
            parts_obj.insert("search".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.taskview {
            parts_obj.insert("taskview".into(), json!(abs(r)));
        }
        parts_obj.insert("tasks".into(), json!(abs(self.layout.tasks_area)));
        parts_obj.insert("tray".into(), json!(abs(self.layout.tray)));
        if let Some(r) = self.layout.chevron {
            parts_obj.insert("chevron".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.drives {
            parts_obj.insert("drives".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.battery {
            parts_obj.insert("battery".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.network {
            parts_obj.insert("network".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.volume {
            parts_obj.insert("volume".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.layout_ind {
            parts_obj.insert("layout".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.clock {
            let key = if self.cfg.use_solar_clock {
                "solarclock"
            } else {
                "clock"
            };
            parts_obj.insert(key.into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.actioncenter {
            parts_obj.insert("actioncenter".into(), json!(abs(r)));
        }
        parts_obj.insert("peek".into(), json!(abs(self.layout.peek)));

        let btn_states: Vec<Value> = self
            .buttons
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let rect = self.layout.task_rects.get(i).map(|r| abs(*r));
                let dot = b.wall_dot_rect.map(abs);
                json!({
                    "id": b.id,
                    "title": b.title,
                    "pinned": b.pinned,
                    "active": b.active,
                    "running": b.is_running(),
                    "withdrawn": b.is_withdrawn(),
                    "tooltip": b.hover_tooltip(),
                    "rect": rect,
                    "wall_dot": dot,
                    "wall": b.wall_entry.as_ref().map(|w| w.to_json()),
                    "windows": b.windows.iter().map(|w| json!({"xid": w.win, "title": w.title, "pid": w.pid})).collect::<Vec<_>>(),
                })
            })
            .collect();

        let mut m = Map::new();
        m.insert("running".into(), json!(true));
        m.insert("pid".into(), json!(std::process::id()));
        m.insert("app".into(), json!(APP));
        m.insert("theme".into(), json!(self.theme_mode.as_str()));
        m.insert("theme_which".into(), json!("shell"));
        m.insert("ui_style".into(), json!(self.ui_style.as_str()));
        m.insert("smoothing".into(), json!(self.smoothing.as_str()));
        m.insert("bar_bg".into(), json!(rgb_to_hex(pal.bar_bg)));
        m.insert("accent_bar".into(), json!(pal.accent_bar_active));
        m.insert("effective_accent".into(), json!(rgb_to_hex(pal.effective_accent)));
        m.insert(
            "style".into(),
            json!(match self.cfg.style {
                BarStyle::Classic => "classic",
                BarStyle::Modern => "modern",
            }),
        );
        m.insert(
            "alignment".into(),
            json!(match self.cfg.effective_alignment() {
                BarAlign::Left => "left",
                BarAlign::Center => "center",
            }),
        );
        m.insert(
            "size".into(),
            json!(match self.cfg.size {
                BarSize::Small => "small",
                BarSize::Normal => "normal",
                BarSize::Large => "large",
            }),
        );
        m.insert("edge".into(), json!(self.cfg.edge.as_str()));
        m.insert("rows".into(), json!(self.cfg.rows));
        m.insert("locked".into(), json!(self.cfg.locked));
        m.insert("solar_clock".into(), json!(self.cfg.use_solar_clock));
        m.insert(
            "calendar".into(),
            json!({
                "feeds": self.calendar.feed_count(),
                "busy": self.calendar.is_busy(),
                "status": self.calendar.status_text(),
            }),
        );
        m.insert(
            "battery".into(),
            self.battery.as_ref().map_or(Value::Null, |b| {
                json!({
                    "present": true,
                    "percent": b.percent,
                    "state": b.state.as_str(),
                    "charging": b.state == ChargeState::Charging,
                    "plugged": b.plugged,
                    "minutes": b.minutes,
                    "tooltip": b.describe(),
                })
            }),
        );
        m.insert("height".into(), json!(self.cfg.height_logical));
        m.insert("rect".into(), json!(self.bar_rect));
        m.insert("parts".into(), Value::Object(parts_obj));
        m.insert(
            "window_count".into(),
            json!(self.tracked_windows.len() + wall_wins.len()),
        );
        m.insert("button_count".into(), json!(self.buttons.len()));
        m.insert("buttons".into(), json!(btn_states));
        m.insert("wall_windows".into(), json!(wall_wins));
        m.insert(
            "wall".into(),
            json!({
                "enabled": self.cfg.wall_enabled,
                "grace_ms": self.cfg.wall_grace_ms,
                "items": wall_wins,
                "last_action": self.last_wall_action.as_ref().map(|a| a.to_json()),
            }),
        );
        m.insert(
            "tooltip".into(),
            json!({
                "visible": self.tooltip_popup.visible(),
                "text": self.tooltip_popup.text,
                "rect": self.tooltip_popup.rect,
            }),
        );
        m.insert(
            "preview".into(),
            json!({
                "visible": self.preview_popup.visible(),
                "group": self.preview_popup.group_id,
                "rect": self.preview_popup.rect,
                "count": self.preview_popup.cards.len(),
            }),
        );
        m.insert(
            "tray".into(),
            json!({
                "own_watcher": self.sni_own_watcher,
                "cfg_order": self.cfg.tray_order,
                "cfg_shown": self.cfg.tray_shown.clone().unwrap_or_else(|| {
                    self.bar_tray_items.iter().map(|i| i.id.clone()).collect()
                }),
                "new_icons": if self.cfg.tray_new_overflow { "overflow" } else { "bar" },
                "shown": self.bar_tray_items.iter().map(|i| &i.id).collect::<Vec<_>>(),
                "hidden": self.overflow_tray_items.iter().map(|i| &i.id).collect::<Vec<_>>(),
                "items": self.sni_items.iter().map(|i| json!({
                    "id": i.id,
                    "service": i.service,
                    "status": i.status,
                    "title": i.title,
                    "menu_path": i.menu_path,
                    "item_is_menu": i.item_is_menu,
                })).collect::<Vec<_>>(),
                "overflow_open": self.overflow_popup.visible(),
            }),
        );
        m.insert("items".into(), json!(self.cfg.items));
        m.insert("autohide".into(), self.autohide.to_json());
        m.insert("lockwatch".into(), self.dbus_hooks.lockwatch_json());
        m.insert(
            "drives".into(),
            json!({
                "enabled": self.cfg.drives_enabled,
                "count": self.drives.len(),
                "items": self.drives.iter().map(|d| d.to_json()).collect::<Vec<_>>(),
                "popup_open": self.drives_popup.visible(),
            }),
        );
        m.insert(
            "logo_patterns".into(),
            json!({
                "file": logo_patterns_path().to_string_lossy(),
                "error": self.logo_patterns_error,
                "patterns": self.logo_patterns.patterns.keys().collect::<Vec<_>>(),
                "rules": self.logo_patterns.rules.len(),
                "winner": self.logo_rule_winner.as_ref().map(|(i, p)| json!({"rule": i + 1, "pattern": p})),
            }),
        );
        m.insert(
            "volume".into(),
            json!({"level": self.audio.level, "muted": self.audio.muted}),
        );
        m.insert(
            "layout".into(),
            json!({
                "label": layout_label(&self.xkb_layouts, self.xkb_group, &self.cfg.layout_labels),
                "group": self.xkb_group,
                "layouts": self.xkb_layouts,
            }),
        );
        m.insert("unread".into(), json!(self.unread_count));
        m.insert(
            "logo_states".into(),
            json!(self.active_logo_states.keys().cloned().collect::<Vec<_>>()),
        );
        m.insert("last_spawned".into(), json!(self.last_spawned));
        m.insert("redraw_count".into(), json!(self.redraw_count));
        m.insert(
            "last_redraw_ms".into(),
            json!((self.last_redraw_ms * 100.0).round() / 100.0),
        );
        m.insert("config".into(), json!(config_path().to_string_lossy()));
        m.insert(
            "geometry_file".into(),
            json!(geometry_path().to_string_lossy()),
        );
        m.insert("socket".into(), json!(socket_path().to_string_lossy()));
        m
    }

    fn run_daemon(&mut self, server: &mut LineServer) {
        let xfd = self.conn.stream().as_raw_fd();
        let sfd = server.listener_fd();
        let wfd = self.watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
        let snifd = self.sni.wake_fd();
        let dbusfd = self.dbus_hooks.wake_fd();

        // Compile-time leak-proof RAII grab guard held ONLY during active unlocked bar drag or tray drag!
        let mut active_drag_grab: Option<DragGrabGuard> = None;
        let mut flyout_saw_release = false;

        while !STOP_REQUESTED.load(Ordering::SeqCst) {
            // Sync RAII grabs with active drag state (bar move/resize, tray drag, or task drag)
            let want_grab = self.bar_drag.is_some()
                || self.tray_drag.as_ref().is_some_and(|d| d.active)
                || self.task_drag.as_ref().is_some_and(|d| d.active);
            if want_grab && active_drag_grab.is_none() {
                active_drag_grab = Some(DragGrabGuard::acquire(Rc::clone(&self.conn), self.win));
            } else if !want_grab && active_drag_grab.is_some() {
                active_drag_grab = None;
            }

            let any_flyout_open = self.overflow_popup.visible()
                || self.clock_popup.visible()
                || self.volume_popup.visible()
                || self.battery_popup.visible()
                || self.drives_popup.visible();
            if !any_flyout_open {
                flyout_saw_release = false;
            }

            let has_wall_any = !self.wall_entries.is_empty();
            let hard_edge_dragging = self.hard_edge.as_ref().is_some_and(|h| h.is_dragging());
            let hard_edge_active = self.hard_edge.as_ref().is_some_and(|h| h.has_barrier());
            let hover_pending = self.hover_since.is_some()
                || self.preview_hide_at.is_some()
                || self.preview_popup.visible()
                || self.xdnd_state.has_pending_timer()
                || hard_edge_active;

            let mut timeout_ms = if hard_edge_dragging {
                8
            } else if self.autohide.needs_timer() {
                15
            } else if hover_pending || want_grab || any_flyout_open {
                25
            } else if self.calendar.is_busy() {
                100
            } else if has_wall_any {
                250
            } else if self.cfg.clock_seconds {
                500
            } else {
                let secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let rem = 60 - (secs % 60);
                ((rem as i32) * 1000).clamp(500, 10_000)
            };
            if let Some(exp_ms) = self.next_logo_state_expiry_ms() {
                timeout_ms = timeout_ms.min(exp_ms.max(10));
            }
            if self.cfg.drives_enabled {
                // Keep the 2 s removable drive check on time while nothing else wakes the bar.
                timeout_ms = timeout_ms.min(2000);
            }

            let mut fds = [
                libc::pollfd {
                    fd: xfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: sfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: snifd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: dbusfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 5, timeout_ms) };
            if rc < 0 {
                continue;
            }

            let mut quit_now = false;
            let mut open_winx_deferred = false;
            let mut open_mixer_deferred = false;

            // Process D-Bus Hooks (`io.github.nfuaos.Taskbar.Hooks` + `org.gtk.Actions`)
            // and LockWatch signals (`PrepareForSleep`, `Session.Lock`, `LockScreen.Locking`).
            if dbusfd >= 0 && (fds[4].revents & libc::POLLIN) != 0 {
                for req in self.dbus_hooks.drain_requests() {
                    match req {
                        HooksRequest::Status { reply } => {
                            let text = serde_json::to_string_pretty(&Value::Object(self.state_map()))
                                .unwrap_or_else(|_| "{}".into());
                            let _ = reply.send(text);
                        }
                        HooksRequest::Get { key, reply } => {
                            let flat = flatten_for_hooks(&self.raw_cfg, &self.table);
                            let res = if let Some(val) = flat.get(&key) {
                                (true, serde_json::to_string(val).unwrap_or_else(|_| "null".into()))
                            } else {
                                (false, format!("unknown key: {key}"))
                            };
                            let _ = reply.send(res);
                        }
                        HooksRequest::Set {
                            key,
                            value_json,
                            reply,
                        } => {
                            let res = match serde_json::from_str::<Value>(&value_json) {
                                Ok(v) => match self.apply_setting_pair(&key, v) {
                                    Ok(applied) => {
                                        self.reload_config_and_theme();
                                        let _ = self.conn.flush();
                                        (
                                            true,
                                            serde_json::to_string(&applied)
                                                .unwrap_or_else(|_| "null".into()),
                                        )
                                    }
                                    Err(e) => (false, e),
                                },
                                Err(e) => (false, format!("invalid JSON: {e}")),
                            };
                            let _ = reply.send(res);
                        }
                        HooksRequest::SetMany { json_obj, reply } => {
                            let res = match serde_json::from_str::<Map<String, Value>>(&json_obj) {
                                Ok(map) => {
                                    let mut checked = Vec::new();
                                    let mut err_msg = None;
                                    for (k, v) in &map {
                                        match self.table.get(k) {
                                            Some(spec) => match spec.parse_value(v) {
                                                Ok(cv) => checked.push((k.clone(), cv)),
                                                Err(e) => {
                                                    err_msg = Some(e);
                                                    break;
                                                }
                                            },
                                            None => {
                                                err_msg = Some(format!("unknown key: {k}"));
                                                break;
                                            }
                                        }
                                    }
                                    if let Some(e) = err_msg {
                                        (false, e)
                                    } else {
                                        let mut applied_map = Map::new();
                                        let mut write_err = None;
                                        for (k, v) in checked {
                                            match self.apply_setting_pair(&k, v) {
                                                Ok(av) => {
                                                    applied_map.insert(k, av);
                                                }
                                                Err(e) => {
                                                    write_err = Some(e);
                                                    break;
                                                }
                                            }
                                        }
                                        self.reload_config_and_theme();
                                        let _ = self.conn.flush();
                                        if let Some(e) = write_err {
                                            (false, e)
                                        } else {
                                            (
                                                true,
                                                serde_json::to_string(&Value::Object(applied_map))
                                                    .unwrap_or_else(|_| "{}".into()),
                                            )
                                        }
                                    }
                                }
                                Err(e) => (false, format!("invalid JSON object: {e}")),
                            };
                            let _ = reply.send(res);
                        }
                        HooksRequest::LogoState {
                            name,
                            word,
                            seconds,
                            reply,
                        } => {
                            let res = if name.trim().is_empty()
                                || !matches!(word.as_str(), "on" | "off")
                            {
                                (false, "usage: LogoState(name, 'on'|'off', seconds)".into())
                            } else {
                                self.set_logo_state(&name, word == "on", seconds);
                                self.paint();
                                let _ = self.conn.flush();
                                (true, String::new())
                            };
                            let _ = reply.send(res);
                        }
                        HooksRequest::ReleaseGrabs { why, reply } => {
                            active_drag_grab = None;
                            let closed = self.release_grabs(&why);
                            if let Some(tx) = reply {
                                let _ = tx.send(closed);
                            }
                        }
                        HooksRequest::ActivateAction { action, param } => match action.as_str() {
                            "quit" => quit_now = true,
                            "winx" => open_winx_deferred = true,
                            "mixer" => open_mixer_deferred = true,
                            "reload" => {
                                self.reload_config_and_theme();
                                let _ = self.conn.flush();
                            }
                            "refresh" => {
                                self.reload_logo_patterns();
                                self.refresh_windows(true);
                                self.relayout_and_paint();
                                self.write_geometry_atomic();
                                let _ = self.conn.flush();
                            }
                            "pin" => {
                                if let Some(id) = param {
                                    if !id.is_empty() && !self.cfg.pinned.contains(&id) {
                                        self.cfg.pinned.push(id);
                                        let _ = write_nested_config(
                                            &config_path(),
                                            "tasks.pinned",
                                            json!(self.cfg.pinned),
                                        );
                                        self.refresh_windows(false);
                                        self.relayout_and_paint();
                                    }
                                }
                            }
                            "unpin" => {
                                if let Some(id) = param {
                                    self.cfg.pinned.retain(|p| p != &id);
                                    let _ = write_nested_config(
                                        &config_path(),
                                        "tasks.pinned",
                                        json!(self.cfg.pinned),
                                    );
                                    self.refresh_windows(false);
                                    self.relayout_and_paint();
                                }
                            }
                            "tray-set" => {
                                if let Some(raw) = param {
                                    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
                                        if let Some(v) = obj.get("shown") {
                                            let _ = write_nested_config(&config_path(), "tray.shown", v.clone());
                                        }
                                        if let Some(v) = obj.get("order") {
                                            let _ = write_nested_config(&config_path(), "tray.order", v.clone());
                                        }
                                        if let Some(v) = obj.get("new_icons") {
                                            let _ = write_nested_config(&config_path(), "tray.new_icons", v.clone());
                                        }
                                        self.reload_config_and_theme();
                                    }
                                }
                            }
                            "items-set" => {
                                if let Some(raw) = param {
                                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                                        let _ = write_nested_config(&config_path(), "items", val);
                                        self.reload_config_and_theme();
                                    }
                                }
                            }
                            "set" => {
                                if let Some(raw) = param {
                                    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
                                        for (k, v) in obj {
                                            let _ = self.apply_setting_pair(&k, v);
                                        }
                                        self.reload_config_and_theme();
                                    }
                                }
                            }
                            _ => {}
                        },
                    }
                }
            }

            // Fast lockwatch check (fail_closed = false when query_logind = false so an unlocked
            // desktop never false-locks!): release grabs & dismiss popups immediately if locked!
            if want_grab
                || self.tooltip_popup.visible()
                || self.preview_popup.visible()
                || any_flyout_open
            {
                let mut opts = LockCheckOptions::default();
                opts.fail_closed = false;
                opts.query_logind = false;
                if lockwatch::session_lock_state(&opts).is_locked() {
                    active_drag_grab = None;
                    self.finish_bar_drag(false);
                    self.finish_tray_drag(false, 0, 0);
                    self.finish_task_drag(false, 0, 0);
                    self.dismiss_popups();
                }
            }

            let mut need_win_refresh = false;
            let mut need_paint = false;
            let mut need_relocate = false;
            let mut need_hard_edge = false;
            let mut latest_bar_motion: Option<(i32, i32, i32, i32)> = None;
            let mut latest_task_drag_motion: Option<(i32, i32)> = None;

            if hard_edge_active {
                if let Some(ref mut he) = self.hard_edge {
                    if he.tick_drag(&self.conn, self.root, self.cfg.edge, self.screen_size) {
                        need_hard_edge = true;
                    }
                }
            }

            while let Ok(Some(ev)) = self.conn.poll_for_event() {
                match ev {
                    Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                        need_relocate = true;
                    }
                    Event::ConfigureNotify(cn) => {
                        let own_win = cn.window == self.win
                            || Some(cn.window) == self.autohide_sensor
                            || Some(cn.window) == self.preview_popup.window()
                            || Some(cn.window) == self.overflow_popup.window()
                            || Some(cn.window) == self.tray_ghost.window()
                            || Some(cn.window) == self.clock_popup.window()
                            || Some(cn.window) == self.volume_popup.window()
                            || Some(cn.window) == self.battery_popup.window()
                            || Some(cn.window) == self.drives_popup.window();
                        if !own_win {
                            need_hard_edge = true;
                        }
                    }
                    Event::ClientMessage(cm) => {
                        if Some(cm.window) == self.autohide_sensor && self.cfg.autohide {
                            self.autohide.reveal("drag", true, Instant::now());
                            self.sync_autohide_window(false);
                        }
                        self.handle_xdnd_message(&cm);
                    }
                    Event::SelectionNotify(sn) => {
                        if sn.selection == self.atoms.xdnd.selection {
                            self.handle_xdnd_selection_notify(sn.property);
                        }
                    }
                    Event::FocusOut(fo) => {
                        // A click into another program took the focus from the open flyout:
                        // close it like a click outside (catches taps too quick for the poll).
                        if self.flyout_focus.is_some_and(|(w, _)| w == fo.event)
                            && fo.mode == NotifyMode::NORMAL
                        {
                            let chain = self.focus_ancestry();
                            let ours = self.own_focus_windows();
                            let (clients, _) = self.query_ewmh_window_list();
                            if focus_moved_to_other_app(&chain, &ours, &clients) {
                                self.flyout_focus = None;
                                self.hide_click_flyouts();
                                need_paint = true;
                            }
                        }
                    }
                    Event::KeyPress(kp) => {
                        if let Some((dx, dy)) = latest_task_drag_motion.take() {
                            self.handle_task_drag_motion(dx, dy);
                        }
                        if self.pkeys.is_keycode(kp.detail, XK_ESCAPE) {
                            if self.bar_drag.is_some() {
                                active_drag_grab = None;
                                self.finish_bar_drag(false);
                            } else if self.tray_drag.is_some() {
                                active_drag_grab = None;
                                self.finish_tray_drag(false, 0, 0);
                            } else if self.task_drag.is_some() {
                                active_drag_grab = None;
                                self.finish_task_drag(false, 0, 0);
                            } else {
                                self.flyout_restore_focus = self.flyout_focus.is_some();
                                self.dismiss_popups();
                                need_paint = true;
                            }
                        } else {
                            let sym = keysym_for_keycode(&self.conn, kp.detail);
                            if let Some(hw_act) = classify_hardware_keysym(sym) {
                                match hw_act {
                                    HardwareKeyAction::VolumeUp => {
                                        self.audio.step(self.cfg.volume_step);
                                        if self.volume_popup.visible() {
                                            let pal = self.current_palette();
                                            self.volume_popup.paint(
                                                &self.conn,
                                                self.depth,
                                                &mut self.text_engine,
                                                self.audio.level,
                                                self.audio.muted,
                                                self.scale,
                                                self.theme_mode,
                                                pal.flyout_bg,
                                                pal.effective_accent,
                                                self.ui_style,
                                            );
                                        }
                                        need_paint = true;
                                    }
                                    HardwareKeyAction::VolumeDown => {
                                        self.audio.step(-self.cfg.volume_step);
                                        if self.volume_popup.visible() {
                                            let pal = self.current_palette();
                                            self.volume_popup.paint(
                                                &self.conn,
                                                self.depth,
                                                &mut self.text_engine,
                                                self.audio.level,
                                                self.audio.muted,
                                                self.scale,
                                                self.theme_mode,
                                                pal.flyout_bg,
                                                pal.effective_accent,
                                                self.ui_style,
                                            );
                                        }
                                        need_paint = true;
                                    }
                                    HardwareKeyAction::VolumeMute => {
                                        self.audio.toggle_mute();
                                        if self.volume_popup.visible() {
                                            let pal = self.current_palette();
                                            self.volume_popup.paint(
                                                &self.conn,
                                                self.depth,
                                                &mut self.text_engine,
                                                self.audio.level,
                                                self.audio.muted,
                                                self.scale,
                                                self.theme_mode,
                                                pal.flyout_bg,
                                                pal.effective_accent,
                                                self.ui_style,
                                            );
                                        }
                                        need_paint = true;
                                    }
                                    HardwareKeyAction::Replay => {
                                        active_drag_grab = None;
                                        self.release_grabs("hwkey");
                                        replay_keycode_async(kp.detail);
                                        need_paint = true;
                                    }
                                }
                            }
                        }
                    }
                    Event::Expose(ex) => {
                        let pal = self.current_palette();
                        let ui_style = self.ui_style;
                        if ex.window == self.win {
                            need_paint = true;
                        } else if Some(ex.window) == self.preview_popup.window() {
                            self.preview_popup.paint(
                                &self.conn,
                                self.depth,
                                &mut self.text_engine,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                self.cfg.previews,
                                ui_style,
                            );
                        } else if Some(ex.window) == self.overflow_popup.window() {
                            self.overflow_popup.paint(
                                &self.conn,
                                self.depth,
                                &mut self.text_engine,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                ui_style,
                            );
                        } else if Some(ex.window) == self.clock_popup.window() {
                            self.paint_clock_flyout();
                        } else if Some(ex.window) == self.volume_popup.window() {
                            self.volume_popup.paint(
                                &self.conn,
                                self.depth,
                                &mut self.text_engine,
                                self.audio.level,
                                self.audio.muted,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                ui_style,
                            );
                        } else if Some(ex.window) == self.battery_popup.window() {
                            if let Some(ref info) = self.battery.clone() {
                                self.battery_popup.paint(
                                    &self.conn,
                                    self.depth,
                                    &mut self.text_engine,
                                    info,
                                    self.scale,
                                    self.theme_mode,
                                    pal.flyout_bg,
                                    pal.effective_accent,
                                    ui_style,
                                );
                            }
                        } else if Some(ex.window) == self.drives_popup.window() {
                            self.drives_popup.paint(
                                &self.conn,
                                self.depth,
                                &mut self.text_engine,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                ui_style,
                            );
                        }
                    }
                    Event::PropertyNotify(pn) => {
                        if pn.window == self.root {
                            if pn.atom == self.atoms.client_list
                                || pn.atom == self.atoms.active_window
                            {
                                need_win_refresh = true;
                            } else if pn.atom == self.atoms.xkb_rules_names {
                                self.xkb_layouts = read_xkb_layouts(
                                    &self.conn,
                                    self.root,
                                    self.atoms.xkb_rules_names,
                                );
                                need_paint = true;
                            }
                        }
                    }
                    Event::ButtonPress(bp) => {
                        if Some(bp.event) == self.preview_popup.window() {
                            match self.preview_popup.handle_click(
                                bp.event_x as i32,
                                bp.event_y as i32,
                                bp.detail,
                            ) {
                                PreviewHit::Activate(xid) => {
                                    self.activate_window(xid);
                                    self.preview_popup.hide(&self.conn);
                                }
                                PreviewHit::Close(xid) => {
                                    self.close_window(xid);
                                    self.preview_popup.hide(&self.conn);
                                }
                                PreviewHit::None => {}
                            }
                        } else if Some(bp.event) == self.overflow_popup.window() {
                            if let Some(slot) = self
                                .overflow_popup
                                .hit_slot(bp.event_x as i32, bp.event_y as i32)
                                .cloned()
                            {
                                if bp.detail == 1 {
                                    // Button 1 in overflow starts potential drag-to-bar or activates on release
                                    self.tray_drag = Some(TrayDragState {
                                        id: slot.id,
                                        bus: slot.bus,
                                        path: slot.path,
                                        from_bar: false,
                                        start_root: (bp.root_x as i32, bp.root_y as i32),
                                        active: false,
                                        over_overflow: true,
                                        drop_bar_idx: None,
                                        drop_overflow_idx: None,
                                    });
                                } else if bp.detail == 3 {
                                    let (menu_path, _) = self.sni_menu_info(&slot.bus, &slot.path);
                                    self.open_sni_context_menu(
                                        &slot.bus,
                                        &slot.path,
                                        menu_path.as_deref(),
                                        bp.root_x as i32,
                                        bp.root_y as i32,
                                    );
                                    need_paint = true;
                                } else {
                                    if bp.detail == 2 {
                                        self.sni.send_command(SniCommand::SecondaryActivate {
                                            bus: slot.bus,
                                            path: slot.path,
                                            x: bp.root_x as i32,
                                            y: bp.root_y as i32,
                                        });
                                    }
                                    self.overflow_popup.hide(&self.conn);
                                    need_paint = true;
                                }
                            }
                        } else if Some(bp.event) == self.clock_popup.window() {
                            if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                                if !self.cfg.use_solar_clock && self.wheel.accept(dir, bp.time) {
                                    self.clock_popup.step_month(-dir);
                                    self.paint_clock_flyout();
                                }
                            } else if bp.detail == 1 {
                                match self
                                    .clock_popup
                                    .handle_click(bp.event_x as i32, bp.event_y as i32)
                                {
                                    ClockFlyoutHit::PrevMonth => {
                                        self.clock_popup.step_month(-1);
                                        self.paint_clock_flyout();
                                    }
                                    ClockFlyoutHit::NextMonth => {
                                        self.clock_popup.step_month(1);
                                        self.paint_clock_flyout();
                                    }
                                    ClockFlyoutHit::GoToday => {
                                        self.clock_popup.go_today();
                                        self.paint_clock_flyout();
                                    }
                                    ClockFlyoutHit::SelectDay(y, m, d) => {
                                        self.clock_popup.select_day(y, m, d);
                                        self.paint_clock_flyout();
                                    }
                                    ClockFlyoutHit::OpenClockApp => {
                                        self.clock_popup.hide(&self.conn);
                                        self.spawn_cmd("nfua-clock", &[]);
                                    }
                                    ClockFlyoutHit::OpenCalendars => {
                                        self.open_calendars_dialog();
                                    }
                                    ClockFlyoutHit::OpenDateSettings => {
                                        self.clock_popup.hide(&self.conn);
                                        self.spawn_cmd("nfua-settings", &["--page", "dateandtime"]);
                                    }
                                    ClockFlyoutHit::None => {}
                                }
                            }
                        } else if Some(bp.event) == self.volume_popup.window() {
                            if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                                if self.wheel.accept(dir, bp.time) {
                                    let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                                    let step = self.cfg.volume_step;
                                    if !self.volume_popup.handle_wheel(x, y, dir, step) {
                                        self.audio.step(dir * step);
                                    }
                                    let pal = self.current_palette();
                                    self.volume_popup.paint(
                                        &self.conn,
                                        self.depth,
                                        &mut self.text_engine,
                                        self.audio.level,
                                        self.audio.muted,
                                        self.scale,
                                        self.theme_mode,
                                        pal.flyout_bg,
                                        pal.effective_accent,
                                        self.ui_style,
                                    );
                                    need_paint = true;
                                }
                            } else if bp.detail == 1 {
                                match self
                                    .volume_popup
                                    .handle_click(bp.event_x as i32, bp.event_y as i32)
                                {
                                    VolumeFlyoutHit::ToggleMute => {
                                        self.audio.toggle_mute();
                                        let pal = self.current_palette();
                                        self.volume_popup.paint(
                                            &self.conn,
                                            self.depth,
                                            &mut self.text_engine,
                                            self.audio.level,
                                            self.audio.muted,
                                            self.scale,
                                            self.theme_mode,
                                            pal.flyout_bg,
                                            pal.effective_accent,
                                            self.ui_style,
                                        );
                                        need_paint = true;
                                    }
                                    VolumeFlyoutHit::SetLevel(lvl) => {
                                        self.audio.set_level(lvl);
                                        let pal = self.current_palette();
                                        self.volume_popup.paint(
                                            &self.conn,
                                            self.depth,
                                            &mut self.text_engine,
                                            self.audio.level,
                                            self.audio.muted,
                                            self.scale,
                                            self.theme_mode,
                                            pal.flyout_bg,
                                            pal.effective_accent,
                                            self.ui_style,
                                        );
                                        need_paint = true;
                                    }
                                    VolumeFlyoutHit::SwitchSink => {
                                        self.audio.refresh();
                                        let pal = self.current_palette();
                                        self.volume_popup.paint(
                                            &self.conn,
                                            self.depth,
                                            &mut self.text_engine,
                                            self.audio.level,
                                            self.audio.muted,
                                            self.scale,
                                            self.theme_mode,
                                            pal.flyout_bg,
                                            pal.effective_accent,
                                            self.ui_style,
                                        );
                                        need_paint = true;
                                    }
                                    VolumeFlyoutHit::ToggleBtStereoLock => {
                                        let enabled = self.volume_popup.bt_stereo_lock;
                                        if !is_dryrun()
                                            && !paths::in_automation()
                                            && !paths::in_test()
                                        {
                                            let cfg_dir = bt_stereo::default_config_dir();
                                            if let Err(e) = bt_stereo::set_bt_stereo_lock_and_reload(
                                                &cfg_dir, enabled,
                                            ) {
                                                eprintln!("nfua-taskbar: BT stereo lock: {e}");
                                            }
                                        }
                                        let pal = self.current_palette();
                                        self.volume_popup.paint(
                                            &self.conn,
                                            self.depth,
                                            &mut self.text_engine,
                                            self.audio.level,
                                            self.audio.muted,
                                            self.scale,
                                            self.theme_mode,
                                            pal.flyout_bg,
                                            pal.effective_accent,
                                            self.ui_style,
                                        );
                                    }
                                    VolumeFlyoutHit::StreamChanged => {
                                        let pal = self.current_palette();
                                        self.volume_popup.paint(
                                            &self.conn,
                                            self.depth,
                                            &mut self.text_engine,
                                            self.audio.level,
                                            self.audio.muted,
                                            self.scale,
                                            self.theme_mode,
                                            pal.flyout_bg,
                                            pal.effective_accent,
                                            self.ui_style,
                                        );
                                    }
                                    VolumeFlyoutHit::OpenMixer => {
                                        self.volume_popup.hide(&self.conn);
                                        self.spawn_cmd("nfua-sound", &["--tab", "playback"]);
                                    }
                                    VolumeFlyoutHit::None => {}
                                }
                            }
                        } else if Some(bp.event) == self.battery_popup.window() {
                            if bp.detail == 1 {
                                match self
                                    .battery_popup
                                    .handle_click(bp.event_x as i32, bp.event_y as i32)
                                {
                                    BatteryFlyoutHit::SetProfile(prof) => {
                                        self.spawn_cmd("powerprofilesctl", &["set", prof]);
                                        if let Some(ref info) = self.battery.clone() {
                                            let pal = self.current_palette();
                                            self.battery_popup.paint(
                                                &self.conn,
                                                self.depth,
                                                &mut self.text_engine,
                                                info,
                                                self.scale,
                                                self.theme_mode,
                                                pal.flyout_bg,
                                                pal.effective_accent,
                                                self.ui_style,
                                            );
                                        }
                                    }
                                    BatteryFlyoutHit::SetBrightness(lvl) => {
                                        let s = lvl.to_string();
                                        self.spawn_cmd("nfua-osd", &["brightness", &s, "--no-show"]);
                                        if let Some(ref info) = self.battery.clone() {
                                            let pal = self.current_palette();
                                            self.battery_popup.paint(
                                                &self.conn,
                                                self.depth,
                                                &mut self.text_engine,
                                                info,
                                                self.scale,
                                                self.theme_mode,
                                                pal.flyout_bg,
                                                pal.effective_accent,
                                                self.ui_style,
                                            );
                                        }
                                    }
                                    BatteryFlyoutHit::OpenSettings => {
                                        self.battery_popup.hide(&self.conn);
                                        self.spawn_cmd("nfua-settings", &["--page", "batterysaver"]);
                                    }
                                    BatteryFlyoutHit::None => {}
                                }
                            }
                        } else if Some(bp.event) == self.drives_popup.window() {
                            if bp.detail == 1 {
                                if let DrivesFlyoutHit::Eject(idx) = self
                                    .drives_popup
                                    .handle_click(bp.event_x as i32, bp.event_y as i32)
                                {
                                    if let Some(drive) = self.drives_popup.drives.get(idx).cloned() {
                                        self.drives_popup.hide(&self.conn);
                                        // Flushes, unmounts, powers off and notifies; the 2 s drive
                                        // check below takes the icon away once the disk is gone.
                                        self.spawn_cmd("nfua-devices", &["--eject", &drive.dev_path]);
                                        need_paint = true;
                                    }
                                }
                            }
                        } else if bp.event == self.win {
                            if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                                if self.wheel.accept(dir, bp.time) {
                                    let vertical = matches!(bp.detail, 4 | 5);
                                    self.handle_wheel(
                                        bp.event_x as i32,
                                        bp.event_y as i32,
                                        dir,
                                        vertical,
                                    );
                                }
                            } else if bp.detail == 3 {
                                self.handle_right_click(
                                    bp.event_x as i32,
                                    bp.event_y as i32,
                                    bp.root_x as i32,
                                    bp.root_y as i32,
                                );
                            } else if bp.detail == 1 || bp.detail == 2 {
                                self.handle_click(
                                    bp.event_x as i32,
                                    bp.event_y as i32,
                                    bp.root_x as i32,
                                    bp.root_y as i32,
                                    bp.detail,
                                );
                            }
                        }
                    }
                    Event::ButtonRelease(br) => {
                        if let Some((dx, dy)) = latest_task_drag_motion.take() {
                            self.handle_task_drag_motion(dx, dy);
                        }
                        if br.detail == 1 {
                            if self.bar_drag.is_some() {
                                active_drag_grab = None;
                                self.finish_bar_drag(true);
                            } else if self.tray_drag.is_some() {
                                active_drag_grab = None;
                                self.finish_tray_drag(true, br.root_x as i32, br.root_y as i32);
                            } else if self.task_drag.is_some() {
                                active_drag_grab = None;
                                self.finish_task_drag(true, br.root_x as i32, br.root_y as i32);
                            } else if self.volume_popup.dragging_slider
                                || self.volume_popup.dragging_stream.is_some()
                            {
                                self.volume_popup.dragging_slider = false;
                                self.volume_popup.dragging_stream = None;
                            } else if self.battery_popup.dragging_bright {
                                self.battery_popup.dragging_bright = false;
                            }
                        }
                    }
                    Event::EnterNotify(en) => {
                        if Some(en.event) == self.autohide_sensor || en.event == self.win {
                            if self.cfg.autohide {
                                self.autohide.entered(Instant::now());
                                self.sync_autohide_window(false);
                                self.write_geometry_atomic();
                            }
                        } else if Some(en.event) == self.preview_popup.window() {
                            self.pointer_in_preview = true;
                            self.preview_hide_at = None;
                        }
                    }
                    Event::MotionNotify(mn) => {
                        if Some(mn.event) == self.autohide_sensor {
                            if self.cfg.autohide {
                                self.autohide.entered(Instant::now());
                                self.sync_autohide_window(false);
                                self.write_geometry_atomic();
                            }
                        } else if self.bar_drag.is_some() {
                            self.handle_bar_drag_motion(mn.root_x as i32, mn.root_y as i32);
                        } else if self.tray_drag.is_some() {
                            self.handle_tray_drag_motion(mn.root_x as i32, mn.root_y as i32);
                        } else if self.task_drag.is_some() {
                            latest_task_drag_motion = Some((mn.root_x as i32, mn.root_y as i32));
                        } else if mn.event == self.win {
                            latest_bar_motion = Some((
                                mn.event_x as i32,
                                mn.event_y as i32,
                                mn.root_x as i32,
                                mn.root_y as i32,
                            ));
                        } else if Some(mn.event) == self.preview_popup.window() {
                            self.pointer_in_preview = true;
                            self.preview_hide_at = None;
                            if self
                                .preview_popup
                                .handle_motion(mn.event_x as i32, mn.event_y as i32)
                            {
                                let pal = self.current_palette();
                                self.preview_popup.paint(
                                    &self.conn,
                                    self.depth,
                                    &mut self.text_engine,
                                    self.scale,
                                    self.theme_mode,
                                    pal.flyout_bg,
                                    pal.effective_accent,
                                    self.cfg.previews,
                                    self.ui_style,
                                );
                            }
                        } else if Some(mn.event) == self.overflow_popup.window() {
                            if self
                                .overflow_popup
                                .handle_motion(mn.event_x as i32, mn.event_y as i32)
                            {
                                let pal = self.current_palette();
                                self.overflow_popup.paint(
                                    &self.conn,
                                    self.depth,
                                    &mut self.text_engine,
                                    self.scale,
                                    self.theme_mode,
                                    pal.flyout_bg,
                                    pal.effective_accent,
                                    self.ui_style,
                                );
                            }
                        } else if Some(mn.event) == self.clock_popup.window() {
                            if self
                                .clock_popup
                                .handle_motion(mn.event_x as i32, mn.event_y as i32)
                            {
                                self.paint_clock_flyout();
                            }
                        } else if Some(mn.event) == self.volume_popup.window() {
                            let (repaint_v, new_lvl) = self
                                .volume_popup
                                .handle_motion(mn.event_x as i32, mn.event_y as i32);
                            if let Some(lvl) = new_lvl {
                                self.audio.set_level(lvl);
                                need_paint = true;
                            }
                            if repaint_v {
                                let pal = self.current_palette();
                                self.volume_popup.paint(
                                    &self.conn,
                                    self.depth,
                                    &mut self.text_engine,
                                    self.audio.level,
                                    self.audio.muted,
                                    self.scale,
                                    self.theme_mode,
                                    pal.flyout_bg,
                                    pal.effective_accent,
                                    self.ui_style,
                                );
                            }
                        } else if Some(mn.event) == self.battery_popup.window() {
                            let (repaint_b, new_br) = self
                                .battery_popup
                                .handle_motion(mn.event_x as i32, mn.event_y as i32);
                            if let Some(br) = new_br {
                                let s = br.to_string();
                                self.spawn_cmd("nfua-osd", &["brightness", &s, "--no-show"]);
                            }
                            if repaint_b {
                                if let Some(ref info) = self.battery.clone() {
                                    let pal = self.current_palette();
                                    self.battery_popup.paint(
                                        &self.conn,
                                        self.depth,
                                        &mut self.text_engine,
                                        info,
                                        self.scale,
                                        self.theme_mode,
                                        pal.flyout_bg,
                                        pal.effective_accent,
                                        self.ui_style,
                                    );
                                }
                            }
                        } else if Some(mn.event) == self.drives_popup.window() {
                            if self
                                .drives_popup
                                .handle_motion(mn.event_x as i32, mn.event_y as i32)
                            {
                                let pal = self.current_palette();
                                self.drives_popup.paint(
                                    &self.conn,
                                    self.depth,
                                    &mut self.text_engine,
                                    self.scale,
                                    self.theme_mode,
                                    pal.flyout_bg,
                                    pal.effective_accent,
                                    self.ui_style,
                                );
                            }
                        }
                    }
                    Event::LeaveNotify(ln) => {
                        if self.bar_drag.is_some()
                            || self.tray_drag.is_some()
                            || self.task_drag.is_some()
                        {
                            continue;
                        }
                        if ln.event == self.win {
                            if self.cfg.autohide {
                                self.autohide.left(Instant::now());
                            }
                            if self.hover_part.is_some()
                                || self.hover_task.is_some()
                                || self.hover_tray_idx.is_some()
                            {
                                self.hover_part = None;
                                self.hover_task = None;
                                self.hover_tray_idx = None;
                                self.hover_since = None;
                                self.cursors.set(&self.conn, self.win, CursorKind::Arrow);
                                self.tooltip_popup.hide(&self.conn);
                                if self.preview_popup.visible() {
                                    self.preview_hide_at = Some(
                                        Instant::now()
                                            + Duration::from_millis(self.cfg.hover_hide_ms),
                                    );
                                }
                                need_paint = true;
                            }
                        } else if Some(ln.event) == self.preview_popup.window() {
                            self.pointer_in_preview = false;
                            self.preview_hide_at = Some(
                                Instant::now() + Duration::from_millis(self.cfg.hover_hide_ms),
                            );
                        } else if Some(ln.event) == self.clock_popup.window() {
                            if self.clock_popup.clear_hover() {
                                self.paint_clock_flyout();
                            }
                        }
                    }
                    _ => {}
                }
            }

            if let Some((dx, dy)) = latest_task_drag_motion.take() {
                self.handle_task_drag_motion(dx, dy);
                if self.task_drag.as_ref().is_some_and(|d| d.active) && active_drag_grab.is_none() {
                    active_drag_grab =
                        Some(DragGrabGuard::acquire(Rc::clone(&self.conn), self.win));
                }
            }

            // Close click-opened flyouts cleanly on click outside (never on simple mouse leave!)
            let any_flyout_now = self.overflow_popup.visible()
                || self.clock_popup.visible()
                || self.volume_popup.visible()
                || self.battery_popup.visible()
                || self.drives_popup.visible();
            if any_flyout_now
                && !want_grab
                && !self.volume_popup.dragging_slider
                && self.volume_popup.dragging_stream.is_none()
                && !self.battery_popup.dragging_bright
            {
                let pointer = self.conn.query_pointer(self.root).ok().and_then(|c| c.reply().ok());
                {
                    if let Some(p) = pointer {
                        let btn_down = (p.mask.bits() & 0x0700) != 0;
                        if !btn_down {
                            flyout_saw_release = true;
                        } else if flyout_saw_release {
                            let rx = p.root_x as i32;
                            let ry = p.root_y as i32;
                            let in_rect = |r: [i32; 4]| {
                                rx >= r[0] && rx < r[0] + r[2] && ry >= r[1] && ry < r[1] + r[3]
                            };
                            let inside = in_rect(self.bar_rect)
                                || (self.overflow_popup.visible()
                                    && in_rect(self.overflow_popup.rect))
                                || (self.clock_popup.visible() && in_rect(self.clock_popup.rect))
                                || (self.volume_popup.visible()
                                    && in_rect(self.volume_popup.rect))
                                || (self.battery_popup.visible()
                                    && in_rect(self.battery_popup.rect))
                                || (self.drives_popup.visible()
                                    && in_rect(self.drives_popup.rect));
                            if !inside {
                                self.hide_click_flyouts();
                                flyout_saw_release = false;
                                need_paint = true;
                            }
                        }
                    }
                }
            }

            self.sync_flyout_focus();

            // Autohide slide animation & hide delay tick
            if self.cfg.autohide {
                let busy = self.is_autohide_busy();
                if self.autohide.tick(Instant::now(), busy) {
                    self.sync_autohide_window(false);
                    self.write_geometry_atomic();
                }
            }

            // Logo-state TTL expiration tick
            if self.expire_logo_states() {
                need_paint = true;
            }

            if need_relocate {
                self.relocate_bar_window(true);
                self.relayout_and_paint();
                self.write_geometry_atomic();
            }

            // Coalesced bar MotionNotify handling (zero hover flicker!)
            if let Some((mx, my, _rx, _ry)) = latest_bar_motion {
                let hit =
                    |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
                let on_resize = self.is_on_inner_resize_edge(mx, my);
                let hp = if on_resize {
                    None
                } else if hit(self.layout.start) {
                    Some("start".into())
                } else if self.layout.search.map(hit).unwrap_or(false) {
                    Some("search".into())
                } else if self.layout.taskview.map(hit).unwrap_or(false) {
                    Some("taskview".into())
                } else if self.layout.chevron.map(hit).unwrap_or(false) {
                    Some("chevron".into())
                } else if self.layout.drives.map(hit).unwrap_or(false) {
                    Some("drives".into())
                } else if self.layout.battery.map(hit).unwrap_or(false) {
                    Some("battery".into())
                } else if self.layout.network.map(hit).unwrap_or(false) {
                    Some("network".into())
                } else if self.layout.volume.map(hit).unwrap_or(false) {
                    Some("volume".into())
                } else if self.layout.layout_ind.map(hit).unwrap_or(false) {
                    Some("layout".into())
                } else if self.layout.clock.map(hit).unwrap_or(false) {
                    Some("clock".into())
                } else if self.layout.actioncenter.map(hit).unwrap_or(false) {
                    Some("actioncenter".into())
                } else if hit(self.layout.peek) {
                    Some("peek".into())
                } else {
                    None
                };
                let ht = if on_resize {
                    None
                } else {
                    self.layout.task_rects.iter().position(|r| hit(*r))
                };
                let htr = if on_resize {
                    None
                } else {
                    self.layout.tray_icon_rects.iter().position(|r| hit(*r))
                };

                let interactive = hp.is_some() || ht.is_some() || htr.is_some();
                let cursor_kind = if on_resize {
                    if self.cfg.edge.is_vertical() {
                        CursorKind::ResizeEW
                    } else {
                        CursorKind::ResizeNS
                    }
                } else if interactive {
                    CursorKind::Pointer
                } else {
                    CursorKind::Arrow
                };
                self.cursors.set(&self.conn, self.win, cursor_kind);

                if let Some(ti) = ht {
                    if self.preview_popup.visible()
                        && self.buttons.get(ti).is_some_and(|b| b.id == self.preview_popup.group_id)
                    {
                        self.preview_hide_at = None;
                    }
                }

                if hp != self.hover_part || ht != self.hover_task || htr != self.hover_tray_idx {
                    self.hover_part = hp;
                    self.hover_task = ht;
                    self.hover_tray_idx = htr;
                    self.hover_since = if interactive {
                        Some(Instant::now())
                    } else {
                        None
                    };
                    self.tooltip_popup.hide(&self.conn);
                    if ht.is_none() && self.preview_popup.visible() {
                        self.preview_hide_at = Some(
                            Instant::now() + Duration::from_millis(self.cfg.hover_hide_ms),
                        );
                    }
                    need_paint = true;
                }
            }

            // Check SNI / D-Bus wakeup pipe
            if snifd >= 0 && (fds[3].revents & libc::POLLIN) != 0 {
                let prev_counts = (self.bar_tray_items.len(), self.overflow_tray_items.len());
                self.sni.drain_wake();
                self.sync_sni();
                let next_counts = (self.bar_tray_items.len(), self.overflow_tray_items.len());
                if next_counts != prev_counts {
                    need_win_refresh = true;
                } else {
                    need_paint = true;
                }
                if self.overflow_popup.visible() {
                    let for_drag = self.overflow_popup.drop_highlight;
                    self.open_overflow_popup(for_drag);
                }
            }

            if need_win_refresh {
                self.refresh_windows(false);
                self.relayout_and_paint();
                self.write_geometry_atomic();
                self.enforce_hard_edge();
            } else {
                if need_paint {
                    self.paint();
                }
                if need_hard_edge {
                    self.enforce_hard_edge();
                }
            }

            // Poll XDND spring-load timer
            self.poll_xdnd_spring();

            // Update hover tooltips & live previews
            self.update_hover_popups(false);

            // R25 Wall liveness + grace timer tick
            if has_wall_any {
                let now = Instant::now();
                let mut wall_changed = false;
                for we in self.wall_entries.values_mut() {
                    if wall::check_escalation(we) {
                        wall_changed = true;
                    }
                    if !we.is_alive() {
                        wall_changed = true;
                    }
                    if let Some(until) = we.pending_until {
                        if now >= until {
                            we.pending_until = None;
                            wall_changed = true;
                        }
                    }
                }
                if wall_changed {
                    self.refresh_windows(false);
                    self.relayout_and_paint();
                }
            }

            // Periodic low-frequency XKB/network/solar/theme check
            if self.last_sys_poll.elapsed() >= Duration::from_secs(2) {
                self.last_sys_poll = Instant::now();
                self.audio_routes.sync();
                if self.theme_cache.refresh() {
                    self.reload_config_and_theme();
                }
                let mut sys_changed = false;
                if let Some(ref xkb) = self.xkb {
                    let g = xkb.active_group();
                    if g != self.xkb_group {
                        self.xkb_group = g;
                        sys_changed = true;
                    }
                }
                let prev_net = self.network.kind;
                self.network.refresh();
                if self.network.kind != prev_net {
                    sys_changed = true;
                }
                if self.cfg.use_solar_clock {
                    let step = self.cfg.solar_refresh.max(10) as i64;
                    let now_tick = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64
                        / step;
                    if now_tick != self.last_solar_min {
                        self.last_solar_min = now_tick;
                        self.solar_state =
                            Some(SolarState::now(self.solar_loc.0, self.solar_loc.1));
                        sys_changed = true;
                    }
                }
                if sys_changed {
                    self.paint();
                }
            }

            // Periodic 2s removable drives check (USB / SD hot-plug)
            if self.cfg.drives_enabled && self.last_drives_poll.elapsed() >= Duration::from_secs(2) {
                self.last_drives_poll = Instant::now();
                let next_drives = scan_removable_drives();
                if next_drives != self.drives {
                    let presence_changed = next_drives.is_empty() != self.drives.is_empty();
                    self.drives = next_drives;
                    if presence_changed {
                        self.relayout_and_paint();
                        self.write_geometry_atomic();
                    }
                    if self.drives_popup.visible() {
                        if self.drives.is_empty() {
                            self.drives_popup.hide(&self.conn);
                        } else {
                            self.open_drives_flyout();
                        }
                    }
                }
            }

            // Periodic 30s laptop + wireless peripheral battery refresh
            if self.last_battery_poll.elapsed() >= Duration::from_secs(30) {
                self.last_battery_poll = Instant::now();
                self.refresh_device_batteries(true);
                let next_bat = read_battery();
                if next_bat != self.battery {
                    let presence_changed = next_bat.is_some() != self.battery.is_some();
                    self.battery = next_bat;
                    if presence_changed {
                        self.relayout_and_paint();
                    } else {
                        self.paint();
                    }
                    if self.battery_popup.visible() {
                        if let Some(ref b) = self.battery {
                            let pal = self.current_palette();
                            self.battery_popup.brightness = read_backlight_percent();
                            self.battery_popup.paint(
                                &self.conn,
                                self.depth,
                                &mut self.text_engine,
                                b,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                self.ui_style,
                            );
                        }
                    }
                }
            }

            let cal_updated = self.calendar.poll_refresh();
            let (now_clk, _) = format_clock_now(
                &self.cfg.clock_time_fmt,
                &self.cfg.clock_date_fmt,
                self.cfg.clock_seconds,
            );
            if now_clk != self.last_clock_key && self.cfg.show_clock && !self.cfg.use_solar_clock {
                self.paint();
            }
            if self.clock_popup.visible()
                && (cal_updated || self.clock_popup.tick_needs_repaint())
            {
                self.paint_clock_flyout();
            }

            // Live inotify watcher on config.json, shell/theme.json, fonts.json, state files
            if wfd >= 0 && (fds[2].revents & libc::POLLIN) != 0 {
                if let Some(ref mut w) = self.watcher {
                    let changes = w.drain_changes();
                    if !changes.is_empty() {
                        self.refresh_runtime_states();
                        self.reload_config_and_theme();
                    }
                }
            }

            server.poll_once(|msg, _peer| {
                let msg = msg.trim();
                if msg == "PING" {
                    return Some("PONG".into());
                }
                if msg == "QUIT" || msg == "q" {
                    quit_now = true;
                    return Some("OK".into());
                }
                if msg == "WINX" {
                    open_winx_deferred = true;
                    return Some("OK".into());
                }
                if msg == "MIXER" {
                    open_mixer_deferred = true;
                    return Some("OK".into());
                }
                if msg == "RELOAD" {
                    self.reload_config_and_theme();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if msg == "REFRESH" || msg.starts_with("REFRESH ") {
                    self.reload_logo_patterns();
                    if self.cfg.drives_enabled {
                        self.drives = scan_removable_drives();
                    }
                    self.refresh_windows(true);
                    self.relayout_and_paint();
                    self.write_geometry_atomic();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if msg == "REFRESH_WINDOWS" {
                    self.refresh_windows(true);
                    self.relayout_and_paint();
                    self.write_geometry_atomic();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if msg == "HIDE_POPUPS" {
                    self.dismiss_popups();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if msg == "RELEASE_GRABS" || msg.starts_with("RELEASE_GRABS ") {
                    let why = msg.strip_prefix("RELEASE_GRABS").unwrap_or("").trim();
                    active_drag_grab = None;
                    let closed = self.release_grabs(if why.is_empty() { "ipc" } else { why });
                    return Some(json!(closed).to_string());
                }
                if msg == "REFRESH_CALENDAR" {
                    self.calendar.maybe_refresh(true);
                    return Some("OK".into());
                }
                if let Some(out) = msg.strip_prefix("SHOT ") {
                    return match self.save_surface_png(Path::new(out.trim())) {
                        Ok(()) => Some("OK".into()),
                        Err(e) => Some(format!("ERR {e}")),
                    };
                }
                if let Some(idx_s) = msg.strip_prefix("HOVER_TASK ") {
                    if let Ok(idx) = idx_s.trim().parse::<usize>() {
                        self.hover_task = Some(idx);
                        self.hover_part = None;
                        self.hover_tray_idx = None;
                        self.hover_since = Some(Instant::now());
                        self.paint();
                        self.update_hover_popups(true);
                        let _ = self.conn.flush();
                    }
                    return Some("OK".into());
                }
                if let Some(rest) = msg.strip_prefix("TRAY_ADD ") {
                    let mut sp = rest.splitn(2, ' ');
                    let id = sp.next().unwrap_or("tray-item").to_string();
                    let title = sp.next().unwrap_or(&id).to_string();
                    self.sni.inject_test_item(SniItem {
                        service: format!(":test/{id}"),
                        bus: ":test".into(),
                        path: "/StatusNotifierItem".into(),
                        id: id.clone(),
                        title,
                        status: "Active".into(),
                        icon_name: id,
                        icon_theme_path: String::new(),
                        pixmap: None,
                        pid: 0,
                        menu_path: None,
                        item_is_menu: false,
                    });
                    self.sync_sni();
                    self.relayout_and_paint();
                    self.write_geometry_atomic();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if let Some(id) = msg.strip_prefix("TRAY_REMOVE ") {
                    self.sni.remove_test_item(id.trim());
                    self.sync_sni();
                    self.relayout_and_paint();
                    self.write_geometry_atomic();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if let Some(pid_s) = msg.strip_prefix("WALL_BRING ") {
                    if let Ok(pid) = pid_s.trim().parse::<u32>() {
                        if let Some(we) = self.wall_entries.values().find(|w| w.pid == pid).cloned()
                        {
                            let res = self.bring_wall_entry_back(we.xid, we.pid);
                            self.last_wall_action = Some(res);
                        }
                    }
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if let Some(pid_s) = msg.strip_prefix("WALL_FORCE_CLOSE ") {
                    if let Ok(pid) = pid_s.trim().parse::<u32>() {
                        if let Some(we) = self.wall_entries.values_mut().find(|w| w.pid == pid) {
                            let res = wall::force_close_entry(we);
                            self.last_wall_action = Some(res);
                        } else if wall::is_protected_pid(pid) {
                            self.last_wall_action = Some(WallActionResult {
                                action: "force_close".into(),
                                pid,
                                ok: false,
                                refused: true,
                                reason: "protected process".into(),
                                signals: Vec::new(),
                            });
                        }
                        self.refresh_windows(false);
                        self.relayout_and_paint();
                        let _ = self.conn.flush();
                    }
                    return Some("OK".into());
                }
                if let Some(rest) = msg.strip_prefix("LOGO_STATE ") {
                    let mut sp = rest.split_whitespace();
                    if let (Some(name), Some(state)) = (sp.next(), sp.next()) {
                        let secs: u32 = sp.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                        self.set_logo_state(name, state == "on", secs);
                        self.paint();
                        let _ = self.conn.flush();
                    }
                    return Some("OK".into());
                }
                if let Some(id) = msg.strip_prefix("PIN ") {
                    if !id.is_empty() && !self.cfg.pinned.contains(&id.to_string()) {
                        self.cfg.pinned.push(id.to_string());
                        let _ = write_nested_config(
                            &config_path(),
                            "tasks.pinned",
                            json!(self.cfg.pinned),
                        );
                        self.refresh_windows(false);
                        self.relayout_and_paint();
                        let _ = self.conn.flush();
                    }
                    return Some("OK".into());
                }
                if let Some(id) = msg.strip_prefix("UNPIN ") {
                    self.cfg.pinned.retain(|p| p != id);
                    let _ = write_nested_config(
                        &config_path(),
                        "tasks.pinned",
                        json!(self.cfg.pinned),
                    );
                    self.refresh_windows(false);
                    self.relayout_and_paint();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if let Some(n) = msg.strip_prefix("UNREAD ") {
                    let val = n.trim().parse().unwrap_or(0);
                    self.manual_unread = Some(val);
                    self.unread_count = val;
                    self.paint();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if let Some(out) = msg.strip_prefix("WINX_SHOT ") {
                    if let Some(ref mut eng) = self.text_engine {
                        let m = build_winx_menu();
                        let _ = context_menu::save_menu_png(
                            &self.conn,
                            eng,
                            &mut self.icon_loader,
                            &m,
                            Some(12),
                            self.scale,
                            Path::new(out.trim()),
                        );
                    }
                    return Some("OK".into());
                }
                let mut apply_updates: Vec<(String, Value)> = Vec::new();
                let hook_reply = cli::serve_hook(
                    msg,
                    &self.table,
                    || flatten_for_hooks(&self.raw_cfg, &self.table),
                    |k, v| {
                        apply_updates.push((k.to_string(), v));
                        Ok(())
                    },
                    || self.state_map(),
                );
                if let Some(reply) = hook_reply {
                    if !apply_updates.is_empty() {
                        for (k, v) in apply_updates {
                            if k == "size" {
                                let is_small = v.as_str() == Some("small");
                                let _ = write_nested_config(
                                    &config_path(),
                                    "small_buttons",
                                    json!(is_small),
                                );
                                let _ =
                                    write_nested_config(&config_path(), "height", json!("auto"));
                            } else if k == "small_buttons" {
                                let sz = if v.as_bool().unwrap_or(false) {
                                    "small"
                                } else {
                                    "normal"
                                };
                                let _ = write_nested_config(&config_path(), "size", json!(sz));
                                let _ =
                                    write_nested_config(&config_path(), "height", json!("auto"));
                            }
                            let _ = write_nested_config(&config_path(), &k, v);
                        }
                        self.reload_config_and_theme();
                        let _ = self.conn.flush();
                    }
                    return Some(reply);
                }
                Some("ERR unknown command".into())
            });

            if open_winx_deferred {
                if self.cfg.autohide {
                    self.autohide.reveal("winx", true, Instant::now());
                    self.sync_autohide_window(false);
                }
                let anchor_y = if self.cfg.edge == BarEdge::Bottom {
                    (self.bar_rect[1] - 4).max(2)
                } else {
                    self.bar_rect[1] + self.bar_rect[3] + 2
                };
                self.open_winx_menu(self.bar_rect[0] + self.layout.start[0], anchor_y);
            }

            if open_mixer_deferred {
                self.dismiss_popups();
                self.open_volume_flyout();
                self.paint();
            }

            if quit_now {
                break;
            }
        }

        // Clean shutdown: drop grabs, clear XFixes barriers, remove geometry file, release SHM
        drop(active_drag_grab);
        if let Some(ref mut he) = self.hard_edge {
            he.clear_barriers(&self.conn);
        }
        self.dismiss_popups();
        if let Some(sw) = self.autohide_sensor.take() {
            let _ = self.conn.destroy_window(sw);
        }
        self.cursors.release(&self.conn);
        let gpath = geometry_path();
        if let Ok(raw) = fs::read_to_string(&gpath) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if v.get("pid").and_then(|p| p.as_u64()) == Some(std::process::id() as u64) {
                    let _ = fs::remove_file(&gpath);
                }
            }
        }
        self.surface.release(&self.conn);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
    }
}

/// Safe Pass-2 fallback matching reverse-DNS desktop/window IDs (e.g. `org.mozilla.firefox` <->
/// `firefox`) without ever cross-matching distinct hyphenated channels like `google-chrome` vs
/// `google-chrome-canary` or `google-chrome-beta`.
fn pin_matches_rdns_fallback(pin_l: &str, app_id: &str) -> bool {
    if pin_l.is_empty() || app_id.is_empty() {
        return false;
    }
    let pin_tail = pin_l.rsplit('.').next().unwrap_or(pin_l);
    let app_tail = app_id.rsplit('.').next().unwrap_or(app_id);
    if pin_tail == app_tail && (pin_l.contains('.') || app_id.contains('.')) {
        return true;
    }
    false
}

fn pretty_app_name(id: &str) -> String {
    match id {
        "nfua-explorer" => "File Explorer".into(),
        "nfua-settings" => "Settings".into(),
        "nfua-install" => "App Installer".into(),
        "firefox" => "Firefox".into(),
        "nfua-terminal" => "Terminal".into(),
        "nfua-taskmgr" => "Task Manager".into(),
        _ => id.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskbarCli {
    Help,
    Version,
    Hooks,
    Quit,
    Reload,
    Refresh(String),
    WinX,
    Mixer,
    ShutdownDialog(Option<String>),
    LogoState {
        name: String,
        on: bool,
        seconds: u32,
    },
    LogoPatterns {
        json_only: bool,
    },
    LogoCheck(String),
    LogoRender(Vec<String>),
    Windows,
    Pin(String),
    Unpin(String),
    Daemon {
        standalone: bool,
        restart: bool,
    },
}

pub(crate) fn parse_cli_args(args: &[String]) -> Result<TaskbarCli, (i32, String)> {
    if args.is_empty() {
        return Ok(TaskbarCli::Daemon {
            standalone: false,
            restart: false,
        });
    }
    let cmd = args[0].as_str();
    match cmd {
        "--help" | "-h" => Ok(TaskbarCli::Help),
        "--version" | "-V" => {
            if args.len() > 1 {
                return Err((2, format!("{APP}: unexpected argument: {}", args[1])));
            }
            Ok(TaskbarCli::Version)
        }
        "--status" | "--get" | "--set" | "--keys" => Ok(TaskbarCli::Hooks),
        "--quit" => {
            if args.len() > 1 {
                return Err((2, format!("{APP}: unexpected argument: {}", args[1])));
            }
            Ok(TaskbarCli::Quit)
        }
        "--reload" => {
            if args.len() > 1 {
                return Err((2, format!("{APP}: unexpected argument: {}", args[1])));
            }
            Ok(TaskbarCli::Reload)
        }
        "--refresh" => {
            if args.len() > 2 {
                return Err((2, format!("usage: {APP} --refresh [WHAT]")));
            }
            Ok(TaskbarCli::Refresh(args.get(1).cloned().unwrap_or_default()))
        }
        "--winx" => {
            if args.len() > 1 {
                return Err((2, format!("{APP}: unexpected argument: {}", args[1])));
            }
            Ok(TaskbarCli::WinX)
        }
        "--mixer" => {
            if args.len() > 1 {
                return Err((2, format!("{APP}: unexpected argument: {}", args[1])));
            }
            Ok(TaskbarCli::Mixer)
        }
        "--shutdown-dialog" => {
            if args.len() > 2 {
                return Err((2, format!("usage: {APP} --shutdown-dialog [ACTION]")));
            }
            Ok(TaskbarCli::ShutdownDialog(args.get(1).cloned()))
        }
        "--logo-state" => {
            let name = args.get(1).map(String::as_str).unwrap_or("");
            let word = args.get(2).map(String::as_str).unwrap_or("");
            let sec_str = args.get(3).map(String::as_str).unwrap_or("0");
            if args.len() < 3
                || args.len() > 4
                || name.is_empty()
                || name.starts_with("--")
                || !matches!(word, "on" | "off")
            {
                return Err((
                    2,
                    format!("usage: {APP} --logo-state NAME on|off [SECONDS]"),
                ));
            }
            let seconds = sec_str.parse::<u32>().map_err(|_| {
                (
                    2,
                    format!("usage: {APP} --logo-state NAME on|off [SECONDS]"),
                )
            })?;
            Ok(TaskbarCli::LogoState {
                name: name.to_string(),
                on: word == "on",
                seconds,
            })
        }
        "--logo-patterns" => {
            if args.len() > 2 || (args.len() == 2 && args[1] != "--json") {
                return Err((2, format!("usage: {APP} --logo-patterns [--json]")));
            }
            Ok(TaskbarCli::LogoPatterns {
                json_only: args.get(1).map(String::as_str) == Some("--json"),
            })
        }
        "--logo-check" => {
            if args.len() != 2 || args[1].starts_with("--") {
                return Err((2, format!("usage: {APP} --logo-check FILE")));
            }
            Ok(TaskbarCli::LogoCheck(args[1].clone()))
        }
        "--logo-render" => Ok(TaskbarCli::LogoRender(args[1..].to_vec())),
        "--windows" => {
            if args.len() > 1 {
                return Err((2, format!("{APP}: unexpected argument: {}", args[1])));
            }
            Ok(TaskbarCli::Windows)
        }
        "--pin" => {
            if args.len() != 2 || args[1].is_empty() || args[1].starts_with("--") {
                return Err((2, format!("usage: {APP} --pin ID")));
            }
            Ok(TaskbarCli::Pin(args[1].clone()))
        }
        "--unpin" => {
            if args.len() != 2 || args[1].is_empty() || args[1].starts_with("--") {
                return Err((2, format!("usage: {APP} --unpin ID")));
            }
            Ok(TaskbarCli::Unpin(args[1].clone()))
        }
        "--daemon" | "--standalone" | "--restart" => {
            let mut standalone = false;
            let mut restart = false;
            for a in args {
                match a.as_str() {
                    "--daemon" => {}
                    "--standalone" => standalone = true,
                    "--restart" => restart = true,
                    other => {
                        return Err((2, format!("{APP}: unknown option: {other}")));
                    }
                }
            }
            Ok(TaskbarCli::Daemon {
                standalone,
                restart,
            })
        }
        other => Err((2, format!("{APP}: unknown option: {other}"))),
    }
}

fn list_open_windows_json() -> Result<Value, String> {
    let (conn, screen_num) = RustConnection::connect(None).map_err(|_| "no display".to_string())?;
    let root = conn.setup().roots[screen_num].root;
    let atoms = Atoms::intern(&conn)?;

    let client_list: Vec<Window> = conn
        .get_property(false, root, atoms.client_list, AtomEnum::WINDOW, 0, 256)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default();
    let active_win: Window = conn
        .get_property(false, root, atoms.active_window, AtomEnum::WINDOW, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().and_then(|mut it| it.next()))
        .unwrap_or(0);

    let mut out = Vec::new();
    for w in client_list {
        let pid = conn
            .get_property(false, w, atoms.wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .unwrap_or(0);
        let cls_parts: Vec<String> = conn
            .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|rep| {
                rep.value
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect()
            })
            .unwrap_or_default();
        let instance = cls_parts.first().cloned().unwrap_or_default();
        let wm_class = cls_parts.get(1).cloned().unwrap_or_else(|| instance.clone());
        let title = conn
            .get_property(false, w, atoms.wm_name, atoms.utf8_string, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .filter(|r| !r.value.is_empty())
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .unwrap_or_default();
        let pr = program_of(pid, &wm_class, &instance, &title, w == active_win);
        out.push(json!({
            "process": pr.process,
            "exe": pr.exe,
            "wm_class": pr.wm_class,
            "instance": pr.instance,
            "title": pr.title,
            "pid": pr.pid,
            "front": pr.front,
        }));
    }
    Ok(Value::Array(out))
}

// ---------------------------------------------------------------------------
// Entrypoint & Front-End CLI Hooks
// ---------------------------------------------------------------------------

/// Ways to leave offered by the Shut Down box: menu id, label, what it does, question before an
/// action named on the command line.
const LEAVE_CHOICES: [(&str, &str, Leave, &str); 3] = [
    ("sign_out", "Sign out", Leave::Logout, "Sign out of this session?"),
    ("restart", "Restart", Leave::Reboot, "Restart this PC?"),
    ("shutdown", "Shut down", Leave::Poweroff, "Shut down this PC?"),
];

fn leave_choice(word: &str) -> Option<&'static (&'static str, &'static str, Leave, &'static str)> {
    let id = match word {
        "logoff" | "logout" | "signout" | "sign-out" => "sign_out",
        "reboot" => "restart",
        "poweroff" | "halt" | "power-off" => "shutdown",
        other => other,
    };
    LEAVE_CHOICES.iter().find(|c| c.0 == id)
}

/// `--shutdown-dialog [ACTION]`: a box in the middle of the screen. Nothing happens without a click.
fn shutdown_dialog(action: Option<&str>) {
    // SAFETY: back to the default action; the bar's own handler only sets a flag nobody reads here.
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
        libc::signal(libc::SIGINT, libc::SIG_DFL);
    }
    let Ok((conn, screen)) = x11rb::connect(None) else { return };
    let Some(mut text) = TextEngine::new(None) else { return };
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen);
    let root = &conn.setup().roots[screen];
    let chosen = if let Some(&(_, label, how, question)) = action.and_then(leave_choice) {
        let opts = nfua_common_rs::dialogs::ConfirmOpts {
            title: label,
            heading: question,
            body: "This closes all open programs. Save your work first.",
            confirm_label: label,
            cancel_label: "Cancel",
            danger: false,
        };
        let light = theme::current_theme().shell_mode == ThemeMode::Light;
        nfua_common_rs::dialogs::show_confirm_dialog(
            &conn, screen, root.root, &mut text, scale, light, &opts, &mut || {},
        )
        .then_some(how)
    } else {
        let mut icons = IconLoader::new();
        let mut items: Vec<MenuItem> = LEAVE_CHOICES.iter().map(|c| MenuItem::action(c.0, c.1)).collect();
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("cancel", "Cancel"));
        let at = |len: u16, menu: f32| ((f32::from(len) - menu * scale) / 2.0) as i32;
        let (x, y) = (at(root.width_in_pixels, 160.0), at(root.height_in_pixels, 130.0));
        context_menu::show_context_menu(&conn, screen, &mut text, &mut icons, &items, x, y, scale, None)
            .and_then(|id| leave_choice(&id))
            .map(|c| c.2)
    };
    if let Some(how) = chosen {
        let _ = session::leave_session(how);
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
    install_signals();
    let args: Vec<String> = env::args().skip(1).collect();
    let parsed = match parse_cli_args(&args) {
        Ok(c) => c,
        Err((code, msg)) => {
            eprintln!("{msg}");
            std::process::exit(code);
        }
    };

    let table = key_table();
    let sock = socket_path();
    let cfg_path = config_path();

    let (standalone, restart) = match parsed {
        TaskbarCli::Help => {
            println!(
                "Usage: nfua-taskbar-rs [--daemon | --standalone | --restart | --reload | \
                 --refresh [WHAT] | --winx | --mixer | --shutdown-dialog [ACTION] | \
                 --logo-state NAME on|off [SECONDS] | --logo-patterns [--json] | \
                 --logo-check FILE | --logo-render ... | --windows | --pin ID | --unpin ID | \
                 --status | --get KEY | --set KEY VAL | --keys [--json] | --quit | --version]"
            );
            return;
        }
        TaskbarCli::Version => {
            println!("nfua-taskbar-rs {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        TaskbarCli::Hooks => {
            let mut out = io::stdout();
            let mut err = io::stderr();
            let code = cli::run_hooks(
                &args,
                APP,
                &table,
                Some(&sock),
                &cfg_path,
                false,
                || {
                    let mut m = Map::new();
                    m.insert("running".into(), json!(false));
                    m.insert("config".into(), json!(cfg_path.to_string_lossy()));
                    m.insert("socket".into(), json!(sock.to_string_lossy()));
                    m
                },
                || None,
                &mut out,
                &mut err,
            )
            .unwrap_or(2);
            std::process::exit(code);
        }
        TaskbarCli::Quit => {
            let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
            return;
        }
        TaskbarCli::Reload => {
            let _ = ipc::ask(&sock, "RELOAD", Duration::from_secs(2));
            return;
        }
        TaskbarCli::Refresh(what) => {
            let cmd = if what.is_empty() {
                "REFRESH".to_string()
            } else {
                format!("REFRESH {what}")
            };
            let _ = ipc::ask(&sock, &cmd, Duration::from_secs(2));
            return;
        }
        TaskbarCli::WinX => {
            let _ = ipc::ask(&sock, "WINX", Duration::from_secs(2));
            return;
        }
        TaskbarCli::Mixer => {
            if !matches!(
                ipc::ask(&sock, "MIXER", Duration::from_secs(2)),
                ipc::AskResult::Reply(_)
            ) && !is_dryrun()
            {
                let _ = Command::new("nfua-sound")
                    .args(["--tab", "playback"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
            return;
        }
        TaskbarCli::ShutdownDialog(choice) => {
            if !is_dryrun() && !lockwatch::is_session_locked() {
                shutdown_dialog(choice.as_deref());
            }
            return;
        }
        TaskbarCli::LogoState { name, on, seconds } => {
            let word = if on { "on" } else { "off" };
            let cmd = if seconds > 0 {
                format!("LOGO_STATE {name} {word} {seconds}")
            } else {
                format!("LOGO_STATE {name} {word}")
            };
            let _ = ipc::ask(&sock, &cmd, Duration::from_secs(2));
            return;
        }
        TaskbarCli::LogoPatterns { json_only } => {
            let path = logo_patterns_path();
            let (data, err) = match read_patterns_file(&path) {
                Ok(d) => (d, None),
                Err(e) => (LogoPatternsFile::default(), Some(e)),
            };
            let val = if json_only {
                Value::Array(listing_json(&data))
            } else {
                json!({
                    "file": path.to_string_lossy(),
                    "error": err,
                    "patterns": listing_json(&data),
                })
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into())
            );
            return;
        }
        TaskbarCli::LogoCheck(file) => match read_patterns_file(Path::new(&file)) {
            Ok(data) => {
                println!(
                    "ok: {} patterns, {} rules",
                    data.patterns.len(),
                    data.rules.len()
                );
                return;
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        TaskbarCli::LogoRender(rest) => {
            let raw = common_cfg::read(&cfg_path);
            let cfg = TaskbarConfig::from_raw(&raw);
            let accent = theme::hex_to_rgb(&theme::current_theme().accent).unwrap_or(DEFAULT_ACCENT);
            let (code, text) = cli_logo_render(&rest, &cfg.logo_pattern, &cfg.logo_colours, accent);
            if code == 0 {
                println!("{text}");
            } else {
                eprintln!("{text}");
            }
            std::process::exit(code);
        }
        TaskbarCli::Windows => match list_open_windows_json() {
            Ok(v) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&v).unwrap_or_else(|_| "[]".into())
                );
                return;
            }
            Err(e) => {
                eprintln!("{APP}: {e}");
                std::process::exit(1);
            }
        },
        TaskbarCli::Pin(id) => {
            let _ = ipc::ask(&sock, &format!("PIN {id}"), Duration::from_secs(2));
            return;
        }
        TaskbarCli::Unpin(id) => {
            let _ = ipc::ask(&sock, &format!("UNPIN {id}"), Duration::from_secs(2));
            return;
        }
        TaskbarCli::Daemon {
            standalone,
            restart,
        } => (standalone, restart),
    };

    if restart {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(120));
    }
    let _lock = if standalone {
        None
    } else {
        let lock_path = PathBuf::from(format!("{}.lock", sock.to_string_lossy()));
        match InstanceLock::acquire_at(&lock_path, Duration::from_secs(1)) {
            Ok(Some(l)) => Some(l),
            Ok(None) => return,
            Err(e) => {
                eprintln!("{APP}: lock error: {e}");
                std::process::exit(1);
            }
        }
    };

    let mut server = match LineServer::bind(&sock) {
        Ok(Some(s)) => s,
        Ok(None) => return,
        Err(e) => {
            eprintln!("{APP}: cannot bind {}: {e}", sock.display());
            std::process::exit(1);
        }
    };

    let mut daemon = match TaskbarDaemon::new(table) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{APP}: init failed: {e}");
            std::process::exit(1);
        }
    };

    daemon.run_daemon(&mut server);
}

/// Resolve `nfua-search-ui`'s single-instance IPC socket path (matching `nfua-search-ui-rs`).
fn search_flyout_socket_path() -> PathBuf {
    let rdir = env::var("NFUA_SEARCH_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(paths::runtime_dir);
    for var in ["NFUA_SEARCH_FLYOUT_SOCKET", "NFUA_SEARCH_FLYOUT_SERVER"] {
        if let Ok(s) = env::var(var) {
            if !s.is_empty() {
                return if s.starts_with('/') {
                    PathBuf::from(s)
                } else {
                    rdir.join(format!("{s}.sock"))
                };
            }
        }
    }
    let uid = paths::real_uid();
    rdir.join(format!("nfua-search-flyout-{uid}.sock"))
}

/// Compute the exact root-screen physical rectangle `[x, y, w, h]` of the drawn taskbar search pill,
/// matching `render_bar_pixels` 1:1 in both Modern and Classic styles.
fn compute_search_pill_root_rect(
    bar_rect: [i32; 4],
    sr: [i32; 4],
    cfg: &TaskbarConfig,
    scale: f32,
) -> [i32; 4] {
    let [bx, by, bw, bh] = sr;
    let modern = cfg.style == BarStyle::Modern;
    let p = |l: i32| (l as f32 * scale).round() as i32;
    let edge_px = p(1).max(1);
    let show_bar_hairline = modern || cfg.running_button_plate || cfg.accent;
    let top_inset = if show_bar_hairline && cfg.edge == BarEdge::Bottom {
        edge_px
    } else {
        0
    };
    let inset_y = if modern { p(7) } else { top_inset };
    let box_y = by + inset_y;
    let box_h = (bh - inset_y * if modern { 2 } else { 1 }).max(p(20));
    let (pill_x, pill_w) = if modern {
        (bx + p(2), (bw - p(4)).max(p(20)))
    } else {
        (bx, bw.max(p(20)))
    };
    [
        bar_rect[0] + pill_x,
        bar_rect[1] + box_y,
        pill_w,
        box_h,
    ]
}

#[cfg(test)]
mod tests {

    #[test]
    fn quick_second_click_minimizes_with_live_active_state() {
        let tw = |active: bool, minimized: bool| TrackedWindow {
            win: 0x400_0001,
            app_id: "demo".into(),
            title: "Demo".into(),
            pid: 42,
            active,
            urgent: false,
            minimized,
            icon: None,
        };
        // Cached snapshot still says "inactive" (refresh pending), but the WM already made it
        // active: the quick 2nd click must minimize.
        assert_eq!(
            single_window_click_action(&tw(false, false), Some(0x400_0001), Some(false)),
            TaskClickAction::Minimize
        );
        // Cached says active, but another window is active now: never minimize it.
        assert_eq!(
            single_window_click_action(&tw(true, false), Some(0x500_0002), Some(false)),
            TaskClickAction::Activate
        );
        // No active window at all.
        assert_eq!(
            single_window_click_action(&tw(true, false), Some(0), Some(false)),
            TaskClickAction::Activate
        );
        // Active but minimized (iconified keeps focus on some WMs): restore, not minimize.
        assert_eq!(
            single_window_click_action(&tw(false, false), Some(0x400_0001), Some(true)),
            TaskClickAction::Activate
        );
        // Live query failed: fall back to the cached snapshot.
        assert_eq!(single_window_click_action(&tw(true, false), None, None), TaskClickAction::Minimize);
        assert_eq!(single_window_click_action(&tw(false, false), None, None), TaskClickAction::Activate);
    }

    use super::*;
    use crate::battery::read_battery_in;
    use crate::config::{compute_bar_rect, compute_horizontal_layout, compute_layout};
    use crate::desktop_launch::{parse_desktop_exec, resolve_app_command_in};
    use crate::glyphs::logo_grid_geometry;
    use crate::palette::{compute_accent_palette, TaskbarColors};
    use crate::solar::{zone_coords, ZONE_TAB};
    use crate::sysinfo::format_clock_tm;

    #[test]
    fn test_r13_zero_gap_search_box_and_modern_center_layout() {
        let mut raw = Map::new();
        raw.insert("style".into(), json!("classic"));
        raw.insert("alignment".into(), json!("left"));
        raw.insert("search".into(), json!({"mode": "box", "box_width": 300}));
        let cfg = TaskbarConfig::from_raw(&raw);
        let lay = compute_horizontal_layout(&cfg, 3840, 80, 2.0, 4, 0, false);
        let search = lay.search.expect("search box rect must exist");
        assert_eq!(
            search[0],
            lay.start[0] + lay.start[2],
            "R13 violation: search box must touch Start button with 0 px gap!"
        );
        assert_eq!(search[2], 600);

        let mut mraw = Map::new();
        mraw.insert("style".into(), json!("modern"));
        mraw.insert("alignment".into(), json!("center"));
        let mcfg = TaskbarConfig::from_raw(&mraw);
        assert_eq!(mcfg.height_logical, 48);
        let mlay = compute_horizontal_layout(&mcfg, 3840, 96, 2.0, 4, 0, false);
        assert!(
            mlay.start[0] > 1000 && mlay.start[0] < 2000,
            "modern centered start.x should be near horizontal center, got {}",
            mlay.start[0]
        );
    }

    #[test]
    fn test_exact_python_right_cluster_widths_at_200_hidpi() {
        let cfg = TaskbarConfig::from_raw(&Map::new());
        let lay = compute_horizontal_layout(&cfg, 3840, 80, 2.0, 4, 0, false);
        assert_eq!(lay.start, [0, 0, 100, 80]);
        assert_eq!(lay.search, Some([100, 0, 96, 80]));
        assert_eq!(lay.taskview, Some([196, 0, 96, 80]));
        assert_eq!(lay.peek, [3828, 0, 12, 80]);
        assert_eq!(lay.actioncenter, Some([3734, 0, 94, 80]));
        assert_eq!(lay.clock, Some([3578, 0, 156, 80]));
        assert_eq!(lay.layout_ind, Some([3512, 0, 66, 80]));
        assert_eq!(lay.volume, Some([3464, 0, 48, 80]));
        assert_eq!(lay.network, Some([3416, 0, 48, 80]));
    }

    #[test]
    fn test_live_color_resolution_dark_light_custom_and_accent() {
        let none_cols = TaskbarColors::default();
        // 1. Dark Classic default = #101010
        let p_dark = ResolvedPalette::resolve(
            ThemeMode::Dark,
            BarStyle::Classic,
            false,
            (0x00, 0x78, 0xd7),
            None,
            &none_cols,
        );
        assert_eq!(p_dark.bar_bg, (0x10, 0x10, 0x10));

        // 2. Light Classic default = #eeeeee (clean crisp light taskbar)
        let p_light = ResolvedPalette::resolve(
            ThemeMode::Light,
            BarStyle::Classic,
            false,
            (0x00, 0x78, 0xd7),
            None,
            &none_cols,
        );
        assert_eq!(p_light.bar_bg, (0xee, 0xee, 0xee));
        assert_ne!(p_dark.bar_bg, p_light.bar_bg);

        // 3. User's live config bug: accent=true + colors.accent=#000000 MUST yield pitch black, NOT blue!
        let mut black_acc = TaskbarColors::default();
        black_acc.accent = Some((0x00, 0x00, 0x00));
        let p_black = ResolvedPalette::resolve(
            ThemeMode::Dark,
            BarStyle::Modern,
            true,
            (0x00, 0x78, 0xd7),
            None,
            &black_acc,
        );
        assert_eq!(p_black.bar_bg, (0x00, 0x00, 0x00));

        // 4. accent=true + colors.accent=None follows shell accent #0078d7 -> deep blue tint!
        let p_blue = ResolvedPalette::resolve(
            ThemeMode::Dark,
            BarStyle::Modern,
            true,
            (0x00, 0x78, 0xd7),
            None,
            &none_cols,
        );
        assert!(p_blue.bar_bg.2 > p_blue.bar_bg.0 + 40, "expected blue tint, got {:?}", p_blue.bar_bg);
        // Hover on blue bar must be translucent blue-tinted overlay, NOT opaque grey!
        assert!(p_blue.hover_bg.2 > p_blue.hover_bg.0 + 30);

        // 5. Explicit colors.background always wins over everything!
        let mut custom_bg = TaskbarColors::default();
        custom_bg.background = Some((0x22, 0x44, 0x11));
        let p_custom = ResolvedPalette::resolve(
            ThemeMode::Dark,
            BarStyle::Classic,
            true,
            (0x00, 0x78, 0xd7),
            None,
            &custom_bg,
        );
        assert_eq!(p_custom.bar_bg, (0x22, 0x44, 0x11));

        // 6. WCAG contrast check on compute_accent_palette
        let ap = compute_accent_palette((0x10, 0x7c, 0x10), false);
        assert_eq!(ap.ink, (255, 255, 255));
    }

    #[test]
    fn test_classic_vs_modern_sizes_and_left_vs_center_math() {
        for (style, size, expected_h) in [
            ("classic", "small", 30),
            ("classic", "normal", 40),
            ("classic", "large", 52),
            ("modern", "small", 30),
            ("modern", "normal", 48),
            ("modern", "large", 60),
        ] {
            let mut raw = Map::new();
            raw.insert("style".into(), json!(style));
            raw.insert("size".into(), json!(size));
            let cfg = TaskbarConfig::from_raw(&raw);
            assert_eq!(cfg.height_logical, expected_h, "mismatch for {style}/{size}");
        }

        // Left vs Center alignment
        let mut raw_l = Map::new();
        raw_l.insert("style".into(), json!("classic"));
        raw_l.insert("alignment".into(), json!("left"));
        let lay_l = compute_horizontal_layout(&TaskbarConfig::from_raw(&raw_l), 3840, 80, 2.0, 5, 0, false);
        assert_eq!(lay_l.start[0], 0);

        let mut raw_c = Map::new();
        raw_c.insert("style".into(), json!("classic"));
        raw_c.insert("alignment".into(), json!("center"));
        let lay_c = compute_horizontal_layout(&TaskbarConfig::from_raw(&raw_c), 3840, 80, 2.0, 5, 0, false);
        assert!(lay_c.start[0] > 1200);
        // Must never overlap right-hand tray!
        let last_task = lay_c.task_rects.last().unwrap();
        assert!(last_task[0] + last_task[2] <= lay_c.tray[0]);
    }

    #[test]
    fn test_all_four_edge_struts_and_nearest_edge_snap() {
        let mon = [0, 0, 3840, 2160];
        let scr = (3840, 2160);

        // Bottom
        let (p_bot, l_bot) = compute_struts(BarEdge::Bottom, [0, 2080, 3840, 80], mon, scr, false);
        assert_eq!(p_bot, [0, 0, 0, 80, 0, 0, 0, 0, 0, 0, 0, 3839]);
        assert_eq!(l_bot, Some([0, 0, 0, 80]));

        // Top
        let (p_top, l_top) = compute_struts(BarEdge::Top, [0, 0, 3840, 80], mon, scr, false);
        assert_eq!(p_top, [0, 0, 80, 0, 0, 0, 0, 0, 0, 3839, 0, 0]);
        assert_eq!(l_top, Some([0, 0, 80, 0]));

        // Left
        let (p_left, l_left) = compute_struts(BarEdge::Left, [0, 0, 160, 2160], mon, scr, false);
        assert_eq!(p_left, [160, 0, 0, 0, 0, 2159, 0, 0, 0, 0, 0, 0]);
        assert_eq!(l_left, Some([160, 0, 0, 0]));

        // Right
        let (p_right, l_right) = compute_struts(BarEdge::Right, [3680, 0, 160, 2160], mon, scr, false);
        assert_eq!(p_right, [0, 160, 0, 0, 0, 0, 0, 2159, 0, 0, 0, 0]);
        assert_eq!(l_right, Some([0, 160, 0, 0]));

        // Autohide reserves zero strut
        let (p_auto, l_auto) = compute_struts(BarEdge::Bottom, [0, 2080, 3840, 80], mon, scr, true);
        assert_eq!(p_auto, [0; 12]);
        assert_eq!(l_auto, Some([0; 4]));

        // Diagonal-triangle edge snap (move.py 1:1)
        assert_eq!(nearest_edge(1920, 2100, mon), BarEdge::Bottom);
        assert_eq!(nearest_edge(1920, 40, mon), BarEdge::Top);
        assert_eq!(nearest_edge(50, 1080, mon), BarEdge::Left);
        assert_eq!(nearest_edge(3800, 1080, mon), BarEdge::Right);
    }

    #[test]
    fn test_xdnd_hover_to_raise_state_machine_and_desktop_drop() {
        let mut st = XdndHoverState::new(400);
        let t0 = Instant::now();
        st.on_enter(42, true);
        st.on_position(42, XdndTarget::TaskButton(1), t0);
        assert_eq!(st.poll_due(t0 + Duration::from_millis(200)), None);
        assert_eq!(
            st.poll_due(t0 + Duration::from_millis(410)),
            Some(XdndAction::SpringTask(1))
        );
        // Does not fire twice on the same button
        assert_eq!(st.poll_due(t0 + Duration::from_millis(900)), None);

        // Moving to peek strip triggers ShowDesktop after 500ms
        let t1 = t0 + Duration::from_secs(1);
        st.on_position(42, XdndTarget::Peek, t1);
        assert_eq!(st.poll_due(t1 + Duration::from_millis(300)), None);
        assert_eq!(
            st.poll_due(t1 + Duration::from_millis(520)),
            Some(XdndAction::ShowDesktop)
        );

        // Leaving cancels any pending dwell
        let t2 = t1 + Duration::from_secs(1);
        st.on_position(42, XdndTarget::TaskButton(2), t2);
        st.on_leave();
        assert_eq!(st.poll_due(t2 + Duration::from_secs(2)), None);

        // .desktop URI list parser
        let pins = parse_desktop_pins_from_uri_list(
            "file:///usr/share/applications/nfua-explorer.desktop\r\nfile:///tmp/photo.png\n",
        );
        assert_eq!(pins, vec!["nfua-explorer".to_string()]);
    }

    #[test]
    fn test_solar_math_zone_lookup_and_clock_mode_switch() {
        // Noon UTC at 50N, 24E on summer solstice (2026-06-21 10:00 UTC)
        let st = SolarState::compute(49.84, 24.03, 1782036000.0);
        assert!(st.day, "should be daytime at 10:00 UTC in +2/+3 timezone");
        assert!(st.elevation > 40.0, "summer sun elevation should be > 40 deg, got {}", st.elevation);
        assert!(st.today_rise.is_some() && st.today_set.is_some());
        assert!(st.daylight_sec.unwrap() > 14.0 * 3600.0);
        assert!(!st.countdown_hm().is_empty());
        assert!(st.event_text().starts_with("Sunset ") || st.event_text().starts_with("Sunrise "));

        // Real zone1970.tab lookup
        if Path::new(ZONE_TAB).is_file() {
            let coords = zone_coords("Europe/Kyiv", ZONE_TAB)
                .or_else(|| zone_coords("Europe/London", ZONE_TAB));
            assert!(coords.is_some(), "expected zone1970.tab lookup to succeed");
        }

        // Switching items between clock and solarclock
        let base = config::default_items();
        let to_solar = switched_clock_items(&base, "solarclock");
        assert!(to_solar.contains(&"solarclock".to_string()));
        assert!(!to_solar.contains(&"clock".to_string()));
        let back = switched_clock_items(&to_solar, "clock");
        assert!(back.contains(&"clock".to_string()));
        assert!(!back.contains(&"solarclock".to_string()));
    }

    #[test]
    fn test_stream_icon_names_and_desktop_entry_lookup() {
        assert_eq!(
            stream_icon_names("/opt/x/browser", "Sample Browser", "web-runtime"),
            ["browser", "Sample Browser", "sample-browser", "web-runtime"]
        );
        assert_eq!(stream_icon_names("python3", "player", ""), ["player"]);
        assert!(stream_icon_names("", " ", "").is_empty());

        let dir = env::temp_dir().join(format!("nfua-stream-icons-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for (file, body) in [
            ("org.sample.browser", "Name=Sample Browser\nExec=/opt/b/browser-stable %U\nIcon=browser-icon"),
            ("voice", "Name=Voice\nExec=voice-app --x\nIcon=voice-icon\nStartupWMClass=VoiceWin"),
            ("plain", "Name=Plain\nExec=plain"),
        ] {
            let text = format!("[Desktop Entry]\n{body}\n[Desktop Action new]\nIcon=wrong\n");
            fs::write(dir.join(format!("{file}.desktop")), text).unwrap();
        }
        let dirs = [dir.clone()];
        let find = |names: &[&str]| {
            desktop_icon_in(&names.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &dirs)
        };
        assert_eq!(find(&["browser", "Sample Browser"]).as_deref(), Some("browser-icon"));
        assert_eq!(find(&["Voice-App"]).as_deref(), Some("voice-icon"));
        assert_eq!(find(&["voicewin"]).as_deref(), Some("voice-icon"));
        assert_eq!(find(&["plain", "unknown", ""]), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_low_res_tray_pixmap_prefers_themed_icon() {
        let item = |id: &str, name: &str, px: u32| SniItem {
            service: String::new(),
            bus: String::new(),
            path: String::new(),
            id: id.into(),
            title: String::new(),
            status: "Active".into(),
            icon_name: name.into(),
            icon_theme_path: String::new(),
            pixmap: Some(IconRgba {
                w: px,
                h: px,
                rgba: vec![7; (px * px * 4) as usize],
            }),
            pid: 0,
            menu_path: None,
            item_is_menu: false,
        };
        // Runs the resolver against a fake theme; returns (first red byte, size, names asked for).
        let run = |it: &SniItem, target: u32, min: u32, theme: &[&str]| {
            let mut asked: Vec<String> = Vec::new();
            let ic = resolve_sni_icon_with(it, target, min, &mut |key, px| {
                asked.push(key.to_string());
                theme.contains(&key).then(|| IconRgba {
                    w: px,
                    h: px,
                    rgba: vec![200; (px * px * 4) as usize],
                })
            })
            .unwrap();
            (ic.rgba[0], ic.w, asked)
        };

        // 22x22 with an empty name: resolved through the id, the "-tray" and the dashed variant.
        let (v, w, _) = run(&item("SampleApp", "", 22), 32, 32, &["sampleapp"]);
        assert_eq!((v, w), (200, 32));
        let (v, _, _) = run(&item("SampleApp", "", 22), 32, 32, &["sampleapp-tray"]);
        assert_eq!(v, 200);
        let (v, _, _) = run(&item("Sample App", "", 22), 32, 32, &["sample-app"]);
        assert_eq!(v, 200);
        // An explicit icon name wins over the id, and the id never replaces a named status icon.
        let (v, _, asked) = run(&item("sampleapp", "app-busy", 22), 32, 32, &["app-busy"]);
        assert_eq!((v, asked), (200, vec!["app-busy".to_string()]));
        let (v, w, _) = run(&item("sampleapp", "app-busy", 22), 32, 32, &["sampleapp"]);
        assert_eq!((v, w), (7, 32));
        // Nothing in the theme: upscaled pixmap, not the generic executable icon.
        let (v, w, _) = run(&item("x", "", 22), 32, 32, &["application-x-executable"]);
        assert_eq!((v, w), (7, 32));

        // 32x32 live pixmap: kept verbatim, the theme is never asked.
        let live = item("sampleapp", "", 32);
        let ic = resolve_sni_icon_with(&live, 32, 32, &mut |_, _| panic!("theme lookup")).unwrap();
        assert_eq!(ic.rgba, live.pixmap.as_ref().unwrap().rgba);
        // ... also for the larger drag ghost (36 px) at 200 %, and own live icons at 250 %.
        let (v, w, asked) = run(&live, 36, 32, &["sampleapp"]);
        assert_eq!((v, w, asked.len()), (7, 36, 0));
        let (v, _, asked) = run(&item("nfua-taskmgr", "", 32), 40, 40, &["nfua-taskmgr"]);
        assert_eq!((v, asked.len()), (7, 0));
    }

    #[test]
    fn test_tray_drop_slot_index_and_indicator_position() {
        // Three 48 px cells right of a chevron at x = 952 (200 % scale, 80 px bar, 4 px drop bar).
        let chev = [952, 0, 48, 80];
        let row = [[1000, 0, 48, 80], [1048, 0, 48, 80], [1096, 0, 48, 80]];
        for (lx, gap, bar_x) in [
            (1001, 0, 998),
            (1024, 0, 998),
            (1025, 1, 1046),
            (1072, 1, 1046),
            (1073, 2, 1094),
            (1121, 3, 1142),
            (1400, 3, 1142),
        ] {
            assert_eq!(tray_drop_gap(&row, lx, 40, false), gap, "lx={lx}");
            assert_eq!(
                tray_drop_indicator_rect(&row, gap, chev, false, 4),
                [bar_x, 0, 4, 80],
                "lx={lx}"
            );
        }
        // No visible icon yet: directly after the chevron.
        assert_eq!(tray_drop_gap(&[], 1010, 40, false), 0);
        assert_eq!(tray_drop_indicator_rect(&[], 0, chev, false, 4), [998, 0, 4, 80]);

        // Vertical bar, one column: horizontal line between rows.
        let col = [[0, 500, 80, 48], [0, 548, 80, 48]];
        assert_eq!(tray_drop_gap(&col, 40, 530, true), 1);
        assert_eq!(tray_drop_indicator_rect(&col, 1, [0, 452, 80, 48], true, 4), [0, 546, 80, 4]);
        assert_eq!(tray_drop_indicator_rect(&col, 2, [0, 452, 80, 48], true, 4), [0, 594, 80, 4]);
        // Vertical bar, two columns: reading order.
        let grid = [[0, 500, 48, 48], [48, 500, 48, 48], [0, 548, 48, 48]];
        assert_eq!(tray_drop_gap(&grid, 30, 510, true), 1);
        assert_eq!(tray_drop_gap(&grid, 10, 560, true), 2);
        assert_eq!(tray_drop_indicator_rect(&grid, 1, [0, 452, 96, 48], true, 4), [46, 500, 4, 48]);

        // The icon lands exactly in the marked gap, from overflow and when reordering on the bar.
        assert_eq!(tray_landing_index(2, None), 2);
        assert_eq!(tray_landing_index(2, Some(0)), 1);
        assert_eq!(tray_landing_index(1, Some(2)), 1);
        let ids: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();
        let (mut shown, mut order) = (Some(ids.clone()), ids.clone());
        let idx = tray_landing_index(2, Some(0));
        apply_tray_move(&ids, &ids, &[], &mut shown, &mut order, "a", true, Some(idx));
        assert_eq!(order, vec!["b", "a", "c"]);
    }

    #[test]
    fn test_tray_drag_hide_show_reorder_persistence() {
        let all = vec!["steam".into(), "obs".into(), "clip".into()];
        let mut shown: Option<Vec<String>> = Some(vec!["steam".into(), "obs".into(), "clip".into()]);
        let mut order: Vec<String> = vec!["steam".into(), "obs".into(), "clip".into()];

        // 1. Drag "obs" to overflow -> hidden!
        apply_tray_move(
            &all,
            &["steam".into(), "obs".into(), "clip".into()],
            &[],
            &mut shown,
            &mut order,
            "obs",
            false,
            None,
        );
        assert_eq!(shown.as_deref(), Some(&["steam".into(), "clip".into()][..]));

        // 2. Drag "clip" before "steam" on bar -> reordered!
        apply_tray_move(
            &all,
            &["steam".into(), "clip".into()],
            &["obs".into()],
            &mut shown,
            &mut order,
            "clip",
            true,
            Some(0),
        );
        assert_eq!(order[0], "clip");
        assert_eq!(order[1], "steam");

        // 3. Drag "obs" out of overflow back onto bar at index 1 -> shown!
        apply_tray_move(
            &all,
            &["clip".into(), "steam".into()],
            &["obs".into()],
            &mut shown,
            &mut order,
            "obs",
            true,
            Some(1),
        );
        assert!(shown.as_ref().unwrap().contains(&"obs".to_string()));
        assert_eq!(order, vec!["clip", "obs", "steam"]);
    }

    #[test]
    fn test_desktop_exec_resolution_and_field_code_stripping() {
        let parsed = parse_desktop_exec("\"/usr/bin/python3\" /opt/nfua/explorer/run.py --open %U %f").unwrap();
        assert_eq!(parsed.0, "/usr/bin/python3");
        assert_eq!(parsed.1, vec!["/opt/nfua/explorer/run.py", "--open"]);

        let tmp = env::temp_dir().join(format!("nfua-rust-lab-desk-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);
        fs::write(
            tmp.join("nfua-explorer.desktop"),
            "[Desktop Entry]\nType=Application\nName=File Explorer\nExec=env FOO=1 /usr/local/bin/my-explorer --window %F\nStartupWMClass=NfuaExplorer\n",
        )
        .unwrap();
        let got = resolve_app_command_in("nfua-explorer", &[tmp.clone()]).unwrap();
        assert_eq!(got.0, "env");
        assert_eq!(got.1, vec!["FOO=1", "/usr/local/bin/my-explorer", "--window"]);
        let by_class = resolve_app_command_in("nfuaexplorer", &[tmp.clone()]).unwrap();
        assert_eq!(by_class.0, "env");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_settings_cross_audit_keys_and_clock_formats() {
        let table = key_table();
        for key in [
            "tasks.combine",
            "tasks.badges",
            "tasks.this_workspace_only",
            "tasks.super_number_keys",
            "peek.use_peek",
            "drives.enabled",
            "drives.autoplay",
            "clock.time",
            "clock.date",
            "clock.week_start",
            "colors.accent",
            "colors.background",
            "accent",
            "edge",
            "rows",
            "vertical_width",
            "solarclock.lat",
            "solarclock.lon",
        ] {
            assert!(table.get(key).is_some(), "missing Settings-contract key: {key}");
        }

        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = 126; // 2026
        tm.tm_mon = 11; // Dec
        tm.tm_mday = 2;
        tm.tm_wday = 3; // Wed
        tm.tm_hour = 14;
        tm.tm_min = 5;
        tm.tm_sec = 9;
        let (t12, d_short) = format_clock_tm(&tm, "%I:%M %p", "%a %d %b", false);
        assert_eq!(t12, "02:05 PM");
        assert_eq!(d_short, "Wed 02 Dec");
        let (t24s, d_iso) = format_clock_tm(&tm, "%H:%M", "%Y-%m-%d", true);
        assert_eq!(t24s, "14:05:09");
        assert_eq!(d_iso, "2026-12-02");
    }

    #[test]
    fn test_layout_never_panics_on_tiny_bars_or_odd_sizes() {
        let mut cfg = TaskbarConfig::from_raw(&Map::new());
        // Icon bigger than the button: the shrink clamp's min > max must not panic.
        cfg.task_icon_size = cfg.task_btn_w + 40;
        for (w, h, n) in [(1, 1, 50), (0, 0, 3), (40, 80, 200), (3840, 80, 500), (200, 30, 7)] {
            for scale in [0.5_f32, 1.0, 2.0] {
                let _ = compute_layout(&cfg, w, h, scale, n, 9, true, true);
            }
        }
        for edge in ["left", "right", "top"] {
            let mut raw = Map::new();
            raw.insert("edge".into(), json!(edge));
            let c = TaskbarConfig::from_raw(&raw);
            let _ = compute_layout(&c, 1, 1, 2.0, 40, 9, true, true);
        }
    }

    #[test]
    fn test_corrupt_config_values_fall_back_safely() {
        let raw: Map<String, Value> = serde_json::from_str(
            r#"{"height": -99999, "rows": 1e300, "tasks": {"drag_threshold": "x", "hover_delay_ms": -5},
                "start": {"glow_strength": 1e9}, "clock": {"week_start": 99}, "edge": 7,
                "items": [1, null, {}], "tray": {"pitch": 9999999999999}}"#,
        )
        .unwrap();
        let cfg = TaskbarConfig::from_raw(&raw);
        assert!(cfg.rows >= 1 && cfg.rows <= 4);
        assert!((0..=6).contains(&cfg.clock_week_start));
        let bar = compute_bar_rect(&cfg, 3840, 2160, 2.0);
        assert!(bar[2] > 0 && bar[3] > 0);
    }

    #[test]
    fn test_vertical_left_edge_layout() {
        let mut raw = Map::new();
        raw.insert("edge".into(), json!("left"));
        let cfg = TaskbarConfig::from_raw(&raw);
        let bar = compute_bar_rect(&cfg, 3840, 2160, 2.0);
        assert_eq!(bar, [0, 0, 164, 2160]);
        let lay = compute_layout(&cfg, bar[2], bar[3], 2.0, 3, 2, true, false);
        assert_eq!(lay.start, [0, 0, 164, 80]);
        assert_eq!(lay.task_rects.len(), 3);
        assert!(lay.chevron.is_some());
        assert_eq!(lay.peek, [0, 2148, 164, 12]);
    }

    #[test]
    fn test_start_logo_1_4_1_exact_grid_and_no_default_tooltip() {
        assert_eq!(logo_grid_geometry(32), (2, 8, 2));
        assert_eq!(logo_grid_geometry(48), (3, 12, 3));
        let cfg = TaskbarConfig::from_raw(&Map::new());
        assert!(cfg.start_tooltip.is_empty(), "Start tooltip must be disabled by default!");
    }

    #[test]
    fn test_context_menu_and_clock_menu_match_spec() {
        let cfg = TaskbarConfig::from_raw(&Map::new());
        let empty = build_taskbar_empty_menu(&cfg, false, false);
        let labels: Vec<&str> = empty
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => Some(label.as_str()),
                MenuItem::Separator => None,
            })
            .collect();
        for want in [
            "Search",
            "Show Task View button",
            "Show the desktop",
            "Task Manager",
            "Lock the taskbar",
            "Taskbar size",
            "Taskbar style",
            "Icon position",
            "Running app indicator",
            "Customize notification area icons...",
            "Turn system icons on or off",
            "Taskbar settings",
        ] {
            assert!(labels.contains(&want), "missing menu item: {want}");
        }
        // Task Manager sits right above Taskbar settings at the bottom, separated cleanly above.
        let n = empty.len();
        assert!(n >= 3);
        assert!(matches!(empty[n - 3], MenuItem::Separator));
        assert!(matches!(
            &empty[n - 2],
            MenuItem::Action { id, label, .. } if id == "task_mgr" && label == "Task Manager"
        ));
        assert!(matches!(
            &empty[n - 1],
            MenuItem::Action { id, label, .. } if id == "taskbar_settings" && label == "Taskbar settings"
        ));

        let clk = build_clock_menu(&cfg, false, false);
        let clk_labels: Vec<&str> = clk
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => Some(label.as_str()),
                MenuItem::Separator => None,
            })
            .collect();
        assert!(clk_labels.contains(&"Solar clock"));
        assert!(clk_labels.contains(&"System clock and calendar"));
        assert!(clk_labels.contains(&"Show seconds"));
        assert!(clk_labels.contains(&"Adjust date/time"));
        assert!(clk_labels.contains(&"Open Clock"));
    }

    #[test]
    fn test_r25_wall_protected_pid_and_tooltip() {
        assert_eq!(WALL_TOOLTIP, "Window hidden — process still running");
        assert!(wall::is_protected_pid(1), "PID 1 must always be protected");
        assert!(
            wall::is_protected_pid(std::process::id()),
            "Taskbar own PID must always be protected"
        );
        let gi = wall::classify_game(0, "steam_app_730");
        assert!(gi.is_game);
        assert_eq!(gi.steam_app_id.as_deref(), Some("730"));
        assert!(wall::is_resident_shell_daemon(0, "nfua-settings"));
        assert!(!wall::is_resident_shell_daemon(0, "steam_app_730"));
    }

    #[test]
    fn test_r25_task_button_menu_has_bring_back_and_force_close() {
        let we = WallEntry {
            xid: 1234,
            pid: 999999,
            starttime: 42,
            comm: "game".into(),
            app_id: "steam_app_730".into(),
            title: "Counter-Strike 2".into(),
            icon: None,
            is_game: true,
            game_reason: "wm_class:steam_app".into(),
            steam_app_id: Some("730".into()),
            pending_until: None,
            kill_escalate_at: None,
        };
        let btn = TaskButton {
            id: "steam_app_730".into(),
            title: "Counter-Strike 2".into(),
            pinned: false,
            windows: Vec::new(),
            wall_entry: Some(we),
            active: false,
            urgent: false,
            icon: None,
            wall_dot_rect: None,
        };
        assert!(btn.is_withdrawn());
        assert_eq!(btn.hover_tooltip().as_deref(), Some(WALL_TOOLTIP));
        let menu = build_task_button_menu(&btn);
        let labels: Vec<&str> = menu
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        assert!(labels.contains(&"Bring back"));
        assert!(labels.contains(&"Force close"));
    }

    #[test]
    fn test_laptop_battery_detection_and_desktop_auto_hide() {
        let base = env::temp_dir().join(format!("nfua-rust-lab-bat-{}", std::process::id()));
        let empty_ps = base.join("desktop_ps");
        let laptop_ps = base.join("laptop_ps");
        let _ = fs::create_dir_all(&empty_ps);
        let _ = fs::create_dir_all(laptop_ps.join("BAT0"));
        let _ = fs::create_dir_all(laptop_ps.join("AC"));

        // Desktop PC (no BAT*) -> None -> battery icon hidden in layout!
        assert!(read_battery_in(&empty_ps).is_none());
        let cfg = TaskbarConfig::from_raw(&Map::new());
        let desk_lay = compute_layout(&cfg, 3840, 80, 2.0, 2, 0, false, false);
        assert!(desk_lay.battery.is_none());

        // Laptop (BAT0 + AC online, 72%, Charging) -> Some(BatteryInfo) -> battery icon shown!
        fs::write(laptop_ps.join("BAT0/type"), "Battery\n").unwrap();
        fs::write(laptop_ps.join("BAT0/present"), "1\n").unwrap();
        fs::write(laptop_ps.join("BAT0/status"), "Charging\n").unwrap();
        fs::write(laptop_ps.join("BAT0/energy_now"), "36000000\n").unwrap();
        fs::write(laptop_ps.join("BAT0/energy_full"), "50000000\n").unwrap();
        fs::write(laptop_ps.join("BAT0/power_now"), "14000000\n").unwrap();
        fs::write(laptop_ps.join("AC/type"), "Mains\n").unwrap();
        fs::write(laptop_ps.join("AC/online"), "1\n").unwrap();

        let info = read_battery_in(&laptop_ps).expect("expected laptop battery");
        assert_eq!(info.percent, 72);
        assert_eq!(info.state, ChargeState::Charging);
        assert!(info.plugged);
        assert_eq!(info.minutes, Some(60));
        assert!(info.describe().contains("72%"));
        assert!(info.describe().contains("until full"));

        let lap_lay = compute_layout(&cfg, 3840, 80, 2.0, 2, 0, false, true);
        assert!(lap_lay.battery.is_some());
        let bmenu = build_battery_menu(&cfg);
        assert!(bmenu.len() >= 3);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_dbus_menu_to_items_conversion() {
        let raw = vec![
            DbusMenuItem {
                id: 434,
                label: "Dota 2".into(),
                enabled: true,
                is_separator: false,
                checked: None,
                children: vec![],
            },
            DbusMenuItem {
                id: 435,
                label: "Ultra plan".into(),
                enabled: false,
                is_separator: false,
                checked: None,
                children: vec![],
            },
            DbusMenuItem {
                id: 439,
                label: String::new(),
                enabled: false,
                is_separator: true,
                checked: None,
                children: vec![],
            },
            DbusMenuItem {
                id: 440,
                label: "Auto-start".into(),
                enabled: true,
                is_separator: false,
                checked: Some(true),
                children: vec![],
            },
            DbusMenuItem {
                id: 441,
                label: "Status".into(),
                enabled: true,
                is_separator: false,
                checked: None,
                children: vec![DbusMenuItem {
                    id: 442,
                    label: "Online".into(),
                    enabled: true,
                    is_separator: false,
                    checked: Some(true),
                    children: vec![],
                }],
            },
        ];
        let items = dbus_menu_to_items(&raw);
        assert_eq!(items.len(), 5);
        assert!(matches!(
            &items[0],
            MenuItem::Action { id, label, enabled: true, mark: MenuMark::None, .. }
            if id == "dbusmenu:434" && label == "Dota 2"
        ));
        assert!(matches!(
            &items[1],
            MenuItem::Action { id, label, enabled: false, .. }
            if id == "dbusmenu:435" && label == "Ultra plan"
        ));
        assert!(matches!(items[2], MenuItem::Separator));
        assert!(matches!(
            &items[3],
            MenuItem::Action { id, mark: MenuMark::Check, .. }
            if id == "dbusmenu:440"
        ));
        assert!(matches!(
            &items[4],
            MenuItem::Submenu { label, items: sub, .. }
            if label == "Status" && sub.len() == 1
        ));
    }

    #[test]
    fn test_taskbar_dbus_hooks_interface_contract() {
        use crate::dbus_hooks::{
            hooks_method_signatures, taskbar_dbus_names, DEFAULT_APP_ID, DEFAULT_OBJECT_PATH,
            HOOKS_IFACE,
        };
        assert_eq!(DEFAULT_APP_ID, "io.github.nfuaos.Taskbar");
        assert_eq!(DEFAULT_OBJECT_PATH, "/io/github/nfuaos/Taskbar");
        assert_eq!(HOOKS_IFACE, "io.github.nfuaos.Taskbar.Hooks");

        let (app_id, path, iface) = taskbar_dbus_names();
        assert_eq!(path, format!("/{}", app_id.replace('.', "/")));
        assert_eq!(iface, format!("{app_id}.Hooks"));

        let sigs = hooks_method_signatures();
        assert!(sigs.contains(&("Status", "", "s")));
        assert!(sigs.contains(&("Get", "s", "(bs)")));
        assert!(sigs.contains(&("Set", "ss", "(bs)")));
        assert!(sigs.contains(&("SetMany", "s", "(bs)")));
        assert!(sigs.contains(&("LogoState", "ssu", "(bs)")));
        assert!(sigs.contains(&("ReleaseGrabs", "s", "as")));
    }

    #[test]
    fn test_taskbar_autohide_state_transitions_and_sensor() {
        use crate::autohide::{HIDE_MS, SENSOR_PX, SHOW_MS};

        let mon = [0, 0, 3840, 2160];
        let shown_rect = [0, 2080, 3840, 80];

        assert_eq!(
            AutoHideState::sensor_rect(mon, BarEdge::Bottom),
            [0, 2160 - SENSOR_PX, 3840, SENSOR_PX]
        );
        assert_eq!(
            AutoHideState::sensor_rect(mon, BarEdge::Top),
            [0, 0, 3840, SENSOR_PX]
        );
        assert_eq!(
            AutoHideState::sensor_rect(mon, BarEdge::Left),
            [0, 0, SENSOR_PX, 2160]
        );
        assert_eq!(
            AutoHideState::sensor_rect(mon, BarEdge::Right),
            [3840 - SENSOR_PX, 0, SENSOR_PX, 2160]
        );

        let t0 = Instant::now();
        let mut ah = AutoHideState::new(true);
        assert!(ah.is_fully_hidden());
        assert!(!ah.shown);
        assert_eq!(ah.bar_position(shown_rect, mon, BarEdge::Bottom)[1], 2159);

        // Edge hover reveals smoothly
        ah.entered(t0);
        assert!(ah.shown);
        assert!(ah.inside);
        let t_mid = t0 + Duration::from_millis(SHOW_MS / 2);
        assert!(ah.tick(t_mid, false));
        assert!(ah.offset > 0.0 && ah.offset < 1.0);
        let t_done = t0 + Duration::from_millis(SHOW_MS + 10);
        assert!(ah.tick(t_done, false));
        assert!((ah.offset - 0.0).abs() < 0.001);
        assert_eq!(ah.bar_position(shown_rect, mon, BarEdge::Bottom), shown_rect);

        // Pointer leaves -> stays shown while busy (e.g. open flyout)
        ah.left(t_done);
        assert!(!ah.inside);
        let t_busy = t_done + Duration::from_millis(HIDE_MS + 10);
        ah.tick(t_busy, true);
        assert!(ah.shown, "must stay visible while flyout/menu is busy");

        // Once no longer busy -> hides after HIDE_MS + SHOW_MS
        let t_hide_start = t_busy + Duration::from_millis(HIDE_MS + 10);
        assert!(ah.tick(t_hide_start, false));
        assert!(!ah.shown);
        let t_hidden = t_hide_start + Duration::from_millis(SHOW_MS + 10);
        assert!(ah.tick(t_hidden, false));
        assert!(ah.is_fully_hidden());
    }

    #[test]
    fn test_taskbar_cli_flags_and_unknown_rejection() {
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| (*x).to_string()).collect() };

        assert_eq!(parse_cli_args(&s(&["--version"])), Ok(TaskbarCli::Version));
        assert_eq!(parse_cli_args(&s(&["--windows"])), Ok(TaskbarCli::Windows));
        assert_eq!(parse_cli_args(&s(&["--mixer"])), Ok(TaskbarCli::Mixer));
        assert_eq!(
            parse_cli_args(&s(&["--refresh"])),
            Ok(TaskbarCli::Refresh(String::new()))
        );
        assert_eq!(
            parse_cli_args(&s(&["--logo-patterns", "--json"])),
            Ok(TaskbarCli::LogoPatterns { json_only: true })
        );
        assert_eq!(
            parse_cli_args(&s(&["--logo-check", "/tmp/p.json"])),
            Ok(TaskbarCli::LogoCheck("/tmp/p.json".into()))
        );
        assert_eq!(
            parse_cli_args(&s(&["--logo-state", "mic", "on", "30"])),
            Ok(TaskbarCli::LogoState {
                name: "mic".into(),
                on: true,
                seconds: 30,
            })
        );
        assert_eq!(
            parse_cli_args(&s(&["--logo-state", "mic", "off"])),
            Ok(TaskbarCli::LogoState {
                name: "mic".into(),
                on: false,
                seconds: 0,
            })
        );

        // Invalid --logo-state arguments exit 2
        assert_eq!(
            parse_cli_args(&s(&["--logo-state", "mic", "maybe"])).map_err(|(c, _)| c),
            Err(2)
        );
        assert_eq!(
            parse_cli_args(&s(&["--logo-state", "mic", "on", "notanumber"])).map_err(|(c, _)| c),
            Err(2)
        );

        // Unknown flags exit 2 (never silently start daemon!)
        assert_eq!(
            parse_cli_args(&s(&["--totally-unknown-flag"])).map_err(|(c, _)| c),
            Err(2)
        );
        assert_eq!(
            parse_cli_args(&s(&["--daemon", "--bogus"])).map_err(|(c, _)| c),
            Err(2)
        );
    }

    #[test]
    fn test_jump_list_desktop_actions_xbel_and_window_arrangement() {
        use crate::jump::{parse_desktop_jump_info, recent_files_from_xbel_text};

        let desktop = "\
[Desktop Entry]
Name=Code Editor
Exec=/usr/bin/code-editor %F
MimeType=text/plain;text/x-rust;
Actions=new-window;private;

[Desktop Action new-window]
Name=New Window
Icon=window-new
Exec=/usr/bin/code-editor --new-window

[Desktop Action private]
Name=Empty Workspace
Exec=/usr/bin/code-editor --empty
";
        let info = parse_desktop_jump_info(desktop);
        assert_eq!(info.name, "Code Editor");
        assert_eq!(info.exe_base, "code-editor");
        assert_eq!(info.actions.len(), 2);
        assert_eq!(info.actions[0].name, "New Window");
        assert_eq!(info.actions[1].name, "Empty Workspace");

        let xbel = r#"<?xml version="1.0" encoding="UTF-8"?>
<xbel version="1.0"
      xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks"
      xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info">
  <bookmark href="file:///tmp/alpha%20notes.txt" added="2026-12-01T10:00:00Z" modified="2026-12-01T12:00:00Z">
    <info><metadata>
      <mime:mime-type type="text/plain"/>
      <bookmark:applications>
        <bookmark:application name="Code Editor" exec="&apos;code-editor&apos; %u" modified="2026-12-01T12:00:00Z"/>
      </bookmark:applications>
    </metadata></info>
  </bookmark>
  <bookmark href="file:///tmp/beta.rs" added="2026-12-02T10:00:00Z" modified="2026-12-02T14:00:00Z">
    <info><metadata>
      <mime:mime-type type="text/x-rust"/>
      <bookmark:applications>
        <bookmark:application name="Code Editor" exec="code-editor %f" modified="2026-12-02T14:00:00Z"/>
      </bookmark:applications>
    </metadata></info>
  </bookmark>
</xbel>"#;
        let rec = recent_files_from_xbel_text(
            xbel,
            &["code-editor", &info.name],
            &info.exe_base,
            &info.mime_types,
            6,
            false,
        );
        assert_eq!(rec.len(), 2);
        assert_eq!(rec[0].name, "beta.rs"); // newest first!
        assert_eq!(rec[1].name, "alpha notes.txt"); // %20 decoded!

        // Build task button menu with jump list
        let btn = TaskButton {
            id: "code-editor".into(),
            title: "Code Editor".into(),
            pinned: true,
            windows: Vec::new(),
            wall_entry: None,
            active: false,
            urgent: false,
            icon: None,
            wall_dot_rect: None,
        };
        let menu = build_task_button_menu_with_jump(&btn, &info.actions, &rec);
        assert!(menu.iter().any(|m| matches!(m, MenuItem::Action { id, label, .. } if id == "jump_recent:0" && label == "beta.rs")));
        assert!(menu.iter().any(|m| matches!(m, MenuItem::Action { id, label, .. } if id == "jump_action:0" && label == "New Window")));

        // Window Arrangement geometry calculations
        let wa = [0, 0, 1920, 1040];
        let casc = compute_arrange_rects(ArrangeKind::Cascade, 3, wa, 1.0);
        assert_eq!(casc.len(), 3);
        // Front window (idx 0) has largest offset, back window (idx 2) starts at (0, 0)
        assert_eq!(casc[2][0], 0);
        assert_eq!(casc[2][1], 0);
        assert_eq!(casc[0][0], 60);
        assert_eq!(casc[0][1], 60);

        let stacked = compute_arrange_rects(ArrangeKind::Stacked, 2, wa, 1.0);
        assert_eq!(stacked, vec![[0, 0, 1920, 520], [0, 520, 1920, 520]]);

        let side = compute_arrange_rects(ArrangeKind::SideBySide, 2, wa, 1.0);
        assert_eq!(side, vec![[0, 0, 960, 1040], [960, 0, 960, 1040]]);

        // Empty taskbar menu includes arrange items + optional undo, with Task Manager above Taskbar settings
        let cfg = TaskbarConfig::from_raw(&Map::new());
        let empty = build_taskbar_empty_menu_with_undo(
            &cfg,
            false,
            false,
            Some(ArrangeKind::Cascade.undo_label()),
        );
        assert!(empty.iter().any(|m| matches!(m, MenuItem::Action { id, .. } if id == "arrange_cascade")));
        assert!(empty.iter().any(|m| matches!(m, MenuItem::Action { id, .. } if id == "arrange_stacked")));
        assert!(empty.iter().any(|m| matches!(m, MenuItem::Action { id, .. } if id == "arrange_side")));
        assert!(empty.iter().any(|m| matches!(m, MenuItem::Action { id, .. } if id == "arrange_undo")));
        let n = empty.len();
        assert!(matches!(&empty[n - 2], MenuItem::Action { id, .. } if id == "task_mgr"));
        assert!(matches!(&empty[n - 1], MenuItem::Action { id, .. } if id == "taskbar_settings"));
    }

    #[test]
    fn test_logo_patterns_rules_drives_and_hwkeys() {
        use crate::hwkeys::{
            is_hardware_keysym, XK_XF86_AUDIO_NEXT, XK_XF86_AUDIO_RAISE_VOLUME,
            XK_XF86_MON_BRIGHTNESS_UP,
        };
        use crate::logo_patterns::{check_patterns_json, render_logo_rgba, WindowProgram};

        // Logo patterns validation & rule matching
        let raw = json!({
            "version": 1,
            "patterns": {
                "gaming": {
                    "name": "Gaming Red",
                    "squares": ["#ff0000", "off", "#ff0000", "off", "#ffd400", "off", "#ff0000", "off", "#ff0000"],
                    "off": "hidden",
                    "glow": {"colour": "#ff0000", "strength": 75, "size": 90},
                    "anim": "pulse",
                    "period_ms": 1800
                }
            },
            "rules": [
                {"program": {"by": "wm_class", "value": "hero-game"}, "when": "front", "pattern": "gaming", "enabled": true}
            ]
        });
        let checked = check_patterns_json(&raw).expect("valid logo-patterns.json");
        assert_eq!(checked.patterns.len(), 1);
        assert_eq!(checked.rules.len(), 1);

        let bg_prog = WindowProgram {
            wm_class: "Hero-Game".into(),
            front: false,
            ..Default::default()
        };
        assert_eq!(winning_rule(&checked, &[bg_prog]), None);

        let fg_prog = WindowProgram {
            wm_class: "Hero-Game".into(),
            front: true,
            ..Default::default()
        };
        assert_eq!(
            winning_rule(&checked, &[fg_prog]),
            Some((0, "gaming".to_string()))
        );

        // Strict 90° sharp corners render (every rendered corner pixel of square 0 is opaque!)
        let pat = checked.patterns.get("gaming").unwrap();
        let rgba = render_logo_rgba(pat, 32, false, (0x00, 0x78, 0xd7), "all", "mono");
        let (m, sq, _gap) = logo_grid_geometry(32);
        let corner_alpha = |x: i32, y: i32| rgba[((y * 32 + x) as usize) * 4 + 3];
        assert_eq!(corner_alpha(m, m), 255);
        assert_eq!(corner_alpha(m + sq - 1, m), 255);
        assert_eq!(corner_alpha(m, m + sq - 1), 255);
        assert_eq!(corner_alpha(m + sq - 1, m + sq - 1), 255);

        // Hardware keys classification
        assert_eq!(
            classify_hardware_keysym(XK_XF86_AUDIO_RAISE_VOLUME),
            Some(HardwareKeyAction::VolumeUp)
        );
        assert_eq!(
            classify_hardware_keysym(XK_XF86_MON_BRIGHTNESS_UP),
            Some(HardwareKeyAction::Replay)
        );
        assert_eq!(
            classify_hardware_keysym(XK_XF86_AUDIO_NEXT),
            Some(HardwareKeyAction::Replay)
        );
        assert!(is_hardware_keysym(XK_XF86_MON_BRIGHTNESS_UP));
        assert!(!is_hardware_keysym(0x0041)); // 'A'

        let cfg = TaskbarConfig::from_raw(&Map::new());
        // The tray slot exists only while a drive is connected, on horizontal and vertical bars
        for (w, h) in [(3840, 80), (80, 2160)] {
            let mut cfg = cfg.clone();
            if h > w {
                cfg.edge = BarEdge::Left;
            }
            let slot = |has| compute_layout_with_drives(&cfg, w, h, 2.0, 2, 0, false, false, has).drives;
            assert!(slot(true).is_some());
            assert!(slot(false).is_none());
        }
    }

    #[test]
    fn test_search_pill_root_rect_modern_and_classic() {
        let mut mraw = Map::new();
        mraw.insert("style".into(), json!("modern"));
        mraw.insert("search".into(), json!({"mode": "box", "box_width": 300}));
        let mcfg = TaskbarConfig::from_raw(&mraw);
        let bar_rect = [0, 2064, 3840, 96];
        let sr = [104, 0, 600, 96];
        // Modern @ 200%: inset_y = 14px top & bottom, horizontal inset = 4px left & right
        assert_eq!(
            compute_search_pill_root_rect(bar_rect, sr, &mcfg, 2.0),
            [108, 2078, 592, 68]
        );

        let mut craw = Map::new();
        craw.insert("style".into(), json!("classic"));
        craw.insert("search".into(), json!({"mode": "box", "box_width": 300}));
        let ccfg = TaskbarConfig::from_raw(&craw);
        let cbar_rect = [0, 2080, 3840, 80];
        let csr = [96, 0, 600, 80];
        // Classic bottom @ 200%: flush horizontally, respects hairline top_inset (2px if plate on, 0 otherwise)
        let [rx, ry, rw, rh] = compute_search_pill_root_rect(cbar_rect, csr, &ccfg, 2.0);
        assert_eq!(rx, 96);
        assert_eq!(rw, 600);
        assert!(ry >= 2080 && ry + rh == 2160);
    }

    #[test]
    fn test_chrome_and_chrome_canary_never_cross_match() {
        assert!(!pin_matches_rdns_fallback("google-chrome-canary", "google-chrome"));
        assert!(!pin_matches_rdns_fallback("google-chrome", "google-chrome-canary"));
        assert!(!pin_matches_rdns_fallback("google-chrome-beta", "google-chrome"));
        assert!(pin_matches_rdns_fallback("firefox", "org.mozilla.firefox"));
        assert!(pin_matches_rdns_fallback("org.mozilla.firefox", "firefox"));
    }

    #[test]
    fn test_flyout_focus_moves_only_to_real_app_windows() {
        let ours = [0x200000, 0x200003];
        let clients = [0x600010, 0x600020];
        // Focus in a managed app window, or in a child of one: another app took it.
        assert!(focus_moved_to_other_app(&[0x600010], &ours, &clients));
        assert!(focus_moved_to_other_app(&[0x600099, 0x600020], &ours, &clients));
        // None / PointerRoot / root / the WM's own fallback window / our windows: not an app.
        assert!(!focus_moved_to_other_app(&[x11rb::NONE], &ours, &clients));
        assert!(!focus_moved_to_other_app(&[FOCUS_POINTER_ROOT], &ours, &clients));
        assert!(!focus_moved_to_other_app(&[], &ours, &clients));
        assert!(!focus_moved_to_other_app(&[0x600033], &ours, &clients));
        assert!(!focus_moved_to_other_app(&[0x200003], &ours, &clients));
        // Without a window manager (no client list) only clicks close a flyout.
        assert!(!focus_moved_to_other_app(&[0x600010], &ours, &[]));
    }

    #[test]
    fn test_flyout_focus_restore_target() {
        let root = 0x100;
        let ours = [0x200000, 0x200003];
        // The app that had the focus gets it back.
        assert_eq!(focus_to_restore(0x600010, root, &ours), 0x600010);
        // Nothing usable before: PointerRoot (never our own, now closed, flyout).
        assert_eq!(focus_to_restore(x11rb::NONE, root, &ours), FOCUS_POINTER_ROOT);
        assert_eq!(focus_to_restore(root, root, &ours), FOCUS_POINTER_ROOT);
        assert_eq!(focus_to_restore(0x200003, root, &ours), FOCUS_POINTER_ROOT);
        assert_eq!(focus_to_restore(FOCUS_POINTER_ROOT, root, &ours), FOCUS_POINTER_ROOT);
    }

    #[test]
    fn test_flyouts_listen_for_keys_and_focus() {
        let m = crate::popup::flyout_key_events();
        assert!(m.contains(EventMask::KEY_PRESS));
        assert!(m.contains(EventMask::FOCUS_CHANGE));
        // Every click-opened flyout (overflow, clock, volume, battery, drives) selects them.
        let src = include_str!("popup.rs");
        assert_eq!(src.matches("| flyout_key_events(),").count(), 5);
    }

    #[test]
    fn test_tray_icon_pulled_off_the_bar_cancels() {
        // Released over neither a bar slot nor the overflow: cancel, nothing moves.
        assert!(tray_drop_is_cancel(false, None));
        // A bar slot or the overflow (chevron / panel) is a real drop.
        assert!(!tray_drop_is_cancel(false, Some(0)));
        assert!(!tray_drop_is_cancel(false, Some(3)));
        assert!(!tray_drop_is_cancel(true, None));
    }

    #[test]
    fn test_point_in_rect_edges() {
        let r = [10, 20, 30, 40];
        assert!(point_in_rect(r, 10, 20));
        assert!(point_in_rect(r, 39, 59));
        assert!(!point_in_rect(r, 40, 30));
        assert!(!point_in_rect(r, 20, 60));
        assert!(!point_in_rect(r, 9, 30));
    }
}
