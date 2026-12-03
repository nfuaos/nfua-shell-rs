//! `nfua-explorer-rs`: True 1:1 native Rust File Explorer for NFUA OS.
//!
//! Full parity with `nfua-explorer` at 200% HiDPI:
//! - Exact Dark & Light `look.py` palettes, hand-hinted Arial (`FontRole::Ui`), crisp pre-rendered icons
//! - Multi-tabs, Back/Forward/Up, clickable breadcrumbs + inline edit, live Search, Navigation Pane
//! - Details / Extra Large / Large / Medium / Small / List views + My PC drive bars + image thumbnails
//! - Non-blocking threaded Copy/Move/Trash/Delete/Archive jobs + Copy Progress Dialog + Ctrl+Z Undo/Redo
//! - R8 DaVinci Resolve Converter + R10 BitLocker/LUKS Encrypted Drive Unlock + AppImage Allow & Run
//! - Zero-flicker MIT-SHM, WindowGeomStore, CursorManager, WheelCoalescer, ClipboardManager, XdndTarget,
//!   and `show_menubar_menu_with_expose` seamless flyover dropdowns.

mod archive_fs;
mod dialogs_ui;
mod dir_watch;
mod drag_ghost;
mod fs_ops;
mod icons;
mod menu_order;
mod netmap;
mod openwith;
mod options_ui;
mod panels_ui;
mod region;
mod render;
mod status_info;
mod theme_pal;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use archive_fs::{ArchiveJob, ArchiveTask};
use dialogs_ui::PropertiesTarget;
use dir_watch::DirWatcher;
use drag_ghost::{FileDragGhost, PendingFileDrag};
use fs_ops::{
    ConflictAction, DirEntryItem, DriveInfo, FileJobHandle, FolderPref, JobKind, SortBy,
    UndoAction, UndoStack, ViewMode,
};
use icons::ExplorerIcons;
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark, MenuOutcome};
use nfua_common_rs::dialogs::{self, ConfirmOpts};
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME,
    XK_LEFT, XK_RETURN, XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme;
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::x11::{workarea, Rect};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xdnd::{XdndEvent, XdndSource, XdndTarget};
use render::{ExplorerTab, InlineRename, LayoutOutput, LineEditState, Location, RenderState};
use serde_json::{json, Map, Value};
use theme_pal::ExplorerPalette;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ClientMessageEvent, ConnectionExt, EventMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const APP: &str = "nfua-explorer";
const DEFAULT_W_LOG: i32 = 1010;
const DEFAULT_H_LOG: i32 = 640;

const XK_BACKSPACE: u32 = 0xff08;
const XK_TAB: u32 = 0xff09;
const XK_PRIOR: u32 = 0xff55;
const XK_NEXT: u32 = 0xff56;
const XK_MENU: u32 = 0xff67;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_DELETE: u32 = 0xffff;
const XK_F1: u32 = 0xffbe;
const XK_F2: u32 = 0xffbf;
const XK_F3: u32 = 0xffc0;
const XK_F5: u32 = 0xffc2;
const XK_F6: u32 = 0xffc3;
const XK_F10: u32 = 0xffc7;
const XK_F11: u32 = 0xffc8;

/// Convert an X11 keysym into a printable Unicode scalar value (ASCII + Latin-1 + Unicode +
/// full Ukrainian/Cyrillic `0x06a0..=0x06ff` + numpad digits/operators).
pub fn keysym_to_char(sym: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&sym) || (0x00a0..=0x00ff).contains(&sym) {
        return char::from_u32(sym);
    }
    if (0x0100_0100..=0x0110_ffff).contains(&sym) {
        return char::from_u32(sym - 0x0100_0000);
    }
    match sym {
        // Numpad printable keys
        0xffb0..=0xffb9 => char::from_u32(b'0' as u32 + (sym - 0xffb0)),
        0xffaa => Some('*'),
        0xffab => Some('+'),
        0xffad => Some('-'),
        0xffae => Some('.'),
        0xffaf => Some('/'),
        // Ukrainian / Cyrillic X11 keysyms (0x06a0..=0x06ff)
        0x06a4 => Some('є'),
        0x06a6 => Some('і'),
        0x06a7 => Some('ї'),
        0x06ad => Some('ґ'),
        0x06a3 => Some('ё'),
        0x06b3 => Some('Ё'),
        0x06b4 => Some('Є'),
        0x06b6 => Some('І'),
        0x06b7 => Some('Ї'),
        0x06bd => Some('Ґ'),
        0x06c0 => Some('ю'),
        0x06c1 => Some('а'),
        0x06c2 => Some('б'),
        0x06c3 => Some('ц'),
        0x06c4 => Some('д'),
        0x06c5 => Some('е'),
        0x06c6 => Some('ф'),
        0x06c7 => Some('г'),
        0x06c8 => Some('х'),
        0x06c9 => Some('и'),
        0x06ca => Some('й'),
        0x06cb => Some('к'),
        0x06cc => Some('л'),
        0x06cd => Some('м'),
        0x06ce => Some('н'),
        0x06cf => Some('о'),
        0x06d0 => Some('п'),
        0x06d1 => Some('я'),
        0x06d2 => Some('р'),
        0x06d3 => Some('с'),
        0x06d4 => Some('т'),
        0x06d5 => Some('у'),
        0x06d6 => Some('ж'),
        0x06d7 => Some('в'),
        0x06d8 => Some('ь'),
        0x06d9 => Some('ы'),
        0x06da => Some('з'),
        0x06db => Some('ш'),
        0x06dc => Some('э'),
        0x06dd => Some('щ'),
        0x06de => Some('ч'),
        0x06df => Some('ъ'),
        0x06e0 => Some('Ю'),
        0x06e1 => Some('А'),
        0x06e2 => Some('Б'),
        0x06e3 => Some('Ц'),
        0x06e4 => Some('Д'),
        0x06e5 => Some('Е'),
        0x06e6 => Some('Ф'),
        0x06e7 => Some('Г'),
        0x06e8 => Some('Х'),
        0x06e9 => Some('И'),
        0x06ea => Some('Й'),
        0x06eb => Some('К'),
        0x06ec => Some('Л'),
        0x06ed => Some('М'),
        0x06ee => Some('Н'),
        0x06ef => Some('О'),
        0x06f0 => Some('П'),
        0x06f1 => Some('Я'),
        0x06f2 => Some('Р'),
        0x06f3 => Some('С'),
        0x06f4 => Some('Т'),
        0x06f5 => Some('У'),
        0x06f6 => Some('Ж'),
        0x06f7 => Some('В'),
        0x06f8 => Some('Ь'),
        0x06f9 => Some('Ы'),
        0x06fa => Some('З'),
        0x06fb => Some('Ш'),
        0x06fc => Some('Э'),
        0x06fd => Some('Щ'),
        0x06fe => Some('Ч'),
        0x06ff => Some('Ъ'),
        _ => None,
    }
}

/// Multi-group XKB text decoder using X11's keyboard mapping table so typing in
/// US English AND Ukrainian Cyrillic (group 1 in `KeyPress.state >> 13`) works reliably.
struct XkbTextDecoder {
    min_kc: u8,
    per: usize,
    syms: Vec<u32>,
}

impl XkbTextDecoder {
    fn from_connection(conn: &RustConnection) -> Self {
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        if let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) {
            if let Ok(rep) = cookie.reply() {
                return Self {
                    min_kc,
                    per: rep.keysyms_per_keycode as usize,
                    syms: rep.keysyms,
                };
            }
        }
        Self {
            min_kc,
            per: 0,
            syms: Vec::new(),
        }
    }

    fn decode_char(&self, detail: u8, state: u16) -> Option<char> {
        if self.per == 0 || detail < self.min_kc {
            return None;
        }
        let idx = (detail - self.min_kc) as usize;
        let base = idx.checked_mul(self.per)?;
        if base >= self.syms.len() {
            return None;
        }
        let shift = (state & 1) != 0;
        let caps = (state & 2) != 0;
        let group = ((state >> 13) & 3) as usize;

        let get_col = |col: usize| -> u32 {
            if col < self.per {
                self.syms.get(base + col).copied().unwrap_or(0)
            } else {
                0
            }
        };

        let g_base = group * 2;
        let mut lo = get_col(g_base);
        let mut hi = get_col(g_base + 1);
        if lo == 0 && hi == 0 && group > 0 {
            lo = get_col(0);
            hi = get_col(1);
        }
        let sym = if shift {
            if hi != 0 { hi } else { lo }
        } else {
            lo
        };
        let mut ch = keysym_to_char(sym)?;
        // Apply CapsLock toggle to alphabetic characters when CapsLock is latched
        if caps && ch.is_alphabetic() {
            let flipped = if shift {
                ch.to_lowercase().next()
            } else {
                ch.to_uppercase().next()
            };
            if let Some(fc) = flipped {
                ch = fc;
            }
        }
        Some(ch)
    }
}

/// Character typed by one `KeyPress` in the active layout (US, Ukrainian, ...), for the dialogs.
pub(crate) fn typed_char(conn: &RustConnection, keycode: u8, state: u16) -> Option<char> {
    if keycode < conn.setup().min_keycode {
        return None;
    }
    let rep = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    XkbTextDecoder {
        min_kc: keycode,
        per: usize::from(rep.keysyms_per_keycode),
        syms: rep.keysyms,
    }
    .decode_char(keycode, state)
}

/// Slow second click on an already-sole-selected item triggers inline rename:
/// - Must already be the single selected item (`was_sole_selected == true`)
/// - Must NOT be a fast double-click (`!is_dbl`, which opens the item at `< 420 ms`)
/// - If the previous click was on this same row, elapsed time must be `>= 450 ms`.
pub fn should_trigger_slow_click_rename(
    was_sole_selected: bool,
    is_dbl: bool,
    same_row_elapsed_ms: Option<u128>,
) -> bool {
    if !was_sole_selected || is_dbl {
        return false;
    }
    match same_row_elapsed_ms {
        Some(ms) => ms >= 450,
        None => true,
    }
}

fn rect_contains(r: (i32, i32, i32, i32), x: i32, y: i32) -> bool {
    r.2 > 0 && r.3 > 0 && x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3
}

/// Commit an active inline rename cleanly to disk (recording UndoAction + re-selecting the renamed item).
fn commit_inline_rename(
    inline_rename: &mut Option<InlineRename>,
    tab: &mut ExplorerTab,
    cfg: &ExplorerConfig,
    undo_stack: &mut UndoStack,
    status_notice: &mut Option<(String, Instant)>,
) -> bool {
    let Some(ren) = inline_rename.take() else {
        return false;
    };
    let new_name = ren.text.trim().to_string();
    if new_name.is_empty() || new_name == "." || new_name == ".." || new_name.contains('/') {
        return false;
    }
    let Some(ent) = tab.entries.get(ren.idx).cloned() else {
        return false;
    };
    if new_name == ent.name || fs_ops::fenced_out(&ent.path) {
        return false;
    }
    let dst = ent.path.parent().unwrap_or(Path::new("/")).join(&new_name);
    if dst == ent.path {
        return false;
    }
    if dst.exists() {
        *status_notice = Some((format!("'{new_name}' already exists"), Instant::now()));
        return false;
    }
    match fs::rename(&ent.path, &dst) {
        Ok(()) => {
            undo_stack.push(UndoAction::Rename {
                from: ent.path,
                to: dst.clone(),
            });
            if matches!(tab.loc, Location::Search { .. } | Location::Recent) {
                // Update entry in-place without wiping search results!
                if let Some(updated) = fs_ops::entry_from_path(&dst) {
                    if ren.idx < tab.entries.len() {
                        tab.entries[ren.idx] = updated;
                    }
                }
                tab.sort_preserving_selection(cfg.folders_first);
            } else {
                tab.reload(cfg.show_hidden, cfg.folders_first);
            }
            if let Some(ni) = tab.entries.iter().position(|e| e.path == dst) {
                tab.selected.clear();
                tab.selected.insert(ni);
                tab.anchor = Some(ni);
            }
            true
        }
        Err(e) => {
            *status_notice = Some((format!("Rename failed: {e}"), Instant::now()));
            false
        }
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_sig as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_sig as *const () as usize as libc::sighandler_t,
        );
    }
}

fn socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_EXPLORER_SERVER") {
        if !s.is_empty() {
            return if s.starts_with('/') {
                PathBuf::from(s)
            } else {
                paths::runtime_dir().join(format!("{s}.sock"))
            };
        }
    }
    ipc::socket_path(APP, false)
}

fn config_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_EXPLORER_CONFIG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("explorer")
        .join("config.json")
}

fn default_pins() -> Vec<PathBuf> {
    let home = paths::home_dir();
    ["Desktop", "Downloads", "Documents", "Pictures"]
        .iter()
        .map(|n| home.join(n))
        .filter(|p| p.is_dir())
        .collect()
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert("show_hidden", KeySpec::bool(false, "Hidden items are listed"));
    t.insert("show_ext", KeySpec::bool(true, "File name extensions are shown"));
    t.insert("hide_empty_drives", KeySpec::bool(false, "Hide empty drives in My PC"));
    t.insert(
        "view",
        KeySpec::word(
            "details",
            &["xlarge", "large", "medium", "small", "list", "details"],
            "Default view of folders without their own choice",
        ),
    );
    t.insert("folders_first", KeySpec::bool(true, "Folders stay on top"));
    t.insert("folder_previews", KeySpec::bool(true, "Folder icons show a preview of their contents"));
    t.insert("nav_visible", KeySpec::bool(true, "Navigation pane is shown"));
    t.insert("confirm_trash", KeySpec::bool(true, "Ask before moving items to the Recycle Bin"));
    t.insert("index_search", KeySpec::bool(true, "Search uses the shell Search index"));
    t.insert("search_contents", KeySpec::bool(false, "Search inside plain text file contents"));
    t.insert("search_hidden", KeySpec::bool(false, "Include hidden and system files in search"));
    t.insert("autoscroll", KeySpec::bool(true, "Middle click starts autoscroll"));
    t.insert("double_click_up", KeySpec::bool(true, "Double-click empty space to go up one folder"));
    t.insert(
        "open_to",
        KeySpec::word("this_pc", &["this_pc", "quick_access"], "Default startup location"),
    );
    t.insert("open_new_window", KeySpec::bool(false, "Open each folder in its own window"));
    t.insert("restore_session", KeySpec::bool(false, "Restore previous folder tabs at launch"));
    t.insert("details_pane", KeySpec::bool(false, "Show the Details / Preview pane"));
    t.insert("show_col_tags", KeySpec::bool(false, "Show Tags column in Details view"));
    t.insert("show_col_rating", KeySpec::bool(false, "Show Rating column in Details view"));
    t.insert(
        "folder_icons",
        KeySpec::word("classic", &["classic", "esports"], "Folder icon set: classic or esports"),
    );
    t.insert("menu_tools", KeySpec::bool(true, "Show menu customization tools"));
    t.insert(
        "resolve_convert_menu",
        KeySpec::word(
            "auto",
            &["auto", "always", "off"],
            "Show Convert for DaVinci Resolve menu on video files",
        ),
    );
    t
}

#[derive(Clone)]
struct ExplorerConfig {
    show_hidden: bool,
    show_ext: bool,
    hide_empty_drives: bool,
    default_view: ViewMode,
    folders_first: bool,
    folder_previews: bool,
    nav_visible: bool,
    nav_width: i32,
    confirm_trash: bool,
    index_search: bool,
    search_contents: bool,
    search_hidden: bool,
    autoscroll: bool,
    double_click_up: bool,
    open_to: String,
    open_new_window: bool,
    restore_session: bool,
    details_pane: bool,
    show_col_tags: bool,
    show_col_rating: bool,
    folder_icons: String,
    menu_tools: bool,
    resolve_convert_menu: String,
    native_frame: bool,
    pins: Vec<PathBuf>,
    address_history: Vec<String>,
    letters: HashMap<String, String>,
    drive_names: HashMap<String, String>,
    hosts: HashMap<String, String>,
    mapped: Vec<netmap::MappedEntry>,
    map_history: Vec<String>,
    col_widths: [i32; 4],
    collapsed_groups: HashSet<String>,
    menu_custom: menu_order::MenuCustomization,
    trash_limits: HashMap<String, fs_ops::TrashLimit>,
}

impl ExplorerConfig {
    fn load() -> Self {
        let cfg_p = config_path();
        let map = config::read(&cfg_p);
        let get_b = |k: &str, d: bool| map.get(k).and_then(Value::as_bool).unwrap_or(d);
        let get_s = |k: &str, d: &str| {
            map.get(k)
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| d.to_string())
        };

        let pins = map
            .get("pins")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| *s != "---" && s.starts_with('/'))
                    .map(PathBuf::from)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(default_pins);

        let address_history = map
            .get("address_history")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .take(20)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let mut letters: HashMap<String, String> = HashMap::new();
        letters.insert("/".into(), "C".into());
        if let Some(obj) = map.get("letters").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    letters.insert(k.clone(), s.to_string());
                }
            }
        }

        let mut drive_names: HashMap<String, String> = HashMap::new();
        if let Some(obj) = map.get("drive_names").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    drive_names.insert(k.clone(), s.to_string());
                }
            }
        }
        if let Some(dir) = cfg_p.parent() {
            fs_ops::load_drives_json_overrides(dir, &mut letters, &mut drive_names);
        }

        let mut hosts: HashMap<String, String> = HashMap::new();
        if let Some(obj) = map.get("hosts").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    hosts.insert(k.clone(), s.to_string());
                }
            }
        }

        let mut col_widths = [330, 130, 150, 90];
        if let Some(arr) = map.get("columns").and_then(Value::as_array) {
            for (i, slot) in col_widths.iter_mut().enumerate() {
                if let Some(n) = arr.get(i).and_then(Value::as_i64) {
                    *slot = (n as i32).clamp(50, 800);
                }
            }
        }

        let collapsed_groups = map
            .get("collapsed")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let menu_custom = menu_order::MenuCustomization::load_from(&cfg_p);
        let mapped = netmap::load_mapped_from_map(&map);
        let map_history = netmap::load_history_from_map(&map);
        let mut trash_limits: HashMap<String, fs_ops::TrashLimit> = HashMap::new();
        if let Some(obj) = map.get("trash_limits").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(vo) = v.as_object() {
                    let max_mb = vo.get("max_mb").and_then(Value::as_u64);
                    let immediate = vo.get("immediate").and_then(Value::as_bool).unwrap_or(false);
                    trash_limits.insert(k.clone(), fs_ops::TrashLimit { max_mb, immediate });
                }
            }
        }

        Self {
            show_hidden: get_b("show_hidden", false),
            show_ext: get_b("show_ext", true),
            hide_empty_drives: get_b("hide_empty_drives", false),
            default_view: ViewMode::from_str(&get_s("view", "details")),
            folders_first: get_b("folders_first", true),
            folder_previews: get_b("folder_previews", true),
            nav_visible: get_b("nav_visible", true),
            nav_width: map
                .get("nav_width")
                .and_then(Value::as_i64)
                .map(|n| (n as i32).clamp(120, 420))
                .unwrap_or(200),
            confirm_trash: get_b("confirm_trash", true),
            index_search: get_b("index_search", true),
            search_contents: get_b("search_contents", false),
            search_hidden: get_b("search_hidden", false),
            autoscroll: get_b("autoscroll", true),
            double_click_up: get_b("double_click_up", true),
            open_to: match get_s("open_to", "this_pc").as_str() {
                "quick_access" => "quick_access".to_string(),
                _ => "this_pc".to_string(),
            },
            open_new_window: get_b("open_new_window", false),
            restore_session: get_b("restore_session", false),
            details_pane: get_b("details_pane", false),
            show_col_tags: get_b("show_col_tags", false),
            show_col_rating: get_b("show_col_rating", false),
            folder_icons: get_s("folder_icons", "classic"),
            menu_tools: get_b("menu_tools", true),
            resolve_convert_menu: get_s("resolve_convert_menu", "auto"),
            native_frame: get_b("native_frame", false),
            pins,
            address_history,
            letters,
            drive_names,
            hosts,
            mapped,
            map_history,
            col_widths,
            collapsed_groups,
            menu_custom,
            trash_limits,
        }
    }

    fn save_key(&self, k: &str, v: Value) {
        let mut ch = Map::new();
        ch.insert(k.into(), v);
        let _ = config::merge_write(&config_path(), &ch, &[], true);
    }

    fn save_pins(&self) {
        let arr: Vec<Value> = self
            .pins
            .iter()
            .map(|p| Value::String(p.to_string_lossy().into_owned()))
            .collect();
        self.save_key("pins", Value::Array(arr));
    }

    fn push_address_history(&mut self, entry: &str) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return;
        }
        self.address_history.retain(|s| s != trimmed);
        self.address_history.insert(0, trimmed.to_string());
        self.address_history.truncate(20);
        let arr: Vec<Value> = self
            .address_history
            .iter()
            .map(|s| Value::String(s.clone()))
            .collect();
        self.save_key("address_history", Value::Array(arr));
    }

    fn settings_json(&self, tab: Option<&ExplorerTab>) -> Value {
        let sort_val = tab.map(|t| t.sort.as_str()).unwrap_or("name");
        json!({
            "show_hidden": self.show_hidden,
            "show_ext": self.show_ext,
            "hide_empty_drives": self.hide_empty_drives,
            "view": self.default_view.as_str(),
            "folders_first": self.folders_first,
            "folder_previews": self.folder_previews,
            "nav_visible": self.nav_visible,
            "confirm_trash": self.confirm_trash,
            "index_search": self.index_search,
            "search_contents": self.search_contents,
            "search_hidden": self.search_hidden,
            "autoscroll": self.autoscroll,
            "double_click_up": self.double_click_up,
            "open_to": self.open_to,
            "open_new_window": self.open_new_window,
            "restore_session": self.restore_session,
            "details_pane": self.details_pane,
            "show_col_tags": self.show_col_tags,
            "show_col_rating": self.show_col_rating,
            "folder_icons": self.folder_icons,
            "menu_tools": self.menu_tools,
            "resolve_convert_menu": self.resolve_convert_menu,
            "pins": self.pins.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "sort": sort_val,
        })
    }

    fn get_key_value(&self, k: &str, tab: Option<&ExplorerTab>) -> Option<Value> {
        match k {
            "show_hidden" => Some(json!(self.show_hidden)),
            "show_ext" => Some(json!(self.show_ext)),
            "hide_empty_drives" => Some(json!(self.hide_empty_drives)),
            "view" => Some(json!(self.default_view.as_str())),
            "folders_first" => Some(json!(self.folders_first)),
            "folder_previews" => Some(json!(self.folder_previews)),
            "nav_visible" => Some(json!(self.nav_visible)),
            "confirm_trash" => Some(json!(self.confirm_trash)),
            "index_search" => Some(json!(self.index_search)),
            "search_contents" => Some(json!(self.search_contents)),
            "search_hidden" => Some(json!(self.search_hidden)),
            "autoscroll" => Some(json!(self.autoscroll)),
            "double_click_up" => Some(json!(self.double_click_up)),
            "open_to" => Some(json!(self.open_to)),
            "open_new_window" => Some(json!(self.open_new_window)),
            "restore_session" => Some(json!(self.restore_session)),
            "details_pane" => Some(json!(self.details_pane)),
            "show_col_tags" => Some(json!(self.show_col_tags)),
            "show_col_rating" => Some(json!(self.show_col_rating)),
            "folder_icons" => Some(json!(self.folder_icons)),
            "menu_tools" => Some(json!(self.menu_tools)),
            "resolve_convert_menu" => Some(json!(self.resolve_convert_menu)),
            "pins" => Some(json!(self
                .pins
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>())),
            "sort" => Some(json!(tab.map(|t| t.sort.as_str()).unwrap_or("name"))),
            _ => None,
        }
    }

    fn to_folder_options(&self) -> options_ui::FolderOptionsValues {
        options_ui::FolderOptionsValues {
            open_to: self.open_to.clone(),
            open_new_window: self.open_new_window,
            double_click_up: self.double_click_up,
            restore_session: self.restore_session,
            show_hidden: self.show_hidden,
            show_ext: self.show_ext,
            folders_first: self.folders_first,
            folder_previews: self.folder_previews,
            confirm_trash: self.confirm_trash,
            nav_visible: self.nav_visible,
            hide_empty_drives: self.hide_empty_drives,
            index_search: self.index_search,
            search_contents: self.search_contents,
            search_hidden: self.search_hidden,
        }
    }

    fn apply_folder_options(&mut self, v: &options_ui::FolderOptionsValues, persist: bool) -> (bool, bool) {
        let hidden_changed = self.show_hidden != v.show_hidden;
        let drives_changed = self.hide_empty_drives != v.hide_empty_drives;
        self.open_to = v.open_to.clone();
        self.open_new_window = v.open_new_window;
        self.double_click_up = v.double_click_up;
        self.restore_session = v.restore_session;
        self.show_hidden = v.show_hidden;
        self.show_ext = v.show_ext;
        self.folders_first = v.folders_first;
        self.folder_previews = v.folder_previews;
        self.confirm_trash = v.confirm_trash;
        self.nav_visible = v.nav_visible;
        self.hide_empty_drives = v.hide_empty_drives;
        self.index_search = v.index_search;
        self.search_contents = v.search_contents;
        self.search_hidden = v.search_hidden;
        if persist {
            let map = v.to_config_map();
            let _ = config::merge_write(&config_path(), &map, &[], true);
        }
        (hidden_changed, drives_changed)
    }

    fn save_trash_limits(&self) {
        let mut m = Map::new();
        for (k, lim) in &self.trash_limits {
            m.insert(
                k.clone(),
                json!({
                    "max_mb": lim.max_mb,
                    "immediate": lim.immediate,
                }),
            );
        }
        self.save_key("trash_limits", Value::Object(m));
    }

    /// Apply a `SET` key/value mutation to `ExplorerConfig` and active tabs.
    /// Returns `Ok((reply_json_str, reload_tabs, refresh_drives, folder_set_changed))`.
    fn set_key_value(
        &mut self,
        k: &str,
        parsed: &Value,
        tabs: &mut [ExplorerTab],
        active_tab: usize,
        persist: bool,
    ) -> Result<(String, bool, bool, Option<String>), String> {
        match k {
            "show_hidden" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.show_hidden = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), true, false, None))
            }
            "show_ext" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.show_ext = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "hide_empty_drives" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.hide_empty_drives = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, true, None))
            }
            "folders_first" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.folders_first = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                for t in tabs.iter_mut() {
                    t.sort_preserving_selection(b);
                }
                Ok((b.to_string(), false, false, None))
            }
            "folder_previews" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.folder_previews = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "nav_visible" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.nav_visible = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "confirm_trash" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.confirm_trash = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "index_search" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.index_search = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "search_contents" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.search_contents = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "search_hidden" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.search_hidden = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "autoscroll" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.autoscroll = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "double_click_up" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.double_click_up = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "open_to" => {
                let s = parsed.as_str().ok_or_else(|| "expected string".to_string())?;
                let val = if s == "quick_access" { "quick_access" } else { "this_pc" };
                self.open_to = val.to_string();
                if persist {
                    self.save_key(k, json!(val));
                }
                Ok((format!("\"{val}\""), false, false, None))
            }
            "open_new_window" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.open_new_window = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "restore_session" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.restore_session = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "details_pane" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.details_pane = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "show_col_tags" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.show_col_tags = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "show_col_rating" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.show_col_rating = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "menu_tools" => {
                let b = parsed.as_bool().ok_or_else(|| "expected bool".to_string())?;
                self.menu_tools = b;
                if persist {
                    self.save_key(k, json!(b));
                }
                Ok((b.to_string(), false, false, None))
            }
            "view" => {
                let s = parsed.as_str().ok_or_else(|| "expected string".to_string())?;
                let vm = ViewMode::from_str(s);
                self.default_view = vm;
                if let Some(t) = tabs.get_mut(active_tab) {
                    if t.loc != Location::ThisPc {
                        t.view = vm;
                    }
                }
                if persist {
                    self.save_key(k, json!(vm.as_str()));
                }
                Ok((format!("\"{}\"", vm.as_str()), false, false, None))
            }
            "folder_icons" => {
                let s = parsed.as_str().ok_or_else(|| "expected string".to_string())?;
                self.folder_icons = s.to_string();
                if persist {
                    self.save_key(k, json!(s));
                }
                Ok((format!("\"{s}\""), false, false, Some(s.to_string())))
            }
            "resolve_convert_menu" => {
                let s = parsed.as_str().ok_or_else(|| "expected string".to_string())?;
                self.resolve_convert_menu = s.to_string();
                if persist {
                    self.save_key(k, json!(s));
                }
                Ok((format!("\"{s}\""), false, false, None))
            }
            "pins" => {
                let arr = parsed.as_array().ok_or_else(|| "expected array".to_string())?;
                self.pins = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| s.starts_with('/'))
                    .map(PathBuf::from)
                    .collect();
                if persist {
                    self.save_pins();
                }
                Ok((
                    json!(self.pins.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>())
                        .to_string(),
                    false,
                    false,
                    None,
                ))
            }
            "sort" => {
                let s = parsed.as_str().ok_or_else(|| "expected string".to_string())?;
                let sb = SortBy::from_str(s);
                if let Some(t) = tabs.get_mut(active_tab) {
                    t.sort = sb;
                    t.sort_preserving_selection(self.folders_first);
                }
                if persist {
                    self.save_key(k, json!(sb.as_str()));
                }
                Ok((format!("\"{}\"", sb.as_str()), false, false, None))
            }
            _ => Err(format!("unknown key {k}")),
        }
    }

    fn save_letters(&self, local: &[DriveInfo], net: &[DriveInfo]) {
        let mut m = Map::new();
        for (k, v) in &self.letters {
            m.insert(k.clone(), Value::String(v.clone()));
        }
        let mut nm = Map::new();
        for (k, v) in &self.drive_names {
            nm.insert(k.clone(), Value::String(v.clone()));
        }
        let mut ch = Map::new();
        ch.insert("letters".into(), Value::Object(m));
        ch.insert("drive_names".into(), Value::Object(nm));
        let cfg_p = config_path();
        let _ = config::merge_write(&cfg_p, &ch, &[], true);
        if let Some(dir) = cfg_p.parent() {
            fs_ops::save_drives_json(dir, &self.letters, &self.drive_names, local, net);
        }
    }

    fn save_mapped(&self, local: &[DriveInfo], net: &[DriveInfo]) {
        let cfg_p = config_path();
        let _ = netmap::save_mapped_config(&cfg_p, &self.mapped, &self.letters, &self.map_history);
        if let Some(dir) = cfg_p.parent() {
            fs_ops::save_drives_json(dir, &self.letters, &self.drive_names, local, net);
        }
    }
}

fn refresh_drives(cfg: &mut ExplorerConfig) -> (Vec<DriveInfo>, Vec<DriveInfo>) {
    let (mut l, mut n) = fs_ops::list_drives_with_mapped(
        &mut cfg.letters,
        &cfg.hosts,
        cfg.hide_empty_drives,
        &cfg.mapped,
    );
    fs_ops::apply_drive_names(&mut l, &mut n, &cfg.drive_names);
    (l, n)
}

fn spawn_new_window(target: &str) {
    let mut cmd = if let Some(bin) = fs_ops::find_nfua_binary(&["nfua-explorer"]) {
        Command::new(bin)
    } else if let Ok(exe) = env::current_exe() {
        let mut c = Command::new(exe);
        c.arg0("nfua-explorer");
        c
    } else {
        Command::new("nfua-explorer")
    };
    cmd.arg("--standalone");
    if !target.is_empty() {
        cmd.arg(target);
    }
    let _ = paths::spawn_reaped(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
}

fn parse_target_with_drives(
    arg: &str,
    select: bool,
    local: &[DriveInfo],
    net: &[DriveInfo],
) -> (Location, Option<PathBuf>) {
    let trimmed = arg.trim().trim_matches('"');
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("my pc")
        || trimmed.eq_ignore_ascii_case("this pc")
        || trimmed.eq_ignore_ascii_case("computer")
        || trimmed.eq_ignore_ascii_case("pc")
    {
        return (Location::ThisPc, None);
    }
    if trimmed.eq_ignore_ascii_case("quick access") {
        return (Location::QuickAccess, None);
    }
    if trimmed.eq_ignore_ascii_case("recent")
        || trimmed.eq_ignore_ascii_case("recent files")
        || trimmed.starts_with("recent:")
    {
        return (Location::Recent, None);
    }
    if trimmed.eq_ignore_ascii_case("network") || trimmed.starts_with("network:") {
        return (Location::Network, None);
    }
    if trimmed.starts_with("trash:") || trimmed.eq_ignore_ascii_case("recycle bin") {
        return (Location::Trash, None);
    }
    let (want_select, raw) = if let Some(rest) = trimmed.strip_prefix("select:") {
        (true, rest)
    } else {
        (select, trimmed)
    };
    let bytes = raw.as_bytes();
    let path_str = if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        let want_letter = (bytes[0] as char).to_ascii_uppercase().to_string();
        if let Some(mp) = local
            .iter()
            .chain(net.iter())
            .find(|d| d.letter.as_deref() == Some(want_letter.as_str()))
            .and_then(|d| d.mount_point.as_ref())
        {
            let rest = raw[2..].replace('\\', "/");
            let rest = rest.trim_start_matches('/');
            if rest.is_empty() {
                mp.display().to_string()
            } else {
                mp.join(rest).display().to_string()
            }
        } else {
            return (Location::ThisPc, None);
        }
    } else if let Some(rest) = raw.strip_prefix("file://") {
        fs_ops::percent_decode_path(rest)
    } else if raw.starts_with("~/") {
        paths::home_dir()
            .join(&raw[2..])
            .to_string_lossy()
            .into_owned()
    } else if raw == "~" {
        paths::home_dir().to_string_lossy().into_owned()
    } else {
        raw.to_string()
    };
    let p = PathBuf::from(&path_str);
    let abs = if p.is_absolute() {
        fs_ops::normalize_path(&p)
    } else {
        fs_ops::normalize_path(&env::current_dir().unwrap_or_else(|_| paths::home_dir()).join(p))
    };
    if abs.is_dir() && !want_select {
        (Location::Dir(abs), None)
    } else if let Some(found) = (!want_select).then(|| archive_target(&abs)).flatten() {
        found
    } else if abs.exists() {
        let par = abs.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
        (Location::Dir(par), Some(abs))
    } else if let Some(par) = abs.parent() {
        if par.is_dir() {
            return (Location::Dir(par.to_path_buf()), None);
        }
        (Location::ThisPc, None)
    } else {
        (Location::ThisPc, None)
    }
}

/// `/home/x/bundle.zip/docs` opens the folder inside the archive; a file in there gets selected.
fn archive_target(abs: &Path) -> Option<(Location, Option<PathBuf>)> {
    let (archive_path, inner_dir) = archive_fs::resolve_address(abs)?;
    let is_file = match archive_fs::open_index_for_window(&archive_path) {
        Some(Ok(index)) => index.find(&inner_dir).is_some_and(|m| !m.is_dir),
        _ => false,
    };
    let (inner_dir, select) = if is_file {
        let entry = archive_path.join(&inner_dir);
        (archive_fs::split_member(&inner_dir).0.to_string(), Some(entry))
    } else {
        (inner_dir, None)
    };
    Some((Location::Archive { archive_path, inner_dir }, select))
}

fn mounted_drive_roots(local_drives: &[DriveInfo], net_drives: &[DriveInfo]) -> Vec<PathBuf> {
    local_drives
        .iter()
        .chain(net_drives.iter())
        .filter(|d| d.mounted)
        .filter_map(|d| d.mount_point.clone())
        .collect()
}

/// Pure helper: resolve cross-pane Copy (`Shift+F5`) / Move (`Shift+F6`) destination directory
/// when dual-pane split view is enabled.
pub fn dual_pane_transfer_target(
    active_pane: usize,
    primary: &ExplorerTab,
    secondary: Option<&ExplorerTab>,
) -> Option<PathBuf> {
    let sec = secondary?;
    let other = if active_pane == 0 { sec } else { primary };
    other.loc.as_dir().cloned()
}

fn tab_session_spec(loc: &Location) -> Option<String> {
    match loc {
        Location::ThisPc => Some("My PC".into()),
        Location::QuickAccess => Some("Quick access".into()),
        Location::Recent => Some("recent:".into()),
        Location::Network => Some("network:".into()),
        Location::Trash => Some("trash:".into()),
        Location::Dir(p) => Some(p.display().to_string()),
        // A temporary copy of an archive inside another one is gone next time.
        Location::Archive { archive_path, .. } if archive_fs::nested_origin(archive_path).is_some() => {
            tab_session_spec(&render::archive_parent(archive_path))
        }
        Location::Archive { .. } => Some(loc.address_text()),
        Location::Search { scope, .. } => scope
            .as_ref()
            .map(|p| p.display().to_string())
            .or_else(|| Some("My PC".into())),
    }
}

fn apply_tab_search(
    tab: &mut ExplorerTab,
    deep: bool,
    cfg: &ExplorerConfig,
    local_drives: &[DriveInfo],
    net_drives: &[DriveInfo],
) {
    let q = tab.filter.trim().to_string();
    let eff_hidden = cfg.show_hidden || cfg.search_hidden;
    if q.is_empty() {
        if let Some(prev) = tab.pre_search_loc.take() {
            tab.loc = prev.clone();
            if prev == Location::ThisPc {
                tab.view = ViewMode::ThisPc;
            }
        } else if let Location::Search { scope, .. } = tab.loc.clone() {
            tab.loc = scope.map(Location::Dir).unwrap_or(Location::ThisPc);
            if tab.loc == Location::ThisPc {
                tab.view = ViewMode::ThisPc;
            }
        }
        tab.deep_search_active = false;
        tab.scroll = 0;
        tab.selected.clear();
        tab.anchor = None;
        tab.reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
        return;
    }
    match tab.loc.clone() {
        Location::ThisPc => {
            tab.pre_search_loc = Some(Location::ThisPc);
            tab.loc = Location::Search {
                scope: None,
                query: q.clone(),
            };
            if tab.view == ViewMode::ThisPc {
                tab.view = if cfg.default_view == ViewMode::ThisPc {
                    ViewMode::Details
                } else {
                    cfg.default_view
                };
            }
            let roots = mounted_drive_roots(local_drives, net_drives);
            let mut results = fs_ops::run_explorer_search_opts(
                &q,
                None,
                eff_hidden,
                cfg.index_search,
                cfg.search_contents,
                &roots,
            );
            fs_ops::sort_entries(&mut results, tab.sort, tab.sort_desc, cfg.folders_first);
            tab.entries = results;
            tab.filtered = (0..tab.entries.len()).collect();
            tab.deep_search_active = true;
            tab.scroll = 0;
            tab.selected.clear();
            tab.anchor = None;
        }
        Location::Search { scope, .. } => {
            tab.loc = Location::Search {
                scope: scope.clone(),
                query: q.clone(),
            };
            let roots = if scope.is_none() {
                mounted_drive_roots(local_drives, net_drives)
            } else {
                Vec::new()
            };
            let mut results = fs_ops::run_explorer_search_opts(
                &q,
                scope.as_deref(),
                eff_hidden,
                cfg.index_search,
                cfg.search_contents,
                &roots,
            );
            fs_ops::sort_entries(&mut results, tab.sort, tab.sort_desc, cfg.folders_first);
            tab.entries = results;
            tab.filtered = (0..tab.entries.len()).collect();
            tab.deep_search_active = true;
            tab.scroll = 0;
            tab.selected.clear();
            tab.anchor = None;
        }
        Location::Dir(dir) => {
            if deep {
                tab.pre_search_loc = Some(Location::Dir(dir.clone()));
                tab.loc = Location::Search {
                    scope: Some(dir.clone()),
                    query: q.clone(),
                };
                let mut results = fs_ops::run_explorer_search_opts(
                    &q,
                    Some(&dir),
                    eff_hidden,
                    cfg.index_search,
                    cfg.search_contents,
                    &[],
                );
                fs_ops::sort_entries(&mut results, tab.sort, tab.sort_desc, cfg.folders_first);
                tab.entries = results;
                tab.filtered = (0..tab.entries.len()).collect();
                tab.deep_search_active = true;
                tab.scroll = 0;
                tab.selected.clear();
                tab.anchor = None;
            } else {
                tab.apply_filter();
                tab.scroll = 0;
            }
        }
        Location::Archive { .. } => search_archive(tab, deep, cfg),
        _ => {
            tab.apply_filter();
            tab.scroll = 0;
        }
    }
}

/// Filter the open archive folder while typing; Enter looks through everything below it.
fn search_archive(tab: &mut ExplorerTab, deep: bool, cfg: &ExplorerConfig) {
    tab.deep_search_active |= deep;
    if tab.deep_search_active {
        tab.selected.clear();
        tab.anchor = None;
        tab.reload(cfg.show_hidden, cfg.folders_first);
    } else {
        tab.apply_filter();
    }
    tab.scroll = 0;
}

/// Non-blocking async search dispatcher: updates `tab.loc = Location::Search { .. }` immediately
/// and runs the recursive/indexed search on a background thread tagged with monotonic `search_gen`.
#[allow(clippy::too_many_arguments)]
fn dispatch_tab_search_async(
    tab: &mut ExplorerTab,
    tab_idx: usize,
    deep: bool,
    cfg: &ExplorerConfig,
    local_drives: &[DriveInfo],
    net_drives: &[DriveInfo],
    search_gen: &mut u64,
    search_tx: &mpsc::Sender<(u64, usize, Location, Vec<DirEntryItem>)>,
    search_loading: &mut bool,
) {
    let q = tab.filter.trim().to_string();
    if q.is_empty() {
        *search_gen = search_gen.wrapping_add(1);
        *search_loading = false;
        if let Some(prev) = tab.pre_search_loc.take() {
            tab.loc = prev.clone();
            if prev == Location::ThisPc {
                tab.view = ViewMode::ThisPc;
            }
        } else if let Location::Search { scope, .. } = tab.loc.clone() {
            tab.loc = scope.map(Location::Dir).unwrap_or(Location::ThisPc);
            if tab.loc == Location::ThisPc {
                tab.view = ViewMode::ThisPc;
            }
        }
        tab.deep_search_active = false;
        tab.scroll = 0;
        tab.selected.clear();
        tab.anchor = None;
        tab.reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
        return;
    }

    let spawn_scope: Option<Option<PathBuf>> = match tab.loc.clone() {
        Location::ThisPc => {
            tab.pre_search_loc = Some(Location::ThisPc);
            if tab.view == ViewMode::ThisPc {
                tab.view = if cfg.default_view == ViewMode::ThisPc {
                    ViewMode::Details
                } else {
                    cfg.default_view
                };
            }
            Some(None)
        }
        Location::Search { scope, .. } => Some(scope),
        Location::Dir(dir) if deep => {
            tab.pre_search_loc = Some(Location::Dir(dir.clone()));
            Some(Some(dir))
        }
        _ => None,
    };

    if let Some(scope) = spawn_scope {
        let next_loc = Location::Search {
            scope: scope.clone(),
            query: q.clone(),
        };
        tab.loc = next_loc.clone();
        tab.deep_search_active = true;
        tab.scroll = 0;
        tab.selected.clear();
        tab.anchor = None;
        *search_gen = search_gen.wrapping_add(1);
        let gen_id = *search_gen;
        *search_loading = true;
        let show_hidden = cfg.show_hidden || cfg.search_hidden;
        let use_index = cfg.index_search;
        let search_contents = cfg.search_contents;
        let sort = tab.sort;
        let sort_desc = tab.sort_desc;
        let folders_first = cfg.folders_first;
        let roots = if scope.is_none() {
            mounted_drive_roots(local_drives, net_drives)
        } else {
            Vec::new()
        };
        let tx = search_tx.clone();
        std::thread::spawn(move || {
            let mut results = fs_ops::run_explorer_search_opts(
                &q,
                scope.as_deref(),
                show_hidden,
                use_index,
                search_contents,
                &roots,
            );
            fs_ops::sort_entries(&mut results, sort, sort_desc, folders_first);
            let _ = tx.send((gen_id, tab_idx, next_loc, results));
        });
    } else if matches!(tab.loc, Location::Archive { .. }) {
        *search_loading = false;
        search_archive(tab, deep, cfg);
    } else {
        *search_loading = false;
        tab.apply_filter();
        tab.scroll = 0;
    }
}

/// Complete a partial path typed in the Address Bar via Tab autocomplete.
fn autocomplete_address_path(raw: &str) -> Option<String> {
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        paths::home_dir().join(rest).to_string_lossy().into_owned()
    } else if raw == "~" {
        format!("{}/", paths::home_dir().display())
    } else {
        raw.to_string()
    };
    let p = Path::new(&expanded);
    let (dir, prefix) = if expanded.ends_with('/') {
        (p, "")
    } else {
        let par = p.parent().unwrap_or(Path::new("/"));
        let pref = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        (par, pref)
    };
    let rd = fs::read_dir(dir).ok()?;
    let pref_low = prefix.to_ascii_lowercase();
    let mut matches: Vec<(String, bool)> = Vec::new();
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if pref_low.is_empty() && name.starts_with('.') {
            continue;
        }
        if name.to_ascii_lowercase().starts_with(&pref_low) {
            let is_dir = ent.file_type().map(|t| t.is_dir()).unwrap_or(false);
            matches.push((name, is_dir));
        }
    }
    if matches.is_empty() {
        return None;
    }
    matches.sort_by(|a, b| fs_ops::natural_cmp(&a.0, &b.0));
    if matches.len() == 1 {
        let mut full = dir.join(&matches[0].0).to_string_lossy().into_owned();
        if matches[0].1 && !full.ends_with('/') {
            full.push('/');
        }
        return Some(full);
    }
    // Longest common prefix among all matches
    let first: Vec<char> = matches[0].0.chars().collect();
    let mut lcp_len = first.len();
    for (m, _) in matches.iter().skip(1) {
        let cur: Vec<char> = m.chars().collect();
        let mut k = 0usize;
        while k < lcp_len && k < cur.len() && first[k].eq_ignore_ascii_case(&cur[k]) {
            k += 1;
        }
        lcp_len = k;
    }
    let best_name: String = if lcp_len > prefix.chars().count() {
        first[..lcp_len].iter().collect()
    } else {
        matches[0].0.clone()
    };
    let mut full = dir.join(&best_name).to_string_lossy().into_owned();
    if matches.len() == 1 && matches[0].1 && !full.ends_with('/') {
        full.push('/');
    }
    Some(full)
}

/// Keep `pos` (index into `tab.filtered`) visible inside the viewport by adjusting `tab.scroll`.
fn ensure_pos_visible(tab: &mut ExplorerTab, pos: usize, cols: i32, vis_rows: i32, max_scroll: i32) {
    let cols = cols.max(1);
    let vis_rows = vis_rows.max(1);
    let row = if tab.view == ViewMode::List {
        (pos as i32) % vis_rows
    } else {
        (pos as i32) / cols
    };
    if row < tab.scroll {
        tab.scroll = row.max(0);
    } else if row >= tab.scroll + vis_rows {
        tab.scroll = (row - vis_rows + 1).clamp(0, max_scroll.max(0));
    }
}

/// Apply saved per-folder View & Sort preference (if any) when navigating into `Location::Dir`.
fn apply_saved_folder_pref(tab: &mut ExplorerTab, folders_first: bool) {
    let Some(dir) = tab.loc.as_dir().cloned() else {
        return;
    };
    let Some(cfg_dir) = config_path().parent().map(Path::to_path_buf) else {
        return;
    };
    if let Some(pref) = fs_ops::load_folder_pref(&cfg_dir, &dir) {
        let sort_changed = tab.sort != pref.sort || tab.sort_desc != pref.sort_desc;
        tab.view = pref.view;
        tab.sort = pref.sort;
        tab.sort_desc = pref.sort_desc;
        if sort_changed {
            tab.sort_preserving_selection(folders_first);
        }
    }
}

/// Persist current tab's View & Sort preference for `Location::Dir` into `folders.json`.
fn persist_tab_folder_pref(tab: &ExplorerTab) {
    let Some(dir) = tab.loc.as_dir() else {
        return;
    };
    let cfg_p = config_path();
    let Some(cfg_dir) = cfg_p.parent() else {
        return;
    };
    fs_ops::save_folder_pref(
        cfg_dir,
        dir,
        FolderPref {
            view: tab.view,
            sort: tab.sort,
            sort_desc: tab.sort_desc,
        },
    );
}

/// Format a local timestamp `YYYYMMDD_HHMMSS` for pasted clipboard files.
fn clipboard_filename_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    format!(
        "{:04}{:02}{:02}_{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn clipboard_has_pasteable(
    clip_files: &[PathBuf],
    clipboard: &ClipboardManager,
    conn: &RustConnection,
    win: Window,
) -> bool {
    !clip_files.is_empty() || clipboard.has_pasteable_files_or_media(conn, win)
}

fn read_paste_files(
    clip_files: &[PathBuf],
    clip_is_cut: bool,
    clipboard: &ClipboardManager,
    conn: &RustConnection,
    win: Window,
) -> Option<(Vec<PathBuf>, bool)> {
    if !clip_files.is_empty() && clipboard.owns_clipboard() {
        return Some((clip_files.to_vec(), clip_is_cut));
    }
    if let Some(res) = clipboard.read_file_uris(conn, win, Duration::from_millis(120)) {
        return Some(res);
    }
    if !clip_files.is_empty() {
        return Some((clip_files.to_vec(), clip_is_cut));
    }
    None
}

/// Resolve destination conflicts interactively before launching a Copy/Move job.
/// Returns `None` if the user clicked Cancel.
#[allow(clippy::too_many_arguments)]
fn resolve_copy_move_conflicts(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    _kind: JobKind,
    sources: &[PathBuf],
    dest: &Path,
    repaint_host: &mut dyn FnMut(),
) -> Option<HashMap<PathBuf, ConflictAction>> {
    let mut map: HashMap<PathBuf, ConflictAction> = HashMap::new();
    let norm_dest = fs_ops::normalize_path(dest);
    let mut conflicting: Vec<(PathBuf, PathBuf)> = Vec::new();
    for src in sources {
        let same_dir = src.parent().map(fs_ops::normalize_path).as_deref() == Some(norm_dest.as_path());
        if same_dir {
            // Same-dir Copy duplicates to `(2)`; same-dir Move is a no-op -> never prompt!
            continue;
        }
        let nm = src.file_name().and_then(|s| s.to_str()).unwrap_or("item");
        let dst = dest.join(nm);
        if dst.symlink_metadata().is_ok() {
            conflicting.push((src.clone(), dst));
        }
    }
    let total = conflicting.len();
    let mut global_choice: Option<ConflictAction> = None;
    for (idx, (src, dst)) in conflicting.into_iter().enumerate() {
        if let Some(act) = global_choice {
            map.insert(src, act);
            continue;
        }
        let remaining = total - idx;
        let (act, apply_all) = dialogs_ui::show_conflict_dialog(
            conn,
            screen_num,
            win,
            text,
            pal,
            scale,
            &src,
            &dst,
            remaining,
            repaint_host,
        )?;
        map.insert(src, act);
        if apply_all {
            global_choice = Some(act);
        }
    }
    Some(map)
}

fn set_motif_borderless(conn: &RustConnection, win: Window) {
    if let Ok(cookie) = conn.intern_atom(false, b"_MOTIF_WM_HINTS") {
        if let Ok(reply) = cookie.reply() {
            let hints: [u32; 5] = [2, 0, 0, 0, 0]; // MWM_HINTS_DECORATIONS = 2, decorations = 0
            let _ = conn.change_property32(PropMode::REPLACE, win, reply.atom, reply.atom, &hints);
        }
    }
}

fn send_wm_moveresize(conn: &RustConnection, root: Window, win: Window, rx: i32, ry: i32, direction: u32) {
    if let Ok(cookie) = conn.intern_atom(false, b"_NET_WM_MOVERESIZE") {
        if let Ok(reply) = cookie.reply() {
            let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
            let ev = ClientMessageEvent::new(
                32,
                win,
                reply.atom,
                [rx as u32, ry as u32, direction, 1, 1],
            );
            let _ = conn.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            );
            let _ = conn.flush();
        }
    }
}

fn toggle_wm_maximize(conn: &RustConnection, root: Window, win: Window) {
    let Ok(st_c) = conn.intern_atom(false, b"_NET_WM_STATE") else {
        return;
    };
    let Ok(st_a) = st_c.reply() else {
        return;
    };
    let Ok(mh_c) = conn.intern_atom(false, b"_NET_WM_STATE_MAXIMIZED_HORZ") else {
        return;
    };
    let Ok(mh_a) = mh_c.reply() else {
        return;
    };
    let Ok(mv_c) = conn.intern_atom(false, b"_NET_WM_STATE_MAXIMIZED_VERT") else {
        return;
    };
    let Ok(mv_a) = mv_c.reply() else {
        return;
    };
    let ev = ClientMessageEvent::new(32, win, st_a.atom, [2, mh_a.atom, mv_a.atom, 1, 0]);
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ev,
    );
    let _ = conn.flush();
}

fn iconify_window(conn: &RustConnection, root: Window, win: Window) {
    if let Ok(c) = conn.intern_atom(false, b"WM_CHANGE_STATE") {
        if let Ok(r) = c.reply() {
            let ev = ClientMessageEvent::new(32, win, r.atom, [3, 0, 0, 0, 0]); // IconicState = 3
            let _ = conn.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            );
            let _ = conn.flush();
        }
    }
}

fn open_terminal_in(dir: &Path) {
    for bin in ["nfua-terminal", "xfce4-terminal", "x-terminal-emulator", "kitty", "alacritty"] {
        if Command::new(bin)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
        {
            return;
        }
    }
}

fn open_file_default(path: &Path) {
    nfua_common_rs::x11::notify_app_starting(6_000);
    let _ = paths::spawn_reaped(
        Command::new("xdg-open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
}

/// Smart file opener for Explorer:
/// - Intercepts `.AppImage` (even without `+x`) BEFORE `xdg-open`: runs directly if already `+x`,
///   otherwise hands off to `nfua-install <path>` (or falls back to a native "Run once" prompt
///   setting `mode | 0o111` if `nfua-install` is unavailable).
/// - Intercepts `.exe` / `.msi` BEFORE `xdg-open`: shows the native executable helper dialog
///   offering "Search in App Installer", "Open with...", or "Cancel".
/// - Preserves untrusted `.desktop` launcher confirmation and standard `xdg-open` for other files.
/// - Guards `.AppImage` / `.exe` / `.msi` spawns & dialogs in automation/test sessions.
#[allow(clippy::too_many_arguments)]
fn open_explorer_file(
    path: &Path,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    status_notice: &mut Option<(String, Instant)>,
    repaint_host: &mut dyn FnMut(),
) {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();
    match fs_ops::classify_file_open(path) {
        fs_ops::FileOpenKind::AppImage => {
            if fs_ops::is_automated_session() || paths::in_automation() {
                return;
            }
            let install_bin = fs_ops::find_nfua_binary(&["nfua-install", "nfua-install-rs"]);
            match fs_ops::plan_appimage_open(
                path,
                fs_ops::is_executable(path),
                install_bin.as_deref(),
            ) {
                fs_ops::AppImageOpenPlan::RunDirectly(p) => {
                    fs_ops::record_recent_file(&p);
                    if !fs_ops::launch_executable_direct(&p) {
                        *status_notice = Some((format!("Could not launch {name}"), Instant::now()));
                    }
                }
                fs_ops::AppImageOpenPlan::OpenInInstaller { file, .. } => {
                    fs_ops::record_recent_file(&file);
                    if !fs_ops::launch_app_installer_file(&file) {
                        *status_notice = Some((format!("Could not open {name} in App Installer"), Instant::now()));
                    }
                }
                fs_ops::AppImageOpenPlan::PromptRunOnce(p) => {
                    let ok = dialogs::show_confirm_dialog(
                        conn,
                        screen_num,
                        win,
                        text,
                        scale,
                        pal.light,
                        &ConfirmOpts {
                            title: "Run AppImage",
                            heading: &format!("Run {name}?"),
                            body: "This AppImage is not marked executable yet. Only run AppImages from sources you trust.",
                            confirm_label: "Run once",
                            cancel_label: "Cancel",
                            danger: false,
                        },
                        repaint_host,
                    );
                    if ok && fs_ops::allow_appimage(&p).is_ok() {
                        fs_ops::record_recent_file(&p);
                        let _ = fs_ops::launch_executable_direct(&p);
                    }
                }
            }
        }
        fs_ops::FileOpenKind::ExecutableInstaller => {
            if fs_ops::is_automated_session() || paths::in_automation() {
                return;
            }
            let ext = fs_ops::ext_of(&name);
            let query = fs_ops::clean_installer_search_query(&name);
            match dialogs_ui::show_exe_installer_dialog(
                conn,
                screen_num,
                win,
                text,
                pal,
                scale,
                &name,
                &ext,
                &query,
                repaint_host,
            ) {
                dialogs_ui::ExeInstallerChoice::SearchAppInstaller => {
                    if !fs_ops::launch_app_installer_search(&query) {
                        *status_notice = Some(("App Installer (nfua-install) not found".into(), Instant::now()));
                    }
                }
                dialogs_ui::ExeInstallerChoice::OpenWith => {
                    if let Some(chosen) = openwith::show_choose_app_dialog(
                        conn,
                        screen_num,
                        win,
                        text,
                        icons,
                        pal,
                        scale,
                        path,
                        openwith::ChooseAppMode::Open,
                        repaint_host,
                    ) {
                        let res = if let Some(ref custom) = chosen.custom_cmd {
                            if fs_ops::launch_command_with_path(custom, path) {
                                Ok(())
                            } else {
                                Err(format!("Could not start {custom}"))
                            }
                        } else {
                            openwith::launch_desktop_app(&chosen.app, std::slice::from_ref(&path.to_path_buf()))
                        };
                        match res {
                            Ok(()) => {
                                fs_ops::record_recent_file(path);
                                if chosen.set_as_default {
                                    *status_notice = Some((
                                        format!("Opened with {} (set as default)", chosen.app.name),
                                        Instant::now(),
                                    ));
                                }
                            }
                            Err(e) => *status_notice = Some((e, Instant::now())),
                        }
                    }
                }
                dialogs_ui::ExeInstallerChoice::Cancel => {}
            }
        }
        fs_ops::FileOpenKind::Normal => {
            if fs_ops::is_untrusted_desktop_file(path) {
                let ok = dialogs::show_confirm_dialog(
                    conn,
                    screen_num,
                    win,
                    text,
                    scale,
                    pal.light,
                    &ConfirmOpts {
                        title: "Untrusted Application Launcher",
                        heading: &format!("Launch '{name}'?"),
                        body: "This .desktop launcher is outside trusted application folders or not marked executable. Only run launchers from sources you trust.",
                        confirm_label: "Launch Anyway",
                        cancel_label: "Cancel",
                        danger: true,
                    },
                    repaint_host,
                );
                if ok {
                    let _ = fs_ops::allow_appimage(path);
                    fs_ops::record_recent_file(path);
                    open_file_default(path);
                }
            } else {
                fs_ops::record_recent_file(path);
                open_file_default(path);
            }
        }
    }
}

fn save_surface_png(surf: &ShmSurface, path: &Path) -> Result<(), String> {
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    surf.save_png(path)
}

// ---------------------------------------------------------------------------
// Properties & Up-Navigation Resolvers (100% deterministic & unit-testable)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedPropsTarget {
    SystemProps,
    Drive(DriveInfo),
    Paths(Vec<PathBuf>),
    ArchiveSelected,
    None,
}

/// Resolve whether `Properties` opens Drive Properties, File/Folder Properties,
/// System Properties, or Archive Entry Properties.
///
/// Rules (1:1 with Python `explorer.py`):
/// - Drive Properties ONLY opens for an exact drive mount root (`drive_at`, NEVER `drive_for`)
///   or a selected drive tile on This PC.
/// - Any subfolder or file inside a drive (e.g. `/mnt/DataDrive/Screenshots`) ALWAYS opens
///   Folder/File Properties (`ResolvedPropsTarget::Paths`), NEVER Drive Properties!
pub fn resolve_properties_target(
    loc: &Location,
    selected_paths: &[PathBuf],
    explicit_ctx_paths: Option<&[PathBuf]>,
    selected_drive_key: Option<&str>,
    local_drives: &[DriveInfo],
    net_drives: &[DriveInfo],
) -> ResolvedPropsTarget {
    if matches!(loc, Location::Archive { .. }) {
        if !selected_paths.is_empty() {
            return ResolvedPropsTarget::ArchiveSelected;
        }
        if let Location::Archive { archive_path, .. } = loc {
            return ResolvedPropsTarget::Paths(vec![archive_path.clone()]);
        }
    }

    // Explicit right-clicked item(s) take absolute priority and NEVER fall back to current dir/drive!
    if let Some(ctx_ps) = explicit_ctx_paths {
        if !ctx_ps.is_empty() {
            if ctx_ps.len() == 1 {
                if let Some(drv) = fs_ops::drive_at(&ctx_ps[0], local_drives, net_drives) {
                    return ResolvedPropsTarget::Drive(drv.clone());
                }
            }
            return ResolvedPropsTarget::Paths(ctx_ps.to_vec());
        }
    }

    if *loc == Location::ThisPc {
        if let Some(dkey) = selected_drive_key {
            if let Some(drv) = local_drives
                .iter()
                .chain(net_drives.iter())
                .find(|d| d.key == dkey)
            {
                return ResolvedPropsTarget::Drive(drv.clone());
            }
        }
        return ResolvedPropsTarget::SystemProps;
    }

    if !selected_paths.is_empty() {
        if selected_paths.len() == 1 {
            if let Some(drv) = fs_ops::drive_at(&selected_paths[0], local_drives, net_drives) {
                return ResolvedPropsTarget::Drive(drv.clone());
            }
        }
        return ResolvedPropsTarget::Paths(selected_paths.to_vec());
    }

    // Empty-space background Properties in a directory: Drive Properties ONLY if literally at a drive root
    if let Location::Dir(d) = loc {
        if let Some(drv) = fs_ops::drive_at(d, local_drives, net_drives) {
            return ResolvedPropsTarget::Drive(drv.clone());
        }
        return ResolvedPropsTarget::Paths(vec![d.clone()]);
    }

    ResolvedPropsTarget::None
}

/// Resolve `Up` / `Alt+Up` navigation across directories and nested archive folders.
/// Returns `(next_location, path_to_select_after_ascending)`.
pub fn resolve_up_for_location(
    loc: &Location,
    local_drives: &[DriveInfo],
    net_drives: &[DriveInfo],
) -> (Option<Location>, Option<PathBuf>) {
    match loc {
        Location::ThisPc => (None, None),
        Location::Dir(p) => match fs_ops::resolve_up_target(p, local_drives, net_drives) {
            Some(par) => (Some(Location::Dir(par)), Some(p.clone())),
            None => (Some(Location::ThisPc), None),
        },
        Location::Archive { archive_path, inner_dir } => {
            let norm = archive_fs::normalize_inner_dir(inner_dir);
            if norm.is_empty() {
                let entry = match archive_fs::nested_origin(archive_path) {
                    Some((outer, member)) => outer.join(member),
                    None => archive_path.clone(),
                };
                (Some(render::archive_parent(archive_path)), Some(entry))
            } else {
                let parent_inner = match norm.rsplit_once('/') {
                    Some((lhs, _)) => lhs.to_string(),
                    None => String::new(),
                };
                (
                    Some(Location::Archive {
                        archive_path: archive_path.clone(),
                        inner_dir: parent_inner,
                    }),
                    Some(archive_path.join(&norm)),
                )
            }
        }
        Location::Search { scope, .. } => (
            Some(scope.clone().map(Location::Dir).unwrap_or(Location::ThisPc)),
            None,
        ),
        _ => (Some(Location::ThisPc), None),
    }
}

// ---------------------------------------------------------------------------
// Inside an archive
// ---------------------------------------------------------------------------

const ARCHIVE_READ_ONLY: &str = "Archives are read-only here: extract the items first";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveAction {
    /// Works in an archive as it does in a folder.
    AsIs,
    Instead(&'static str),
    /// Would change the archive, or needs a real file.
    ReadOnly,
}

fn archive_action(id: &str) -> ArchiveAction {
    match id {
        "copy" => ArchiveAction::Instead("arc_copy"),
        "copy_to_choose" => ArchiveAction::Instead("arc_extract_sel"),
        "extract_all" | "extract_here" | "extract_folder" => ArchiveAction::Instead("arc_extract_all"),
        "dual_copy" => ArchiveAction::Instead("arc_dual_copy"),
        "cut" | "trash" | "perm_delete" | "rename" | "paste" | "paste_into" | "paste_shortcut" | "new_folder"
        | "new_text" | "duplicate" | "dual_move" | "move_to_choose" | "zip_sel" | "targz_sel" | "7z_sel"
        | "create_shortcut" | "shortcut_desktop" | "create_link_in" | "resolve_convert" | "convert_image"
        | "set_wallpaper" | "edit_file" | "open_with_choose" | "open_terminal_sel" | "run_in_terminal"
        | "make_executable" | "allow_run" | "pin_current" | "pin_selected" | "share_folder" | "checksums"
        | "send_to_start" | "send_to_phone" | "play_media_playlist" | "iso_mount" | "iso_write_usb"
        | "quick_look" => ArchiveAction::ReadOnly,
        _ => ArchiveAction::AsIs,
    }
}

/// Programs are not started from a preview copy; the user extracts them knowingly.
fn archive_open_refusal(name: &str) -> Option<String> {
    matches!(fs_ops::ext_of(name).as_str(), "desktop" | "appimage")
        .then(|| format!("Extract '{name}' first to run it"))
}

/// Members behind the selected rows.
fn selected_members(tab: &ExplorerTab) -> Vec<String> {
    tab.selected_entries().into_iter().filter_map(|e| e.archive_member.clone()).collect()
}

fn archive_job_note(done: &archive_fs::Extracted, what: &str) -> String {
    let items = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    let mut note = format!("{what} ({})", items(done.files, "file"));
    if done.skipped > 0 {
        note.push_str(&format!(", {} left out", items(done.skipped, "symbolic link")));
    }
    note
}

/// Start a job; the progress window appears only when it takes a while.
#[allow(clippy::too_many_arguments)]
fn run_archive_job(
    task: ArchiveTask,
    archive: PathBuf,
    members: Vec<String>,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    active_jobs: &mut Vec<Arc<FileJobHandle>>,
    repaint_host: &mut dyn FnMut(),
) -> ArchiveJob {
    let job = ArchiveJob::start(task, archive, members);
    if !job.wait_briefly(Duration::from_millis(120)) {
        dialogs_ui::show_copy_progress_dialog(conn, screen_num, win, text, pal, scale, &job.handle, repaint_host);
    }
    active_jobs.push(job.handle.clone());
    job
}

// ---------------------------------------------------------------------------
// Menu Builders (1:1 parity with `explorer.py`)
// ---------------------------------------------------------------------------

#[cfg(test)]
fn build_menubar_items(
    tab_name: &str,
    tab: &ExplorerTab,
    cfg: &ExplorerConfig,
    has_clip: bool,
    undo: &UndoStack,
    tabs_len: usize,
) -> Vec<MenuItem> {
    build_menubar_items_ext(tab_name, tab, cfg, has_clip, undo, tabs_len, false)
}

#[allow(clippy::too_many_arguments)]
fn build_menubar_items_ext(
    tab_name: &str,
    tab: &ExplorerTab,
    cfg: &ExplorerConfig,
    has_clip: bool,
    undo: &UndoStack,
    tabs_len: usize,
    dual_pane: bool,
) -> Vec<MenuItem> {
    let in_dir = tab.loc.as_dir().is_some();
    let in_real_items = in_dir || matches!(tab.loc, Location::Search { .. } | Location::Recent);
    let in_archive = tab.loc.as_archive().is_some();
    let sel = tab.selected_entries();
    let has_sel = !sel.is_empty();
    let has_archive = sel.iter().any(|e| e.is_archive);
    match tab_name {
        "File" => vec![
            MenuItem::action("new_tab", "Open new tab").with_shortcut("Ctrl+T"),
            MenuItem::action("new_window", "Open new window").with_shortcut("Ctrl+N"),
            MenuItem::action("close_tab", "Close tab")
                .with_shortcut("Ctrl+W")
                .with_enabled(tabs_len > 1),
            MenuItem::action("open_terminal", "Open terminal here")
                .with_icon("utilities-terminal")
                .with_enabled(in_dir),
            MenuItem::Separator,
            MenuItem::action("toggle_hidden", "Hidden items")
                .with_mark(if cfg.show_hidden { MenuMark::Check } else { MenuMark::None })
                .with_shortcut("Ctrl+H"),
            MenuItem::action("toggle_ext", "File name extensions")
                .with_mark(if cfg.show_ext { MenuMark::Check } else { MenuMark::None }),
            MenuItem::Separator,
            MenuItem::action("quit_win", "Close").with_shortcut("Alt+F4"),
        ],
        "Computer" => vec![
            MenuItem::action("props", "Properties").with_shortcut("Alt+Enter"),
            MenuItem::Separator,
            MenuItem::action("map_network_drive", "Map network drive..."),
            MenuItem::action("disconnect_network_drive", "Disconnect network drive...")
                .with_enabled(!cfg.mapped.is_empty()),
            MenuItem::Separator,
            MenuItem::action("open_settings", "Open Settings"),
            MenuItem::action("system_props", "System properties"),
            MenuItem::Separator,
            MenuItem::action("refresh", "Refresh").with_shortcut("F5"),
        ],
        "Home" => {
            let undo_lbl = undo
                .done
                .last()
                .map(|a| format!("Undo {}", a.label()))
                .unwrap_or_else(|| "Undo".into());
            let redo_lbl = undo
                .undone
                .last()
                .map(|a| format!("Redo {}", a.label()))
                .unwrap_or_else(|| "Redo".into());
            vec![
                MenuItem::action("pin_current", "Pin to Quick access").with_enabled(in_dir),
                MenuItem::Separator,
                MenuItem::action("undo", undo_lbl)
                    .with_shortcut("Ctrl+Z")
                    .with_enabled(!undo.done.is_empty()),
                MenuItem::action("redo", redo_lbl)
                    .with_shortcut("Ctrl+Y")
                    .with_enabled(!undo.undone.is_empty()),
                MenuItem::Separator,
                MenuItem::action("copy", "Copy").with_shortcut("Ctrl+C").with_enabled(has_sel),
                MenuItem::action("paste", "Paste")
                    .with_shortcut("Ctrl+V")
                    .with_enabled(in_dir && has_clip),
                MenuItem::action("cut", "Cut")
                    .with_shortcut("Ctrl+X")
                    .with_enabled(has_sel && in_real_items),
                MenuItem::action("copy_path", "Copy path").with_shortcut("Ctrl+Shift+C"),
                MenuItem::Separator,
                MenuItem::action("trash", "Delete")
                    .with_shortcut("Del")
                    .with_enabled(has_sel && !in_archive),
                MenuItem::action("perm_delete", "Permanently delete")
                    .with_shortcut("Shift+Del")
                    .with_danger()
                    .with_enabled(has_sel && !in_archive),
                MenuItem::action("toggle_confirm_trash", "Show recycle confirmation")
                    .with_mark(if cfg.confirm_trash { MenuMark::Check } else { MenuMark::None }),
                MenuItem::action("rename", if sel.len() > 1 { "Batch rename..." } else { "Rename" })
                    .with_shortcut("F2")
                    .with_enabled(has_sel && in_real_items),
                MenuItem::Separator,
                MenuItem::action("new_folder", "New folder")
                    .with_shortcut("Ctrl+Shift+N")
                    .with_enabled(in_dir),
                MenuItem::action("new_text", "New text document").with_enabled(in_dir),
                MenuItem::Separator,
                MenuItem::action("props", "Properties").with_shortcut("Alt+Enter"),
                MenuItem::action("select_all", "Select all").with_shortcut("Ctrl+A"),
                MenuItem::action("select_none", "Select none"),
                MenuItem::action("invert_sel", "Invert selection"),
            ]
        }
        "Share" => vec![
            MenuItem::action("zip_sel", "Zip").with_enabled(has_sel && in_real_items),
            MenuItem::action("targz_sel", "tar.gz archive").with_enabled(has_sel && in_real_items),
            MenuItem::action("7z_sel", "7z archive").with_enabled(has_sel && in_real_items),
            MenuItem::Separator,
            MenuItem::action("extract_here", "Extract here").with_enabled(has_archive && in_real_items),
            MenuItem::action("extract_folder", "Extract to folder").with_enabled(has_archive && in_real_items),
            MenuItem::Separator,
            MenuItem::action("copy_path", "Copy path"),
        ],
        "View" => {
            let v_mark = |m: ViewMode| {
                if tab.view == m {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }
            };
            let s_mark = |s: SortBy| {
                if tab.sort == s {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }
            };
            let in_pc = tab.loc == Location::ThisPc;
            vec![
                MenuItem::action("toggle_nav", "Navigation pane")
                    .with_mark(if cfg.nav_visible { MenuMark::Check } else { MenuMark::None }),
                MenuItem::action("toggle_details_pane", "Details pane")
                    .with_mark(if cfg.details_pane { MenuMark::Check } else { MenuMark::None })
                    .with_shortcut("Alt+P"),
                MenuItem::action("toggle_dual_pane", "Dual pane")
                    .with_mark(if dual_pane { MenuMark::Check } else { MenuMark::None })
                    .with_shortcut("F3"),
                MenuItem::Separator,
                MenuItem::action("view:xlarge", "Extra large icons")
                    .with_mark(v_mark(ViewMode::ExtraLargeIcons))
                    .with_shortcut("Ctrl+Shift+1")
                    .with_enabled(!in_pc),
                MenuItem::action("view:large", "Large icons")
                    .with_mark(v_mark(ViewMode::LargeIcons))
                    .with_shortcut("Ctrl+Shift+2")
                    .with_enabled(!in_pc),
                MenuItem::action("view:medium", "Medium icons")
                    .with_mark(v_mark(ViewMode::MediumIcons))
                    .with_shortcut("Ctrl+Shift+3")
                    .with_enabled(!in_pc),
                MenuItem::action("view:small", "Small icons")
                    .with_mark(v_mark(ViewMode::SmallIcons))
                    .with_shortcut("Ctrl+Shift+4")
                    .with_enabled(!in_pc),
                MenuItem::action("view:list", "List")
                    .with_mark(v_mark(ViewMode::List))
                    .with_shortcut("Ctrl+Shift+5")
                    .with_enabled(!in_pc),
                MenuItem::action("view:details", "Details")
                    .with_mark(v_mark(ViewMode::Details))
                    .with_shortcut("Ctrl+Shift+6")
                    .with_enabled(!in_pc),
                MenuItem::action("view:tiles", "Tiles")
                    .with_mark(v_mark(ViewMode::Tiles))
                    .with_enabled(!in_pc),
                MenuItem::Separator,
                MenuItem::submenu(
                    "Sort by",
                    vec![
                        MenuItem::action("sort:name", "Name").with_mark(s_mark(SortBy::Name)),
                        MenuItem::action("sort:date", "Date modified").with_mark(s_mark(SortBy::Date)),
                        MenuItem::action("sort:type", "Type").with_mark(s_mark(SortBy::Type)),
                        MenuItem::action("sort:size", "Size").with_mark(s_mark(SortBy::Size)),
                        MenuItem::Separator,
                        MenuItem::action("sort:asc", "Ascending")
                            .with_mark(if !tab.sort_desc { MenuMark::Radio } else { MenuMark::None }),
                        MenuItem::action("sort:desc", "Descending")
                            .with_mark(if tab.sort_desc { MenuMark::Radio } else { MenuMark::None }),
                        MenuItem::Separator,
                        MenuItem::action("toggle_folders_first", "Folders first")
                            .with_mark(if cfg.folders_first { MenuMark::Check } else { MenuMark::None }),
                    ],
                ),
                MenuItem::Separator,
                MenuItem::action("toggle_ext", "File name extensions")
                    .with_mark(if cfg.show_ext { MenuMark::Check } else { MenuMark::None }),
                MenuItem::action("toggle_hidden", "Hidden items")
                    .with_mark(if cfg.show_hidden { MenuMark::Check } else { MenuMark::None })
                    .with_shortcut("Ctrl+H"),
                MenuItem::action("toggle_folder_previews", "Folder previews")
                    .with_mark(if cfg.folder_previews { MenuMark::Check } else { MenuMark::None }),
                MenuItem::Separator,
                MenuItem::action("open_options", "Options..."),
                MenuItem::action("refresh", "Refresh").with_shortcut("F5"),
            ]
        }
        _ => Vec::new(),
    }
}

fn build_this_pc_bg_menu(cfg: &ExplorerConfig) -> Vec<MenuItem> {
    vec![
        MenuItem::action("refresh", "Refresh").with_shortcut("F5"),
        MenuItem::Separator,
        MenuItem::action("map_network_drive", "Map network drive..."),
        MenuItem::action("disconnect_network_drive", "Disconnect network drive...")
            .with_enabled(!cfg.mapped.is_empty()),
        MenuItem::Separator,
        MenuItem::action("open_settings", "Open Settings"),
        MenuItem::action("system_props", "Properties").with_shortcut("Alt+Enter"),
    ]
}

fn build_file_context_menu(
    tab: &ExplorerTab,
    cfg: &ExplorerConfig,
    has_clip: bool,
    undo: &UndoStack,
) -> Vec<MenuItem> {
    build_file_context_menu_with_drives(tab, cfg, has_clip, undo, &[], false)
}

/// Keep a menu of `w` x `h` opened at `(x, y)` inside the work area, so it never covers the
/// taskbar. A menu larger than the work area starts at its top left corner.
fn place_menu(wa: Rect, x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
    (
        x.min(wa.x + wa.width - w).max(wa.x),
        y.min(wa.y + wa.height - h).max(wa.y),
    )
}

fn build_file_context_menu_raw(
    tab: &ExplorerTab,
    cfg: &ExplorerConfig,
    has_clip: bool,
    undo: &UndoStack,
    local_drives: &[DriveInfo],
) -> (Option<&'static str>, Vec<MenuItem>) {
    if tab.loc == Location::ThisPc {
        return (None, build_this_pc_bg_menu(cfg));
    }
    let sel = tab.selected_entries();

    // Inside an archive (`Location::Archive`): read-only browse & extract context menu
    if matches!(tab.loc, Location::Archive { .. }) {
        if sel.is_empty() {
            return (
                None,
                vec![
                    MenuItem::action("arc_extract_all", "Extract all here..."),
                    MenuItem::Separator,
                    MenuItem::action("refresh", "Refresh").with_shortcut("F5"),
                ],
            );
        }
        let mut items = Vec::new();
        if sel.len() == 1 {
            items.push(MenuItem::action("open", "Open").with_shortcut("Enter"));
        }
        items.push(MenuItem::action("arc_extract_sel", "Extract selected..."));
        items.push(MenuItem::action("arc_extract_all", "Extract all here..."));
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("arc_copy", "Copy").with_shortcut("Ctrl+C").with_icon("edit-copy"));
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("props", "Properties").with_shortcut("Alt+Enter").with_icon("document-properties"));
        return (None, items);
    }

    if tab.loc == Location::Trash {
        if sel.is_empty() {
            return (
                None,
                vec![
                    MenuItem::action("refresh", "Refresh").with_shortcut("F5"),
                    MenuItem::Separator,
                    MenuItem::action("trash_restore_all", "Restore all items")
                        .with_enabled(!tab.entries.is_empty()),
                    MenuItem::action("trash_empty", "Empty Recycle Bin")
                        .with_danger()
                        .with_enabled(!tab.entries.is_empty()),
                    MenuItem::Separator,
                    MenuItem::action("trash_props", "Properties").with_icon("document-properties"),
                ],
            );
        }
        return (
            None,
            vec![
                MenuItem::action("trash_restore", "Restore"),
                MenuItem::action("perm_delete", "Delete permanently")
                    .with_shortcut("Del")
                    .with_danger(),
                MenuItem::Separator,
                MenuItem::action("props", "Properties").with_shortcut("Alt+Enter"),
            ],
        );
    }

    if sel.is_empty() {
        let cur_dir = tab.loc.as_dir();
        let is_pinned = cur_dir.is_some_and(|d| cfg.pins.contains(d));
        let undo_lbl = undo
            .done
            .last()
            .map(|a| format!("Undo {}", a.label()))
            .unwrap_or_else(|| "Undo".into());
        let redo_lbl = undo
            .undone
            .last()
            .map(|a| format!("Redo {}", a.label()))
            .unwrap_or_else(|| "Redo".into());

        let mut bg = vec![
            MenuItem::submenu(
                "View",
                vec![
                    MenuItem::action("view:xlarge", "Extra large icons")
                        .with_mark(if tab.view == ViewMode::ExtraLargeIcons { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("view:large", "Large icons")
                        .with_mark(if tab.view == ViewMode::LargeIcons { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("view:medium", "Medium icons")
                        .with_mark(if tab.view == ViewMode::MediumIcons { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("view:small", "Small icons")
                        .with_mark(if tab.view == ViewMode::SmallIcons { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("view:list", "List")
                        .with_mark(if tab.view == ViewMode::List { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("view:details", "Details")
                        .with_mark(if tab.view == ViewMode::Details { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("view:tiles", "Tiles")
                        .with_mark(if tab.view == ViewMode::Tiles { MenuMark::Radio } else { MenuMark::None }),
                ],
            ),
            MenuItem::submenu(
                "Sort by",
                vec![
                    MenuItem::action("sort:name", "Name")
                        .with_mark(if tab.sort == SortBy::Name { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("sort:date", "Date modified")
                        .with_mark(if tab.sort == SortBy::Date { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("sort:type", "Type")
                        .with_mark(if tab.sort == SortBy::Type { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("sort:size", "Size")
                        .with_mark(if tab.sort == SortBy::Size { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::Separator,
                    MenuItem::action("sort:asc", "Ascending")
                        .with_mark(if !tab.sort_desc { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("sort:desc", "Descending")
                        .with_mark(if tab.sort_desc { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::Separator,
                    MenuItem::action("toggle_folders_first", "Folders first")
                        .with_mark(if cfg.folders_first { MenuMark::Check } else { MenuMark::None }),
                ],
            ),
            MenuItem::action("refresh", "Refresh").with_shortcut("F5"),
            MenuItem::Separator,
            MenuItem::action("undo", undo_lbl)
                .with_shortcut("Ctrl+Z")
                .with_enabled(!undo.done.is_empty()),
            MenuItem::action("redo", redo_lbl)
                .with_shortcut("Ctrl+Y")
                .with_enabled(!undo.undone.is_empty()),
        ];
        if cur_dir.is_some() {
            bg.push(MenuItem::Separator);
            if is_pinned {
                bg.push(MenuItem::action("unpin_current", "Unpin from Quick access"));
            } else {
                bg.push(MenuItem::action("pin_current", "Pin to Quick access"));
            }
            bg.push(MenuItem::Separator);
            bg.push(MenuItem::action("paste", "Paste").with_shortcut("Ctrl+V").with_enabled(has_clip));
            bg.push(MenuItem::action("paste_shortcut", "Paste shortcut").with_enabled(has_clip));
            bg.push(MenuItem::action("open_terminal", "Open Terminal here").with_icon("utilities-terminal"));
            bg.push(MenuItem::Separator);
            bg.push(MenuItem::submenu(
                "New",
                vec![
                    MenuItem::action("new_folder", "Folder").with_shortcut("Ctrl+Shift+N"),
                    MenuItem::Separator,
                    MenuItem::action("new_text", "Text Document"),
                ],
            ));
            bg.push(MenuItem::Separator);
            bg.push(MenuItem::action("edit_menu:background", menu_order::TOOL_EDIT));
            bg.push(MenuItem::action("arrange_menu:background", menu_order::TOOL_ARRANGE));
            bg.push(MenuItem::Separator);
            bg.push(MenuItem::action("props", "Properties").with_shortcut("Alt+Enter").with_icon("document-properties"));
        } else if tab.loc == Location::Recent {
            bg.push(MenuItem::Separator);
            bg.push(
                MenuItem::action("clear_recent", "Clear recent files")
                    .with_enabled(!tab.entries.is_empty()),
            );
        }
        return (Some("background"), bg);
    }

    let first = sel[0];
    let single = sel.len() == 1;
    let mut items = vec![MenuItem::action("open", "Open").with_shortcut("Enter")];
    if matches!(tab.loc, Location::Search { .. } | Location::Recent) {
        items.push(MenuItem::action("open_file_location", "Open file location"));
    }
    if first.is_dir {
        items.push(MenuItem::action("open_new_tab", "Open in new tab"));
        items.push(MenuItem::action("open_new_window", "Open in new window"));
        let all_pinned = sel.iter().filter(|e| e.is_dir).all(|e| cfg.pins.contains(&e.path));
        if all_pinned {
            items.push(MenuItem::action("unpin_selected", "Unpin from Quick access"));
        } else {
            items.push(MenuItem::action("pin_selected", "Pin to Quick access"));
        }
        if single {
            items.push(MenuItem::action("open_terminal_sel", "Open Terminal here").with_icon("utilities-terminal"));
            if !first.is_symlink {
                items.push(MenuItem::action("share_folder", "Give access to / Share"));
            }
        }
    } else if single {
        if first.is_image {
            items.push(MenuItem::action("edit_file", "Edit"));
            items.push(MenuItem::action("convert_image", "Convert / Resize image..."));
            items.push(MenuItem::action("set_wallpaper", "Set as desktop background"));
        } else if fs_ops::is_text_like(&first.path) {
            items.push(MenuItem::action("edit_file", "Edit with Notepad"));
        }
        let ow_apps = fs_ops::discover_open_with_apps(&first.path);
        let mut ow_items: Vec<MenuItem> = ow_apps
            .into_iter()
            .map(|(lbl, cmd)| MenuItem::action(format!("open_with:{cmd}"), lbl))
            .collect();
        ow_items.push(MenuItem::Separator);
        ow_items.push(MenuItem::action("open_with_choose", "Choose another app..."));
        items.push(MenuItem::submenu("Open with", ow_items));
        items.push(
            MenuItem::action("quick_look", "Quick Look")
                .with_shortcut("Ctrl+Space")
                .with_icon("view-preview"),
        );
    }

    if single && first.is_appimage {
        items.push(MenuItem::action("allow_run", "Allow & Run AppImage").with_icon("nfua-install"));
    }
    if fs_ops::resolve_menu_enabled(&cfg.resolve_convert_menu) && sel.iter().all(|e| e.is_video) {
        items.push(MenuItem::action("resolve_convert", "Convert for DaVinci Resolve..."));
    }

    // Play media playlist (for audio/video files or a single local folder containing media)
    let has_media_sel = sel.iter().any(|e| !e.is_dir && fs_ops::is_media_file(&e.path))
        || (single && first.is_dir && fs_ops::folder_has_media(&first.path));
    if has_media_sel {
        items.push(MenuItem::action("play_media_playlist", "Play media playlist").with_icon("media-playback-start"));
    }

    // Archive extraction actions (matching Python explorer.py 1:1)
    if sel.iter().any(|e| e.is_archive) {
        items.push(MenuItem::action("extract_all", "Extract All..."));
        items.push(MenuItem::action("extract_here", "Extract here"));
        let stem = if single {
            format!("Extract to \"{}/\"", fs_ops::archive_stem(&first.name))
        } else {
            "Extract each to its own folder".to_string()
        };
        items.push(MenuItem::action("extract_folder", stem));
    }

    // Disk image (.iso / .img): Mount / Unmount & Write to USB...
    if single && !first.is_dir && fs_ops::is_disk_image_name(&first.name) {
        if fs_ops::image_loop_devices(&first.path).is_empty() {
            items.push(MenuItem::action("iso_mount", "Mount").with_icon("media-optical"));
        } else {
            items.push(MenuItem::action("iso_unmount", "Unmount").with_icon("media-optical"));
        }
        items.push(MenuItem::action("iso_write_usb", "Write to USB...").with_icon("drive-removable-media"));
    }

    // Actions ▸ submenu (Open Terminal here, Checksums, Compress, Run executable)
    let mut act_sub = vec![
        MenuItem::action(
            if single && first.is_dir { "open_terminal_sel" } else { "open_terminal" },
            "Open Terminal here",
        )
        .with_icon("utilities-terminal"),
    ];
    if single && !first.is_dir {
        act_sub.push(MenuItem::action("checksums", "Checksums (SHA-256 / MD5)..."));
    }
    act_sub.push(MenuItem::Separator);
    act_sub.push(MenuItem::action("zip_sel", "Compress to ZIP"));
    act_sub.push(MenuItem::action("targz_sel", "Compress to tar.gz"));
    act_sub.push(MenuItem::action("7z_sel", "Compress to 7z"));
    if single && !first.is_dir && fs_ops::is_shell_or_exec(&first.path) {
        act_sub.push(MenuItem::Separator);
        act_sub.push(MenuItem::action("run_in_terminal", "Run in Terminal"));
        if !fs_ops::is_executable(&first.path) {
            act_sub.push(MenuItem::action("make_executable", "Make executable"));
        }
    }
    items.push(MenuItem::submenu("Actions", act_sub));

    items.push(MenuItem::Separator);

    // Send to ▸ submenu (Desktop shortcut, Documents, Downloads, Compressed ZIP, mounted USB drives)
    let home = paths::home_dir();
    let mut send_sub = vec![
        MenuItem::action("shortcut_desktop", "Desktop (create shortcut)"),
        MenuItem::action("send_to_start", "Start menu (pin)"),
        MenuItem::action(
            format!("copy_to_dir:{}", home.join("Documents").display()),
            "Documents",
        ),
        MenuItem::action(
            format!("copy_to_dir:{}", home.join("Downloads").display()),
            "Downloads",
        ),
        MenuItem::action("zip_sel", "Compressed (zipped) folder"),
    ];
    if sel.iter().any(|e| !e.is_dir) && fs_ops::phonelink_available() {
        send_sub.push(MenuItem::action("send_to_phone", "Phone"));
    }
    let removables = fs_ops::list_removable_send_targets(local_drives);
    if !removables.is_empty() {
        send_sub.push(MenuItem::Separator);
        for (lbl, mp) in removables {
            send_sub.push(
                MenuItem::action(format!("copy_to_dir:{}", mp.display()), lbl)
                    .with_icon("drive-removable-media"),
            );
        }
    }
    items.push(MenuItem::submenu("Send to", send_sub));

    // Rating ▸ submenu (Clear rating, ★ .. ★★★★★ persisted via user.nfua.rating xattr / sidecar)
    let cur_rating = if single { fs_ops::get_rating(&first.path) } else { 0 };
    let mut rate_sub = vec![MenuItem::action("rate:0", "Clear rating").with_mark(if single && cur_rating == 0 {
        MenuMark::Radio
    } else {
        MenuMark::None
    })];
    for stars in 1u8..=5 {
        let lbl = "★".repeat(stars as usize);
        rate_sub.push(
            MenuItem::action(format!("rate:{stars}"), lbl).with_mark(if single && cur_rating == stars {
                MenuMark::Radio
            } else {
                MenuMark::None
            }),
        );
    }
    items.push(MenuItem::submenu("Rating", rate_sub));

    items.push(MenuItem::Separator);

    // Clipboard + Copy to / Move to
    items.push(MenuItem::action("cut", "Cut").with_shortcut("Ctrl+X").with_icon("edit-cut"));
    items.push(MenuItem::action("copy", "Copy").with_shortcut("Ctrl+C").with_icon("edit-copy"));
    if single && first.is_dir {
        items.push(MenuItem::action("paste_into", "Paste").with_shortcut("Ctrl+V").with_enabled(has_clip));
    }
    let cm_targets = fs_ops::list_copy_move_targets();
    let mut copy_to_sub: Vec<MenuItem> = cm_targets
        .iter()
        .map(|(lbl, p)| MenuItem::action(format!("copy_to_dir:{}", p.display()), lbl.clone()))
        .collect();
    copy_to_sub.push(MenuItem::Separator);
    copy_to_sub.push(MenuItem::action("copy_to_choose", "Choose folder..."));
    items.push(MenuItem::submenu("Copy to", copy_to_sub));

    let mut move_to_sub: Vec<MenuItem> = cm_targets
        .iter()
        .map(|(lbl, p)| MenuItem::action(format!("move_to_dir:{}", p.display()), lbl.clone()))
        .collect();
    move_to_sub.push(MenuItem::Separator);
    move_to_sub.push(MenuItem::action("move_to_choose", "Choose folder..."));
    items.push(MenuItem::submenu("Move to", move_to_sub));

    items.push(MenuItem::Separator);

    // Duplicate, Link, Shortcut, Delete, Rename, Edit/Arrange menu
    items.push(MenuItem::action("duplicate", "Duplicate").with_shortcut("Ctrl+D"));
    items.push(MenuItem::action("create_link_in", "Create link in..."));
    items.push(MenuItem::action("create_shortcut", "Create shortcut"));
    items.push(
        MenuItem::action("trash", "Delete")
            .with_shortcut("Del")
            .with_icon("user-trash")
            .with_danger(),
    );
    items.push(
        MenuItem::action("rename", if single { "Rename" } else { "Batch rename..." })
            .with_shortcut("F2")
            .with_icon("edit-rename"),
    );
    items.push(MenuItem::action("edit_menu:items", menu_order::TOOL_EDIT));
    items.push(MenuItem::action("arrange_menu:items", menu_order::TOOL_ARRANGE));

    items.push(MenuItem::Separator);
    items.push(MenuItem::action("copy_path", "Copy as path").with_shortcut("Ctrl+Shift+C"));
    items.push(
        MenuItem::action("props", "Properties")
            .with_shortcut("Alt+Enter")
            .with_icon("document-properties"),
    );
    (Some("items"), items)
}

fn build_file_context_menu_with_drives(
    tab: &ExplorerTab,
    cfg: &ExplorerConfig,
    has_clip: bool,
    undo: &UndoStack,
    local_drives: &[DriveInfo],
    show_tools: bool,
) -> Vec<MenuItem> {
    let (surface, raw) = build_file_context_menu_raw(tab, cfg, has_clip, undo, local_drives);
    if let Some(kind) = surface {
        menu_order::apply_menu_order(
            raw,
            cfg.menu_custom.order_for(kind),
            cfg.menu_custom.hidden_for(kind),
            show_tools,
        )
    } else {
        raw
    }
}

fn build_drive_context_menu_raw(d: &DriveInfo, cfg: &ExplorerConfig, has_clip: bool) -> Vec<MenuItem> {
    if d.locked {
        return vec![
            MenuItem::action("unlock_drive", "Unlock Drive...").with_shortcut("Enter"),
            MenuItem::Separator,
            MenuItem::action("drive_props", "Properties").with_shortcut("Alt+Enter"),
        ];
    }
    let mut items = vec![
        MenuItem::action("open_drive", "Open").with_shortcut("Enter"),
        MenuItem::action("open_drive_tab", "Open in new tab"),
        MenuItem::action("open_drive_window", "Open in new window"),
    ];
    if let Some(ref mp) = d.mount_point {
        if cfg.pins.contains(mp) {
            items.push(MenuItem::action("unpin_drive", "Unpin from Quick access"));
        } else {
            items.push(MenuItem::action("pin_drive", "Pin to Quick access"));
        }
        items.push(
            MenuItem::action("open_drive_term", "Open Terminal here")
                .with_icon("utilities-terminal")
                .with_enabled(d.mounted),
        );
    }
    items.push(MenuItem::Separator);
    if d.mapped_target.is_some() {
        items.push(MenuItem::action("disconnect_drive", "Disconnect"));
    } else if !d.network && d.kind != "os" {
        if d.mounted || d.kind == "optical" {
            items.push(MenuItem::action("eject_drive", "Eject"));
        } else {
            items.push(MenuItem::action("open_drive", "Mount"));
        }
    }
    if d.key != "/" && d.kind != "os" {
        items.push(MenuItem::action("change_drive_letter", "Change drive letter..."));
    }
    if d.mapped_target.is_none()
        && !d.network
        && matches!(d.kind.as_str(), "os" | "fixed" | "usb")
        && !d.dev.is_empty()
    {
        items.push(MenuItem::action("open_diskmgmt", "Open in Disk Management"));
    }
    if d.mount_point.is_some() {
        items.push(MenuItem::action("paste_drive", "Paste").with_enabled(has_clip && d.mounted));
        items.push(MenuItem::action("copy_drive_path", "Copy as path"));
    }
    items.push(MenuItem::Separator);
    if d.mapped_target.is_none() && d.mounted && d.mount_point.is_some() && !d.network {
        items.push(MenuItem::action("disk_cleanup", "Disk Cleanup"));
    }
    if d.mapped_target.is_none() && !d.network && d.kind != "os" && !d.dev.is_empty() {
        items.push(MenuItem::action("format_drive", "Format..."));
        if d.kind == "usb" {
            items.push(MenuItem::action("wipe_drive", "Clean and Format...").with_danger());
        }
    }
    items.push(MenuItem::Separator);
    items.push(MenuItem::action("arrange_menu:drive", menu_order::TOOL_ARRANGE));
    items.push(MenuItem::Separator);
    items.push(
        MenuItem::action("drive_props", "Properties")
            .with_shortcut("Alt+Enter")
            .with_icon("document-properties"),
    );
    items
}

fn build_drive_context_menu(d: &DriveInfo, cfg: &ExplorerConfig, has_clip: bool) -> Vec<MenuItem> {
    build_drive_context_menu_opts(d, cfg, has_clip, false)
}

fn build_drive_context_menu_opts(
    d: &DriveInfo,
    cfg: &ExplorerConfig,
    has_clip: bool,
    show_tools: bool,
) -> Vec<MenuItem> {
    let raw = build_drive_context_menu_raw(d, cfg, has_clip);
    menu_order::apply_menu_order(
        raw,
        cfg.menu_custom.order_for("drive"),
        cfg.menu_custom.hidden_for("drive"),
        show_tools,
    )
}

fn build_sidebar_pin_menu(idx: usize, pin: &Path, pins_len: usize, has_clip: bool) -> Vec<MenuItem> {
    let p = pin.display().to_string();
    vec![
        MenuItem::action(format!("goto_pin:{idx}"), "Open").with_shortcut("Enter"),
        MenuItem::action(format!("nav_new_tab:{p}"), "Open in new tab"),
        MenuItem::action(format!("nav_new_win:{p}"), "Open in new window"),
        MenuItem::Separator,
        MenuItem::action(format!("unpin_idx:{idx}"), "Unpin from Quick access"),
        MenuItem::action(format!("move_pin_up:{idx}"), "Move up").with_enabled(idx > 0),
        MenuItem::action(format!("move_pin_down:{idx}"), "Move down").with_enabled(idx + 1 < pins_len),
        MenuItem::action(format!("nav_term:{p}"), "Open Terminal here").with_icon("utilities-terminal"),
        MenuItem::Separator,
        MenuItem::action(format!("nav_paste:{p}"), "Paste").with_enabled(has_clip),
        MenuItem::action(format!("nav_copy_path:{p}"), "Copy as path"),
        MenuItem::Separator,
        MenuItem::action(format!("nav_props:{p}"), "Properties").with_shortcut("Alt+Enter"),
    ]
}

fn build_sidebar_special_menu(kind: &str, cfg: &ExplorerConfig, cur_dir: Option<&PathBuf>) -> Vec<MenuItem> {
    let mut items = vec![
        MenuItem::action(format!("nav_open_special:{kind}"), "Open"),
        MenuItem::action(format!("nav_tab_special:{kind}"), "Open in new tab"),
        MenuItem::action(format!("nav_win_special:{kind}"), "Open in new window"),
    ];
    match kind {
        "qa" => {
            if let Some(cur) = cur_dir {
                items.push(MenuItem::Separator);
                if cfg.pins.contains(cur) {
                    items.push(MenuItem::action("unpin_current", "Unpin current folder"));
                } else {
                    items.push(MenuItem::action("pin_current", "Pin current folder"));
                }
            }
        }
        "pc" => {
            items.push(MenuItem::Separator);
            items.push(MenuItem::action("refresh", "Refresh").with_shortcut("F5"));
            items.push(MenuItem::Separator);
            items.push(MenuItem::action("map_network_drive", "Map network drive..."));
            items.push(
                MenuItem::action("disconnect_network_drive", "Disconnect network drive...")
                    .with_enabled(!cfg.mapped.is_empty()),
            );
            items.push(MenuItem::Separator);
            items.push(MenuItem::action("open_diskmgmt_any", "Open in Disk Management"));
            items.push(MenuItem::action("open_settings", "Open Settings"));
            items.push(MenuItem::action("system_props", "Properties"));
        }
        "trash" => {
            items.push(MenuItem::Separator);
            items.push(MenuItem::action("trash_empty", "Empty Recycle Bin").with_danger());
            items.push(MenuItem::Separator);
            items.push(MenuItem::action("trash_props", "Properties").with_icon("document-properties"));
        }
        _ => {}
    }
    items
}

fn build_column_header_menu(cfg: &ExplorerConfig) -> Vec<MenuItem> {
    vec![
        MenuItem::action("col_noop_name", "Name").with_mark(MenuMark::Check).with_enabled(false),
        MenuItem::action("col_noop_date", "Date modified").with_mark(MenuMark::Check).with_enabled(false),
        MenuItem::action("col_noop_type", "Type").with_mark(MenuMark::Check).with_enabled(false),
        MenuItem::action("col_noop_size", "Size").with_mark(MenuMark::Check).with_enabled(false),
        MenuItem::Separator,
        MenuItem::action("toggle_col_tags", "Tags")
            .with_mark(if cfg.show_col_tags { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("toggle_col_rating", "Rating")
            .with_mark(if cfg.show_col_rating { MenuMark::Check } else { MenuMark::None }),
    ]
}

// ---------------------------------------------------------------------------
// Main Application & Event Loop
// ---------------------------------------------------------------------------

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyJobCli {
    pub kind: JobKind,
    pub dest: PathBuf,
    pub sources: Vec<PathBuf>,
}

/// Parse `nfua-explorer --copy-job <copy|move> <DEST_DIR> <SRC1> [SRC2...]`.
pub fn parse_copy_job_args(args: &[String]) -> Result<Option<CopyJobCli>, String> {
    if args.first().map(String::as_str) != Some("--copy-job") {
        return Ok(None);
    }
    let usage = "usage: nfua-explorer --copy-job <copy|move> <DEST_DIR> <SRC1> [SRC2...]";
    if args.len() < 4 {
        return Err(usage.to_string());
    }
    let kind = match args[1].trim().to_ascii_lowercase().as_str() {
        "copy" => JobKind::Copy,
        "move" => JobKind::Move,
        _ => return Err(usage.to_string()),
    };
    let dest = PathBuf::from(&args[2]);
    let sources: Vec<PathBuf> = args[3..]
        .iter()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if sources.is_empty() {
        return Err(usage.to_string());
    }
    Ok(Some(CopyJobCli { kind, dest, sources }))
}

fn has_cross_folder_conflicts(sources: &[PathBuf], dest: &Path) -> bool {
    let norm_dest = fs_ops::normalize_path(dest);
    for src in sources {
        if src.parent().map(fs_ops::normalize_path).as_deref() == Some(norm_dest.as_path()) {
            continue;
        }
        let nm = src.file_name().and_then(|s| s.to_str()).unwrap_or("item");
        if dest.join(nm).symlink_metadata().is_ok() {
            return true;
        }
    }
    false
}

fn open_copy_job_ui() -> Option<(RustConnection, usize, TextEngine, ExplorerPalette, f32)> {
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mut text = TextEngine::new(None)?;
    text.set_mode(TextMode::from(theme::font_smoothing()));
    let pal = ExplorerPalette::live();
    Some((conn, screen_num, text, pal, scale))
}

/// Execute a standalone `--copy-job` cleanly in its own lightweight process.
/// Honors `fs_ops::fenced_out` and automation/test gates; shows the non-modal
/// Copy Progress Dialog immediately for SMB/network paths or >16 MiB files, or
/// after 80 ms for other transfers.
pub fn run_copy_job_cli(cli: &CopyJobCli, interactive: bool) -> Result<(), Vec<String>> {
    if fs_ops::fenced_out(&cli.dest) {
        return Err(vec!["Destination outside test fence".into()]);
    }
    for src in &cli.sources {
        if fs_ops::fenced_out(src) {
            return Err(vec![format!("Outside test fence: {}", src.display())]);
        }
    }
    if cli.dest.symlink_metadata().is_err() {
        if let Err(e) = fs::create_dir_all(&cli.dest) {
            return Err(vec![format!("Cannot create {}: {e}", cli.dest.display())]);
        }
    } else if !cli.dest.is_dir() {
        return Err(vec![format!("Destination is not a folder: {}", cli.dest.display())]);
    }

    let show_ui = interactive
        && !fs_ops::is_automated_session()
        && env::var("DISPLAY").map(|v| !v.is_empty()).unwrap_or(false);

    // Lazily open X11 only if we actually need conflict prompts, progress UI, or error dialog.
    let mut ui_ctx: Option<(RustConnection, usize, TextEngine, ExplorerPalette, f32)> = None;

    let conflicts = if show_ui && has_cross_folder_conflicts(&cli.sources, &cli.dest) {
        if ui_ctx.is_none() {
            ui_ctx = open_copy_job_ui();
        }
        if let Some((conn, screen_num, text, pal, scale)) = ui_ctx.as_mut() {
            let mut noop = || {};
            match resolve_copy_move_conflicts(
                conn,
                *screen_num,
                0,
                text,
                pal,
                *scale,
                cli.kind,
                &cli.sources,
                &cli.dest,
                &mut noop,
            ) {
                Some(map) => map,
                None => return Ok(()),
            }
        } else {
            HashMap::new()
        }
    } else {
        HashMap::new()
    };

    let immediate_ui = show_ui && fs_ops::should_show_progress_immediately(&cli.sources, &cli.dest);
    let job = fs_ops::start_file_job_with_conflicts(
        cli.kind,
        cli.sources.clone(),
        cli.dest.clone(),
        conflicts,
    );

    if show_ui {
        if !immediate_ui {
            let wait_start = Instant::now();
            while job.active.load(Ordering::SeqCst) && wait_start.elapsed() < Duration::from_millis(80) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if job.active.load(Ordering::SeqCst) {
            if let Some((conn, screen_num, text, pal, scale)) = ui_ctx.as_mut() {
                dialogs_ui::show_standalone_copy_progress_dialog_on(
                    conn,
                    *screen_num,
                    text,
                    pal,
                    *scale,
                    &job,
                );
            } else {
                dialogs_ui::show_standalone_copy_progress_dialog(&job);
            }
        }
    }

    while job.active.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(10));
    }

    let cancelled = job.cancelled.load(Ordering::Relaxed);
    let errs: Vec<String> = job
        .errors
        .lock()
        .map(|e| e.clone())
        .unwrap_or_default()
        .into_iter()
        .filter(|e| !(cancelled && e.ends_with("Cancelled")))
        .collect();

    if !errs.is_empty() {
        if show_ui {
            if ui_ctx.is_none() {
                ui_ctx = open_copy_job_ui();
            }
            if let Some((conn, screen_num, text, pal, scale)) = ui_ctx.as_mut() {
                let mut noop = || {};
                dialogs_ui::show_error_dialog(
                    conn,
                    *screen_num,
                    0,
                    text,
                    pal,
                    *scale,
                    "File Operation Error",
                    "One or more items could not be processed:",
                    &errs,
                    &mut noop,
                );
            }
        }
        return Err(errs);
    }
    Ok(())
}

/// Dialog to open right after start: `--map-drive` / `--disconnect-drive` (used by the Desktop's
/// This PC menu), as the id of the matching menu action.
fn startup_action_for(args: &[String]) -> Option<&'static str> {
    args.iter().find_map(|a| match a.as_str() {
        "--map-drive" => Some("map_network_drive"),
        "--disconnect-drive" => Some("disconnect_network_drive"),
        _ => None,
    })
}

fn __nfua_orig_main() {
    install_signals();
    let args: Vec<String> = env::args().skip(1).collect();
    let sock = socket_path();
    let keys = key_table();

    // 0. Standalone --copy-job subcommand (runs in its own lightweight process before single-instance IPC)
    match parse_copy_job_args(&args) {
        Ok(Some(cli)) => {
            if let Err(errs) = run_copy_job_cli(&cli, true) {
                for e in &errs {
                    eprintln!("nfua-explorer: {e}");
                }
                std::process::exit(1);
            }
            return;
        }
        Err(msg) => {
            eprintln!("nfua-explorer: {msg}");
            std::process::exit(2);
        }
        Ok(None) => {}
    }

    // 1. CLI hook commands (--status, --get, --set, --keys)
    if let Some(first) = args.first() {
        if matches!(first.as_str(), "--status" | "--get" | "--set" | "--keys") {
            let mut stdout = std::io::stdout();
            let mut stderr = std::io::stderr();
            if let Some(code) = cli::run_hooks(
                &args,
                APP,
                &keys,
                Some(&sock),
                &config_path(),
                true,
                || {
                    let mut st = Map::new();
                    st.insert("windows".into(), json!([]));
                    st.insert("jobs".into(), json!([]));
                    st.insert("config".into(), json!(config_path().display().to_string()));
                    st.insert("socket".into(), json!(sock.display().to_string()));
                    st.insert("theme".into(), json!(theme::current_theme().apps_mode.as_str()));
                    st
                },
                || ipc::lock_pid_at(&sock.with_extension("lock")),
                &mut stdout,
                &mut stderr,
            ) {
                std::process::exit(code);
            }
        }
        if first == "--letters" {
            let mut cfg = ExplorerConfig::load();
            let (local, net) = refresh_drives(&mut cfg);
            println!("{}", fs_ops::drive_letter_table_json(&local, &net));
            return;
        }
        if first == "--set-letter" {
            if args.len() < 3 || args.len() > 4 {
                eprintln!("usage: nfua-explorer --set-letter TARGET LETTER|none [--swap]");
                std::process::exit(2);
            }
            let target = &args[1];
            let raw_letter = &args[2];
            let swap = args.get(3).is_some_and(|a| a == "--swap");
            let mut cfg = ExplorerConfig::load();
            let (local, net) = refresh_drives(&mut cfg);
            let all: Vec<DriveInfo> = local.iter().chain(net.iter()).cloned().collect();
            let letter_opt = if raw_letter.trim().eq_ignore_ascii_case("none") || raw_letter.trim() == "-" {
                None
            } else {
                Some(raw_letter.as_str())
            };
            match fs_ops::set_drive_letter(&mut cfg.letters, &all, target, letter_opt, swap) {
                Ok(assigned) => {
                    let (l2, n2) = refresh_drives(&mut cfg);
                    cfg.save_letters(&l2, &n2);
                    println!("{}", json!({ "target": target, "letter": assigned }));
                    return;
                }
                Err(e) => {
                    eprintln!("nfua-explorer: {e}");
                    std::process::exit(1);
                }
            }
        }
        if first == "--options" {
            let tab_arg = args.get(1).map(String::as_str).unwrap_or("general");
            let msg = format!("PROPS:OPTIONS\t{tab_arg}");
            if let ipc::AskResult::Reply(r) = ipc::ask(&sock, &msg, Duration::from_secs(2)) {
                if r.starts_with("OK") {
                    return;
                }
            }
        }
        if matches!(first.as_str(), "--copy" | "--cut" | "--paste" | "--extract" | "--compress") {
            let cmd_name = first[2..].to_ascii_uppercase();
            let joined = args[1..].join("\x1f");
            let msg = format!("PROPS:{cmd_name}\t{joined}");
            match ipc::ask(&sock, &msg, Duration::from_secs(3)) {
                ipc::AskResult::Reply(r) if r.starts_with("OK ") => return,
                ipc::AskResult::Reply(r) => {
                    eprintln!("nfua-explorer: {r}");
                    std::process::exit(1);
                }
                _ => {
                    eprintln!("nfua-explorer: the Explorer is not running");
                    std::process::exit(1);
                }
            }
        }
    }

    let is_quit = args.iter().any(|a| a == "--quit");
    let is_force = args.iter().any(|a| a == "--force");
    let is_daemon = args.iter().any(|a| a == "--daemon" || a == "--background");
    let is_standalone = args.iter().any(|a| a == "--standalone");
    let cli_native_frame = args.iter().any(|a| a == "--native-frame");
    let cli_select = args.iter().any(|a| a == "--select");
    let cli_options_tab: Option<String> = args
        .iter()
        .position(|a| a == "--options")
        .map(|i| args.get(i + 1).filter(|s| !s.starts_with("--")).cloned().unwrap_or_else(|| "general".into()));
    let cli_computer = args
        .iter()
        .any(|a| a == "--computer" || a == "--my-pc" || a == "--this-pc");
    let cli_startup_action = startup_action_for(&args);
    let target_arg = if cli_computer || cli_startup_action.is_some() {
        "My PC".to_string()
    } else if args.iter().any(|a| a == "--recent") {
        "recent".to_string()
    } else if args.iter().any(|a| a == "--network") {
        "network".to_string()
    } else if cli_options_tab.is_some() {
        String::new()
    } else {
        args.iter()
            .find(|a| !a.starts_with("--"))
            .cloned()
            .unwrap_or_default()
    };

    if is_quit {
        let msg = if is_force { "QUIT\tforce" } else { "QUIT" };
        let _ = ipc::ask(&sock, msg, Duration::from_secs(2));
        return;
    }

    // Hand over to existing instance unless --standalone or --daemon
    if !is_daemon && !is_standalone {
        let msg = if let Some(action) = cli_startup_action {
            format!("DIALOG\t{action}")
        } else if cli_select && !target_arg.is_empty() {
            format!("OPEN\tselect:{target_arg}")
        } else {
            format!("OPEN\t{target_arg}")
        };
        if let ipc::AskResult::Reply(r) = ipc::ask(&sock, &msg, Duration::from_secs(2)) {
            if r.starts_with("OK") {
                return;
            }
        }
    }

    let mut cfg = ExplorerConfig::load();
    if cli_native_frame {
        cfg.native_frame = true;
    }

    // Connect X11
    let (conn, screen_num) = RustConnection::connect(None).expect("connect X11");
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let pkeys = PhysicalKeys::from_connection(&conn);
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;

    let mut text = TextEngine::new(None).expect("TextEngine");
    let apply_fonts = |te: &mut TextEngine| {
        te.set_mode(TextMode::from(theme::font_smoothing()));
    };
    apply_fonts(&mut text);

    let mut pal = ExplorerPalette::live();
    let mut frames = theme_pal::read_frames_settings();
    let mut icons = ExplorerIcons::new(&cfg.folder_icons);

    // Instance lock + Unix IPC server (when not standalone)
    let _inst_lock: Option<InstanceLock> = if !is_standalone {
        let lp = sock.with_extension("lock");
        InstanceLock::acquire_at(&lp, Duration::from_millis(50)).ok().flatten()
    } else {
        None
    };
    let mut server: Option<LineServer> = if !is_standalone {
        LineServer::bind(&sock).ok().flatten()
    } else {
        None
    };

    // Window Geometry Store (drift-free outer coords)
    let geom_store = WindowGeomStore::for_app(APP).ok();
    let default_w = render::sp(DEFAULT_W_LOG, scale) as u32;
    let default_h = render::sp(DEFAULT_H_LOG, scale) as u32;
    let min_w = render::sp(520, scale) as u32;
    let min_h = render::sp(360, scale) as u32;
    let saved = geom_store
        .as_ref()
        .and_then(|s| s.load("main", scale))
        .unwrap_or_else(|| SavedGeom::new(120, 80, default_w, default_h, false, scale));
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
        &conn,
        screen_num,
        saved.x,
        saved.y,
        saved.w.max(min_w),
        saved.h.max(min_h),
        min_w,
        min_h,
    );

    let zfw = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE,
    )
    .expect("create zero-flicker explorer window");
    let win = zfw.window;
    let gc = zfw.gc;
    let depth = zfw.depth;
    let wm_delete = zfw.wm_delete_window;

    if !cfg.native_frame {
        set_motif_borderless(&conn, win);
    }
    window_geom::set_wm_class(&conn, win, "nfua-explorer", "NfuaExplorer");

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut wheel = WheelCoalescer::new();
    let mut clipboard = ClipboardManager::new(&conn).expect("ClipboardManager");
    let mut xdnd = XdndTarget::new(&conn).expect("XdndTarget");
    let _ = xdnd.advertise(&conn, win);
    let mut xdnd_source = XdndSource::new(&conn).expect("XdndSource");

    // Watch shell theme.json and fonts.json for live reload + active folder inotify watcher
    let mut watcher = FileWatcher::new(&[
        paths::shell_file("theme.json"),
        paths::shell_file("fonts.json"),
    ])
    .ok();
    let mut dir_watcher = DirWatcher::new().ok();

    // Background async deep-search channel (monotonic generation counter, zero UI blocking)
    let (search_tx, search_rx) = mpsc::channel::<(u64, usize, Location, Vec<DirEntryItem>)>();
    let mut search_gen: u64 = 0;
    let mut search_loading = false;

    // Discover drives & kick off background reconnect for SMB mappings with reconnect=true
    let (mut local_drives, mut net_drives) = refresh_drives(&mut cfg);
    let reconnect_done = netmap::spawn_startup_reconnect(&cfg.mapped);
    let mut reconnect_reaped = false;

    // Initial tab(s): honor `cfg.restore_session` when no explicit CLI target was given,
    // otherwise honor `cfg.open_to` ("this_pc" vs "quick_access").
    let mut tabs: Vec<ExplorerTab> = Vec::new();
    let mut active_tab: usize = 0;

    if target_arg.is_empty() && !is_daemon && cfg.restore_session {
        if let Some(cfg_dir) = config_path().parent() {
            if let Some((saved_specs, saved_active)) = fs_ops::load_session_tabs(cfg_dir) {
                for spec in saved_specs {
                    let (loc, _) = parse_target_with_drives(&spec, false, &local_drives, &net_drives);
                    let mut t = ExplorerTab::new(
                        loc,
                        cfg.show_hidden,
                        cfg.default_view,
                        SortBy::Name,
                        false,
                        cfg.folders_first,
                    );
                    t.reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                    apply_saved_folder_pref(&mut t, cfg.folders_first);
                    tabs.push(t);
                }
                if !tabs.is_empty() {
                    active_tab = saved_active.min(tabs.len() - 1);
                }
            }
        }
    }

    if tabs.is_empty() {
        let (init_loc, init_sel) = if target_arg.is_empty() && !is_daemon {
            if cfg.open_to == "quick_access" {
                (Location::QuickAccess, None)
            } else {
                (Location::ThisPc, None)
            }
        } else if target_arg.is_empty() {
            (Location::Dir(paths::home_dir()), None)
        } else {
            parse_target_with_drives(&target_arg, cli_select, &local_drives, &net_drives)
        };
        let mut first_tab = ExplorerTab::new(
            init_loc,
            cfg.show_hidden,
            cfg.default_view,
            SortBy::Name,
            false,
            cfg.folders_first,
        );
        apply_saved_folder_pref(&mut first_tab, cfg.folders_first);
        if let Some(sel_p) = init_sel {
            if let Some(idx) = first_tab.entries.iter().position(|e| e.path == sel_p) {
                first_tab.selected.insert(idx);
            }
        }
        tabs.push(first_tab);
    }

    if let Some(ref mut dw) = dir_watcher {
        dw.watch(tabs[active_tab].loc.as_dir().map(|p| p.as_path()));
    }
    window_geom::set_window_title(
        &conn,
        win,
        &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
    );

    let mut closed_tabs: Vec<Location> = Vec::new();
    let mut details_pane_state = panels_ui::DetailsPaneState::new(cfg.details_pane);
    let mut dual_pane = false;
    let mut secondary_tab: Option<ExplorerTab> = None;
    let mut active_pane: usize = 0;
    let mut ntfs_cache: HashMap<PathBuf, Option<panels_ui::NtfsBannerInfo>> = HashMap::new();
    let mut ntfs_probing: HashSet<PathBuf> = HashSet::new();
    let mut ntfs_dismissed: HashSet<PathBuf> = HashSet::new();
    let mut ntfs_rxs: Vec<mpsc::Receiver<(PathBuf, Option<panels_ui::NtfsBannerInfo>)>> = Vec::new();
    let mut pending_startup_options = cli_options_tab;
    let mut pending_startup_action = cli_startup_action;

    // UI interactive state
    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut visible = !is_daemon;
    let mut active_window = true;
    let mut hover_id: Option<String> = None;
    let mut open_menu_tab: Option<String> = None;
    let mut selected_drive_key: Option<String> = None;
    let mut cut_paths: HashSet<PathBuf> = HashSet::new();
    let mut clip_files: Vec<PathBuf> = Vec::new();
    let mut clip_is_cut = false;
    let mut qa_expanded = true;
    let mut pc_expanded = true;
    let mut addr_editing = false;
    let mut addr_edit = LineEditState::default();
    let mut search_focused = false;
    let mut search_select_all = false;
    let mut inline_rename: Option<InlineRename> = None;
    let mut type_ahead_buf = String::new();
    let mut type_ahead_ts: Option<Instant> = None;
    let mut undo_stack = UndoStack::default();
    let mut active_jobs: Vec<Arc<FileJobHandle>> = Vec::new();
    let mut pending_extract_open: Vec<(Arc<FileJobHandle>, PathBuf)> = Vec::new();
    let mut archive_jobs: Vec<ArchiveJob> = Vec::new();
    let mut status_notice: Option<(String, Instant)> = None;
    let xkb_text = XkbTextDecoder::from_connection(&conn);

    // Drag & scroll states (splitter resize, column resize, zoom slider, scrollbars, rubber-band, slow-click rename)
    let mut nav_scroll: i32 = 0;
    let mut dragging_splitter = false;
    let mut dragging_col: Option<(usize, i32, i32)> = None;
    let mut dragging_zoom = false;
    let mut dragging_nav_scroll = false;
    let mut dragging_content_scroll = false;
    let mut nav_sb_grab: Option<i32> = None;
    let mut content_sb_grab: Option<i32> = None;
    let mut pane2_sb_grab: Option<i32> = None;
    let mut rubber_origin: Option<(i32, i32)> = None;
    let mut rubber_band: Option<(i32, i32, i32, i32)> = None;
    let mut file_drag: Option<PendingFileDrag> = None;
    let mut drag_ghost = FileDragGhost::new();
    let mut last_click: Option<(String, Instant)> = None;

    let mut surf = ShmSurface::new(&conn);
    let mut layout = LayoutOutput::default();

    let mut need_redraw = visible;
    let mut mapped = false;

    // Paint initial frame BEFORE map_window (zero flash!)
    if visible {
        surf.ensure_size(&conn, cur_w as u32, cur_h as u32);
        let st = RenderState {
            tabs: &tabs,
            active_tab,
            pins: &cfg.pins,
            local_drives: &local_drives,
            net_drives: &net_drives,
            collapsed_groups: &cfg.collapsed_groups,
            nav_visible: cfg.nav_visible,
            nav_width_log: cfg.nav_width,
            nav_scroll,
            col_widths_log: cfg.col_widths,
            native_frame: cfg.native_frame,
            maximized: false,
            active_window,
            frames: &frames,
            hover_id: hover_id.as_deref(),
            open_menu_tab: open_menu_tab.as_deref(),
            selected_drive_key: selected_drive_key.as_deref(),
            cut_paths: &cut_paths,
            show_ext: cfg.show_ext,
            folder_previews: cfg.folder_previews,
            qa_expanded,
            pc_expanded,
            addr_editing,
            addr_edit: &addr_edit,
            search_focused,
            search_select_all,
            search_loading,
            quick_filter_open: tabs[active_tab].quick_filter_open,
            quick_filter: &tabs[active_tab].quick_filter,
            type_ahead_badge: None,
            inline_rename: inline_rename.as_ref(),
            dragging_zoom,
            dragging_nav_scroll,
            dragging_content_scroll,
            rubber_band,
            status_notice: None,
            show_col_tags: cfg.show_col_tags,
            show_col_rating: cfg.show_col_rating,
            details_pane: Some(&details_pane_state),
            secondary_tab: secondary_tab.as_ref(),
            active_pane,
            ntfs_banner: None,
        };
        layout = render::render_explorer(&mut surf, &mut text, &mut icons, &pal, scale, &st);
        let _ = surf.present(&conn, win, gc, depth);
        let _ = conn.map_window(win);
        let _ = surf.present(&conn, win, gc, depth);
        let _ = conn.flush();
        mapped = true;
        need_redraw = false;
    }

    let mut last_drive_refresh = Instant::now();

    // Helper closure to execute menu / hotkey action IDs
    let mut pending_actions: Vec<String> = Vec::new();
    let mut pending_menu_open: Option<(usize, i32, i32)> = None;
    let mut pending_ctx_menu: Option<(Vec<MenuItem>, i32, i32)> = None;
    let mut pending_drive_ctx: Option<DriveInfo> = None;
    let mut pending_ctx_paths: Option<Vec<PathBuf>> = None;
    let mut pending_ctx_default_keys: Vec<String> = Vec::new();
    let mut pending_ipc_props: Option<Vec<PathBuf>> = None;

    // Main Event Loop (poll on X11 fd + IPC fd + inotify fds)
    while !STOP.load(Ordering::SeqCst) {
        // Poll async see-through folder & media thumbnail workers (non-blocking)
        if icons.poll_folder_thumbs() {
            need_redraw = true;
        }

        // Poll background deep-search results (non-blocking, monotonic search_gen)
        while let Ok((gen_id, t_idx, expected_loc, results)) = search_rx.try_recv() {
            if gen_id == search_gen {
                search_loading = false;
                if let Some(t) = tabs.get_mut(t_idx) {
                    if t.loc == expected_loc {
                        t.entries = results;
                        t.apply_filter();
                        t.deep_search_active = true;
                        need_redraw = true;
                    }
                }
            }
        }

        // Keep active-directory inotify watcher synchronized & handle 150ms debounced reloads
        if let Some(ref mut dw) = dir_watcher {
            dw.watch(tabs[active_tab].loc.as_dir().map(|p| p.as_path()));
            dw.poll_events();
            if dw.take_debounced(Duration::from_millis(150)) {
                let prev_scroll = tabs[active_tab].scroll;
                tabs[active_tab].reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                tabs[active_tab].scroll = prev_scroll;
                need_redraw = true;
            }
        }

        // Archives that were still being read when they were opened
        for t in tabs.iter_mut().chain(secondary_tab.as_mut()) {
            need_redraw |= t.poll_archive(cfg.show_hidden, cfg.folders_first);
        }

        // Finished extractions from inside archives
        let mut still_running = Vec::new();
        for job in archive_jobs.drain(..) {
            let Some(result) = job.take_result() else {
                still_running.push(job);
                continue;
            };
            need_redraw = true;
            let note = match result {
                None => Some("Cancelled".to_string()),
                Some(Err(e)) => Some(e),
                Some(Ok(done)) => match &job.task {
                    ArchiveTask::ExtractTo(dest) => {
                        undo_stack.push(UndoAction::Copy { created: done.top.clone() });
                        Some(archive_job_note(&done, &format!("Extracted to {}", dest.display())))
                    }
                    ArchiveTask::Copy => {
                        if active_jobs.is_empty() {
                            clip_files.first().into_iter().for_each(|old| archive_fs::discard_clipboard_stage(old));
                        }
                        clipboard.set_file_uris(&conn, win, fs_ops::paths_to_uri_list(&done.top), false);
                        let note = archive_job_note(&done, &format!("Copied {} item(s)", done.top.len()));
                        clip_files = done.top;
                        clip_is_cut = false;
                        cut_paths.clear();
                        Some(note)
                    }
                    ArchiveTask::Open => {
                        let (file, member) = (&done.top[0], &job.members[0]);
                        if !archive_fs::is_browsable_archive(file) {
                            let mut repaint_arc = || {
                                let _ = surf.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            open_explorer_file(
                                file,
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &mut icons,
                                &pal,
                                scale,
                                &mut status_notice,
                                &mut repaint_arc,
                            );
                        } else if let Some(t) = tabs
                            .get_mut(active_tab)
                            .into_iter()
                            .chain(secondary_tab.as_mut())
                            .find(|t| t.loc.as_archive().is_some_and(|(a, _)| *a == job.archive))
                        {
                            // An archive inside the archive: go on browsing
                            archive_fs::register_nested(file, &job.archive, member);
                            t.navigate_with_mapped(
                                Location::Archive { archive_path: file.clone(), inner_dir: String::new() },
                                cfg.show_hidden,
                                cfg.default_view,
                                cfg.folders_first,
                                true,
                                &cfg.mapped,
                            );
                            window_geom::set_window_title(
                                &conn,
                                win,
                                &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                            );
                        }
                        None
                    }
                },
            };
            if let Some(note) = note {
                status_notice = Some((note, Instant::now()));
            }
        }
        archive_jobs = still_running;

        // Expire transient type-ahead prefix badge
        if let Some(ts) = type_ahead_ts {
            if ts.elapsed() >= Duration::from_millis(950) {
                type_ahead_buf.clear();
                type_ahead_ts = None;
                need_redraw = true;
            }
        }

        // Expire transient status bar notice
        if let Some((_, ts)) = status_notice {
            if ts.elapsed() >= Duration::from_secs(4) {
                status_notice = None;
                need_redraw = true;
            }
        }

        // Queue CLI `--options` modal on first tick after window maps
        if mapped {
            if let Some(tab_w) = pending_startup_options.take() {
                pending_actions.push(format!("open_options:{tab_w}"));
            }
            if let Some(action) = pending_startup_action.take() {
                pending_actions.push(action.to_string());
            }
        }

        // Poll Details / Preview Pane async folder stats & media metadata
        if details_pane_state.visible && details_pane_state.poll_async() {
            need_redraw = true;
        }

        // Poll non-blocking NTFS Fast Startup probe results
        ntfs_rxs.retain(|rx| match rx.try_recv() {
            Ok((mp, info)) => {
                ntfs_probing.remove(&mp);
                ntfs_cache.insert(mp, info);
                need_redraw = true;
                false
            }
            Err(mpsc::TryRecvError::Empty) => true,
            Err(mpsc::TryRecvError::Disconnected) => false,
        });
        if let Some(cur_dir) = tabs[active_tab].loc.as_dir() {
            if let Some(mp) = fs_ops::is_ntfs_mount(cur_dir) {
                if !ntfs_cache.contains_key(&mp) && ntfs_probing.insert(mp.clone()) {
                    ntfs_rxs.push(panels_ui::probe_ntfs_state_async(mp));
                }
            }
        }

        // Reap finished background jobs + report errors visibly (with Busy Unlocker retry on EBUSY)!
        let mut jobs_finished = false;
        let mut collected_job_errors: Vec<String> = Vec::new();
        let mut duplicated: Vec<PathBuf> = Vec::new();
        let mut busy_retry_jobs: Vec<(JobKind, Vec<PathBuf>, PathBuf, String)> = Vec::new();
        active_jobs.retain(|j| {
            if j.active.load(Ordering::SeqCst) {
                true
            } else {
                jobs_finished = true;
                if let Ok(errs) = j.errors.lock() {
                    if !errs.is_empty() {
                        if matches!(j.kind, JobKind::Delete | JobKind::Trash | JobKind::Move)
                            && errs.iter().any(|e| panels_ui::is_busy_error(e))
                        {
                            busy_retry_jobs.push((
                                j.kind,
                                j.sources.clone(),
                                j.dest.clone(),
                                errs[0].clone(),
                            ));
                        } else {
                            collected_job_errors.extend(errs.iter().cloned());
                        }
                    }
                }
                match j.kind {
                    JobKind::Move => {
                        if let Ok(pairs) = j.moved_pairs.lock() {
                            if !pairs.is_empty() {
                                undo_stack.push(UndoAction::Move { pairs: pairs.clone() });
                            }
                        }
                        if clip_is_cut {
                            cut_paths.clear();
                            clip_files.clear();
                            clip_is_cut = false;
                        }
                    }
                    JobKind::Copy => {
                        if let Ok(created) = j.created.lock() {
                            if !created.is_empty() {
                                undo_stack.push(UndoAction::Copy { created: created.clone() });
                            }
                        }
                    }
                    JobKind::Duplicate => {
                        if let Ok(created) = j.created.lock() {
                            if !created.is_empty() {
                                undo_stack.push(UndoAction::Copy { created: created.clone() });
                                duplicated.extend(created.iter().cloned());
                            }
                        }
                    }
                    JobKind::Trash => {
                        if let Ok(items) = j.trashed_items.lock() {
                            if !items.is_empty() {
                                undo_stack.push(UndoAction::Trash { items: items.clone() });
                            }
                        }
                    }
                    _ => {}
                }
                false
            }
        });
        for (kind, srcs, dest, err) in busy_retry_jobs {
            if let Some(first_src) = srcs.first() {
                let mut repaint_host = || {
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if panels_ui::show_busy_unlocker_dialog(
                    &conn,
                    screen_num,
                    win,
                    &mut text,
                    &pal,
                    scale,
                    first_src,
                    &err,
                    &mut repaint_host,
                ) {
                    let j = fs_ops::start_file_job(kind, srcs, dest);
                    active_jobs.push(j);
                } else {
                    status_notice = Some((err, Instant::now()));
                }
                need_redraw = true;
            }
        }
        // Check if any Extract All job with "Show extracted files when complete" finished
        pending_extract_open.retain(|(jh, dest_dir)| {
            if jh.active.load(Ordering::SeqCst) {
                true
            } else {
                if dest_dir.is_dir() && jh.errors.lock().map(|e| e.is_empty()).unwrap_or(true) {
                    icons.cancel_pending_folder_thumbs();
                    tabs[active_tab].navigate_with_mapped(
                        Location::Dir(dest_dir.clone()),
                        cfg.show_hidden,
                        cfg.default_view,
                        cfg.folders_first,
                        true,
                        &cfg.mapped,
                    );
                    apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                    window_geom::set_window_title(
                        &conn,
                        win,
                        &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                    );
                    need_redraw = true;
                }
                false
            }
        });
        if jobs_finished {
            for t in &mut tabs {
                t.reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
            }
            if let Some(first_new) = duplicated.first() {
                // Search results are a fixed list: add the new files; then select the first one
                let tab = &mut tabs[active_tab];
                if tab.loc.is_search() {
                    for np in &duplicated {
                        if !tab.entries.iter().any(|e| &e.path == np) {
                            if let Some(ent) = fs_ops::entry_from_path(np) {
                                tab.entries.push(ent);
                            }
                        }
                    }
                    tab.sort_preserving_selection(cfg.folders_first);
                }
                if let Some(idx) = tab.entries.iter().position(|e| &e.path == first_new) {
                    tab.selected.clear();
                    tab.selected.insert(idx);
                    tab.anchor = Some(idx);
                }
                status_notice = Some((format!("Duplicated {} item(s)", duplicated.len()), Instant::now()));
            }
            if !collected_job_errors.is_empty() {
                status_notice = Some((
                    format!("Operation error: {}", collected_job_errors[0]),
                    Instant::now(),
                ));
                if visible && !fs_ops::is_automated_session() {
                    let mut repaint_host = || {
                        let _ = surf.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                    };
                    dialogs_ui::show_error_dialog(
                        &conn,
                        screen_num,
                        win,
                        &mut text,
                        &pal,
                        scale,
                        "File Operation Error",
                        "One or more items could not be processed:",
                        &collected_job_errors,
                        &mut repaint_host,
                    );
                }
            }
            need_redraw = true;
        }

        // Open deferred IPC `PROPS\t<paths>` modal (e.g. D-Bus ShowItemProperties)
        if let Some(ipc_ps) = pending_ipc_props.take() {
            if !ipc_ps.is_empty() {
                let mut repaint_host = || {
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                };
                let out = dialogs_ui::show_properties_dialog(
                    &conn,
                    screen_num,
                    win,
                    &mut text,
                    &mut icons,
                    &pal,
                    scale,
                    PropertiesTarget::Paths(&ipc_ps),
                    &local_drives,
                    &net_drives,
                    &mut repaint_host,
                );
                if out.renamed.is_some() || out.perms_changed {
                    tabs[active_tab].reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                }
                need_redraw = true;
            }
        }

        // Reap startup SMB auto-reconnect completion once (non-blocking)
        if !reconnect_reaped {
            if let Some(ref flag) = reconnect_done {
                if flag.load(Ordering::Acquire) {
                    reconnect_reaped = true;
                    let (l, n) = refresh_drives(&mut cfg);
                    local_drives = l;
                    net_drives = n;
                    need_redraw = true;
                }
            }
        }

        // Periodic drive refresh (every 15s when visible & on This PC)
        if visible && last_drive_refresh.elapsed() >= Duration::from_secs(15) {
            last_drive_refresh = Instant::now();
            if tabs[active_tab].loc == Location::ThisPc {
                let (l, n) = refresh_drives(&mut cfg);
                local_drives = l;
                net_drives = n;
                need_redraw = true;
            }
        }

        // Check inotify theme/fonts changes
        if let Some(ref mut fw) = watcher {
            let evs = fw.drain_changes();
            if !evs.is_empty() {
                pal = ExplorerPalette::live();
                frames = theme_pal::read_frames_settings();
                apply_fonts(&mut text);
                need_redraw = true;
            }
        }

        // Handle IPC commands
        if let Some(ref mut srv) = server {
            srv.poll_once(|line, _pid| {
                let trimmed = line.trim();
                if trimmed == "PING" {
                    return Some("PONG".to_string());
                }
                if trimmed == "QUIT" || trimmed == "QUIT\tforce" {
                    if trimmed == "QUIT" && !active_jobs.is_empty() {
                        return Some(format!("ERR {} active file job(s) running", active_jobs.len()));
                    }
                    STOP.store(true, Ordering::SeqCst);
                    return Some("OK".to_string());
                }
                if trimmed == "HIDE" {
                    visible = false;
                    let _ = conn.unmap_window(win);
                    surf.release(&conn);
                    icons.clear_caches();
                    let _ = conn.flush();
                    shm_surface::trim_heap();
                    mapped = false;
                    return Some("OK".to_string());
                }
                if trimmed == "STATUS" {
                    let t = &tabs[active_tab];
                    let sel = t.selected_paths();
                    let cur_path = t.loc.as_dir().map(|p| p.display().to_string());
                    let st = json!({
                        "running": true,
                        "pid": std::process::id(),
                        "visible": visible,
                        "path": cur_path,
                        "address": t.loc.address_text(),
                        "location": t.loc.kind_str(),
                        "view": t.view.as_str(),
                        "tabs": tabs.len(),
                        "entries": t.entries.len(),
                        "filtered": t.filtered.len(),
                        "selection_count": sel.len(),
                        "last_load_ms": t.last_load_ms,
                        "shm_bytes": if visible { (surf.width() as u64) * (surf.height() as u64) * 4 } else { 0 },
                        "theme": if pal.light { "light" } else { "dark" },
                        "windows": [{
                            "id": win,
                            "title": t.loc.title_with_drives(&local_drives, &net_drives),
                            "location": t.loc.kind_str(),
                            "path": cur_path,
                            "view": t.view.as_str(),
                            "tabs": tabs.len(),
                            "visible": visible,
                            "active": active_window,
                            "selection_count": sel.len(),
                        }],
                        "jobs": active_jobs.iter().map(|j| json!({
                            "mode": j.kind.mode_str(),
                            "dest": j.dest.display().to_string(),
                            "sources": j.sources.len(),
                            "running": j.active.load(Ordering::Relaxed),
                        })).collect::<Vec<_>>(),
                        "settings": cfg.settings_json(Some(t)),
                    });
                    return Some(st.to_string());
                }
                if let Some(rest) = trimmed.strip_prefix("GET ") {
                    let k = rest.trim();
                    let v = cfg.get_key_value(k, tabs.get(active_tab));
                    return Some(match v {
                        Some(val) => format!("OK {val}"),
                        None => format!("ERR unknown key {k}"),
                    });
                }
                if let Some(rest) = trimmed.strip_prefix("SETMANY ") {
                    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(rest.trim()) {
                        let mut applied = Map::new();
                        let mut any_reload = false;
                        let mut any_drives = false;
                        for (k, val) in map {
                            match cfg.set_key_value(&k, &val, &mut tabs, active_tab, true) {
                                Ok((_, rel, drv, fset)) => {
                                    any_reload |= rel;
                                    any_drives |= drv;
                                    if let Some(s) = fset {
                                        icons.set_folder_set(&s);
                                    }
                                    if let Some(cur_v) = cfg.get_key_value(&k, tabs.get(active_tab)) {
                                        applied.insert(k, cur_v);
                                    }
                                }
                                Err(e) => return Some(format!("ERR {k}: {e}")),
                            }
                        }
                        if any_drives {
                            let (l, n) = refresh_drives(&mut cfg);
                            local_drives = l;
                            net_drives = n;
                        }
                        if any_reload {
                            for t in &mut tabs {
                                t.reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                            }
                        }
                        need_redraw = true;
                        return Some(format!("OK {}", Value::Object(applied)));
                    }
                    return Some("ERR bad SETMANY".to_string());
                }
                if let Some(rest) = trimmed.strip_prefix("SET ") {
                    if let Some((k, raw_v)) = rest.split_once(' ') {
                        if let Ok(parsed) = serde_json::from_str::<Value>(raw_v.trim()) {
                            return Some(match cfg.set_key_value(k, &parsed, &mut tabs, active_tab, true) {
                                Ok((reply, rel, drv, fset)) => {
                                    if let Some(s) = fset {
                                        icons.set_folder_set(&s);
                                    }
                                    if drv {
                                        let (l, n) = refresh_drives(&mut cfg);
                                        local_drives = l;
                                        net_drives = n;
                                    }
                                    if rel {
                                        for t in &mut tabs {
                                            t.reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                                        }
                                    }
                                    need_redraw = true;
                                    format!("OK {reply}")
                                }
                                Err(e) => format!("ERR {e}"),
                            });
                        }
                    }
                    return Some("ERR bad SET".to_string());
                }
                if trimmed == "NAV_UP" {
                    pending_actions.push("nav_up".into());
                    return Some("OK".to_string());
                }
                if let Some(rest) = trimmed.strip_prefix("OPEN\t").or_else(|| trimmed.strip_prefix("OPEN ")) {
                    pending_ctx_paths = None;
                    pending_drive_ctx = None;
                    if rest.trim().is_empty() && visible {
                        // Already visible and asked to open with no specific path: stay on current folder and focus!
                        window_geom::raise_and_activate(&conn, root, win);
                        return Some(format!("OK {}", tabs[active_tab].entries.len()));
                    }
                    let (loc, sel) = parse_target_with_drives(rest, false, &local_drives, &net_drives);
                    icons.cancel_pending_folder_thumbs();
                    tabs[active_tab].navigate_with_mapped(loc, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                    apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                    if let Some(sp) = sel {
                        if let Some(i) = tabs[active_tab].entries.iter().position(|e| e.path == sp) {
                            tabs[active_tab].selected.clear();
                            tabs[active_tab].selected.insert(i);
                        }
                    }
                    window_geom::set_window_title(
                        &conn,
                        win,
                        &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                    );
                    visible = true;
                    need_redraw = true;
                    window_geom::raise_and_activate(&conn, root, win);
                    return Some(format!("OK {}", tabs[active_tab].entries.len()));
                }
                if let Some(rest) = trimmed.strip_prefix("PROPS\t") {
                    let ps: Vec<PathBuf> = rest
                        .split(|c| c == '\x1f' || c == '\t')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| {
                            if let Some(after) = s.strip_prefix("file://") {
                                PathBuf::from(fs_ops::percent_decode_path(after))
                            } else {
                                PathBuf::from(s)
                            }
                        })
                        .collect();
                    if ps.is_empty() {
                        return Some("ERR needs PATH...".into());
                    }
                    let n = ps.len();
                    pending_ipc_props = Some(ps);
                    visible = true;
                    need_redraw = true;
                    window_geom::raise_and_activate(&conn, root, win);
                    return Some(format!("OK PROPS {n}"));
                }
                if let Some(action) = trimmed.strip_prefix("DIALOG\t") {
                    if !matches!(action, "map_network_drive" | "disconnect_network_drive") {
                        return Some("ERR unknown dialog".into());
                    }
                    // Opened once the window is mapped (it may be hidden right now)
                    pending_startup_action = Some(if action == "map_network_drive" {
                        "map_network_drive"
                    } else {
                        "disconnect_network_drive"
                    });
                    visible = true;
                    need_redraw = true;
                    window_geom::raise_and_activate(&conn, root, win);
                    return Some("OK DIALOG".into());
                }
                if let Some(rest) = trimmed.strip_prefix("PROPS:OPTIONS\t").or_else(|| (trimmed == "PROPS:OPTIONS").then_some("")) {
                    let tab_w = rest.trim();
                    if tab_w.is_empty() {
                        pending_actions.push("open_options".into());
                    } else {
                        pending_actions.push(format!("open_options:{tab_w}"));
                    }
                    visible = true;
                    need_redraw = true;
                    window_geom::raise_and_activate(&conn, root, win);
                    return Some("OK OPTIONS".into());
                }
                if trimmed == "PROPS:CFG" || trimmed.starts_with("PROPS:CFG\t") {
                    return Some(format!("OK {}", cfg.settings_json(tabs.get(active_tab))));
                }
                if let Some(rest) = trimmed.strip_prefix("FILTER") {
                    let q = rest.strip_prefix(' ').unwrap_or(rest);
                    tabs[active_tab].filter = q.to_string();
                    apply_tab_search(&mut tabs[active_tab], false, &cfg, &local_drives, &net_drives);
                    need_redraw = true;
                    return Some("OK".to_string());
                }
                if let Some(rest) = trimmed.strip_prefix("VIEW ") {
                    let vm = ViewMode::from_str(rest);
                    tabs[active_tab].view = vm;
                    need_redraw = true;
                    return Some("OK".to_string());
                }
                if let Some(rest) = trimmed.strip_prefix("SHOT ") {
                    let out_p = PathBuf::from(rest.trim());
                    // Pre-warm see-through folder previews synchronously so screenshots show crisp folder thumbs
                    let tcur = &tabs[active_tab];
                    let icon_log = tcur.view.icon_logical_px();
                    if cfg.folder_previews && icon_log >= 48 && tcur.loc.as_dir().is_some() {
                        let icon_px = render::sp(icon_log, scale) as u32;
                        for &idx in tcur.filtered.iter().take(24) {
                            if let Some(e) = tcur.entries.get(idx) {
                                if e.is_dir && e.icon_name == "folder" {
                                    let _ = icons.load_folder_preview_sync(&e.path, e.mtime, icon_px);
                                }
                            }
                        }
                    }
                    surf.ensure_size(&conn, cur_w, cur_h);
                    let st = RenderState {
                        tabs: &tabs,
                        active_tab,
                        pins: &cfg.pins,
                        local_drives: &local_drives,
                        net_drives: &net_drives,
                        collapsed_groups: &cfg.collapsed_groups,
                        nav_visible: cfg.nav_visible,
                        nav_width_log: cfg.nav_width,
                        nav_scroll,
                        col_widths_log: cfg.col_widths,
                        native_frame: cfg.native_frame,
                        maximized: false,
                        active_window,
                        frames: &frames,
                        hover_id: hover_id.as_deref(),
                        open_menu_tab: open_menu_tab.as_deref(),
                        selected_drive_key: selected_drive_key.as_deref(),
                        cut_paths: &cut_paths,
                        show_ext: cfg.show_ext,
                        folder_previews: cfg.folder_previews,
                        qa_expanded,
                        pc_expanded,
                        addr_editing,
                        addr_edit: &addr_edit,
                        search_focused,
                        search_select_all,
                        search_loading,
                        quick_filter_open: tabs[active_tab].quick_filter_open,
                        quick_filter: &tabs[active_tab].quick_filter,
                        type_ahead_badge: (!type_ahead_buf.is_empty()).then_some(type_ahead_buf.as_str()),
                        inline_rename: inline_rename.as_ref(),
                        dragging_zoom,
                        dragging_nav_scroll,
                        dragging_content_scroll,
                        rubber_band,
                        status_notice: None,
                        show_col_tags: cfg.show_col_tags,
                        show_col_rating: cfg.show_col_rating,
                        details_pane: Some(&details_pane_state),
                        secondary_tab: secondary_tab.as_ref(),
                        active_pane,
                        ntfs_banner: None,
                    };
                    layout = render::render_explorer(&mut surf, &mut text, &mut icons, &pal, scale, &st);
                    return Some(match save_surface_png(&surf, &out_p) {
                        Ok(()) => "OK".to_string(),
                        Err(e) => format!("ERR {e}"),
                    });
                }
                if let Some(rest) = trimmed.strip_prefix("MENU_SHOT ") {
                    let mut parts = rest.splitn(2, ' ');
                    let kind = parts.next().unwrap_or("file");
                    let out_p = PathBuf::from(parts.next().unwrap_or("/tmp/menu.png").trim());
                    let items = match kind {
                        "drive" => {
                            let drv = local_drives
                                .iter()
                                .find(|d| d.key != "/" && d.kind != "os")
                                .or_else(|| local_drives.first())
                                .cloned();
                            match drv {
                                Some(d) => build_drive_context_menu(&d, &cfg, !clip_files.is_empty()),
                                None => build_this_pc_bg_menu(&cfg),
                            }
                        }
                        "bg" => {
                            let mut bg_tab = tabs[active_tab].clone();
                            bg_tab.selected.clear();
                            build_file_context_menu(&bg_tab, &cfg, !clip_files.is_empty(), &undo_stack)
                        }
                        "sidebar" => {
                            if let Some(pin) = cfg.pins.first() {
                                build_sidebar_pin_menu(0, pin, cfg.pins.len(), !clip_files.is_empty())
                            } else {
                                build_sidebar_special_menu("pc", &cfg, tabs[active_tab].loc.as_dir())
                            }
                        }
                        _ => build_file_context_menu(&tabs[active_tab], &cfg, !clip_files.is_empty(), &undo_stack),
                    };
                    return Some(match context_menu::save_menu_png_themed(
                        &conn,
                        &mut text,
                        &mut icons.loader,
                        &items,
                        Some(0),
                        scale,
                        Some(pal.light),
                        &out_p,
                    ) {
                        Ok(()) => "OK".to_string(),
                        Err(e) => format!("ERR {e}"),
                    });
                }
                if let Some(rest) = trimmed.strip_prefix("PROPS_SHOT ") {
                    let mut parts = rest.splitn(2, ' ');
                    let _kind = parts.next().unwrap_or("drive");
                    let out_p = PathBuf::from(parts.next().unwrap_or("/tmp/drive_props.png").trim());
                    let drv = local_drives
                        .iter()
                        .find(|d| d.key != "/" && d.kind != "os" && d.total_bytes.is_some())
                        .or_else(|| local_drives.first())
                        .cloned();
                    let Some(drv) = drv else {
                        return Some("ERR no drive available".into());
                    };
                    return Some(match dialogs_ui::save_drive_properties_png(
                        &conn,
                        &mut text,
                        &mut icons,
                        &pal,
                        scale,
                        &drv,
                        &local_drives,
                        &out_p,
                    ) {
                        Ok(()) => "OK".to_string(),
                        Err(e) => format!("ERR {e}"),
                    });
                }
                if let Some(rest) = trimmed
                    .strip_prefix("PROPS:SET_LETTER\t")
                    .or_else(|| trimmed.strip_prefix("PROPS:LETTER\t"))
                {
                    let parts: Vec<&str> = rest.split('\x1f').collect();
                    if parts.len() < 2 {
                        return Some("ERR needs TARGET LETTER [swap]".into());
                    }
                    let target = parts[0];
                    let raw_l = parts[1];
                    let swap = parts.get(2).is_some_and(|s| *s == "swap" || *s == "1" || *s == "true");
                    let all: Vec<DriveInfo> = local_drives.iter().chain(net_drives.iter()).cloned().collect();
                    let letter_opt = if raw_l.trim().eq_ignore_ascii_case("none") || raw_l.trim() == "-" {
                        None
                    } else {
                        Some(raw_l)
                    };
                    return Some(match fs_ops::set_drive_letter(&mut cfg.letters, &all, target, letter_opt, swap) {
                        Ok(assigned) => {
                            let (l2, n2) = refresh_drives(&mut cfg);
                            local_drives = l2;
                            net_drives = n2;
                            cfg.save_letters(&local_drives, &net_drives);
                            window_geom::set_window_title(
                                &conn,
                                win,
                                &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                            );
                            need_redraw = true;
                            format!("OK {}", assigned.unwrap_or_else(|| "-".into()))
                        }
                        Err(e) => format!("ERR {e}"),
                    });
                }
                if let Some(rest) = trimmed.strip_prefix("PROPS:COPY\t") {
                    let ps: Vec<PathBuf> = rest.split('\x1f').filter(|s| !s.is_empty()).map(PathBuf::from).collect();
                    if ps.iter().any(|p| fs_ops::fenced_out(p)) {
                        return Some("ERR outside the test fence".into());
                    }
                    clip_files = ps.clone();
                    clip_is_cut = false;
                    cut_paths.clear();
                    clipboard.set_file_uris(&conn, win, fs_ops::paths_to_uri_list(&ps), false);
                    return Some(format!("OK COPY {}", ps.len()));
                }
                if let Some(rest) = trimmed.strip_prefix("PROPS:CUT\t") {
                    let ps: Vec<PathBuf> = rest.split('\x1f').filter(|s| !s.is_empty()).map(PathBuf::from).collect();
                    if ps.iter().any(|p| fs_ops::fenced_out(p)) {
                        return Some("ERR outside the test fence".into());
                    }
                    clip_files = ps.clone();
                    clip_is_cut = true;
                    cut_paths = ps.iter().cloned().collect();
                    clipboard.set_file_uris(&conn, win, fs_ops::paths_to_uri_list(&ps), true);
                    need_redraw = true;
                    return Some(format!("OK CUT {}", ps.len()));
                }
                if let Some(rest) = trimmed.strip_prefix("PROPS:PASTE\t") {
                    let dest = PathBuf::from(rest.trim());
                    if !dest.is_dir() || fs_ops::fenced_out(&dest) {
                        return Some("ERR invalid destination".into());
                    }
                    let Some((srcs, is_cut)) = read_paste_files(&clip_files, clip_is_cut, &clipboard, &conn, win) else {
                        return Some("ERR clipboard holds no files".into());
                    };
                    let kind = if is_cut { JobKind::Move } else { JobKind::Copy };
                    let n = srcs.len();
                    let j = fs_ops::start_file_job(kind, srcs, dest);
                    active_jobs.push(j);
                    return Some(format!("OK PASTE {n}"));
                }
                if let Some(rest) = trimmed.strip_prefix("PROPS:COMPRESS\t") {
                    let parts: Vec<&str> = rest.split('\x1f').filter(|s| !s.is_empty()).collect();
                    if parts.len() < 2 {
                        return Some("ERR needs OUT.zip PATH...".into());
                    }
                    let out = PathBuf::from(parts[0]);
                    let srcs: Vec<PathBuf> = parts[1..].iter().map(PathBuf::from).collect();
                    if fs_ops::fenced_out(&out) || srcs.iter().any(|p| fs_ops::fenced_out(p)) {
                        return Some("ERR outside the test fence".into());
                    }
                    let j = fs_ops::start_file_job(JobKind::CompressZip, srcs.clone(), out);
                    active_jobs.push(j);
                    return Some(format!("OK COMPRESS {}", srcs.len()));
                }
                if let Some(rest) = trimmed.strip_prefix("PROPS:EXTRACT\t") {
                    let parts: Vec<&str> = rest.split('\x1f').filter(|s| !s.is_empty()).collect();
                    if parts.is_empty() {
                        return Some("ERR needs ARCHIVE [DEST]".into());
                    }
                    let arc = PathBuf::from(parts[0]);
                    let dest = parts
                        .get(1)
                        .map(PathBuf::from)
                        .unwrap_or_else(|| {
                            arc.parent()
                                .unwrap_or(Path::new("."))
                                .join(fs_ops::archive_stem(
                                    arc.file_name().and_then(|s| s.to_str()).unwrap_or("archive"),
                                ))
                        });
                    if fs_ops::fenced_out(&arc) || fs_ops::fenced_out(&dest) {
                        return Some("ERR outside the test fence".into());
                    }
                    let j = fs_ops::start_file_job(JobKind::Extract, vec![arc], dest);
                    active_jobs.push(j);
                    return Some("OK EXTRACT 1".into());
                }
                if trimmed == "PROPS:LETTERS" {
                    return Some(format!("OK LETTERS {}", fs_ops::drive_letter_table_json(&local_drives, &net_drives)));
                }
                Some("ERR unknown command".to_string())
            });
        }

        // Poll X11 events (coalesce consecutive MotionNotify to avoid drag/hover flicker!)
        let mut last_motion: Option<(i32, i32, i32, i32, u16, u32)> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::MotionNotify(m) => {
                    last_motion = Some((
                        m.event_x as i32,
                        m.event_y as i32,
                        m.root_x as i32,
                        m.root_y as i32,
                        u16::from(m.state),
                        m.time,
                    ));
                }
                other => {
                    if let Some((mx, my, rx, ry, mstate, mtime)) = last_motion.take() {
                        let mut drag_ctx = FileDragCtx {
                            screen_num,
                            root,
                            depth,
                            cur_w,
                            cur_h,
                            text: &mut text,
                            icons: &mut icons,
                            pal: &pal,
                            file_drag: &mut file_drag,
                            drag_ghost: &mut drag_ghost,
                            xdnd_source: &mut xdnd_source,
                        };
                        handle_motion(
                            &conn,
                            win,
                            &mut cursors,
                            &layout,
                            mx,
                            my,
                            rx,
                            ry,
                            mstate,
                            mtime,
                            scale,
                            &mut cfg,
                            &mut hover_id,
                            &mut dragging_splitter,
                            &mut dragging_col,
                            &mut dragging_zoom,
                            &mut dragging_nav_scroll,
                            &mut dragging_content_scroll,
                            &mut nav_sb_grab,
                            &mut content_sb_grab,
                            &mut pane2_sb_grab,
                            &mut nav_scroll,
                            &mut rubber_origin,
                            &mut rubber_band,
                            &mut drag_ctx,
                            &mut tabs[active_tab],
                            &mut secondary_tab,
                            &mut need_redraw,
                        );
                    }
                    match other {
                        Event::Expose(_) => {
                            if visible {
                                need_redraw = true;
                            }
                        }
                        Event::ConfigureNotify(cn) if cn.window == win => {
                            let nw = (cn.width as u32).max(render::sp(400, scale) as u32);
                            let nh = (cn.height as u32).max(render::sp(300, scale) as u32);
                            if nw != cur_w || nh != cur_h {
                                cur_w = nw;
                                cur_h = nh;
                                need_redraw = true;
                            }
                        }
                        Event::FocusIn(_) => {
                            active_window = true;
                            need_redraw = true;
                        }
                        Event::FocusOut(_) => {
                            active_window = false;
                            need_redraw = true;
                        }
                        Event::LeaveNotify(_) => {
                            if hover_id.take().is_some() {
                                need_redraw = true;
                            }
                        }
                        Event::SelectionRequest(req) => {
                            if !xdnd_source.handle_selection_request(&conn, &req) {
                                clipboard.handle_selection_request(&conn, &req);
                            }
                        }
                        Event::SelectionClear(ev) => {
                            clipboard.handle_selection_clear(&ev);
                            if !clipboard.owns_clipboard() {
                                clip_files.clear();
                                if clip_is_cut || !cut_paths.is_empty() {
                                    cut_paths.clear();
                                    clip_is_cut = false;
                                    need_redraw = true;
                                }
                            }
                        }
                        Event::SelectionNotify(ev) => {
                            if let Some(dropped) = xdnd.handle_selection_notify(&conn, win, &ev) {
                                if let Some(dest) = tabs[active_tab].loc.as_dir().cloned() {
                                    let j = fs_ops::start_file_job(JobKind::Copy, dropped, dest);
                                    active_jobs.push(j);
                                    status_notice = Some(("Dropped items copied".into(), Instant::now()));
                                    need_redraw = true;
                                }
                            }
                        }
                        Event::ClientMessage(cm) => {
                            if cm.window == win && cm.data.as_data32()[0] == wm_delete {
                                file_drag = None;
                                drag_ghost.hide(&conn);
                                xdnd_source.cancel(&conn, win);
                                if is_daemon {
                                    visible = false;
                                    let _ = conn.unmap_window(win);
                                    surf.release(&conn);
                                    let _ = conn.flush();
                                    mapped = false;
                                } else {
                                    STOP.store(true, Ordering::SeqCst);
                                }
                            } else if xdnd_source.handle_client_message(&cm) {
                                // XdndStatus / XdndFinished handled
                            } else if xdnd.handle_client_message(&conn, win, &cm) == XdndEvent::DropRequested {
                                // SelectionNotify will deliver the dropped paths
                            }
                        }
                        Event::ButtonPress(bp) => {
                            let mx = bp.event_x as i32;
                            let my = bp.event_y as i32;
                            let rx = bp.root_x as i32;
                            let ry = bp.root_y as i32;
                            let mods = u16::from(bp.state);
                            let ctrl = (mods & 4) != 0;
                            let shift = (mods & 1) != 0;

                            // Mouse wheel (buttons 4/5) routed strictly by pointer rect! Scrolling takes every
                            // event with a small step; only the discrete Ctrl+Wheel zoom is coalesced.
                            if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                                if bp.detail > 5 {
                                    continue;
                                }
                                if cfg.nav_visible && rect_contains(layout.nav_rect, mx, my) {
                                    // Pointer over left navigation sidebar -> scroll ONLY sidebar
                                    let step = render::sp(18, scale);
                                    let next = if dir > 0 {
                                        (nav_scroll - step).max(0)
                                    } else {
                                        (nav_scroll + step).min(layout.nav_max_scroll)
                                    };
                                    if next != nav_scroll {
                                        nav_scroll = next;
                                        need_redraw = true;
                                    }
                                } else if layout
                                    .pane2_content_rect
                                    .is_some_and(|r| rect_contains(r, mx, my))
                                {
                                    // Pointer over secondary dual-pane -> Ctrl+Wheel zooms, else scrolls secondary pane
                                    if let Some(ref mut tab2) = secondary_tab {
                                        if ctrl {
                                            if tab2.loc != Location::ThisPc && wheel.accept(dir, bp.time) {
                                                let next_view = fs_ops::zoom_step_delta(tab2.view, dir);
                                                if next_view != tab2.view {
                                                    tab2.view = next_view;
                                                    persist_tab_folder_pref(tab2);
                                                    need_redraw = true;
                                                }
                                            }
                                        } else {
                                            let next = if dir > 0 {
                                                (tab2.scroll - 1).max(0)
                                            } else {
                                                (tab2.scroll + 1).min(layout.pane2_max_scroll)
                                            };
                                            if next != tab2.scroll {
                                                tab2.scroll = next;
                                                need_redraw = true;
                                            }
                                        }
                                    }
                                } else if rect_contains(layout.content_rect, mx, my) {
                                    // Pointer over right content pane -> Ctrl+Wheel zooms, else scrolls ONLY content
                                    let tab = &mut tabs[active_tab];
                                    if ctrl {
                                        if tab.loc != Location::ThisPc && wheel.accept(dir, bp.time) {
                                            let next_view = fs_ops::zoom_step_delta(tab.view, dir);
                                            if next_view != tab.view {
                                                tab.view = next_view;
                                                persist_tab_folder_pref(tab);
                                                need_redraw = true;
                                            }
                                        }
                                    } else {
                                        let next = if dir > 0 {
                                            (tab.scroll - 1).max(0)
                                        } else {
                                            (tab.scroll + 1).min(layout.max_scroll)
                                        };
                                        if next != tab.scroll {
                                            tab.scroll = next;
                                            need_redraw = true;
                                        }
                                    }
                                }
                                continue;
                            }

                            // Mouse side buttons (8=Back, 9=Forward)
                            if bp.detail == 8 {
                                pending_actions.push("nav_back".into());
                                continue;
                            }
                            if bp.detail == 9 {
                                pending_actions.push("nav_fwd".into());
                                continue;
                            }

                            // Splitter drag start
                            let (sx, sy, sw, sh) = layout.splitter_rect;
                            if bp.detail == 1 && sw > 0 && mx >= sx - 3 && mx <= sx + sw + 3 && my >= sy && my < sy + sh {
                                dragging_splitter = true;
                                continue;
                            }

                            // Commit/cancel inline edits when clicking elsewhere (or position caret if clicking inside rename box!)
                            if addr_editing {
                                let (ax, ay, aw, ah) = layout.addr_rect;
                                if !(mx >= ax && mx < ax + aw && my >= ay && my < ay + ah) {
                                    addr_editing = false;
                                    need_redraw = true;
                                }
                            }
                            if search_focused {
                                let (qx, qy, qw, qh) = layout.search_rect;
                                if !(mx >= qx && mx < qx + qw && my >= qy && my < qy + qh) {
                                    search_focused = false;
                                    search_select_all = false;
                                    need_redraw = true;
                                }
                            }
                            if inline_rename.is_some() {
                                if bp.detail == 1
                                    && layout.rename_rect.is_some_and(|r| rect_contains(r, mx, my))
                                {
                                    let r = layout.rename_rect.unwrap();
                                    let now = Instant::now();
                                    let is_ren_dbl = last_click
                                        .as_ref()
                                        .map(|(pid, ts)| pid == "inline_rename" && now.duration_since(*ts) < Duration::from_millis(420))
                                        .unwrap_or(false);
                                    last_click = Some(("inline_rename".into(), now));
                                    if let Some(ref mut ren) = inline_rename {
                                        if is_ren_dbl {
                                            ren.select_all();
                                        } else {
                                            let ci = render::rename_cursor_from_click(&mut text, ren, r, mx, scale);
                                            ren.set_cursor_at(ci, shift);
                                        }
                                    }
                                    need_redraw = true;
                                    continue;
                                } else {
                                    commit_inline_rename(
                                        &mut inline_rename,
                                        &mut tabs[active_tab],
                                        &cfg,
                                        &mut undo_stack,
                                        &mut status_notice,
                                    );
                                    need_redraw = true;
                                }
                            }

                            let hit = layout
                                .hits
                                .iter()
                                .rev()
                                .find(|r| r.contains(mx, my))
                                .cloned();

                            // Right click context menus (ALL surfaces: rows, This PC drives, sidebar, empty space)
                            if bp.detail == 3 {
                                if file_drag.as_ref().is_some_and(|d| d.active) {
                                    file_drag = None;
                                    drag_ghost.hide(&conn);
                                    xdnd_source.cancel(&conn, win);
                                    cursors.set(&conn, win, CursorKind::Arrow);
                                    need_redraw = true;
                                    continue;
                                }
                                let has_clip = clipboard_has_pasteable(&clip_files, &clipboard, &conn, win);
                                if let Some(ref h) = hit {
                                    if h.id == "col_header_bg"
                                        || h.id.starts_with("col:")
                                        || h.id == "pane2:col_header_bg"
                                        || h.id.starts_with("pane2:col:")
                                    {
                                        pending_ctx_paths = None;
                                        pending_drive_ctx = None;
                                        let items = build_column_header_menu(&cfg);
                                        pending_ctx_menu = Some((items, rx, ry));
                                    } else if let Some(rest) = h.id.strip_prefix("pane2:row:") {
                                        if let Ok(idx) = rest.parse::<usize>() {
                                            active_pane = 1;
                                            if let Some(ref mut tab2) = secondary_tab {
                                                if !tab2.selected.contains(&idx) {
                                                    tab2.selected.clear();
                                                    tab2.selected.insert(idx);
                                                    need_redraw = true;
                                                }
                                                pending_drive_ctx = None;
                                                pending_ctx_paths = Some(tab2.selected_paths());
                                                let (_, raw) = build_file_context_menu_raw(
                                                    tab2,
                                                    &cfg,
                                                    has_clip,
                                                    &undo_stack,
                                                    &local_drives,
                                                );
                                                pending_ctx_default_keys = menu_order::default_menu_keys(&raw);
                                                let items = build_file_context_menu_with_drives(
                                                    tab2,
                                                    &cfg,
                                                    has_clip,
                                                    &undo_stack,
                                                    &local_drives,
                                                    shift && cfg.menu_tools,
                                                );
                                                pending_ctx_menu = Some((items, rx, ry));
                                            }
                                        }
                                    } else if let Some(rest) = h.id.strip_prefix("row:") {
                                        active_pane = 0;
                                        if let Ok(idx) = rest.parse::<usize>() {
                                            let tab = &mut tabs[active_tab];
                                            if !tab.selected.contains(&idx) {
                                                tab.selected.clear();
                                                tab.selected.insert(idx);
                                                need_redraw = true;
                                            }
                                            pending_drive_ctx = None;
                                            pending_ctx_paths = Some(tabs[active_tab].selected_paths());
                                            let (_, raw) = build_file_context_menu_raw(
                                                &tabs[active_tab],
                                                &cfg,
                                                has_clip,
                                                &undo_stack,
                                                &local_drives,
                                            );
                                            pending_ctx_default_keys = menu_order::default_menu_keys(&raw);
                                            let items = build_file_context_menu_with_drives(
                                                &tabs[active_tab],
                                                &cfg,
                                                has_clip,
                                                &undo_stack,
                                                &local_drives,
                                                shift && cfg.menu_tools,
                                            );
                                            pending_ctx_menu = Some((items, rx, ry));
                                        }
                                    } else if let Some(dkey) = h.id.strip_prefix("pctile:") {
                                        selected_drive_key = Some(dkey.to_string());
                                        pending_ctx_paths = None;
                                        if let Some(drv) = local_drives
                                            .iter()
                                            .chain(net_drives.iter())
                                            .find(|d| d.key == dkey)
                                            .cloned()
                                        {
                                            let raw = build_drive_context_menu_raw(&drv, &cfg, has_clip);
                                            pending_ctx_default_keys = menu_order::default_menu_keys(&raw);
                                            let items = build_drive_context_menu_opts(&drv, &cfg, has_clip, shift && cfg.menu_tools);
                                            pending_drive_ctx = Some(drv);
                                            pending_ctx_menu = Some((items, rx, ry));
                                        }
                                    } else if let Some(pi_s) = h.id.strip_prefix("navpin:") {
                                        pending_ctx_paths = None;
                                        pending_drive_ctx = None;
                                        if let Ok(pi) = pi_s.parse::<usize>() {
                                            if let Some(pin) = cfg.pins.get(pi) {
                                                let items = build_sidebar_pin_menu(pi, pin, cfg.pins.len(), has_clip);
                                                pending_ctx_menu = Some((items, rx, ry));
                                            }
                                        }
                                    } else if let Some(di_s) = h.id.strip_prefix("navdrv:") {
                                        pending_ctx_paths = None;
                                        if let Ok(di) = di_s.parse::<usize>() {
                                            if let Some(drv) = local_drives.iter().chain(net_drives.iter()).nth(di).cloned() {
                                                let raw = build_drive_context_menu_raw(&drv, &cfg, has_clip);
                                                pending_ctx_default_keys = menu_order::default_menu_keys(&raw);
                                                let items = build_drive_context_menu_opts(&drv, &cfg, has_clip, shift && cfg.menu_tools);
                                                pending_drive_ctx = Some(drv);
                                                pending_ctx_menu = Some((items, rx, ry));
                                            }
                                        }
                                    } else if let Some(kind) = h.id.strip_prefix("navitem:") {
                                        pending_ctx_paths = None;
                                        pending_drive_ctx = None;
                                        let items = build_sidebar_special_menu(kind, &cfg, tabs[active_tab].loc.as_dir());
                                        pending_ctx_menu = Some((items, rx, ry));
                                    }
                                } else {
                                    let (cx, cy, cw, ch) = layout.content_rect;
                                    if mx >= cx && mx < cx + cw && my >= cy && my < cy + ch {
                                        tabs[active_tab].selected.clear();
                                        pending_ctx_paths = None;
                                        pending_drive_ctx = None;
                                        let (_, raw) = build_file_context_menu_raw(
                                            &tabs[active_tab],
                                            &cfg,
                                            has_clip,
                                            &undo_stack,
                                            &local_drives,
                                        );
                                        pending_ctx_default_keys = menu_order::default_menu_keys(&raw);
                                        let items = build_file_context_menu_with_drives(
                                            &tabs[active_tab],
                                            &cfg,
                                            has_clip,
                                            &undo_stack,
                                            &local_drives,
                                            shift && cfg.menu_tools,
                                        );
                                        pending_ctx_menu = Some((items, rx, ry));
                                    }
                                }
                                continue;
                            }

                            // Middle click: open folder in new tab OR close folder tab
                            if bp.detail == 2 {
                                if let Some(ref h) = hit {
                                    if let Some(rest) = h.id.strip_prefix("ftab:") {
                                        if let Ok(ti) = rest.parse::<usize>() {
                                            pending_actions.push(format!("close_tab_idx:{ti}"));
                                        }
                                    } else if let Some(rest) = h.id.strip_prefix("row:") {
                                        if let Ok(idx) = rest.parse::<usize>() {
                                            if let Some(e) = tabs[active_tab].entries.get(idx) {
                                                if e.is_dir {
                                                    let nt = ExplorerTab::new(
                                                        tabs[active_tab].loc.folder_of_entry(e),
                                                        cfg.show_hidden,
                                                        cfg.default_view,
                                                        SortBy::Name,
                                                        false,
                                                        cfg.folders_first,
                                                    );
                                                    tabs.push(nt);
                                                    need_redraw = true;
                                                }
                                            }
                                        }
                                    }
                                }
                                continue;
                            }

                            // Left click — ALWAYS clear any stale context-menu targets immediately!
                            if bp.detail == 1 {
                                pending_ctx_paths = None;
                                pending_drive_ctx = None;
                                let now = Instant::now();
                                let same_hit_elapsed_ms: Option<u128> = hit.as_ref().and_then(|h| {
                                    last_click
                                        .as_ref()
                                        .filter(|(pid, _)| pid == &h.id)
                                        .map(|(_, ts)| now.duration_since(*ts).as_millis())
                                });
                                let is_dbl = same_hit_elapsed_ms.is_some_and(|ms| ms < 420);
                                last_click = hit.as_ref().map(|h| (h.id.clone(), now));

                                if let Some(h) = hit {
                                    if h.id == "btn:close" {
                                        file_drag = None;
                                        drag_ghost.hide(&conn);
                                        xdnd_source.cancel(&conn, win);
                                        if is_daemon {
                                            visible = false;
                                            let _ = conn.unmap_window(win);
                                            surf.release(&conn);
                                            let _ = conn.flush();
                                            mapped = false;
                                        } else {
                                            STOP.store(true, Ordering::SeqCst);
                                        }
                                    } else if h.id == "btn:min" {
                                        iconify_window(&conn, root, win);
                                    } else if h.id == "btn:max" {
                                        toggle_wm_maximize(&conn, root, win);
                                    } else if h.id == "qat:props" {
                                        pending_actions.push("props".into());
                                    } else if h.id == "qat:newfolder" {
                                        pending_actions.push("new_folder".into());
                                    } else if h.id == "tab:?" {
                                        pending_actions.push("about".into());
                                    } else if let Some(tname) = h.id.strip_prefix("tab:") {
                                        if let Some(m_idx) = layout.menubar_rects.iter().position(|r| r.0 == tname) {
                                            let (_, bx, by, _, bh) = layout.menubar_rects[m_idx];
                                            let root_ax = rx - mx + bx;
                                            let root_ay = ry - my + by + bh;
                                            pending_menu_open = Some((m_idx, root_ax, root_ay));
                                        }
                                    } else if h.id == "nav:back" {
                                        pending_actions.push("nav_back".into());
                                    } else if h.id == "nav:fwd" {
                                        pending_actions.push("nav_fwd".into());
                                    } else if h.id == "nav:up" {
                                        pending_actions.push("nav_up".into());
                                    } else if h.id == "nav:recent" {
                                        let mut rec_items: Vec<MenuItem> = tabs[active_tab]
                                            .back
                                            .iter()
                                            .rev()
                                            .take(12)
                                            .enumerate()
                                            .map(|(i, l)| MenuItem::action(format!("hist:{i}"), l.title()))
                                            .collect();
                                        if rec_items.is_empty() {
                                            rec_items.push(MenuItem::action("noop", "(No recent locations)").with_enabled(false));
                                        }
                                        pending_ctx_menu = Some((rec_items, rx, ry + render::sp(18, scale)));
                                    } else if h.id == "addr:refresh" {
                                        pending_actions.push("refresh".into());
                                    } else if h.id == "addr:edit" {
                                        addr_editing = true;
                                        addr_edit = LineEditState::from_selected(tabs[active_tab].loc.address_text());
                                        need_redraw = true;
                                    } else if h.id == "addr:drop" {
                                        let mut items: Vec<MenuItem> = Vec::new();
                                        for (i, hist_s) in cfg.address_history.iter().take(10).enumerate() {
                                            items.push(MenuItem::action(
                                                format!("goto_addr_hist:{i}"),
                                                hist_s.clone(),
                                            ));
                                        }
                                        if !items.is_empty() && !cfg.pins.is_empty() {
                                            items.push(MenuItem::Separator);
                                        }
                                        for (i, p) in cfg.pins.iter().enumerate() {
                                            items.push(MenuItem::action(
                                                format!("goto_pin:{i}"),
                                                p.display().to_string(),
                                            ));
                                        }
                                        if items.is_empty() {
                                            items.push(MenuItem::action("noop", "(empty)").with_enabled(false));
                                        }
                                        let (ax, ay, _, ah) = layout.addr_rect;
                                        pending_ctx_menu = Some((items, rx - mx + ax, ry - my + ay + ah));
                                    } else if h.id == "qfilter:close" {
                                        tabs[active_tab].quick_filter.clear();
                                        tabs[active_tab].quick_filter_open = false;
                                        tabs[active_tab].apply_filter();
                                        need_redraw = true;
                                    } else if let Some(ci_s) = h.id.strip_prefix("col_div:") {
                                        if let Ok(ci) = ci_s.parse::<usize>() {
                                            if ci < 4 {
                                                dragging_col = Some((ci, mx, cfg.col_widths[ci]));
                                            }
                                        }
                                    } else if let Some(ci_s) = h.id.strip_prefix("crumb:") {
                                        if let Ok(ci) = ci_s.parse::<usize>() {
                                            let crumbs = render::build_breadcrumbs(&tabs[active_tab].loc, &local_drives, &net_drives);
                                            if let Some((_, cloc)) = crumbs.get(ci) {
                                                tabs[active_tab].navigate_with_mapped(cloc.clone(), cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                                apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                                window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                                need_redraw = true;
                                            }
                                        }
                                    } else if let Some(ci_s) = h.id.strip_prefix("crumb_chev:") {
                                        if let Ok(ci) = ci_s.parse::<usize>() {
                                            let crumbs = render::build_breadcrumbs(&tabs[active_tab].loc, &local_drives, &net_drives);
                                            if let Some((_, cloc)) = crumbs.get(ci) {
                                                let mut sub_items = Vec::new();
                                                if *cloc == Location::ThisPc {
                                                    for (di, d) in local_drives.iter().chain(net_drives.iter()).enumerate() {
                                                        sub_items.push(MenuItem::action(format!("goto_drv:{di}"), d.name.clone()));
                                                    }
                                                } else if let Location::Dir(ref dp) = cloc {
                                                    let (ents, _) = fs_ops::list_directory(dp, cfg.show_hidden, SortBy::Name, false, true);
                                                    for e in ents.into_iter().filter(|e| e.is_dir).take(30) {
                                                        sub_items.push(MenuItem::action(
                                                            format!("goto_dir:{}", e.path.display()),
                                                            e.name,
                                                        ));
                                                    }
                                                } else if let Location::Archive { archive_path, inner_dir } = cloc {
                                                    let ents = archive_fs::list_for_window(archive_path, inner_dir, None, SortBy::Name, false, true);
                                                    let ents = ents.and_then(Result::ok).unwrap_or_default();
                                                    for e in ents.into_iter().filter(|e| e.is_dir).take(30) {
                                                        let member = e.archive_member.unwrap_or_default();
                                                        sub_items.push(MenuItem::action(
                                                            format!("goto_arc:{}\0{member}", archive_path.display()),
                                                            e.name,
                                                        ));
                                                    }
                                                }
                                                if sub_items.is_empty() {
                                                    sub_items.push(MenuItem::action("noop", "(empty)").with_enabled(false));
                                                }
                                                pending_ctx_menu = Some((sub_items, rx, ry + render::sp(14, scale)));
                                            }
                                        }
                                    } else if h.id == "search:clear" {
                                        tabs[active_tab].filter.clear();
                                        search_select_all = false;
                                        dispatch_tab_search_async(
                                            &mut tabs[active_tab],
                                            active_tab,
                                            false,
                                            &cfg,
                                            &local_drives,
                                            &net_drives,
                                            &mut search_gen,
                                            &search_tx,
                                            &mut search_loading,
                                        );
                                        window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                        need_redraw = true;
                                    } else if h.id == "search:go" {
                                        search_select_all = false;
                                        if !tabs[active_tab].filter.trim().is_empty() {
                                            dispatch_tab_search_async(
                                                &mut tabs[active_tab],
                                                active_tab,
                                                true,
                                                &cfg,
                                                &local_drives,
                                                &net_drives,
                                                &mut search_gen,
                                                &search_tx,
                                                &mut search_loading,
                                            );
                                            window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                        }
                                        search_focused = false;
                                        need_redraw = true;
                                    } else if h.id == "search:box" {
                                        search_focused = true;
                                        search_select_all = false;
                                        need_redraw = true;
                                    } else if h.id == "navitem:qa" {
                                        if is_dbl {
                                            qa_expanded = !qa_expanded;
                                        } else {
                                            tabs[active_tab].navigate_with_mapped(Location::QuickAccess, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                            window_geom::set_window_title(&conn, win, "Quick access");
                                        }
                                        need_redraw = true;
                                    } else if h.id == "navitem:pc" {
                                        if is_dbl {
                                            pc_expanded = !pc_expanded;
                                        } else {
                                            tabs[active_tab].navigate_with_mapped(Location::ThisPc, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                            window_geom::set_window_title(&conn, win, "My PC");
                                        }
                                        need_redraw = true;
                                    } else if h.id == "navitem:recent" {
                                        tabs[active_tab].navigate_with_mapped(Location::Recent, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                        window_geom::set_window_title(&conn, win, "Recent files");
                                        need_redraw = true;
                                    } else if h.id == "navitem:net" {
                                        tabs[active_tab].navigate_with_mapped(Location::Network, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                        window_geom::set_window_title(&conn, win, "Network");
                                        need_redraw = true;
                                    } else if h.id == "navitem:trash" {
                                        tabs[active_tab].navigate_with_mapped(Location::Trash, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                        window_geom::set_window_title(&conn, win, "Recycle Bin");
                                        need_redraw = true;
                                    } else if let Some(rest) = h.id.strip_prefix("unpin:navpin:") {
                                        if let Ok(pi) = rest.parse::<usize>() {
                                            if pi < cfg.pins.len() {
                                                cfg.pins.remove(pi);
                                                cfg.save_pins();
                                                need_redraw = true;
                                            }
                                        }
                                    } else if let Some(rest) = h.id.strip_prefix("navpin:") {
                                        if let Ok(pi) = rest.parse::<usize>() {
                                            if let Some(p) = cfg.pins.get(pi).cloned() {
                                                tabs[active_tab].navigate_with_mapped(Location::Dir(p), cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                                apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                                window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                                need_redraw = true;
                                            }
                                        }
                                    } else if let Some(rest) = h.id.strip_prefix("qatile:") {
                                        if let Ok(pi) = rest.parse::<usize>() {
                                            if let Some(p) = cfg.pins.get(pi).cloned() {
                                                tabs[active_tab].navigate_with_mapped(Location::Dir(p), cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                                apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                                window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                                need_redraw = true;
                                            }
                                        }
                                    } else if let Some(rest) = h.id.strip_prefix("navdrv:") {
                                        if let Ok(di) = rest.parse::<usize>() {
                                            if let Some(drv) = local_drives.iter().chain(net_drives.iter()).nth(di).cloned() {
                                                if drv.locked {
                                                    pending_drive_ctx = Some(drv);
                                                    pending_actions.push("unlock_drive".into());
                                                } else if drv.mapped_target.is_some() && !drv.mounted {
                                                    pending_drive_ctx = Some(drv);
                                                    pending_actions.push("reconnect_drive".into());
                                                } else if !drv.mounted && !drv.dev.is_empty() {
                                                    pending_drive_ctx = Some(drv);
                                                    pending_actions.push("mount_local_drive".into());
                                                } else if let Some(mp) = drv.mount_point {
                                                    tabs[active_tab].navigate_with_mapped(Location::Dir(mp), cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                                    apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                                    need_redraw = true;
                                                }
                                            }
                                        }
                                    } else if let Some(gname) = h.id.strip_prefix("pcgroup:") {
                                        if !cfg.collapsed_groups.remove(gname) {
                                            cfg.collapsed_groups.insert(gname.to_string());
                                        }
                                        need_redraw = true;
                                    } else if let Some(dkey) = h.id.strip_prefix("pctile:") {
                                        selected_drive_key = Some(dkey.to_string());
                                        need_redraw = true;
                                        if is_dbl {
                                            if let Some(drv) = local_drives.iter().chain(net_drives.iter()).find(|d| d.key == dkey).cloned() {
                                                if drv.locked {
                                                    pending_drive_ctx = Some(drv);
                                                    pending_actions.push("unlock_drive".into());
                                                } else if drv.mapped_target.is_some() && !drv.mounted {
                                                    pending_drive_ctx = Some(drv);
                                                    pending_actions.push("reconnect_drive".into());
                                                } else if !drv.mounted && !drv.dev.is_empty() {
                                                    pending_drive_ctx = Some(drv);
                                                    pending_actions.push("mount_local_drive".into());
                                                } else if let Some(mp) = drv.mount_point {
                                                    tabs[active_tab].navigate_with_mapped(Location::Dir(mp), cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                                    apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                                    need_redraw = true;
                                                }
                                            }
                                        }
                                    } else if h.id == "ftab:new" {
                                        pending_actions.push("new_tab".into());
                                    } else if let Some(ti_s) = h.id.strip_prefix("ftab_close:") {
                                        if let Ok(ti) = ti_s.parse::<usize>() {
                                            pending_actions.push(format!("close_tab_idx:{ti}"));
                                        }
                                    } else if let Some(ti_s) = h.id.strip_prefix("ftab:") {
                                        if let Ok(ti) = ti_s.parse::<usize>() {
                                            if ti < tabs.len() {
                                                active_tab = ti;
                                                window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                                need_redraw = true;
                                            }
                                        }
                                    } else if let Some(ci_s) = h.id.strip_prefix("col:") {
                                        active_pane = 0;
                                        if let Ok(ci) = ci_s.parse::<usize>() {
                                            if ci < 4 || ci == 5 || ci == 6 {
                                                let sb = SortBy::from_col(ci);
                                                let tab = &mut tabs[active_tab];
                                                if tab.sort == sb {
                                                    tab.sort_desc = !tab.sort_desc;
                                                } else {
                                                    tab.sort = sb;
                                                    tab.sort_desc = false;
                                                }
                                                tab.sort_preserving_selection(cfg.folders_first);
                                                persist_tab_folder_pref(tab);
                                                need_redraw = true;
                                            }
                                        }
                                    } else if let Some(ei_s) = h.id.strip_prefix("exp:") {
                                        active_pane = 0;
                                        if let Ok(idx) = ei_s.parse::<usize>() {
                                            if tabs[active_tab].toggle_expand_dir(idx, cfg.show_hidden, cfg.folders_first) {
                                                need_redraw = true;
                                            }
                                        }
                                    } else if let Some(star_s) = h.id.strip_prefix("dpane:star:") {
                                        if let Ok(star) = star_s.parse::<u8>() {
                                            if details_pane_state.apply_star_click(star) {
                                                status_notice = Some((
                                                    if details_pane_state.rating == 0 {
                                                        "Cleared rating".into()
                                                    } else {
                                                        format!("Rated {}", "\u{2605}".repeat(details_pane_state.rating as usize))
                                                    },
                                                    Instant::now(),
                                                ));
                                                need_redraw = true;
                                            }
                                        }
                                    } else if h.id == "dpane:tags" {
                                        details_pane_state.tags_editing = true;
                                        details_pane_state.tags_edit = LineEditState::from_end(details_pane_state.tags.join(", "));
                                        addr_editing = false;
                                        search_focused = false;
                                        need_redraw = true;
                                    } else if h.id == "ntfs:diskmgmt" {
                                        let _ = fs_ops::launch_disk_management(None);
                                    } else if h.id == "ntfs:dismiss" {
                                        if let Some(d) = tabs[active_tab].loc.as_dir() {
                                            if let Some(mp) = fs_ops::is_ntfs_mount(d) {
                                                ntfs_dismissed.insert(mp);
                                                need_redraw = true;
                                            }
                                        }
                                    } else if h.id == "pane2:header" {
                                        active_pane = 1;
                                        need_redraw = true;
                                    } else if let Some(ei_s) = h.id.strip_prefix("pane2:exp:") {
                                        active_pane = 1;
                                        if let Ok(idx) = ei_s.parse::<usize>() {
                                            if let Some(ref mut tab2) = secondary_tab {
                                                if tab2.toggle_expand_dir(idx, cfg.show_hidden, cfg.folders_first) {
                                                    need_redraw = true;
                                                }
                                            }
                                        }
                                    } else if let Some(ci_s) = h.id.strip_prefix("pane2:col:") {
                                        active_pane = 1;
                                        if let Ok(ci) = ci_s.parse::<usize>() {
                                            if ci < 4 || ci == 5 || ci == 6 {
                                                if let Some(ref mut tab2) = secondary_tab {
                                                    let sb = SortBy::from_col(ci);
                                                    if tab2.sort == sb {
                                                        tab2.sort_desc = !tab2.sort_desc;
                                                    } else {
                                                        tab2.sort = sb;
                                                        tab2.sort_desc = false;
                                                    }
                                                    tab2.sort_preserving_selection(cfg.folders_first);
                                                    need_redraw = true;
                                                }
                                            }
                                        }
                                    } else if let Some(ri_s) = h.id.strip_prefix("pane2:row:") {
                                        active_pane = 1;
                                        if let Ok(idx) = ri_s.parse::<usize>() {
                                            if let Some(ref mut tab2) = secondary_tab {
                                                if is_dbl {
                                                    tab2.selected.clear();
                                                    tab2.selected.insert(idx);
                                                    tab2.anchor = Some(idx);
                                                    pending_actions.push("open".into());
                                                } else if ctrl {
                                                    if !tab2.selected.remove(&idx) {
                                                        tab2.selected.insert(idx);
                                                    }
                                                    tab2.anchor = Some(idx);
                                                } else if shift {
                                                    if let Some(anc) = tab2.anchor {
                                                        let p0 = tab2.filtered.iter().position(|&x| x == anc);
                                                        let p1 = tab2.filtered.iter().position(|&x| x == idx);
                                                        if let (Some(a), Some(b)) = (p0, p1) {
                                                            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                                                            tab2.selected.clear();
                                                            for &fi in &tab2.filtered[lo..=hi] {
                                                                tab2.selected.insert(fi);
                                                            }
                                                        }
                                                    } else {
                                                        tab2.selected.clear();
                                                        tab2.selected.insert(idx);
                                                        tab2.anchor = Some(idx);
                                                    }
                                                } else {
                                                    tab2.selected.clear();
                                                    tab2.selected.insert(idx);
                                                    tab2.anchor = Some(idx);
                                                }
                                                need_redraw = true;
                                            }
                                        }
                                    } else if h.id == "status:details" {
                                        tabs[active_tab].view = ViewMode::Details;
                                        persist_tab_folder_pref(&tabs[active_tab]);
                                        need_redraw = true;
                                    } else if h.id == "status:large" {
                                        tabs[active_tab].view = ViewMode::LargeIcons;
                                        persist_tab_folder_pref(&tabs[active_tab]);
                                        need_redraw = true;
                                    } else if h.id == "status:slider" {
                                        let (sx, _, sw, _) = layout.slider_rect;
                                        dragging_zoom = true;
                                        if tabs[active_tab].loc != Location::ThisPc {
                                            tabs[active_tab].view = fs_ops::zoom_step_from_x(mx, sx, sw);
                                            persist_tab_folder_pref(&tabs[active_tab]);
                                        }
                                        need_redraw = true;
                                    } else if h.id == "nav:scroll" {
                                        if let Some(sb) = layout.nav_sb {
                                            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                                                nav_sb_grab = Some(grab);
                                                dragging_nav_scroll = true;
                                                if let Some(ns) = jumped {
                                                    nav_scroll = ns;
                                                }
                                                need_redraw = true;
                                            }
                                        }
                                    } else if h.id == "scroll:thumb" {
                                        if let Some(sb) = layout.content_sb {
                                            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                                                content_sb_grab = Some(grab);
                                                dragging_content_scroll = true;
                                                if let Some(ns) = jumped {
                                                    tabs[active_tab].scroll = ns;
                                                }
                                                need_redraw = true;
                                            }
                                        }
                                    } else if h.id == "pane2:scroll:thumb" {
                                        if let Some(sb) = layout.pane2_sb {
                                            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                                                active_pane = 1;
                                                pane2_sb_grab = Some(grab);
                                                dragging_content_scroll = true;
                                                if let Some(ns) = jumped {
                                                    if let Some(ref mut tab2) = secondary_tab {
                                                        tab2.scroll = ns;
                                                    }
                                                }
                                                need_redraw = true;
                                            }
                                        }
                                    } else if let Some(ri_s) = h.id.strip_prefix("row:") {
                                        active_pane = 0;
                                        if details_pane_state.tags_editing {
                                            details_pane_state.commit_tags();
                                        }
                                        if let Ok(idx) = ri_s.parse::<usize>() {
                                            let tab = &mut tabs[active_tab];
                                            let was_selected = tab.selected.contains(&idx);
                                            let was_sole_selected =
                                                tab.selected.len() == 1 && was_selected;
                                            let was_multi_selected =
                                                tab.selected.len() > 1 && was_selected;
                                            let mut collapse_on_release = false;
                                            let mut rename_on_release = false;

                                            if is_dbl {
                                                file_drag = None;
                                                tab.selected.clear();
                                                tab.selected.insert(idx);
                                                pending_actions.push("open".into());
                                            } else if ctrl {
                                                if !tab.selected.remove(&idx) {
                                                    tab.selected.insert(idx);
                                                }
                                                tab.anchor = Some(idx);
                                            } else if shift {
                                                if let Some(anc) = tab.anchor {
                                                    let p0 = tab.filtered.iter().position(|&x| x == anc);
                                                    let p1 = tab.filtered.iter().position(|&x| x == idx);
                                                    if let (Some(a), Some(b)) = (p0, p1) {
                                                        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                                                        tab.selected.clear();
                                                        for &fi in &tab.filtered[lo..=hi] {
                                                            tab.selected.insert(fi);
                                                        }
                                                    }
                                                } else {
                                                    tab.selected.clear();
                                                    tab.selected.insert(idx);
                                                    tab.anchor = Some(idx);
                                                }
                                            } else if was_multi_selected {
                                                // Keep multi-selection intact for dragging; collapse on release if not dragged
                                                collapse_on_release = true;
                                            } else if (tab.loc.as_dir().is_some()
                                                || matches!(tab.loc, Location::Search { .. } | Location::Recent))
                                                && should_trigger_slow_click_rename(
                                                    was_sole_selected,
                                                    is_dbl,
                                                    same_hit_elapsed_ms,
                                                )
                                            {
                                                // Defer slow-click rename to release so dragging a selected item still works
                                                rename_on_release = true;
                                            } else {
                                                tab.selected.clear();
                                                tab.selected.insert(idx);
                                                tab.anchor = Some(idx);
                                            }

                                            // Arm XDND + internal file drag for real filesystem entries (Dir, Search, Recent!)
                                            if !is_dbl
                                                && (tab.loc.as_dir().is_some()
                                                    || matches!(tab.loc, Location::Search { .. } | Location::Recent))
                                                && tab.selected.contains(&idx)
                                            {
                                                let real_paths: Vec<PathBuf> = tab
                                                    .selected_entries()
                                                    .into_iter()
                                                    .filter(|e| {
                                                        e.archive_member.is_none()
                                                            && e.path.symlink_metadata().is_ok()
                                                    })
                                                    .map(|e| e.path.clone())
                                                    .collect();
                                                if !real_paths.is_empty() {
                                                    if let Some(ent) = tab.entries.get(idx) {
                                                        file_drag = Some(PendingFileDrag {
                                                            pressed_idx: idx,
                                                            collapse_on_release,
                                                            rename_on_release,
                                                            start_mx: mx,
                                                            start_my: my,
                                                            paths: real_paths,
                                                            primary_name: ent.name.clone(),
                                                            primary_icon: ent.icon_name.clone(),
                                                            primary_is_image: ent.is_image,
                                                            primary_path: ent.path.clone(),
                                                            active: false,
                                                        });
                                                    }
                                                }
                                            }
                                            need_redraw = true;
                                        }
                                    }
                                } else if !cfg.native_frame && my < layout.title_h_px {
                                    // Drag frameless titlebar to move window!
                                    send_wm_moveresize(&conn, root, win, rx, ry, 8);
                                } else {
                                    // Click empty space inside secondary pane (if Dual Pane active)
                                    if let Some((px2, py2, pw2, ph2)) = layout.pane2_content_rect {
                                        if mx >= px2 && mx < px2 + pw2 && my >= py2 && my < py2 + ph2 {
                                            active_pane = 1;
                                            if let Some(ref mut tab2) = secondary_tab {
                                                let is_empty_dbl = last_click
                                                    .as_ref()
                                                    .map(|(pid, ts)| pid == "empty:pane2" && now.duration_since(*ts) < Duration::from_millis(420))
                                                    .unwrap_or(false);
                                                last_click = Some(("empty:pane2".into(), now));
                                                if is_empty_dbl && cfg.double_click_up {
                                                    if let (Some(up_loc), _) = resolve_up_for_location(&tab2.loc, &local_drives, &net_drives) {
                                                        tab2.navigate_with_mapped(up_loc, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                                    }
                                                } else if !ctrl {
                                                    tab2.selected.clear();
                                                }
                                            }
                                            need_redraw = true;
                                            continue;
                                        }
                                    }
                                    // Click empty space inside content pane -> clear selection / start rubber-band / dbl-click up
                                    let (cx, cy, cw, ch) = layout.content_rect;
                                    if mx >= cx && mx < cx + cw && my >= cy && my < cy + ch {
                                        active_pane = 0;
                                        if details_pane_state.tags_editing {
                                            details_pane_state.commit_tags();
                                        }
                                        let is_empty_dbl = last_click
                                            .as_ref()
                                            .map(|(pid, ts)| pid == "empty:content" && now.duration_since(*ts) < Duration::from_millis(420))
                                            .unwrap_or(false);
                                        last_click = Some(("empty:content".into(), now));
                                        if is_empty_dbl && cfg.double_click_up && tabs[active_tab].loc != Location::ThisPc {
                                            pending_actions.push("nav_up".into());
                                        } else {
                                            if !ctrl {
                                                tabs[active_tab].selected.clear();
                                                selected_drive_key = None;
                                            }
                                            rubber_origin = Some((mx, my));
                                            need_redraw = true;
                                        }
                                    }
                                }
                            }
                        }
                        Event::ButtonRelease(br) if br.detail == 1 => {
                            drag_ghost.hide(&conn);
                            if let Some(drag) = file_drag.take() {
                                if drag.active {
                                    cursors.set(&conn, win, CursorKind::Arrow);
                                    let mx = br.event_x as i32;
                                    let my = br.event_y as i32;
                                    let rx = br.root_x as i32;
                                    let ry = br.root_y as i32;
                                    let ctrl = (u16::from(br.state) & 4) != 0;
                                    let inside_win = mx >= 0
                                        && my >= 0
                                        && mx < cur_w as i32
                                        && my < cur_h as i32;
                                    let on_self = inside_win
                                        && drag_ghost::topmost_is_self(&conn, root, win, None, rx, ry);

                                    if !on_self && xdnd_source.current_target().is_some() {
                                        // External XDND drop (keeps uri_payload alive for async SelectionRequests!)
                                        let _ = xdnd_source.finish_drop(&conn, win, br.time);
                                    } else {
                                        xdnd_source.cancel(&conn, win);
                                        if on_self {
                                            execute_internal_drop(
                                                mx,
                                                my,
                                                ctrl,
                                                &drag.paths,
                                                &layout,
                                                &tabs,
                                                active_tab,
                                                &cfg,
                                                &local_drives,
                                                &net_drives,
                                                &mut active_jobs,
                                                &mut status_notice,
                                            );
                                        }
                                    }
                                    need_redraw = true;
                                } else {
                                    xdnd_source.cancel(&conn, win);
                                    if drag.collapse_on_release {
                                        let tab = &mut tabs[active_tab];
                                        if drag.pressed_idx < tab.entries.len() {
                                            tab.selected.clear();
                                            tab.selected.insert(drag.pressed_idx);
                                            tab.anchor = Some(drag.pressed_idx);
                                            need_redraw = true;
                                        }
                                    } else if drag.rename_on_release {
                                        let tab = &mut tabs[active_tab];
                                        if tab.loc.as_dir().is_some()
                                            || matches!(tab.loc, Location::Search { .. } | Location::Recent)
                                        {
                                            if let Some(ent) = tab.entries.get(drag.pressed_idx) {
                                                inline_rename = Some(InlineRename::start(
                                                    drag.pressed_idx,
                                                    &ent.name,
                                                    ent.is_dir,
                                                ));
                                                last_click = None;
                                                need_redraw = true;
                                            }
                                        }
                                    }
                                }
                            }
                            if dragging_splitter {
                                dragging_splitter = false;
                                cfg.save_key("nav_width", json!(cfg.nav_width));
                            }
                            if dragging_col.take().is_some() {
                                cfg.save_key("columns", json!(cfg.col_widths));
                                cursors.set(&conn, win, CursorKind::Arrow);
                            }
                            if dragging_zoom {
                                dragging_zoom = false;
                                need_redraw = true;
                            }
                            if dragging_nav_scroll || nav_sb_grab.is_some() {
                                dragging_nav_scroll = false;
                                nav_sb_grab = None;
                                need_redraw = true;
                            }
                            if dragging_content_scroll
                                || content_sb_grab.is_some()
                                || pane2_sb_grab.is_some()
                            {
                                dragging_content_scroll = false;
                                content_sb_grab = None;
                                pane2_sb_grab = None;
                                need_redraw = true;
                            }
                            if rubber_origin.is_some() || rubber_band.is_some() {
                                rubber_origin = None;
                                rubber_band = None;
                                need_redraw = true;
                            }
                        }
                        Event::KeyPress(kp) => {
                            let ks = pkeys.group0_keysym(kp.detail);
                            let mods = u16::from(kp.state);
                            let ctrl = (mods & 4) != 0;
                            let shift = (mods & 1) != 0;
                            let alt = (mods & 8) != 0;

                            // Keyboard input clears any stale right-click context targets immediately!
                            pending_ctx_paths = None;
                            pending_drive_ctx = None;

                            // Cancel active file drag & unmap floating ghost immediately on Escape
                            if ks == XK_ESCAPE && file_drag.as_ref().is_some_and(|d| d.active) {
                                file_drag = None;
                                drag_ghost.hide(&conn);
                                xdnd_source.cancel(&conn, win);
                                cursors.set(&conn, win, CursorKind::Arrow);
                                need_redraw = true;
                                continue;
                            }

                            // Inline F2 / Slow-Click Rename mode (full cursor, selection, UTF-8/Cyrillic, clipboard)
                            if inline_rename.is_some() {
                                if ks == XK_ESCAPE {
                                    inline_rename = None;
                                    need_redraw = true;
                                } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                                    commit_inline_rename(
                                        &mut inline_rename,
                                        &mut tabs[active_tab],
                                        &cfg,
                                        &mut undo_stack,
                                        &mut status_notice,
                                    );
                                    need_redraw = true;
                                } else if let Some(ref mut ren) = inline_rename {
                                    if ctrl && ks == b'a' as u32 {
                                        ren.select_all();
                                        need_redraw = true;
                                    } else if ctrl && ks == b'c' as u32 {
                                        let sel = ren.selected_text();
                                        let txt = if sel.is_empty() { ren.text.clone() } else { sel.to_string() };
                                        clipboard.set_text(&conn, win, txt);
                                    } else if ctrl && ks == b'x' as u32 {
                                        let sel = ren.selected_text();
                                        if !sel.is_empty() {
                                            clipboard.set_text(&conn, win, sel.to_string());
                                            ren.delete_selection();
                                            need_redraw = true;
                                        }
                                    } else if ctrl && ks == b'v' as u32 {
                                        if let Some(pasted) = clipboard.read_text(&conn, win, false, Duration::from_millis(250)) {
                                            if ren.insert_str(&pasted) {
                                                need_redraw = true;
                                            }
                                        }
                                    } else if ks == XK_BACKSPACE {
                                        let changed = if ctrl { ren.backspace_word() } else { ren.backspace() };
                                        if changed {
                                            need_redraw = true;
                                        }
                                    } else if ks == XK_DELETE {
                                        if ren.delete_forward() {
                                            need_redraw = true;
                                        }
                                    } else if ks == XK_LEFT {
                                        ren.move_left(shift);
                                        need_redraw = true;
                                    } else if ks == XK_RIGHT {
                                        ren.move_right(shift);
                                        need_redraw = true;
                                    } else if ks == XK_HOME {
                                        ren.move_home(shift);
                                        need_redraw = true;
                                    } else if ks == XK_END {
                                        ren.move_end(shift);
                                        need_redraw = true;
                                    } else if !ctrl && !alt {
                                        let ch = xkb_text.decode_char(kp.detail, mods).or_else(|| {
                                            let sym = pkeys.shifted_keysym(kp.detail, shift);
                                            keysym_to_char(sym)
                                        });
                                        if let Some(c) = ch {
                                            if ren.insert_char(c) {
                                                need_redraw = true;
                                            }
                                        }
                                    }
                                }
                                continue;
                            }

                            // Inline Address Bar edit mode (full cursor, selection, Ctrl+A/C/X/V, Tab autocomplete, smb/sftp mount)
                            if addr_editing {
                                if ks == XK_ESCAPE {
                                    addr_editing = false;
                                    need_redraw = true;
                                } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                                    let typed = addr_edit.text.trim().to_string();
                                    addr_editing = false;
                                    if !typed.is_empty() {
                                        cfg.push_address_history(&typed);
                                        if typed.starts_with("smb://") || typed.starts_with("sftp://") || typed.starts_with("\\\\") {
                                            pending_actions.push(format!("mount_and_open_uri:{typed}"));
                                        } else {
                                            let (loc, sel) = parse_target_with_drives(&typed, false, &local_drives, &net_drives);
                                            icons.cancel_pending_folder_thumbs();
                                            tabs[active_tab].navigate_with_mapped(loc, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                            apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                            if let Some(sp) = sel {
                                                if let Some(i) = tabs[active_tab].entries.iter().position(|e| e.path == sp) {
                                                    tabs[active_tab].selected.insert(i);
                                                }
                                            }
                                            window_geom::set_window_title(
                                                &conn,
                                                win,
                                                &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                                            );
                                        }
                                    }
                                    need_redraw = true;
                                } else if ks == XK_TAB {
                                    if let Some(comp) = autocomplete_address_path(&addr_edit.text) {
                                        addr_edit.set_text_end(comp);
                                        need_redraw = true;
                                    }
                                } else if ctrl && ks == b'a' as u32 {
                                    addr_edit.select_all();
                                    need_redraw = true;
                                } else if ctrl && ks == b'c' as u32 {
                                    let sel = addr_edit.selected_text();
                                    let txt = if sel.is_empty() { addr_edit.text.clone() } else { sel.to_string() };
                                    clipboard.set_text(&conn, win, txt);
                                } else if ctrl && ks == b'x' as u32 {
                                    let sel = addr_edit.selected_text();
                                    if !sel.is_empty() {
                                        clipboard.set_text(&conn, win, sel.to_string());
                                        addr_edit.delete_selection();
                                        need_redraw = true;
                                    }
                                } else if ctrl && ks == b'v' as u32 {
                                    if let Some(pasted) = clipboard.read_text(&conn, win, false, Duration::from_millis(250)) {
                                        if addr_edit.insert_str(&pasted) {
                                            need_redraw = true;
                                        }
                                    }
                                } else if ks == XK_BACKSPACE {
                                    let changed = if ctrl { addr_edit.backspace_word() } else { addr_edit.backspace() };
                                    if changed {
                                        need_redraw = true;
                                    }
                                } else if ks == XK_DELETE {
                                    if addr_edit.delete_forward() {
                                        need_redraw = true;
                                    }
                                } else if ks == XK_LEFT {
                                    addr_edit.move_left(shift);
                                    need_redraw = true;
                                } else if ks == XK_RIGHT {
                                    addr_edit.move_right(shift);
                                    need_redraw = true;
                                } else if ks == XK_HOME {
                                    addr_edit.move_home(shift);
                                    need_redraw = true;
                                } else if ks == XK_END {
                                    addr_edit.move_end(shift);
                                    need_redraw = true;
                                } else if !ctrl && !alt {
                                    let ch = xkb_text.decode_char(kp.detail, mods).or_else(|| {
                                        let sym = pkeys.shifted_keysym(kp.detail, shift);
                                        keysym_to_char(sym)
                                    });
                                    if let Some(c) = ch {
                                        if addr_edit.insert_char(c) {
                                            need_redraw = true;
                                        }
                                    }
                                }
                                continue;
                            }

                            // Search box typing mode (global non-typing shortcuts still work; Down enters file list!)
                            if search_focused {
                                let is_global_passthrough = (ctrl && matches!(ks, k if k == b't' as u32 || k == b'w' as u32 || k == b'n' as u32))
                                    || (alt && matches!(ks, XK_LEFT | XK_RIGHT | XK_UP))
                                    || ks == XK_F5;
                                if !is_global_passthrough {
                                    if ks == XK_DOWN {
                                        search_focused = false;
                                        search_select_all = false;
                                        let tab = &mut tabs[active_tab];
                                        if let Some(&first_idx) = tab.filtered.first() {
                                            tab.selected.clear();
                                            tab.selected.insert(first_idx);
                                            tab.anchor = Some(first_idx);
                                            tab.scroll = 0;
                                        }
                                        need_redraw = true;
                                    } else if ctrl && ks == b'a' as u32 {
                                        if !tabs[active_tab].filter.is_empty() {
                                            search_select_all = true;
                                            need_redraw = true;
                                        }
                                    } else if ctrl && ks == b'c' as u32 {
                                        if !tabs[active_tab].filter.is_empty() {
                                            clipboard.set_text(&conn, win, tabs[active_tab].filter.clone());
                                        }
                                    } else if ctrl && ks == b'x' as u32 {
                                        if !tabs[active_tab].filter.is_empty() {
                                            clipboard.set_text(&conn, win, tabs[active_tab].filter.clone());
                                            tabs[active_tab].filter.clear();
                                            search_select_all = false;
                                            dispatch_tab_search_async(
                                                &mut tabs[active_tab],
                                                active_tab,
                                                false,
                                                &cfg,
                                                &local_drives,
                                                &net_drives,
                                                &mut search_gen,
                                                &search_tx,
                                                &mut search_loading,
                                            );
                                            need_redraw = true;
                                        }
                                    } else if ctrl && ks == b'v' as u32 {
                                        if let Some(pasted) = clipboard.read_text(&conn, win, false, Duration::from_millis(200)) {
                                            let cleaned: String = pasted.chars().filter(|&c| c != '\r' && c != '\n').collect();
                                            if !cleaned.is_empty() {
                                                if search_select_all {
                                                    tabs[active_tab].filter.clear();
                                                    search_select_all = false;
                                                }
                                                tabs[active_tab].filter.push_str(&cleaned);
                                                dispatch_tab_search_async(
                                                    &mut tabs[active_tab],
                                                    active_tab,
                                                    false,
                                                    &cfg,
                                                    &local_drives,
                                                    &net_drives,
                                                    &mut search_gen,
                                                    &search_tx,
                                                    &mut search_loading,
                                                );
                                                need_redraw = true;
                                            }
                                        }
                                    } else if ctrl && ks == XK_BACKSPACE {
                                        tabs[active_tab].filter.clear();
                                        search_select_all = false;
                                        dispatch_tab_search_async(
                                            &mut tabs[active_tab],
                                            active_tab,
                                            false,
                                            &cfg,
                                            &local_drives,
                                            &net_drives,
                                            &mut search_gen,
                                            &search_tx,
                                            &mut search_loading,
                                        );
                                        window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                        need_redraw = true;
                                    } else if ks == XK_ESCAPE {
                                        tabs[active_tab].filter.clear();
                                        search_select_all = false;
                                        search_focused = false;
                                        dispatch_tab_search_async(
                                            &mut tabs[active_tab],
                                            active_tab,
                                            false,
                                            &cfg,
                                            &local_drives,
                                            &net_drives,
                                            &mut search_gen,
                                            &search_tx,
                                            &mut search_loading,
                                        );
                                        window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                        need_redraw = true;
                                    } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                                        search_select_all = false;
                                        if !tabs[active_tab].filter.trim().is_empty() {
                                            dispatch_tab_search_async(
                                                &mut tabs[active_tab],
                                                active_tab,
                                                true,
                                                &cfg,
                                                &local_drives,
                                                &net_drives,
                                                &mut search_gen,
                                                &search_tx,
                                                &mut search_loading,
                                            );
                                            window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                        }
                                        search_focused = false;
                                        need_redraw = true;
                                    } else if ks == XK_BACKSPACE {
                                        if search_select_all {
                                            tabs[active_tab].filter.clear();
                                            search_select_all = false;
                                        } else {
                                            tabs[active_tab].filter.pop();
                                        }
                                        dispatch_tab_search_async(
                                            &mut tabs[active_tab],
                                            active_tab,
                                            false,
                                            &cfg,
                                            &local_drives,
                                            &net_drives,
                                            &mut search_gen,
                                            &search_tx,
                                            &mut search_loading,
                                        );
                                        window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                        need_redraw = true;
                                    } else if ks == XK_DELETE && search_select_all {
                                        tabs[active_tab].filter.clear();
                                        search_select_all = false;
                                        dispatch_tab_search_async(
                                            &mut tabs[active_tab],
                                            active_tab,
                                            false,
                                            &cfg,
                                            &local_drives,
                                            &net_drives,
                                            &mut search_gen,
                                            &search_tx,
                                            &mut search_loading,
                                        );
                                        window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                        need_redraw = true;
                                    } else if !ctrl && !alt {
                                        let ch = xkb_text.decode_char(kp.detail, mods).or_else(|| {
                                            let sym = pkeys.shifted_keysym(kp.detail, shift);
                                            keysym_to_char(sym)
                                        });
                                        if let Some(c) = ch {
                                            if search_select_all {
                                                tabs[active_tab].filter.clear();
                                                search_select_all = false;
                                            }
                                            tabs[active_tab].filter.push(c);
                                            dispatch_tab_search_async(
                                                &mut tabs[active_tab],
                                                active_tab,
                                                false,
                                                &cfg,
                                                &local_drives,
                                                &net_drives,
                                                &mut search_gen,
                                                &search_tx,
                                                &mut search_loading,
                                            );
                                            window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                            need_redraw = true;
                                        }
                                    }
                                    continue;
                                }
                            }

                            // Local Quick-Filter Bar typing mode (`Ctrl+I` — filters current folder without deep search!)
                            if tabs[active_tab].quick_filter_open {
                                if ks == XK_ESCAPE {
                                    tabs[active_tab].quick_filter.clear();
                                    tabs[active_tab].quick_filter_open = false;
                                    tabs[active_tab].apply_filter();
                                    need_redraw = true;
                                    continue;
                                } else if ks == XK_RETURN || ks == XK_KP_ENTER || ks == XK_DOWN {
                                    tabs[active_tab].quick_filter_open = false;
                                    if let Some(&first_idx) = tabs[active_tab].filtered.first() {
                                        tabs[active_tab].selected.clear();
                                        tabs[active_tab].selected.insert(first_idx);
                                        tabs[active_tab].anchor = Some(first_idx);
                                    }
                                    need_redraw = true;
                                    continue;
                                } else if ks == XK_BACKSPACE {
                                    tabs[active_tab].quick_filter.pop();
                                    tabs[active_tab].apply_filter();
                                    tabs[active_tab].scroll = 0;
                                    need_redraw = true;
                                    continue;
                                } else if !ctrl && !alt {
                                    let ch = xkb_text.decode_char(kp.detail, mods).or_else(|| {
                                        let sym = pkeys.shifted_keysym(kp.detail, shift);
                                        keysym_to_char(sym)
                                    });
                                    if let Some(c) = ch {
                                        tabs[active_tab].quick_filter.push(c);
                                        tabs[active_tab].apply_filter();
                                        tabs[active_tab].scroll = 0;
                                        need_redraw = true;
                                        continue;
                                    }
                                }
                            }

                            // Details Pane inline Tags editor input
                            if details_pane_state.tags_editing {
                                if ks == XK_ESCAPE {
                                    details_pane_state.tags_editing = false;
                                    details_pane_state.tags_edit =
                                        LineEditState::from_end(details_pane_state.tags.join(", "));
                                    need_redraw = true;
                                    continue;
                                } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                                    if details_pane_state.commit_tags() {
                                        status_notice = Some(("Saved tags".into(), Instant::now()));
                                    }
                                    need_redraw = true;
                                    continue;
                                } else if ks == XK_BACKSPACE {
                                    details_pane_state.tags_edit.backspace();
                                    need_redraw = true;
                                    continue;
                                } else if !ctrl && !alt {
                                    let ch = xkb_text.decode_char(kp.detail, mods).or_else(|| {
                                        let sym = pkeys.shifted_keysym(kp.detail, shift);
                                        keysym_to_char(sym)
                                    });
                                    if let Some(c) = ch {
                                        if !c.is_control() {
                                            details_pane_state.tags_edit.insert_char(c);
                                            need_redraw = true;
                                            continue;
                                        }
                                    }
                                }
                                continue;
                            }

                            // Global Explorer keyboard shortcuts (layout-independent group0 keysym)
                            if ks == XK_F1 {
                                pending_actions.push("about".into());
                            } else if ks == XK_F2 {
                                pending_actions.push("rename".into());
                            } else if ks == XK_F3 {
                                pending_actions.push("toggle_dual_pane".into());
                            } else if shift && ks == XK_F5 {
                                pending_actions.push("dual_copy".into());
                            } else if shift && ks == XK_F6 {
                                pending_actions.push("dual_move".into());
                            } else if ks == XK_F5 || (ctrl && ks == b'r' as u32) {
                                pending_actions.push("refresh".into());
                            } else if alt && ks == b'p' as u32 {
                                pending_actions.push("toggle_details_pane".into());
                            } else if !ctrl && !alt && !shift && ks == XK_TAB && dual_pane && secondary_tab.is_some() {
                                active_pane = 1 - active_pane;
                                need_redraw = true;
                            } else if ks == XK_F11 {
                                toggle_wm_maximize(&conn, root, win);
                            } else if ks == XK_MENU || (shift && ks == XK_F10) {
                                // Open context menu at selected item (or content pane center)
                                let (win_x, win_y) = window_geom::query_outer_geometry(&conn, root, win)
                                    .map(|(ox, oy, _, _)| (ox, oy))
                                    .unwrap_or((0, 0));
                                let tab = &tabs[active_tab];
                                let (px, py) = if let Some(sel_idx) = tab.anchor.or_else(|| tab.selected.iter().next().copied()) {
                                    layout
                                        .item_rects
                                        .iter()
                                        .find(|r| r.0 == sel_idx)
                                        .map(|r| (win_x + r.1 + render::sp(40, scale), win_y + r.2 + r.4))
                                        .unwrap_or((win_x + layout.content_rect.0 + 40, win_y + layout.content_rect.1 + 40))
                                } else {
                                    (win_x + layout.content_rect.0 + 40, win_y + layout.content_rect.1 + 40)
                                };
                                let has_clip = clipboard_has_pasteable(&clip_files, &clipboard, &conn, win);
                                let (_, raw) = build_file_context_menu_raw(tab, &cfg, has_clip, &undo_stack, &local_drives);
                                pending_ctx_default_keys = menu_order::default_menu_keys(&raw);
                                let items = build_file_context_menu_with_drives(tab, &cfg, has_clip, &undo_stack, &local_drives, false);
                                pending_ctx_paths = (!tab.selected.is_empty()).then(|| tab.selected_paths());
                                pending_ctx_menu = Some((items, px, py));
                            } else if alt && ks == XK_LEFT {
                                pending_actions.push("nav_back".into());
                            } else if alt && ks == XK_RIGHT {
                                pending_actions.push("nav_fwd".into());
                            } else if alt && ks == XK_UP {
                                pending_actions.push("nav_up".into());
                            } else if alt && ks == XK_RETURN {
                                pending_actions.push("props".into());
                            } else if alt && (b'1' as u32..=b'9' as u32).contains(&ks) {
                                let ti = (ks - b'1' as u32) as usize;
                                if ti < tabs.len() {
                                    active_tab = ti;
                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                    need_redraw = true;
                                }
                            } else if ctrl && (ks == XK_PRIOR || ks == XK_NEXT) {
                                if tabs.len() > 1 {
                                    active_tab = if ks == XK_PRIOR {
                                        (active_tab + tabs.len() - 1) % tabs.len()
                                    } else {
                                        (active_tab + 1) % tabs.len()
                                    };
                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                    need_redraw = true;
                                }
                            } else if (ctrl && ks == b'l' as u32) || (alt && ks == b'd' as u32) {
                                addr_editing = true;
                                addr_edit = LineEditState::from_selected(tabs[active_tab].loc.address_text());
                                need_redraw = true;
                            } else if ctrl && ks == b'i' as u32 {
                                tabs[active_tab].quick_filter_open = !tabs[active_tab].quick_filter_open;
                                if !tabs[active_tab].quick_filter_open {
                                    tabs[active_tab].quick_filter.clear();
                                    tabs[active_tab].apply_filter();
                                }
                                need_redraw = true;
                            } else if ctrl && (ks == b'f' as u32 || ks == b'e' as u32) {
                                search_focused = true;
                                search_select_all = !tabs[active_tab].filter.is_empty();
                                need_redraw = true;
                            } else if ctrl && shift && ks == b't' as u32 {
                                // Reopen last closed tab!
                                if let Some(reopen_loc) = closed_tabs.pop() {
                                    let mut nt = ExplorerTab::new(
                                        reopen_loc,
                                        cfg.show_hidden,
                                        cfg.default_view,
                                        SortBy::Name,
                                        false,
                                        cfg.folders_first,
                                    );
                                    nt.reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                                    apply_saved_folder_pref(&mut nt, cfg.folders_first);
                                    tabs.push(nt);
                                    active_tab = tabs.len() - 1;
                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                    need_redraw = true;
                                }
                            } else if ctrl && ks == b't' as u32 {
                                pending_actions.push("new_tab".into());
                            } else if ctrl && !shift && ks == b'n' as u32 {
                                pending_actions.push("new_window".into());
                            } else if ctrl && ks == b'w' as u32 {
                                pending_actions.push("close_tab".into());
                            } else if ctrl && ks == XK_TAB {
                                if tabs.len() > 1 {
                                    active_tab = if shift {
                                        (active_tab + tabs.len() - 1) % tabs.len()
                                    } else {
                                        (active_tab + 1) % tabs.len()
                                    };
                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                    need_redraw = true;
                                }
                            } else if ctrl && shift && ks == b'n' as u32 {
                                pending_actions.push("new_folder".into());
                            } else if ctrl && ks == b'h' as u32 {
                                pending_actions.push("toggle_hidden".into());
                            } else if ctrl && ks == b'a' as u32 {
                                pending_actions.push("select_all".into());
                            } else if ctrl && shift && ks == b'c' as u32 {
                                pending_actions.push("copy_path".into());
                            } else if ctrl && ks == b'c' as u32 {
                                pending_actions.push("copy".into());
                            } else if ctrl && ks == b'x' as u32 {
                                pending_actions.push("cut".into());
                            } else if ctrl && ks == b'v' as u32 {
                                pending_actions.push("paste".into());
                            } else if ctrl && ks == 0x20 {
                                pending_actions.push("quick_look".into());
                            } else if ctrl && !shift && ks == b'd' as u32 {
                                pending_actions.push("duplicate".into());
                            } else if ctrl && ks == b'z' as u32 {
                                pending_actions.push(if shift { "redo".into() } else { "undo".into() });
                            } else if ctrl && ks == b'y' as u32 {
                                pending_actions.push("redo".into());
                            } else if ks == XK_DELETE {
                                pending_actions.push(if shift { "perm_delete".into() } else { "trash".into() });
                            } else if ks == XK_BACKSPACE {
                                pending_actions.push("nav_back".into());
                            } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                                if tabs[active_tab].loc == Location::ThisPc {
                                    if let Some(ref dkey) = selected_drive_key {
                                        if let Some(drv) = local_drives.iter().chain(net_drives.iter()).find(|d| &d.key == dkey).cloned() {
                                            pending_drive_ctx = Some(drv);
                                            pending_actions.push("open_drive".into());
                                        }
                                    }
                                } else {
                                    pending_actions.push("open".into());
                                }
                            } else if ks == XK_ESCAPE {
                                if !type_ahead_buf.is_empty() {
                                    type_ahead_buf.clear();
                                    type_ahead_ts = None;
                                    need_redraw = true;
                                } else if !cut_paths.is_empty() {
                                    cut_paths.clear();
                                    clip_is_cut = false;
                                    need_redraw = true;
                                }
                            } else if matches!(ks, XK_DOWN | XK_UP | XK_LEFT | XK_RIGHT | XK_HOME | XK_END | XK_PRIOR | XK_NEXT) {
                                let cols = layout.visible_cols.max(1) as usize;
                                let vis_rows = layout.visible_rows.max(1) as usize;
                                if tabs[active_tab].loc == Location::ThisPc {
                                    // Grid-aware keyboard navigation over This PC drive tiles!
                                    let all_keys: Vec<String> = local_drives
                                        .iter()
                                        .chain(net_drives.iter())
                                        .map(|d| d.key.clone())
                                        .collect();
                                    if !all_keys.is_empty() {
                                        let cur = selected_drive_key
                                            .as_ref()
                                            .and_then(|k| all_keys.iter().position(|x| x == k));
                                        let next = match (cur, ks) {
                                            (None, _) => 0,
                                            (Some(p), XK_RIGHT) => (p + 1).min(all_keys.len() - 1),
                                            (Some(p), XK_LEFT) => p.saturating_sub(1),
                                            (Some(p), XK_DOWN) => (p + cols).min(all_keys.len() - 1),
                                            (Some(p), XK_UP) => p.saturating_sub(cols),
                                            (Some(_), XK_HOME) => 0,
                                            (Some(_), XK_END) => all_keys.len() - 1,
                                            (Some(p), _) => p,
                                        };
                                        selected_drive_key = Some(all_keys[next].clone());
                                        need_redraw = true;
                                    }
                                } else {
                                    let tab = if dual_pane && active_pane == 1 {
                                        secondary_tab.as_mut().unwrap_or(&mut tabs[active_tab])
                                    } else {
                                        &mut tabs[active_tab]
                                    };
                                    // Expandable folders in Details view: Right expands folder / enters children,
                                    // Left collapses expanded folder / jumps to parent folder.
                                    if tab.view == ViewMode::Details
                                        && tab.loc.has_tree()
                                        && !shift
                                        && (ks == XK_RIGHT || ks == XK_LEFT)
                                    {
                                        if let Some(cur_idx) = tab.anchor.or_else(|| tab.selected.iter().next().copied()) {
                                            if let Some(ent) = tab.entries.get(cur_idx) {
                                                if ks == XK_RIGHT && ent.is_dir {
                                                    if !tab.is_expanded(&ent.path) {
                                                        if tab.expand_dir(cur_idx, cfg.show_hidden, cfg.folders_first) {
                                                            need_redraw = true;
                                                            continue;
                                                        }
                                                    } else if let Some(pos) = tab.filtered.iter().position(|&x| x == cur_idx) {
                                                        if let Some(&next_idx) = tab.filtered.get(pos + 1) {
                                                            if tab.entry_depth(next_idx) > tab.entry_depth(cur_idx) {
                                                                tab.selected.clear();
                                                                tab.selected.insert(next_idx);
                                                                tab.anchor = Some(next_idx);
                                                                need_redraw = true;
                                                                continue;
                                                            }
                                                        }
                                                    }
                                                } else if ks == XK_LEFT {
                                                    if ent.is_dir && tab.is_expanded(&ent.path) {
                                                        if tab.collapse_dir(cur_idx) {
                                                            need_redraw = true;
                                                            continue;
                                                        }
                                                    } else if let Some(parent_idx) = tab.parent_idx_of(cur_idx) {
                                                        tab.selected.clear();
                                                        tab.selected.insert(parent_idx);
                                                        tab.anchor = Some(parent_idx);
                                                        need_redraw = true;
                                                        continue;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    let len = tab.filtered.len();
                                    if len > 0 {
                                        let cur_pos = tab
                                            .anchor
                                            .and_then(|a| tab.filtered.iter().position(|&x| x == a))
                                            .or_else(|| {
                                                tab.selected
                                                    .iter()
                                                    .next()
                                                    .and_then(|s| tab.filtered.iter().position(|x| x == s))
                                            });
                                        let page = (vis_rows * cols).max(1);
                                        let next_pos = match (cur_pos, ks) {
                                            (None, XK_END) => len - 1,
                                            (None, _) => 0,
                                            (Some(p), XK_DOWN) => (p + cols).min(len - 1),
                                            (Some(p), XK_UP) => p.saturating_sub(cols),
                                            (Some(p), XK_RIGHT) => (p + 1).min(len - 1),
                                            (Some(p), XK_LEFT) => p.saturating_sub(1),
                                            (Some(_), XK_HOME) => 0,
                                            (Some(_), XK_END) => len - 1,
                                            (Some(p), XK_NEXT) => (p + page).min(len - 1),
                                            (Some(p), XK_PRIOR) => p.saturating_sub(page),
                                            (Some(p), _) => p,
                                        };
                                        let idx = tab.filtered[next_pos];
                                        if shift {
                                            let anc_pos = tab
                                                .anchor
                                                .and_then(|a| tab.filtered.iter().position(|&x| x == a))
                                                .unwrap_or(0);
                                            let (lo, hi) = if anc_pos <= next_pos {
                                                (anc_pos, next_pos)
                                            } else {
                                                (next_pos, anc_pos)
                                            };
                                            tab.selected.clear();
                                            for &fi in &tab.filtered[lo..=hi] {
                                                tab.selected.insert(fi);
                                            }
                                            if tab.anchor.is_none() {
                                                tab.anchor = Some(tab.filtered[anc_pos]);
                                            }
                                        } else {
                                            tab.selected.clear();
                                            tab.selected.insert(idx);
                                            tab.anchor = Some(idx);
                                        }
                                        ensure_pos_visible(tab, next_pos, layout.visible_cols, layout.visible_rows, layout.max_scroll);
                                        need_redraw = true;
                                    }
                                }
                            } else if ctrl && shift && (b'1' as u32..=b'6' as u32).contains(&ks) {
                                let modes = [
                                    "view:xlarge",
                                    "view:large",
                                    "view:medium",
                                    "view:small",
                                    "view:list",
                                    "view:details",
                                ];
                                pending_actions.push(modes[(ks - b'1' as u32) as usize].into());
                            } else if !ctrl && !alt && tabs[active_tab].loc != Location::ThisPc {
                                // Type-ahead quick jump: typing printable chars selects the matching item!
                                let ch = xkb_text.decode_char(kp.detail, mods).or_else(|| {
                                    let sym = pkeys.shifted_keysym(kp.detail, shift);
                                    keysym_to_char(sym)
                                });
                                if let Some(c) = ch {
                                    if !c.is_control() {
                                        if type_ahead_ts.is_none_or(|t| t.elapsed() >= Duration::from_millis(900)) {
                                            type_ahead_buf.clear();
                                        }
                                        type_ahead_buf.push(c);
                                        type_ahead_ts = Some(Instant::now());
                                        let q = type_ahead_buf.to_lowercase();
                                        let tab = &mut tabs[active_tab];
                                        let hit_pos = tab
                                            .filtered
                                            .iter()
                                            .position(|&i| tab.entries.get(i).is_some_and(|e| e.name_lower.starts_with(&q)))
                                            .or_else(|| {
                                                tab.filtered
                                                    .iter()
                                                    .position(|&i| tab.entries.get(i).is_some_and(|e| e.name_lower.contains(&q)))
                                            });
                                        if let Some(pos) = hit_pos {
                                            let idx = tab.filtered[pos];
                                            tab.selected.clear();
                                            tab.selected.insert(idx);
                                            tab.anchor = Some(idx);
                                            ensure_pos_visible(tab, pos, layout.visible_cols, layout.visible_rows, layout.max_scroll);
                                        }
                                        need_redraw = true;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        // Apply final coalesced motion event
        if let Some((mx, my, rx, ry, mstate, mtime)) = last_motion.take() {
            let mut drag_ctx = FileDragCtx {
                screen_num,
                root,
                depth,
                cur_w,
                cur_h,
                text: &mut text,
                icons: &mut icons,
                pal: &pal,
                file_drag: &mut file_drag,
                drag_ghost: &mut drag_ghost,
                xdnd_source: &mut xdnd_source,
            };
            handle_motion(
                &conn,
                win,
                &mut cursors,
                &layout,
                mx,
                my,
                rx,
                ry,
                mstate,
                mtime,
                scale,
                &mut cfg,
                &mut hover_id,
                &mut dragging_splitter,
                &mut dragging_col,
                &mut dragging_zoom,
                &mut dragging_nav_scroll,
                &mut dragging_content_scroll,
                &mut nav_sb_grab,
                &mut content_sb_grab,
                &mut pane2_sb_grab,
                &mut nav_scroll,
                &mut rubber_origin,
                &mut rubber_band,
                &mut drag_ctx,
                &mut tabs[active_tab],
                &mut secondary_tab,
                &mut need_redraw,
            );
        }

        // Open menubar flyover dropdown via `show_menubar_menu_with_expose`!
        if let Some((mut m_idx, mut root_ax, mut root_ay)) = pending_menu_open.take() {
            let win_origin_x = root_ax - layout.menubar_rects[m_idx].1;
            let win_origin_y = root_ay - (layout.menubar_rects[m_idx].2 + layout.menubar_rects[m_idx].4);
            let root_rects: Vec<(i32, i32, i32, i32)> = layout
                .menubar_rects
                .iter()
                .map(|(_, x, y, w, h)| (win_origin_x + *x, win_origin_y + *y, *w, *h))
                .collect();

            loop {
                let tname = layout.menubar_rects[m_idx].0.clone();
                open_menu_tab = Some(tname.clone());
                let items = build_menubar_items_ext(
                    &tname,
                    &tabs[active_tab],
                    &cfg,
                    clipboard_has_pasteable(&clip_files, &clipboard, &conn, win),
                    &undo_stack,
                    tabs.len(),
                    dual_pane,
                );
                // Re-render host with active tab highlight BEFORE opening menu
                {
                    let st = RenderState {
                        tabs: &tabs,
                        active_tab,
                        pins: &cfg.pins,
                        local_drives: &local_drives,
                        net_drives: &net_drives,
                        collapsed_groups: &cfg.collapsed_groups,
                        nav_visible: cfg.nav_visible,
                        nav_width_log: cfg.nav_width,
                        nav_scroll,
                        col_widths_log: cfg.col_widths,
                        native_frame: cfg.native_frame,
                        maximized: false,
                        active_window,
                        frames: &frames,
                        hover_id: None,
                        open_menu_tab: open_menu_tab.as_deref(),
                        selected_drive_key: selected_drive_key.as_deref(),
                        cut_paths: &cut_paths,
                        show_ext: cfg.show_ext,
                        folder_previews: cfg.folder_previews,
                        qa_expanded,
                        pc_expanded,
                        addr_editing,
                        addr_edit: &addr_edit,
                        search_focused,
                        search_select_all,
                        search_loading,
                        quick_filter_open: tabs[active_tab].quick_filter_open,
                        quick_filter: &tabs[active_tab].quick_filter,
                        type_ahead_badge: (!type_ahead_buf.is_empty()).then_some(type_ahead_buf.as_str()),
                        inline_rename: inline_rename.as_ref(),
                        dragging_zoom,
                        dragging_nav_scroll,
                        dragging_content_scroll,
                        rubber_band,
                        status_notice: status_notice.as_ref().map(|x| x.0.as_str()),
                        show_col_tags: cfg.show_col_tags,
                        show_col_rating: cfg.show_col_rating,
                        details_pane: Some(&details_pane_state),
                        secondary_tab: secondary_tab.as_ref(),
                        active_pane,
                        ntfs_banner: None,
                    };
                    layout = render::render_explorer(&mut surf, &mut text, &mut icons, &pal, scale, &st);
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                }

                let mut repaint_host = || {
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                };
                match context_menu::show_menubar_menu_with_expose(
                    &conn,
                    screen_num,
                    &mut text,
                    &mut icons.loader,
                    &items,
                    root_ax,
                    root_ay,
                    scale,
                    None,
                    Some(pal.light),
                    Some(&mut repaint_host),
                    &root_rects,
                    m_idx,
                ) {
                    MenuOutcome::Picked(id) => {
                        pending_actions.push(id);
                        break;
                    }
                    MenuOutcome::SwitchMenu(next_idx) => {
                        if next_idx < layout.menubar_rects.len() {
                            m_idx = next_idx;
                            root_ax = root_rects[m_idx].0;
                            root_ay = root_rects[m_idx].1 + root_rects[m_idx].3;
                            continue;
                        }
                        break;
                    }
                    MenuOutcome::Closed => break,
                }
            }
            open_menu_tab = None;
            need_redraw = true;
        }

        // Open right-click / dropdown context menu via `show_context_menu_with_expose`
        if let Some((items, rx, ry)) = pending_ctx_menu.take() {
            // Paint updated selection highlight cleanly before popping up the menu!
            if visible && need_redraw {
                let st = RenderState {
                    tabs: &tabs,
                    active_tab,
                    pins: &cfg.pins,
                    local_drives: &local_drives,
                    net_drives: &net_drives,
                    collapsed_groups: &cfg.collapsed_groups,
                    nav_visible: cfg.nav_visible,
                    nav_width_log: cfg.nav_width,
                    nav_scroll,
                    col_widths_log: cfg.col_widths,
                    native_frame: cfg.native_frame,
                    maximized: false,
                    active_window,
                    frames: &frames,
                    hover_id: None,
                    open_menu_tab: None,
                    selected_drive_key: selected_drive_key.as_deref(),
                    cut_paths: &cut_paths,
                    show_ext: cfg.show_ext,
                    folder_previews: cfg.folder_previews,
                    qa_expanded,
                    pc_expanded,
                    addr_editing,
                    addr_edit: &addr_edit,
                    search_focused,
                    search_select_all,
                    search_loading,
                    quick_filter_open: tabs[active_tab].quick_filter_open,
                    quick_filter: &tabs[active_tab].quick_filter,
                    type_ahead_badge: (!type_ahead_buf.is_empty()).then_some(type_ahead_buf.as_str()),
                    inline_rename: inline_rename.as_ref(),
                    dragging_zoom,
                    dragging_nav_scroll,
                    dragging_content_scroll,
                    rubber_band,
                    status_notice: status_notice.as_ref().map(|x| x.0.as_str()),
                    show_col_tags: cfg.show_col_tags,
                    show_col_rating: cfg.show_col_rating,
                    details_pane: Some(&details_pane_state),
                    secondary_tab: secondary_tab.as_ref(),
                    active_pane,
                    ntfs_banner: None,
                };
                layout = render::render_explorer(&mut surf, &mut text, &mut icons, &pal, scale, &st);
                let _ = surf.present(&conn, win, gc, depth);
                let _ = conn.flush();
            }
            let mut repaint_host = || {
                let _ = surf.present(&conn, win, gc, depth);
                let _ = conn.flush();
            };
            let menu_geom = context_menu::measure_menu(&items, &mut text, scale);
            let screen = &conn.setup().roots[screen_num];
            let wa = workarea(
                &conn,
                screen.root,
                Rect {
                    x: 0,
                    y: 0,
                    width: i32::from(screen.width_in_pixels),
                    height: i32::from(screen.height_in_pixels),
                },
            );
            let (rx, ry) =
                place_menu(wa, rx, ry, menu_geom.width as i32, menu_geom.height as i32);
            if let Some(id) = context_menu::show_context_menu_with_expose(
                &conn,
                screen_num,
                &mut text,
                &mut icons.loader,
                &items,
                rx,
                ry,
                scale,
                None,
                Some(pal.light),
                Some(&mut repaint_host),
            ) {
                pending_actions.push(id);
            } else {
                pending_ctx_paths = None;
                pending_drive_ctx = None;
            }
            need_redraw = true;
        }

        // Execute queued actions
        while !pending_actions.is_empty() {
            let batch = std::mem::take(&mut pending_actions);
            for act in batch {
                let mut repaint_host = || {
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                };
                // The archive view this action is about, if it is about one
                let pane2 = secondary_tab.as_ref().filter(|_| dual_pane && active_pane == 1);
                let on_pane2 = matches!(act.as_str(), "open" | "trash" | "dual_copy" | "dual_move");
                let arc_tab = pane2
                    .filter(|t| t.loc.as_archive().is_some())
                    .or_else(|| (pane2.is_none() || !on_pane2).then(|| &tabs[active_tab]))
                    .filter(|t| t.loc.as_archive().is_some());
                let act = match arc_tab.map_or(ArchiveAction::AsIs, |_| archive_action(&act)) {
                    ArchiveAction::AsIs => act,
                    ArchiveAction::Instead(other) => other.to_string(),
                    ArchiveAction::ReadOnly => {
                        status_notice = Some((ARCHIVE_READ_ONLY.into(), Instant::now()));
                        need_redraw = true;
                        continue;
                    }
                };
                // (archive, selected members) for the `arc_*` actions
                let arc_sel: Option<(PathBuf, Vec<String>)> = arc_tab
                    .filter(|_| act.starts_with("arc_"))
                    .and_then(|t| Some((t.loc.as_archive()?.0.clone(), selected_members(t))));
                match act.as_str() {
                    "about" => {
                        dialogs_ui::show_about(&conn, screen_num, win, &mut text, scale, pal.light, &mut repaint_host);
                        need_redraw = true;
                    }
                    "quit_win" => {
                        if is_daemon {
                            visible = false;
                            let _ = conn.unmap_window(win);
                            surf.release(&conn);
                            let _ = conn.flush();
                            mapped = false;
                        } else {
                            STOP.store(true, Ordering::SeqCst);
                        }
                    }
                    "refresh" => {
                        let (l, n) = refresh_drives(&mut cfg);
                        local_drives = l;
                        net_drives = n;
                        icons.cancel_pending_folder_thumbs();
                        if tabs[active_tab].loc.is_search() {
                            dispatch_tab_search_async(
                                &mut tabs[active_tab],
                                active_tab,
                                true,
                                &cfg,
                                &local_drives,
                                &net_drives,
                                &mut search_gen,
                                &search_tx,
                                &mut search_loading,
                            );
                        } else {
                            if let Some((archive, _)) = tabs[active_tab].loc.as_archive() {
                                archive_fs::forget_index(archive);
                            }
                            tabs[active_tab].reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                        }
                        need_redraw = true;
                    }
                    "nav_back" => {
                        let tab = &mut tabs[active_tab];
                        if let Some(prev) = tab.back.pop() {
                            tab.fwd.push(tab.loc.clone());
                            icons.cancel_pending_folder_thumbs();
                            tab.navigate_with_mapped(prev, cfg.show_hidden, cfg.default_view, cfg.folders_first, false, &cfg.mapped);
                            apply_saved_folder_pref(tab, cfg.folders_first);
                            window_geom::set_window_title(&conn, win, &tab.loc.title_with_drives(&local_drives, &net_drives));
                            need_redraw = true;
                        }
                    }
                    "nav_fwd" => {
                        let tab = &mut tabs[active_tab];
                        if let Some(next) = tab.fwd.pop() {
                            tab.back.push(tab.loc.clone());
                            icons.cancel_pending_folder_thumbs();
                            tab.navigate_with_mapped(next, cfg.show_hidden, cfg.default_view, cfg.folders_first, false, &cfg.mapped);
                            apply_saved_folder_pref(tab, cfg.folders_first);
                            window_geom::set_window_title(&conn, win, &tab.loc.title_with_drives(&local_drives, &net_drives));
                            need_redraw = true;
                        }
                    }
                    "nav_up" => {
                        let (next, select_child) = resolve_up_for_location(
                            &tabs[active_tab].loc,
                            &local_drives,
                            &net_drives,
                        );
                        if let Some(nl) = next {
                            icons.cancel_pending_folder_thumbs();
                            tabs[active_tab].navigate_with_mapped(nl, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                            apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                            if let Some(child_p) = select_child {
                                if let Some(ci) = tabs[active_tab].entries.iter().position(|e| e.path == child_p) {
                                    tabs[active_tab].selected.clear();
                                    tabs[active_tab].selected.insert(ci);
                                    tabs[active_tab].anchor = Some(ci);
                                }
                            }
                            window_geom::set_window_title(
                                &conn,
                                win,
                                &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                            );
                            need_redraw = true;
                        }
                    }
                    "new_window" => {
                        let loc = &tabs[active_tab].loc;
                        let tgt = if loc.as_dir().is_some() || loc.as_archive().is_some() {
                            tab_session_spec(loc).unwrap_or_default()
                        } else {
                            "My PC".into()
                        };
                        spawn_new_window(&tgt);
                    }
                    "new_tab" => {
                        let loc = tabs[active_tab].loc.clone();
                        let mut nt = ExplorerTab::new(
                            loc,
                            cfg.show_hidden,
                            cfg.default_view,
                            SortBy::Name,
                            false,
                            cfg.folders_first,
                        );
                        nt.reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                        apply_saved_folder_pref(&mut nt, cfg.folders_first);
                        tabs.push(nt);
                        active_tab = tabs.len() - 1;
                        window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                        need_redraw = true;
                    }
                    "close_tab" => {
                        if tabs.len() > 1 {
                            let closed = tabs.remove(active_tab);
                            closed_tabs.push(closed.loc);
                            if closed_tabs.len() > 32 {
                                closed_tabs.remove(0);
                            }
                            active_tab = active_tab.min(tabs.len() - 1);
                            window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                            need_redraw = true;
                        } else if !is_daemon {
                            STOP.store(true, Ordering::SeqCst);
                        }
                    }
                    "clear_recent" => {
                        let _ = fs_ops::clear_recent_files();
                        tabs[active_tab].reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                        status_notice = Some(("Cleared recent files".into(), Instant::now()));
                        need_redraw = true;
                    }
                    "open_file_location" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first().cloned().cloned() {
                            if let Some(par) = first.path.parent().map(Path::to_path_buf) {
                                icons.cancel_pending_folder_thumbs();
                                tabs[active_tab].navigate_with_mapped(
                                    Location::Dir(par),
                                    cfg.show_hidden,
                                    cfg.default_view,
                                    cfg.folders_first,
                                    true,
                                    &cfg.mapped,
                                );
                                apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                if let Some(pos) = tabs[active_tab]
                                    .filtered
                                    .iter()
                                    .position(|&i| tabs[active_tab].entries.get(i).is_some_and(|e| e.path == first.path))
                                {
                                    let idx = tabs[active_tab].filtered[pos];
                                    tabs[active_tab].selected.clear();
                                    tabs[active_tab].selected.insert(idx);
                                    tabs[active_tab].anchor = Some(idx);
                                    ensure_pos_visible(
                                        &mut tabs[active_tab],
                                        pos,
                                        layout.visible_cols,
                                        layout.visible_rows,
                                        layout.max_scroll,
                                    );
                                }
                                window_geom::set_window_title(
                                    &conn,
                                    win,
                                    &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                                );
                                need_redraw = true;
                            }
                        }
                    }
                    "mount_local_drive" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            match fs_ops::mount_local_drive(&drv.dev) {
                                Ok(mp) => {
                                    let (l, n) = refresh_drives(&mut cfg);
                                    local_drives = l;
                                    net_drives = n;
                                    icons.cancel_pending_folder_thumbs();
                                    tabs[active_tab].navigate_with_mapped(
                                        Location::Dir(mp),
                                        cfg.show_hidden,
                                        cfg.default_view,
                                        cfg.folders_first,
                                        true,
                                        &cfg.mapped,
                                    );
                                    apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                    window_geom::set_window_title(
                                        &conn,
                                        win,
                                        &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                                    );
                                }
                                Err(e) => {
                                    status_notice = Some((e, Instant::now()));
                                }
                            }
                            need_redraw = true;
                        }
                    }
                    "toggle_hidden" => {
                        cfg.show_hidden = !cfg.show_hidden;
                        cfg.save_key("show_hidden", json!(cfg.show_hidden));
                        for t in &mut tabs {
                            t.reload(cfg.show_hidden, cfg.folders_first);
                        }
                        need_redraw = true;
                    }
                    "toggle_ext" => {
                        cfg.show_ext = !cfg.show_ext;
                        cfg.save_key("show_ext", json!(cfg.show_ext));
                        need_redraw = true;
                    }
                    "toggle_nav" => {
                        cfg.nav_visible = !cfg.nav_visible;
                        cfg.save_key("nav_visible", json!(cfg.nav_visible));
                        need_redraw = true;
                    }
                    "toggle_confirm_trash" => {
                        cfg.confirm_trash = !cfg.confirm_trash;
                        cfg.save_key("confirm_trash", json!(cfg.confirm_trash));
                    }
                    "toggle_folders_first" => {
                        cfg.folders_first = !cfg.folders_first;
                        cfg.save_key("folders_first", json!(cfg.folders_first));
                        for t in &mut tabs {
                            t.sort_preserving_selection(cfg.folders_first);
                        }
                        need_redraw = true;
                    }
                    "toggle_folder_previews" => {
                        cfg.folder_previews = !cfg.folder_previews;
                        cfg.save_key("folder_previews", json!(cfg.folder_previews));
                        need_redraw = true;
                    }
                    "select_all" => {
                        let tab = &mut tabs[active_tab];
                        tab.selected = tab.filtered.iter().copied().collect();
                        need_redraw = true;
                    }
                    "select_none" => {
                        tabs[active_tab].selected.clear();
                        need_redraw = true;
                    }
                    "invert_sel" => {
                        let tab = &mut tabs[active_tab];
                        let mut next = HashSet::new();
                        for &i in &tab.filtered {
                            if !tab.selected.contains(&i) {
                                next.insert(i);
                            }
                        }
                        tab.selected = next;
                        need_redraw = true;
                    }
                    "open" => {
                        if dual_pane && active_pane == 1 {
                            if let Some(ref mut tab2) = secondary_tab {
                                let sel2: Vec<_> = tab2.selected_entries().into_iter().cloned().collect();
                                for first in sel2 {
                                    let in_archive = tab2.loc.as_archive().map(|(a, _)| a.clone());
                                    let enter = if first.is_dir {
                                        Some(tab2.loc.folder_of_entry(&first)).filter(|l| l.as_archive().is_some())
                                    } else {
                                        (in_archive.is_none() && archive_fs::is_browsable_archive(&first.path)).then(|| {
                                            Location::Archive { archive_path: first.path.clone(), inner_dir: String::new() }
                                        })
                                    };
                                    if let Some(next) = enter {
                                        tab2.navigate_with_mapped(next, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                        break;
                                    } else if let Some(archive) = in_archive {
                                        if let Some(why) = archive_open_refusal(&first.name) {
                                            status_notice = Some((why, Instant::now()));
                                            continue;
                                        }
                                        let members = first.archive_member.clone().into_iter().collect();
                                        archive_jobs.push(run_archive_job(
                                            ArchiveTask::Open, archive, members, &conn, screen_num, win, &mut text, &pal, scale,
                                            &mut active_jobs, &mut repaint_host,
                                        ));
                                    } else if first.is_dir {
                                        if cfg.open_new_window {
                                            spawn_new_window(&first.path.display().to_string());
                                        } else {
                                            tab2.navigate_with_mapped(
                                                Location::Dir(first.path.clone()),
                                                cfg.show_hidden,
                                                cfg.default_view,
                                                cfg.folders_first,
                                                true,
                                                &cfg.mapped,
                                            );
                                        }
                                        break;
                                    } else {
                                        open_explorer_file(
                                            &first.path,
                                            &conn,
                                            screen_num,
                                            win,
                                            &mut text,
                                            &mut icons,
                                            &pal,
                                            scale,
                                            &mut status_notice,
                                            &mut repaint_host,
                                        );
                                    }
                                }
                                need_redraw = true;
                                continue;
                            }
                        }
                        let sel: Vec<_> = tabs[active_tab].selected_entries().into_iter().cloned().collect();
                        if sel.len() > 15 {
                            let ok = dialogs::show_confirm_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                scale,
                                pal.light,
                                &ConfirmOpts {
                                    title: "Open Multiple Items",
                                    heading: &format!("Open {} items?", sel.len()),
                                    body: "Opening many items at once may slow down your desktop.",
                                    confirm_label: "Open",
                                    cancel_label: "Cancel",
                                    danger: false,
                                },
                                &mut repaint_host,
                            );
                            if !ok {
                                need_redraw = true;
                                continue;
                            }
                        }
                        let multi = sel.len() > 1;
                        for (idx_i, first) in sel.iter().enumerate() {
                            if let Some((arc_p, _inner)) = tabs[active_tab].loc.as_archive() {
                                let arc_path = arc_p.clone();
                                let member = first
                                    .archive_member
                                    .clone()
                                    .unwrap_or_else(|| first.name.clone());
                                if first.is_dir {
                                    icons.cancel_pending_folder_thumbs();
                                    tabs[active_tab].navigate_with_mapped(
                                        Location::Archive {
                                            archive_path: arc_path,
                                            inner_dir: member,
                                        },
                                        cfg.show_hidden,
                                        cfg.default_view,
                                        cfg.folders_first,
                                        true,
                                        &cfg.mapped,
                                    );
                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                    need_redraw = true;
                                    break;
                                } else {
                                    need_redraw = true;
                                    if let Some(why) = archive_open_refusal(&first.name) {
                                        status_notice = Some((why, Instant::now()));
                                        continue;
                                    }
                                    archive_jobs.push(run_archive_job(
                                        ArchiveTask::Open, arc_path, vec![member], &conn, screen_num, win, &mut text, &pal, scale,
                                        &mut active_jobs, &mut repaint_host,
                                    ));
                                }
                            } else if tabs[active_tab].loc == Location::Network
                                && (first.path.to_string_lossy().starts_with("smb://")
                                    || first.path.to_string_lossy().starts_with("sftp://"))
                            {
                                pending_actions.push(format!("mount_and_open_uri:{}", first.path.display()));
                                break;
                            } else if first.is_dir {
                                if cfg.open_new_window && !multi {
                                    spawn_new_window(&first.path.display().to_string());
                                } else if multi && idx_i > 0 {
                                    let mut nt = ExplorerTab::new(
                                        Location::Dir(first.path.clone()),
                                        cfg.show_hidden,
                                        cfg.default_view,
                                        SortBy::Name,
                                        false,
                                        cfg.folders_first,
                                    );
                                    apply_saved_folder_pref(&mut nt, cfg.folders_first);
                                    tabs.push(nt);
                                } else {
                                    icons.cancel_pending_folder_thumbs();
                                    tabs[active_tab].navigate_with_mapped(
                                        Location::Dir(first.path.clone()),
                                        cfg.show_hidden,
                                        cfg.default_view,
                                        cfg.folders_first,
                                        true,
                                        &cfg.mapped,
                                    );
                                    apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                }
                                need_redraw = true;
                                if !multi {
                                    break;
                                }
                            } else if !multi && archive_fs::is_browsable_archive(&first.path) {
                                icons.cancel_pending_folder_thumbs();
                                tabs[active_tab].navigate_with_mapped(
                                    Location::Archive {
                                        archive_path: first.path.clone(),
                                        inner_dir: String::new(),
                                    },
                                    cfg.show_hidden,
                                    cfg.default_view,
                                    cfg.folders_first,
                                    true,
                                    &cfg.mapped,
                                );
                                window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                need_redraw = true;
                                break;
                            } else {
                                open_explorer_file(
                                    &first.path,
                                    &conn,
                                    screen_num,
                                    win,
                                    &mut text,
                                    &mut icons,
                                    &pal,
                                    scale,
                                    &mut status_notice,
                                    &mut repaint_host,
                                );
                                need_redraw = true;
                            }
                        }
                    }
                    "allow_run" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first().cloned().cloned() {
                            if fs_ops::allow_appimage(&first.path).is_ok() {
                                let _ = fs_ops::launch_executable_direct(&first.path);
                                status_notice = Some((format!("Allowed & ran {}", first.name), Instant::now()));
                                need_redraw = true;
                            }
                        }
                    }
                    "open_new_tab" => {
                        let cur = &tabs[active_tab];
                        let dirs: Vec<Location> = cur
                            .selected_entries()
                            .into_iter()
                            .filter(|e| e.is_dir)
                            .map(|e| cur.loc.folder_of_entry(e))
                            .collect();
                        for d in dirs {
                            tabs.push(ExplorerTab::new(
                                d,
                                cfg.show_hidden,
                                cfg.default_view,
                                SortBy::Name,
                                false,
                                cfg.folders_first,
                            ));
                        }
                        need_redraw = true;
                    }
                    "open_terminal" => {
                        let dir = tabs[active_tab]
                            .loc
                            .as_dir()
                            .cloned()
                            .unwrap_or_else(paths::home_dir);
                        open_terminal_in(&dir);
                    }
                    "open_terminal_sel" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first() {
                            if first.is_dir {
                                open_terminal_in(&first.path);
                            }
                        }
                    }
                    "pin_current" => {
                        if let Some(dir) = tabs[active_tab].loc.as_dir().cloned() {
                            if !cfg.pins.contains(&dir) {
                                cfg.pins.push(dir);
                                cfg.save_pins();
                                need_redraw = true;
                            }
                        }
                    }
                    "pin_selected" => {
                        let dirs: Vec<PathBuf> = tabs[active_tab]
                            .selected_entries()
                            .into_iter()
                            .filter(|e| e.is_dir)
                            .map(|e| e.path.clone())
                            .collect();
                        for d in dirs {
                            if !cfg.pins.contains(&d) {
                                cfg.pins.push(d);
                            }
                        }
                        cfg.save_pins();
                        need_redraw = true;
                    }
                    "copy" | "cut" => {
                        let ps = tabs[active_tab].selected_paths();
                        if !ps.is_empty() {
                            let is_cut = act == "cut";
                            clip_files = ps.clone();
                            clip_is_cut = is_cut;
                            cut_paths = if is_cut { ps.iter().cloned().collect() } else { HashSet::new() };
                            clipboard.set_file_uris(&conn, win, fs_ops::paths_to_uri_list(&ps), is_cut);
                            status_notice = Some((
                                format!("{} {} item(s)", if is_cut { "Cut" } else { "Copied" }, ps.len()),
                                Instant::now(),
                            ));
                            need_redraw = true;
                        }
                    }
                    "copy_path" => {
                        let mut ps = tabs[active_tab].selected_paths();
                        if ps.is_empty() {
                            if let Some(d) = tabs[active_tab].loc.as_dir() {
                                ps.push(d.clone());
                            }
                        }
                        if !ps.is_empty() {
                            let txt = ps
                                .iter()
                                .map(|p| format!("\"{}\"", p.display()))
                                .collect::<Vec<_>>()
                                .join("\n");
                            clipboard.set_text(&conn, win, txt);
                            status_notice = Some(("Path copied to clipboard".into(), Instant::now()));
                            need_redraw = true;
                        }
                    }
                    "paste" | "paste_into" => {
                        let dest = if act == "paste_into" {
                            tabs[active_tab]
                                .selected_entries()
                                .first()
                                .filter(|e| e.is_dir)
                                .map(|e| e.path.clone())
                        } else {
                            tabs[active_tab].loc.as_dir().cloned()
                        };
                        if let Some(d) = dest {
                            if let Some((srcs, is_cut)) = read_paste_files(&clip_files, clip_is_cut, &clipboard, &conn, win) {
                                let kind = if is_cut { JobKind::Move } else { JobKind::Copy };
                                if let Some(conflicts) = resolve_copy_move_conflicts(
                                    &conn,
                                    screen_num,
                                    win,
                                    &mut text,
                                    &pal,
                                    scale,
                                    kind,
                                    &srcs,
                                    &d,
                                    &mut repaint_host,
                                ) {
                                    let immediate = fs_ops::should_show_progress_immediately(&srcs, &d);
                                    let j = fs_ops::start_file_job_with_conflicts(kind, srcs, d, conflicts);
                                    if !immediate {
                                        let t0 = Instant::now();
                                        while j.active.load(Ordering::SeqCst)
                                            && t0.elapsed() < Duration::from_millis(80)
                                        {
                                            std::thread::sleep(Duration::from_millis(5));
                                        }
                                    }
                                    if j.active.load(Ordering::SeqCst) {
                                        dialogs_ui::show_copy_progress_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            &mut text,
                                            &pal,
                                            scale,
                                            &j,
                                            &mut repaint_host,
                                        );
                                    }
                                    active_jobs.push(j);
                                    need_redraw = true;
                                }
                            } else if !fs_ops::fenced_out(&d) {
                                // Paste clipboard image (PNG) or UTF-8 text as a new file!
                                if let Some(png_bytes) = clipboard.read_png(&conn, win, Duration::from_millis(150)) {
                                    let fname = format!("Clipboard_{}.png", clipboard_filename_stamp());
                                    let out_p = fs_ops::unique_path(&d, &fname);
                                    if fs::write(&out_p, &png_bytes).is_ok() {
                                        undo_stack.push(UndoAction::Create { path: out_p.clone(), is_dir: false });
                                        tabs[active_tab].reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                                        if let Some(idx) = tabs[active_tab].entries.iter().position(|e| e.path == out_p) {
                                            tabs[active_tab].selected.clear();
                                            tabs[active_tab].selected.insert(idx);
                                            tabs[active_tab].anchor = Some(idx);
                                        }
                                        status_notice = Some((
                                            format!("Pasted image {}", out_p.file_name().and_then(|s| s.to_str()).unwrap_or("")),
                                            Instant::now(),
                                        ));
                                        need_redraw = true;
                                    }
                                } else if let Some(txt) = clipboard.read_text(&conn, win, false, Duration::from_millis(150)) {
                                    if !txt.is_empty() {
                                        let fname = format!("Clipboard_{}.txt", clipboard_filename_stamp());
                                        let out_p = fs_ops::unique_path(&d, &fname);
                                        if fs::write(&out_p, txt.as_bytes()).is_ok() {
                                            undo_stack.push(UndoAction::Create { path: out_p.clone(), is_dir: false });
                                            tabs[active_tab].reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                                            if let Some(idx) = tabs[active_tab].entries.iter().position(|e| e.path == out_p) {
                                                tabs[active_tab].selected.clear();
                                                tabs[active_tab].selected.insert(idx);
                                                tabs[active_tab].anchor = Some(idx);
                                            }
                                            status_notice = Some((
                                                format!("Pasted text {}", out_p.file_name().and_then(|s| s.to_str()).unwrap_or("")),
                                                Instant::now(),
                                            ));
                                            need_redraw = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    "new_folder" | "new_text" => {
                        if let Some(dir) = tabs[active_tab].loc.as_dir().cloned() {
                            if !fs_ops::fenced_out(&dir) {
                                let is_dir = act == "new_folder";
                                let base = if is_dir { "New folder" } else { "New Text Document.txt" };
                                let p = fs_ops::unique_path(&dir, base);
                                let ok = if is_dir {
                                    fs::create_dir(&p).is_ok()
                                } else {
                                    fs::write(&p, b"").is_ok()
                                };
                                if ok {
                                    undo_stack.push(UndoAction::Create { path: p.clone(), is_dir });
                                    tabs[active_tab].reload(cfg.show_hidden, cfg.folders_first);
                                    if let Some(idx) = tabs[active_tab].entries.iter().position(|e| e.path == p) {
                                        tabs[active_tab].selected.clear();
                                        tabs[active_tab].selected.insert(idx);
                                        let ent = &tabs[active_tab].entries[idx];
                                        inline_rename = Some(InlineRename::start(idx, &ent.name, ent.is_dir));
                                        last_click = None;
                                    }
                                    need_redraw = true;
                                }
                            }
                        }
                    }
                    "rename" => {
                        let sel: Vec<usize> = tabs[active_tab].selected.iter().copied().collect();
                        let in_real = tabs[active_tab].loc.as_dir().is_some()
                            || matches!(tabs[active_tab].loc, Location::Search { .. } | Location::Recent);
                        if sel.len() == 1 && in_real {
                            let idx = sel[0];
                            if let Some(e) = tabs[active_tab].entries.get(idx) {
                                inline_rename = Some(InlineRename::start(idx, &e.name, e.is_dir));
                                last_click = None;
                                need_redraw = true;
                            }
                        } else if sel.len() >= 2 && in_real {
                            let ps = tabs[active_tab].selected_paths();
                            if let Some(pairs) = panels_ui::show_batch_rename_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &pal,
                                scale,
                                &ps,
                                &mut repaint_host,
                            ) {
                                if !pairs.is_empty() {
                                    let count = pairs.len();
                                    undo_stack.push(UndoAction::BatchRename { pairs });
                                    tabs[active_tab].reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                                    status_notice = Some((format!("Renamed {count} item(s)"), Instant::now()));
                                }
                            }
                            need_redraw = true;
                        }
                    }
                    "trash" => {
                        let ps = if dual_pane && active_pane == 1 {
                            secondary_tab.as_ref().map(|t| t.selected_paths()).unwrap_or_default()
                        } else {
                            tabs[active_tab].selected_paths()
                        };
                        if !ps.is_empty() {
                            let (imm_ps, trash_ps): (Vec<PathBuf>, Vec<PathBuf>) = ps
                                .into_iter()
                                .partition(|p| fs_ops::should_immediate_delete(p, &cfg.trash_limits));
                            let total_n = imm_ps.len() + trash_ps.len();
                            let proceed = if cfg.confirm_trash || !imm_ps.is_empty() {
                                let body = if !imm_ps.is_empty() && trash_ps.is_empty() {
                                    format!("Permanently delete {} item(s) (Recycle Bin immediate-delete policy)?", imm_ps.len())
                                } else if total_n == 1 {
                                    let first = trash_ps.first().or_else(|| imm_ps.first());
                                    format!(
                                        "Move '{}' to the Recycle Bin?",
                                        first.and_then(|p| p.file_name()).and_then(|s| s.to_str()).unwrap_or("item")
                                    )
                                } else {
                                    format!("Move these {total_n} items to the Recycle Bin?")
                                };
                                dialogs::show_confirm_dialog(
                                    &conn,
                                    screen_num,
                                    win,
                                    &mut text,
                                    scale,
                                    pal.light,
                                    &ConfirmOpts {
                                        title: "Delete File",
                                        heading: if !imm_ps.is_empty() && trash_ps.is_empty() {
                                            "Permanently delete?"
                                        } else {
                                            "Move to Recycle Bin?"
                                        },
                                        body: &body,
                                        confirm_label: "Yes",
                                        cancel_label: "No",
                                        danger: !imm_ps.is_empty() && trash_ps.is_empty(),
                                    },
                                    &mut repaint_host,
                                )
                            } else {
                                true
                            };
                            if proceed {
                                if !trash_ps.is_empty() {
                                    let j = fs_ops::start_file_job(JobKind::Trash, trash_ps, fs_ops::trash_root());
                                    active_jobs.push(j);
                                }
                                if !imm_ps.is_empty() {
                                    let j = fs_ops::start_file_job(JobKind::Delete, imm_ps, PathBuf::new());
                                    active_jobs.push(j);
                                }
                            }
                            need_redraw = true;
                        }
                    }
                    "perm_delete" => {
                        let ps = tabs[active_tab].selected_paths();
                        if !ps.is_empty() {
                            let body = if ps.len() == 1 {
                                format!(
                                    "Are you sure you want to permanently delete '{}'?\nThis cannot be undone.",
                                    ps[0].file_name().and_then(|s| s.to_str()).unwrap_or("item")
                                )
                            } else {
                                format!(
                                    "Are you sure you want to permanently delete these {} items?\nThis cannot be undone.",
                                    ps.len()
                                )
                            };
                            let ok = dialogs::show_confirm_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                scale,
                                pal.light,
                                &ConfirmOpts {
                                    title: "Delete Permanently",
                                    heading: "Permanently delete?",
                                    body: &body,
                                    confirm_label: "Delete",
                                    cancel_label: "Cancel",
                                    danger: true,
                                },
                                &mut repaint_host,
                            );
                            if ok {
                                let j = fs_ops::start_file_job(JobKind::Delete, ps, PathBuf::new());
                                active_jobs.push(j);
                            }
                            need_redraw = true;
                        }
                    }
                    "trash_restore" | "trash_restore_all" => {
                        let ents: Vec<_> = if act == "trash_restore_all" {
                            tabs[active_tab].entries.clone()
                        } else {
                            tabs[active_tab].selected_entries().into_iter().cloned().collect()
                        };
                        for e in ents {
                            let _ = fs_ops::restore_from_trash(&e);
                        }
                        tabs[active_tab].reload(cfg.show_hidden, cfg.folders_first);
                        need_redraw = true;
                    }
                    "trash_empty" => {
                        let ok = dialogs::show_confirm_dialog(
                            &conn,
                            screen_num,
                            win,
                            &mut text,
                            scale,
                            pal.light,
                            &ConfirmOpts {
                                title: "Empty Recycle Bin",
                                heading: "Empty the Recycle Bin?",
                                body: "All items in the Recycle Bin will be permanently deleted.",
                                confirm_label: "Empty",
                                cancel_label: "Cancel",
                                danger: true,
                            },
                            &mut repaint_host,
                        );
                        if ok {
                            active_jobs.push(fs_ops::start_file_job(
                                JobKind::EmptyTrash,
                                Vec::new(),
                                PathBuf::new(),
                            ));
                            status_notice = Some(("Emptying the Recycle Bin...".into(), Instant::now()));
                        }
                        need_redraw = true;
                    }
                    "undo" => {
                        match undo_stack.undo() {
                            Ok(msg) => {
                                status_notice = Some((msg, Instant::now()));
                                tabs[active_tab].reload(cfg.show_hidden, cfg.folders_first);
                            }
                            Err(e) => status_notice = Some((e, Instant::now())),
                        }
                        need_redraw = true;
                    }
                    "redo" => {
                        match undo_stack.redo() {
                            Ok(msg) => {
                                status_notice = Some((msg, Instant::now()));
                                tabs[active_tab].reload(cfg.show_hidden, cfg.folders_first);
                            }
                            Err(e) => status_notice = Some((e, Instant::now())),
                        }
                        need_redraw = true;
                    }
                    "zip_sel" | "targz_sel" | "7z_sel" => {
                        let ps = tabs[active_tab].selected_paths();
                        let target_dir = tabs[active_tab]
                            .loc
                            .as_dir()
                            .cloned()
                            .or_else(|| ps.first().and_then(|p| p.parent().map(Path::to_path_buf)));
                        if let Some(dir) = target_dir {
                            if !ps.is_empty() {
                                let (kind, ext) = match act.as_str() {
                                    "targz_sel" => (JobKind::CompressTarGz, "tar.gz"),
                                    "7z_sel" => (JobKind::Compress7z, "7z"),
                                    _ => (JobKind::CompressZip, "zip"),
                                };
                                let stem = ps[0]
                                    .file_stem()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("Archive");
                                let out_arc = fs_ops::unique_path(&dir, &format!("{stem}.{ext}"));
                                let j = fs_ops::start_file_job(kind, ps, out_arc);
                                std::thread::sleep(Duration::from_millis(120));
                                if j.active.load(Ordering::SeqCst) {
                                    dialogs_ui::show_copy_progress_dialog(&conn, screen_num, win, &mut text, &pal, scale, &j, &mut repaint_host);
                                }
                                active_jobs.push(j);
                                need_redraw = true;
                            }
                        }
                    }
                    "extract_here" | "extract_folder" => {
                        let arcs: Vec<PathBuf> = tabs[active_tab]
                            .selected_entries()
                            .into_iter()
                            .filter(|e| e.is_archive)
                            .map(|e| e.path.clone())
                            .collect();
                        for arc in arcs {
                            if let Err(bomb_err) = fs_ops::check_archive_zip_bomb(&arc) {
                                status_notice = Some((bomb_err.clone(), Instant::now()));
                                if !fs_ops::is_automated_session() {
                                    dialogs_ui::show_error_dialog(
                                        &conn,
                                        screen_num,
                                        win,
                                        &mut text,
                                        &pal,
                                        scale,
                                        "Archive Safety Warning",
                                        "Extraction blocked:",
                                        &[bomb_err],
                                        &mut repaint_host,
                                    );
                                }
                                continue;
                            }
                            let Some(dir) = tabs[active_tab]
                                .loc
                                .as_dir()
                                .cloned()
                                .or_else(|| arc.parent().map(Path::to_path_buf))
                            else {
                                continue;
                            };
                            let dest = if act == "extract_folder" {
                                let stem = fs_ops::archive_stem(
                                    arc.file_name().and_then(|s| s.to_str()).unwrap_or("archive"),
                                );
                                dir.join(stem)
                            } else {
                                fs_ops::smart_extract_here_dest(&arc, &dir)
                            };
                            let j = fs_ops::start_file_job(JobKind::Extract, vec![arc], dest);
                            std::thread::sleep(Duration::from_millis(120));
                            if j.active.load(Ordering::SeqCst) {
                                dialogs_ui::show_copy_progress_dialog(&conn, screen_num, win, &mut text, &pal, scale, &j, &mut repaint_host);
                            }
                            active_jobs.push(j);
                        }
                        need_redraw = true;
                    }
                    "resolve_convert" => {
                        let vids: Vec<PathBuf> = tabs[active_tab]
                            .selected_entries()
                            .into_iter()
                            .filter(|e| e.is_video)
                            .map(|e| e.path.clone())
                            .collect();
                        if !vids.is_empty() {
                            if dialogs_ui::show_resolve_convert_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &pal,
                                scale,
                                &vids,
                                &mut repaint_host,
                            ) {
                                tabs[active_tab].reload(cfg.show_hidden, cfg.folders_first);
                                status_notice = Some(("Resolve conversion complete".into(), Instant::now()));
                            }
                            need_redraw = true;
                        }
                    }
                    "unlock_drive" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if let Some(mp) = dialogs_ui::show_unlock_drive_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &pal,
                                scale,
                                &drv,
                                &mut repaint_host,
                            ) {
                                let (l, n) = refresh_drives(&mut cfg);
                                local_drives = l;
                                net_drives = n;
                                let mpath = PathBuf::from(&mp);
                                if mpath.is_dir() {
                                    icons.cancel_pending_folder_thumbs();
                                    tabs[active_tab].navigate_with_mapped(Location::Dir(mpath), cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                    apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                }
                            }
                            need_redraw = true;
                        }
                    }
                    "open_drive" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if drv.locked {
                                pending_drive_ctx = Some(drv);
                                pending_actions.push("unlock_drive".into());
                            } else if drv.mapped_target.is_some() && !drv.mounted {
                                pending_drive_ctx = Some(drv);
                                pending_actions.push("reconnect_drive".into());
                            } else if !drv.mounted && !drv.dev.is_empty() {
                                pending_drive_ctx = Some(drv);
                                pending_actions.push("mount_local_drive".into());
                            } else if let Some(mp) = drv.mount_point {
                                icons.cancel_pending_folder_thumbs();
                                tabs[active_tab].navigate_with_mapped(Location::Dir(mp), cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                need_redraw = true;
                            }
                        }
                    }
                    "map_network_drive" => {
                        let free = netmap::available_letters(&local_drives, &net_drives);
                        if let Some(req) = dialogs_ui::show_map_network_drive_dialog(
                            &conn,
                            screen_num,
                            win,
                            &mut text,
                            &pal,
                            scale,
                            &free,
                            &cfg.map_history,
                            &mut repaint_host,
                        ) {
                            if let Some(t) = netmap::parse_target(&req.target) {
                                let mut creds = req.use_creds.then_some(req.creds);
                                let mut err_hint = String::new();
                                let mounted_res = loop {
                                    match netmap::mount_target(&t, creds.as_ref()) {
                                        Ok(mp) => break Ok(mp),
                                        Err(netmap::MapError::NeedsCredentials(msg)) => {
                                            let shown_err = if creds.is_some() { msg.as_str() } else { err_hint.as_str() };
                                            let Some(new_creds) = dialogs_ui::show_credentials_dialog(
                                                &conn,
                                                screen_num,
                                                win,
                                                &mut text,
                                                &pal,
                                                scale,
                                                &t.display(),
                                                shown_err,
                                                &mut repaint_host,
                                            ) else {
                                                break Err(String::new());
                                            };
                                            err_hint = msg;
                                            creds = Some(new_creds);
                                        }
                                        Err(netmap::MapError::Failed(e)) => break Err(e),
                                    }
                                };
                                match mounted_res {
                                    Ok(mp) => {
                                        match netmap::add_mapping(
                                            &mut cfg.mapped,
                                            &mut cfg.letters,
                                            Some(req.letter.as_str()),
                                            &req.target,
                                            req.reconnect,
                                        ) {
                                            Ok((_key, assigned)) => {
                                                netmap::push_history(&mut cfg.map_history, &t.display());
                                                let (l, n) = refresh_drives(&mut cfg);
                                                local_drives = l;
                                                net_drives = n;
                                                cfg.save_mapped(&local_drives, &net_drives);
                                                if mp.is_dir() {
                                                    icons.cancel_pending_folder_thumbs();
                                                    tabs[active_tab].navigate(
                                                        Location::Dir(mp),
                                                        cfg.show_hidden,
                                                        cfg.default_view,
                                                        cfg.folders_first,
                                                        true,
                                                    );
                                                    window_geom::set_window_title(
                                                        &conn,
                                                        win,
                                                        &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                                                    );
                                                }
                                                status_notice = Some((
                                                    format!("Mapped {}: to {}", assigned, t.display()),
                                                    Instant::now(),
                                                ));
                                            }
                                            Err(e) => {
                                                status_notice = Some((e, Instant::now()));
                                            }
                                        }
                                    }
                                    Err(e) if !e.is_empty() => {
                                        status_notice = Some((
                                            format!("Could not connect {}: {e}", t.display()),
                                            Instant::now(),
                                        ));
                                    }
                                    Err(_) => {}
                                }
                            }
                            need_redraw = true;
                        }
                    }
                    "reconnect_drive" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if let Some(ref raw_tgt) = drv.mapped_target {
                                if let Some(t) = netmap::target_of(raw_tgt) {
                                    let mut creds: Option<netmap::Credentials> = None;
                                    let mounted_res = loop {
                                        match netmap::mount_target(&t, creds.as_ref()) {
                                            Ok(mp) => break Ok(mp),
                                            Err(netmap::MapError::NeedsCredentials(msg)) => {
                                                let shown_err = if creds.is_some() { msg.as_str() } else { "" };
                                                let Some(new_creds) = dialogs_ui::show_credentials_dialog(
                                                    &conn,
                                                    screen_num,
                                                    win,
                                                    &mut text,
                                                    &pal,
                                                    scale,
                                                    &t.display(),
                                                    shown_err,
                                                    &mut repaint_host,
                                                ) else {
                                                    break Err(String::new());
                                                };
                                                creds = Some(new_creds);
                                            }
                                            Err(netmap::MapError::Failed(e)) => break Err(e),
                                        }
                                    };
                                    match mounted_res {
                                        Ok(mp) => {
                                            let (l, n) = refresh_drives(&mut cfg);
                                            local_drives = l;
                                            net_drives = n;
                                            if mp.is_dir() {
                                                icons.cancel_pending_folder_thumbs();
                                                tabs[active_tab].navigate(
                                                    Location::Dir(mp),
                                                    cfg.show_hidden,
                                                    cfg.default_view,
                                                    cfg.folders_first,
                                                    true,
                                                );
                                                window_geom::set_window_title(
                                                    &conn,
                                                    win,
                                                    &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                                                );
                                            }
                                        }
                                        Err(e) if !e.is_empty() => {
                                            status_notice = Some((
                                                format!("Could not connect {}: {e}", t.display()),
                                                Instant::now(),
                                            ));
                                        }
                                        Err(_) => {}
                                    }
                                    need_redraw = true;
                                }
                            }
                        }
                    }
                    "disconnect_network_drive" | "disconnect_drive" => {
                        let keys_to_disconnect: Vec<String> = if act == "disconnect_drive" {
                            pending_drive_ctx
                                .take()
                                .map(|d| vec![d.key])
                                .unwrap_or_default()
                        } else {
                            let items = netmap::disconnect_dialog_items(&cfg.mapped, &cfg.letters);
                            if items.is_empty() {
                                status_notice = Some((
                                    "There are no network drives to disconnect.".into(),
                                    Instant::now(),
                                ));
                                need_redraw = true;
                            }
                            dialogs_ui::show_disconnect_drives_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &pal,
                                scale,
                                &items,
                                &mut repaint_host,
                            )
                            .unwrap_or_default()
                        };
                        if !keys_to_disconnect.is_empty() {
                            let mut removed_targets = Vec::new();
                            for k in &keys_to_disconnect {
                                if let Some(t) = netmap::remove_mapping(&mut cfg.mapped, &mut cfg.letters, k) {
                                    removed_targets.push(t);
                                }
                            }
                            let kept_uris: HashSet<String> = cfg
                                .mapped
                                .iter()
                                .filter_map(|m| netmap::target_of(&m.target))
                                .filter_map(|t| t.uri())
                                .map(|u| u.to_ascii_lowercase())
                                .collect();
                            let mut gone_mounts: Vec<PathBuf> = Vec::new();
                            let mut unmount_errs: Vec<String> = Vec::new();
                            for t in &removed_targets {
                                if let Some(u) = t.uri() {
                                    if !kept_uris.contains(&u.to_ascii_lowercase()) {
                                        if let Some(fp) = netmap::fuse_path(t) {
                                            gone_mounts.push(fp);
                                        }
                                        if let Err(e) = netmap::unmount_target(t) {
                                            unmount_errs.push(e);
                                        }
                                    }
                                }
                            }
                            let (l, n) = refresh_drives(&mut cfg);
                            local_drives = l;
                            net_drives = n;
                            cfg.save_mapped(&local_drives, &net_drives);
                            if !gone_mounts.is_empty() {
                                for tb in &mut tabs {
                                    if let Location::Dir(ref cur) = tb.loc {
                                        if gone_mounts.iter().any(|m| cur == m || cur.starts_with(m)) {
                                            tb.navigate(
                                                Location::ThisPc,
                                                cfg.show_hidden,
                                                cfg.default_view,
                                                cfg.folders_first,
                                                true,
                                            );
                                        }
                                    }
                                }
                            }
                            window_geom::set_window_title(
                                &conn,
                                win,
                                &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                            );
                            if !unmount_errs.is_empty() {
                                status_notice = Some((
                                    format!("Disconnected with warning: {}", unmount_errs[0]),
                                    Instant::now(),
                                ));
                            } else {
                                let count = removed_targets.len();
                                let msg = if count == 1 {
                                    format!("Disconnected {}", removed_targets[0].display())
                                } else {
                                    format!("Disconnected {count} network drives")
                                };
                                status_notice = Some((msg, Instant::now()));
                            }
                            need_redraw = true;
                        }
                    }
                    "open_drive_tab" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if let Some(mp) = drv.mount_point {
                                tabs.push(ExplorerTab::new(
                                    Location::Dir(mp),
                                    cfg.show_hidden,
                                    cfg.default_view,
                                    SortBy::Name,
                                    false,
                                    cfg.folders_first,
                                ));
                                active_tab = tabs.len() - 1;
                                window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                need_redraw = true;
                            }
                        }
                    }
                    "open_drive_window" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if let Some(mp) = drv.mount_point {
                                spawn_new_window(&mp.display().to_string());
                            }
                        }
                    }
                    "pin_drive" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if let Some(mp) = drv.mount_point {
                                if !cfg.pins.contains(&mp) {
                                    cfg.pins.push(mp);
                                    cfg.save_pins();
                                    need_redraw = true;
                                }
                            }
                        }
                    }
                    "unpin_drive" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if let Some(mp) = drv.mount_point {
                                cfg.pins.retain(|p| p != &mp);
                                cfg.save_pins();
                                need_redraw = true;
                            }
                        }
                    }
                    "open_drive_term" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if let Some(mp) = drv.mount_point {
                                open_terminal_in(&mp);
                            }
                        }
                    }
                    "copy_drive_path" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if let Some(mp) = drv.mount_point {
                                clipboard.set_text(&conn, win, format!("\"{}\"", mp.display()));
                                status_notice = Some(("Path copied to clipboard".into(), Instant::now()));
                                need_redraw = true;
                            }
                        }
                    }
                    "paste_drive" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if let Some(mp) = drv.mount_point {
                                if !fs_ops::fenced_out(&mp) {
                                    if let Some((srcs, is_cut)) = read_paste_files(&clip_files, clip_is_cut, &clipboard, &conn, win) {
                                        let kind = if is_cut { JobKind::Move } else { JobKind::Copy };
                                        if let Some(conflicts) = resolve_copy_move_conflicts(
                                            &conn,
                                            screen_num,
                                            win,
                                            &mut text,
                                            &pal,
                                            scale,
                                            kind,
                                            &srcs,
                                            &mp,
                                            &mut repaint_host,
                                        ) {
                                            let j = fs_ops::start_file_job_with_conflicts(kind, srcs, mp, conflicts);
                                            active_jobs.push(j);
                                            need_redraw = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    "eject_drive" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            loop {
                                match fs_ops::eject_drive(&drv.dev, drv.mount_point.as_deref()) {
                                    Ok(msg) => {
                                        let (l, n) = refresh_drives(&mut cfg);
                                        local_drives = l;
                                        net_drives = n;
                                        status_notice = Some((msg, Instant::now()));
                                        break;
                                    }
                                    Err(e) => {
                                        if panels_ui::is_busy_error(&e) {
                                            let target = drv
                                                .mount_point
                                                .clone()
                                                .unwrap_or_else(|| PathBuf::from(&drv.dev));
                                            let retry = panels_ui::show_busy_unlocker_dialog(
                                                &conn,
                                                screen_num,
                                                win,
                                                &mut text,
                                                &pal,
                                                scale,
                                                &target,
                                                &e,
                                                &mut repaint_host,
                                            );
                                            if retry {
                                                continue;
                                            }
                                        }
                                        status_notice = Some((e, Instant::now()));
                                        break;
                                    }
                                }
                            }
                            need_redraw = true;
                        }
                    }
                    "disk_cleanup" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if let Some(mp) = drv.mount_point {
                                if fs_ops::launch_disk_cleanup(&mp) {
                                    status_notice = Some((format!("Launched Disk Cleanup for {}", drv.name), Instant::now()));
                                } else {
                                    status_notice = Some(("nfua-cleanup not found".into(), Instant::now()));
                                }
                                need_redraw = true;
                            }
                        }
                    }
                    "open_diskmgmt" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if !fs_ops::launch_disk_management(Some(&drv.dev)) {
                                status_notice = Some(("nfua-diskmgmt not found".into(), Instant::now()));
                                need_redraw = true;
                            }
                        }
                    }
                    "open_diskmgmt_any" => {
                        if !fs_ops::launch_disk_management(None) {
                            status_notice = Some(("nfua-diskmgmt not found".into(), Instant::now()));
                            need_redraw = true;
                        }
                    }
                    "open_settings" => {
                        if !fs_ops::launch_settings() {
                            status_notice = Some(("nfua-settings not found".into(), Instant::now()));
                            need_redraw = true;
                        }
                    }
                    "system_props" => {
                        if !fs_ops::launch_settings_system() {
                            status_notice = Some(("nfua-settings not found".into(), Instant::now()));
                            need_redraw = true;
                        }
                    }
                    "change_drive_letter" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            let all: Vec<DriveInfo> = local_drives.iter().chain(net_drives.iter()).cloned().collect();
                            if let Some(ch) = dialogs_ui::show_change_drive_letter_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &pal,
                                scale,
                                &drv,
                                &all,
                                &mut repaint_host,
                            ) {
                                match fs_ops::set_drive_letter(&mut cfg.letters, &all, &drv.key, ch.letter.as_deref(), ch.swap) {
                                    Ok(assigned) => {
                                        let (l, n) = refresh_drives(&mut cfg);
                                        local_drives = l;
                                        net_drives = n;
                                        cfg.save_letters(&local_drives, &net_drives);
                                        window_geom::set_window_title(
                                            &conn,
                                            win,
                                            &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                                        );
                                        let msg = match assigned {
                                            Some(lt) => format!("Assigned {lt}: to {}", drv.label),
                                            None => format!("Removed drive letter for {}", drv.label),
                                        };
                                        status_notice = Some((msg, Instant::now()));
                                    }
                                    Err(e) => status_notice = Some((e, Instant::now())),
                                }
                            }
                            need_redraw = true;
                        }
                    }
                    "open_new_window" => {
                        let dirs: Vec<PathBuf> = tabs[active_tab]
                            .selected_entries()
                            .into_iter()
                            .filter(|e| e.is_dir)
                            .map(|e| e.path.clone())
                            .take(5)
                            .collect();
                        for d in dirs {
                            spawn_new_window(&d.display().to_string());
                        }
                    }
                    "unpin_current" => {
                        if let Some(dir) = tabs[active_tab].loc.as_dir().cloned() {
                            cfg.pins.retain(|p| p != &dir);
                            cfg.save_pins();
                            need_redraw = true;
                        }
                    }
                    "unpin_selected" => {
                        let dirs: HashSet<PathBuf> = tabs[active_tab]
                            .selected_entries()
                            .into_iter()
                            .filter(|e| e.is_dir)
                            .map(|e| e.path.clone())
                            .collect();
                        cfg.pins.retain(|p| !dirs.contains(p));
                        cfg.save_pins();
                        need_redraw = true;
                    }
                    "share_folder" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first() {
                            if !fs_ops::launch_share_give_access(&first.path) {
                                status_notice = Some(("nfua-sharing not found".into(), Instant::now()));
                                need_redraw = true;
                            }
                        }
                    }
                    "edit_file" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first() {
                            fs_ops::launch_editor_for(&first.path);
                        }
                    }
                    "set_wallpaper" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first() {
                            if fs_ops::launch_wallpaper_setter(&first.path) {
                                status_notice = Some(("Desktop background updated".into(), Instant::now()));
                            } else {
                                status_notice = Some(("nfua-desktop not found".into(), Instant::now()));
                            }
                            need_redraw = true;
                        }
                    }
                    "extract_all" => {
                        let arcs: Vec<PathBuf> = tabs[active_tab]
                            .selected_entries()
                            .into_iter()
                            .filter(|e| e.is_archive)
                            .map(|e| e.path.clone())
                            .collect();
                        if let Some(arc) = arcs.into_iter().next() {
                            if let Err(bomb_err) = fs_ops::check_archive_zip_bomb(&arc) {
                                status_notice = Some((bomb_err.clone(), Instant::now()));
                                if !fs_ops::is_automated_session() {
                                    dialogs_ui::show_error_dialog(
                                        &conn,
                                        screen_num,
                                        win,
                                        &mut text,
                                        &pal,
                                        scale,
                                        "Archive Safety Warning",
                                        "Extraction blocked:",
                                        &[bomb_err],
                                        &mut repaint_host,
                                    );
                                }
                                need_redraw = true;
                            } else {
                                let arc_name = arc
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("archive")
                                    .to_string();
                                let stem = fs_ops::archive_stem(&arc_name);
                                let default_dest = tabs[active_tab]
                                    .loc
                                    .as_dir()
                                    .cloned()
                                    .or_else(|| arc.parent().map(Path::to_path_buf))
                                    .unwrap_or_else(paths::home_dir)
                                    .join(stem);
                                if let Some((dest, open_when_done)) = dialogs_ui::show_extract_all_dialog(
                                    &conn,
                                    screen_num,
                                    win,
                                    &mut text,
                                    &pal,
                                    scale,
                                    &arc_name,
                                    &default_dest,
                                    &mut repaint_host,
                                ) {
                                    if !fs_ops::fenced_out(&dest) {
                                        let j = fs_ops::start_file_job(JobKind::Extract, vec![arc], dest.clone());
                                        std::thread::sleep(Duration::from_millis(120));
                                        if j.active.load(Ordering::SeqCst) {
                                            dialogs_ui::show_copy_progress_dialog(&conn, screen_num, win, &mut text, &pal, scale, &j, &mut repaint_host);
                                        }
                                        if open_when_done {
                                            pending_extract_open.push((Arc::clone(&j), dest));
                                        }
                                        active_jobs.push(j);
                                    }
                                }
                                need_redraw = true;
                            }
                        }
                    }
                    "create_shortcut" => {
                        let ps = tabs[active_tab].selected_paths();
                        let mut created = 0usize;
                        for p in ps {
                            let target_dir = tabs[active_tab]
                                .loc
                                .as_dir()
                                .cloned()
                                .or_else(|| p.parent().map(Path::to_path_buf));
                            if let Some(dir) = target_dir {
                                if fs_ops::create_shortcut_in(&p, &dir).is_ok() {
                                    created += 1;
                                }
                            }
                        }
                        if created > 0 {
                            tabs[active_tab].reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                            status_notice = Some((format!("Created {created} shortcut(s)"), Instant::now()));
                            need_redraw = true;
                        }
                    }
                    "shortcut_desktop" => {
                        let ps = tabs[active_tab].selected_paths();
                        let desk = paths::home_dir().join("Desktop");
                        if desk.is_dir() && !fs_ops::fenced_out(&desk) {
                            let mut created = 0usize;
                            for p in ps {
                                if fs_ops::create_shortcut_in(&p, &desk).is_ok() {
                                    created += 1;
                                }
                            }
                            if created > 0 {
                                status_notice = Some((format!("Created {created} Desktop shortcut(s)"), Instant::now()));
                                need_redraw = true;
                            }
                        }
                    }
                    "paste_shortcut" => {
                        if let Some(dir) = tabs[active_tab].loc.as_dir().cloned() {
                            if let Some((srcs, _)) = read_paste_files(&clip_files, clip_is_cut, &clipboard, &conn, win) {
                                let mut created = 0usize;
                                for p in &srcs {
                                    if fs_ops::create_shortcut_in(p, &dir).is_ok() {
                                        created += 1;
                                    }
                                }
                                if created > 0 {
                                    tabs[active_tab].reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                                    status_notice = Some((format!("Pasted {created} shortcut(s)"), Instant::now()));
                                    need_redraw = true;
                                }
                            }
                        }
                    }
                    "drive_props" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            let out = dialogs_ui::show_properties_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &mut icons,
                                &pal,
                                scale,
                                PropertiesTarget::Drive(&drv),
                                &local_drives,
                                &net_drives,
                                &mut repaint_host,
                            );
                            if let Some((k, lbl)) = out.label_changed {
                                cfg.drive_names.insert(k, lbl);
                                let (l, n) = refresh_drives(&mut cfg);
                                local_drives = l;
                                net_drives = n;
                                cfg.save_letters(&local_drives, &net_drives);
                            }
                            if let Some((k, letter, swap)) = out.letter_changed {
                                let all: Vec<DriveInfo> = local_drives.iter().chain(net_drives.iter()).cloned().collect();
                                if fs_ops::set_drive_letter(&mut cfg.letters, &all, &k, letter.as_deref(), swap).is_ok() {
                                    let (l, n) = refresh_drives(&mut cfg);
                                    local_drives = l;
                                    net_drives = n;
                                    cfg.save_letters(&local_drives, &net_drives);
                                    window_geom::set_window_title(
                                        &conn,
                                        win,
                                        &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives),
                                    );
                                }
                            }
                            if out.unlock_requested {
                                pending_drive_ctx = Some(drv);
                                pending_actions.push("unlock_drive".into());
                            }
                            need_redraw = true;
                        }
                    }
                    "props" => {
                        let ctx_ps = pending_ctx_paths.take();
                        let sel_ps = tabs[active_tab].selected_paths();
                        match resolve_properties_target(
                            &tabs[active_tab].loc,
                            &sel_ps,
                            ctx_ps.as_deref(),
                            selected_drive_key.as_deref(),
                            &local_drives,
                            &net_drives,
                        ) {
                            ResolvedPropsTarget::SystemProps => {
                                pending_actions.push("system_props".into());
                            }
                            ResolvedPropsTarget::Drive(drv) => {
                                pending_drive_ctx = Some(drv);
                                pending_actions.push("drive_props".into());
                            }
                            ResolvedPropsTarget::ArchiveSelected => {
                                if let Some((arc_p, inner)) = tabs[active_tab].loc.as_archive() {
                                    let ents: Vec<_> = tabs[active_tab].selected_entries().into_iter().cloned().collect();
                                    dialogs_ui::show_archive_entry_properties_dialog(
                                        &conn,
                                        screen_num,
                                        win,
                                        &mut text,
                                        &pal,
                                        scale,
                                        arc_p,
                                        inner,
                                        &ents,
                                        &mut repaint_host,
                                    );
                                    need_redraw = true;
                                }
                            }
                            ResolvedPropsTarget::Paths(ps) if !ps.is_empty() => {
                                let out = dialogs_ui::show_properties_dialog(
                                    &conn,
                                    screen_num,
                                    win,
                                    &mut text,
                                    &mut icons,
                                    &pal,
                                    scale,
                                    PropertiesTarget::Paths(&ps),
                                    &local_drives,
                                    &net_drives,
                                    &mut repaint_host,
                                );
                                if out.renamed.is_some() || out.perms_changed {
                                    tabs[active_tab].reload(cfg.show_hidden, cfg.folders_first);
                                }
                                need_redraw = true;
                            }
                            _ => {}
                        }
                    }
                    "quick_look" => {
                        if tabs[active_tab].loc != Location::ThisPc && !matches!(tabs[active_tab].loc, Location::Archive { .. }) {
                            let all_files: Vec<PathBuf> = tabs[active_tab]
                                .filtered
                                .iter()
                                .filter_map(|&i| tabs[active_tab].entries.get(i))
                                .filter(|e| e.path.exists())
                                .map(|e| e.path.clone())
                                .collect();
                            let sel_ps = tabs[active_tab].selected_paths();
                            let target = sel_ps.first().cloned().or_else(|| all_files.first().cloned());
                            if let Some(t) = target {
                                let list = if all_files.contains(&t) { all_files } else { vec![t.clone()] };
                                let start_idx = list.iter().position(|p| p == &t).unwrap_or(0);
                                if let Some(open_p) = dialogs_ui::show_quick_look_dialog(
                                    &conn,
                                    screen_num,
                                    win,
                                    &mut text,
                                    &mut icons,
                                    &pal,
                                    scale,
                                    &list,
                                    start_idx,
                                    &mut repaint_host,
                                ) {
                                    if open_p.is_dir() {
                                        icons.cancel_pending_folder_thumbs();
                                        tabs[active_tab].navigate_with_mapped(Location::Dir(open_p), cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                        apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                    } else if archive_fs::is_browsable_archive(&open_p) {
                                        icons.cancel_pending_folder_thumbs();
                                        tabs[active_tab].navigate_with_mapped(
                                            Location::Archive { archive_path: open_p, inner_dir: String::new() },
                                            cfg.show_hidden,
                                            cfg.default_view,
                                            cfg.folders_first,
                                            true,
                                            &cfg.mapped,
                                        );
                                    } else {
                                        open_explorer_file(
                                            &open_p,
                                            &conn,
                                            screen_num,
                                            win,
                                            &mut text,
                                            &mut icons,
                                            &pal,
                                            scale,
                                            &mut status_notice,
                                            &mut repaint_host,
                                        );
                                    }
                                }
                                need_redraw = true;
                            }
                        }
                    }
                    "duplicate" => {
                        let ps = tabs[active_tab].selected_paths();
                        let can_dup = tabs[active_tab].loc.as_dir().is_some()
                            || matches!(tabs[active_tab].loc, Location::Search { .. } | Location::Recent);
                        if can_dup && !ps.is_empty() {
                            status_notice = Some((format!("Duplicating {} item(s)...", ps.len()), Instant::now()));
                            active_jobs.push(fs_ops::start_file_job(JobKind::Duplicate, ps, PathBuf::new()));
                            need_redraw = true;
                        }
                    }
                    "create_link_in" => {
                        let ps = tabs[active_tab].selected_paths();
                        if !ps.is_empty() {
                            let init = tabs[active_tab]
                                .loc
                                .as_dir()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| paths::home_dir().display().to_string());
                            if let Some(dest_s) = dialogs_ui::show_path_prompt_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &pal,
                                scale,
                                "Create link in...",
                                "Destination folder for symbolic link(s):",
                                &init,
                                "Create Link",
                                &mut repaint_host,
                            ) {
                                let dest = PathBuf::from(dest_s);
                                if dest.is_dir() {
                                    let mut created = 0usize;
                                    for p in ps {
                                        if fs_ops::create_symlink_in(&p, &dest).is_ok() {
                                            created += 1;
                                        }
                                    }
                                    tabs[active_tab].reload(cfg.show_hidden, cfg.folders_first);
                                    status_notice = Some((format!("Created {created} link(s)"), Instant::now()));
                                } else {
                                    status_notice = Some(("Destination folder does not exist".into(), Instant::now()));
                                }
                            }
                            need_redraw = true;
                        }
                    }
                    "open_with_choose" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first().cloned().cloned() {
                            if let Some(chosen) = openwith::show_choose_app_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &mut icons,
                                &pal,
                                scale,
                                &first.path,
                                openwith::ChooseAppMode::Open,
                                &mut repaint_host,
                            ) {
                                let res = if let Some(ref custom) = chosen.custom_cmd {
                                    if fs_ops::launch_command_with_path(custom, &first.path) {
                                        Ok(())
                                    } else {
                                        Err(format!("Could not start {custom}"))
                                    }
                                } else {
                                    openwith::launch_desktop_app(&chosen.app, std::slice::from_ref(&first.path))
                                };
                                match res {
                                    Ok(()) => {
                                        fs_ops::record_recent_file(&first.path);
                                        if chosen.set_as_default {
                                            status_notice = Some((
                                                format!("Opened with {} (set as default)", chosen.app.name),
                                                Instant::now(),
                                            ));
                                        }
                                    }
                                    Err(e) => status_notice = Some((e, Instant::now())),
                                }
                            }
                            need_redraw = true;
                        }
                    }
                    "toggle_details_pane" => {
                        cfg.details_pane = !cfg.details_pane;
                        details_pane_state.visible = cfg.details_pane;
                        if !details_pane_state.visible {
                            details_pane_state.cancel_workers();
                            details_pane_state.tags_editing = false;
                        } else {
                            details_pane_state.target_paths.clear();
                        }
                        cfg.save_key("details_pane", json!(cfg.details_pane));
                        need_redraw = true;
                    }
                    "toggle_dual_pane" => {
                        dual_pane = !dual_pane;
                        if dual_pane {
                            if secondary_tab.is_none() {
                                let start_loc = tabs[active_tab]
                                    .loc
                                    .as_dir()
                                    .cloned()
                                    .map(Location::Dir)
                                    .unwrap_or_else(|| Location::Dir(paths::home_dir()));
                                let mut t2 = ExplorerTab::new(
                                    start_loc,
                                    cfg.show_hidden,
                                    ViewMode::Details,
                                    SortBy::Name,
                                    false,
                                    cfg.folders_first,
                                );
                                t2.reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                                secondary_tab = Some(t2);
                            }
                            status_notice = Some(("Dual pane enabled (Tab switches pane, Shift+F5 copy, Shift+F6 move)".into(), Instant::now()));
                        } else {
                            active_pane = 0;
                            secondary_tab = None;
                        }
                        need_redraw = true;
                    }
                    "dual_copy" | "dual_move" => {
                        if dual_pane {
                            let is_move = act == "dual_move";
                            if let Some(dest) = dual_pane_transfer_target(active_pane, &tabs[active_tab], secondary_tab.as_ref()) {
                                let srcs = if active_pane == 0 {
                                    tabs[active_tab].selected_paths()
                                } else {
                                    secondary_tab.as_ref().map(|t| t.selected_paths()).unwrap_or_default()
                                };
                                if !srcs.is_empty() && dest.is_dir() && !fs_ops::fenced_out(&dest) {
                                    let kind = if is_move { JobKind::Move } else { JobKind::Copy };
                                    if let Some(decisions) = resolve_copy_move_conflicts(
                                        &conn,
                                        screen_num,
                                        win,
                                        &mut text,
                                        &pal,
                                        scale,
                                        kind,
                                        &srcs,
                                        &dest,
                                        &mut repaint_host,
                                    ) {
                                        let j = fs_ops::start_file_job_with_conflicts(kind, srcs, dest, decisions);
                                        active_jobs.push(j);
                                        status_notice = Some((
                                            format!("{} to opposite pane", if is_move { "Moving" } else { "Copying" }),
                                            Instant::now(),
                                        ));
                                    }
                                    need_redraw = true;
                                }
                            } else {
                                status_notice = Some(("Opposite pane must show a folder".into(), Instant::now()));
                                need_redraw = true;
                            }
                        }
                    }
                    "toggle_col_tags" => {
                        cfg.show_col_tags = !cfg.show_col_tags;
                        cfg.save_key("show_col_tags", json!(cfg.show_col_tags));
                        need_redraw = true;
                    }
                    "toggle_col_rating" => {
                        cfg.show_col_rating = !cfg.show_col_rating;
                        cfg.save_key("show_col_rating", json!(cfg.show_col_rating));
                        need_redraw = true;
                    }
                    "convert_image" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first().cloned().cloned() {
                            if first.is_image {
                                if let Some(out_p) = panels_ui::show_image_convert_dialog(
                                    &conn,
                                    screen_num,
                                    win,
                                    &mut text,
                                    &pal,
                                    scale,
                                    &first.path,
                                    &mut repaint_host,
                                ) {
                                    tabs[active_tab].reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                                    status_notice = Some((
                                        format!(
                                            "Saved {}",
                                            out_p.file_name().and_then(|s| s.to_str()).unwrap_or("image")
                                        ),
                                        Instant::now(),
                                    ));
                                }
                                need_redraw = true;
                            }
                        }
                    }
                    "trash_props" => {
                        let mut on_empty = || {
                            let j = fs_ops::start_file_job(JobKind::EmptyTrash, Vec::new(), PathBuf::new());
                            active_jobs.push(Arc::clone(&j));
                            j
                        };
                        if let Some(res) = panels_ui::show_recycle_bin_properties_dialog(
                            &conn,
                            screen_num,
                            win,
                            &mut text,
                            &pal,
                            scale,
                            &local_drives,
                            &cfg.trash_limits,
                            cfg.confirm_trash,
                            &mut on_empty,
                            &mut repaint_host,
                        ) {
                            cfg.trash_limits = res.limits;
                            cfg.confirm_trash = res.confirm_trash;
                            cfg.save_trash_limits();
                            cfg.save_key("confirm_trash", json!(cfg.confirm_trash));
                            if res.emptied && tabs[active_tab].loc == Location::Trash {
                                tabs[active_tab].reload(cfg.show_hidden, cfg.folders_first);
                            }
                            status_notice = Some(("Saved Recycle Bin properties".into(), Instant::now()));
                        }
                        need_redraw = true;
                    }
                    "send_to_start" => {
                        let ps = tabs[active_tab].selected_paths();
                        match fs_ops::send_to_start_menu(&ps) {
                            Ok(n) if n > 0 => {
                                status_notice = Some((format!("Pinned {n} item(s) to Start menu"), Instant::now()));
                            }
                            Ok(_) => {}
                            Err(e) => status_notice = Some((e, Instant::now())),
                        }
                        need_redraw = true;
                    }
                    "send_to_phone" => {
                        let ps = tabs[active_tab].selected_paths();
                        match fs_ops::send_to_phone(&ps) {
                            Ok(n) => {
                                status_notice = Some((format!("Sent {n} file(s) to Phone"), Instant::now()));
                            }
                            Err(e) => status_notice = Some((e, Instant::now())),
                        }
                        need_redraw = true;
                    }
                    "play_media_playlist" => {
                        let ps = tabs[active_tab].selected_paths();
                        match fs_ops::play_media_playlist(&ps) {
                            Ok(n) => {
                                status_notice = Some((format!("Playing {n} media file(s)"), Instant::now()));
                            }
                            Err(e) => status_notice = Some((e, Instant::now())),
                        }
                        need_redraw = true;
                    }
                    "open_options" => {
                        pending_actions.push("open_options:general".into());
                    }
                    "checksums" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first().cloned().cloned() {
                            if !first.is_dir {
                                if let Some(sha) = dialogs_ui::show_checksums_dialog(
                                    &conn,
                                    screen_num,
                                    win,
                                    &mut text,
                                    &pal,
                                    scale,
                                    &first.path,
                                    &mut repaint_host,
                                ) {
                                    clipboard.set_text(&conn, win, sha);
                                    status_notice = Some(("SHA-256 copied to clipboard".into(), Instant::now()));
                                }
                                need_redraw = true;
                            }
                        }
                    }
                    "run_in_terminal" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first() {
                            let dir = first.path.parent().unwrap_or(Path::new("/"));
                            for bin in ["nfua-terminal", "xfce4-terminal", "x-terminal-emulator"] {
                                if Command::new(bin)
                                    .arg("-e")
                                    .arg(&first.path)
                                    .current_dir(dir)
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null())
                                    .spawn()
                                    .is_ok()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    "make_executable" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first() {
                            if fs_ops::allow_appimage(&first.path).is_ok() {
                                status_notice = Some((format!("Marked {} executable", first.name), Instant::now()));
                                need_redraw = true;
                            }
                        }
                    }
                    "iso_mount" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first().cloned().cloned() {
                            match fs_ops::mount_disk_image(&first.path) {
                                Ok(mp) => {
                                    let (l, n) = refresh_drives(&mut cfg);
                                    local_drives = l;
                                    net_drives = n;
                                    icons.cancel_pending_folder_thumbs();
                                    tabs[active_tab].navigate(Location::Dir(mp), cfg.show_hidden, cfg.default_view, cfg.folders_first, true);
                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                    status_notice = Some((format!("Mounted {}", first.name), Instant::now()));
                                }
                                Err(e) => status_notice = Some((format!("Mount failed: {e}"), Instant::now())),
                            }
                            need_redraw = true;
                        }
                    }
                    "iso_unmount" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first().cloned().cloned() {
                            match fs_ops::unmount_disk_image(&first.path) {
                                Ok(()) => {
                                    let (l, n) = refresh_drives(&mut cfg);
                                    local_drives = l;
                                    net_drives = n;
                                    status_notice = Some((format!("Unmounted {}", first.name), Instant::now()));
                                }
                                Err(e) => status_notice = Some((format!("Unmount failed: {e}"), Instant::now())),
                            }
                            need_redraw = true;
                        }
                    }
                    "iso_write_usb" => {
                        if let Some(first) = tabs[active_tab].selected_entries().first() {
                            if !fs_ops::launch_write_to_usb(&first.path) {
                                status_notice = Some(("nfua-usbwriter / nfua-diskmgmt not found".into(), Instant::now()));
                                need_redraw = true;
                            }
                        }
                    }
                    "format_drive" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if !fs_ops::launch_disk_format(&drv.dev) {
                                status_notice = Some(("nfua-diskmgmt not found".into(), Instant::now()));
                                need_redraw = true;
                            }
                        }
                    }
                    "wipe_drive" => {
                        if let Some(drv) = pending_drive_ctx.take() {
                            if !fs_ops::launch_disk_wipe(&drv.dev) {
                                status_notice = Some(("nfua-diskmgmt not found".into(), Instant::now()));
                                need_redraw = true;
                            }
                        }
                    }
                    "arc_extract_sel" => {
                        if let Some((archive, members)) = arc_sel.filter(|(_, m)| !m.is_empty()) {
                            let outer = archive_fs::outermost(&archive);
                            let def_dest = outer.parent().unwrap_or(Path::new("/")).display().to_string();
                            if let Some(dest_s) = dialogs_ui::show_path_prompt_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &pal,
                                scale,
                                "Extract selected...",
                                "Extract selected archive items to folder:",
                                &def_dest,
                                "Extract",
                                &mut repaint_host,
                            ) {
                                let dest = PathBuf::from(dest_s);
                                if !dest.is_absolute() {
                                    status_notice = Some(("Type the full path of the folder".into(), Instant::now()));
                                } else if !fs_ops::fenced_out(&dest) {
                                    archive_jobs.push(run_archive_job(
                                        ArchiveTask::ExtractTo(dest), archive, members, &conn, screen_num, win, &mut text, &pal,
                                        scale, &mut active_jobs, &mut repaint_host,
                                    ));
                                }
                            }
                            need_redraw = true;
                        }
                    }
                    "arc_dual_copy" => {
                        if let Some((archive, members)) = arc_sel.filter(|(_, m)| !m.is_empty()) {
                            match dual_pane_transfer_target(active_pane, &tabs[active_tab], secondary_tab.as_ref()) {
                                Some(dest) if !fs_ops::fenced_out(&dest) => archive_jobs.push(run_archive_job(
                                    ArchiveTask::ExtractTo(dest), archive, members, &conn, screen_num, win, &mut text, &pal, scale,
                                    &mut active_jobs, &mut repaint_host,
                                )),
                                _ => status_notice = Some(("Opposite pane must show a folder".into(), Instant::now())),
                            }
                            need_redraw = true;
                        }
                    }
                    "arc_copy" => {
                        if let Some((archive, members)) = arc_sel.filter(|(_, m)| !m.is_empty()) {
                            archive_jobs.push(run_archive_job(
                                ArchiveTask::Copy, archive, members, &conn, screen_num, win, &mut text, &pal, scale,
                                &mut active_jobs, &mut repaint_host,
                            ));
                            need_redraw = true;
                        }
                    }
                    "arc_extract_all" => {
                        if let Some((archive, _)) = arc_sel {
                            need_redraw = true;
                            if let Err(bomb_err) = fs_ops::check_archive_zip_bomb(&archive) {
                                status_notice = Some((bomb_err, Instant::now()));
                                continue;
                            }
                            let outer = archive_fs::outermost(&archive);
                            let here = outer.parent().unwrap_or(Path::new("/"));
                            let arc_name = archive.file_name().and_then(|s| s.to_str()).unwrap_or("archive").to_string();
                            if let Some((dest, open_when_done)) = dialogs_ui::show_extract_all_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &pal,
                                scale,
                                &arc_name,
                                &fs_ops::smart_extract_here_dest(&archive, here),
                                &mut repaint_host,
                            ) {
                                if !fs_ops::fenced_out(&dest) {
                                    let j = fs_ops::start_file_job(JobKind::Extract, vec![archive], dest.clone());
                                    std::thread::sleep(Duration::from_millis(120));
                                    if j.active.load(Ordering::SeqCst) {
                                        dialogs_ui::show_copy_progress_dialog(&conn, screen_num, win, &mut text, &pal, scale, &j, &mut repaint_host);
                                    }
                                    if open_when_done {
                                        pending_extract_open.push((Arc::clone(&j), dest));
                                    }
                                    active_jobs.push(j);
                                }
                            }
                        }
                    }
                    "copy_to_choose" | "move_to_choose" => {
                        let is_move = act == "move_to_choose";
                        let ps = tabs[active_tab].selected_paths();
                        if !ps.is_empty() {
                            let init = paths::home_dir().display().to_string();
                            if let Some(dest_s) = dialogs_ui::show_path_prompt_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &pal,
                                scale,
                                if is_move { "Move to..." } else { "Copy to..." },
                                "Destination folder:",
                                &init,
                                if is_move { "Move" } else { "Copy" },
                                &mut repaint_host,
                            ) {
                                let dest = PathBuf::from(dest_s);
                                if dest.is_dir() && !fs_ops::fenced_out(&dest) {
                                    let kind = if is_move { JobKind::Move } else { JobKind::Copy };
                                    let j = fs_ops::start_file_job(kind, ps, dest);
                                    active_jobs.push(j);
                                } else {
                                    status_notice = Some(("Destination folder does not exist".into(), Instant::now()));
                                }
                            }
                            need_redraw = true;
                        }
                    }
                    other => {
                        if let Some(tab_word) = other.strip_prefix("open_options:") {
                            let init_tab = options_ui::OptionsTab::from_str(tab_word);
                            let init_vals = cfg.to_folder_options();
                            let can_apply_folders = tabs[active_tab].loc.as_dir().is_some();
                            let cur_view = tabs[active_tab].view;
                            let cur_sort = tabs[active_tab].sort;
                            let cur_desc = tabs[active_tab].sort_desc;

                            let mut applied_any = false;
                            let mut reload_tabs = false;
                            let mut reload_drives = false;
                            let mut clear_hist = false;
                            let mut apply_to_all = false;
                            let mut reset_all = false;

                            let mut on_apply = |vals: &options_ui::FolderOptionsValues| {
                                let (h_chg, d_chg) = cfg.apply_folder_options(vals, true);
                                applied_any = true;
                                if h_chg {
                                    reload_tabs = true;
                                }
                                if d_chg {
                                    reload_drives = true;
                                }
                            };
                            let mut on_clear = || {
                                clear_hist = true;
                            };
                            let mut on_apply_folders = || {
                                apply_to_all = true;
                            };
                            let mut on_reset_folders = || {
                                reset_all = true;
                            };

                            let _res = options_ui::show_folder_options_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &pal,
                                scale,
                                init_vals,
                                init_tab,
                                can_apply_folders,
                                &mut on_apply,
                                &mut on_clear,
                                &mut on_apply_folders,
                                &mut on_reset_folders,
                                &mut repaint_host,
                            );

                            if clear_hist {
                                let _ = fs_ops::clear_recent_files();
                                cfg.address_history.clear();
                                cfg.save_key("address_history", json!([]));
                                if tabs[active_tab].loc == Location::Recent {
                                    tabs[active_tab].reload(cfg.show_hidden, cfg.folders_first);
                                }
                            }
                            if apply_to_all && cur_view != ViewMode::ThisPc {
                                cfg.default_view = cur_view;
                                cfg.save_key("view", json!(cur_view.as_str()));
                                cfg.save_key("sort", json!(cur_sort.as_str()));
                                if let Some(cfg_dir) = config_path().parent() {
                                    fs_ops::reset_folder_prefs(cfg_dir);
                                }
                                for t in &mut tabs {
                                    if t.loc != Location::ThisPc {
                                        t.view = cur_view;
                                        t.sort = cur_sort;
                                        t.sort_desc = cur_desc;
                                        t.sort_preserving_selection(cfg.folders_first);
                                    }
                                }
                            }
                            if reset_all {
                                if let Some(cfg_dir) = config_path().parent() {
                                    fs_ops::reset_folder_prefs(cfg_dir);
                                }
                                for t in &mut tabs {
                                    if t.loc != Location::ThisPc {
                                        t.view = cfg.default_view;
                                        t.sort = SortBy::Name;
                                        t.sort_desc = false;
                                        t.sort_preserving_selection(cfg.folders_first);
                                    }
                                }
                            }
                            if reload_drives {
                                let (l, n) = refresh_drives(&mut cfg);
                                local_drives = l;
                                net_drives = n;
                            }
                            if reload_tabs || applied_any {
                                for t in &mut tabs {
                                    if reload_tabs {
                                        t.reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                                    } else {
                                        t.sort_preserving_selection(cfg.folders_first);
                                    }
                                }
                                if let Some(ref mut t2) = secondary_tab {
                                    if reload_tabs {
                                        t2.reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                                    } else {
                                        t2.sort_preserving_selection(cfg.folders_first);
                                    }
                                }
                            }
                            need_redraw = true;
                        } else if let Some(stars_s) = other.strip_prefix("rate:") {
                            if let Ok(stars) = stars_s.parse::<u8>() {
                                let ps = tabs[active_tab].selected_paths();
                                let mut ok_n = 0usize;
                                for p in ps {
                                    if fs_ops::set_rating(&p, stars).is_ok() {
                                        ok_n += 1;
                                    }
                                }
                                let msg = if stars == 0 {
                                    format!("Cleared rating on {ok_n} item(s)")
                                } else {
                                    format!("Rated {} ({ok_n} item(s))", "★".repeat(stars as usize))
                                };
                                status_notice = Some((msg, Instant::now()));
                                need_redraw = true;
                            }
                        } else if let Some(dp) = other.strip_prefix("copy_to_dir:") {
                            let ps = tabs[active_tab].selected_paths();
                            let dest = PathBuf::from(dp);
                            if !ps.is_empty() && dest.is_dir() && !fs_ops::fenced_out(&dest) {
                                let j = fs_ops::start_file_job(JobKind::Copy, ps, dest);
                                active_jobs.push(j);
                                need_redraw = true;
                            }
                        } else if let Some(dp) = other.strip_prefix("move_to_dir:") {
                            let ps = tabs[active_tab].selected_paths();
                            let dest = PathBuf::from(dp);
                            if !ps.is_empty() && dest.is_dir() && !fs_ops::fenced_out(&dest) {
                                let j = fs_ops::start_file_job(JobKind::Move, ps, dest);
                                active_jobs.push(j);
                                need_redraw = true;
                            }
                        } else if let Some(surface) = other
                            .strip_prefix("arrange_menu:")
                            .or_else(|| other.strip_prefix("edit_menu:"))
                        {
                            let title = match surface {
                                "background" => "Empty space",
                                "drive" => "Drives",
                                _ => "Files and folders",
                            };
                            let defaults = if pending_ctx_default_keys.is_empty() {
                                let (_, raw) = build_file_context_menu_raw(
                                    &tabs[active_tab],
                                    &cfg,
                                    !clip_files.is_empty(),
                                    &undo_stack,
                                    &local_drives,
                                );
                                menu_order::default_menu_keys(&raw)
                            } else {
                                pending_ctx_default_keys.clone()
                            };
                            let start = menu_order::merge_order_keys(
                                cfg.menu_custom.order_for(surface),
                                &defaults,
                            );
                            if let Some(out) = dialogs_ui::show_menu_arranger_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &pal,
                                scale,
                                title,
                                &start,
                                &defaults,
                                cfg.menu_custom.hidden_for(surface),
                                &mut repaint_host,
                            ) {
                                if out.reset_default {
                                    cfg.menu_custom.set_surface(surface, Vec::new(), Vec::new());
                                    status_notice = Some(("Menu reset to default".into(), Instant::now()));
                                } else {
                                    cfg.menu_custom.set_surface(surface, out.order, out.hidden);
                                    status_notice = Some(("Context menu updated".into(), Instant::now()));
                                }
                                let _ = cfg.menu_custom.save_to(&config_path());
                                need_redraw = true;
                            }
                        } else if let Some(vm_s) = other.strip_prefix("view:") {
                            tabs[active_tab].view = ViewMode::from_str(vm_s);
                            persist_tab_folder_pref(&tabs[active_tab]);
                            need_redraw = true;
                        } else if let Some(cmd) = other.strip_prefix("open_with:") {
                            if let Some(first) = tabs[active_tab].selected_entries().first() {
                                fs_ops::record_recent_file(&first.path);
                                fs_ops::launch_command_with_path(cmd, &first.path);
                            }
                        } else if let Some(so_s) = other.strip_prefix("sort:") {
                            let tab = &mut tabs[active_tab];
                            match so_s {
                                "name" => tab.sort = SortBy::Name,
                                "date" => tab.sort = SortBy::Date,
                                "type" => tab.sort = SortBy::Type,
                                "size" => tab.sort = SortBy::Size,
                                "asc" => tab.sort_desc = false,
                                "desc" => tab.sort_desc = true,
                                _ => {}
                            }
                            tab.sort_preserving_selection(cfg.folders_first);
                            persist_tab_folder_pref(tab);
                            need_redraw = true;
                        } else if let Some(ti_s) = other.strip_prefix("close_tab_idx:") {
                            if let Ok(ti) = ti_s.parse::<usize>() {
                                if tabs.len() > 1 && ti < tabs.len() {
                                    let closed = tabs.remove(ti);
                                    closed_tabs.push(closed.loc);
                                    if closed_tabs.len() > 32 {
                                        closed_tabs.remove(0);
                                    }
                                    active_tab = active_tab.min(tabs.len() - 1);
                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                    need_redraw = true;
                                }
                            }
                        } else if let Some(hi_s) = other.strip_prefix("goto_addr_hist:") {
                            if let Ok(hi) = hi_s.parse::<usize>() {
                                if let Some(typed) = cfg.address_history.get(hi).cloned() {
                                    if typed.starts_with("smb://") || typed.starts_with("sftp://") || typed.starts_with("\\\\") {
                                        pending_actions.push(format!("mount_and_open_uri:{typed}"));
                                    } else {
                                        let (loc, sel) = parse_target_with_drives(&typed, false, &local_drives, &net_drives);
                                        icons.cancel_pending_folder_thumbs();
                                        tabs[active_tab].navigate_with_mapped(loc, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                        apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                        if let Some(sp) = sel {
                                            if let Some(i) = tabs[active_tab].entries.iter().position(|e| e.path == sp) {
                                                tabs[active_tab].selected.insert(i);
                                            }
                                        }
                                        window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                        need_redraw = true;
                                    }
                                }
                            }
                        } else if let Some(uri) = other.strip_prefix("mount_and_open_uri:") {
                            if let Some(t) = netmap::parse_target(uri) {
                                let mut creds: Option<netmap::Credentials> = None;
                                let mounted_res = loop {
                                    match netmap::mount_target(&t, creds.as_ref()) {
                                        Ok(mp) => break Ok(mp),
                                        Err(netmap::MapError::NeedsCredentials(msg)) => {
                                            let shown_err = if creds.is_some() { msg.as_str() } else { "" };
                                            let Some(new_creds) = dialogs_ui::show_credentials_dialog(
                                                &conn,
                                                screen_num,
                                                win,
                                                &mut text,
                                                &pal,
                                                scale,
                                                &t.display(),
                                                shown_err,
                                                &mut repaint_host,
                                            ) else {
                                                break Err(String::new());
                                            };
                                            creds = Some(new_creds);
                                        }
                                        Err(netmap::MapError::Failed(e)) => break Err(e),
                                    }
                                };
                                match mounted_res {
                                    Ok(mp) => {
                                        let (l, n) = refresh_drives(&mut cfg);
                                        local_drives = l;
                                        net_drives = n;
                                        if mp.is_dir() {
                                            icons.cancel_pending_folder_thumbs();
                                            tabs[active_tab].navigate_with_mapped(Location::Dir(mp), cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                            apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                            window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                        }
                                    }
                                    Err(e) if !e.is_empty() => {
                                        status_notice = Some((format!("Could not connect {uri}: {e}"), Instant::now()));
                                    }
                                    Err(_) => {}
                                }
                                need_redraw = true;
                            } else {
                                // Direct gio mount fallback for arbitrary smb:// or sftp:// URIs (e.g. host root smb://host/)
                                let out = Command::new("gio")
                                    .args(["mount", uri])
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::piped())
                                    .stderr(Stdio::piped())
                                    .output();
                                match out {
                                    Ok(o) if o.status.success() => {
                                        tabs[active_tab].reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                                        status_notice = Some((format!("Mounted {uri}"), Instant::now()));
                                    }
                                    Ok(o) => {
                                        let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                                        status_notice = Some((
                                            if err.is_empty() { format!("Could not mount {uri}") } else { err },
                                            Instant::now(),
                                        ));
                                    }
                                    Err(e) => status_notice = Some((format!("gio mount failed: {e}"), Instant::now())),
                                }
                                need_redraw = true;
                            }
                        } else if let Some(pi_s) = other.strip_prefix("goto_pin:") {
                            if let Ok(pi) = pi_s.parse::<usize>() {
                                if let Some(p) = cfg.pins.get(pi).cloned() {
                                    icons.cancel_pending_folder_thumbs();
                                    tabs[active_tab].navigate_with_mapped(Location::Dir(p), cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                    apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                    need_redraw = true;
                                }
                            }
                        } else if let Some(pi_s) = other.strip_prefix("unpin_idx:") {
                            if let Ok(pi) = pi_s.parse::<usize>() {
                                if pi < cfg.pins.len() {
                                    cfg.pins.remove(pi);
                                    cfg.save_pins();
                                    need_redraw = true;
                                }
                            }
                        } else if let Some(pi_s) = other.strip_prefix("move_pin_up:") {
                            if let Ok(pi) = pi_s.parse::<usize>() {
                                if pi > 0 && pi < cfg.pins.len() {
                                    cfg.pins.swap(pi - 1, pi);
                                    cfg.save_pins();
                                    need_redraw = true;
                                }
                            }
                        } else if let Some(pi_s) = other.strip_prefix("move_pin_down:") {
                            if let Ok(pi) = pi_s.parse::<usize>() {
                                if pi + 1 < cfg.pins.len() {
                                    cfg.pins.swap(pi, pi + 1);
                                    cfg.save_pins();
                                    need_redraw = true;
                                }
                            }
                        } else if let Some(p_s) = other.strip_prefix("nav_new_tab:") {
                            tabs.push(ExplorerTab::new(
                                Location::Dir(PathBuf::from(p_s)),
                                cfg.show_hidden,
                                cfg.default_view,
                                SortBy::Name,
                                false,
                                cfg.folders_first,
                            ));
                            need_redraw = true;
                        } else if let Some(p_s) = other.strip_prefix("nav_new_win:") {
                            spawn_new_window(p_s);
                        } else if let Some(p_s) = other.strip_prefix("nav_term:") {
                            open_terminal_in(Path::new(p_s));
                        } else if let Some(p_s) = other.strip_prefix("nav_copy_path:") {
                            clipboard.set_text(&conn, win, format!("\"{p_s}\""));
                            status_notice = Some(("Path copied to clipboard".into(), Instant::now()));
                            need_redraw = true;
                        } else if let Some(p_s) = other.strip_prefix("nav_paste:") {
                            let dest = PathBuf::from(p_s);
                            if dest.is_dir() && !fs_ops::fenced_out(&dest) {
                                if let Some((srcs, is_cut)) = read_paste_files(&clip_files, clip_is_cut, &clipboard, &conn, win) {
                                    let kind = if is_cut { JobKind::Move } else { JobKind::Copy };
                                    if let Some(conflicts) = resolve_copy_move_conflicts(
                                        &conn,
                                        screen_num,
                                        win,
                                        &mut text,
                                        &pal,
                                        scale,
                                        kind,
                                        &srcs,
                                        &dest,
                                        &mut repaint_host,
                                    ) {
                                        let j = fs_ops::start_file_job_with_conflicts(kind, srcs, dest, conflicts);
                                        active_jobs.push(j);
                                        need_redraw = true;
                                    }
                                }
                            }
                        } else if let Some(p_s) = other.strip_prefix("nav_props:") {
                            let ps = vec![PathBuf::from(p_s)];
                            let _ = dialogs_ui::show_properties_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                &mut icons,
                                &pal,
                                scale,
                                PropertiesTarget::Paths(&ps),
                                &local_drives,
                                &net_drives,
                                &mut repaint_host,
                            );
                            need_redraw = true;
                        } else if let Some(kind) = other.strip_prefix("nav_open_special:") {
                            let loc = match kind {
                                "qa" => Location::QuickAccess,
                                "pc" => Location::ThisPc,
                                "recent" => Location::Recent,
                                "net" => Location::Network,
                                "trash" => Location::Trash,
                                _ => Location::ThisPc,
                            };
                            icons.cancel_pending_folder_thumbs();
                            tabs[active_tab].navigate_with_mapped(loc, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                            apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                            window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                            need_redraw = true;
                        } else if let Some(kind) = other.strip_prefix("nav_tab_special:") {
                            let loc = match kind {
                                "qa" => Location::QuickAccess,
                                "pc" => Location::ThisPc,
                                "recent" => Location::Recent,
                                "net" => Location::Network,
                                "trash" => Location::Trash,
                                _ => Location::ThisPc,
                            };
                            let mut nt = ExplorerTab::new(
                                loc,
                                cfg.show_hidden,
                                cfg.default_view,
                                SortBy::Name,
                                false,
                                cfg.folders_first,
                            );
                            if nt.loc == Location::Network {
                                nt.reload_with_mapped(cfg.show_hidden, cfg.folders_first, &cfg.mapped);
                            }
                            tabs.push(nt);
                            need_redraw = true;
                        } else if let Some(kind) = other.strip_prefix("nav_win_special:") {
                            let arg = match kind {
                                "trash" => "trash:",
                                "qa" => "Quick access",
                                "recent" => "--recent",
                                "net" => "--network",
                                _ => "My PC",
                            };
                            spawn_new_window(arg);
                        } else if let Some(di_s) = other.strip_prefix("goto_drv:") {
                            if let Ok(di) = di_s.parse::<usize>() {
                                if let Some(drv) = local_drives.iter().chain(net_drives.iter()).nth(di).cloned() {
                                    if let Some(mp) = drv.mount_point {
                                        icons.cancel_pending_folder_thumbs();
                                        tabs[active_tab].navigate_with_mapped(Location::Dir(mp), cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                        apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                        window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                        need_redraw = true;
                                    }
                                }
                            }
                        } else if let Some(dp) = other.strip_prefix("goto_dir:") {
                            icons.cancel_pending_folder_thumbs();
                            tabs[active_tab].navigate_with_mapped(Location::Dir(PathBuf::from(dp)), cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                            apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                            window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                            need_redraw = true;
                        } else if let Some((arc, inner)) = other.strip_prefix("goto_arc:").and_then(|r| r.split_once('\0')) {
                            icons.cancel_pending_folder_thumbs();
                            let loc = Location::Archive { archive_path: PathBuf::from(arc), inner_dir: inner.to_string() };
                            tabs[active_tab].navigate_with_mapped(loc, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                            window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                            need_redraw = true;
                        } else if let Some(hi_s) = other.strip_prefix("hist:") {
                            if let Ok(hi) = hi_s.parse::<usize>() {
                                let len = tabs[active_tab].back.len();
                                if hi < len {
                                    let loc = tabs[active_tab].back[len - 1 - hi].clone();
                                    icons.cancel_pending_folder_thumbs();
                                    tabs[active_tab].navigate_with_mapped(loc, cfg.show_hidden, cfg.default_view, cfg.folders_first, true, &cfg.mapped);
                                    apply_saved_folder_pref(&mut tabs[active_tab], cfg.folders_first);
                                    window_geom::set_window_title(&conn, win, &tabs[active_tab].loc.title_with_drives(&local_drives, &net_drives));
                                    need_redraw = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        // Never leave stale right-click context targets alive after action dispatch finishes!
        pending_ctx_paths = None;
        pending_drive_ctx = None;

        // Sync Details / Preview Pane & active NTFS banner right before redraw
        if visible && need_redraw {
            need_redraw = false;
            if details_pane_state.visible {
                let inspected_tab = if dual_pane && active_pane == 1 {
                    secondary_tab.as_ref().unwrap_or(&tabs[active_tab])
                } else {
                    &tabs[active_tab]
                };
                let sel_entries = inspected_tab.selected_entries();
                let title = inspected_tab.loc.title_with_drives(&local_drives, &net_drives);
                details_pane_state.sync_selection(
                    &sel_entries,
                    &title,
                    inspected_tab.loc.as_dir().map(|p| p.as_path()),
                    scale,
                );
            }
            let active_ntfs_banner: Option<panels_ui::NtfsBannerInfo> = tabs[active_tab]
                .loc
                .as_dir()
                .and_then(|d| fs_ops::is_ntfs_mount(d))
                .filter(|mp| !ntfs_dismissed.contains(mp))
                .and_then(|mp| ntfs_cache.get(&mp).and_then(|v| v.clone()));
            surf.ensure_size(&conn, cur_w as u32, cur_h as u32);
            let st = RenderState {
                tabs: &tabs,
                active_tab,
                pins: &cfg.pins,
                local_drives: &local_drives,
                net_drives: &net_drives,
                collapsed_groups: &cfg.collapsed_groups,
                nav_visible: cfg.nav_visible,
                nav_width_log: cfg.nav_width,
                nav_scroll,
                col_widths_log: cfg.col_widths,
                native_frame: cfg.native_frame,
                maximized: window_geom::is_maximized(&conn, win),
                active_window,
                frames: &frames,
                hover_id: hover_id.as_deref(),
                open_menu_tab: open_menu_tab.as_deref(),
                selected_drive_key: selected_drive_key.as_deref(),
                cut_paths: &cut_paths,
                show_ext: cfg.show_ext,
                folder_previews: cfg.folder_previews,
                qa_expanded,
                pc_expanded,
                addr_editing,
                addr_edit: &addr_edit,
                search_focused,
                search_select_all,
                search_loading,
                quick_filter_open: tabs[active_tab].quick_filter_open,
                quick_filter: &tabs[active_tab].quick_filter,
                type_ahead_badge: (!type_ahead_buf.is_empty()).then_some(type_ahead_buf.as_str()),
                inline_rename: inline_rename.as_ref(),
                dragging_zoom,
                dragging_nav_scroll,
                dragging_content_scroll,
                rubber_band,
                status_notice: status_notice.as_ref().map(|x| x.0.as_str()),
                show_col_tags: cfg.show_col_tags,
                show_col_rating: cfg.show_col_rating,
                details_pane: Some(&details_pane_state),
                secondary_tab: secondary_tab.as_ref(),
                active_pane,
                ntfs_banner: active_ntfs_banner.as_ref(),
            };
            layout = render::render_explorer(&mut surf, &mut text, &mut icons, &pal, scale, &st);
            nav_scroll = nav_scroll.clamp(0, layout.nav_max_scroll);
            let _ = surf.present(&conn, win, gc, depth);
            if !mapped {
                let _ = conn.map_window(win);
                let _ = surf.present(&conn, win, gc, depth);
                mapped = true;
            }
            let _ = conn.flush();
            // `window_geom::is_maximized` above performs an X11 roundtrip that may have
            // read and buffered incoming X11 events inside x11rb's user-space queue.
            // Immediately loop once before sleeping in `libc::poll` so buffered input has 0ms latency!
            continue;
        }

        // Efficient poll() on X11 + IPC + config inotify + active dir inotify fds (0% idle CPU!)
        let mut pfds = [
            libc::pollfd {
                fd: conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: dir_watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let dir_debounce_pending = dir_watcher
            .as_ref()
            .is_some_and(DirWatcher::has_pending_debounce);
        let archive_loading = tabs.iter().chain(secondary_tab.as_ref()).any(|t| t.archive_loading);
        let timeout_ms = if icons.has_pending_folder_thumbs() || search_loading || archive_loading {
            25
        } else if dir_debounce_pending || !active_jobs.is_empty() || status_notice.is_some() || type_ahead_ts.is_some() {
            50
        } else {
            250
        };
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
    }

    // Save open session tabs on clean shutdown
    if !fs_ops::is_automated_session() {
        if let Some(cfg_dir) = config_path().parent() {
            let specs: Vec<String> = tabs
                .iter()
                .filter_map(|t| tab_session_spec(&t.loc))
                .collect();
            if !specs.is_empty() {
                fs_ops::save_session_tabs(cfg_dir, &specs, active_tab);
            }
        }
    }

    // Save exact outer geometry on clean shutdown
    if visible {
        if let Some(ref store) = geom_store {
            if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, root, win) {
                let maxed = window_geom::is_maximized(&conn, win);
                let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, maxed, scale));
            }
        }
    }

    drag_ghost.hide(&conn);
    xdnd_source.cancel(&conn, win);
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
}

struct FileDragCtx<'a> {
    screen_num: usize,
    root: Window,
    depth: u8,
    cur_w: u32,
    cur_h: u32,
    text: &'a mut TextEngine,
    icons: &'a mut ExplorerIcons,
    pal: &'a ExplorerPalette,
    file_drag: &'a mut Option<PendingFileDrag>,
    drag_ghost: &'a mut FileDragGhost,
    xdnd_source: &'a mut XdndSource,
}

#[allow(clippy::too_many_arguments)]
fn execute_internal_drop(
    mx: i32,
    my: i32,
    ctrl: bool,
    paths: &[PathBuf],
    layout: &LayoutOutput,
    tabs: &[ExplorerTab],
    active_tab: usize,
    cfg: &ExplorerConfig,
    local_drives: &[DriveInfo],
    net_drives: &[DriveInfo],
    active_jobs: &mut Vec<Arc<FileJobHandle>>,
    status_notice: &mut Option<(String, Instant)>,
) {
    if paths.is_empty() {
        return;
    }
    let Some(hit) = layout.hits.iter().rev().find(|r| r.contains(mx, my)) else {
        return;
    };

    if hit.id == "navitem:trash" {
        let valid: Vec<PathBuf> = paths
            .iter()
            .filter(|p| !fs_ops::fenced_out(p))
            .cloned()
            .collect();
        if !valid.is_empty() {
            let count = valid.len();
            let j = fs_ops::start_file_job(JobKind::Trash, valid, fs_ops::trash_root());
            active_jobs.push(j);
            *status_notice = Some((
                if count == 1 {
                    "Moved 1 item to Recycle Bin".into()
                } else {
                    format!("Moved {count} items to Recycle Bin")
                },
                Instant::now(),
            ));
        }
        return;
    }

    let dest: Option<PathBuf> = if let Some(ri_s) = hit.id.strip_prefix("row:") {
        ri_s.parse::<usize>()
            .ok()
            .and_then(|idx| tabs[active_tab].entries.get(idx))
            .filter(|e| e.is_dir && e.archive_member.is_none())
            .map(|e| e.path.clone())
    } else if let Some(pi_s) = hit.id.strip_prefix("navpin:") {
        pi_s.parse::<usize>()
            .ok()
            .and_then(|pi| cfg.pins.get(pi))
            .filter(|p| p.is_dir())
            .cloned()
    } else if let Some(pi_s) = hit.id.strip_prefix("qatile:") {
        pi_s.parse::<usize>()
            .ok()
            .and_then(|pi| cfg.pins.get(pi))
            .filter(|p| p.is_dir())
            .cloned()
    } else if let Some(di_s) = hit.id.strip_prefix("navdrv:") {
        di_s.parse::<usize>()
            .ok()
            .and_then(|di| local_drives.iter().chain(net_drives.iter()).nth(di))
            .filter(|d| !d.locked)
            .and_then(|d| d.mount_point.clone())
    } else if let Some(ci_s) = hit.id.strip_prefix("crumb:") {
        ci_s.parse::<usize>().ok().and_then(|ci| {
            let crumbs = render::build_breadcrumbs(&tabs[active_tab].loc, local_drives, net_drives);
            crumbs.get(ci).and_then(|(_, loc)| loc.as_dir().cloned())
        })
    } else if let Some(ti_s) = hit.id.strip_prefix("ftab:") {
        ti_s.parse::<usize>()
            .ok()
            .and_then(|ti| tabs.get(ti))
            .and_then(|t| t.loc.as_dir().cloned())
    } else {
        None
    };

    let Some(dest_dir) = dest else {
        return;
    };
    if !dest_dir.is_dir() || fs_ops::fenced_out(&dest_dir) {
        return;
    }

    let kind = if ctrl { JobKind::Copy } else { JobKind::Move };
    let valid: Vec<PathBuf> = paths
        .iter()
        .filter(|src| {
            if fs_ops::fenced_out(src) {
                return false;
            }
            if dest_dir == **src || dest_dir.starts_with(src) {
                return false;
            }
            if kind == JobKind::Move && src.parent() == Some(dest_dir.as_path()) {
                return false;
            }
            true
        })
        .cloned()
        .collect();

    if valid.is_empty() {
        return;
    }
    let count = valid.len();
    let dest_name = dest_dir
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| dest_dir.display().to_string());
    let verb = if kind == JobKind::Copy { "Copied" } else { "Moved" };
    let j = fs_ops::start_file_job(kind, valid, dest_dir);
    active_jobs.push(j);
    *status_notice = Some((
        if count == 1 {
            format!("{verb} 1 item to {dest_name}")
        } else {
            format!("{verb} {count} items to {dest_name}")
        },
        Instant::now(),
    ));
}

#[allow(clippy::too_many_arguments)]
fn handle_motion(
    conn: &RustConnection,
    win: Window,
    cursors: &mut CursorManager,
    layout: &LayoutOutput,
    mx: i32,
    my: i32,
    rx: i32,
    ry: i32,
    mstate: u16,
    mtime: u32,
    scale: f32,
    cfg: &mut ExplorerConfig,
    hover_id: &mut Option<String>,
    dragging_splitter: &mut bool,
    dragging_col: &mut Option<(usize, i32, i32)>,
    dragging_zoom: &mut bool,
    dragging_nav_scroll: &mut bool,
    dragging_content_scroll: &mut bool,
    nav_sb_grab: &mut Option<i32>,
    content_sb_grab: &mut Option<i32>,
    pane2_sb_grab: &mut Option<i32>,
    nav_scroll: &mut i32,
    rubber_origin: &mut Option<(i32, i32)>,
    rubber_band: &mut Option<(i32, i32, i32, i32)>,
    drag_ctx: &mut FileDragCtx<'_>,
    tab: &mut ExplorerTab,
    secondary_tab: &mut Option<ExplorerTab>,
    need_redraw: &mut bool,
) {
    let btn1_down = (mstate & 256) != 0;

    if let Some((ci, start_mx, start_w)) = *dragging_col {
        if !btn1_down {
            *dragging_col = None;
            cursors.set(conn, win, CursorKind::Arrow);
            return;
        }
        let delta_log = ((mx - start_mx) as f32 / scale).round() as i32;
        let next_w = (start_w + delta_log).clamp(60, 800);
        if ci < 4 && cfg.col_widths[ci] != next_w {
            cfg.col_widths[ci] = next_w;
            *need_redraw = true;
        }
        cursors.set(conn, win, CursorKind::ResizeEW);
        return;
    }

    if *dragging_splitter {
        if !btn1_down {
            *dragging_splitter = false;
            return;
        }
        let new_log = ((mx as f32) / scale).round() as i32;
        let clamped = new_log.clamp(120, 420);
        if clamped != cfg.nav_width {
            cfg.nav_width = clamped;
            *need_redraw = true;
        }
        cursors.set(conn, win, CursorKind::ResizeEW);
        return;
    }

    if *dragging_zoom {
        if !btn1_down {
            *dragging_zoom = false;
            *need_redraw = true;
            return;
        }
        if tab.loc != Location::ThisPc {
            let (sx, _, sw, _) = layout.slider_rect;
            let next_view = fs_ops::zoom_step_from_x(mx, sx, sw);
            if next_view != tab.view {
                tab.view = next_view;
                *need_redraw = true;
            }
        }
        return;
    }

    if let Some(grab) = *nav_sb_grab {
        if !btn1_down {
            *nav_sb_grab = None;
            *dragging_nav_scroll = false;
            *need_redraw = true;
            return;
        }
        if let Some(sb) = layout.nav_sb {
            let next = sb.drag_scroll(my, grab);
            if next != *nav_scroll {
                *nav_scroll = next;
                *need_redraw = true;
            }
        }
        return;
    }

    if let Some(grab) = *content_sb_grab {
        if !btn1_down {
            *content_sb_grab = None;
            *dragging_content_scroll = false;
            *need_redraw = true;
            return;
        }
        if let Some(sb) = layout.content_sb {
            let next = sb.drag_scroll(my, grab);
            if next != tab.scroll {
                tab.scroll = next;
                *need_redraw = true;
            }
        }
        return;
    }

    if let Some(grab) = *pane2_sb_grab {
        if !btn1_down {
            *pane2_sb_grab = None;
            *dragging_content_scroll = false;
            *need_redraw = true;
            return;
        }
        if let (Some(sb), Some(ref mut tab2)) = (layout.pane2_sb, secondary_tab.as_mut()) {
            let next = sb.drag_scroll(my, grab);
            if next != tab2.scroll {
                tab2.scroll = next;
                *need_redraw = true;
            }
        }
        return;
    }

    if drag_ctx.file_drag.is_some() && !btn1_down {
        *drag_ctx.file_drag = None;
        drag_ctx.drag_ghost.hide(conn);
        drag_ctx.xdnd_source.cancel(conn, win);
        cursors.set(conn, win, CursorKind::Arrow);
        *need_redraw = true;
        return;
    }
    if let Some(ref mut drag) = *drag_ctx.file_drag {
        let thresh = render::sp(6, scale).max(6);
        if !drag.active
            && ((mx - drag.start_mx).abs() >= thresh || (my - drag.start_my).abs() >= thresh)
        {
            drag.active = true;
            let ghost_win = drag_ctx.drag_ghost.show(
                conn,
                drag_ctx.screen_num,
                drag_ctx.depth,
                drag_ctx.text,
                drag_ctx.icons,
                drag_ctx.pal,
                drag,
                rx,
                ry,
                scale,
            );
            let mut ignore = vec![win];
            if let Some(gw) = ghost_win {
                ignore.push(gw);
            }
            drag_ctx
                .xdnd_source
                .begin(conn, win, &drag.paths, ignore, mtime);
            if let Some(gw) = ghost_win {
                drag_ctx.xdnd_source.add_ignore_window(gw);
            }
        }
        if drag.active {
            drag_ctx.drag_ghost.move_to(conn, drag_ctx.screen_num, rx, ry);
            let inside_win = mx >= 0
                && my >= 0
                && mx < drag_ctx.cur_w as i32
                && my < drag_ctx.cur_h as i32;
            let on_self = inside_win
                && drag_ghost::topmost_is_self(
                    conn,
                    drag_ctx.root,
                    win,
                    drag_ctx.drag_ghost.window(),
                    rx,
                    ry,
                );
            if !on_self {
                drag_ctx
                    .xdnd_source
                    .update_motion(conn, drag_ctx.root, win, rx, ry, mtime);
                if hover_id.take().is_some() {
                    *need_redraw = true;
                }
            } else {
                if drag_ctx.xdnd_source.current_target().is_some() {
                    // Pointer returned to Explorer -> send XdndLeave without cancelling drag
                    drag_ctx.xdnd_source.update_motion(
                        conn,
                        drag_ctx.root,
                        win,
                        -32000,
                        -32000,
                        mtime,
                    );
                }
                let nh = layout
                    .hits
                    .iter()
                    .rev()
                    .find(|r| r.contains(mx, my))
                    .and_then(|r| {
                        let ok = r.id == "navitem:trash"
                            || r.id.starts_with("navpin:")
                            || r.id.starts_with("navdrv:")
                            || r.id.starts_with("qatile:")
                            || r.id.starts_with("crumb:")
                            || r.id.starts_with("ftab:")
                            || r.id
                                .strip_prefix("row:")
                                .and_then(|s| s.parse::<usize>().ok())
                                .and_then(|idx| tab.entries.get(idx))
                                .is_some_and(|e| e.is_dir);
                        if ok { Some(r.id.clone()) } else { None }
                    });
                if nh != *hover_id {
                    *hover_id = nh;
                    *need_redraw = true;
                }
            }
            cursors.set(conn, win, CursorKind::Grabbing);
            return;
        }
    }

    if let Some((ox, oy)) = *rubber_origin {
        if btn1_down {
            let x0 = ox.min(mx);
            let y0 = oy.min(my);
            let rw = (mx - ox).abs();
            let rh = (my - oy).abs();
            if rw > 4 || rh > 4 {
                *rubber_band = Some((x0, y0, rw, rh));
                let x1 = x0 + rw;
                let y1 = y0 + rh;
                tab.selected.clear();
                for &(idx, ix, iy, iw, ih) in &layout.item_rects {
                    if ix < x1 && ix + iw > x0 && iy < y1 && iy + ih > y0 {
                        tab.selected.insert(idx);
                    }
                }
                *need_redraw = true;
                return;
            }
        } else {
            *rubber_origin = None;
            *rubber_band = None;
            *need_redraw = true;
        }
    }

    let nh = layout
        .hits
        .iter()
        .rev()
        .find(|r| r.contains(mx, my))
        .map(|r| r.id.clone());
    let on_col_div = nh.as_deref().is_some_and(|s| s.starts_with("col_div:"));

    // Update desktop-themed HiDPI Xcursor based on hover target
    let (sx, sy, sw, sh) = layout.splitter_rect;
    let on_splitter = sw > 0 && mx >= sx - 3 && mx <= sx + sw + 3 && my >= sy && my < sy + sh;
    let (qx, qy, qw, qh) = layout.search_rect;
    let on_search = mx >= qx && mx < qx + qw && my >= qy && my < qy + qh;
    let on_rename = layout.rename_rect.is_some_and(|r| rect_contains(r, mx, my));
    if on_splitter || on_col_div {
        cursors.set(conn, win, CursorKind::ResizeEW);
    } else if on_search || on_rename {
        cursors.set(conn, win, CursorKind::Text);
    } else {
        cursors.set(conn, win, CursorKind::Arrow);
    }

    if nh != *hover_id {
        *hover_id = nh;
        *need_redraw = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::text::FontRole;

    fn collect_labels(items: &[MenuItem], out: &mut Vec<String>) {
        for it in items {
            match it {
                MenuItem::Action { label, .. } => out.push(label.clone()),
                MenuItem::Submenu { label, items: sub, .. } => {
                    out.push(label.clone());
                    collect_labels(sub, out);
                }
                MenuItem::Separator => {}
            }
        }
    }

    fn assert_no_menu_truncation(items: &[MenuItem], text: &mut TextEngine, scale: f32) {
        let geom = context_menu::measure_menu(items, text, scale);
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        for it in items {
            match it {
                MenuItem::Action { label, shortcut, .. } => {
                    let lw = text.measure_width(label, 12.5, scale, FontRole::UiRegular);
                    let sw = shortcut
                        .as_deref()
                        .map(|sc| text.measure_width(sc, 11.0, scale, FontRole::UiRegular) + s(24))
                        .unwrap_or(0);
                    let needed = s(42) + lw + sw + s(22);
                    assert!(
                        needed <= geom.width as i32,
                        "menu item '{label}' (shortcut={shortcut:?}) needs {needed}px > measured {}px at scale {scale}",
                        geom.width
                    );
                }
                MenuItem::Submenu { label, items: sub, .. } => {
                    let lw = text.measure_width(label, 12.5, scale, FontRole::UiRegular);
                    let needed = s(42) + lw + s(34);
                    assert!(
                        needed <= geom.width as i32,
                        "submenu '{label}' needs {needed}px > measured {}px at scale {scale}",
                        geom.width
                    );
                    assert_no_menu_truncation(sub, text, scale);
                }
                MenuItem::Separator => {}
            }
        }
    }

    #[test]
    fn context_menu_stays_inside_the_work_area() {
        let wa = Rect { x: 0, y: 0, width: 1366, height: 728 };
        assert_eq!(place_menu(wa, 300, 700, 260, 400), (300, 328));
        assert_eq!(place_menu(wa, 1300, 100, 260, 400), (1106, 100));
        assert_eq!(place_menu(wa, 300, 200, 260, 400), (300, 200));
        // Taller than the work area: starts at its top.
        assert_eq!(place_menu(wa, 300, 700, 260, 900), (300, 0));
        // Taskbar at the top.
        let top = Rect { x: 0, y: 40, width: 1366, height: 728 };
        assert_eq!(place_menu(top, 10, 5, 260, 400), (10, 40));
    }

    #[test]
    fn folders_have_an_empty_size_cell() {
        let dir = std::env::temp_dir().join(format!("nfua-exp-size-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("empty.txt"), b"").unwrap();
        let (items, _) = fs_ops::list_directory(&dir, false, SortBy::Name, false, true);
        let cell = |n: &str| {
            render::size_cell_text(items.iter().find(|e| e.name == n).expect("entry"))
        };
        assert_eq!(cell("sub"), "");
        assert_eq!(cell("empty.txt"), "0 KB");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_all_context_menus_populated_and_zero_truncation_200pct() {
        let mut text = TextEngine::new(None).expect("TextEngine");
        let cfg = ExplorerConfig {
            show_hidden: false,
            show_ext: true,
            hide_empty_drives: false,
            default_view: ViewMode::Details,
            folders_first: true,
            folder_previews: true,
            nav_visible: true,
            nav_width: 200,
            confirm_trash: true,
            index_search: true,
            search_contents: false,
            search_hidden: false,
            autoscroll: true,
            double_click_up: true,
            open_to: "this_pc".into(),
            open_new_window: false,
            restore_session: false,
            details_pane: false,
            show_col_tags: false,
            show_col_rating: false,
            folder_icons: "classic".into(),
            menu_tools: true,
            resolve_convert_menu: "auto".into(),
            native_frame: false,
            pins: vec![PathBuf::from("/tmp/pin_docs")],
            address_history: Vec::new(),
            letters: HashMap::new(),
            drive_names: HashMap::new(),
            hosts: HashMap::new(),
            mapped: Vec::new(),
            map_history: Vec::new(),
            col_widths: [330, 130, 150, 90],
            collapsed_groups: HashSet::new(),
            menu_custom: menu_order::MenuCustomization::default(),
            trash_limits: HashMap::new(),
        };
        let undo = UndoStack::default();

        // 1. Drive tile menu (fixed + USB removable)
        let drv = DriveInfo {
            key: "uuid-data".into(),
            label: "DataDisk".into(),
            name: "DataDisk (D:)".into(),
            letter: Some("D".into()),
            mount_point: Some(PathBuf::from("/run/media/user/DataDisk")),
            dev: "/dev/sda1".into(),
            fs_type: "ext4".into(),
            kind: "fixed".into(),
            total_bytes: Some(4_000_000_000_000),
            free_bytes: Some(1_500_000_000_000),
            mounted: true,
            network: false,
            encrypted: false,
            locked: false,
            enc_type: String::new(),
            clear_key: false,
            host: String::new(),
            mapped_target: None,
        };
        let dm = build_drive_context_menu(&drv, &cfg, true);
        let mut dlabels = Vec::new();
        collect_labels(&dm, &mut dlabels);
        for req in [
            "Open",
            "Open in new window",
            "Pin to Quick access",
            "Disk Cleanup",
            "Format...",
            "Change drive letter...",
            "Eject",
            "Open in Disk Management",
            "Arrange this menu...",
            "Properties",
        ] {
            assert!(dlabels.iter().any(|l| l == req), "drive menu missing '{req}': {dlabels:?}");
        }
        assert_no_menu_truncation(&dm, &mut text, 2.0);

        let mut usb_drv = drv.clone();
        usb_drv.kind = "usb".into();
        usb_drv.label = "USBStick".into();
        usb_drv.name = "USBStick (E:)".into();
        let um = build_drive_context_menu(&usb_drv, &cfg, true);
        let mut ulabels = Vec::new();
        collect_labels(&um, &mut ulabels);
        for req in [
            "Format...",
            "Clean and Format...",
            "Disk Cleanup",
            "Change drive letter...",
            "Eject",
            "Properties",
        ] {
            assert!(ulabels.iter().any(|l| l == req), "USB drive menu missing '{req}': {ulabels:?}");
        }
        assert_no_menu_truncation(&um, &mut text, 2.0);

        // 2. Folder, File (archive + ISO), and Empty Background menus
        let mut tab = ExplorerTab::new(Location::ThisPc, false, ViewMode::Details, SortBy::Name, false, true);
        tab.loc = Location::Dir(PathBuf::from("/tmp/demo"));
        tab.entries = vec![
            fs_ops::DirEntryItem {
                name: "Projects".into(),
                name_lower: "projects".into(),
                path: PathBuf::from("/tmp/demo/Projects"),
                is_dir: true,
                is_symlink: false,
                is_appimage: false,
                is_archive: false,
                is_video: false,
                is_image: false,
                size: 0,
                mtime: 0,
                kind_label: "File folder".into(),
                icon_name: "folder".into(),
                trash_orig: None,
                trash_info: None,
                archive_member: None,
            },
            fs_ops::DirEntryItem {
                name: "archive.zip".into(),
                name_lower: "archive.zip".into(),
                path: PathBuf::from("/tmp/demo/archive.zip"),
                is_dir: false,
                is_symlink: false,
                is_appimage: false,
                is_archive: true,
                is_video: false,
                is_image: false,
                size: 1024,
                mtime: 0,
                kind_label: "Compressed (zipped) Folder".into(),
                icon_name: "zip_folder".into(),
                trash_orig: None,
                trash_info: None,
                archive_member: None,
            },
            fs_ops::DirEntryItem {
                name: "installer.iso".into(),
                name_lower: "installer.iso".into(),
                path: PathBuf::from("/tmp/demo/installer.iso"),
                is_dir: false,
                is_symlink: false,
                is_appimage: false,
                is_archive: false,
                is_video: false,
                is_image: false,
                size: 2048,
                mtime: 0,
                kind_label: "Disc Image File".into(),
                icon_name: "disc_image".into(),
                trash_orig: None,
                trash_info: None,
                archive_member: None,
            },
        ];
        tab.filtered = vec![0, 1, 2];

        // Empty background
        tab.selected.clear();
        let bgm = build_file_context_menu(&tab, &cfg, true, &undo);
        let mut bglabels = Vec::new();
        collect_labels(&bgm, &mut bglabels);
        for req in [
            "View",
            "Extra large icons",
            "Tiles",
            "Sort by",
            "Ascending",
            "Descending",
            "Refresh",
            "Paste",
            "Paste shortcut",
            "Undo",
            "Open Terminal here",
            "New",
            "Folder",
            "Text Document",
            "Edit this menu",
            "Arrange this menu...",
            "Properties",
        ] {
            assert!(bglabels.iter().any(|l| l == req), "bg menu missing '{req}': {bglabels:?}");
        }
        assert_no_menu_truncation(&bgm, &mut text, 2.0);

        // Folder selected
        tab.selected.clear();
        tab.selected.insert(0);
        let fm = build_file_context_menu(&tab, &cfg, true, &undo);
        let mut flabels = Vec::new();
        collect_labels(&fm, &mut flabels);
        for req in [
            "Open",
            "Open in new window",
            "Open in new tab",
            "Open Terminal here",
            "Pin to Quick access",
            "Give access to / Share",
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
            assert!(flabels.iter().any(|l| l == req), "folder menu missing '{req}': {flabels:?}");
        }
        assert_no_menu_truncation(&fm, &mut text, 2.0);

        // Archive file selected (full 1:1 context menu parity)
        tab.selected.clear();
        tab.selected.insert(1);
        let am = build_file_context_menu(&tab, &cfg, true, &undo);
        let mut alabels = Vec::new();
        collect_labels(&am, &mut alabels);
        for req in [
            "Open",
            "Open with",
            "Choose another app...",
            "Quick Look",
            "Extract All...",
            "Extract here",
            "Extract to \"archive/\"",
            "Actions",
            "Send to",
            "Rating",
            "Clear rating",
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
            assert!(alabels.iter().any(|l| l == req), "archive file menu missing '{req}': {alabels:?}");
        }
        assert_no_menu_truncation(&am, &mut text, 2.0);

        // ISO file selected
        tab.selected.clear();
        tab.selected.insert(2);
        let isom = build_file_context_menu(&tab, &cfg, true, &undo);
        let mut isolabels = Vec::new();
        collect_labels(&isom, &mut isolabels);
        for req in ["Mount", "Write to USB...", "Quick Look", "Duplicate", "Properties"] {
            assert!(isolabels.iter().any(|l| l == req), "ISO menu missing '{req}': {isolabels:?}");
        }
        assert_no_menu_truncation(&isom, &mut text, 2.0);

        // Inside-archive context menu
        let mut arc_tab = ExplorerTab::new(Location::ThisPc, false, ViewMode::Details, SortBy::Name, false, true);
        arc_tab.loc = Location::Archive {
            archive_path: PathBuf::from("/tmp/demo/archive.zip"),
            inner_dir: String::new(),
        };
        arc_tab.entries = vec![fs_ops::DirEntryItem {
            name: "readme.txt".into(),
            name_lower: "readme.txt".into(),
            path: PathBuf::from("/tmp/demo/archive.zip/readme.txt"),
            is_dir: false,
            is_symlink: false,
            is_appimage: false,
            is_archive: false,
            is_video: false,
            is_image: false,
            size: 128,
            mtime: 0,
            kind_label: "Text Document".into(),
            icon_name: "file_txt".into(),
            trash_orig: None,
            trash_info: None,
            archive_member: Some("readme.txt".into()),
        }];
        arc_tab.filtered = vec![0];
        arc_tab.selected.insert(0);
        let in_arc_m = build_file_context_menu(&arc_tab, &cfg, false, &undo);
        let mut in_arc_labels = Vec::new();
        collect_labels(&in_arc_m, &mut in_arc_labels);
        for req in ["Open", "Extract selected...", "Extract all here...", "Copy", "Properties"] {
            assert!(
                in_arc_labels.iter().any(|l| l == req),
                "inside-archive menu missing '{req}': {in_arc_labels:?}"
            );
        }
        assert_no_menu_truncation(&in_arc_m, &mut text, 2.0);

        // Sidebar pin & PC menus
        let spm = build_sidebar_pin_menu(0, Path::new("/tmp/pin_docs"), 1, true);
        assert_no_menu_truncation(&spm, &mut text, 2.0);
        let pcm = build_sidebar_special_menu("pc", &cfg, None);
        assert_no_menu_truncation(&pcm, &mut text, 2.0);
    }

    #[test]
    fn test_archive_browsing_zip_and_targz_and_zipslip_guard() {
        let root = PathBuf::from(format!("/tmp/nfua-explorer-test-arcbrowse-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src = root.join("src");
        fs::create_dir_all(src.join("docs/nested")).unwrap();
        fs::write(src.join("hello.txt"), b"root hello").unwrap();
        fs::write(src.join("docs/guide.md"), b"# guide").unwrap();
        fs::write(src.join("docs/nested/deep.txt"), b"deep secret").unwrap();

        let zip_path = root.join("sample.zip");
        let st_zip = Command::new("zip")
            .args(["-q", "-r"])
            .arg(&zip_path)
            .args(["hello.txt", "docs"])
            .current_dir(&src)
            .status()
            .expect("zip command");
        assert!(st_zip.success(), "creating test zip failed");

        let tgz_path = root.join("sample.tar.gz");
        let st_tgz = Command::new("tar")
            .args(["-czf"])
            .arg(&tgz_path)
            .args(["hello.txt", "docs"])
            .current_dir(&src)
            .status()
            .expect("tar command");
        assert!(st_tgz.success(), "creating test tar.gz failed");

        for arc in [&zip_path, &tgz_path] {
            assert!(archive_fs::is_browsable_archive(arc));
            let mut tab = ExplorerTab::new(
                Location::Dir(root.clone()),
                false,
                ViewMode::Details,
                SortBy::Name,
                false,
                true,
            );
            // Enter archive root (double-click / Enter on archive file)
            tab.navigate(
                Location::Archive {
                    archive_path: arc.clone(),
                    inner_dir: String::new(),
                },
                false,
                ViewMode::Details,
                true,
                true,
            );
            let names: Vec<String> = tab.entries.iter().map(|e| e.name.clone()).collect();
            assert!(names.contains(&"docs".to_string()), "missing inner dir 'docs' in {names:?}");
            assert!(names.contains(&"hello.txt".to_string()), "missing 'hello.txt' in {names:?}");

            // Descend into subfolder `docs`
            tab.navigate(
                Location::Archive {
                    archive_path: arc.clone(),
                    inner_dir: "docs".into(),
                },
                false,
                ViewMode::Details,
                true,
                true,
            );
            let sub_names: Vec<String> = tab.entries.iter().map(|e| e.name.clone()).collect();
            assert!(sub_names.contains(&"guide.md".to_string()), "missing 'guide.md' in {sub_names:?}");
            assert!(sub_names.contains(&"nested".to_string()), "missing 'nested' in {sub_names:?}");

            // Verify breadcrumbs show `... > sample.zip > docs`
            let crumbs = render::build_breadcrumbs(&tab.loc, &[], &[]);
            let crumb_labels: Vec<&str> = crumbs.iter().map(|(l, _)| l.as_str()).collect();
            let arc_fname = arc.file_name().unwrap().to_str().unwrap();
            assert!(crumb_labels.contains(&arc_fname), "breadcrumbs missing archive name: {crumb_labels:?}");
            assert_eq!(crumb_labels.last().copied(), Some("docs"));

            // Up from `docs` -> archive root (with `docs` selected)
            let (up1, sel1) = resolve_up_for_location(&tab.loc, &[], &[]);
            assert_eq!(
                up1,
                Some(Location::Archive {
                    archive_path: arc.clone(),
                    inner_dir: String::new(),
                })
            );
            assert_eq!(sel1, Some(arc.join("docs")));

            // Up from archive root -> containing folder (with archive selected)
            let (up2, sel2) = resolve_up_for_location(up1.as_ref().unwrap(), &[], &[]);
            assert_eq!(up2, Some(Location::Dir(root.clone())));
            assert_eq!(sel2, Some(arc.clone()));

            // Safe extraction of nested member works
            let ext_dest = root.join(format!("ext_{arc_fname}"));
            let job = FileJobHandle::new(JobKind::Extract, &[], &ext_dest);
            let extract = |m: &str| archive_fs::extract_members(arc, &[m.to_string()], &ext_dest, false, &job);
            let extracted = extract("docs/nested/deep.txt").unwrap().top;
            assert_eq!(fs::read_to_string(&extracted[0]).unwrap(), "deep secret");

            // Zip-slip / path traversal attempts MUST be blocked!
            for bad in [
                "../evil.txt",
                "docs/../../evil.txt",
                "/etc/passwd",
                "C:\\evil.txt",
                "bad\0name.txt",
            ] {
                assert!(
                    extract(bad).is_err(),
                    "zip-slip guard failed to block '{bad}'"
                );
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_archive_history_search_sort_status_and_read_only_guard() {
        let root = PathBuf::from(format!("/tmp/nfua-explorer-test-arcui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src/docs/nested")).unwrap();
        fs::write(root.join("src/small.txt"), b"12345").unwrap();
        fs::write(root.join("src/large.txt"), vec![b'x'; 5000]).unwrap();
        fs::write(root.join("src/docs/nested/small deep.txt"), b"1").unwrap();
        let zip = |cwd: &str, out: &str, what: &[&str]| {
            let st = Command::new("zip").args(["-q", "-r", out]).args(what).current_dir(root.join(cwd)).status();
            assert!(st.unwrap().success());
        };
        zip("src", "../inner.zip", &["docs"]);
        fs::rename(root.join("inner.zip"), root.join("src/inner.zip")).unwrap();
        zip("src", "../bundle.zip", &["."]);
        let arc = root.join("bundle.zip");
        let cfg = ExplorerConfig::load();
        let at = |inner: &str| Location::Archive { archive_path: arc.clone(), inner_dir: inner.into() };
        let names = |t: &ExplorerTab| -> Vec<String> { t.filtered.iter().map(|&i| t.entries[i].name.clone()).collect() };
        let row = |t: &ExplorerTab, n: &str| t.entries.iter().position(|e| e.name == n).unwrap();

        // A typed address leads into the archive, and to a file in it
        let typed = format!("{}/docs", arc.display());
        assert_eq!(parse_target_with_drives(&typed, false, &[], &[]), (at("docs"), None));
        assert_eq!(at("docs").address_text(), typed);
        assert_eq!(tab_session_spec(&at("docs")), Some(typed));
        let file = arc.join("docs/nested/small deep.txt");
        assert_eq!(
            parse_target_with_drives(&file.display().to_string(), false, &[], &[]),
            (at("docs/nested"), Some(file))
        );
        // "Show in folder" still selects the archive itself
        let spec = arc.display().to_string();
        assert_eq!(parse_target_with_drives(&spec, true, &[], &[]), (Location::Dir(root.clone()), Some(arc.clone())));

        // Back and forward through folders inside and outside
        let mut tab = ExplorerTab::new(Location::Dir(root.clone()), false, ViewMode::Details, SortBy::Name, false, true);
        tab.navigate(at(""), false, ViewMode::Details, true, true);
        assert_eq!(names(&tab), ["docs", "inner.zip", "large.txt", "small.txt"]);
        let docs = tab.loc.folder_of_entry(&tab.entries[0]);
        assert_eq!(docs, at("docs"));
        tab.navigate(docs, false, ViewMode::Details, true, true);
        assert_eq!(tab.back, [Location::Dir(root.clone()), at("")]);
        let prev = tab.back.pop().unwrap();
        tab.navigate(prev, false, ViewMode::Details, true, false);

        // Sorting keeps the selection; the status bar shows the size and the time
        let small = row(&tab, "small.txt");
        tab.selected.insert(small);
        tab.sort = SortBy::Size;
        tab.sort_desc = true;
        tab.sort_preserving_selection(true);
        assert_eq!(names(&tab)[0], "docs");
        assert!(row(&tab, "large.txt") < row(&tab, "small.txt"));
        assert_eq!(selected_members(&tab), ["small.txt"]);
        let segs = status_info::segments(tab.filtered.len(), &tab.selected_entries(), None, Some(None));
        assert_eq!(segs[..2], ["4 items", "1 item selected  5 bytes"].map(String::from));
        assert_eq!(segs.last().unwrap(), &fs_ops::fmt_mtime(tab.selected_entries()[0].mtime));
        tab.sort = SortBy::Name;
        tab.sort_desc = false;

        // Folders open in place
        let d = row(&tab, "docs");
        assert!(tab.expand_dir(d, false, true));
        assert_eq!((tab.entries[d + 1].name.as_str(), tab.entry_depth(d + 1)), ("nested", 1));
        tab.reload(false, true);
        assert_eq!(names(&tab).len(), 5, "still open after a reload");
        assert!(tab.collapse_dir(row(&tab, "docs")));
        assert_eq!(names(&tab).len(), 4);

        // Typing filters this folder, Enter looks through all of them, clearing returns
        tab.filter = "small".into();
        apply_tab_search(&mut tab, false, &cfg, &[], &[]);
        assert_eq!(names(&tab), ["small.txt"]);
        apply_tab_search(&mut tab, true, &cfg, &[], &[]);
        assert_eq!(names(&tab), ["small deep.txt", "small.txt"]);
        tab.reload(false, true);
        assert_eq!(names(&tab).len(), 2, "a reload keeps the results");
        tab.filter = "nothing like this".into();
        apply_tab_search(&mut tab, false, &cfg, &[], &[]);
        assert_eq!(tab.empty_message(false), "No items match your search.");
        tab.filter.clear();
        apply_tab_search(&mut tab, false, &cfg, &[], &[]);
        assert_eq!(names(&tab).len(), 4);
        assert_eq!(tab.loc, at(""));

        // An archive inside the archive: Up and the breadcrumbs lead back out
        let job = FileJobHandle::new(JobKind::Extract, &[], &root);
        let inner = archive_fs::extract_for_preview(&arc, "inner.zip", &job).unwrap();
        archive_fs::register_nested(&inner, &arc, "inner.zip");
        let in_inner = Location::Archive { archive_path: inner.clone(), inner_dir: "docs".into() };
        let crumbs: Vec<String> = render::build_breadcrumbs(&in_inner, &[], &[]).into_iter().map(|c| c.0).collect();
        assert_eq!(crumbs[crumbs.len() - 3..], ["bundle.zip", "inner.zip", "docs"].map(String::from));
        let top = Location::Archive { archive_path: inner, inner_dir: String::new() };
        assert_eq!(resolve_up_for_location(&top, &[], &[]), (Some(at("")), Some(arc.join("inner.zip"))));
        assert_eq!(tab_session_spec(&in_inner), Some(arc.display().to_string()));

        // Nothing that writes reaches an archive, and Ctrl+C never offers paths that do not exist
        for id in ["cut", "trash", "perm_delete", "rename", "paste", "new_folder", "duplicate", "dual_move", "zip_sel"] {
            assert_eq!(archive_action(id), ArchiveAction::ReadOnly, "{id}");
        }
        assert_eq!(archive_action("copy"), ArchiveAction::Instead("arc_copy"));
        for id in ["open", "nav_up", "props", "select_all", "sort:size", "refresh", "arc_extract_sel"] {
            assert_eq!(archive_action(id), ArchiveAction::AsIs, "{id}");
        }
        for m in build_menubar_items("Home", &tab, &cfg, true, &UndoStack::default(), 1) {
            if let MenuItem::Action { id, enabled, .. } = &m {
                if ["trash", "perm_delete", "cut", "rename", "paste", "new_folder"].contains(&id.as_str()) {
                    assert!(!enabled, "{id} is offered in an archive");
                }
            }
        }
        assert!(archive_open_refusal("Tool.AppImage").is_some() && archive_open_refusal("evil.desktop").is_some());
        assert_eq!(archive_open_refusal("photo.png"), None);

        // Errors are shown instead of an empty folder
        fs::write(root.join("broken.zip"), b"not a zip").unwrap();
        let bad = Location::Archive { archive_path: root.join("broken.zip"), inner_dir: String::new() };
        tab.navigate(bad, false, ViewMode::Details, true, true);
        assert!(tab.empty_message(false).contains("damaged"), "{}", tab.empty_message(false));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_duplicate_file_and_rating_on_disk() {
        let dir = PathBuf::from(format!("/tmp/nfua-explorer-test-dup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let orig = dir.join("notes.txt");
        fs::write(&orig, b"important text").unwrap();
        let duplicate = || {
            let j = fs_ops::start_file_job(JobKind::Duplicate, vec![orig.clone()], PathBuf::new());
            let t0 = Instant::now();
            while j.active.load(Ordering::SeqCst) {
                assert!(t0.elapsed() < Duration::from_secs(10), "duplicate job hangs");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(j.errors.lock().unwrap().is_empty());
            let created = j.created.lock().unwrap().clone();
            assert_eq!(created.len(), 1);
            created[0].clone()
        };
        let dup1 = duplicate();
        assert_eq!(dup1.file_name().unwrap(), "notes (copy).txt");
        assert_eq!(fs::read_to_string(&dup1).unwrap(), "important text");

        let dup2 = duplicate();
        assert_eq!(dup2.file_name().unwrap(), "notes (copy 2).txt");
        assert_eq!(fs::read_to_string(&dup2).unwrap(), "important text");

        // Rating roundtrip
        fs_ops::set_rating(&orig, 4).unwrap();
        assert_eq!(fs_ops::get_rating(&orig), 4);
        fs_ops::set_rating(&orig, 0).unwrap();
        assert_eq!(fs_ops::get_rating(&orig), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_properties_folder_inside_drive_vs_drive_root() {
        let data_drv = DriveInfo {
            key: "uuid-datadrv".into(),
            label: "DataDrive".into(),
            name: "DataDrive (D:)".into(),
            letter: Some("D".into()),
            mount_point: Some(PathBuf::from("/mnt/DataDrive")),
            dev: "/dev/sdb1".into(),
            fs_type: "ext4".into(),
            kind: "fixed".into(),
            total_bytes: Some(2_000_000_000_000),
            free_bytes: Some(900_000_000_000),
            mounted: true,
            network: false,
            encrypted: false,
            locked: false,
            enc_type: String::new(),
            clear_key: false,
            host: String::new(),
            mapped_target: None,
        };
        let local = vec![data_drv.clone()];
        let folder = PathBuf::from("/mnt/DataDrive/Screenshots");
        let drive_root = PathBuf::from("/mnt/DataDrive");

        // 1. Right-clicking Screenshots inside DataDrive (D:) -> Folder Properties (Paths), NOT Drive Properties!
        let r1 = resolve_properties_target(
            &Location::Dir(drive_root.clone()),
            &[folder.clone()],
            Some(&[folder.clone()]),
            None,
            &local,
            &[],
        );
        assert_eq!(r1, ResolvedPropsTarget::Paths(vec![folder.clone()]));

        // 2. Empty-space background Properties inside /mnt/DataDrive/Screenshots -> Folder Properties!
        let r2 = resolve_properties_target(
            &Location::Dir(folder.clone()),
            &[],
            None,
            None,
            &local,
            &[],
        );
        assert_eq!(r2, ResolvedPropsTarget::Paths(vec![folder.clone()]));

        // 3. Empty-space background Properties literally AT /mnt/DataDrive -> Drive Properties!
        let r3 = resolve_properties_target(
            &Location::Dir(drive_root.clone()),
            &[],
            None,
            None,
            &local,
            &[],
        );
        assert_eq!(r3, ResolvedPropsTarget::Drive(data_drv.clone()));

        // 4. Drive tile on This PC -> Drive Properties!
        let r4 = resolve_properties_target(
            &Location::ThisPc,
            &[],
            None,
            Some("uuid-datadrv"),
            &local,
            &[],
        );
        assert_eq!(r4, ResolvedPropsTarget::Drive(data_drv));
    }

    #[test]
    fn test_menu_arranger_persistence_reorder_and_hide() {
        let dir = PathBuf::from(format!("/tmp/nfua-explorer-test-menuorder-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("config.json");

        let mut custom = menu_order::MenuCustomization::default();
        custom.set_surface(
            "items",
            vec![
                "Properties".into(),
                "Duplicate".into(),
                "---".into(),
                "Open".into(),
                "Copy".into(),
            ],
            vec!["Create shortcut".into(), "Edit this menu".into()],
        );
        custom.save_to(&cfg_file).unwrap();
        assert!(dir.join("menu_order.json").is_file());

        let reloaded = menu_order::MenuCustomization::load_from(&cfg_file);
        let cfg = ExplorerConfig {
            show_hidden: false,
            show_ext: true,
            hide_empty_drives: false,
            default_view: ViewMode::Details,
            folders_first: true,
            folder_previews: true,
            nav_visible: true,
            nav_width: 200,
            confirm_trash: true,
            index_search: true,
            search_contents: false,
            search_hidden: false,
            autoscroll: true,
            double_click_up: true,
            open_to: "this_pc".into(),
            open_new_window: false,
            restore_session: false,
            details_pane: false,
            show_col_tags: false,
            show_col_rating: false,
            folder_icons: "classic".into(),
            menu_tools: true,
            resolve_convert_menu: "auto".into(),
            native_frame: false,
            pins: vec![],
            address_history: Vec::new(),
            letters: HashMap::new(),
            drive_names: HashMap::new(),
            hosts: HashMap::new(),
            mapped: Vec::new(),
            map_history: Vec::new(),
            col_widths: [330, 130, 150, 90],
            collapsed_groups: HashSet::new(),
            menu_custom: reloaded,
            trash_limits: HashMap::new(),
        };
        let mut tab = ExplorerTab::new(Location::ThisPc, false, ViewMode::Details, SortBy::Name, false, true);
        tab.loc = Location::Dir(dir.clone());
        tab.entries = vec![fs_ops::DirEntryItem {
            name: "doc.txt".into(),
            name_lower: "doc.txt".into(),
            path: dir.join("doc.txt"),
            is_dir: false,
            is_symlink: false,
            is_appimage: false,
            is_archive: false,
            is_video: false,
            is_image: false,
            size: 10,
            mtime: 0,
            kind_label: "Text Document".into(),
            icon_name: "file_txt".into(),
            trash_orig: None,
            trash_info: None,
            archive_member: None,
        }];
        tab.filtered = vec![0];
        tab.selected.insert(0);

        let arranged = build_file_context_menu_with_drives(&tab, &cfg, false, &UndoStack::default(), &[], false);
        let top_labels: Vec<String> = arranged
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => Some(label.clone()),
                MenuItem::Separator => None,
            })
            .collect();
        // Verify reordered items appear in exact custom order and hidden items are filtered out
        let p_props = top_labels.iter().position(|l| l == "Properties").unwrap();
        let p_dup = top_labels.iter().position(|l| l == "Duplicate").unwrap();
        let p_open = top_labels.iter().position(|l| l == "Open").unwrap();
        let p_copy = top_labels.iter().position(|l| l == "Copy").unwrap();
        assert!(p_props < p_dup && p_dup < p_open && p_open < p_copy, "order mismatch: {top_labels:?}");
        assert!(!top_labels.iter().any(|l| l == "Create shortcut"), "hidden item leaked: {top_labels:?}");
        assert!(!top_labels.iter().any(|l| l == "Edit this menu"), "hidden tool leaked: {top_labels:?}");

        // Shift+right-click (show_tools = true) MUST reveal "Edit this menu"
        let with_tools = build_file_context_menu_with_drives(&tab, &cfg, false, &UndoStack::default(), &[], true);
        let tool_labels: Vec<String> = with_tools
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => Some(label.clone()),
                MenuItem::Separator => None,
            })
            .collect();
        assert!(tool_labels.iter().any(|l| l == "Edit this menu"), "Shift+right-click failed to show menu tool");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_this_pc_and_mapped_drive_menus_1_to_1() {
        let mut text = TextEngine::new(None).expect("TextEngine");
        let mut cfg = ExplorerConfig {
            show_hidden: false,
            show_ext: true,
            hide_empty_drives: false,
            default_view: ViewMode::Details,
            folders_first: true,
            folder_previews: true,
            nav_visible: true,
            nav_width: 200,
            confirm_trash: true,
            index_search: true,
            search_contents: false,
            search_hidden: false,
            autoscroll: true,
            double_click_up: true,
            open_to: "this_pc".into(),
            open_new_window: false,
            restore_session: false,
            details_pane: false,
            show_col_tags: false,
            show_col_rating: false,
            folder_icons: "classic".into(),
            menu_tools: true,
            resolve_convert_menu: "auto".into(),
            native_frame: false,
            pins: vec![],
            address_history: Vec::new(),
            letters: HashMap::new(),
            drive_names: HashMap::new(),
            hosts: HashMap::new(),
            mapped: Vec::new(),
            map_history: Vec::new(),
            col_widths: [330, 130, 150, 90],
            collapsed_groups: HashSet::new(),
            menu_custom: menu_order::MenuCustomization::default(),
            trash_limits: HashMap::new(),
        };
        let undo = UndoStack::default();
        let pc_tab = ExplorerTab::new(Location::ThisPc, false, ViewMode::ThisPc, SortBy::Name, false, true);

        let find_action = |items: &[MenuItem], want: &str| -> Option<bool> {
            items.iter().find_map(|it| match it {
                MenuItem::Action { label, enabled, .. } if label == want => Some(*enabled),
                _ => None,
            })
        };

        // 1. Empty mapped drives -> Disconnect network drive... MUST be disabled everywhere
        let bg_empty = build_this_pc_bg_menu(&cfg);
        assert_eq!(find_action(&bg_empty, "Refresh"), Some(true));
        assert_eq!(find_action(&bg_empty, "Map network drive..."), Some(true));
        assert_eq!(find_action(&bg_empty, "Disconnect network drive..."), Some(false));
        assert_eq!(find_action(&bg_empty, "Open Settings"), Some(true));
        assert_eq!(find_action(&bg_empty, "Properties"), Some(true));
        assert_no_menu_truncation(&bg_empty, &mut text, 2.0);

        let nav_pc_empty = build_sidebar_special_menu("pc", &cfg, None);
        assert_eq!(find_action(&nav_pc_empty, "Refresh"), Some(true));
        assert_eq!(find_action(&nav_pc_empty, "Map network drive..."), Some(true));
        assert_eq!(find_action(&nav_pc_empty, "Disconnect network drive..."), Some(false));
        assert_eq!(find_action(&nav_pc_empty, "Open Settings"), Some(true));
        assert_eq!(find_action(&nav_pc_empty, "Properties"), Some(true));
        assert_no_menu_truncation(&nav_pc_empty, &mut text, 2.0);

        let comp_empty = build_menubar_items("Computer", &pc_tab, &cfg, false, &undo, 1);
        assert_eq!(find_action(&comp_empty, "Map network drive..."), Some(true));
        assert_eq!(find_action(&comp_empty, "Disconnect network drive..."), Some(false));

        // 2. With >= 1 mapped drive -> Disconnect network drive... MUST be enabled
        cfg.mapped.push(netmap::MappedEntry {
            target: r"\\nas01\Media".into(),
            reconnect: true,
        });
        let bg_mapped = build_this_pc_bg_menu(&cfg);
        assert_eq!(find_action(&bg_mapped, "Disconnect network drive..."), Some(true));
        let nav_pc_mapped = build_sidebar_special_menu("pc", &cfg, None);
        assert_eq!(find_action(&nav_pc_mapped, "Disconnect network drive..."), Some(true));
        let comp_mapped = build_menubar_items("Computer", &pc_tab, &cfg, false, &undo, 1);
        assert_eq!(find_action(&comp_mapped, "Disconnect network drive..."), Some(true));

        // 3. Mapped network drive tile context menu MUST contain "Disconnect"
        let mapped_drv = DriveInfo {
            key: "//nas01/Media".into(),
            label: "Media".into(),
            name: r"Media (\\nas01) (Z:)".into(),
            letter: Some("Z".into()),
            mount_point: Some(PathBuf::from("/run/user/1000/gvfs/smb-share:server=nas01,share=media")),
            dev: "//nas01/Media".into(),
            fs_type: "SMB".into(),
            kind: "net".into(),
            total_bytes: Some(8_000_000_000_000),
            free_bytes: Some(2_000_000_000_000),
            mounted: true,
            network: true,
            encrypted: false,
            locked: false,
            enc_type: String::new(),
            clear_key: false,
            host: "nas01".into(),
            mapped_target: Some(r"\\nas01\Media".into()),
        };
        let mapped_menu = build_drive_context_menu(&mapped_drv, &cfg, true);
        assert_eq!(find_action(&mapped_menu, "Disconnect"), Some(true));
        assert_eq!(find_action(&mapped_menu, "Change drive letter..."), Some(true));
        assert_eq!(find_action(&mapped_menu, "Eject"), None);
        assert_eq!(find_action(&mapped_menu, "Format..."), None);
        assert_no_menu_truncation(&mapped_menu, &mut text, 2.0);
    }

    #[test]
    fn test_icon_label_two_line_wrapping() {
        let mut text = TextEngine::new(None).expect("TextEngine");
        let max_w = 110; // ~118 lpx cell - 8 lpx padding at 1x
        let short = render::wrap_icon_label("Backup", max_w, |s| {
            text.measure_width(s, 12.0, 1.0, FontRole::UiRegular)
        });
        assert_eq!(short, vec!["Backup"]);

        let snip = render::wrap_icon_label("Snip_20261107_231430_2.png", max_w, |s| {
            text.measure_width(s, 12.0, 1.0, FontRole::UiRegular)
        });
        assert_eq!(snip.len(), 2, "long filename must wrap onto 2 lines: {snip:?}");
        assert!(!snip[0].ends_with("..."), "line 1 must never truncate with ellipsis: {snip:?}");
        assert_eq!(format!("{}{}", snip[0], snip[1]), "Snip_20261107_231430_2.png");

        let huge = render::wrap_icon_label(
            "VeryLongDocumentNameThatExceedsTwoFullCenteredLinesEasily_2026.pdf",
            max_w,
            |s| text.measure_width(s, 12.0, 1.0, FontRole::UiRegular),
        );
        assert_eq!(huge.len(), 2);
        assert!(!huge[0].ends_with("..."));
        assert!(huge[1].ends_with("..."), "ellipsis only on end of line 2: {huge:?}");
        assert!(text.measure_width(&huge[1], 12.0, 1.0, FontRole::UiRegular) <= max_w);
    }

    #[test]
    fn test_inline_rename_editor_and_slow_click_timing() {
        // 1. Slow-click timing contract
        assert!(!should_trigger_slow_click_rename(false, false, Some(600)));
        assert!(!should_trigger_slow_click_rename(true, true, Some(200)));
        assert!(!should_trigger_slow_click_rename(true, false, Some(435)));
        assert!(should_trigger_slow_click_rename(true, false, Some(450)));
        assert!(should_trigger_slow_click_rename(true, false, Some(900)));
        assert!(should_trigger_slow_click_rename(true, false, None));

        // 2. Initial selection: stem-only for files vs full-name for folders
        let f_ren = InlineRename::start(0, "report.pdf", false);
        assert_eq!(f_ren.selected_text(), "report");
        let dot_ren = InlineRename::start(0, ".bashrc", false);
        assert_eq!(dot_ren.selected_text(), ".bashrc");
        let mut d_ren = InlineRename::start(0, "My Folder.v2", true);
        assert_eq!(d_ren.selected_text(), "My Folder.v2");

        // 3. Typing replaces selection + UTF-8 / Ukrainian Cyrillic + navigation + editing
        assert_eq!(keysym_to_char(0x06a4), Some('є'));
        assert_eq!(keysym_to_char(0x06a6), Some('і'));
        assert_eq!(keysym_to_char(0x06a7), Some('ї'));
        assert_eq!(keysym_to_char(0x06ad), Some('ґ'));
        assert!(d_ren.insert_char('П'));
        assert_eq!(d_ren.text, "П");
        assert!(d_ren.insert_str("апка 1"));
        assert_eq!(d_ren.text, "Папка 1");
        assert!(d_ren.backspace());
        assert_eq!(d_ren.text, "Папка ");
        d_ren.move_home(false);
        assert!(d_ren.delete_forward());
        assert_eq!(d_ren.text, "апка ");
        d_ren.select_all();
        assert_eq!(d_ren.selected_text(), "апка ");
        assert!(d_ren.insert_str("НоваПапка"));
        assert_eq!(d_ren.text, "НоваПапка");
        assert!(!d_ren.insert_char('/'));

        // 4. Real commit_inline_rename + UndoStack roundtrip on temp dir
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-rename-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("OldFolder")).unwrap();
        let cfg = ExplorerConfig {
            show_hidden: false,
            show_ext: true,
            hide_empty_drives: false,
            default_view: ViewMode::Details,
            folders_first: true,
            folder_previews: true,
            nav_visible: true,
            nav_width: 200,
            confirm_trash: true,
            index_search: true,
            search_contents: false,
            search_hidden: false,
            autoscroll: true,
            double_click_up: true,
            open_to: "this_pc".into(),
            open_new_window: false,
            restore_session: false,
            details_pane: false,
            show_col_tags: false,
            show_col_rating: false,
            folder_icons: "classic".into(),
            menu_tools: true,
            resolve_convert_menu: "auto".into(),
            native_frame: false,
            pins: vec![],
            address_history: Vec::new(),
            letters: HashMap::new(),
            drive_names: HashMap::new(),
            hosts: HashMap::new(),
            mapped: Vec::new(),
            map_history: Vec::new(),
            col_widths: [330, 130, 150, 90],
            collapsed_groups: HashSet::new(),
            menu_custom: menu_order::MenuCustomization::default(),
            trash_limits: HashMap::new(),
        };
        let mut tab = ExplorerTab::new(
            Location::Dir(dir.clone()),
            false,
            ViewMode::LargeIcons,
            SortBy::Name,
            false,
            true,
        );
        let idx = tab.entries.iter().position(|e| e.name == "OldFolder").unwrap();
        let mut ren = Some(InlineRename::start(idx, "OldFolder", true));
        ren.as_mut().unwrap().insert_str("RenamedFolder");
        let mut undo = UndoStack::default();
        let mut notice = None;
        assert!(commit_inline_rename(&mut ren, &mut tab, &cfg, &mut undo, &mut notice));
        assert!(ren.is_none());
        assert!(dir.join("RenamedFolder").is_dir());
        assert!(!dir.join("OldFolder").exists());
        undo.undo().unwrap();
        assert!(dir.join("OldFolder").is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    struct PrivateXvfb {
        child: std::process::Child,
        display: String,
    }

    impl PrivateXvfb {
        fn start() -> Option<Self> {
            use std::sync::Mutex;
            static LOCK: Mutex<u16> = Mutex::new(185);
            let mut next = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            for _ in 0..14 {
                let num = *next;
                *next = if num >= 198 { 185 } else { num + 1 };
                let sock = PathBuf::from(format!("/tmp/.X11-unix/X{num}"));
                let lock = PathBuf::from(format!("/tmp/.X{num}-lock"));
                if sock.exists() || lock.exists() {
                    // Check if lock PID is dead; never touch a live display!
                    let alive = fs::read_to_string(&lock)
                        .ok()
                        .and_then(|s| s.trim().parse::<i32>().ok())
                        .is_some_and(|pid| pid > 0 && unsafe { libc::kill(pid, 0) } == 0);
                    if alive {
                        continue;
                    }
                    let _ = fs::remove_file(&sock);
                    let _ = fs::remove_file(&lock);
                }
                let disp = format!(":{num}");
                let child = Command::new("Xvfb")
                    .args([&disp, "-screen", "0", "1280x900x24", "-nolisten", "tcp"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .ok()?;
                for _ in 0..80 {
                    if sock.exists() && RustConnection::connect(Some(&disp)).is_ok() {
                        return Some(Self { child, display: disp });
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                let mut c = child;
                unsafe {
                    libc::kill(c.id() as libc::pid_t, libc::SIGTERM);
                }
                let _ = c.wait();
            }
            None
        }
    }

    impl Drop for PrivateXvfb {
        fn drop(&mut self) {
            let pid = self.child.id() as libc::pid_t;
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            for _ in 0..40 {
                if let Ok(Some(_)) = self.child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn test_sidebar_scroll_and_properties_dialog_clicks_on_xvfb() {
        let Some(xvfb) = PrivateXvfb::start() else {
            return; // Xvfb unavailable in minimal environment
        };
        let (conn, screen_num) = RustConnection::connect(Some(&xvfb.display)).expect("connect Xvfb");
        let mut text = TextEngine::new(None).expect("TextEngine");
        let mut icons = ExplorerIcons::new("classic");
        let pal = ExplorerPalette::for_mode(false, "#0078d7");
        let frames = theme_pal::FramesSettings::default();

        // 1. Verify sidebar scroll reaches Network, Recycle Bin, and all Network Locations
        let tmp_dir = PathBuf::from(format!("/tmp/nfua-rust-lab-xvfb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();
        let mut pins = Vec::new();
        for i in 0..12 {
            let p = tmp_dir.join(format!("pin_{i}"));
            fs::create_dir_all(&p).unwrap();
            pins.push(p);
        }
        let mk_drv = |k: &str, nm: &str, net: bool| DriveInfo {
            key: k.into(),
            label: nm.into(),
            name: nm.into(),
            letter: Some("D".into()),
            mount_point: Some(tmp_dir.clone()),
            dev: k.into(),
            fs_type: "ext4".into(),
            kind: if net { "net".into() } else { "fixed".into() },
            total_bytes: Some(1_000_000_000),
            free_bytes: Some(500_000_000),
            mounted: true,
            network: net,
            encrypted: false,
            locked: false,
            enc_type: String::new(),
            clear_key: false,
            host: if net { "DESKTOP".into() } else { String::new() },
            mapped_target: None,
        };
        let local_drives = vec![
            mk_drv("/", "Disk (C:)", false),
            mk_drv("u1", "Dawn7 (D:)", false),
            mk_drv("u2", "Optane (E:)", false),
            mk_drv("u3", "QVO (F:)", false),
            mk_drv("u4", "Torrent (G:)", false),
            mk_drv("u5", "Ventoy (M:)", false),
        ];
        let net_drives = vec![
            mk_drv("//h/CAMERA", r"CAMERA (\\DESKTOP) (X:)", true),
            mk_drv("//h/Torrent", r"Torrent (\\DESKTOP) (Y:)", true),
            mk_drv("//h/16TB Share", r"16TB Share (\\DESKTOP) (Z:)", true),
        ];
        let tabs = vec![ExplorerTab::new(
            Location::Dir(tmp_dir.clone()),
            false,
            ViewMode::Details,
            SortBy::Name,
            false,
            true,
        )];
        let collapsed = HashSet::new();
        let cut = HashSet::new();
        let mut surf = ShmSurface::new(&conn);
        surf.ensure_size(&conn, 700, 420);

        let st_top = RenderState {
            tabs: &tabs,
            active_tab: 0,
            pins: &pins,
            local_drives: &local_drives,
            net_drives: &net_drives,
            collapsed_groups: &collapsed,
            nav_visible: true,
            nav_width_log: 200,
            nav_scroll: 0,
            col_widths_log: [300, 130, 120, 80],
            native_frame: false,
            maximized: false,
            active_window: true,
            frames: &frames,
            hover_id: None,
            open_menu_tab: None,
            selected_drive_key: None,
            cut_paths: &cut,
            show_ext: true,
            folder_previews: false,
            qa_expanded: true,
            pc_expanded: true,
            addr_editing: false,
            addr_edit: &LineEditState::default(),
            search_focused: false,
            search_select_all: false,
            search_loading: false,
            quick_filter_open: false,
            quick_filter: "",
            type_ahead_badge: None,
            inline_rename: None,
            dragging_zoom: false,
            dragging_nav_scroll: false,
            dragging_content_scroll: false,
            rubber_band: None,
            status_notice: None,
            show_col_tags: false,
            show_col_rating: false,
            details_pane: None,
            secondary_tab: None,
            active_pane: 0,
            ntfs_banner: None,
        };
        let out_top = render::render_explorer(&mut surf, &mut text, &mut icons, &pal, 1.0, &st_top);
        assert!(out_top.nav_max_scroll > 0, "sidebar must need scrolling with 25 rows in 420px window");
        assert!(out_top.nav_sb_rect.2 > 0, "thin sidebar scrollbar rect must be present");
        assert!(out_top.hits.iter().any(|h| h.id == "nav:scroll"));

        let mut st_bot = st_top;
        st_bot.nav_scroll = out_top.nav_max_scroll;
        let out_bot = render::render_explorer(&mut surf, &mut text, &mut icons, &pal, 1.0, &st_bot);
        assert!(out_bot.hits.iter().any(|h| h.id == "navdrv:8"), "last Network Location must be visible at bottom");
        assert!(out_bot.hits.iter().any(|h| h.id == "navitem:net"), "Network must be visible at bottom");
        assert!(out_bot.hits.iter().any(|h| h.id == "navitem:trash"), "Recycle Bin must be visible at bottom");

        // 2. Verify show_properties_dialog responds to real X11 clicks on Permissions tab + checkbox + OK
        let prop_dir = tmp_dir.join("prop_target");
        fs::create_dir_all(&prop_dir).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut p = fs::metadata(&prop_dir).unwrap().permissions();
            p.set_mode(0o755);
            fs::set_permissions(&prop_dir, p).unwrap();
        }
        let parent_win = conn.setup().roots[screen_num].root;
        let disp_clone = xvfb.display.clone();
        let driver = std::thread::spawn(move || {
            let (c2, s2) = RustConnection::connect(Some(&disp_clone)).expect("driver connect");
            let root2 = c2.setup().roots[s2].root;
            // Wait for modal dialog window (444x486) to map on root
            let mut dlg_win: Option<Window> = None;
            for _ in 0..120 {
                if let Ok(tree) = c2.query_tree(root2).and_then(|c| Ok(c.reply())) {
                    if let Ok(rep) = tree {
                        for &w in rep.children.iter().rev() {
                            let viewable = c2
                                .get_window_attributes(w)
                                .ok()
                                .and_then(|c| c.reply().ok())
                                .is_some_and(|a| a.map_state == x11rb::protocol::xproto::MapState::VIEWABLE);
                            let right_sz = c2
                                .get_geometry(w)
                                .ok()
                                .and_then(|c| c.reply().ok())
                                .is_some_and(|g| g.width == 444 && g.height == 486);
                            if viewable && right_sz {
                                dlg_win = Some(w);
                                break;
                            }
                        }
                        if dlg_win.is_some() {
                            break;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let win = dlg_win.expect("Properties dialog window must map on Xvfb");
            // Wait > 80ms so modal loop runs multiple idle ticks (old bug wiped rects after 10ms!)
            std::thread::sleep(Duration::from_millis(90));
            let send_click = |x: i16, y: i16| {
                let ev = x11rb::protocol::xproto::ButtonPressEvent {
                    response_type: x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
                    detail: 1,
                    sequence: 0,
                    time: x11rb::CURRENT_TIME,
                    root: root2,
                    event: win,
                    child: x11rb::NONE,
                    root_x: x,
                    root_y: y,
                    event_x: x,
                    event_y: y,
                    state: x11rb::protocol::xproto::KeyButMask::default(),
                    same_screen: true,
                };
                let _ = c2.send_event(false, win, EventMask::BUTTON_PRESS, ev);
                let _ = c2.flush();
            };
            // At scale 1.0 (444x486): Tab 1 ("Permissions") is around x=115, y=22
            send_click(115, 22);
            std::thread::sleep(Duration::from_millis(80));
            // Permissions grid: Owner Write checkbox (col_x[1]=14+4+186=204, row 0 y=36+14+22+22+28+14+26=162)
            send_click(212, 165);
            std::thread::sleep(Duration::from_millis(80));
            // OK button: cancel_r.0 = 444-14-84=346, ok_r.0 = 346-8-84=254, btn_y = 486-38=448
            send_click(290, 460);
            // Retry OK / Escape if window is still alive after 300ms so test never hangs on failure
            for _ in 0..10 {
                std::thread::sleep(Duration::from_millis(50));
                if c2.get_window_attributes(win).ok().and_then(|c| c.reply().ok()).is_none() {
                    return;
                }
                send_click(290, 460);
            }
            let wm_proto = c2.intern_atom(false, b"WM_PROTOCOLS").ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
            let wm_del = c2.intern_atom(false, b"WM_DELETE_WINDOW").ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
            if let (Some(p), Some(d)) = (wm_proto, wm_del) {
                let cm = ClientMessageEvent::new(32, win, p, [d, 0, 0, 0, 0]);
                let _ = c2.send_event(false, win, EventMask::NO_EVENT, cm);
                let _ = c2.flush();
            }
        });

        let mut noop = || {};
        let outcome = dialogs_ui::show_properties_dialog(
            &conn,
            screen_num,
            parent_win,
            &mut text,
            &mut icons,
            &pal,
            1.0,
            PropertiesTarget::Paths(std::slice::from_ref(&prop_dir)),
            &local_drives,
            &net_drives,
            &mut noop,
        );
        driver.join().expect("driver thread must finish cleanly");
        assert!(
            outcome.perms_changed,
            "clicking Permissions tab + Owner Write checkbox + OK must toggle permissions and return perms_changed=true"
        );
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&prop_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o555, "Owner Write bit must be cleared from 0o755 to 0o555");
            // Restore writable bit before cleanup
            let mut p = fs::metadata(&prop_dir).unwrap().permissions();
            p.set_mode(0o755);
            let _ = fs::set_permissions(&prop_dir, p);
        }

        surf.release(&conn);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_my_pc_naming_and_explorer_search() {
        assert_eq!(Location::ThisPc.title(), "My PC");
        let crumbs = render::build_breadcrumbs(&Location::ThisPc, &[], &[]);
        assert_eq!(crumbs.first().map(|(l, _)| l.as_str()), Some("My PC"));

        // Both "My PC" and legacy "This PC" resolve to Location::ThisPc
        assert_eq!(parse_target_with_drives("My PC", false, &[], &[]).0, Location::ThisPc);
        assert_eq!(parse_target_with_drives("my pc", false, &[], &[]).0, Location::ThisPc);
        assert_eq!(parse_target_with_drives("This PC", false, &[], &[]).0, Location::ThisPc);
        assert_eq!(parse_target_with_drives("this pc", false, &[], &[]).0, Location::ThisPc);

        // Recursive search inside a scoped folder finds nested files
        let tmp = env::temp_dir().join(format!("nfua-explorer-search-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let nested = tmp.join("alpha/beta");
        fs::create_dir_all(&nested).unwrap();
        let target = nested.join("Quarterly_Report_2026.txt");
        fs::write(&target, b"hello").unwrap();
        let hidden = nested.join(".secret_report.txt");
        fs::write(&hidden, b"hidden").unwrap();

        let hits = fs_ops::run_explorer_search("report", Some(&tmp), false);
        assert!(hits.iter().any(|e| e.path == target), "expected nested report in {hits:?}");
        assert!(!hits.iter().any(|e| e.path == hidden), "hidden file must be excluded when show_hidden=false");

        let hits_all = fs_ops::run_explorer_search("report", Some(&tmp), true);
        assert!(hits_all.iter().any(|e| e.path == hidden), "hidden file must appear when show_hidden=true");

        let _ = fs::remove_dir_all(&tmp);
    }

    fn make_test_config() -> ExplorerConfig {
        ExplorerConfig {
            show_hidden: false,
            show_ext: true,
            hide_empty_drives: false,
            default_view: ViewMode::Details,
            folders_first: true,
            folder_previews: true,
            nav_visible: true,
            nav_width: 200,
            confirm_trash: true,
            index_search: true,
            search_contents: false,
            search_hidden: false,
            autoscroll: true,
            double_click_up: true,
            open_to: "this_pc".into(),
            open_new_window: false,
            restore_session: false,
            details_pane: false,
            show_col_tags: false,
            show_col_rating: false,
            folder_icons: "classic".into(),
            menu_tools: true,
            resolve_convert_menu: "auto".into(),
            native_frame: false,
            pins: vec![],
            address_history: Vec::new(),
            letters: HashMap::new(),
            drive_names: HashMap::new(),
            hosts: HashMap::new(),
            mapped: Vec::new(),
            map_history: Vec::new(),
            col_widths: [330, 130, 150, 90],
            collapsed_groups: HashSet::new(),
            menu_custom: menu_order::MenuCustomization::default(),
            trash_limits: HashMap::new(),
        }
    }

    #[test]
    fn test_wave1_search_from_this_pc_menu_properties_rename_and_restore() {
        let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-w1-search-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let sub = tmp.join("projects/alpha");
        fs::create_dir_all(&sub).unwrap();
        let target = sub.join("budget_report.txt");
        let sibling = sub.join("summary_report.txt");
        fs::write(&target, b"q4 numbers").unwrap();
        fs::write(&sibling, b"summary").unwrap();

        let cfg = make_test_config();
        let undo = UndoStack::default();
        let mut tab = ExplorerTab::new(Location::ThisPc, false, ViewMode::ThisPc, SortBy::Name, false, true);

        // Simulate global search started from My PC (scope: None, pre_search_loc = Some(ThisPc))
        tab.pre_search_loc = Some(Location::ThisPc);
        tab.loc = Location::Search {
            scope: None,
            query: "report".into(),
        };
        tab.filter = "report".into();
        tab.deep_search_active = true;
        tab.view = ViewMode::Details;
        tab.entries = fs_ops::run_explorer_search("report", Some(&tmp), false);
        tab.sort_preserving_selection(true);
        assert_eq!(tab.entries.len(), 2);

        // Select budget_report.txt
        let idx = tab.entries.iter().position(|e| e.path == target).expect("target in results");
        tab.selected.clear();
        tab.selected.insert(idx);
        tab.anchor = Some(idx);

        // 1. Context menu MUST be the file items menu with "Open file location", NOT This PC bg menu!
        let (surface, menu) = build_file_context_menu_raw(&tab, &cfg, false, &undo, &[]);
        assert_eq!(surface, Some("items"));
        let labels: Vec<String> = menu
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => Some(label.clone()),
                MenuItem::Separator => None,
            })
            .collect();
        assert!(labels.iter().any(|l| l == "Open file location"), "missing Open file location: {labels:?}");
        assert!(labels.iter().any(|l| l == "Copy"), "missing Copy: {labels:?}");
        assert!(labels.iter().any(|l| l == "Rename"), "missing Rename: {labels:?}");
        assert!(labels.iter().any(|l| l == "Properties"), "missing Properties: {labels:?}");
        assert!(
            !labels.iter().any(|l| l == "Map network drive..."),
            "This PC background menu must never appear on search results: {labels:?}"
        );

        // 2. Properties MUST resolve to the selected file, NEVER SystemProps!
        let sel_ps = tab.selected_paths();
        let target_res = resolve_properties_target(&tab.loc, &sel_ps, None, None, &[], &[]);
        assert_eq!(target_res, ResolvedPropsTarget::Paths(vec![target.clone()]));

        // 3. Inline F2 rename updates entry in-place WITHOUT wiping the other search result!
        let mut ren = Some(InlineRename::start(idx, "budget_report.txt", false));
        ren.as_mut().unwrap().insert_str("final_budget_report");
        let mut undo_mut = UndoStack::default();
        let mut notice = None;
        assert!(commit_inline_rename(&mut ren, &mut tab, &cfg, &mut undo_mut, &mut notice));
        let renamed_path = sub.join("final_budget_report.txt");
        assert!(renamed_path.is_file());
        assert!(tab.loc.is_search(), "renaming inside search must stay in Location::Search");
        assert_eq!(tab.entries.len(), 2, "sibling search result must remain intact");
        assert!(tab.entries.iter().any(|e| e.path == renamed_path));
        assert!(tab.entries.iter().any(|e| e.path == sibling));

        // 4. Clearing search restores pre_search_loc (Location::ThisPc + ViewMode::ThisPc)
        tab.filter.clear();
        apply_tab_search(&mut tab, false, &cfg, &[], &[]);
        assert_eq!(tab.loc, Location::ThisPc);
        assert_eq!(tab.view, ViewMode::ThisPc);
        assert!(!tab.deep_search_active);
        assert!(tab.pre_search_loc.is_none());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wave1_properties_stale_ctx_regression_and_tiles_no_gap() {
        let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-w1-props-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let folder = tmp.join("Photos");
        fs::create_dir_all(&folder).unwrap();
        let photo_a = folder.join("a.png");
        let photo_b = folder.join("b.png");
        fs::write(&photo_a, b"aaa").unwrap();
        fs::write(&photo_b, b"bbb").unwrap();

        let drv = DriveInfo {
            key: "uuid-test".into(),
            label: "TestDrive".into(),
            name: "TestDrive (E:)".into(),
            letter: Some("E".into()),
            mount_point: Some(tmp.clone()),
            dev: "/dev/sdz1".into(),
            fs_type: "ext4".into(),
            kind: "fixed".into(),
            total_bytes: Some(1_000_000_000),
            free_bytes: Some(500_000_000),
            mounted: true,
            network: false,
            encrypted: false,
            locked: false,
            enc_type: String::new(),
            clear_key: false,
            host: String::new(),
            mapped_target: None,
        };
        let local = vec![drv];

        // Step 1: Right-click `Photos` folder while inside `tmp` -> Properties targets `Photos`
        let r_folder = resolve_properties_target(
            &Location::Dir(tmp.clone()),
            &[folder.clone()],
            Some(&[folder.clone()]),
            None,
            &local,
            &[],
        );
        assert_eq!(r_folder, ResolvedPropsTarget::Paths(vec![folder.clone()]));

        // Step 2: Navigate into `Photos`, clear stale ctx (`None`), select `a.png` ->
        // Properties MUST resolve to `a.png`, NEVER the enclosing `Photos` folder or drive!
        let r_file = resolve_properties_target(
            &Location::Dir(folder.clone()),
            &[photo_a.clone()],
            None,
            None,
            &local,
            &[],
        );
        assert_eq!(r_file, ResolvedPropsTarget::Paths(vec![photo_a.clone()]));

        // Step 3: Tiles view HitRects MUST touch edge-to-edge with zero 6px dead gap!
        if let Some(xvfb) = PrivateXvfb::start() {
            let (conn, _) = RustConnection::connect(Some(&xvfb.display)).expect("connect Xvfb");
            let mut text = TextEngine::new(None).expect("TextEngine");
            let mut icons = ExplorerIcons::new("classic");
            let pal = ExplorerPalette::for_mode(false, "#0078d7");
            let frames = theme_pal::FramesSettings::default();
            let tabs = vec![ExplorerTab::new(
                Location::Dir(folder.clone()),
                false,
                ViewMode::Tiles,
                SortBy::Name,
                false,
                true,
            )];
            let collapsed = HashSet::new();
            let cut = HashSet::new();
            let mut surf = ShmSurface::new(&conn);
            surf.ensure_size(&conn, 900, 500);
            let st = RenderState {
                tabs: &tabs,
                active_tab: 0,
                pins: &[],
                local_drives: &local,
                net_drives: &[],
                collapsed_groups: &collapsed,
                nav_visible: true,
                nav_width_log: 200,
                nav_scroll: 0,
                col_widths_log: [300, 130, 120, 80],
                native_frame: false,
                maximized: false,
                active_window: true,
                frames: &frames,
                hover_id: None,
                open_menu_tab: None,
                selected_drive_key: None,
                cut_paths: &cut,
                show_ext: true,
                folder_previews: false,
                qa_expanded: true,
                pc_expanded: true,
                addr_editing: false,
                addr_edit: &LineEditState::default(),
                search_focused: false,
                search_select_all: false,
                search_loading: false,
                quick_filter_open: false,
                quick_filter: "",
                type_ahead_badge: None,
                inline_rename: None,
                dragging_zoom: false,
                dragging_nav_scroll: false,
                dragging_content_scroll: false,
                rubber_band: None,
                status_notice: None,
                show_col_tags: false,
                show_col_rating: false,
                details_pane: None,
                secondary_tab: None,
                active_pane: 0,
                ntfs_banner: None,
            };
            let out = render::render_explorer(&mut surf, &mut text, &mut icons, &pal, 1.0, &st);
            let h0 = out.hits.iter().find(|h| h.id == "row:0").expect("tile 0 hit");
            let h1 = out.hits.iter().find(|h| h.id == "row:1").expect("tile 1 hit");
            assert_eq!(h0.y, h1.y, "tiles 0 and 1 should be on the same row");
            assert_eq!(
                h0.x + h0.w,
                h1.x,
                "adjacent tiles must touch edge-to-edge with zero dead gap: h0={h0:?} h1={h1:?}"
            );
            surf.release(&conn);
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wave1_selection_preserved_by_path_across_sort_and_reload() {
        let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-w1-sel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let p_aaa = tmp.join("aaa.txt");
        let p_mmm = tmp.join("mmm.txt");
        let p_zzz = tmp.join("zzz.txt");
        fs::write(&p_aaa, vec![b'a'; 10]).unwrap();
        fs::write(&p_mmm, vec![b'm'; 500]).unwrap();
        fs::write(&p_zzz, vec![b'z'; 100]).unwrap();

        let mut tab = ExplorerTab::new(
            Location::Dir(tmp.clone()),
            false,
            ViewMode::Details,
            SortBy::Name,
            false,
            true,
        );
        let mmm_idx_name = tab.entries.iter().position(|e| e.path == p_mmm).unwrap();
        assert_eq!(mmm_idx_name, 1);
        tab.selected.clear();
        tab.selected.insert(mmm_idx_name);
        tab.anchor = Some(mmm_idx_name);

        // Sort by Size descending -> mmm.txt (500B) moves from index 1 to index 0!
        tab.sort = SortBy::Size;
        tab.sort_desc = true;
        tab.sort_preserving_selection(true);
        assert_eq!(tab.entries[0].path, p_mmm);
        assert_eq!(tab.selected_paths(), vec![p_mmm.clone()]);
        assert_eq!(tab.anchor, Some(0));

        // Add a bigger file on disk & reload -> mmm.txt shifts to index 1, selection MUST stay on mmm.txt!
        let p_huge = tmp.join("000_huge.txt");
        fs::write(&p_huge, vec![b'h'; 2000]).unwrap();
        tab.reload(false, true);
        assert_eq!(tab.entries[0].path, p_huge);
        assert_eq!(tab.entries[1].path, p_mmm);
        assert_eq!(tab.selected_paths(), vec![p_mmm.clone()]);
        assert_eq!(tab.anchor, Some(1));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wave1_clipboard_cut_copy_selection_clear_and_same_folder_move_noop() {
        let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-w1-clip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let keep = tmp.join("keep_me.txt");
        fs::write(&keep, b"original content").unwrap();

        // 1. Same-folder JobKind::Move MUST be a clean no-op (never rename to `keep_me (2).txt`)
        let job = fs_ops::start_file_job(JobKind::Move, vec![keep.clone()], tmp.clone());
        let deadline = Instant::now() + Duration::from_secs(3);
        while job.active.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!job.active.load(Ordering::SeqCst));
        assert!(job.errors.lock().unwrap().is_empty());
        assert_eq!(fs::read_to_string(&keep).unwrap(), "original content");
        let entries_after: Vec<_> = fs::read_dir(&tmp).unwrap().filter_map(|e| e.ok()).collect();
        assert_eq!(entries_after.len(), 1, "same-folder Move must not create duplicate files");

        // 2. Live Xvfb ClipboardManager cut/copy round-trip + SelectionClear + plain-text path fallback
        if let Some(xvfb) = PrivateXvfb::start() {
            let (conn, scr_num) = RustConnection::connect(Some(&xvfb.display)).expect("connect Xvfb");
            let root = conn.setup().roots[scr_num].root;
            let win = conn.generate_id().expect("win id");
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                root,
                0,
                0,
                16,
                16,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
                0,
                &x11rb::protocol::xproto::CreateWindowAux::new(),
            )
            .expect("create_window");
            let _ = conn.flush();

            let mut cm = ClipboardManager::new(&conn).expect("ClipboardManager");
            let uris = nfua_common_rs::xdnd::format_uri_list(std::slice::from_ref(&keep));

            // Cut mode
            cm.set_file_uris(&conn, win, uris.clone(), true);
            assert!(cm.has_pasteable_files_or_media(&conn, win));
            assert!(cm.has_owner(&conn, win));
            let (got_paths, got_cut) = cm
                .read_file_uris(&conn, win, Duration::from_millis(100))
                .expect("read cut uris");
            assert_eq!(got_paths, vec![keep.clone()]);
            assert!(got_cut);
            // Plain text fallback must contain raw path, NOT file:// URI
            let plain = cm
                .read_text(&conn, win, false, Duration::from_millis(100))
                .expect("plain fallback");
            assert_eq!(plain, keep.to_string_lossy());
            assert!(!plain.starts_with("file://"));

            // Copy mode
            cm.set_file_uris(&conn, win, uris, false);
            let (got_paths2, got_cut2) = cm
                .read_file_uris(&conn, win, Duration::from_millis(100))
                .expect("read copy uris");
            assert_eq!(got_paths2, vec![keep.clone()]);
            assert!(!got_cut2);

            // SelectionClear clears ownership and cached payload
            let clear_ev = x11rb::protocol::xproto::SelectionClearEvent {
                response_type: x11rb::protocol::xproto::SELECTION_CLEAR_EVENT,
                sequence: 0,
                time: x11rb::CURRENT_TIME,
                owner: win,
                selection: cm.clipboard,
            };
            cm.handle_selection_clear(&clear_ev);
            assert!(!cm.has_owner(&conn, win));

            let _ = conn.destroy_window(win);
            let _ = conn.flush();
        }

        // 3. Smart "Extract here": >1 top-level entry extracts into archive_stem subfolder
        let arc_src = tmp.join("arc_src");
        fs::create_dir_all(&arc_src).unwrap();
        fs::write(arc_src.join("one.txt"), b"1").unwrap();
        fs::write(arc_src.join("two.txt"), b"2").unwrap();
        let multi_zip = tmp.join("bundle.zip");
        let st = Command::new("zip")
            .args(["-q"])
            .arg(&multi_zip)
            .args(["one.txt", "two.txt"])
            .current_dir(&arc_src)
            .status()
            .expect("zip");
        assert!(st.success());
        let smart_dest = fs_ops::smart_extract_here_dest(&multi_zip, &tmp);
        assert_eq!(smart_dest, tmp.join("bundle"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wave1_recent_xbel_parsing_and_settings_key_table_parity() {
        let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-w1-recent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let f_old = tmp.join("old doc.txt");
        let f_new = tmp.join("new & fresh.txt");
        fs::write(&f_old, b"old").unwrap();
        fs::write(&f_new, b"new").unwrap();

        let xbel = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<xbel version="1.0">
  <bookmark href="file://{}/old%20doc.txt" added="2026-11-01T10:00:00Z" modified="2026-11-01T10:00:00Z" visited="2026-11-01T10:00:00Z"/>
  <bookmark href="https://example.com/ignored" added="2026-12-02T10:00:00Z" modified="2026-12-02T10:00:00Z" visited="2026-12-02T10:00:00Z"/>
  <bookmark href="file://{}/does_not_exist.txt" added="2026-12-02T10:00:00Z" modified="2026-12-02T10:00:00Z" visited="2026-12-02T10:00:00Z"/>
  <bookmark href="file://{}/new%20%26amp;%20fresh.txt" added="2026-12-01T12:00:00Z" modified="2026-12-01T12:00:00Z" visited="2026-12-01T12:00:00Z"/>
  <bookmark href="file://{}/old%20doc.txt" added="2026-11-01T10:00:00Z" modified="2026-12-02T15:00:00Z" visited="2026-12-02T15:00:00Z"/>
</xbel>"#,
            tmp.display(),
            tmp.display(),
            tmp.display(),
            tmp.display(),
        );
        // Note: test standard XML entity `&amp;` directly
        let xbel_clean = xbel.replace("%26amp;", "&amp;");
        let parsed = fs_ops::parse_recent_xbel_str(&xbel_clean);
        assert_eq!(parsed.len(), 3, "expected 3 deduped file:// bookmarks (skipping https://), got {parsed:?}");
        assert_eq!(parsed[0].0, f_old, "deduped newer timestamp must sort first");
        assert_eq!(parsed[2].0, f_new, "XML &amp; and %20 must decode cleanly");

        // Verify Location::Recent filters missing files and context menu includes "Open file location" + "Clear recent"
        let mut cfg = make_test_config();
        let undo = UndoStack::default();
        let mut rec_tab = ExplorerTab::new(Location::ThisPc, false, ViewMode::Details, SortBy::Name, false, true);
        rec_tab.loc = Location::Recent;
        rec_tab.entries = parsed
            .iter()
            .filter_map(|(p, _)| fs_ops::entry_from_path(p))
            .collect();
        assert_eq!(rec_tab.entries.len(), 2, "missing files must be excluded from live Recent entries");
        assert_eq!(rec_tab.entries[0].path, f_old);
        assert_eq!(rec_tab.entries[1].path, f_new);
        rec_tab.filtered = vec![0, 1];
        rec_tab.selected.insert(0);
        let (_, rec_menu) = build_file_context_menu_raw(&rec_tab, &cfg, false, &undo, &[]);
        let rec_labels: Vec<String> = rec_menu
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => Some(label.clone()),
                MenuItem::Separator => None,
            })
            .collect();
        assert!(rec_labels.iter().any(|l| l == "Open file location"));
        rec_tab.selected.clear();
        let (_, rec_bg_menu) = build_file_context_menu_raw(&rec_tab, &cfg, false, &undo, &[]);
        let rec_bg_labels: Vec<String> = rec_bg_menu
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => Some(label.clone()),
                MenuItem::Separator => None,
            })
            .collect();
        assert!(rec_bg_labels.iter().any(|l| l == "Clear recent files"));

        // Verify 100% key_table() + pins + sort GET/SET parity
        let kt = key_table();
        let mut tabs = vec![ExplorerTab::new(
            Location::Dir(tmp.clone()),
            false,
            ViewMode::Details,
            SortBy::Name,
            false,
            true,
        )];
        let snap = cfg.settings_json(tabs.first());
        for k in kt.names() {
            let desc = kt.get(k).unwrap().describe();
            assert!(
                cfg.get_key_value(k, tabs.first()).is_some(),
                "GET missing key_table entry '{k}'"
            );
            assert!(
                snap.get(k).is_some(),
                "settings_json / PROPS:CFG missing key_table entry '{k}'"
            );
            let test_val = match desc["kind"].as_str().unwrap_or("") {
                "bool" => json!(!cfg.get_key_value(k, tabs.first()).unwrap().as_bool().unwrap()),
                "word" => {
                    let choice = desc["choices"]
                        .as_array()
                        .and_then(|a| a.last())
                        .and_then(|v| v.as_str())
                        .unwrap_or("details");
                    json!(choice)
                }
                _ => json!(true),
            };
            let res = cfg.set_key_value(k, &test_val, &mut tabs, 0, false);
            assert!(res.is_ok(), "SET failed for key '{k}' with {test_val}: {res:?}");
            assert_eq!(
                cfg.get_key_value(k, tabs.first()),
                Some(test_val.clone()),
                "GET after SET mismatch for key '{k}'"
            );
        }
        // Also verify `pins` and `sort`
        let new_pins = json!([tmp.to_string_lossy()]);
        assert!(cfg.set_key_value("pins", &new_pins, &mut tabs, 0, false).is_ok());
        assert_eq!(cfg.get_key_value("pins", tabs.first()), Some(new_pins));
        assert!(cfg.set_key_value("sort", &json!("size"), &mut tabs, 0, false).is_ok());
        assert_eq!(cfg.get_key_value("sort", tabs.first()), Some(json!("size")));
        assert_eq!(tabs[0].sort, SortBy::Size);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wave2_folder_options_config_roundtrip_and_defaults() {
        use options_ui::{FolderOptionsValues, OptionsTab};

        assert_eq!(OptionsTab::from_str("general"), OptionsTab::General);
        assert_eq!(OptionsTab::from_str("view"), OptionsTab::View);
        assert_eq!(OptionsTab::from_str("search"), OptionsTab::Search);
        assert_eq!(OptionsTab::from_str("2"), OptionsTab::View);
        assert_eq!(OptionsTab::from_str("3"), OptionsTab::Search);

        let def = FolderOptionsValues::default();
        assert_eq!(def.open_to, "this_pc");
        assert!(!def.open_new_window);
        assert!(def.double_click_up);
        assert!(!def.restore_session);
        assert!(!def.show_hidden);
        assert!(def.show_ext);
        assert!(def.folders_first);
        assert!(def.folder_previews);
        assert!(def.confirm_trash);
        assert!(def.nav_visible);
        assert!(def.index_search);
        assert!(!def.search_contents);
        assert!(!def.search_hidden);

        let mut custom = def.clone();
        custom.open_to = "quick_access".into();
        custom.open_new_window = true;
        custom.restore_session = true;
        custom.show_hidden = true;
        custom.show_ext = false;
        custom.search_contents = true;
        custom.search_hidden = true;

        assert!(custom.has_changes(&def));
        let changed = custom.changed_keys(&def);
        assert!(changed.iter().any(|(k, v)| *k == "open_to" && v == &json!("quick_access")));
        assert!(changed.iter().any(|(k, v)| *k == "open_new_window" && v == &json!(true)));
        assert!(changed.iter().any(|(k, v)| *k == "search_contents" && v == &json!(true)));

        // Config map round-trip
        let map = custom.to_config_map();
        let round = FolderOptionsValues::from_config_map(&map);
        assert_eq!(round, custom);

        // ExplorerConfig apply + read-back round-trip
        let mut cfg = make_test_config();
        let (hidden_chg, drives_chg) = cfg.apply_folder_options(&custom, false);
        assert!(hidden_chg);
        assert!(!drives_chg);
        assert_eq!(cfg.to_folder_options(), custom);

        // Restore defaults per tab only touches that tab's keys
        let mut partial = custom.clone();
        partial.restore_tab_defaults(OptionsTab::Search);
        assert!(!partial.search_contents);
        assert!(!partial.search_hidden);
        assert!(partial.index_search);
        assert!(partial.open_new_window, "General tab untouched");
        assert!(partial.show_hidden, "View tab untouched");
    }

    #[test]
    fn test_wave2_openwith_discovery_and_paint_never_default() {
        let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-w2-openwith-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let apps_dir = tmp.join("applications");
        fs::create_dir_all(&apps_dir).unwrap();

        fs::write(
            apps_dir.join("nfua-photoviewer.desktop"),
            "[Desktop Entry]\nType=Application\nName=Photo Viewer\nExec=nfua-photoviewer %f\nIcon=image-x-generic\nMimeType=image/png;image/jpeg;\n",
        )
        .unwrap();
        fs::write(
            apps_dir.join("nfua-paint.desktop"),
            "[Desktop Entry]\nType=Application\nName=Paint\nExec=nfua-paint %f\nIcon=applications-graphics\nMimeType=image/png;\n",
        )
        .unwrap();
        fs::write(
            apps_dir.join("hidden-helper.desktop"),
            "[Desktop Entry]\nType=Application\nName=Hidden Tool\nExec=/bin/true %f\nNoDisplay=true\nMimeType=image/png;\n",
        )
        .unwrap();

        let scanned = openwith::scan_all_apps_in(std::slice::from_ref(&apps_dir));
        assert_eq!(scanned.len(), 2, "NoDisplay=true must be excluded from scan_all_apps_in");
        assert!(scanned.iter().any(|a| a.id == "nfua-photoviewer.desktop"));
        assert!(scanned.iter().any(|a| a.id == "nfua-paint.desktop"));

        // Discover apps for a PNG file
        let sample_png = tmp.join("sample.png");
        fs::write(&sample_png, b"\x89PNG\r\n\x1a\n").unwrap();
        let disc = openwith::discover_apps_for_file_in(&sample_png, std::slice::from_ref(&apps_dir));
        assert_eq!(disc.ext, "png");
        assert!(disc.mime.contains("png") || disc.mime == "image/png");
        assert!(
            disc.registered.iter().any(|a| a.id == "nfua-photoviewer.desktop")
                || disc.default_app.as_ref().is_some_and(|a| a.id == "nfua-photoviewer.desktop"),
            "MIME-matching .desktop must be discovered"
        );

        // gio mime output parser
        let sample_gio = "Default application for 'image/png': nfua-photoviewer.desktop\nRegistered applications:\n\tnfua-photoviewer.desktop\n\tnfua-paint.desktop\nRecommended applications:\n\tgimp.desktop\n";
        let (def, reg) = openwith::parse_gio_mime_output(sample_gio);
        assert_eq!(def.as_deref(), Some("nfua-photoviewer.desktop"));
        assert_eq!(reg, vec!["nfua-photoviewer.desktop", "nfua-paint.desktop"]);

        // Paint NEVER_DEFAULT guard MUST refuse setting Paint as default
        assert!(openwith::is_never_default("nfua-paint.desktop"));
        assert!(openwith::is_never_default("nfua-paint-rs.desktop"));
        assert!(!openwith::is_never_default("nfua-photoviewer.desktop"));
        let err = openwith::set_default_app("nfua-paint.desktop", "image/png").unwrap_err();
        assert!(
            err.to_lowercase().contains("paint"),
            "Paint NEVER_DEFAULT guard error should explain rule, got: {err}"
        );
        let err2 = openwith::set_default_app("nfua-paint-rs.desktop", "image/png").unwrap_err();
        assert!(err2.to_lowercase().contains("paint"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wave2_batch_rename_templates_collisions_and_undo() {
        use panels_ui::{
            execute_batch_rename, preview_batch_rename, BatchRenameMode, FindReplaceOpts,
            NumberedOpts,
        };

        let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-w2-brename-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let a = tmp.join("alpha.txt");
        let b = tmp.join("beta.txt");
        let c = tmp.join("gamma.txt");
        let bystander = tmp.join("taken.txt");
        fs::write(&a, b"A").unwrap();
        fs::write(&b, b"B").unwrap();
        fs::write(&c, b"C").unwrap();
        fs::write(&bystander, b"X").unwrap();

        let paths = vec![a.clone(), b.clone(), c.clone()];

        // 1. Numbered template with {name}, {n}, padding
        let num = NumberedOpts {
            template: "shot_{n}_{name}".into(),
            start: 1,
            padding: 2,
            keep_ext: true,
        };
        let rows = preview_batch_rename(&paths, BatchRenameMode::Numbered, &num, &FindReplaceOpts::default());
        assert_eq!(rows[0].new_name, "shot_01_alpha.txt");
        assert_eq!(rows[1].new_name, "shot_02_beta.txt");
        assert_eq!(rows[2].new_name, "shot_03_gamma.txt");
        assert!(rows.iter().all(|r| !r.collision && !r.invalid));

        // 2. Find & Replace (case-insensitive vs case-sensitive, with & without extension)
        let rep_ci = FindReplaceOpts {
            find: "A".into(),
            replace: "Z".into(),
            case_sensitive: false,
            include_ext: false,
        };
        let r_ci = preview_batch_rename(&paths, BatchRenameMode::FindReplace, &num, &rep_ci);
        assert_eq!(r_ci[0].new_name, "ZlphZ.txt");
        assert_eq!(r_ci[1].new_name, "betZ.txt");

        let rep_ext = FindReplaceOpts {
            find: "txt".into(),
            replace: "md".into(),
            case_sensitive: true,
            include_ext: true,
        };
        let r_ext = preview_batch_rename(&paths, BatchRenameMode::FindReplace, &num, &rep_ext);
        assert_eq!(r_ext[0].new_name, "alpha.md");

        // 3. Collision detection: duplicate targets inside batch AND collision with bystander
        let dup_rep = FindReplaceOpts {
            find: "alpha".into(),
            replace: "taken".into(),
            case_sensitive: false,
            include_ext: false,
        };
        let r_col = preview_batch_rename(&paths, BatchRenameMode::FindReplace, &num, &dup_rep);
        assert!(r_col[0].collision, "Collision with existing unselected file must be flagged");
        assert!(execute_batch_rename(&r_col).is_err(), "execute_batch_rename must refuse collisions");

        let same_num = NumberedOpts {
            template: "dup_{ext}".into(),
            start: 1,
            padding: 0,
            keep_ext: false,
        };
        // No {n} -> auto-appends (1),(2),(3) so no collision; test explicit duplicate via FindReplace
        let _ = same_num;
        let dup_all = vec![a.clone(), b.clone()];
        let rows_dup = vec![
            panels_ui::BatchRenameRow {
                old_path: dup_all[0].clone(),
                old_name: "alpha.txt".into(),
                new_name: "same.txt".into(),
                collision: true,
                invalid: false,
            },
            panels_ui::BatchRenameRow {
                old_path: dup_all[1].clone(),
                old_name: "beta.txt".into(),
                new_name: "same.txt".into(),
                collision: true,
                invalid: false,
            },
        ];
        assert!(execute_batch_rename(&rows_dup).is_err());

        // 4. Execute numbered rename + Undo + Redo
        let pairs = execute_batch_rename(&rows).expect("batch rename succeeds");
        assert_eq!(pairs.len(), 3);
        assert!(tmp.join("shot_01_alpha.txt").is_file());
        assert!(tmp.join("shot_02_beta.txt").is_file());
        assert!(tmp.join("shot_03_gamma.txt").is_file());
        assert!(!a.exists());

        let mut undo = UndoStack::default();
        undo.push(UndoAction::BatchRename { pairs });
        undo.undo().expect("undo batch rename");
        assert!(a.is_file() && b.is_file() && c.is_file());
        assert!(!tmp.join("shot_01_alpha.txt").exists());

        undo.redo().expect("redo batch rename");
        assert!(tmp.join("shot_01_alpha.txt").is_file());
        assert!(!a.exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wave2_tags_xattr_roundtrip_and_details_columns() {
        let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-w2-tags-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("notes.txt");
        fs::write(&f, b"tagged content").unwrap();

        let tags = vec!["work".into(), "urgent".into(), "Work".into()];
        fs_ops::set_tags(&f, &tags).expect("set_tags");
        let got = fs_ops::get_tags(&f);
        assert_eq!(got, vec!["work", "urgent"], "tags must round-trip deduplicated");

        fs_ops::set_tags(&f, &[]).expect("clear tags");
        assert!(fs_ops::get_tags(&f).is_empty(), "cleared tags must read empty");

        // Column header toggle menu & SortBy mapping
        let mut cfg = make_test_config();
        assert!(!cfg.show_col_tags && !cfg.show_col_rating);
        let m0 = build_column_header_menu(&cfg);
        assert!(m0.iter().any(|it| matches!(it, MenuItem::Action { id, mark: MenuMark::None, .. } if id == "toggle_col_tags")));
        cfg.show_col_tags = true;
        cfg.show_col_rating = true;
        let m1 = build_column_header_menu(&cfg);
        assert!(m1.iter().any(|it| matches!(it, MenuItem::Action { id, mark: MenuMark::Check, .. } if id == "toggle_col_tags")));
        assert!(m1.iter().any(|it| matches!(it, MenuItem::Action { id, mark: MenuMark::Check, .. } if id == "toggle_col_rating")));
        assert_eq!(SortBy::from_col(5), SortBy::Tags);
        assert_eq!(SortBy::from_col(6), SortBy::Rating);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wave2_dual_pane_split_and_transfer_target() {
        let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-w2-dual-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let dir_a = tmp.join("left");
        let dir_b = tmp.join("right");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(dir_a.join("left_file.txt"), b"L").unwrap();
        fs::write(dir_b.join("right_file.txt"), b"R").unwrap();

        let tab_a = ExplorerTab::new(Location::Dir(dir_a.clone()), false, ViewMode::Details, SortBy::Name, false, true);
        let tab_b = ExplorerTab::new(Location::Dir(dir_b.clone()), false, ViewMode::Details, SortBy::Name, false, true);

        // Cross-pane Shift+F5 / Shift+F6 destination resolution
        assert_eq!(dual_pane_transfer_target(0, &tab_a, None), None);
        assert_eq!(dual_pane_transfer_target(0, &tab_a, Some(&tab_b)), Some(dir_b.clone()));
        assert_eq!(dual_pane_transfer_target(1, &tab_a, Some(&tab_b)), Some(dir_a.clone()));

        // View menubar reflects Dual pane, Details pane, and Options...
        let mut cfg = make_test_config();
        cfg.details_pane = true;
        let undo = UndoStack::default();
        let view_menu = build_menubar_items_ext("View", &tab_a, &cfg, false, &undo, 1, true);
        assert!(view_menu.iter().any(|it| matches!(it, MenuItem::Action { id, mark: MenuMark::Check, .. } if id == "toggle_dual_pane")));
        assert!(view_menu.iter().any(|it| matches!(it, MenuItem::Action { id, mark: MenuMark::Check, .. } if id == "toggle_details_pane")));
        assert!(view_menu.iter().any(|it| matches!(it, MenuItem::Action { id, .. } if id == "open_options")));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wave2_expandable_folder_inline_tree_details() {
        let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-w2-tree-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let sub = tmp.join("sub");
        let deep = sub.join("deep");
        fs::create_dir_all(&deep).unwrap();
        fs::write(tmp.join("root.txt"), b"root").unwrap();
        fs::write(sub.join("child1.txt"), b"c1").unwrap();
        fs::write(sub.join("child2.txt"), b"c2").unwrap();
        fs::write(deep.join("leaf.txt"), b"leaf").unwrap();

        let mut tab = ExplorerTab::new(Location::Dir(tmp.clone()), false, ViewMode::Details, SortBy::Name, false, true);
        assert_eq!(tab.entries.len(), 2, "top level has sub/ and root.txt");
        let sub_idx = tab.entries.iter().position(|e| e.name == "sub").unwrap();
        assert_eq!(tab.entry_depth(sub_idx), 0);
        assert!(!tab.is_expanded(&sub));

        // Expand `sub/`
        assert!(tab.toggle_expand_dir(sub_idx, false, true));
        assert!(tab.is_expanded(&sub));
        assert_eq!(tab.entries.len(), 5, "sub + deep + child1 + child2 + root");
        let deep_idx = tab.entries.iter().position(|e| e.name == "deep").unwrap();
        let c1_idx = tab.entries.iter().position(|e| e.name == "child1.txt").unwrap();
        assert_eq!(tab.entry_depth(deep_idx), 1);
        assert_eq!(tab.entry_depth(c1_idx), 1);
        assert_eq!(tab.parent_idx_of(c1_idx), Some(sub_idx));

        // Expand nested `deep/`
        assert!(tab.expand_dir(deep_idx, false, true));
        let leaf_idx = tab.entries.iter().position(|e| e.name == "leaf.txt").unwrap();
        assert_eq!(tab.entry_depth(leaf_idx), 2);
        assert_eq!(tab.parent_idx_of(leaf_idx), Some(deep_idx));

        // Collapsing `sub/` removes both depth-1 and depth-2 descendants cleanly
        assert!(tab.collapse_dir(sub_idx));
        assert!(!tab.is_expanded(&sub));
        assert!(!tab.is_expanded(&deep));
        assert_eq!(tab.entries.len(), 2);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wave2_image_convert_ntfs_session_recycle_and_busy() {
        let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-w2-extras-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // 1. Native image convert & resize (64x32 PNG -> 32x16 JPEG without clobbering original)
        let src_png = tmp.join("hero.png");
        let img = image::RgbaImage::from_pixel(64, 32, image::Rgba([20, 120, 220, 255]));
        img.save(&src_png).unwrap();
        let out_jpg = tmp.join("hero_converted.jpg");
        let saved = panels_ui::convert_resize_image(
            &src_png,
            &out_jpg,
            &panels_ui::ImageConvertParams {
                format: panels_ui::ImageFormatChoice::Jpeg,
                quality: 85,
                max_edge: Some(32),
            },
        )
        .expect("convert_resize_image");
        assert_eq!(saved, out_jpg);
        assert_eq!(image::image_dimensions(&out_jpg).unwrap(), (32, 16));
        assert_eq!(image::image_dimensions(&src_png).unwrap(), (64, 32));
        // Refuses clobbering original
        assert!(panels_ui::convert_resize_image(
            &src_png,
            &src_png,
            &panels_ui::ImageConvertParams {
                format: panels_ui::ImageFormatChoice::Png,
                quality: 90,
                max_edge: None,
            },
        )
        .is_err());

        // 2. NTFS Fast Startup JSON parser
        let hib = panels_ui::parse_ntfs_state_json(
            Path::new("/mnt/win"),
            r#"{"hibernated": true, "read_only": true, "message": "Hibernated NTFS volume"}"#,
        )
        .expect("hibernated NTFS must produce banner");
        assert!(hib.hibernated && hib.read_only);
        assert_eq!(hib.message, "Hibernated NTFS volume");
        assert!(panels_ui::parse_ntfs_state_json(
            Path::new("/mnt/clean"),
            r#"{"hibernated": false, "read_only": false, "dirty": false}"#,
        )
        .is_none());

        // 3. Session tab restore round-trip
        fs_ops::save_session_tabs(&tmp, &["/tmp".into(), "My PC".into()], 1);
        let (restored, act) = fs_ops::load_session_tabs(&tmp).expect("load_session_tabs");
        assert_eq!(restored, vec!["/tmp", "My PC"]);
        assert_eq!(act, 1);

        // 4. Recycle Bin per-mount immediate-delete policy & Busy error detection
        let mut limits = HashMap::new();
        limits.insert(
            tmp.to_string_lossy().into_owned(),
            fs_ops::TrashLimit { max_mb: None, immediate: true },
        );
        assert!(fs_ops::should_immediate_delete(&src_png, &limits));
        assert!(!fs_ops::should_immediate_delete(Path::new("/etc/hosts"), &limits));
        assert!(panels_ui::is_busy_error("Device or resource busy (os error 16)"));
        assert!(!panels_ui::is_busy_error("Permission denied"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_copy_job_cli_parse_and_exec() {
        let s = |xs: &[&str]| xs.iter().map(|v| v.to_string()).collect::<Vec<_>>();

        // 1. CLI parsing
        assert_eq!(parse_copy_job_args(&s(&["/tmp"])).unwrap(), None);
        assert!(parse_copy_job_args(&s(&["--copy-job", "copy", "/tmp"])).is_err());
        assert!(parse_copy_job_args(&s(&["--copy-job", "delete", "/tmp", "/tmp/a"])).is_err());

        let parsed_copy = parse_copy_job_args(&s(&[
            "--copy-job",
            "copy",
            "/tmp/dst",
            "/tmp/a.txt",
            "/tmp/b.txt",
        ]))
        .unwrap()
        .expect("copy job cli");
        assert_eq!(parsed_copy.kind, JobKind::Copy);
        assert_eq!(parsed_copy.dest, PathBuf::from("/tmp/dst"));
        assert_eq!(
            parsed_copy.sources,
            vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.txt")]
        );

        let parsed_move = parse_copy_job_args(&s(&["--copy-job", "MOVE", "/tmp/dst", "/tmp/a.txt"]))
            .unwrap()
            .expect("move job cli");
        assert_eq!(parsed_move.kind, JobKind::Move);

        // 2. End-to-end headless Copy, conflict KeepBoth, same-folder Move no-op, cross-folder Move
        let root = PathBuf::from(format!("/tmp/nfua-explorer-test-copyjob-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        let move_dir = root.join("moved");
        fs::create_dir_all(src_dir.join("nested")).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        fs::create_dir_all(&move_dir).unwrap();

        let f1 = src_dir.join("alpha.txt");
        let f2 = src_dir.join("nested/beta.txt");
        fs::write(&f1, b"alpha payload").unwrap();
        fs::write(&f2, b"beta payload").unwrap();

        // Copy file + folder cleanly
        let copy_cli = CopyJobCli {
            kind: JobKind::Copy,
            dest: dst_dir.clone(),
            sources: vec![f1.clone(), src_dir.join("nested")],
        };
        assert!(run_copy_job_cli(&copy_cli, false).is_ok());
        assert_eq!(fs::read_to_string(dst_dir.join("alpha.txt")).unwrap(), "alpha payload");
        assert_eq!(fs::read_to_string(dst_dir.join("nested/beta.txt")).unwrap(), "beta payload");
        assert!(f1.is_file());

        // Copy conflict in headless mode creates unique name cleanly
        let copy_again = CopyJobCli {
            kind: JobKind::Copy,
            dest: dst_dir.clone(),
            sources: vec![f1.clone()],
        };
        assert!(run_copy_job_cli(&copy_again, false).is_ok());
        assert_eq!(fs::read_to_string(dst_dir.join("alpha (2).txt")).unwrap(), "alpha payload");

        // Same-folder Move MUST be a no-op (source intact, no "(2)" created)
        let same_move = CopyJobCli {
            kind: JobKind::Move,
            dest: src_dir.clone(),
            sources: vec![f1.clone()],
        };
        assert!(run_copy_job_cli(&same_move, false).is_ok());
        assert!(f1.is_file());
        assert!(!src_dir.join("alpha (2).txt").exists());

        // Cross-folder Move moves cleanly with 0 errors
        let move_cli = CopyJobCli {
            kind: JobKind::Move,
            dest: move_dir.clone(),
            sources: vec![f1.clone()],
        };
        assert!(run_copy_job_cli(&move_cli, false).is_ok());
        assert!(!f1.exists());
        assert_eq!(fs::read_to_string(move_dir.join("alpha.txt")).unwrap(), "alpha payload");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_drive_dialog_flags_and_special_location_targets() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        assert_eq!(startup_action_for(&s(&["--map-drive"])), Some("map_network_drive"));
        assert_eq!(
            startup_action_for(&s(&["--standalone", "--disconnect-drive"])),
            Some("disconnect_network_drive")
        );
        assert_eq!(startup_action_for(&s(&["--standalone", "/tmp"])), None);
        for (arg, want) in [
            ("recent", Location::Recent),
            ("recent:", Location::Recent),
            ("network", Location::Network),
            ("network:", Location::Network),
            ("network:///", Location::Network),
        ] {
            assert_eq!(parse_target_with_drives(arg, false, &[], &[]).0, want, "{arg}");
        }
    }

    #[test]
    fn test_palette_keeps_extreme_accents_readable() {
        for (light, accent) in [(false, "#000000"), (true, "#ffffff"), (false, "#0078d7"), (true, "#00b7c3")] {
            let pal = ExplorerPalette::for_mode(light, accent);
            assert!(theme::contrast_ratio_rgb(pal.accent, pal.dialog) >= 3.5, "{accent} light={light}");
            assert_eq!(pal.on_accent, theme::contrast_ink(pal.accent));
        }
    }

    #[test]
    fn test_checksum_job_runs_off_thread() {
        let p = env::temp_dir().join(format!("nfua-explorer-sum-{}", std::process::id()));
        fs::write(&p, b"abc").unwrap();
        let job = fs_ops::ChecksumJob::start(&p, "md5");
        let t0 = Instant::now();
        let sum = loop {
            if let Some(res) = job.poll() {
                break res.unwrap();
            }
            assert!(t0.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(sum, "900150983cd24fb0d6963f7d28e17f72");
        let _ = fs::remove_file(&p);
    }
}
