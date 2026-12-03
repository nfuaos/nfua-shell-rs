//! `nfua-startmenu-rs`: 1:1 Drop-in Rust NFUA OS Start Menu
//! (Classic 2-Pane + Beta 1.3 R36 Modern Grid + 2x2 Pinned Folders + Instant Search).
//!
//! - Exact Classic 2-column layout (Dark + Light + Black left-pane, 1-device-px borders,
//!   4-stop glass split power button, All Programs with category icons & bottom-pinned NFUA OS Links)
//! - Exact Beta 1.3 R36 Modern Grid (rounded search bar, Pinned app grid + 2x2 folder previews,
//!   inline folder popover with rename/ungroup, drag-to-reorder & drag-to-group, Full-grid toggle,
//!   collapsible local Recent row, expandable All apps, 5-button Footer + user avatar)
//! - Zero-flicker MIT-SHM rendering (`ShmSurface::release()` + `trim_heap()` on hide -> < 8 MB idle RSS)
//! - `< 10 ms` instant show, HiDPI desktop-themed Xcursors (`"xterm"` over search), `WheelCoalescer`,
//!   `ClipboardManager` (Ctrl+C/V/X), `show_context_menu_with_expose`, RAII grab guards,
//!   US + Ukrainian Cyrillic typing, R17 live inotify reload, and fail-closed `LockWatch`.

mod catalog;
mod flyout;
mod gfx;
mod render_classic;
mod render_modern;
mod settings;
mod x11_input;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::session;
use nfua_common_rs::shm_surface::{
    self, create_popup_window, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN,
    XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode, UiStyle};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xdnd::{XdndEvent, XdndTarget};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, EventMask, InputFocus, StackMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::catalog::{
    app_has_sub, load_control_panel, load_pins, load_usage, local_search, make_pin,
    merge_searchd_and_local, notify_searchd_opened, ordered_home_apps_from, pin_id_for,
    query_searchd, read_recent_files, record_usage, scan_desktop_apps, spawn_desktop_exec,
    spawn_desktop_exec_as_admin, suggest_folder_name, xdg_application_dirs, xdg_icon_dirs,
    ControlPanelEntry, DesktopAction, DesktopApp, IconCache, InotifyDirSet, RecentFile, Rgb,
    SearchHit,
};
use crate::flyout::{
    build_app_jump_list_flyout, build_control_panel_flyout, build_folder_flyout,
    build_power_flyout, build_recent_items_flyout, layout_flyout, paint_flyout, FlyoutAction,
    FlyoutKind, HoverController, HoverTrigger, OpenFlyout, PendingHoverOp, PowerRun, POWER_DEFS,
};
use crate::gfx::{apply_rounded_shape_mask, search_char_index_at_x, SearchTextMetrics};
use crate::render_classic::{paint_classic, HitAction, HitBox, HitCursor, PageMode};
use crate::render_modern::{paint_modern, ModernDragVisual};
use crate::settings::{
    add_to_folder, classic_preset_spec, compute_window_rect, config_path, display_user_raw,
    group_into_folder, home_dir, is_dryrun, key_table, move_tile_to_front, pinned_folders_to_json,
    pins_dir, power_refused, read_corner_radius, remove_from_folder, rename_folder, reorder_tile,
    resolve_modern_tiles, sanitize_pinned_folders, socket_path, taskbar_geometry_path,
    ungroup_folder, write_state_file, MenuLayout, MenuSettings, ModernTileEntry, PinnedFolder,
    SizePreset, APP,
};
use crate::x11_input::{ActiveInputGrab, KeyboardLayoutMap, XK_BACKSPACE, XK_KP_ENTER};

const GRAB_RETRY_MS: u64 = 30;
const LAUNCH_GRACE_MS: u64 = 200;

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

#[cfg(test)]
fn build_power_menu_items(exclude_key: Option<&str>) -> Vec<MenuItem> {
    let mut items = Vec::new();
    let mut had_first = false;
    for d in POWER_DEFS {
        if Some(d.key) == exclude_key || !d.first_group {
            continue;
        }
        items.push(MenuItem::action(format!("pwr:{}", d.key), d.label));
        had_first = true;
    }
    let second: Vec<_> = POWER_DEFS
        .iter()
        .filter(|d| Some(d.key) != exclude_key && !d.first_group)
        .collect();
    if had_first && !second.is_empty() {
        items.push(MenuItem::Separator);
    }
    for d in second {
        let it = MenuItem::action(format!("pwr:{}", d.key), d.label);
        items.push(if d.key == "shutdown" { it.with_danger() } else { it });
    }
    items
}

// ---------------------------------------------------------------------------
// Search Box Text Editing & Selection State (US + Ukrainian Layout Independent)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SearchBoxState {
    pub text: String,
    pub cursor: usize,
    pub sel_anchor: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchEditEffect {
    Unchanged,
    SelectionOrCursorChanged,
    TextChanged,
}

impl SearchBoxState {
    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn has_selection(&self) -> bool {
        self.sel_anchor.is_some_and(|a| a != self.cursor)
    }

    pub fn selection_range(&self) -> Option<(usize, usize)> {
        let a = self.sel_anchor?;
        if a == self.cursor {
            None
        } else if a < self.cursor {
            Some((a, self.cursor))
        } else {
            Some((self.cursor, a))
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let (a, b) = self.selection_range()?;
        Some(self.text.chars().skip(a).take(b - a).collect())
    }

    pub fn select_all(&mut self) -> bool {
        let n = self.char_len();
        if n == 0 {
            return false;
        }
        let changed = self.sel_anchor != Some(0) || self.cursor != n;
        self.sel_anchor = Some(0);
        self.cursor = n;
        changed
    }

    pub fn clear(&mut self) -> bool {
        if self.text.is_empty() && self.cursor == 0 && self.sel_anchor.is_none() {
            return false;
        }
        self.text.clear();
        self.cursor = 0;
        self.sel_anchor = None;
        true
    }

    pub fn set_text(&mut self, s: String) {
        self.cursor = s.chars().count();
        self.text = s;
        self.sel_anchor = None;
    }

    pub fn collapse_to_end(&mut self) -> bool {
        let n = self.char_len();
        let changed = self.sel_anchor.is_some() || self.cursor != n;
        self.sel_anchor = None;
        self.cursor = n;
        changed
    }

    fn replace_range(&mut self, a: usize, b: usize, ins: &str) {
        let chars: Vec<char> = self.text.chars().collect();
        let a = a.min(chars.len());
        let b = b.min(chars.len()).max(a);
        let mut out = String::with_capacity(self.text.len() + ins.len());
        for &c in &chars[..a] {
            out.push(c);
        }
        out.push_str(ins);
        for &c in &chars[b..] {
            out.push(c);
        }
        self.text = out;
        self.cursor = a + ins.chars().count();
        self.sel_anchor = None;
    }

    pub fn replace_selection_or_insert(&mut self, ins: &str) {
        let (a, b) = self.selection_range().unwrap_or((self.cursor, self.cursor));
        self.replace_range(a, b, ins);
    }

    fn word_jump(&self, mut pos: usize, dir: isize) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let n = chars.len();
        if dir < 0 {
            while pos > 0 && !chars[pos - 1].is_alphanumeric() {
                pos -= 1;
            }
            while pos > 0 && chars[pos - 1].is_alphanumeric() {
                pos -= 1;
            }
        } else {
            while pos < n && !chars[pos].is_alphanumeric() {
                pos += 1;
            }
            while pos < n && chars[pos].is_alphanumeric() {
                pos += 1;
            }
        }
        pos
    }

    pub fn backspace(&mut self, ctrl: bool) -> bool {
        if let Some((a, b)) = self.selection_range() {
            self.replace_range(a, b, "");
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let start = if ctrl {
            self.word_jump(self.cursor, -1)
        } else {
            self.cursor - 1
        };
        self.replace_range(start, self.cursor, "");
        true
    }

    pub fn delete(&mut self, ctrl: bool) -> bool {
        if let Some((a, b)) = self.selection_range() {
            self.replace_range(a, b, "");
            return true;
        }
        let n = self.char_len();
        if self.cursor >= n {
            return false;
        }
        let end = if ctrl {
            self.word_jump(self.cursor, 1)
        } else {
            self.cursor + 1
        };
        self.replace_range(self.cursor, end, "");
        true
    }

    pub fn move_cursor(&mut self, target: usize, extend_sel: bool) -> bool {
        let t = target.min(self.char_len());
        let old_c = self.cursor;
        let old_a = self.sel_anchor;
        if extend_sel {
            if self.sel_anchor.is_none() {
                self.sel_anchor = Some(self.cursor);
            }
        } else {
            self.sel_anchor = None;
        }
        self.cursor = t;
        self.cursor != old_c || self.sel_anchor != old_a
    }

    pub fn move_left(&mut self, ctrl: bool, shift: bool) -> bool {
        if !shift {
            if let Some((a, _)) = self.selection_range() {
                return self.move_cursor(a, false);
            }
        }
        let target = if ctrl {
            self.word_jump(self.cursor, -1)
        } else {
            self.cursor.saturating_sub(1)
        };
        self.move_cursor(target, shift)
    }

    pub fn move_right(&mut self, ctrl: bool, shift: bool) -> bool {
        if !shift {
            if let Some((_, b)) = self.selection_range() {
                return self.move_cursor(b, false);
            }
        }
        let target = if ctrl {
            self.word_jump(self.cursor, 1)
        } else {
            self.cursor + 1
        };
        self.move_cursor(target, shift)
    }

    pub fn copy_text(&self) -> Option<String> {
        self.selected_text()
    }

    pub fn cut_text(&mut self) -> Option<String> {
        let (a, b) = self.selection_range()?;
        let txt: String = self.text.chars().skip(a).take(b - a).collect();
        self.replace_range(a, b, "");
        Some(txt)
    }

    /// Return the `(start, end)` character bounds of the word/token under char index `idx`
    /// (for native double-click word selection, supporting Latin & Ukrainian Cyrillic).
    pub fn word_bounds_at(&self, idx: usize) -> (usize, usize) {
        let chars: Vec<char> = self.text.chars().collect();
        let n = chars.len();
        if n == 0 {
            return (0, 0);
        }
        let classify = |c: char| -> u8 {
            if c.is_alphanumeric() || c == '_' {
                0
            } else if c.is_whitespace() {
                1
            } else {
                2
            }
        };
        let mut p = idx.min(n - 1);
        if idx == n || (classify(chars[p]) == 1 && idx > 0 && classify(chars[idx - 1]) == 0) {
            p = idx.saturating_sub(1).min(n - 1);
        }
        let cls = classify(chars[p]);
        let mut a = p;
        while a > 0 && classify(chars[a - 1]) == cls {
            a -= 1;
        }
        let mut b = p + 1;
        while b < n && classify(chars[b]) == cls {
            b += 1;
        }
        (a, b)
    }

    pub fn select_word_at(&mut self, idx: usize) -> bool {
        let (a, b) = self.word_bounds_at(idx);
        if a == b {
            return self.move_cursor(a, false);
        }
        let changed = self.sel_anchor != Some(a) || self.cursor != b;
        self.sel_anchor = Some(a);
        self.cursor = b;
        changed
    }

    pub fn select_word_range(&mut self, base_a: usize, base_b: usize, idx: usize) -> bool {
        let (wa, wb) = self.word_bounds_at(idx);
        let (new_anchor, new_cursor) = if wa < base_a {
            (base_b, wa)
        } else {
            (base_a, wb.max(base_b))
        };
        let changed = self.sel_anchor != Some(new_anchor) || self.cursor != new_cursor;
        self.sel_anchor = Some(new_anchor);
        self.cursor = new_cursor;
        changed
    }
}

/// Sanitize clipboard text for single-line search input paste.
pub fn sanitize_paste_text(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    for ch in raw.chars() {
        if out.chars().count() >= 128 {
            break;
        }
        if matches!(ch, '\n' | '\r' | '\t') {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else if !ch.is_control() {
            out.push(ch);
            prev_space = ch == ' ';
        }
    }
    out.trim_end().to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchDragMode {
    Char,
    Word { base_a: usize, base_b: usize },
    All,
}

#[derive(Debug, Default)]
struct SearchMouseState {
    dragging: bool,
    drag_mode: Option<SearchDragMode>,
    last_click_time: Option<Instant>,
    last_click_pos: (i32, i32),
    click_count: u8,
}

impl SearchMouseState {
    fn reset(&mut self) {
        self.dragging = false;
        self.drag_mode = None;
        self.last_click_time = None;
        self.click_count = 0;
    }
}

impl SearchBoxState {

    /// Pure physical-keysym editing helper (works identically for US Latin & Ukrainian XKB layouts
    /// because `g0` is always the physical Group-0 keysym!).
    pub fn apply_key(
        &mut self,
        g0: u32,
        decoded_char: Option<char>,
        ctrl: bool,
        shift: bool,
        alt: bool,
    ) -> SearchEditEffect {
        if g0 == XK_BACKSPACE {
            return if self.backspace(ctrl) {
                SearchEditEffect::TextChanged
            } else {
                SearchEditEffect::Unchanged
            };
        }
        if g0 == XK_DELETE {
            return if self.delete(ctrl) {
                SearchEditEffect::TextChanged
            } else {
                SearchEditEffect::Unchanged
            };
        }
        if g0 == XK_HOME {
            return if self.move_cursor(0, shift) {
                SearchEditEffect::SelectionOrCursorChanged
            } else {
                SearchEditEffect::Unchanged
            };
        }
        if g0 == XK_END {
            let n = self.char_len();
            return if self.move_cursor(n, shift) {
                SearchEditEffect::SelectionOrCursorChanged
            } else {
                SearchEditEffect::Unchanged
            };
        }
        if g0 == XK_LEFT {
            return if self.move_left(ctrl, shift) {
                SearchEditEffect::SelectionOrCursorChanged
            } else {
                SearchEditEffect::Unchanged
            };
        }
        if g0 == XK_RIGHT {
            return if self.move_right(ctrl, shift) {
                SearchEditEffect::SelectionOrCursorChanged
            } else {
                SearchEditEffect::Unchanged
            };
        }
        if ctrl && !alt {
            match g0 {
                0x61 | 0x41 => {
                    // Ctrl+A (Select All)
                    return if self.select_all() {
                        SearchEditEffect::SelectionOrCursorChanged
                    } else {
                        SearchEditEffect::Unchanged
                    };
                }
                0x75 | 0x55 => {
                    // Ctrl+U (Clear line)
                    return if self.clear() {
                        SearchEditEffect::TextChanged
                    } else {
                        SearchEditEffect::Unchanged
                    };
                }
                _ => return SearchEditEffect::Unchanged,
            }
        }
        if !ctrl && !alt {
            if let Some(ch) = decoded_char {
                if !ch.is_control() {
                    let mut buf = [0u8; 4];
                    self.replace_selection_or_insert(ch.encode_utf8(&mut buf));
                    return SearchEditEffect::TextChanged;
                }
            }
        }
        SearchEditEffect::Unchanged
    }
}

// ---------------------------------------------------------------------------
// Drag State for Modern Pinned Grid Reorder / Folder Grouping
// ---------------------------------------------------------------------------

struct GridDragState {
    press_tile: usize,
    press_x: i32,
    press_y: i32,
    dragging: bool,
    group_target: Option<usize>,
    insert_before: Option<usize>,
}

// ---------------------------------------------------------------------------
// Start Menu Daemon
// ---------------------------------------------------------------------------

struct StartMenuDaemon {
    conn: RustConnection,
    screen_num: usize,
    depth: u8,
    scale: f32,
    table: KeyTable,
    raw_cfg: Map<String, Value>,
    cfg: MenuSettings,
    theme_mode: ThemeMode,
    ui_style: UiStyle,
    ui_style_override: Option<UiStyle>,
    accent: Rgb,
    smoothing: FontSmoothing,
    text_engine: Option<TextEngine>,
    phys_keys: PhysicalKeys,
    kb_map: KeyboardLayoutMap,
    cursors: Option<CursorManager>,
    clipboard: Option<ClipboardManager>,
    xdnd: Option<XdndTarget>,
    xdnd_hovering: bool,
    apps: Vec<DesktopApp>,
    pins: HashMap<String, DesktopApp>,
    control_panel_items: Vec<ControlPanelEntry>,
    recent_files: Vec<RecentFile>,
    usage: HashMap<String, u64>,
    icons: IconCache,
    watcher: Option<InotifyDirSet>,
    catalog_reloads: u64,
    visible: bool,
    standalone: bool,
    layout_override: Option<MenuLayout>,
    opened_at: Option<Instant>,
    drag_no_grab: bool,
    page: PageMode,
    search_box: SearchBoxState,
    search_mouse: SearchMouseState,
    search_metrics: SearchTextMetrics,
    search_hits: Vec<SearchHit>,
    expanded_category: Option<String>,
    open_folder_id: Option<String>,
    renaming_folder: bool,
    folder_rename_buf: String,
    scroll_offset: usize,
    scrollbar: Option<VScrollbar>,
    dragging_scrollbar: Option<i32>,
    selected_idx: Option<usize>,
    hover_idx: Option<usize>,
    hover: HoverController,
    open_flyout: Option<OpenFlyout>,
    flyout_win: Option<Window>,
    flyout_gc: Option<u32>,
    flyout_surface: ShmSurface,
    hit_boxes: Vec<HitBox>,
    modern_tiles: Vec<ModernTileEntry>,
    grid_drag: Option<GridDragState>,
    win: Option<Window>,
    prev_focus: Option<Window>,
    gc: Option<u32>,
    win_rect: [i32; 4],
    surface: ShmSurface,
    last_open_ms: f64,
    last_action: String,
    last_lock_check: Option<Instant>,
    last_lock_locked: bool,
}

impl StartMenuDaemon {
    fn new(table: KeyTable, standalone: bool) -> Result<Self, String> {
        shm_surface::configure_glibc_allocator();
        let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("X11: {e}"))?;
        let screen = &conn.setup().roots[screen_num];
        let depth = screen.root_depth;
        let scale = detect_scale_strict(Some(&conn), screen_num);

        let raw_cfg = config::read(&config_path());
        let cfg = MenuSettings::from_raw(&raw_cfg, &table);
        let snap = theme::current_theme();
        let theme_mode = snap.shell_mode;
        let ui_style = theme::effective_ui_style(settings::ID);
        let accent = theme::hex_to_rgb(&snap.accent).unwrap_or((0x00, 0x78, 0xd7));
        let smoothing = theme::font_smoothing();
        // Lazy TextEngine & CursorManager: keep hidden --daemon idle RSS < 8 MB!
        let text_engine: Option<TextEngine> = None;
        let phys_keys = PhysicalKeys::from_connection(&conn);
        let kb_map = KeyboardLayoutMap::from_connection(&conn);
        let cursors: Option<CursorManager> = None;
        let clipboard = ClipboardManager::new(&conn).ok();
        let xdnd = XdndTarget::new(&conn).ok();
        let apps = scan_desktop_apps();
        let pins = load_pins();
        let control_panel_items = load_control_panel();
        let recent_files = Vec::new();
        let usage = load_usage();
        let surface = ShmSurface::new(&conn);
        let flyout_surface = ShmSurface::new(&conn);

        let mut watcher = InotifyDirSet::new();
        if let Some(ref mut w) = watcher {
            for d in xdg_application_dirs() {
                if !d.exists() && d.starts_with(paths::xdg_base(XdgKind::Data)) {
                    let _ = fs::create_dir_all(&d);
                }
                w.add_dir(&d);
            }
            let pdir = pins_dir();
            let _ = fs::create_dir_all(&pdir);
            w.add_dir(&pdir);
            for d in xdg_icon_dirs() {
                if d.starts_with(paths::xdg_base(XdgKind::Data)) {
                    let _ = fs::create_dir_all(&d);
                    w.add_tree_shallow(&d, 3);
                } else if d.is_dir() {
                    w.add_dir(&d);
                }
            }
            if let Some(p) = config_path().parent() {
                let _ = fs::create_dir_all(p);
                w.add_dir(p);
            }
            let shell_dir = paths::shell_config_dir();
            let _ = fs::create_dir_all(&shell_dir);
            w.add_dir(&shell_dir);
            let frames_dir = paths::xdg_base(XdgKind::Config).join("nfua/frames");
            if frames_dir.is_dir() {
                w.add_dir(&frames_dir);
            }
            if let Some(gp) = taskbar_geometry_path().parent() {
                let _ = fs::create_dir_all(gp);
                w.add_dir(gp);
            }
        }

        if !standalone {
            write_state_file(false);
        }

        let mut daemon = Self {
            conn,
            screen_num,
            depth,
            scale,
            table,
            raw_cfg,
            cfg,
            theme_mode,
            ui_style,
            ui_style_override: None,
            accent,
            smoothing,
            text_engine,
            phys_keys,
            kb_map,
            cursors,
            clipboard,
            xdnd,
            xdnd_hovering: false,
            apps,
            pins,
            control_panel_items,
            recent_files,
            usage,
            icons: IconCache::new(),
            watcher,
            catalog_reloads: 0,
            visible: false,
            standalone,
            layout_override: None,
            opened_at: None,
            drag_no_grab: false,
            page: PageMode::Home,
            search_box: SearchBoxState::default(),
            search_mouse: SearchMouseState::default(),
            search_metrics: SearchTextMetrics::default(),
            search_hits: Vec::new(),
            expanded_category: None,
            open_folder_id: None,
            renaming_folder: false,
            folder_rename_buf: String::new(),
            scroll_offset: 0,
            scrollbar: None,
            dragging_scrollbar: None,
            selected_idx: None,
            hover_idx: None,
            hover: HoverController::new(),
            open_flyout: None,
            flyout_win: None,
            flyout_gc: None,
            flyout_surface,
            hit_boxes: Vec::new(),
            modern_tiles: Vec::new(),
            grid_drag: None,
            win: None,
            prev_focus: None,
            gc: None,
            win_rect: [0, 0, 0, 0],
            surface,
            last_open_ms: 0.0,
            last_action: String::new(),
            last_lock_check: None,
            last_lock_locked: false,
        };
        daemon.rebuild_modern_tiles();
        Ok(daemon)
    }

    fn rebuild_modern_tiles(&mut self) {
        let mut avail: HashSet<&str> = self.apps.iter().map(|a| a.id.as_str()).collect();
        for pid in self.pins.keys() {
            avail.insert(pid.as_str());
        }
        self.modern_tiles =
            resolve_modern_tiles(&self.cfg.pinned, &self.cfg.pinned_folders, &avail);
    }

    fn persist_pins_and_folders(&mut self) {
        let mut patch = Map::new();
        patch.insert("pinned".into(), json!(self.cfg.pinned));
        patch.insert(
            "pinned_folders".into(),
            pinned_folders_to_json(&self.cfg.pinned_folders),
        );
        self.raw_cfg.insert("pinned".into(), json!(self.cfg.pinned));
        self.raw_cfg.insert(
            "pinned_folders".into(),
            pinned_folders_to_json(&self.cfg.pinned_folders),
        );
        let _ = config::merge_write(&config_path(), &patch, &[], false);
        self.rebuild_modern_tiles();
    }

    fn reload_all_live(&mut self) {
        self.raw_cfg = config::read(&config_path());
        self.cfg = MenuSettings::from_raw(&self.raw_cfg, &self.table);
        if let Some(ov) = self.layout_override {
            self.cfg.layout = ov;
        }
        let snap = theme::current_theme();
        self.theme_mode = snap.shell_mode;
        self.ui_style = self
            .ui_style_override
            .unwrap_or_else(|| theme::effective_ui_style(settings::ID));
        self.accent = theme::hex_to_rgb(&snap.accent).unwrap_or((0x00, 0x78, 0xd7));
        let new_smooth = theme::font_smoothing();
        if new_smooth != self.smoothing {
            self.smoothing = new_smooth;
            if let Some(ref mut e) = self.text_engine {
                e.set_mode(match new_smooth {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                });
            }
        }
        self.apps = scan_desktop_apps();
        self.pins = load_pins();
        self.control_panel_items = load_control_panel();
        self.recent_files = read_recent_files(12);
        self.usage = load_usage();
        self.icons.clear();
        self.rebuild_modern_tiles();
        self.catalog_reloads += 1;
        if !self.search_box.is_empty() {
            self.refresh_search();
        }
        if self.visible {
            self.reposition_and_paint();
        }
    }

    fn refresh_search(&mut self) {
        let q = self.search_box.text.trim().to_string();
        self.scroll_offset = 0;
        if q.is_empty() {
            self.search_hits.clear();
            if self.page == PageMode::Search {
                self.page = PageMode::Home;
            }
            self.selected_idx = None;
            return;
        }
        self.open_folder_id = None;
        self.renaming_folder = false;
        self.page = PageMode::Search;
        let local_hits = local_search(&self.apps, &self.control_panel_items, &q, 24);
        self.search_hits = if let Some(sd_hits) = query_searchd(&q, 24) {
            if !sd_hits.is_empty() {
                merge_searchd_and_local(sd_hits, local_hits, 24)
            } else {
                local_hits
            }
        } else {
            local_hits
        };
        self.selected_idx = if self.search_hits.is_empty() {
            None
        } else {
            Some(if self.cfg.layout == MenuLayout::Modern { 2 } else { 0 })
        };
    }

    fn ordered_home_apps(&self) -> (Vec<DesktopApp>, Vec<DesktopApp>) {
        ordered_home_apps_from(
            &self.apps,
            &self.pins,
            &self.cfg.pinned,
            &self.cfg.hidden,
            &self.usage,
            self.cfg.home_max,
        )
    }

    fn local_recent_apps(&self, limit: usize) -> Vec<DesktopApp> {
        let (_, rec) = self.ordered_home_apps();
        rec.into_iter().take(limit).collect()
    }

    fn compute_rect(&self) -> [i32; 4] {
        // The live size: the one from the connection setup is stale after a resolution change.
        let screen = &self.conn.setup().roots[self.screen_num];
        let (w, h) = self
            .conn
            .get_geometry(screen.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or((screen.width_in_pixels, screen.height_in_pixels), |g| (g.width, g.height));
        compute_window_rect(&self.cfg, i32::from(w), i32::from(h), self.scale)
    }

    fn check_session_locked(&mut self) -> bool {
        // Fast path (< 0.01 ms): always check live lockscreen marker file & test override immediately
        let fast = lockwatch::session_lock_state(&lockwatch::LockCheckOptions {
            fail_closed: false,
            query_logind: false,
            ..Default::default()
        });
        if fast == lockwatch::LockState::Locked {
            self.last_lock_locked = true;
            self.last_lock_check = Some(Instant::now());
            return true;
        }
        // Fail-closed logind check refreshed every 500 ms (avoids spawning gdbus on rapid toggles)
        let stale = self
            .last_lock_check
            .map(|t| t.elapsed() >= Duration::from_millis(500))
            .unwrap_or(true);
        if stale {
            self.last_lock_locked = lockwatch::is_session_locked();
            self.last_lock_check = Some(Instant::now());
        }
        self.last_lock_locked
    }

    fn show(&mut self, initial_page: PageMode, initial_query: Option<String>, no_grab: bool) {
        if self.check_session_locked() {
            return;
        }
        let t0 = Instant::now();
        self.raw_cfg = config::read(&config_path());
        self.cfg = MenuSettings::from_raw(&self.raw_cfg, &self.table);
        if let Some(ov) = self.layout_override {
            self.cfg.layout = ov;
        }
        let snap = theme::current_theme();
        self.theme_mode = snap.shell_mode;
        self.ui_style = self
            .ui_style_override
            .unwrap_or_else(|| theme::effective_ui_style(settings::ID));
        self.accent = theme::hex_to_rgb(&snap.accent).unwrap_or((0x00, 0x78, 0xd7));
        self.cfg.corner_radius = read_corner_radius();
        let sm = theme::font_smoothing();
        self.smoothing = sm;
        if self.text_engine.is_none() {
            self.text_engine = TextEngine::new(None);
        }
        if let Some(ref mut e) = self.text_engine {
            e.set_mode(match sm {
                FontSmoothing::Off => TextMode::HardPixel,
                FontSmoothing::On => TextMode::Smooth,
            });
        }
        if self.cursors.is_none() {
            self.cursors = Some(CursorManager::new(&self.conn, self.screen_num, self.scale));
        }
        self.recent_files = read_recent_files(12);
        self.pins = load_pins();
        self.usage = load_usage();
        self.rebuild_modern_tiles();
        self.drag_no_grab = no_grab;
        self.page = initial_page;
        self.expanded_category = None;
        self.open_folder_id = None;
        self.renaming_folder = false;
        self.scroll_offset = 0;
        self.dragging_scrollbar = None;
        self.selected_idx = None;
        self.hover_idx = None;
        self.hover.reset();
        self.close_flyout();
        self.grid_drag = None;
        self.dragging_scrollbar = None;
        self.search_mouse.reset();

        if let Some(q) = initial_query {
            self.search_box.set_text(q);
            self.refresh_search();
        } else {
            self.search_box.clear();
            self.search_hits.clear();
        }

        let rect = self.compute_rect();
        self.win_rect = rect;
        let win = match self.win {
            Some(w) => {
                let _ = self.conn.configure_window(
                    w,
                    &ConfigureWindowAux::new()
                        .x(rect[0])
                        .y(rect[1])
                        .width(rect[2] as u32)
                        .height(rect[3] as u32)
                        .stack_mode(StackMode::ABOVE),
                );
                w
            }
            None => {
                let mask = EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW;
                match create_popup_window(
                    &self.conn,
                    self.screen_num,
                    rect[0] as i16,
                    rect[1] as i16,
                    rect[2] as u16,
                    rect[3] as u16,
                    mask,
                ) {
                    Ok((w, gc)) => {
                        if let Some(ref xd) = self.xdnd {
                            let _ = xd.advertise(&self.conn, w);
                        }
                        // Brings the taskbar back over a fullscreen window while the menu is open.
                        nfua_common_rs::x11::mark_shell_popup(&self.conn, w);
                        self.gc = Some(gc);
                        self.win = Some(w);
                        w
                    }
                    Err(_) => return,
                }
            }
        };

        // Apply crisp X11 SHAPE rounded corner mask in Modern layout (square in Classic)
        let shape_r = match self.cfg.layout {
            MenuLayout::Modern => {
                if self.ui_style.is_modern() {
                    ModernTokens::radius_px(14, rect[2], rect[3], self.scale)
                } else {
                    (self.cfg.corner_radius as f32 * self.scale).round() as i32
                }
            }
            MenuLayout::Classic => 0,
        };
        apply_rounded_shape_mask(&self.conn, win, rect[2], rect[3], shape_r);

        // Paint into MIT-SHM BEFORE map_window -> zero uncomposited flash!
        self.visible = true;
        self.opened_at = Some(Instant::now());
        self.render_frame_only();
        let _ = self.conn.map_window(win);
        let _ = self.conn.configure_window(
            win,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        if let Some(gc) = self.gc {
            let _ = self.surface.present(&self.conn, win, gc, self.depth);
        }
        if !no_grab {
            self.prev_focus = self
                .conn
                .get_input_focus()
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.focus)
                .filter(|&fw| fw > 1 && Some(fw) != self.win && Some(fw) != self.flyout_win);
            let _ = self
                .conn
                .set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
        }
        let _ = self.conn.flush();
        if !self.standalone {
            write_state_file(true);
        }
        self.last_open_ms = t0.elapsed().as_secs_f64() * 1000.0;
    }

    fn in_launch_grace(&self) -> bool {
        self.opened_at
            .map(|t| t.elapsed() < Duration::from_millis(LAUNCH_GRACE_MS))
            .unwrap_or(false)
    }

    fn hide(&mut self) {
        self.hide_with_restore(false);
    }

    fn hide_with_restore(&mut self, restore_focus: bool) {
        if !self.visible {
            return;
        }
        self.visible = false;
        let prev_focus = self.prev_focus.take();
        self.opened_at = None;
        self.open_folder_id = None;
        self.renaming_folder = false;
        self.grid_drag = None;
        self.dragging_scrollbar = None;
        self.search_mouse.reset();
        self.hover.reset();
        self.open_flyout = None;
        if let Some(fw) = self.flyout_win {
            let _ = self.conn.unmap_window(fw);
        }
        self.flyout_surface.release(&self.conn);
        if let Some(w) = self.win {
            if let Some(ref mut cm) = self.cursors {
                cm.set(&self.conn, w, CursorKind::Arrow);
            }
            let _ = self.conn.unmap_window(w);
            if restore_focus {
                if let Some(fw) = prev_focus {
                    let _ = self
                        .conn
                        .set_input_focus(InputFocus::POINTER_ROOT, fw, x11rb::CURRENT_TIME);
                }
            }
            let _ = self.conn.flush();
        }
        // Release SHM buffer & trim glibc heap immediately (keep warm icon/glyph cache for < 5 ms reopen!)
        self.surface.release(&self.conn);
        self.hit_boxes.clear();
        if !self.standalone {
            write_state_file(false);
        }
        shm_surface::trim_heap();
    }

    fn cleanup_x11(&mut self) {
        self.hide();
        if let Some(ref mut cm) = self.cursors {
            cm.release(&self.conn);
        }
        if let Some(fgc) = self.flyout_gc.take() {
            let _ = self.conn.free_gc(fgc);
        }
        if let Some(fw) = self.flyout_win.take() {
            let _ = self.conn.destroy_window(fw);
        }
        if let Some(gc) = self.gc.take() {
            let _ = self.conn.free_gc(gc);
        }
        if let Some(w) = self.win.take() {
            let _ = self.conn.destroy_window(w);
        }
        let _ = self.conn.flush();
    }

    fn reposition_and_paint(&mut self) {
        self.close_flyout();
        let rect = self.compute_rect();
        self.win_rect = rect;
        if let Some(w) = self.win {
            let _ = self.conn.configure_window(
                w,
                &ConfigureWindowAux::new()
                    .x(rect[0])
                    .y(rect[1])
                    .width(rect[2] as u32)
                    .height(rect[3] as u32)
                    .stack_mode(StackMode::ABOVE),
            );
            let shape_r = match self.cfg.layout {
                MenuLayout::Modern => {
                    if self.ui_style.is_modern() {
                        ModernTokens::radius_px(14, rect[2], rect[3], self.scale)
                    } else {
                        (self.cfg.corner_radius as f32 * self.scale).round() as i32
                    }
                }
                MenuLayout::Classic => 0,
            };
            apply_rounded_shape_mask(&self.conn, w, rect[2], rect[3], shape_r);
        }
        self.paint();
    }

    fn render_frame_only(&mut self) {
        let pw = self.win_rect[2].max(1) as u32;
        let ph = self.win_rect[3].max(1) as u32;
        self.surface.ensure_size(&self.conn, pw, ph);
        self.hit_boxes.clear();

        match self.cfg.layout {
            MenuLayout::Classic => {
                let (pinned, recent) = self.ordered_home_apps();
                let active_fly = self.open_flyout.as_ref().map(|f| &f.kind);
                self.scrollbar = None;
                paint_classic(
                    &mut self.surface,
                    &mut self.text_engine,
                    &mut self.icons,
                    &self.cfg,
                    self.theme_mode,
                    self.accent,
                    self.scale,
                    self.page,
                    &self.search_box.text,
                    self.search_box.cursor,
                    self.search_box.selection_range(),
                    &self.search_hits,
                    &pinned,
                    &recent,
                    &self.apps,
                    self.expanded_category.as_deref(),
                    self.scroll_offset,
                    self.selected_idx,
                    self.hover_idx,
                    active_fly,
                    self.dragging_scrollbar.is_some(),
                    &mut self.hit_boxes,
                    &mut self.search_metrics,
                    &mut self.scrollbar,
                );
            }
            MenuLayout::Modern => {
                let recent_apps = self.local_recent_apps(6);
                let mut modern_apps = self.apps.clone();
                for p in self.pins.values() {
                    if !modern_apps.iter().any(|a| a.id == p.id) {
                        modern_apps.push(p.clone());
                    }
                }
                let drag_vis = ModernDragVisual {
                    group_target_tile: self
                        .grid_drag
                        .as_ref()
                        .filter(|d| d.dragging)
                        .and_then(|d| d.group_target),
                    insert_before_tile: self
                        .grid_drag
                        .as_ref()
                        .filter(|d| d.dragging)
                        .and_then(|d| d.insert_before),
                };
                let power_open = matches!(
                    self.open_flyout.as_ref().map(|f| &f.kind),
                    Some(FlyoutKind::Power { .. })
                );
                let active_tip = self
                    .hover
                    .active_tooltip
                    .as_ref()
                    .map(|(idx, txt)| (*idx, txt.as_str()));
                self.scrollbar = None;
                paint_modern(
                    &mut self.surface,
                    &mut self.text_engine,
                    &mut self.icons,
                    &self.cfg,
                    self.theme_mode,
                    self.ui_style,
                    self.accent,
                    self.scale,
                    self.page,
                    &self.search_box.text,
                    self.search_box.cursor,
                    self.search_box.selection_range(),
                    &self.search_hits,
                    &self.modern_tiles,
                    &self.recent_files,
                    &recent_apps,
                    &modern_apps,
                    self.expanded_category.as_deref(),
                    self.open_folder_id.as_deref(),
                    self.renaming_folder,
                    &self.folder_rename_buf,
                    self.scroll_offset,
                    self.selected_idx,
                    self.hover_idx,
                    power_open,
                    active_tip,
                    &drag_vis,
                    self.dragging_scrollbar.is_some(),
                    &mut self.hit_boxes,
                    &mut self.search_metrics,
                    &mut self.scrollbar,
                );
            }
        }
    }

    fn paint(&mut self) {
        let (Some(win), Some(gc)) = (self.win, self.gc) else {
            return;
        };
        self.render_frame_only();
        let _ = self.surface.present(&self.conn, win, gc, self.depth);
        // Keep open flyout stacked cleanly above main Start Menu window
        if let (Some(fw), true) = (self.flyout_win, self.open_flyout.is_some()) {
            let _ = self.conn.configure_window(
                fw,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            );
            if let Some(fgc) = self.flyout_gc {
                let _ = self.flyout_surface.present(&self.conn, fw, fgc, self.depth);
            }
        }
        let _ = self.conn.flush();
    }

    // -----------------------------------------------------------------------
    // Non-Blocking Live Hover Flyouts (Zero Grab Flicker, Root-Space Hit Test)
    // -----------------------------------------------------------------------

    fn close_flyout(&mut self) {
        if self.open_flyout.take().is_none() {
            return;
        }
        if let Some(fw) = self.flyout_win {
            let _ = self.conn.unmap_window(fw);
        }
        self.flyout_surface.release(&self.conn);
        if self.visible {
            if let (Some(win), Some(gc)) = (self.win, self.gc) {
                let _ = self.surface.present(&self.conn, win, gc, self.depth);
            }
        }
        let _ = self.conn.flush();
    }

    fn paint_flyout_window(&mut self) {
        let (Some(fw), Some(fgc), Some(ref fly)) =
            (self.flyout_win, self.flyout_gc, self.open_flyout.as_ref())
        else {
            return;
        };
        let pw = fly.rect[2].max(1) as u32;
        let ph = fly.rect[3].max(1) as u32;
        self.flyout_surface.ensure_size(&self.conn, pw, ph);
        paint_flyout(
            &mut self.flyout_surface,
            fly,
            &mut self.text_engine,
            &mut self.icons,
            &self.cfg,
            self.theme_mode,
            self.accent,
            self.scale,
        );
        let _ = self.flyout_surface.present(&self.conn, fw, fgc, self.depth);
        let _ = self.conn.flush();
    }

    fn open_flyout_for(&mut self, kind: FlyoutKind, anchor_root: [i32; 4], select_first: bool) {
        if !self.visible {
            return;
        }
        let items = match &kind {
            FlyoutKind::RecentItems => {
                self.recent_files = read_recent_files(15);
                build_recent_items_flyout(&self.recent_files)
            }
            FlyoutKind::ControlPanel => build_control_panel_flyout(&self.control_panel_items),
            FlyoutKind::Power { exclude_main } => {
                let excl = if *exclude_main {
                    Some(self.cfg.power_button.as_str())
                } else {
                    None
                };
                build_power_flyout(excl)
            }
            FlyoutKind::AppJumpList(app_id) => {
                let Some(app) = self
                    .apps
                    .iter()
                    .find(|a| &a.id == app_id)
                    .or_else(|| self.pins.get(app_id))
                    .cloned()
                else {
                    return;
                };
                build_app_jump_list_flyout(&app, &self.apps)
            }
            FlyoutKind::AllProgramsFolder(cat) => {
                build_folder_flyout(cat, &self.apps, &self.cfg.folder_order)
            }
        };

        let screen = &self.conn.setup().roots[self.screen_num];
        let scr_w = screen.width_in_pixels as i32;
        let scr_h = screen.height_in_pixels as i32;

        let mut fly = layout_flyout(
            kind,
            items,
            anchor_root,
            self.win_rect,
            scr_w,
            scr_h,
            self.scale,
            self.cfg.font_px,
            self.cfg.icon_size,
            &mut self.text_engine,
        );
        if select_first {
            fly.select_first();
        }
        let rect = fly.rect;

        let fw = match self.flyout_win {
            Some(w) => {
                let _ = self.conn.configure_window(
                    w,
                    &ConfigureWindowAux::new()
                        .x(rect[0])
                        .y(rect[1])
                        .width(rect[2].max(1) as u32)
                        .height(rect[3].max(1) as u32)
                        .stack_mode(StackMode::ABOVE),
                );
                w
            }
            None => {
                let mask = EventMask::EXPOSURE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW;
                match create_popup_window(
                    &self.conn,
                    self.screen_num,
                    rect[0] as i16,
                    rect[1] as i16,
                    rect[2].max(1) as u16,
                    rect[3].max(1) as u16,
                    mask,
                ) {
                    Ok((w, gc)) => {
                        self.flyout_gc = Some(gc);
                        self.flyout_win = Some(w);
                        w
                    }
                    Err(_) => return,
                }
            }
        };

        // Paint into MIT-SHM BEFORE mapping for zero uncomposited flash!
        self.flyout_surface
            .ensure_size(&self.conn, rect[2].max(1) as u32, rect[3].max(1) as u32);
        paint_flyout(
            &mut self.flyout_surface,
            &fly,
            &mut self.text_engine,
            &mut self.icons,
            &self.cfg,
            self.theme_mode,
            self.accent,
            self.scale,
        );
        self.open_flyout = Some(fly);
        let _ = self.conn.map_window(fw);
        let _ = self.conn.configure_window(
            fw,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        if let Some(fgc) = self.flyout_gc {
            let _ = self.flyout_surface.present(&self.conn, fw, fgc, self.depth);
        }
        // Repaint main menu so the owning trigger row stays highlighted!
        self.paint();
    }

    fn execute_flyout_action(&mut self, action: FlyoutAction) {
        match action {
            FlyoutAction::LaunchApp(id) => self.launch_app_by_id(&id),
            FlyoutAction::LaunchDesktopAction { app_id, action_idx } => {
                let app_opt = self.apps.iter().find(|a| a.id == app_id).cloned();
                if let Some(app) = app_opt {
                    if let Some(act) = app.actions.get(action_idx) {
                        self.last_action = format!("action:{app_id}:{}", act.name);
                        self.hide();
                        if !is_dryrun() {
                            spawn_desktop_exec(&act.exec, &app.workdir, app.terminal);
                        }
                        return;
                    }
                }
                self.hide();
            }
            FlyoutAction::OpenRecentFile(path) => self.open_path_external(&path),
            FlyoutAction::RunControlPanel(cp_id) => {
                if let Some(cp) = self.control_panel_items.iter().find(|c| c.id == cp_id).cloned() {
                    self.last_action = format!("control_panel:{}", cp.name);
                    self.hide();
                    if !is_dryrun() {
                        if let Some((cmd, args)) = cp.cmd.split_first() {
                            let _ = paths::spawn_reaped(Command::new(cmd).args(args));
                        }
                    }
                } else {
                    self.hide();
                }
            }
            FlyoutAction::PowerAction(key) => self.execute_power(&key),
            FlyoutAction::OpenLink(url) => {
                self.last_action = format!("open_link:{url}");
                self.hide();
                if !is_dryrun() {
                    let _ = paths::spawn_reaped(Command::new("xdg-open").arg(url));
                }
            }
        }
    }

    fn hover_trigger_for_action(
        layout: MenuLayout,
        page: PageMode,
        search_empty: bool,
        apps: &[DesktopApp],
        action: &HitAction,
    ) -> Option<HoverTrigger> {
        if layout != MenuLayout::Classic {
            return None;
        }
        match action {
            HitAction::ToggleAllPrograms if search_empty && page != PageMode::Search => {
                Some(HoverTrigger::ToggleAllPrograms)
            }
            HitAction::RecentItemsMenu => Some(HoverTrigger::Flyout(FlyoutKind::RecentItems)),
            HitAction::ControlPanelMenu => Some(HoverTrigger::Flyout(FlyoutKind::ControlPanel)),
            HitAction::PowerMenu => {
                Some(HoverTrigger::Flyout(FlyoutKind::Power { exclude_main: true }))
            }
            HitAction::LaunchApp(id) if page == PageMode::Home => {
                let has_sub = apps
                    .iter()
                    .find(|a| &a.id == id)
                    .map(|a| app_has_sub(a, apps))
                    .unwrap_or(false);
                has_sub.then(|| HoverTrigger::Flyout(FlyoutKind::AppJumpList(id.clone())))
            }
            HitAction::ToggleCategory(cat) if page == PageMode::AllPrograms => {
                Some(HoverTrigger::Flyout(FlyoutKind::AllProgramsFolder(cat.clone())))
            }
            _ => None,
        }
    }

    fn process_due_hover_timers(&mut self) {
        if !self.visible {
            return;
        }
        let now = Instant::now();
        if let Some(op) = self.hover.take_due_op(now) {
            match op {
                PendingHoverOp::ToggleAllPrograms => {
                    if self.cfg.layout == MenuLayout::Classic
                        && self.search_box.is_empty()
                        && self.page != PageMode::Search
                    {
                        self.hover.disarm_all_programs();
                        self.close_flyout();
                        self.page = match self.page {
                            PageMode::Home => PageMode::AllPrograms,
                            PageMode::AllPrograms | PageMode::Search => PageMode::Home,
                        };
                        self.scroll_offset = 0;
                        self.selected_idx = None;
                        self.paint();
                    }
                }
                PendingHoverOp::OpenFlyout { kind, anchor_root } => {
                    self.open_flyout_for(kind, anchor_root, false);
                }
                PendingHoverOp::CloseFlyout => {
                    self.close_flyout();
                    self.paint();
                }
            }
        }
        if self.cfg.layout == MenuLayout::Modern
            && self.hover.check_tooltip_due(now, &self.hit_boxes)
        {
            self.paint();
        }
    }

    fn anchor_for_action(&self, pred: impl Fn(&HitAction) -> bool) -> [i32; 4] {
        if let Some(hb) = self.hit_boxes.iter().find(|b| pred(&b.action)) {
            [
                self.win_rect[0] + hb.x,
                self.win_rect[1] + hb.y,
                hb.w,
                hb.h,
            ]
        } else {
            [
                self.win_rect[0],
                self.win_rect[1] + (140.0 * self.scale).round() as i32,
                self.win_rect[2],
                (32.0 * self.scale).round() as i32,
            ]
        }
    }

    fn open_flyout_by_spec(&mut self, spec: &str) -> bool {
        let s = spec.trim();
        let kind = match s {
            "control_panel" | "control" => FlyoutKind::ControlPanel,
            "recent_items" | "recent" => FlyoutKind::RecentItems,
            "power" => FlyoutKind::Power {
                exclude_main: self.cfg.layout == MenuLayout::Classic,
            },
            _ => {
                if let Some(cat) = s.strip_prefix("folder:") {
                    FlyoutKind::AllProgramsFolder(cat.to_string())
                } else if let Some(aid) = s.strip_prefix("app:") {
                    FlyoutKind::AppJumpList(aid.to_string())
                } else {
                    return false;
                }
            }
        };
        let anchor = self.anchor_for_action(|a| kind.matches_hit_action(a, self.page));
        self.open_flyout_for(kind, anchor, false);
        self.open_flyout.is_some()
    }

    fn save_composite_png(&self, out_path: &PathBuf) -> Result<(), String> {
        let Some(ref fly) = self.open_flyout else {
            return self.surface.save_png(out_path);
        };
        let mr = self.win_rect;
        let fr = fly.rect;
        let min_x = mr[0].min(fr[0]);
        let min_y = mr[1].min(fr[1]);
        let max_x = (mr[0] + mr[2]).max(fr[0] + fr[2]);
        let max_y = (mr[1] + mr[3]).max(fr[1] + fr[3]);
        let cw = (max_x - min_x).max(1) as u32;
        let ch = (max_y - min_y).max(1) as u32;
        let mut rgba = vec![0u8; (cw * ch * 4) as usize];
        // Neutral dark backdrop where main + flyout bounding box has empty corner space
        for px in rgba.chunks_exact_mut(4) {
            px[0] = 0x16;
            px[1] = 0x16;
            px[2] = 0x18;
            px[3] = 0xff;
        }
        let blit = |dst: &mut [u8], surf: &ShmSurface, ox: i32, oy: i32| {
            let sw = surf.width() as usize;
            let sh = surf.height() as usize;
            let src = surf.pixels();
            if src.len() < sw * sh * 4 {
                return;
            }
            for sy in 0..sh {
                let dy = oy + sy as i32;
                if dy < 0 || dy >= ch as i32 {
                    continue;
                }
                for sx in 0..sw {
                    let dx = ox + sx as i32;
                    if dx < 0 || dx >= cw as i32 {
                        continue;
                    }
                    let si = (sy * sw + sx) * 4;
                    let di = (dy as usize * cw as usize + dx as usize) * 4;
                    // ShmSurface is BGRA -> PNG expects RGBA
                    dst[di] = src[si + 2];
                    dst[di + 1] = src[si + 1];
                    dst[di + 2] = src[si];
                    dst[di + 3] = 0xff;
                }
            }
        };
        blit(&mut rgba, &self.surface, mr[0] - min_x, mr[1] - min_y);
        blit(&mut rgba, &self.flyout_surface, fr[0] - min_x, fr[1] - min_y);

        let file = fs::File::create(out_path).map_err(|e| format!("create png: {e}"))?;
        let mut enc = png::Encoder::new(file, cw, ch);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| format!("png hdr: {e}"))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| format!("png write: {e}"))
    }

    fn update_cursor_for_pos(&mut self, mx: i32, my: i32) {
        let Some(win) = self.win else {
            return;
        };
        let kind = match self.hit_boxes.iter().rev().find(|b| b.contains(mx, my)) {
            Some(hb) => match hb.cursor {
                HitCursor::Text => CursorKind::Text,
                HitCursor::Pointer => CursorKind::Pointer,
                HitCursor::Arrow => CursorKind::Arrow,
            },
            None => CursorKind::Arrow,
        };
        if let Some(ref mut cm) = self.cursors {
            cm.set(&self.conn, win, kind);
        }
    }

    // -----------------------------------------------------------------------
    // Right-Click Context Menus (via `show_context_menu_with_expose`)
    // -----------------------------------------------------------------------

    fn popup_menu_at(
        &mut self,
        items: &[MenuItem],
        root_x: i32,
        root_y: i32,
        light_override: Option<bool>,
    ) -> Option<String> {
        let (Some(win), Some(gc)) = (self.win, self.gc) else {
            return None;
        };
        let depth = self.depth;
        let conn = &self.conn;
        let surf = &self.surface;
        let mut on_expose = || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        };
        let chosen = if let Some(ref mut eng) = self.text_engine {
            context_menu::show_context_menu_with_expose(
                conn,
                self.screen_num,
                eng,
                &mut self.icons.loader,
                items,
                root_x,
                root_y,
                self.scale,
                None,
                light_override,
                Some(&mut on_expose),
            )
        } else {
            None
        };
        // Immediately re-present host surface after menu closes (zero uncomposited ghosts)
        let _ = self.surface.present(&self.conn, win, gc, self.depth);
        let _ = self.conn.flush();
        chosen
    }

    fn menu_light_flag(&self) -> bool {
        self.theme_mode == ThemeMode::Light
    }

    fn open_app_context_menu(
        &mut self,
        app_id: &str,
        folder_id: Option<&str>,
        root_x: i32,
        root_y: i32,
    ) {
        let is_pinned = self.cfg.pinned.iter().any(|p| p == app_id);
        let is_modern = self.cfg.layout == MenuLayout::Modern;
        let app_actions = self
            .apps
            .iter()
            .find(|a| a.id == app_id)
            .map(|a| a.actions.clone())
            .unwrap_or_default();
        let items = build_app_context_menu_items(
            is_pinned,
            is_modern,
            folder_id,
            &app_actions,
            &self.cfg.pinned_folders,
        );

        let light = Some(self.menu_light_flag());
        let Some(chosen) = self.popup_menu_at(&items, root_x, root_y, light) else {
            return;
        };

        if chosen == "open" {
            self.launch_app_by_id(app_id);
        } else if chosen == "run_admin" {
            self.last_action = format!("run_admin:{app_id}");
            let app_opt = self
                .apps
                .iter()
                .find(|a| a.id == app_id)
                .or_else(|| self.pins.get(app_id))
                .cloned();
            self.hide();
            if !is_dryrun() {
                if let Some(app) = app_opt {
                    spawn_desktop_exec_as_admin(&app.exec, &app.workdir, app.terminal);
                }
            }
        } else if let Some(idx_s) = chosen.strip_prefix("act:") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                if let Some(act) = app_actions.get(idx) {
                    let app_meta = self.apps.iter().find(|a| a.id == app_id).cloned();
                    self.last_action = format!("action:{app_id}:{}", act.name);
                    self.hide();
                    if !is_dryrun() {
                        let (wd, term) = app_meta
                            .map(|a| (a.workdir, a.terminal))
                            .unwrap_or_default();
                        spawn_desktop_exec(&act.exec, &wd, term);
                    }
                }
            }
        } else if chosen == "pin_start" {
            if !self.cfg.pinned.iter().any(|p| p == app_id) {
                self.cfg.pinned.push(app_id.to_string());
                self.persist_pins_and_folders();
                self.last_action = format!("pin:{app_id}");
                self.paint();
            }
        } else if chosen == "unpin_start" {
            self.cfg.pinned.retain(|p| p != app_id);
            for f in &mut self.cfg.pinned_folders {
                f.apps.retain(|a| a != app_id);
            }
            self.cfg.pinned_folders.retain(|f| !f.apps.is_empty());
            self.persist_pins_and_folders();
            self.last_action = format!("unpin:{app_id}");
            self.paint();
        } else if chosen == "move_front" {
            self.cfg.pinned =
                move_tile_to_front(&self.cfg.pinned, &self.cfg.pinned_folders, false, app_id);
            self.persist_pins_and_folders();
            self.paint();
        } else if chosen == "new_folder" {
            let suggested = suggest_folder_name(&[app_id.to_string()], &self.apps);
            let (np, nf, fid) = group_into_folder(
                &self.cfg.pinned,
                &self.cfg.pinned_folders,
                app_id,
                None,
                &suggested,
            );
            self.cfg.pinned = np;
            self.cfg.pinned_folders = nf;
            self.persist_pins_and_folders();
            self.open_folder_id = Some(fid);
            self.renaming_folder = true;
            self.folder_rename_buf = suggested;
            self.paint();
        } else if let Some(fid) = chosen.strip_prefix("add_folder:") {
            let (np, nf) =
                add_to_folder(&self.cfg.pinned, &self.cfg.pinned_folders, app_id, fid);
            self.cfg.pinned = np;
            self.cfg.pinned_folders = nf;
            self.persist_pins_and_folders();
            self.paint();
        } else if let Some(fid) = chosen.strip_prefix("rm_folder:") {
            let (np, nf) =
                remove_from_folder(&self.cfg.pinned, &self.cfg.pinned_folders, app_id, fid);
            self.cfg.pinned = np;
            self.cfg.pinned_folders = nf;
            self.persist_pins_and_folders();
            if !self.cfg.pinned_folders.iter().any(|f| f.id == fid) {
                self.open_folder_id = None;
            }
            self.paint();
        } else if chosen == "pin_taskbar" {
            self.last_action = format!("pin_taskbar:{app_id}");
            if let Some(app) = self
                .apps
                .iter()
                .find(|a| a.id == app_id)
                .or_else(|| self.pins.get(app_id))
                .cloned()
            {
                self.hide();
                if !is_dryrun() && !paths::in_automation() {
                    let _ = paths::spawn_reaped(
                        Command::new("nfua-taskbar")
                            .args(["--pin", &app.path.to_string_lossy()]),
                    );
                }
            }
        } else if chosen == "desktop_shortcut" {
            self.last_action = format!("desktop_shortcut:{app_id}");
            let app_opt = self
                .apps
                .iter()
                .find(|a| a.id == app_id)
                .or_else(|| self.pins.get(app_id))
                .cloned();
            self.hide();
            if !is_dryrun() && !paths::in_automation() {
                if let Some(app) = app_opt {
                    let desktop_dir = home_dir().join("Desktop");
                    let _ = create_desktop_shortcut_in_dir(&desktop_dir, &app);
                }
            }
        } else if chosen == "open_loc" {
            self.last_action = format!("open_loc:{app_id}");
            if let Some(app) = self
                .apps
                .iter()
                .find(|a| a.id == app_id)
                .or_else(|| self.pins.get(app_id))
                .cloned()
            {
                self.hide();
                if !is_dryrun() {
                    let target_file = if app.path.is_file() {
                        Some(app.path.clone())
                    } else {
                        // Fallback: resolve executable from Exec= line via PATH
                        let bin = app
                            .exec
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .trim_matches('"');
                        let p = PathBuf::from(bin);
                        if p.is_file() {
                            Some(p)
                        } else if !bin.is_empty() {
                            std::env::var_os("PATH").and_then(|pv| {
                                std::env::split_paths(&pv)
                                    .map(|d| d.join(bin))
                                    .find(|cand| cand.is_file())
                            })
                        } else {
                            None
                        }
                    };
                    if let Some(tf) = target_file {
                        let _ = paths::spawn_reaped(
                            Command::new("nfua-explorer").arg("--select").arg(&tf),
                        );
                    } else if let Some(parent) = app.path.parent().filter(|p| p.is_dir()) {
                        let _ = paths::spawn_reaped(Command::new("nfua-explorer").arg(parent));
                    }
                }
            }
        } else if chosen == "uninstall" {
            self.last_action = format!("uninstall:{app_id}");
            let app_name = self
                .apps
                .iter()
                .find(|a| a.id == app_id)
                .or_else(|| self.pins.get(app_id))
                .map(|a| a.name.clone())
                .unwrap_or_else(|| app_id.strip_suffix(".desktop").unwrap_or(app_id).to_string());
            self.hide();
            if !is_dryrun() && !paths::in_automation() {
                let _ = paths::spawn_reaped(
                    Command::new("nfua-programs").args(["--select", &app_name]),
                );
            }
        }
    }

    fn open_folder_context_menu(&mut self, folder_id: &str, root_x: i32, root_y: i32) {
        let items = vec![
            MenuItem::action("open", "Open folder"),
            MenuItem::action("rename", "Rename folder"),
            MenuItem::action("move_front", "Move to front"),
            MenuItem::Separator,
            MenuItem::action("ungroup", "Ungroup folder"),
        ];
        let light = Some(self.menu_light_flag());
        let Some(chosen) = self.popup_menu_at(&items, root_x, root_y, light) else {
            return;
        };
        match chosen.as_str() {
            "open" => {
                self.open_folder_id = Some(folder_id.to_string());
                self.renaming_folder = false;
                self.paint();
            }
            "rename" => {
                let cur = self
                    .cfg
                    .pinned_folders
                    .iter()
                    .find(|f| f.id == folder_id)
                    .map(|f| f.name.clone())
                    .unwrap_or_default();
                self.open_folder_id = Some(folder_id.to_string());
                self.renaming_folder = true;
                self.folder_rename_buf = cur;
                self.paint();
            }
            "move_front" => {
                self.cfg.pinned =
                    move_tile_to_front(&self.cfg.pinned, &self.cfg.pinned_folders, true, folder_id);
                self.persist_pins_and_folders();
                self.paint();
            }
            "ungroup" => {
                let (np, nf) =
                    ungroup_folder(&self.cfg.pinned, &self.cfg.pinned_folders, folder_id);
                self.cfg.pinned = np;
                self.cfg.pinned_folders = nf;
                self.open_folder_id = None;
                self.persist_pins_and_folders();
                self.paint();
            }
            _ => {}
        }
    }

    fn open_search_context_menu(&mut self, root_x: i32, root_y: i32) {
        let has_sel = self.search_box.has_selection();
        let has_text = !self.search_box.is_empty();
        let can_paste = match (self.win, self.clipboard.as_ref()) {
            (Some(win), Some(clip)) => clip.has_owner(&self.conn, win),
            _ => false,
        };
        let items = vec![
            MenuItem::action("cut", "Cut")
                .with_shortcut("Ctrl+X")
                .with_enabled(has_sel),
            MenuItem::action("copy", "Copy")
                .with_shortcut("Ctrl+C")
                .with_enabled(has_sel),
            MenuItem::action("paste", "Paste")
                .with_shortcut("Ctrl+V")
                .with_enabled(can_paste),
            MenuItem::Separator,
            MenuItem::action("select_all", "Select All")
                .with_shortcut("Ctrl+A")
                .with_enabled(has_text),
        ];
        let light = Some(self.menu_light_flag());
        let Some(chosen) = self.popup_menu_at(&items, root_x, root_y, light) else {
            return;
        };
        match chosen.as_str() {
            "cut" => {
                if let (Some(win), Some(ref mut clip)) = (self.win, self.clipboard.as_mut()) {
                    if let Some(txt) = self.search_box.cut_text() {
                        clip.set_text(&self.conn, win, txt);
                        self.refresh_search();
                        self.paint();
                    }
                }
            }
            "copy" => {
                if let (Some(win), Some(ref mut clip)) = (self.win, self.clipboard.as_mut()) {
                    if let Some(txt) = self.search_box.copy_text() {
                        clip.set_text(&self.conn, win, txt);
                    }
                }
            }
            "paste" => {
                if let (Some(win), Some(ref mut clip)) = (self.win, self.clipboard.as_mut()) {
                    if let Some(txt) =
                        clip.read_text(&self.conn, win, false, Duration::from_millis(120))
                    {
                        let clean = sanitize_paste_text(&txt);
                        if !clean.is_empty() {
                            self.close_flyout();
                            self.search_box.replace_selection_or_insert(&clean);
                            self.refresh_search();
                            self.paint();
                        }
                    }
                }
            }
            "select_all" => {
                if self.search_box.select_all() {
                    self.paint();
                }
            }
            _ => {}
        }
    }

    fn resolve_search_app_id(&self, hit: &SearchHit) -> Option<String> {
        if let Some(a) = self
            .apps
            .iter()
            .find(|a| a.id == hit.path_or_id || a.id.eq_ignore_ascii_case(&hit.path_or_id))
        {
            return Some(a.id.clone());
        }
        if self.pins.contains_key(&hit.path_or_id) {
            return Some(hit.path_or_id.clone());
        }
        if !hit.title.is_empty() {
            if let Some(a) = self
                .apps
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case(&hit.title))
            {
                return Some(a.id.clone());
            }
        }
        None
    }

    fn open_search_hit_context_menu(&mut self, hit: &SearchHit, root_x: i32, root_y: i32) {
        match hit.kind.as_str() {
            "app" => {
                if let Some(app_id) = self.resolve_search_app_id(hit) {
                    self.open_app_context_menu(&app_id, None, root_x, root_y);
                    return;
                }
                let items = vec![MenuItem::action("open", "Open")];
                let light = Some(self.menu_light_flag());
                if self.popup_menu_at(&items, root_x, root_y, light).as_deref() == Some("open") {
                    self.execute_action(HitAction::LaunchSearch(hit.clone()), None);
                }
            }
            "file" | "folder" => {
                self.open_file_context_menu(&hit.path_or_id, root_x, root_y);
            }
            "calc" => {
                let items = vec![MenuItem::action("copy", "Copy result")];
                let light = Some(self.menu_light_flag());
                if self.popup_menu_at(&items, root_x, root_y, light).as_deref() == Some("copy") {
                    if let (Some(win), Some(ref mut clip)) = (self.win, self.clipboard.as_mut()) {
                        clip.set_text(&self.conn, win, hit.title.clone());
                    }
                }
            }
            _ => {
                let mut items = vec![MenuItem::action("open", "Open")];
                if !hit.path_or_id.is_empty() {
                    items.push(MenuItem::Separator);
                    items.push(MenuItem::action("copy", "Copy"));
                }
                let light = Some(self.menu_light_flag());
                match self.popup_menu_at(&items, root_x, root_y, light).as_deref() {
                    Some("open") => {
                        self.execute_action(HitAction::LaunchSearch(hit.clone()), None);
                    }
                    Some("copy") => {
                        if let (Some(win), Some(ref mut clip)) = (self.win, self.clipboard.as_mut())
                        {
                            clip.set_text(&self.conn, win, hit.path_or_id.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn open_file_context_menu(&mut self, path_str: &str, root_x: i32, root_y: i32) {
        let p = PathBuf::from(path_str);
        let is_dir = p.is_dir();
        let mut items = vec![MenuItem::action("open", "Open")];
        if !is_dir {
            items.push(MenuItem::action("open_loc", "Open file location"));
        }
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("copy_path", "Copy path"));
        let light = Some(self.menu_light_flag());
        match self.popup_menu_at(&items, root_x, root_y, light).as_deref() {
            Some("open") => {
                self.execute_action(HitAction::OpenRecentFile(path_str.to_string()), None);
            }
            Some("open_loc") => {
                self.last_action = format!("open_loc:{path_str}");
                self.hide();
                if !is_dryrun() {
                    if p.exists() {
                        let _ = paths::spawn_reaped(
                            Command::new("nfua-explorer").arg("--select").arg(&p),
                        );
                    } else if let Some(parent) = p.parent().filter(|d| d.is_dir()) {
                        let _ = paths::spawn_reaped(Command::new("nfua-explorer").arg(parent));
                    }
                }
            }
            Some("copy_path") => {
                if let (Some(win), Some(ref mut clip)) = (self.win, self.clipboard.as_mut()) {
                    clip.set_text(&self.conn, win, path_str.to_string());
                }
            }
            _ => {}
        }
    }

    fn handle_search_mouse_press(&mut self, mx: i32, my: i32, shift: bool) {
        self.close_flyout();
        self.renaming_folder = false;
        let idx = search_char_index_at_x(
            &self.search_box.text,
            &mut self.text_engine,
            &self.search_metrics,
            self.scale,
            mx,
        );
        let now = Instant::now();
        let max_dist = (6.0 * self.scale).round() as i32;
        let rapid = self
            .search_mouse
            .last_click_time
            .map(|t| now.saturating_duration_since(t) <= Duration::from_millis(400))
            .unwrap_or(false)
            && (mx - self.search_mouse.last_click_pos.0).abs() <= max_dist
            && (my - self.search_mouse.last_click_pos.1).abs() <= max_dist;
        self.search_mouse.click_count = if rapid {
            match self.search_mouse.click_count {
                1 => 2,
                2 => 3,
                _ => 1,
            }
        } else {
            1
        };
        self.search_mouse.last_click_time = Some(now);
        self.search_mouse.last_click_pos = (mx, my);
        self.search_mouse.dragging = true;

        if shift && self.search_mouse.click_count == 1 {
            self.search_box.move_cursor(idx, true);
            self.search_mouse.drag_mode = Some(SearchDragMode::Char);
        } else {
            match self.search_mouse.click_count {
                1 => {
                    self.search_box.cursor = idx;
                    self.search_box.sel_anchor = Some(idx);
                    self.search_mouse.drag_mode = Some(SearchDragMode::Char);
                }
                2 => {
                    let (a, b) = self.search_box.word_bounds_at(idx);
                    self.search_box.select_word_at(idx);
                    self.search_mouse.drag_mode = Some(SearchDragMode::Word {
                        base_a: a,
                        base_b: b,
                    });
                }
                _ => {
                    self.search_box.select_all();
                    self.search_mouse.drag_mode = Some(SearchDragMode::All);
                }
            }
        }
        self.paint();
    }

    fn handle_search_mouse_drag(&mut self, mx: i32) {
        let Some(mode) = self.search_mouse.drag_mode else {
            return;
        };
        let idx = search_char_index_at_x(
            &self.search_box.text,
            &mut self.text_engine,
            &self.search_metrics,
            self.scale,
            mx,
        );
        let changed = match mode {
            SearchDragMode::Char => {
                if self.search_box.sel_anchor.is_none() {
                    self.search_box.sel_anchor = Some(self.search_box.cursor);
                }
                let c = self.search_box.cursor != idx;
                self.search_box.cursor = idx;
                c
            }
            SearchDragMode::Word { base_a, base_b } => {
                self.search_box.select_word_range(base_a, base_b, idx)
            }
            SearchDragMode::All => false,
        };
        if changed {
            self.paint();
        }
    }

    fn handle_search_mouse_release(&mut self) {
        self.search_mouse.dragging = false;
        self.search_mouse.drag_mode = None;
        if self.search_box.sel_anchor == Some(self.search_box.cursor) {
            self.search_box.sel_anchor = None;
        }
        if let Some(sel) = self.search_box.selected_text() {
            if let (Some(win), Some(ref mut clip)) = (self.win, self.clipboard.as_mut()) {
                clip.set_primary(&self.conn, win, sel);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Execution Helpers
    // -----------------------------------------------------------------------

    fn launch_app_by_id(&mut self, id: &str) {
        self.last_action = format!("launch:{id}");
        let app_opt = self
            .apps
            .iter()
            .find(|a| a.id == id)
            .or_else(|| self.pins.get(id))
            .cloned();
        self.hide();
        if !is_dryrun() {
            record_usage(id);
            if let Some(a) = app_opt {
                nfua_common_rs::x11::notify_app_starting(nfua_common_rs::x11::app_starting_timeout_ms(&a.exec));
                spawn_desktop_exec(&a.exec, &a.workdir, a.terminal);
            }
        }
    }

    fn open_path_external(&mut self, path: &str) {
        self.last_action = format!("open_path:{path}");
        self.hide();
        if !is_dryrun() {
            nfua_common_rs::x11::notify_app_starting(6_000);
            let _ = paths::spawn_reaped(Command::new("xdg-open").arg(path));
        }
    }

    fn open_dir_external(&mut self, dir: PathBuf) {
        self.last_action = format!("open_dir:{}", dir.display());
        self.hide();
        if !is_dryrun() {
            nfua_common_rs::x11::notify_app_starting(6_000);
            if paths::spawn_reaped(Command::new("nfua-explorer").arg(&dir)).is_err() {
                let _ = paths::spawn_reaped(Command::new("xdg-open").arg(&dir));
            }
        }
    }

    fn execute_power(&mut self, key: &str) {
        self.last_action = format!("power:{key}");
        self.hide();
        if power_refused() {
            return;
        }
        if let Some(def) = POWER_DEFS.iter().find(|d| d.key == key) {
            match def.run {
                PowerRun::Leave(how) => {
                    let _ = session::leave_session(how);
                }
                PowerRun::Command(argv) => {
                    if let Some((cmd, args)) = argv.split_first() {
                        let _ = paths::spawn_reaped(Command::new(cmd).args(args));
                    }
                }
            }
        }
    }

    fn commit_folder_rename(&mut self) {
        if let Some(ref fid) = self.open_folder_id {
            let new_name = self.folder_rename_buf.trim().to_string();
            if !new_name.is_empty() {
                self.cfg.pinned_folders = rename_folder(&self.cfg.pinned_folders, fid, &new_name);
                self.persist_pins_and_folders();
            }
        }
        self.renaming_folder = false;
    }

    fn execute_action(&mut self, action: HitAction, _click_root: Option<(i32, i32)>) {
        match action {
            HitAction::ToggleAllPrograms => {
                self.hover.disarm_all_programs();
                self.close_flyout();
                self.page = match self.page {
                    PageMode::Home => PageMode::AllPrograms,
                    PageMode::AllPrograms | PageMode::Search => {
                        self.search_box.clear();
                        self.search_hits.clear();
                        PageMode::Home
                    }
                };
                self.scroll_offset = 0;
                self.selected_idx = None;
                self.open_folder_id = None;
                self.paint();
            }
            HitAction::ToggleFullGrid => {
                self.close_flyout();
                self.cfg.modern_show_recent = !self.cfg.modern_show_recent;
                let mut patch = Map::new();
                patch.insert("modern_show_recent".into(), json!(self.cfg.modern_show_recent));
                patch.insert("show_recent".into(), json!(self.cfg.modern_show_recent));
                self.raw_cfg
                    .insert("modern_show_recent".into(), json!(self.cfg.modern_show_recent));
                let _ = config::merge_write(&config_path(), &patch, &[], false);
                self.scroll_offset = 0;
                self.last_action = format!("modern_show_recent:{}", self.cfg.modern_show_recent);
                self.paint();
            }
            HitAction::ToggleCategory(cat) => {
                self.close_flyout();
                if self.expanded_category.as_deref() == Some(cat.as_str()) {
                    self.expanded_category = None;
                } else {
                    self.expanded_category = Some(cat);
                }
                self.paint();
            }
            HitAction::OpenFolder(fid) => {
                self.close_flyout();
                let name = self
                    .cfg
                    .pinned_folders
                    .iter()
                    .find(|f| f.id == fid)
                    .map(|f| f.name.clone())
                    .unwrap_or_default();
                self.open_folder_id = Some(fid);
                self.renaming_folder = false;
                self.folder_rename_buf = name;
                self.hover_idx = None;
                self.selected_idx = None;
                self.paint();
            }
            HitAction::CloseFolder => {
                self.close_flyout();
                self.commit_folder_rename();
                self.open_folder_id = None;
                self.hover_idx = None;
                self.paint();
            }
            HitAction::UngroupFolder(fid) => {
                self.close_flyout();
                let (np, nf) = ungroup_folder(&self.cfg.pinned, &self.cfg.pinned_folders, &fid);
                self.cfg.pinned = np;
                self.cfg.pinned_folders = nf;
                self.open_folder_id = None;
                self.renaming_folder = false;
                self.persist_pins_and_folders();
                self.last_action = format!("ungroup:{fid}");
                self.paint();
            }
            HitAction::FocusFolderRename => {
                self.renaming_folder = true;
                self.paint();
            }
            HitAction::FocusSearch => {
                self.close_flyout();
                self.renaming_folder = false;
                self.search_box.collapse_to_end();
                self.paint();
            }
            HitAction::LaunchApp(id) => {
                self.launch_app_by_id(&id);
            }
            HitAction::OpenRecentFile(path) => {
                self.open_path_external(&path);
            }
            HitAction::LaunchSearch(hit) => {
                self.last_action = format!("search_launch:{}", hit.title);
                if !is_dryrun() && !hit.searchd_key.is_empty() {
                    let q = self.search_box.text.trim().to_string();
                    notify_searchd_opened(&hit.searchd_key, &hit.title, &q);
                }
                match hit.kind.as_str() {
                    "app" => {
                        let known_app = self.apps.iter().any(|a| a.id == hit.path_or_id)
                            || self.pins.contains_key(&hit.path_or_id);
                        if known_app {
                            self.launch_app_by_id(&hit.path_or_id);
                        } else if !hit.argv.is_empty() {
                            self.hide();
                            if !is_dryrun() {
                                if let Some((cmd, args)) = hit.argv.split_first() {
                                    if hit.terminal {
                                        let _ = paths::spawn_reaped(
                                            Command::new("xfce4-terminal")
                                                .arg("-x")
                                                .arg(cmd)
                                                .args(args),
                                        );
                                    } else {
                                        let _ = paths::spawn_reaped(Command::new(cmd).args(args));
                                    }
                                }
                            }
                        } else {
                            self.launch_app_by_id(&hit.path_or_id);
                        }
                    }
                    "setting" | "command" => {
                        self.hide();
                        if !is_dryrun() {
                            if let Some((cmd, args)) = hit.argv.split_first() {
                                if hit.terminal {
                                    let _ = paths::spawn_reaped(
                                        Command::new("xfce4-terminal")
                                            .arg("-x")
                                            .arg(cmd)
                                            .args(args),
                                    );
                                } else {
                                    let _ = paths::spawn_reaped(Command::new(cmd).args(args));
                                }
                            } else if hit.path_or_id.ends_with(".desktop") {
                                if let Some(a) = self
                                    .apps
                                    .iter()
                                    .find(|a| a.id == hit.path_or_id)
                                    .cloned()
                                {
                                    spawn_desktop_exec(&a.exec, &a.workdir, a.terminal);
                                }
                            }
                        }
                    }
                    "control" => {
                        let cp_cmd = if !hit.argv.is_empty() {
                            Some(hit.argv.clone())
                        } else {
                            self.control_panel_items
                                .iter()
                                .find(|c| c.id == hit.path_or_id)
                                .map(|c| c.cmd.clone())
                        };
                        self.hide();
                        if !is_dryrun() {
                            if let Some(cmd_vec) = cp_cmd {
                                if let Some((cmd, args)) = cmd_vec.split_first() {
                                    let _ = paths::spawn_reaped(Command::new(cmd).args(args));
                                }
                            }
                        }
                    }
                    "folder" => {
                        self.open_dir_external(PathBuf::from(&hit.path_or_id));
                    }
                    "calc" => {
                        if let (Some(win), Some(ref mut clip)) = (self.win, self.clipboard.as_mut())
                        {
                            clip.set_text(&self.conn, win, hit.path_or_id.clone());
                        }
                        self.hide();
                    }
                    _ => {
                        self.open_path_external(&hit.path_or_id);
                    }
                }
            }
            HitAction::OpenLink(url) => {
                self.last_action = format!("open_link:{url}");
                self.hide();
                if !is_dryrun() {
                    let _ = paths::spawn_reaped(Command::new("xdg-open").arg(url));
                }
            }
            HitAction::AccountButton => {
                self.open_dir_external(home_dir());
            }
            HitAction::RightItem(label) => {
                let h = home_dir();
                match label.as_str() {
                    "user" => self.open_dir_external(h),
                    "Documents" => self.open_dir_external(h.join("Documents")),
                    "Pictures" => self.open_dir_external(h.join("Pictures")),
                    "Downloads" => self.open_dir_external(h.join("Downloads")),
                    "This PC" | "My PC" => {
                        self.last_action = "this_pc".into();
                        self.hide();
                        if !is_dryrun() {
                            let _ =
                                paths::spawn_reaped(Command::new("nfua-explorer").arg("--computer"));
                        }
                    }
                    "Settings" => {
                        self.last_action = "settings".into();
                        self.hide();
                        if !is_dryrun() {
                            let _ = paths::spawn_reaped(&mut Command::new("nfua-settings"));
                        }
                    }
                    "Control Panel" => {
                        self.last_action = "control_panel".into();
                        self.hide();
                        if !is_dryrun() {
                            let _ =
                                paths::spawn_reaped(Command::new("nfua-settings").arg("--control"));
                        }
                    }
                    "Uninstall a program" => {
                        self.last_action = "programs".into();
                        self.hide();
                        if !is_dryrun() {
                            let _ = paths::spawn_reaped(&mut Command::new("nfua-programs"));
                        }
                    }
                    "Run..." => {
                        self.last_action = "run".into();
                        self.hide();
                        if !is_dryrun() {
                            let _ = paths::spawn_reaped(&mut Command::new("nfua-run"));
                        }
                    }
                    _ => {
                        self.last_action = format!("right:{label}");
                        self.hide();
                    }
                }
            }
            HitAction::RecentItemsMenu => {
                self.hover.pending = None;
                let anchor = self.anchor_for_action(|a| matches!(a, HitAction::RecentItemsMenu));
                self.open_flyout_for(FlyoutKind::RecentItems, anchor, false);
            }
            HitAction::ControlPanelMenu => {
                // Clicking Control Panel itself launches Control Panel (matching Python 1:1);
                // hovering opens the live Control Panel flyout!
                self.last_action = "control_panel".into();
                self.hide();
                if !is_dryrun() {
                    let _ = paths::spawn_reaped(Command::new("nfua-settings").arg("--control"));
                }
            }
            HitAction::PowerMain => {
                let key = self.cfg.power_button.clone();
                self.execute_power(&key);
            }
            HitAction::PowerMenu => {
                self.hover.pending = None;
                let excl = self.cfg.layout == MenuLayout::Classic;
                let kind = FlyoutKind::Power { exclude_main: excl };
                if self.open_flyout.as_ref().map(|f| &f.kind) == Some(&kind)
                    && self.cfg.layout == MenuLayout::Modern
                {
                    self.close_flyout();
                    self.paint();
                } else {
                    let anchor = self.anchor_for_action(|a| matches!(a, HitAction::PowerMenu));
                    self.open_flyout_for(kind, anchor, false);
                }
            }
            HitAction::Scrollbar => {}
        }
    }

    // -----------------------------------------------------------------------
    // Keyboard Handling (Physical Keys + US & Ukrainian Cyrillic + Clipboard)
    // -----------------------------------------------------------------------

    fn handle_key_press(&mut self, kc: u8, state: u16) -> bool {
        let shift = (state & 0x01) != 0;
        let ctrl = (state & 0x04) != 0;
        let alt = (state & 0x08) != 0;
        let g0 = self.phys_keys.group0_keysym(kc);

        // 1. Folder Rename Input Mode
        if self.renaming_folder && self.open_folder_id.is_some() {
            if self.phys_keys.is_keycode(kc, XK_ESCAPE) {
                self.renaming_folder = false;
                self.paint();
                return false;
            }
            if self.phys_keys.is_keycode(kc, XK_RETURN) || self.phys_keys.is_keycode(kc, XK_KP_ENTER) {
                self.commit_folder_rename();
                self.paint();
                return false;
            }
            if self.phys_keys.is_keycode(kc, XK_BACKSPACE) {
                if ctrl {
                    self.folder_rename_buf.clear();
                } else {
                    self.folder_rename_buf.pop();
                }
                self.paint();
                return false;
            }
            if ctrl && !alt {
                if g0 == b'v' as u32 || g0 == b'V' as u32 {
                    if let (Some(win), Some(ref mut clip)) = (self.win, self.clipboard.as_mut()) {
                        if let Some(txt) = clip.read_text(&self.conn, win, false, Duration::from_millis(120)) {
                            let clean: String = txt.chars().filter(|c| !c.is_control()).take(48).collect();
                            self.folder_rename_buf.push_str(&clean);
                            self.paint();
                        }
                    }
                    return false;
                }
                if g0 == b'u' as u32 || g0 == b'U' as u32 {
                    self.folder_rename_buf.clear();
                    self.paint();
                    return false;
                }
            }
            if !ctrl && !alt {
                if let Some(ch) = self.kb_map.decode_char(kc, state) {
                    if self.folder_rename_buf.chars().count() < 48 {
                        self.folder_rename_buf.push(ch);
                        self.paint();
                    }
                }
            }
            return false;
        }

        // 1b. Open Flyout Keyboard Navigation (Escape / Left / Up / Down / Enter)
        if self.open_flyout.is_some() {
            if self.phys_keys.is_keycode(kc, XK_ESCAPE) || self.phys_keys.is_keycode(kc, XK_LEFT) {
                self.hover.pending = None;
                self.close_flyout();
                self.paint();
                return false;
            }
            if self.phys_keys.is_keycode(kc, XK_DOWN) {
                if let Some(ref mut fly) = self.open_flyout {
                    if fly.step_selection(true) {
                        self.paint_flyout_window();
                    }
                }
                return false;
            }
            if self.phys_keys.is_keycode(kc, XK_UP) {
                if let Some(ref mut fly) = self.open_flyout {
                    if fly.step_selection(false) {
                        self.paint_flyout_window();
                    }
                }
                return false;
            }
            if self.phys_keys.is_keycode(kc, XK_RETURN) || self.phys_keys.is_keycode(kc, XK_KP_ENTER) {
                let act = self
                    .open_flyout
                    .as_ref()
                    .and_then(|f| f.active_idx().and_then(|i| f.items.get(i)))
                    .filter(|it| it.is_selectable())
                    .and_then(|it| it.action.clone());
                if let Some(fa) = act {
                    self.execute_flyout_action(fa);
                    return !self.visible;
                }
            }
        }

        // 2. Escape: closes Folder Overlay first, then clears search, then hides menu
        if self.phys_keys.is_keycode(kc, XK_ESCAPE) {
            if self.open_folder_id.is_some() {
                self.open_folder_id = None;
                self.paint();
                return false;
            }
            if !self.search_box.is_empty() {
                self.search_box.clear();
                self.refresh_search();
                self.paint();
                return false;
            }
            self.hide_with_restore(true);
            return true;
        }

        // 3. Enter: activates selected item (or first search hit)
        if self.phys_keys.is_keycode(kc, XK_RETURN) || self.phys_keys.is_keycode(kc, XK_KP_ENTER) {
            if let Some(idx) = self.selected_idx {
                if let Some(hb) = self.hit_boxes.get(idx).cloned() {
                    self.execute_action(hb.action, None);
                    return !self.visible;
                }
            } else if self.page == PageMode::Search && !self.search_hits.is_empty() {
                let hit = self.search_hits[0].clone();
                self.execute_action(HitAction::LaunchSearch(hit), None);
                return !self.visible;
            }
            return false;
        }

        // 4. Arrow / Tab / Home / End Navigation
        if self.phys_keys.is_keycode(kc, XK_DOWN) || self.phys_keys.is_keycode(kc, XK_TAB) {
            if !self.hit_boxes.is_empty() {
                let step = if self.cfg.layout == MenuLayout::Modern
                    && self.page == PageMode::Home
                    && self.open_folder_id.is_none()
                    && !self.phys_keys.is_keycode(kc, XK_TAB)
                {
                    self.cfg.modern_spec().cols
                } else {
                    1
                };
                let next = match self.selected_idx {
                    None => 0,
                    Some(i) => (i + step).min(self.hit_boxes.len() - 1),
                };
                self.selected_idx = Some(next);
                self.paint();
            }
            return false;
        }
        if self.phys_keys.is_keycode(kc, XK_UP) {
            if !self.hit_boxes.is_empty() {
                let step = if self.cfg.layout == MenuLayout::Modern
                    && self.page == PageMode::Home
                    && self.open_folder_id.is_none()
                {
                    self.cfg.modern_spec().cols
                } else {
                    1
                };
                let next = match self.selected_idx {
                    None => self.hit_boxes.len() - 1,
                    Some(i) => i.saturating_sub(step),
                };
                self.selected_idx = Some(next);
                self.paint();
            }
            return false;
        }

        // Search box cursor & selection navigation (Home / End, or Left / Right when search has text)
        if self.phys_keys.is_keycode(kc, XK_HOME) || self.phys_keys.is_keycode(kc, XK_END) {
            if !self.search_box.is_empty() {
                let sym = if self.phys_keys.is_keycode(kc, XK_HOME) {
                    XK_HOME
                } else {
                    XK_END
                };
                if self.search_box.apply_key(sym, None, ctrl, shift, alt)
                    != SearchEditEffect::Unchanged
                {
                    self.paint();
                }
            }
            return false;
        }
        if self.phys_keys.is_keycode(kc, XK_RIGHT) {
            if !self.search_box.is_empty() {
                if self.search_box.apply_key(XK_RIGHT, None, ctrl, shift, alt)
                    != SearchEditEffect::Unchanged
                {
                    self.paint();
                }
                return false;
            }
            if self.cfg.layout == MenuLayout::Classic {
                if let Some(idx) = self.selected_idx.or(self.hover_idx) {
                    if let Some(hb) = self.hit_boxes.get(idx).cloned() {
                        if let Some(HoverTrigger::Flyout(kind)) = Self::hover_trigger_for_action(
                            self.cfg.layout,
                            self.page,
                            self.search_box.is_empty(),
                            &self.apps,
                            &hb.action,
                        ) {
                            let anchor = [
                                self.win_rect[0] + hb.x,
                                self.win_rect[1] + hb.y,
                                hb.w,
                                hb.h,
                            ];
                            self.hover.pending = None;
                            self.open_flyout_for(kind, anchor, true);
                            return false;
                        }
                    }
                }
            } else if self.cfg.layout == MenuLayout::Modern && !self.hit_boxes.is_empty() {
                let next = match self.selected_idx {
                    None => 0,
                    Some(i) => (i + 1).min(self.hit_boxes.len() - 1),
                };
                self.selected_idx = Some(next);
                self.paint();
            }
            return false;
        }
        if self.phys_keys.is_keycode(kc, XK_LEFT) {
            if !self.search_box.is_empty() {
                if self.search_box.apply_key(XK_LEFT, None, ctrl, shift, alt)
                    != SearchEditEffect::Unchanged
                {
                    self.paint();
                }
                return false;
            }
            if self.cfg.layout == MenuLayout::Modern && !self.hit_boxes.is_empty() {
                if let Some(i) = self.selected_idx {
                    self.selected_idx = Some(i.saturating_sub(1));
                    self.paint();
                }
            }
            return false;
        }

        // 5. Backspace / Delete (including Ctrl+Backspace & Ctrl+Delete — handled BEFORE ctrl catch-all!)
        if self.phys_keys.is_keycode(kc, XK_BACKSPACE) || self.phys_keys.is_keycode(kc, XK_DELETE) {
            let sym = if self.phys_keys.is_keycode(kc, XK_BACKSPACE) {
                XK_BACKSPACE
            } else {
                XK_DELETE
            };
            if self.search_box.apply_key(sym, None, ctrl, shift, alt)
                == SearchEditEffect::TextChanged
            {
                self.close_flyout();
                self.refresh_search();
                self.paint();
            }
            return false;
        }

        // 6. Select-All & Clipboard shortcuts (Ctrl+A / Ctrl+C / Ctrl+X / Ctrl+V / Ctrl+U) — physical keycode safe!
        if ctrl && !alt {
            if g0 == b'a' as u32 || g0 == b'A' as u32 {
                if self.search_box.select_all() {
                    self.paint();
                }
                return false;
            }
            if g0 == b'v' as u32 || g0 == b'V' as u32 {
                if let (Some(win), Some(ref mut clip)) = (self.win, self.clipboard.as_mut()) {
                    if let Some(txt) = clip.read_text(&self.conn, win, false, Duration::from_millis(120)) {
                        let clean = sanitize_paste_text(&txt);
                        if !clean.is_empty() {
                            self.close_flyout();
                            self.search_box.replace_selection_or_insert(&clean);
                            self.refresh_search();
                            self.paint();
                        }
                    }
                }
                return false;
            }
            if g0 == b'c' as u32 || g0 == b'C' as u32 {
                if let (Some(win), Some(ref mut clip)) = (self.win, self.clipboard.as_mut()) {
                    if let Some(txt) = self.search_box.copy_text() {
                        clip.set_text(&self.conn, win, txt);
                    }
                }
                return false;
            }
            if g0 == b'x' as u32 || g0 == b'X' as u32 {
                if let (Some(win), Some(ref mut clip)) = (self.win, self.clipboard.as_mut()) {
                    if let Some(txt) = self.search_box.cut_text() {
                        clip.set_text(&self.conn, win, txt);
                        self.refresh_search();
                        self.paint();
                    }
                }
                return false;
            }
            if g0 == b'u' as u32 || g0 == b'U' as u32 {
                if self.search_box.clear() {
                    self.refresh_search();
                    self.paint();
                }
                return false;
            }
            return false;
        }

        // 7. Live US + Ukrainian Cyrillic Instant Search Typing (replaces active selection!)
        if !ctrl && !alt {
            if let Some(ch) = self.kb_map.decode_char(kc, state) {
                if self.search_box.apply_key(g0, Some(ch), false, shift, false)
                    == SearchEditEffect::TextChanged
                {
                    self.close_flyout();
                    self.hover.pending = None;
                    self.refresh_search();
                    self.paint();
                }
            }
        }
        false
    }

    // -----------------------------------------------------------------------
    // Drag-to-Reorder & Drag-to-Group Evaluation (Modern Grid)
    // -----------------------------------------------------------------------

    fn evaluate_grid_drag(&mut self, mx: i32, my: i32) {
        let Some(ref mut drag) = self.grid_drag else {
            return;
        };
        drag.group_target = None;
        drag.insert_before = None;
        let src_idx = drag.press_tile;
        let src_is_app = matches!(self.modern_tiles.get(src_idx), Some(ModernTileEntry::App(_)));

        for hb in &self.hit_boxes {
            let Some(tidx) = hb.tile_idx else {
                continue;
            };
            if !hb.contains(mx, my) {
                continue;
            }
            if tidx == src_idx {
                return;
            }
            let margin = ((hb.w as f32) * 0.20).round().max(8.0) as i32;
            if src_is_app && mx >= hb.x + margin && mx <= hb.x + hb.w - margin {
                drag.group_target = Some(tidx);
                return;
            }
            let before = mx < hb.x + hb.w / 2;
            drag.insert_before = Some(if before { tidx } else { tidx + 1 });
            return;
        }
    }

    fn finish_grid_drag(&mut self, mx: i32, my: i32) {
        self.evaluate_grid_drag(mx, my);
        let Some(drag) = self.grid_drag.take() else {
            return;
        };
        if !drag.dragging {
            return;
        }
        if let Some(tgt_idx) = drag.group_target {
            if let (Some(ModernTileEntry::App(src_id)), Some(tgt)) = (
                self.modern_tiles.get(drag.press_tile).cloned(),
                self.modern_tiles.get(tgt_idx).cloned(),
            ) {
                match tgt {
                    ModernTileEntry::Folder { id, .. } => {
                        let (np, nf) =
                            add_to_folder(&self.cfg.pinned, &self.cfg.pinned_folders, &src_id, &id);
                        self.cfg.pinned = np;
                        self.cfg.pinned_folders = nf;
                        self.persist_pins_and_folders();
                    }
                    ModernTileEntry::App(tgt_id) => {
                        let suggested =
                            suggest_folder_name(&[tgt_id.clone(), src_id.clone()], &self.apps);
                        let (np, nf, fid) = group_into_folder(
                            &self.cfg.pinned,
                            &self.cfg.pinned_folders,
                            &src_id,
                            Some(&tgt_id),
                            &suggested,
                        );
                        self.cfg.pinned = np;
                        self.cfg.pinned_folders = nf;
                        self.persist_pins_and_folders();
                        self.open_folder_id = Some(fid);
                        self.renaming_folder = true;
                        self.folder_rename_buf = suggested;
                    }
                }
                self.paint();
                return;
            }
        }
        if let Some(ins_idx) = drag.insert_before {
            let np = reorder_tile(
                &self.cfg.pinned,
                &self.cfg.pinned_folders,
                &self.modern_tiles,
                drag.press_tile,
                ins_idx,
            );
            if np != self.cfg.pinned {
                self.cfg.pinned = np;
                self.persist_pins_and_folders();
            }
        }
        self.paint();
    }

    // -----------------------------------------------------------------------
    // Status Map & Daemon Event Loop
    // -----------------------------------------------------------------------

    fn state_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("app".into(), json!(APP));
        m.insert("open".into(), json!(self.visible));
        m.insert("layout".into(), json!(self.cfg.layout.as_str()));
        m.insert("size_preset".into(), json!(self.cfg.size.as_str()));
        m.insert("size".into(), json!(self.cfg.size.as_str()));
        m.insert("modern_show_recent".into(), json!(self.cfg.modern_show_recent));
        m.insert("show_recent".into(), json!(self.cfg.modern_show_recent));
        m.insert("corner_radius".into(), json!(self.cfg.corner_radius));
        m.insert("hover_ms".into(), json!(self.cfg.hover_ms));
        m.insert(
            "page".into(),
            json!(match self.page {
                PageMode::Home => "home",
                PageMode::AllPrograms => "all_programs",
                PageMode::Search => "search",
            }),
        );
        m.insert("open_folder".into(), json!(self.open_folder_id));
        m.insert(
            "open_flyout".into(),
            json!(self.open_flyout.as_ref().map(|f| f.kind.key_name())),
        );
        m.insert(
            "flyout_rect".into(),
            json!(self.open_flyout.as_ref().map(|f| f.rect)),
        );
        m.insert(
            "flyout_hovered".into(),
            json!(self.open_flyout.as_ref().and_then(|f| f.hovered_idx)),
        );
        m.insert(
            "flyout_items".into(),
            json!(self.open_flyout.as_ref().map(|f| f.items.len()).unwrap_or(0)),
        );
        m.insert(
            "pinned_folders_count".into(),
            json!(self.cfg.pinned_folders.len()),
        );
        m.insert("rect".into(), json!(self.win_rect));
        m.insert("apps_count".into(), json!(self.apps.len()));
        m.insert("catalog_reloads".into(), json!(self.catalog_reloads));
        m.insert("search_hits".into(), json!(self.search_hits.len()));
        m.insert(
            "search_from_searchd".into(),
            json!(self.search_hits.iter().any(|h| h.from_searchd)),
        );
        m.insert("search_query".into(), json!(self.search_box.text));
        m.insert(
            "last_open_ms".into(),
            json!((self.last_open_ms * 100.0).round() / 100.0),
        );
        m.insert("last_action".into(), json!(self.last_action));
        m.insert("user".into(), json!(display_user_raw()));
        m.insert("display".into(), json!(env::var("DISPLAY").unwrap_or_default()));
        m.insert("socket".into(), json!(socket_path().to_string_lossy()));
        m.insert("config".into(), json!(config_path().to_string_lossy()));
        m.insert("theme".into(), json!(self.theme_mode.as_str()));
        m.insert("ui_style".into(), json!(self.ui_style.as_str()));
        m.insert("smoothing".into(), json!(self.smoothing.as_str()));
        m
    }

    fn apply_config_updates(&mut self, updates: Vec<(String, Value)>) {
        let mut patch = Map::new();
        for (k, v) in updates {
            // Sync canonical & alias keys bidirectionally
            if k == "size_preset" || k == "size" {
                if let Some(s) = v.as_str() {
                    let preset = match s {
                        "compact" => SizePreset::Compact,
                        "large" => SizePreset::Large,
                        _ => SizePreset::Normal,
                    };
                    let cp = classic_preset_spec(preset);
                    patch.insert("size_preset".into(), json!(preset.as_str()));
                    patch.insert("size".into(), json!(preset.as_str()));
                    patch.insert("width".into(), json!(cp.width));
                    patch.insert("right_width".into(), json!(cp.right_width));
                    patch.insert("height".into(), json!(cp.height));
                    patch.insert("row_height".into(), json!(cp.row_height));
                    patch.insert("icon_size".into(), json!(cp.icon_size));
                    patch.insert("font_px".into(), json!(cp.font_px));
                }
            } else if k == "modern_show_recent" || k == "show_recent" {
                patch.insert("modern_show_recent".into(), v.clone());
                patch.insert("show_recent".into(), v.clone());
            } else {
                patch.insert(k, v);
            }
        }
        for (k, v) in &patch {
            self.raw_cfg.insert(k.clone(), v.clone());
        }
        let _ = config::merge_write(&config_path(), &patch, &[], false);
        self.cfg = MenuSettings::from_raw(&self.raw_cfg, &self.table);
        if let Some(ov) = self.layout_override {
            self.cfg.layout = ov;
        }
        self.rebuild_modern_tiles();
        if self.visible {
            self.reposition_and_paint();
        }
    }

    fn pin_dropped_paths(&mut self, paths: &[PathBuf]) {
        let added = pin_paths_into_list(paths, &mut self.cfg.pinned);
        if !added.is_empty() {
            self.pins = load_pins();
            self.persist_pins_and_folders();
            self.last_action = format!("xdnd_pin:{}", added.join(","));
            self.drag_no_grab = false;
            if self.visible {
                self.paint();
            }
        }
    }

    fn drain_x11_events(
        &mut self,
        active_grab: &mut ActiveInputGrab<'_>,
        last_grab_attempt: &mut Option<Instant>,
    ) {
        // Coalesce rapid MotionNotify events in root coordinates for zero-flicker 160 Hz hover/drag
        // across BOTH the main Start Menu window and any open flyout popup window!
        let mut pending_motion_root: Option<(i32, i32)> = None;

        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            match ev {
                Event::MappingNotify(_) => {
                    self.phys_keys = PhysicalKeys::from_connection(&self.conn);
                    self.kb_map.reload(&self.conn);
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref mut clip) = self.clipboard {
                        clip.handle_selection_request(&self.conn, &req);
                    }
                }
                Event::SelectionClear(sc) => {
                    if let Some(ref mut clip) = self.clipboard {
                        clip.handle_selection_clear(&sc);
                    }
                }
                Event::ClientMessage(cm) => {
                    if let Some(w) = self.win {
                        if cm.window == w {
                            if let Some(ref mut xd) = self.xdnd {
                                match xd.handle_client_message(&self.conn, w, &cm) {
                                    XdndEvent::Hover { .. } => {
                                        if !self.xdnd_hovering {
                                            self.xdnd_hovering = true;
                                            if self.visible {
                                                self.paint();
                                            }
                                        }
                                    }
                                    XdndEvent::Leave => {
                                        if self.xdnd_hovering {
                                            self.xdnd_hovering = false;
                                            if self.visible {
                                                self.paint();
                                            }
                                        }
                                    }
                                    XdndEvent::DropRequested => {
                                        self.xdnd_hovering = false;
                                    }
                                    XdndEvent::None => {}
                                }
                            }
                        }
                    }
                }
                Event::SelectionNotify(sn) => {
                    if let Some(w) = self.win {
                        if sn.requestor == w {
                            let dropped = self
                                .xdnd
                                .as_mut()
                                .and_then(|xd| xd.handle_selection_notify(&self.conn, w, &sn));
                            if let Some(paths) = dropped {
                                self.pin_dropped_paths(&paths);
                            }
                        }
                    }
                }
                Event::Expose(ex) if self.visible => {
                    if Some(ex.window) == self.flyout_win && self.open_flyout.is_some() {
                        self.paint_flyout_window();
                    } else {
                        self.paint();
                    }
                }
                // Never dismiss on FocusOut (especially during the 200 ms launch grace window
                // or grab/submenu transitions): override-redirect Start Menu dismisses on Esc,
                // app launch, or click outside bounds after the grace window.
                Event::FocusOut(_) => {}
                Event::LeaveNotify(ln) if self.visible => {
                    let rx = ln.root_x as i32;
                    let ry = ln.root_y as i32;
                    let in_fly = self
                        .open_flyout
                        .as_ref()
                        .map(|f| f.contains_root(rx, ry))
                        .unwrap_or(false);
                    let in_main = rx >= self.win_rect[0]
                        && rx < self.win_rect[0] + self.win_rect[2]
                        && ry >= self.win_rect[1]
                        && ry < self.win_rect[1] + self.win_rect[3];
                    if !in_fly && !in_main {
                        let mut rep_main = false;
                        if self.hover_idx.take().is_some() {
                            rep_main = true;
                        }
                        if self.hover.active_tooltip.take().is_some() {
                            rep_main = true;
                        }
                        self.hover.tooltip_hover = None;
                        self.hover.all_programs_armed = true;
                        if rep_main {
                            self.paint();
                        }
                        if let Some(ref mut fly) = self.open_flyout {
                            if fly.hovered_idx.take().is_some() {
                                self.paint_flyout_window();
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if self.visible => {
                    if self.handle_key_press(kp.detail, u16::from(kp.state)) {
                        active_grab.release_all();
                        *last_grab_attempt = None;
                    }
                }
                Event::MotionNotify(mn) if self.visible => {
                    pending_motion_root = Some((mn.root_x as i32, mn.root_y as i32));
                }
                Event::ButtonRelease(br) if self.visible && br.detail == 1 => {
                    if self.dragging_scrollbar.take().is_some() {
                        self.paint();
                        continue;
                    }
                    // Ignore stray launch double-click release when no drag/click began inside menu
                    if self.in_launch_grace()
                        && self.grid_drag.is_none()
                        && !self.search_mouse.dragging
                    {
                        continue;
                    }
                    if self.search_mouse.dragging {
                        self.handle_search_mouse_release();
                        continue;
                    }
                    let mx = br.root_x as i32 - self.win_rect[0];
                    let my = br.root_y as i32 - self.win_rect[1];
                    if let Some(ref drag) = self.grid_drag {
                        if drag.dragging {
                            self.finish_grid_drag(mx, my);
                            continue;
                        }
                    }
                    if let Some(drag) = self.grid_drag.take() {
                        if let Some(hb) = self
                            .hit_boxes
                            .iter()
                            .find(|b| b.tile_idx == Some(drag.press_tile) && b.contains(mx, my))
                            .cloned()
                        {
                            self.execute_action(
                                hb.action,
                                Some((br.root_x as i32, br.root_y as i32)),
                            );
                            if !self.visible {
                                active_grab.release_all();
                                *last_grab_attempt = None;
                            }
                        }
                    }
                }
                Event::ButtonPress(bp) if self.visible => {
                    let rx = bp.root_x as i32;
                    let ry = bp.root_y as i32;
                    let in_fly = self
                        .open_flyout
                        .as_ref()
                        .map(|f| f.contains_root(rx, ry))
                        .unwrap_or(false);
                    let mx = rx - self.win_rect[0];
                    let my = ry - self.win_rect[1];
                    let in_main =
                        mx >= 0 && my >= 0 && mx < self.win_rect[2] && my < self.win_rect[3];

                    // Natural per-event mouse wheel scrolling
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if in_main && !in_fly {
                            self.close_flyout();
                            if let Some(sb) = self.scrollbar {
                                let max_off = sb.max_scroll.max(0) as usize;
                                let next = if dir > 0 {
                                    self.scroll_offset.min(max_off).saturating_sub(1)
                                } else {
                                    (self.scroll_offset + 1).min(max_off)
                                };
                                if next != self.scroll_offset {
                                    self.scroll_offset = next;
                                    self.paint();
                                }
                            }
                        }
                        continue;
                    }

                    // 1. Click inside an open Flyout popup window -> execute its action & close both!
                    if in_fly {
                        if bp.detail == 1 {
                            let act = self.open_flyout.as_ref().and_then(|f| {
                                f.hit_test_root(rx, ry)
                                    .and_then(|i| f.items.get(i))
                                    .and_then(|it| it.action.clone())
                            });
                            if let Some(fa) = act {
                                self.execute_flyout_action(fa);
                                if !self.visible {
                                    active_grab.release_all();
                                    *last_grab_attempt = None;
                                }
                            }
                        }
                        continue;
                    }

                    // 2. Click outside BOTH Start Menu and any open Flyout -> dismiss both cleanly!
                    if !in_main {
                        if self.in_launch_grace() {
                            continue;
                        }
                        self.hide_with_restore(true);
                        active_grab.release_all();
                        *last_grab_attempt = None;
                        continue;
                    }

                    if bp.detail == 3 {
                        // Right-click context menu! Close any hover flyout & release Start Menu grab first.
                        self.close_flyout();
                        self.hover.pending = None;
                        if let Some(hb) = self
                            .hit_boxes
                            .iter()
                            .rev()
                            .find(|b| b.contains(mx, my))
                            .cloned()
                        {
                            active_grab.release_all();
                            *last_grab_attempt = None;
                            match hb.action {
                                HitAction::LaunchApp(app_id) => {
                                    self.open_app_context_menu(
                                        &app_id,
                                        hb.folder_id.as_deref(),
                                        rx,
                                        ry,
                                    );
                                }
                                HitAction::LaunchSearch(hit) => {
                                    self.open_search_hit_context_menu(&hit, rx, ry);
                                }
                                HitAction::OpenRecentFile(path) => {
                                    self.open_file_context_menu(&path, rx, ry);
                                }
                                HitAction::OpenFolder(fid) => {
                                    self.open_folder_context_menu(&fid, rx, ry);
                                }
                                HitAction::AccountButton => {
                                    let items = vec![
                                        MenuItem::action("open_home", "Open user folder"),
                                        MenuItem::Separator,
                                        MenuItem::action("pwr:lock", "Lock"),
                                        MenuItem::action("pwr:logoff", "Sign out"),
                                    ];
                                    let light = Some(self.menu_light_flag());
                                    if let Some(id) = self.popup_menu_at(&items, rx, ry, light) {
                                        if id == "open_home" {
                                            self.open_dir_external(home_dir());
                                        } else if let Some(k) = id.strip_prefix("pwr:") {
                                            self.execute_power(k);
                                        }
                                    }
                                }
                                HitAction::RightItem(ref lbl) if lbl == "This PC" || lbl == "My PC" => {
                                    let items = vec![MenuItem::action("props", "Properties")];
                                    let light = Some(self.menu_light_flag());
                                    if let Some(id) = self.popup_menu_at(&items, rx, ry, light) {
                                        if id == "props" {
                                            self.last_action = "system_properties".into();
                                            self.hide();
                                            if !is_dryrun() {
                                                let _ = paths::spawn_reaped(
                                                    Command::new("nfua-settings").arg("--system"),
                                                );
                                            }
                                        }
                                    }
                                }
                                HitAction::FocusSearch => {
                                    self.open_search_context_menu(rx, ry);
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }

                    if bp.detail == 2 {
                        if let Some(hb) = self
                            .hit_boxes
                            .iter()
                            .rev()
                            .find(|b| b.contains(mx, my))
                            .cloned()
                        {
                            if matches!(hb.action, HitAction::FocusSearch) {
                                let idx = search_char_index_at_x(
                                    &self.search_box.text,
                                    &mut self.text_engine,
                                    &self.search_metrics,
                                    self.scale,
                                    mx,
                                );
                                self.search_box.move_cursor(idx, false);
                                if let (Some(win), Some(ref mut clip)) =
                                    (self.win, self.clipboard.as_mut())
                                {
                                    if let Some(txt) = clip.read_text(
                                        &self.conn,
                                        win,
                                        true,
                                        Duration::from_millis(120),
                                    ) {
                                        let clean = sanitize_paste_text(&txt);
                                        if !clean.is_empty() {
                                            self.close_flyout();
                                            self.search_box.replace_selection_or_insert(&clean);
                                            self.refresh_search();
                                        }
                                    }
                                }
                                self.paint();
                            }
                        }
                        continue;
                    }

                    if bp.detail == 1 {
                        if let Some(sb) = self.scrollbar {
                            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                                self.close_flyout();
                                if let Some(ns) = jumped {
                                    self.scroll_offset = ns.clamp(0, sb.max_scroll) as usize;
                                }
                                self.dragging_scrollbar = Some(grab);
                                self.paint();
                                continue;
                            }
                        }
                        if let Some(hb) = self
                            .hit_boxes
                            .iter()
                            .rev()
                            .find(|b| b.contains(mx, my))
                            .cloned()
                        {
                            // Exact click / double-click / triple-click / drag-select inside search box!
                            if matches!(hb.action, HitAction::FocusSearch) {
                                let shift = (u16::from(bp.state) & 0x01) != 0;
                                self.handle_search_mouse_press(mx, my, shift);
                                continue;
                            }

                            // Defer Modern Pinned Grid tile click to release to support drag-reorder/group!
                            if self.cfg.layout == MenuLayout::Modern
                                && self.page == PageMode::Home
                                && self.open_folder_id.is_none()
                            {
                                if let Some(tidx) = hb.tile_idx {
                                    self.close_flyout();
                                    self.grid_drag = Some(GridDragState {
                                        press_tile: tidx,
                                        press_x: mx,
                                        press_y: my,
                                        dragging: false,
                                        group_target: None,
                                        insert_before: None,
                                    });
                                    continue;
                                }
                            }

                            self.execute_action(hb.action, Some((rx, ry)));
                            if !self.visible {
                                active_grab.release_all();
                                *last_grab_attempt = None;
                            }
                        } else if self.open_flyout.is_some() {
                            self.close_flyout();
                            self.paint();
                        }
                    }
                }
                _ => {}
            }
        }

        // Apply coalesced root-space MotionNotify once per drain!
        if let Some((rx, ry)) = pending_motion_root {
            if self.visible {
                let mx = rx - self.win_rect[0];
                let my = ry - self.win_rect[1];
                if let Some(grab) = self.dragging_scrollbar {
                    if let Some(sb) = self.scrollbar {
                        let ns = sb.drag_scroll(my, grab).clamp(0, sb.max_scroll) as usize;
                        if ns != self.scroll_offset {
                            self.scroll_offset = ns;
                            self.paint();
                        }
                    }
                } else if self.search_mouse.dragging {
                    self.handle_search_mouse_drag(mx);
                } else if let Some(ref mut drag) = self.grid_drag {
                    let dist = (mx - drag.press_x).abs() + (my - drag.press_y).abs();
                    if !drag.dragging && dist >= (8.0 * self.scale).round() as i32 {
                        drag.dragging = true;
                    }
                    if drag.dragging {
                        self.evaluate_grid_drag(mx, my);
                        self.paint();
                    }
                } else {
                    let in_fly = self
                        .open_flyout
                        .as_ref()
                        .map(|f| f.contains_root(rx, ry))
                        .unwrap_or(false);
                    if in_fly {
                        if let (Some(fw), Some(ref mut cm)) = (self.flyout_win, self.cursors.as_mut()) {
                            cm.set(&self.conn, fw, CursorKind::Arrow);
                        }
                    } else if mx >= 0 && my >= 0 && mx < self.win_rect[2] && my < self.win_rect[3]
                    {
                        self.update_cursor_for_pos(mx, my);
                    }

                    let layout = self.cfg.layout;
                    let page = self.page;
                    let search_empty = self.search_box.is_empty();
                    let hover_ms = self.cfg.hover_ms.max(0) as u64;
                    let apps = &self.apps;
                    let eff = self.hover.on_pointer_motion(
                        rx,
                        ry,
                        Instant::now(),
                        layout,
                        hover_ms,
                        self.win_rect,
                        &self.hit_boxes,
                        &mut self.hover_idx,
                        &mut self.open_flyout,
                        |hb| {
                            Self::hover_trigger_for_action(
                                layout,
                                page,
                                search_empty,
                                apps,
                                &hb.action,
                            )
                        },
                    );
                    if eff.repaint_main {
                        self.paint();
                    }
                    if eff.repaint_flyout {
                        self.paint_flyout_window();
                    }
                }
            }
        }
    }

    fn run_loop(&mut self, mut server: Option<&mut LineServer>, exit_on_hide: bool) {
        let xfd = self.conn.stream().as_raw_fd();
        let wfd = self.watcher.as_ref().map(|w| w.raw_fd()).unwrap_or(-1);

        let mut active_grab = ActiveInputGrab::default();
        let mut last_grab_attempt: Option<Instant> = None;
        let conn_ptr: *const RustConnection = &self.conn;

        while !STOP_REQUESTED.load(Ordering::SeqCst) {
            if exit_on_hide && !self.visible {
                break;
            }

            if self.visible && !self.drag_no_grab {
                if !active_grab.is_complete() {
                    let due = last_grab_attempt
                        .map(|t| t.elapsed() >= Duration::from_millis(GRAB_RETRY_MS))
                        .unwrap_or(true);
                    if due {
                        if let Some(w) = self.win {
                            let conn_ref = unsafe { &*conn_ptr };
                            active_grab.ensure(conn_ref, w);
                            last_grab_attempt = Some(Instant::now());
                        }
                    }
                }
            } else if active_grab.has_any() {
                active_grab.release_all();
                last_grab_attempt = None;
            }

            // Drain any X11 events already queued in x11rb's buffer (e.g. during grab replies)
            self.drain_x11_events(&mut active_grab, &mut last_grab_attempt);
            self.process_due_hover_timers();

            if exit_on_hide && !self.visible {
                break;
            }

            // Immediately re-attempt grab if a context menu closed while Start Menu stayed open
            if self.visible && !self.drag_no_grab && !active_grab.is_complete() {
                let due = last_grab_attempt
                    .map(|t| t.elapsed() >= Duration::from_millis(GRAB_RETRY_MS))
                    .unwrap_or(true);
                if due {
                    if let Some(w) = self.win {
                        let conn_ref = unsafe { &*conn_ptr };
                        active_grab.ensure(conn_ref, w);
                        last_grab_attempt = Some(Instant::now());
                    }
                }
            }

            let mut fds = Vec::with_capacity(8);
            fds.push(libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            });
            if let Some(ref srv) = server {
                fds.push(libc::pollfd {
                    fd: srv.listener_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            let wfd_idx = if wfd >= 0 {
                let idx = fds.len();
                fds.push(libc::pollfd {
                    fd: wfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                Some(idx)
            } else {
                None
            };
            if let Some(ref srv) = server {
                for cfd in srv.client_fds() {
                    fds.push(libc::pollfd {
                        fd: cfd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
            }

            let mut poll_timeout_ms: libc::c_int =
                if self.visible && !self.drag_no_grab && !active_grab.is_complete() {
                    GRAB_RETRY_MS as libc::c_int
                } else {
                    1000
                };
            if self.visible {
                if let Some(ht) = self.hover.poll_timeout_ms(Instant::now()) {
                    poll_timeout_ms = poll_timeout_ms.min(ht as libc::c_int);
                }
            }
            let rc = unsafe {
                libc::poll(
                    fds.as_mut_ptr(),
                    fds.len() as libc::nfds_t,
                    poll_timeout_ms,
                )
            };
            if rc < 0 {
                continue;
            }

            self.drain_x11_events(&mut active_grab, &mut last_grab_attempt);
            self.process_due_hover_timers();

            if exit_on_hide && !self.visible {
                break;
            }

            if let Some(wi) = wfd_idx {
                if (fds[wi].revents & libc::POLLIN) != 0 {
                    if let Some(ref mut w) = self.watcher {
                        if !w.drain_changed_dirs().is_empty() {
                            self.reload_all_live();
                        }
                    }
                }
            }

            let mut quit_now = false;
            let mut apply_updates: Vec<(String, Value)> = Vec::new();

            if let Some(ref mut srv) = server {
                srv.poll_once(|msg, _peer| {
                    let msg = msg.trim();
                    if msg == "PING" {
                        return Some("PONG".into());
                    }
                    if msg == "q" || msg == "QUIT" {
                        quit_now = true;
                        return Some("OK".into());
                    }
                    if msg == "d" {
                        return Some("OK".into());
                    }
                    if msg == "LIST_APPS" {
                        let names: Vec<&str> = self.apps.iter().map(|a| a.id.as_str()).collect();
                        return Some(json!(names).to_string());
                    }
                    if let Some(rest) = msg.strip_prefix("SET pinned_folders ") {
                        if let Ok(val) = serde_json::from_str::<Value>(rest) {
                            let flds = sanitize_pinned_folders(Some(&val));
                            apply_updates
                                .push(("pinned_folders".into(), pinned_folders_to_json(&flds)));
                            return Some(format!("OK {}", pinned_folders_to_json(&flds)));
                        }
                        return Some("ERR invalid pinned_folders JSON".into());
                    }
                    if msg == "t" || msg == "TOGGLE" {
                        if self.visible {
                            self.hide_with_restore(true);
                            active_grab.release_all();
                            last_grab_attempt = None;
                        } else {
                            self.show(PageMode::Home, None, false);
                        }
                        return Some("OK".into());
                    }
                    if msg == "SHOW" {
                        self.show(PageMode::Home, None, false);
                        return Some("OK".into());
                    }
                    if msg == "D" || msg == "DRAG" {
                        self.show(PageMode::Home, None, true);
                        return Some("OK".into());
                    }
                    if msg == "ALL" {
                        self.show(PageMode::AllPrograms, None, false);
                        return Some("OK".into());
                    }
                    if let Some(q) = msg.strip_prefix("SEARCH ") {
                        self.show(PageMode::Search, Some(q.to_string()), false);
                        return Some("OK".into());
                    }
                    if let Some(fid) = msg.strip_prefix("FOLDER_OPEN ") {
                        if !self.visible {
                            self.show(PageMode::Home, None, false);
                        }
                        self.open_folder_id = Some(fid.trim().to_string());
                        self.renaming_folder = false;
                        self.paint();
                        return Some("OK".into());
                    }
                    if let Some(spec) = msg.strip_prefix("FLYOUT ") {
                        if !self.visible {
                            self.show(PageMode::Home, None, false);
                        }
                        if spec.trim() == "close" {
                            self.close_flyout();
                            self.paint();
                            return Some("OK".into());
                        }
                        return Some(if self.open_flyout_by_spec(spec) {
                            "OK".into()
                        } else {
                            "ERR unknown flyout".into()
                        });
                    }
                    if let Some(path) = msg.strip_prefix("SHOT ") {
                        if self.visible {
                            let _ = self.save_composite_png(&PathBuf::from(path.trim()));
                        }
                        return Some("OK".into());
                    }
                    if msg == "h" || msg == "HIDE" {
                        self.hide_with_restore(true);
                        active_grab.release_all();
                        last_grab_attempt = None;
                        return Some("OK".into());
                    }
                    if msg == "RELOAD" {
                        self.reload_all_live();
                        return Some("OK".into());
                    }
                    if let Some(id) = msg.strip_prefix('P') {
                        if !id.is_empty() && !self.cfg.pinned.contains(&id.to_string()) {
                            self.cfg.pinned.push(id.to_string());
                            self.persist_pins_and_folders();
                            if self.visible {
                                self.paint();
                            }
                        }
                        return Some("OK".into());
                    }
                    if let Some(id) = msg.strip_prefix('U') {
                        self.cfg.pinned.retain(|p| p != id);
                        for f in &mut self.cfg.pinned_folders {
                            f.apps.retain(|a| a != id);
                        }
                        self.cfg.pinned_folders.retain(|f| !f.apps.is_empty());
                        self.persist_pins_and_folders();
                        if self.visible {
                            self.paint();
                        }
                        return Some("OK".into());
                    }
                    if let Some(reply) = cli::serve_hook(
                        msg,
                        &self.table,
                        || self.raw_cfg.clone(),
                        |k, v| {
                            apply_updates.push((k.to_string(), v));
                            Ok(())
                        },
                        || self.state_map(),
                    ) {
                        return Some(reply);
                    }
                    Some("ERR unknown command".into())
                });
            }

            if !apply_updates.is_empty() {
                self.apply_config_updates(apply_updates);
            }

            if quit_now {
                break;
            }
        }

        active_grab.release_all();
        drop(active_grab);
        self.cleanup_x11();
    }
}

// ---------------------------------------------------------------------------
// Entrypoint & Front-End CLI Hooks
// ---------------------------------------------------------------------------

fn build_app_context_menu_items(
    is_pinned: bool,
    is_modern: bool,
    folder_id: Option<&str>,
    app_actions: &[DesktopAction],
    pinned_folders: &[PinnedFolder],
) -> Vec<MenuItem> {
    let mut items = vec![
        MenuItem::action("open", "Open"),
        MenuItem::action("run_admin", "Run as administrator"),
    ];
    if !app_actions.is_empty() {
        items.push(MenuItem::Separator);
        for (idx, act) in app_actions.iter().enumerate() {
            let mut mi = MenuItem::action(format!("act:{idx}"), &act.name);
            if !act.icon.is_empty() {
                mi = mi.with_icon(&act.icon);
            }
            items.push(mi);
        }
    }
    items.push(MenuItem::Separator);
    if is_modern && is_pinned && folder_id.is_none() {
        items.push(MenuItem::action("move_front", "Move to front"));
        items.push(MenuItem::action("new_folder", "New folder with this app"));
        if !pinned_folders.is_empty() {
            let subs: Vec<MenuItem> = pinned_folders
                .iter()
                .map(|f| MenuItem::action(format!("add_folder:{}", f.id), &f.name))
                .collect();
            items.push(MenuItem::submenu("Add to folder", subs));
        }
        items.push(MenuItem::Separator);
    }
    if let Some(fid) = folder_id {
        items.push(MenuItem::action(
            format!("rm_folder:{fid}"),
            "Remove from folder",
        ));
        items.push(MenuItem::Separator);
    }
    items.push(MenuItem::action(
        if is_pinned { "unpin_start" } else { "pin_start" },
        if is_pinned {
            "Unpin from Start Menu"
        } else {
            "Pin to Start Menu"
        },
    ));
    items.push(MenuItem::action("pin_taskbar", "Pin to taskbar"));
    items.push(MenuItem::action("desktop_shortcut", "Create Desktop Shortcut"));
    items.push(MenuItem::Separator);
    items.push(MenuItem::action("open_loc", "Open File Location").with_icon("nfua-explorer"));
    items.push(MenuItem::action("uninstall", "Uninstall"));
    items
}

fn sanitize_desktop_shortcut_stem(name: &str, fallback_id: &str) -> String {
    let raw = if name.trim().is_empty() {
        fallback_id
    } else {
        name.trim()
    };
    let stem = raw.strip_suffix(".desktop").unwrap_or(raw);
    let cleaned: String = stem
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | '\r' | '\n' => '-',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "Application".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Copy an app's `.desktop` launcher (or generate a valid `[Desktop Entry]` if no source file exists)
/// into `desktop_dir/<AppName>.desktop` with executable mode `0o755`.
pub(crate) fn create_desktop_shortcut_in_dir(
    desktop_dir: &Path,
    app: &DesktopApp,
) -> Result<PathBuf, String> {
    fs::create_dir_all(desktop_dir).map_err(|e| format!("create desktop dir: {e}"))?;
    let stem = sanitize_desktop_shortcut_stem(&app.name, &app.id);
    let target = desktop_dir.join(format!("{stem}.desktop"));
    if app.path.is_file() {
        fs::copy(&app.path, &target).map_err(|e| format!("copy desktop file: {e}"))?;
    } else {
        let exec = app.exec.trim();
        if exec.is_empty() {
            return Err("application has no Exec command".to_string());
        }
        let display_name = if app.name.trim().is_empty() {
            stem.as_str()
        } else {
            app.name.trim()
        };
        let mut body = format!("[Desktop Entry]\nType=Application\nName={display_name}\nExec={exec}\n");
        if !app.icon.trim().is_empty() {
            body.push_str(&format!("Icon={}\n", app.icon.trim()));
        }
        if !app.comment.trim().is_empty() {
            body.push_str(&format!("Comment={}\n", app.comment.trim()));
        }
        if app.terminal {
            body.push_str("Terminal=true\n");
        }
        fs::write(&target, body).map_err(|e| format!("write desktop file: {e}"))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod 0755: {e}"))?;
    }
    Ok(target)
}

/// Pin a list of dropped filesystem paths (files, folders, or `.desktop` launchers) into `pinned`
/// via [`make_pin`], avoiding duplicates. Returns the list of newly pinned IDs.
pub(crate) fn pin_paths_into_list(paths: &[PathBuf], pinned: &mut Vec<String>) -> Vec<String> {
    let mut added = Vec::new();
    for p in paths {
        let s = p.to_string_lossy();
        if let Some(pid) = make_pin(&s) {
            if !pinned.iter().any(|x| x == &pid) {
                pinned.push(pid.clone());
                added.push(pid);
            }
        }
    }
    added
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartMenuCliFlag {
    Help,
    Version,
    Restart,
    Other,
}

pub(crate) fn detect_startmenu_cli_flag(args: &[String]) -> StartMenuCliFlag {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        StartMenuCliFlag::Help
    } else if args.iter().any(|a| a == "--version" || a == "-V") {
        StartMenuCliFlag::Version
    } else if args.iter().any(|a| a == "--restart") {
        StartMenuCliFlag::Restart
    } else {
        StartMenuCliFlag::Other
    }
}

fn spawn_detached_startmenu_daemon() -> bool {
    let custom_sock = env::var("NFUA_STARTMENU_SOCKET")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if !custom_sock && !paths::in_test() {
        let argv = paths::self_exec_argv("nfua-startmenu");
        if !argv.is_empty() {
            let status = Command::new("systemd-run")
                .args([
                    "--user",
                    "--collect",
                    "--unit=nfua-startmenu",
                    "--description=Start menu",
                    "--property=Restart=on-failure",
                    "--property=RestartSec=1",
                    "--",
                ])
                .args(&argv)
                .arg("--daemon")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if status.is_ok_and(|s| s.success()) {
                return true;
            }
        }
    }
    let mut cmd = paths::self_command("nfua-startmenu");
    cmd.arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    paths::spawn_reaped(&mut cmd).is_ok()
}

fn cmd_restart(sock: &std::path::Path) -> i32 {
    let custom_sock = env::var("NFUA_STARTMENU_SOCKET")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if paths::in_automation() && !custom_sock && !paths::in_test() {
        eprintln!("{APP}: --restart refused inside an automation session without $NFUA_STARTMENU_SOCKET");
        return 1;
    }
    let _ = ipc::ask(sock, "q", Duration::from_secs(2));
    if !custom_sock && !paths::in_test() {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", "nfua-startmenu.service"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        if matches!(
            ipc::ask(sock, "PING", Duration::from_millis(150)),
            AskResult::NoServer
        ) {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    if !spawn_detached_startmenu_daemon() {
        eprintln!("{APP}: restart failed");
        return 1;
    }
    let dl2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl2 {
        if matches!(
            ipc::ask(sock, "PING", Duration::from_millis(200)),
            AskResult::Reply(_)
        ) {
            println!("{APP}: restarted");
            return 0;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    eprintln!("{APP}: restart timed out");
    1
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
    install_signals();
    let args: Vec<String> = env::args().skip(1).collect();
    match detect_startmenu_cli_flag(&args) {
        StartMenuCliFlag::Help => {
            println!(
                "Usage: nfua-startmenu-rs [--daemon | --restart | --toggle | --show | --hide | --reload | --standalone [--layout classic|modern] [--shot PATH] | --pin X | --unpin X | --is-pinned X | --open-for-drag | --status | --get | --set | --keys | --quit | --version]"
            );
            return;
        }
        StartMenuCliFlag::Version => {
            println!("nfua-startmenu-rs {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        StartMenuCliFlag::Restart => {
            let sock = socket_path();
            std::process::exit(cmd_restart(&sock));
        }
        StartMenuCliFlag::Other => {}
    }

    if args.iter().any(|a| a == "--dry-run") {
        env::set_var("NFUA_STARTMENU_DRYRUN", "1");
    }

    let table = key_table();
    let sock = socket_path();
    let cfg_path = config_path();

    // Standalone mode:
    // - With `--shot PATH`: one-shot render + PNG screenshot + JSON metrics on stdout.
    // - Without `--shot`: full interactive Start Menu (no InstanceLock, no production socket,
    //   no state-file clobbering) exiting cleanly on Esc / outside click / app launch.
    if args.iter().any(|a| a == "--standalone") {
        let mut daemon = match StartMenuDaemon::new(table, true) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("{APP}: init failed: {e}");
                std::process::exit(1);
            }
        };
        if let Some(pos) = args.iter().position(|a| a == "--layout") {
            if let Some(val) = args.get(pos + 1) {
                let lay = match val.as_str() {
                    "modern" => MenuLayout::Modern,
                    _ => MenuLayout::Classic,
                };
                daemon.cfg.layout = lay;
                daemon.layout_override = Some(lay);
            }
        }
        if let Some(pos) = args.iter().position(|a| a == "--style") {
            if let Some(val) = args.get(pos + 1) {
                if let Some(st) = UiStyle::from_str_opt(val) {
                    daemon.ui_style = st;
                    daemon.ui_style_override = Some(st);
                }
            }
        }
        let init_page = if args.iter().any(|a| a == "--all-programs") {
            PageMode::AllPrograms
        } else {
            PageMode::Home
        };
        let init_query = args
            .iter()
            .position(|a| a == "--search")
            .and_then(|p| args.get(p + 1).cloned());
        let shot_path = args
            .iter()
            .position(|a| a == "--shot")
            .and_then(|p| args.get(p + 1).cloned());

        if let Some(out_p) = shot_path {
            daemon.show(init_page, init_query, true);
            if args.iter().any(|a| a == "--select-all") {
                daemon.search_box.select_all();
                daemon.paint();
            } else if let Some(pos) = args.iter().position(|a| a == "--select") {
                if let Some(spec) = args.get(pos + 1) {
                    if let Some((a_s, b_s)) = spec.split_once(':') {
                        if let (Ok(a), Ok(b)) = (a_s.parse::<usize>(), b_s.parse::<usize>()) {
                            let n = daemon.search_box.char_len();
                            daemon.search_box.sel_anchor = Some(a.min(n));
                            daemon.search_box.cursor = b.min(n);
                            daemon.paint();
                        }
                    }
                }
            }
            if let Some(pos) = args.iter().position(|a| a == "--open-folder") {
                if let Some(fid) = args.get(pos + 1) {
                    daemon.open_folder_id = Some(fid.clone());
                    daemon.paint();
                }
            }
            if let Some(pos) = args.iter().position(|a| a == "--open-flyout") {
                if let Some(spec) = args.get(pos + 1) {
                    daemon.open_flyout_by_spec(spec);
                    if let Some(ref mut fly) = daemon.open_flyout {
                        fly.select_first();
                    }
                    daemon.paint_flyout_window();
                }
            }
            let _ = daemon.save_composite_png(&PathBuf::from(out_p));
            let hit_summary: Vec<Value> = daemon
                .search_hits
                .iter()
                .map(|h| {
                    json!({
                        "group": h.group,
                        "kind": h.kind,
                        "title": h.title,
                        "subtitle": h.subtitle,
                        "from_searchd": h.from_searchd,
                    })
                })
                .collect();
            println!(
                "{}",
                json!({
                    "ok": true,
                    "layout": daemon.cfg.layout.as_str(),
                    "ui_style": daemon.ui_style.as_str(),
                    "rect": daemon.win_rect,
                    "flyout_rect": daemon.open_flyout.as_ref().map(|f| f.rect),
                    "open_ms": (daemon.last_open_ms * 100.0).round() / 100.0,
                    "search_hits_count": daemon.search_hits.len(),
                    "search_from_searchd": daemon.search_hits.iter().any(|h| h.from_searchd),
                    "search_sel": daemon.search_box.selection_range(),
                    "search_hits": hit_summary,
                })
            );
            daemon.cleanup_x11();
            return;
        }

        daemon.show(init_page, init_query, false);
        if let Some(pos) = args.iter().position(|a| a == "--open-folder") {
            if let Some(fid) = args.get(pos + 1) {
                daemon.open_folder_id = Some(fid.clone());
                daemon.paint();
            }
        }
        if let Some(pos) = args.iter().position(|a| a == "--open-flyout") {
            if let Some(spec) = args.get(pos + 1) {
                daemon.open_flyout_by_spec(spec);
            }
        }
        if daemon.visible {
            daemon.run_loop(None, true);
        } else {
            daemon.cleanup_x11();
        }
        return;
    }

    // Intercept `--set pinned_folders <json>` cleanly before generic cli::run_hooks
    if let Some(pos) = args.iter().position(|a| a == "--set") {
        if args.get(pos + 1).map(String::as_str) == Some("pinned_folders") {
            let raw_val = args.get(pos + 2).cloned().unwrap_or_else(|| "[]".into());
            let parsed: Value = match serde_json::from_str(&raw_val) {
                Ok(v) => v,
                Err(_) => {
                    eprintln!("pinned_folders: invalid JSON");
                    std::process::exit(1);
                }
            };
            let flds = sanitize_pinned_folders(Some(&parsed));
            let fjson = pinned_folders_to_json(&flds);
            if matches!(
                ipc::ask(&sock, &format!("SET pinned_folders {fjson}"), Duration::from_secs(2)),
                AskResult::Reply(_)
            ) {
                println!("{fjson}");
                return;
            }
            let mut m = Map::new();
            m.insert("pinned_folders".into(), fjson.clone());
            let _ = config::merge_write(&cfg_path, &m, &[], false);
            println!("{fjson}");
            return;
        }
    }

    let mut out = io::stdout();
    let mut err = io::stderr();
    if let Some(code) = cli::run_hooks(
        &args,
        APP,
        &table,
        Some(&sock),
        &cfg_path,
        false,
        || {
            let raw = config::read(&cfg_path);
            let eff = MenuSettings::from_raw(&raw, &table);
            let mut m = Map::new();
            m.insert("open".into(), json!(false));
            m.insert("layout".into(), json!(eff.layout.as_str()));
            m.insert("modern_show_recent".into(), json!(eff.modern_show_recent));
            m.insert("size_preset".into(), json!(eff.size.as_str()));
            m.insert("config".into(), json!(cfg_path.to_string_lossy()));
            m.insert("socket".into(), json!(sock.to_string_lossy()));
            m
        },
        || None,
        &mut out,
        &mut err,
    ) {
        std::process::exit(code);
    }

    if args.iter().any(|a| a == "--quit") {
        let _ = ipc::ask(&sock, "q", Duration::from_secs(2));
        return;
    }
    if args.iter().any(|a| a == "--hide") {
        let _ = ipc::ask(&sock, "h", Duration::from_secs(2));
        return;
    }
    if args.iter().any(|a| a == "--reload") {
        let ok = matches!(
            ipc::ask(&sock, "RELOAD", Duration::from_secs(2)),
            AskResult::Reply(_)
        );
        std::process::exit(if ok { 0 } else { 1 });
    }
    if args.iter().any(|a| a == "--toggle") {
        if matches!(
            ipc::ask(&sock, "t", Duration::from_secs(2)),
            AskResult::Reply(_)
        ) {
            return;
        }
    }
    if args.iter().any(|a| a == "--show") {
        if matches!(
            ipc::ask(&sock, "SHOW", Duration::from_secs(2)),
            AskResult::Reply(_)
        ) {
            return;
        }
    }
    if args.iter().any(|a| a == "--all-programs") {
        if matches!(
            ipc::ask(&sock, "ALL", Duration::from_secs(2)),
            AskResult::Reply(_)
        ) {
            return;
        }
    }
    if let Some(pos) = args.iter().position(|a| a == "--search") {
        let q = args.get(pos + 1).cloned().unwrap_or_default();
        if matches!(
            ipc::ask(&sock, &format!("SEARCH {q}"), Duration::from_secs(2)),
            AskResult::Reply(_)
        ) {
            return;
        }
    }
    if args.iter().any(|a| a == "--open-for-drag") {
        let ok = matches!(
            ipc::ask(&sock, "D", Duration::from_secs(2)),
            AskResult::Reply(_)
        );
        std::process::exit(if ok { 0 } else { 1 });
    }
    if let Some(pos) = args.iter().position(|a| a == "--pin") {
        let Some(target) = args.get(pos + 1) else {
            eprintln!("usage: --pin <launcher id or path>");
            std::process::exit(2);
        };
        let Some(pid) = make_pin(target) else {
            eprintln!("nothing to pin at {target:?}");
            std::process::exit(1);
        };
        if matches!(
            ipc::ask(&sock, &format!("P{pid}"), Duration::from_secs(2)),
            AskResult::Reply(_)
        ) {
            return;
        }
        let raw = config::read(&cfg_path);
        let mut pinned: Vec<String> = raw
            .get("pinned")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        if !pinned.contains(&pid) {
            pinned.push(pid);
            let mut m = Map::new();
            m.insert("pinned".into(), json!(pinned));
            let _ = config::merge_write(&cfg_path, &m, &[], false);
        }
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--unpin") {
        let Some(target) = args.get(pos + 1) else {
            eprintln!("usage: --unpin <launcher id or path>");
            std::process::exit(2);
        };
        let pid = pin_id_for(target).unwrap_or_else(|| target.clone());
        if matches!(
            ipc::ask(&sock, &format!("U{pid}"), Duration::from_secs(2)),
            AskResult::Reply(_)
        ) {
            return;
        }
        let raw = config::read(&cfg_path);
        let mut pinned: Vec<String> = raw
            .get("pinned")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        pinned.retain(|p| p != &pid);
        let mut m = Map::new();
        m.insert("pinned".into(), json!(pinned));
        let _ = config::merge_write(&cfg_path, &m, &[], false);
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--is-pinned") {
        let Some(target) = args.get(pos + 1) else {
            std::process::exit(2);
        };
        let pid = pin_id_for(target).unwrap_or_else(|| target.clone());
        let raw = config::read(&cfg_path);
        let eff = MenuSettings::from_raw(&raw, &table);
        let found = eff.pinned.iter().any(|p| p == &pid);
        std::process::exit(if found { 0 } else { 1 });
    }

    let daemon_mode = args.iter().any(|a| a == "--daemon");
    if !daemon_mode {
        if matches!(
            ipc::ask(&sock, "t", Duration::from_secs(2)),
            AskResult::Reply(_)
        ) {
            return;
        }
    }

    let lock_path = PathBuf::from(format!("{}.lock", sock.to_string_lossy()));
    let _lock = match InstanceLock::acquire_at(&lock_path, Duration::from_secs(1)) {
        Ok(Some(l)) => l,
        Ok(None) => {
            if !daemon_mode {
                let _ = ipc::ask(&sock, "t", Duration::from_secs(2));
            }
            return;
        }
        Err(e) => {
            eprintln!("{APP}: lock error: {e}");
            std::process::exit(1);
        }
    };

    let mut server = match LineServer::bind(&sock) {
        Ok(Some(s)) => s,
        Ok(None) => {
            eprintln!("{APP}: another instance is listening on {}", sock.display());
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("{APP}: cannot bind {}: {e}", sock.display());
            std::process::exit(1);
        }
    };

    let mut daemon = match StartMenuDaemon::new(table, false) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{APP}: init failed: {e}");
            std::process::exit(1);
        }
    };

    if !daemon_mode {
        daemon.show(PageMode::Home, None, false);
    }
    daemon.run_loop(Some(&mut server), false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::NFUA_OS_LINKS;
    use crate::settings::PinnedFolder;
    use crate::x11_input::keysym_to_char;

    #[test]
    fn test_startmenu_size_presets_and_r35_links() {
        let table = key_table();
        let mut raw = Map::new();
        raw.insert("size_preset".into(), json!("compact"));
        let compact = MenuSettings::from_raw(&raw, &table);
        assert_eq!(compact.height, 443);
        assert_eq!(compact.row_height, 28);
        assert_eq!(compact.icon_size, 22);

        raw.insert("size_preset".into(), json!("normal"));
        let normal = MenuSettings::from_raw(&raw, &table);
        assert_eq!(normal.width, 407);
        assert_eq!(normal.height, 490);
        assert_eq!(normal.row_height, 32);
        assert_eq!(normal.icon_size, 24);

        raw.insert("size_preset".into(), json!("large"));
        let large = MenuSettings::from_raw(&raw, &table);
        assert_eq!(large.width, 470);
        assert_eq!(large.height, 560);
        assert_eq!(large.icon_size, 30);

        raw.insert("layout".into(), json!("modern"));
        raw.insert("modern_show_recent".into(), json!(false));
        let modern = MenuSettings::from_raw(&raw, &table);
        assert_eq!(modern.layout, MenuLayout::Modern);
        assert!(!modern.modern_show_recent);
        assert_eq!(modern.window_logical_size(None, None), (700, 720));

        assert_eq!(NFUA_OS_LINKS.len(), 6);
        for link in NFUA_OS_LINKS {
            assert!(!link.icon.is_empty());
            assert!(link.url.starts_with("https://"));
        }
    }

    #[test]
    fn test_pinned_folders_r36_operations() {
        let pinned = vec![
            "a.desktop".to_string(),
            "b.desktop".to_string(),
            "c.desktop".to_string(),
            "d.desktop".to_string(),
        ];
        let (p1, f1, fid) = group_into_folder(&pinned, &[], "c.desktop", Some("b.desktop"), "Tools");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].id, fid);
        assert_eq!(f1[0].name, "Tools");
        assert_eq!(f1[0].apps, vec!["b.desktop", "c.desktop"]);
        assert_eq!(p1, vec!["a.desktop", "b.desktop", "c.desktop", "d.desktop"]);

        let (p2, f2) = add_to_folder(&p1, &f1, "d.desktop", &fid);
        assert_eq!(f2[0].apps, vec!["b.desktop", "c.desktop", "d.desktop"]);

        let avail: HashSet<&str> = ["a.desktop", "b.desktop", "c.desktop", "d.desktop"]
            .into_iter()
            .collect();
        let tiles = resolve_modern_tiles(&p2, &f2, &avail);
        assert_eq!(tiles.len(), 2);
        assert_eq!(tiles[0], ModernTileEntry::App("a.desktop".into()));
        assert!(matches!(tiles[1], ModernTileEntry::Folder { ref name, .. } if name == "Tools"));

        let f3 = rename_folder(&f2, &fid, "Utilities");
        assert_eq!(f3[0].name, "Utilities");

        let p3 = move_tile_to_front(&p2, &f3, true, &fid);
        assert_eq!(p3[0], "b.desktop");

        let (p4, f4) = remove_from_folder(&p3, &f3, "d.desktop", &fid);
        assert_eq!(f4[0].apps, vec!["b.desktop", "c.desktop"]);
        assert!(p4.contains(&"d.desktop".to_string()));

        let (p5, f5) = ungroup_folder(&p4, &f4, &fid);
        assert!(f5.is_empty());
        assert_eq!(p5.len(), 4);

        let sanitized = sanitize_pinned_folders(Some(&json!([
            {"id": "f1", "name": "Games", "apps": ["g1.desktop", "g1.desktop", "bad/path.desktop"]},
            {"name": "   ", "apps": ["x.desktop"]},
            {"name": "Empty", "apps": []}
        ])));
        assert_eq!(
            sanitized,
            vec![PinnedFolder {
                id: "f1".into(),
                name: "Games".into(),
                apps: vec!["g1.desktop".into()],
            }]
        );
    }

    #[test]
    fn test_local_search_ukrainian_and_latin() {
        let apps = vec![
            DesktopApp {
                id: "notes.desktop".into(),
                name: "Нотатки Київ".into(),
                generic: "Text Editor".into(),
                exec: "true".into(),
                icon: "".into(),
                category: "Utilities".into(),
                categories: vec!["Utility".into()],
                comment: "Українські нотатки є і ї ґ".into(),
                keywords: String::new(),
                path: PathBuf::from("/tmp/notes.desktop"),
                workdir: String::new(),
                terminal: false,
                actions: Vec::new(),
            },
            DesktopApp {
                id: "calc.desktop".into(),
                name: "Calculator".into(),
                generic: "Calculator".into(),
                exec: "true".into(),
                icon: "".into(),
                category: "Utilities".into(),
                categories: vec!["Utility".into()],
                comment: "Math".into(),
                keywords: String::new(),
                path: PathBuf::from("/tmp/calc.desktop"),
                workdir: String::new(),
                terminal: false,
                actions: Vec::new(),
            },
        ];
        let cp = load_control_panel();
        let ua = local_search(&apps, &cp, "київ", 5);
        assert_eq!(ua.len(), 1);
        assert_eq!(ua[0].title, "Нотатки Київ");
        let en = local_search(&apps, &cp, "calc", 5);
        assert_eq!(en.len(), 1);
        assert_eq!(en[0].title, "Calculator");
    }

    #[test]
    fn test_ukrainian_cyrillic_keysyms() {
        assert_eq!(keysym_to_char(0x06a4), Some('є'));
        assert_eq!(keysym_to_char(0x06a6), Some('і'));
        assert_eq!(keysym_to_char(0x06a7), Some('ї'));
        assert_eq!(keysym_to_char(0x06ad), Some('ґ'));
        assert_eq!(keysym_to_char(0x06cb), Some('к'));
        assert_eq!(keysym_to_char(0x0100_0407), Some('Ї'));
    }

    #[test]
    fn test_power_menu_items_exclude_main() {
        let items = build_power_menu_items(Some("shutdown"));
        assert!(!items.iter().any(|it| matches!(it, MenuItem::Action { id, .. } if id == "pwr:shutdown")));
        assert!(items.iter().any(|it| matches!(it, MenuItem::Action { id, .. } if id == "pwr:lock")));
        assert!(items.iter().any(|it| matches!(it, MenuItem::Action { id, .. } if id == "pwr:restart")));
        assert!(items.iter().any(|it| matches!(it, MenuItem::Action { id, .. } if id == "pwr:sleep")));
    }

    fn mk_app(id: &str, name: &str, cats: &[&str]) -> DesktopApp {
        let categories: Vec<String> = cats.iter().map(|s| (*s).to_string()).collect();
        let category = crate::catalog::classify_category_for_app(id, &categories);
        DesktopApp {
            id: id.into(),
            name: name.into(),
            generic: String::new(),
            exec: "/bin/true".into(),
            icon: id.trim_end_matches(".desktop").into(),
            category,
            categories,
            comment: String::new(),
            keywords: String::new(),
            path: PathBuf::from(format!("/tmp/{id}")),
            workdir: String::new(),
            terminal: false,
            actions: Vec::new(),
        }
    }

    #[test]
    fn test_home_population_usage_pinned_hidden_and_backfill() {
        let apps = vec![
            mk_app("a.desktop", "Alpha", &["Utility"]),
            mk_app("b.desktop", "Beta", &["Utility"]),
            mk_app("c.desktop", "Gamma", &["Utility"]),
            mk_app("d.desktop", "Delta", &["Utility"]),
            mk_app("e.desktop", "Epsilon", &["Utility"]),
            mk_app("f.desktop", "Zeta", &["Utility"]),
            mk_app("g.desktop", "Eta", &["Utility"]),
        ];
        let mut pins = HashMap::new();
        pins.insert(
            "pin-custom123456.desktop".to_string(),
            mk_app("pin-custom123456.desktop", "Custom Pin", &["Game"]),
        );
        let pinned_ids = vec![
            "a.desktop".to_string(),
            "pin-custom123456.desktop".to_string(),
        ];
        let hidden_ids: HashSet<String> = ["c.desktop".to_string()].into_iter().collect();
        let mut usage = HashMap::new();
        usage.insert("a.desktop".to_string(), 999); // already pinned -> skipped from recent
        usage.insert("c.desktop".to_string(), 500); // hidden -> skipped from recent
        usage.insert("d.desktop".to_string(), 42);
        usage.insert("e.desktop".to_string(), 80);
        usage.insert("b.desktop".to_string(), 15);
        usage.insert("f.desktop".to_string(), 5);

        let (pinned, recent) =
            ordered_home_apps_from(&apps, &pins, &pinned_ids, &hidden_ids, &usage, 6);
        assert_eq!(pinned.len(), 2);
        assert_eq!(pinned[0].id, "a.desktop");
        assert_eq!(pinned[1].id, "pin-custom123456.desktop");
        // All 4 remaining frequent slots filled in descending usage order (e=80, d=42, b=15, f=5), skipping pinned & hidden!
        let rec_ids: Vec<&str> = recent.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(rec_ids, vec!["e.desktop", "d.desktop", "b.desktop", "f.desktop"]);

        // Fresh install (empty usage.json) still backfills frequent slots so Home is NEVER empty!
        let empty_usage = HashMap::new();
        let (p2, r2) =
            ordered_home_apps_from(&apps, &pins, &pinned_ids, &hidden_ids, &empty_usage, 6);
        assert_eq!(p2.len(), 2);
        assert_eq!(r2.len(), 4);
        assert!(!r2.iter().any(|a| a.id == "a.desktop" || a.id == "c.desktop"));
    }

    #[test]
    fn test_category_icons_and_nfua_os_links_svg_resolution() {
        // Test category & link icon lookup using real checkout icons (or temp dir fallback)
        let mut icons = IconCache::new();
        if let Some(dev_path) = crate::catalog::resolve_category_icon_path("Development", "multi", 48)
        {
            let fname = dev_path.file_name().unwrap().to_string_lossy();
            assert_eq!(fname, "development-multi_48.png");
            let pix = icons.load_category("Development", "multi", 48).expect("dev icon");
            assert_eq!((pix.w, pix.h), (48, 48));
        }
        if let Some(adm_path) =
            crate::catalog::resolve_category_icon_path("NFUA Administrative Tools", "multi", 48)
        {
            let fname = adm_path.file_name().unwrap().to_string_lossy();
            assert_eq!(fname, "nfua-administrative-tools-multi_48.png");
        }
        if let Some(sys_path) =
            crate::catalog::resolve_category_icon_path("NFUA System", "multi", 48)
        {
            let fname = sys_path.file_name().unwrap().to_string_lossy();
            assert_eq!(fname, "nfua-system-multi_48.png");
        }
        // Bundled NFUA OS Links SVGs
        for svg_name in ["nfua-link-bug", "nfua-link-discord", "nfua-link-patches"] {
            if let Some(lp) = crate::catalog::resolve_link_icon_path(svg_name) {
                assert!(lp.to_string_lossy().ends_with(".svg"));
                let pix = icons.load_link_icon(svg_name, 48).expect("link svg");
                assert_eq!((pix.w, pix.h), (48, 48));
            }
        }
        // All Programs category classification includes NFUA Administrative Tools & NFUA System & all_order
        let sample = vec![
            mk_app("nfua-devmgr.desktop", "Device Manager", &["System", "Settings"]),
            mk_app("nfua-taskmgr.desktop", "Task Manager", &["System"]),
            mk_app("mystery.desktop", "Mystery Tool", &[]),
        ];
        assert_eq!(sample[0].category, "NFUA Administrative Tools");
        assert_eq!(sample[1].category, "NFUA System");
        assert_eq!(sample[2].category, "Lost & Found");
        let custom_order = vec![
            "folder:/NFUA System".to_string(),
            "folder:/NFUA Administrative Tools".to_string(),
        ];
        let cats = crate::catalog::ordered_all_categories(&sample, &custom_order);
        assert_eq!(cats[0], "NFUA System");
        assert_eq!(cats[1], "NFUA Administrative Tools");
        assert_eq!(cats[2], "Lost & Found");
    }

    #[test]
    fn test_control_panel_complete_list_and_distinct_icons() {
        let items = load_control_panel();
        assert!(
            items.len() >= 10,
            "Control Panel flyout must include full curated entries, got {}",
            items.len()
        );
        let devmgr = items
            .iter()
            .find(|it| it.name.eq_ignore_ascii_case("Device Manager"))
            .expect("Device Manager present");
        let services = items
            .iter()
            .find(|it| it.name.eq_ignore_ascii_case("Services"))
            .expect("Services present");
        assert_ne!(devmgr.icon, "preferences-system");
        assert_ne!(services.icon, "preferences-system");
        assert_ne!(devmgr.icon, services.icon);

        let mut icons = IconCache::new();
        if let (Some(d_px), Some(s_px)) = (
            icons.load_scaled(&devmgr.icon, 32).cloned(),
            icons.load_scaled(&services.icon, 32).cloned(),
        ) {
            assert_ne!(
                d_px.rgba, s_px.rgba,
                "Device Manager and Services must render distinct NFUA icons"
            );
        }
    }

    #[test]
    fn test_search_box_ctrl_a_backspace_delete_typing_us_and_ukrainian() {
        let mut sb = SearchBoxState::default();
        sb.set_text("hello world".into());
        assert_eq!(sb.cursor, 11);
        assert_eq!(sb.selection_range(), None);

        // 1. Ctrl+A (physical Group-0 'a' = 0x61 — identical on BOTH US and Ukrainian keyboard layouts!)
        // Even if decoded_char were Ukrainian 'ф' (0x06c6), physical g0 is still 0x61!
        assert_eq!(
            sb.apply_key(b'a' as u32, Some('ф'), true, false, false),
            SearchEditEffect::SelectionOrCursorChanged
        );
        assert_eq!(sb.selection_range(), Some((0, 11)));

        // Backspace immediately clears ALL selected text!
        assert_eq!(
            sb.apply_key(XK_BACKSPACE, None, false, false, false),
            SearchEditEffect::TextChanged
        );
        assert_eq!(sb.text, "");
        assert_eq!(sb.cursor, 0);
        assert_eq!(sb.selection_range(), None);

        // 2. Ukrainian text + Ctrl+A -> Delete immediately clears all!
        sb.set_text("привіт світ".into());
        assert_eq!(
            sb.apply_key(b'a' as u32, Some('ф'), true, false, false),
            SearchEditEffect::SelectionOrCursorChanged
        );
        assert_eq!(sb.selection_range(), Some((0, 11)));
        assert_eq!(
            sb.apply_key(XK_DELETE, None, false, false, false),
            SearchEditEffect::TextChanged
        );
        assert_eq!(sb.text, "");

        // 3. Ctrl+A -> typing a character replaces selected text!
        sb.set_text("firefox".into());
        sb.apply_key(b'a' as u32, Some('a'), true, false, false);
        assert_eq!(
            sb.apply_key(b'c' as u32, Some('c'), false, false, false),
            SearchEditEffect::TextChanged
        );
        assert_eq!(sb.text, "c");
        assert_eq!(sb.cursor, 1);
        assert_eq!(sb.selection_range(), None);

        // 4. Ctrl+A -> Left / Right / Home / End collapses selection cleanly!
        sb.set_text("calc".into());
        sb.apply_key(b'a' as u32, None, true, false, false);
        assert_eq!(
            sb.apply_key(XK_LEFT, None, false, false, false),
            SearchEditEffect::SelectionOrCursorChanged
        );
        assert_eq!(sb.selection_range(), None);
        assert_eq!(sb.cursor, 0);

        sb.apply_key(b'a' as u32, None, true, false, false);
        sb.apply_key(XK_RIGHT, None, false, false, false);
        assert_eq!(sb.selection_range(), None);
        assert_eq!(sb.cursor, 4);

        // 5. Ctrl+Backspace deletes previous word; Ctrl+U clears line; paste replaces selection!
        sb.set_text("nfua start menu".into());
        assert_eq!(
            sb.apply_key(XK_BACKSPACE, None, true, false, false),
            SearchEditEffect::TextChanged
        );
        assert_eq!(sb.text, "nfua start ");
        sb.select_all();
        sb.replace_selection_or_insert("pasted");
        assert_eq!(sb.text, "pasted");
        assert_eq!(
            sb.apply_key(b'u' as u32, Some('г'), true, false, false),
            SearchEditEffect::TextChanged
        );
        assert_eq!(sb.text, "");
    }

    #[test]
    fn test_search_box_shift_selection_word_jump_copy_cut_and_double_click() {
        let mut sb = SearchBoxState::default();
        sb.set_text("nfua greeter settings".into());
        assert_eq!(sb.cursor, 21);

        // Shift+Left extends selection left from end
        assert_eq!(
            sb.apply_key(XK_LEFT, None, false, true, false),
            SearchEditEffect::SelectionOrCursorChanged
        );
        assert_eq!(sb.selection_range(), Some((20, 21)));
        assert_eq!(sb.selected_text().as_deref(), Some("s"));

        // Ctrl+Shift+Left extends selection across word boundary
        sb.apply_key(XK_LEFT, None, true, true, false);
        assert_eq!(sb.selected_text().as_deref(), Some("settings"));
        assert_eq!(sb.copy_text().as_deref(), Some("settings"));

        // Cut removes selected text only
        assert_eq!(sb.cut_text().as_deref(), Some("settings"));
        assert_eq!(sb.text, "nfua greeter ");
        assert_eq!(sb.selection_range(), None);
        // Copy / cut with no selection returns None
        assert_eq!(sb.copy_text(), None);
        assert_eq!(sb.cut_text(), None);

        // Ctrl+Left jumps to start of previous word, Shift+Home selects to start
        sb.apply_key(XK_LEFT, None, true, false, false);
        assert_eq!(sb.cursor, 5);
        sb.apply_key(XK_HOME, None, false, true, false);
        assert_eq!(sb.selected_text().as_deref(), Some("nfua "));

        // Ctrl+Delete deletes next word cleanly
        sb.move_cursor(0, false);
        assert_eq!(
            sb.apply_key(XK_DELETE, None, true, false, false),
            SearchEditEffect::TextChanged
        );
        assert_eq!(sb.text, " greeter ");

        // Double-click word selection & word-drag selection (Latin + Ukrainian)
        sb.set_text("hello світ world".into());
        assert!(sb.select_word_at(8)); // inside "світ"
        assert_eq!(sb.selected_text().as_deref(), Some("світ"));
        let (ba, bb) = sb.word_bounds_at(8);
        assert!(sb.select_word_range(ba, bb, 13)); // drag right into "world"
        assert_eq!(sb.selected_text().as_deref(), Some("світ world"));
        assert!(sb.select_word_range(ba, bb, 2)); // drag left into "hello"
        assert_eq!(sb.selected_text().as_deref(), Some("hello світ"));

        // Single-line paste sanitizer strips newlines/tabs cleanly
        assert_eq!(sanitize_paste_text("line1\r\nline2\tline3\n"), "line1 line2 line3");

        // Replace selection with pasted text
        sb.replace_selection_or_insert(&sanitize_paste_text("task\nmanager"));
        assert_eq!(sb.text, "task manager world");
    }

    #[test]
    fn test_searchd_wire_response_parsing() {
        // 1. Flat wire reply (exact schema returned by nfua-searchd with `flat: true`)
        let flat_reply = json!({
            "ok": true,
            "q": "task",
            "items": [
                {
                    "type": "calc",
                    "cat": "answers",
                    "name": "= 4",
                    "sub": "2+2",
                    "value": "4",
                    "key": "calc:2+2"
                },
                {
                    "type": "app",
                    "cat": "apps",
                    "name": "Task Manager",
                    "sub": "System Monitor",
                    "desktop": "/home/user/.local/share/applications/nfua-taskmgr.desktop",
                    "argv": ["/usr/bin/nfua-taskmgr", "--show"],
                    "icon": "nfua-taskmgr",
                    "key": "app:nfua-taskmgr.desktop"
                },
                {
                    "type": "file",
                    "cat": "files",
                    "name": "Task Manager.desktop",
                    "path": "/home/user/Desktop/Task Manager.desktop",
                    "dir": "/home/user/Desktop",
                    "key": "file:/home/user/Desktop/Task Manager.desktop"
                },
                {
                    "type": "setting",
                    "cat": "settings",
                    "name": "Notification Area Icons",
                    "sub": "Taskbar tray",
                    "argv": ["/usr/bin/nfua-tray"],
                    "icon": "nfua-tray",
                    "key": "set:nfua-tray.desktop"
                },
                {
                    "type": "folder",
                    "cat": "folders",
                    "name": "greeter",
                    "path": "/home/user/Claude/nfua-greeter/greeter",
                    "dir": "/home/user/Claude/nfua-greeter",
                    "key": "file:/home/user/Claude/nfua-greeter/greeter"
                },
                {
                    "type": "file",
                    "cat": "documents",
                    "name": "notes.md",
                    "path": "/home/user/Documents/notes.md",
                    "dir": "/home/user/Documents",
                    "key": "file:/home/user/Documents/notes.md"
                },
                {
                    "type": "command",
                    "cat": "commands",
                    "name": "htop",
                    "argv": ["htop"],
                    "terminal": true,
                    "key": "cmd:htop"
                },
                {
                    "type": "web",
                    "cat": "web",
                    "name": "task",
                    "sub": "See web results",
                    "url": "https://example.org/?q=task",
                    "key": "web:task"
                }
            ]
        });
        let hits = crate::catalog::parse_searchd_response(&flat_reply, 20);
        // Generic `web` fallback is filtered out; duplicate `Task Manager.desktop` file is suppressed!
        assert!(!hits.iter().any(|h| h.kind == "web"));
        assert!(!hits.iter().any(|h| h.title == "Task Manager.desktop"));
        assert_eq!(hits.len(), 6);
        // Ordered by group priority: Answers -> Programs -> Settings -> Commands -> Folders -> Files
        let groups: Vec<&str> = hits.iter().map(|h| h.group.as_str()).collect();
        assert_eq!(
            groups,
            vec!["Answers", "Programs", "Settings", "Commands", "Folders", "Files"]
        );
        assert_eq!(hits[1].path_or_id, "nfua-taskmgr.desktop");
        assert_eq!(hits[1].argv, vec!["/usr/bin/nfua-taskmgr", "--show"]);
        assert!(hits[1].from_searchd);
        assert!(hits[3].terminal);

        // 2. Grouped wire reply (`best` + `groups`, returned by nfua-searchd without `flat: true`)
        let grouped_reply = json!({
            "ok": true,
            "q": "greet",
            "best": {
                "type": "file",
                "cat": "files",
                "name": "greeter.py",
                "path": "/tmp/greeter/greeter.py",
                "dir": "/tmp/greeter",
                "key": "file:/tmp/greeter/greeter.py"
            },
            "groups": [
                {
                    "cat": "folders",
                    "title": "Folders",
                    "items": [
                        {
                            "type": "folder",
                            "cat": "folders",
                            "name": "greeter",
                            "path": "/tmp/greeter",
                            "dir": "/tmp",
                            "key": "file:/tmp/greeter"
                        }
                    ]
                }
            ]
        });
        let ghits = crate::catalog::parse_searchd_response(&grouped_reply, 12);
        assert_eq!(ghits.len(), 2);
        assert_eq!(ghits[0].group, "Folders");
        assert_eq!(ghits[1].group, "Files");
        assert_eq!(ghits[1].title, "greeter.py");
    }

    #[test]
    fn test_enriched_local_search_keywords_exec_settings_and_cpanel() {
        let mut app = mk_app("nfua-greeter.desktop", "Login Screen", &["Settings"]);
        app.generic = "Display Manager Greeter".into();
        app.keywords = "signin;autologin;greeter;lock".into();
        app.exec = "/usr/bin/nfua-greeter --preview".into();
        let apps = vec![app];
        let cp = load_control_panel();

        // Matches by keyword & exec basename + NFUA Settings page (`Sign-in options`)
        let hits = local_search(&apps, &cp, "greet", 12);
        assert!(hits.iter().any(|h| h.kind == "app" && h.title == "Login Screen"));
        assert!(hits.iter().any(|h| h.kind == "setting" && h.title == "Sign-in options"));

        // Matches by fuzzy 1-char typo ("greter" -> greeter)
        let fuzzy = local_search(&apps, &cp, "greter", 12);
        assert!(!fuzzy.is_empty(), "fuzzy local search should find greeter");
    }

    #[test]
    fn test_query_searchd_live_wire_roundtrip_and_env_override() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        // Verify default socket path matches nfua-searchd (`nfua-search-<uid>.sock`), NOT `nfua-searchd.sock`!
        let prev = env::var("NFUA_SEARCH_SOCK").ok();
        env::remove_var("NFUA_SEARCH_SOCK");
        let default_sock = crate::settings::searchd_socket_path();
        let fname = default_sock
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        assert!(
            fname.starts_with("nfua-search-") && fname.ends_with(".sock"),
            "unexpected default searchd socket path: {}",
            default_sock.display()
        );

        let sock_path = std::env::temp_dir().join(format!(
            "nfua-startmenu-test-searchd-{}.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind mock searchd");

        let srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut line = String::new();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let _ = reader.read_line(&mut line);
                let req: Value = serde_json::from_str(line.trim()).unwrap();
                assert_eq!(req.get("op").and_then(Value::as_str), Some("search"));
                assert_eq!(req.get("q").and_then(Value::as_str), Some("greet"));
                assert_eq!(req.get("flat").and_then(Value::as_bool), Some(true));
                let reply = json!({
                    "ok": true,
                    "id": 1,
                    "q": "greet",
                    "items": [
                        {
                            "type": "app",
                            "cat": "apps",
                            "name": "NFUA Greeter",
                            "sub": "Login screen",
                            "desktop": "/usr/share/applications/nfua-greeter.desktop",
                            "argv": ["/usr/bin/nfua-greeter"],
                            "icon": "nfua-greeter",
                            "key": "app:nfua-greeter.desktop"
                        },
                        {
                            "type": "folder",
                            "cat": "folders",
                            "name": "greeter",
                            "path": "/tmp/nfua-greeter/greeter",
                            "dir": "/tmp/nfua-greeter",
                            "key": "file:/tmp/nfua-greeter/greeter"
                        }
                    ]
                });
                let mut wire = serde_json::to_string(&reply).unwrap();
                wire.push('\n');
                let _ = stream.write_all(wire.as_bytes());
            }
        });

        env::set_var("NFUA_SEARCH_SOCK", &sock_path);
        let hits = query_searchd("greet", 12).expect("query_searchd returned Some");
        match prev {
            Some(v) => env::set_var("NFUA_SEARCH_SOCK", v),
            None => env::remove_var("NFUA_SEARCH_SOCK"),
        }
        let _ = srv.join();
        let _ = fs::remove_file(&sock_path);

        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.from_searchd));
        assert_eq!(hits[0].group, "Programs");
        assert_eq!(hits[0].title, "NFUA Greeter");
        assert_eq!(hits[1].group, "Folders");
        assert_eq!(hits[1].title, "greeter");
    }

    #[test]
    fn test_modern_c6_palette_tokens_and_classic_preservation() {
        use crate::render_modern::{build_modern_palette, build_modern_palette_c6};
        use nfua_common_rs::modern_ui::ModernPaletteId;

        // C6 — Titanium Neon dark tokens
        let tok_dark = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#0078d7");
        let pal_dark = build_modern_palette_c6(&tok_dark);
        assert!(pal_dark.dark);
        assert_eq!(pal_dark.bg, (0x06, 0x07, 0x09));
        assert_eq!(pal_dark.footer_bg, (0x0c, 0x0e, 0x13));
        assert_eq!(pal_dark.search_bg, tok_dark.card);
        assert_eq!(pal_dark.btn_bg, tok_dark.card2);
        assert_eq!(pal_dark.tile_hover, tok_dark.hover);
        assert_eq!(pal_dark.border, tok_dark.border);
        assert!(pal_dark.top_specular.is_some());
        assert_eq!(tok_dark.r_window, 14);
        assert_eq!(tok_dark.r_input, 10);
        assert_eq!(tok_dark.r_tile, 10);
        assert_eq!(tok_dark.r_pill, 999);

        // C6 Light mode tokens
        let tok_light = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, true, "#0078d7");
        let pal_light = build_modern_palette_c6(&tok_light);
        assert!(!pal_light.dark);
        assert_eq!(pal_light.bg, (0xf5, 0xf6, 0xf9));
        assert_eq!(pal_light.footer_bg, (0xef, 0xf1, 0xf6));
        assert!(pal_light.top_specular.is_some());

        // Classic UiStyle palette preserved untouched
        let classic = build_modern_palette(ThemeMode::Dark, (0x00, 0x78, 0xd7));
        assert_eq!(classic.bg, (0x20, 0x20, 0x20));
        assert_eq!(classic.footer_bg, (0x19, 0x19, 0x19));
        assert!(classic.top_specular.is_none());
    }

    #[test]
    fn test_startmenu_restart_cli_run_as_admin_and_xdnd_drop_to_pin() {
        // 1. --restart & --version CLI parsing
        assert_eq!(
            detect_startmenu_cli_flag(&["--restart".into()]),
            StartMenuCliFlag::Restart
        );
        assert_eq!(
            detect_startmenu_cli_flag(&["--version".into()]),
            StartMenuCliFlag::Version
        );
        assert_eq!(
            detect_startmenu_cli_flag(&["--help".into()]),
            StartMenuCliFlag::Help
        );
        assert_eq!(
            detect_startmenu_cli_flag(&["--open-for-drag".into()]),
            StartMenuCliFlag::Other
        );

        // 2. App item right-click context menu includes "Run as administrator"
        let menu = build_app_context_menu_items(false, false, None, &[], &[]);
        assert!(menu.iter().any(|it| matches!(
            it,
            MenuItem::Action { id, label, .. }
            if id == "run_admin" && label == "Run as administrator"
        )));
        assert!(menu.iter().any(|it| matches!(
            it,
            MenuItem::Action { id, label, .. }
            if id == "open" && label == "Open"
        )));

        // 3. XDND drop-to-pin pins file, folder, and .desktop launcher cleanly without duplicates
        let base = env::temp_dir().join(format!(
            "nfua-startmenu-xdnd-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cfg_home = base.join("config");
        let doc = base.join("notes.txt");
        let folder = base.join("Projects");
        let desk = base.join("sample.desktop");
        fs::create_dir_all(&cfg_home).unwrap();
        fs::create_dir_all(&folder).unwrap();
        fs::write(&doc, "hello").unwrap();
        fs::write(
            &desk,
            "[Desktop Entry]\nType=Application\nName=Sample App\nExec=/usr/bin/true\nIcon=application-x-executable\n",
        )
        .unwrap();

        let prev_xdg = env::var("XDG_CONFIG_HOME").ok();
        env::set_var("XDG_CONFIG_HOME", &cfg_home);

        let mut pinned: Vec<String> = Vec::new();
        let added = pin_paths_into_list(&[doc.clone(), folder.clone(), desk.clone()], &mut pinned);
        assert_eq!(added.len(), 3);
        assert_eq!(pinned.len(), 3);
        for pid in &added {
            assert!(
                pins_dir().join(pid).is_file(),
                "expected generated pin desktop file for {pid}"
            );
        }

        // Dropping the same items again does not duplicate pins
        let added_again = pin_paths_into_list(&[doc, folder, desk], &mut pinned);
        assert!(added_again.is_empty());
        assert_eq!(pinned.len(), 3);

        match prev_xdg {
            Some(v) => env::set_var("XDG_CONFIG_HOME", v),
            None => env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_uniform_app_context_menu_and_desktop_shortcut_helper() {
        let menu = build_app_context_menu_items(false, false, None, &[], &[]);
        let has_item = |want_id: &str, want_label: &str| {
            menu.iter().any(|it| {
                matches!(
                    it,
                    MenuItem::Action { id, label, .. } if id == want_id && label == want_label
                )
            })
        };
        assert!(has_item("pin_taskbar", "Pin to taskbar"));
        assert!(has_item("desktop_shortcut", "Create Desktop Shortcut"));
        assert!(has_item("open_loc", "Open File Location"));
        assert!(has_item("uninstall", "Uninstall"));

        let base = env::temp_dir().join(format!(
            "nfua-startmenu-shortcut-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let desktop_dir = base.join("Desktop");
        let src_desktop = base.join("src.desktop");
        fs::create_dir_all(&base).unwrap();
        let src_content =
            "[Desktop Entry]\nType=Application\nName=Demo Editor\nExec=/usr/bin/demo-editor %F\nIcon=demo\n";
        fs::write(&src_desktop, src_content).unwrap();

        // 1. Copy existing .desktop file into Desktop/<AppName>.desktop with mode 0o755
        let app_copy = DesktopApp {
            id: "demo-editor.desktop".into(),
            name: "Demo Editor".into(),
            generic: String::new(),
            exec: "/usr/bin/demo-editor %F".into(),
            icon: "demo".into(),
            category: "Office".into(),
            categories: vec!["Office".into()],
            comment: "Edit text".into(),
            keywords: String::new(),
            path: src_desktop.clone(),
            workdir: String::new(),
            terminal: false,
            actions: Vec::new(),
        };
        let created_copy = create_desktop_shortcut_in_dir(&desktop_dir, &app_copy).unwrap();
        assert_eq!(created_copy, desktop_dir.join("Demo Editor.desktop"));
        assert_eq!(fs::read_to_string(&created_copy).unwrap(), src_content);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&created_copy).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }

        // 2. Generate clean valid .desktop entry when source path does not exist
        let app_gen = DesktopApp {
            id: "cli-tool.desktop".into(),
            name: "CLI/Tool".into(),
            generic: String::new(),
            exec: "/usr/bin/cli-tool".into(),
            icon: "utilities-terminal".into(),
            category: "System".into(),
            categories: vec!["System".into()],
            comment: "Run CLI tool".into(),
            keywords: String::new(),
            path: base.join("does-not-exist.desktop"),
            workdir: String::new(),
            terminal: true,
            actions: Vec::new(),
        };
        let created_gen = create_desktop_shortcut_in_dir(&desktop_dir, &app_gen).unwrap();
        assert_eq!(created_gen, desktop_dir.join("CLI-Tool.desktop"));
        let body = fs::read_to_string(&created_gen).unwrap();
        assert!(body.contains("[Desktop Entry]"));
        assert!(body.contains("Type=Application"));
        assert!(body.contains("Name=CLI/Tool"));
        assert!(body.contains("Exec=/usr/bin/cli-tool"));
        assert!(body.contains("Icon=utilities-terminal"));
        assert!(body.contains("Terminal=true"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&created_gen).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }

        let _ = fs::remove_dir_all(&base);
    }
}
