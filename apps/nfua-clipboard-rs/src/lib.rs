//! `nfua-clipboard-rs`: 1:1 Drop-in Rust XFixes Clipboard History Manager & Searchable Flyout.
//!
//! - Zero-polling X11 `XFixesSelectSelectionInput` clipboard monitor + clipboard survival
//!   (reclaims `CLIPBOARD` with newest non-secret item when the original owner exits).
//! - 100% disk-format compatible with `nfua-clipboard/store.py` (`~/.local/share/nfua/clipboard/`
//!   `index.json`, `.bak`, `data/<id>/f<n>`, `data/<id>/thumb.png`, restorable `cleared/`).
//! - 1:1 `popup.py` Dark/Light geometry (`360x520` max logical px, dynamic height, rounded cards,
//!   keyboard focus ring, image thumbnails, file lists, pin/more/search glyphs, `1..9` quick-paste
//!   hints, thin/wide draggable scrollbar, live Latin + Ukrainian Cyrillic filter).
//! - Zero-flicker MIT-SHM (`BackPixmap::NONE` + `ShmSurface::present`), immediate SHM & cache
//!   release + `malloc_trim(0)` on hide (`< 6 MB` RSS when hidden).
//! - Shared `nfua_common_rs` toolkit: `window_geom`, `xcursor`, `wheel`, `clipboard`, `dialogs`,
//!   `context_menu`, `x11` RAII `KeyboardGrabGuard` + `PointerGrabGuard`, fail-closed `lockwatch`.

mod emoji;
mod emoji_data;
mod placement;
mod render;
mod store;
mod tray;

use std::env;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, create_popup_window, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN,
    XK_END, XK_ESCAPE, XK_HOME, XK_RETURN, XK_SPACE, XK_UP,
};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::theme::{self, FontSmoothing, ThemeCache, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, WindowGeomStore};
use nfua_common_rs::x11::{KeyboardGrabGuard, PointerGrabGuard};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt, SK, SO};
use x11rb::protocol::xfixes::{self, SelectionEventMask};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ClipOrdering, ConfigureWindowAux, ConnectionExt, EventMask, KeyButMask,
    Rectangle, StackMode, Window,
};
use x11rb::protocol::xtest;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::emoji::{render_emoji_picker, EmojiHit, EmojiPickerState, EMOJI_H, EMOJI_W};
use crate::placement::{compute_flyout_pos, effective_workarea, save_flyout_geom};
use crate::render::{
    render_popup, sc, FilterTab, HitTarget, PopupLayout, RenderState, ThumbCache, DRAG_START,
    HEAD_H, POPUP_W,
};
use crate::store::{ClipStore, ItemKind};
use crate::tray::{ClipboardBusSnapshot, ClipboardTray, TrayAction};

const APP: &str = "nfua-clipboard";
const ID: &str = "clipboard";

const XK_BACKSPACE: u32 = 0xff08;
const XK_TAB: u32 = 0xff09;
const XK_LEFT: u32 = 0xff51;
const XK_RIGHT: u32 = 0xff53;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_MENU: u32 = 0xff67;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_F1: u32 = 0xffbe;
const XK_F10: u32 = 0xffc7;
const XK_INSERT: u32 = 0xff63;
const XK_CONTROL_L: u32 = 0xffe3;
const XK_SHIFT_L: u32 = 0xffe1;
const XK_SHIFT_R: u32 = 0xffe2;
const XK_ALT_L: u32 = 0xffe9;
const XK_ALT_R: u32 = 0xffea;
const XK_SUPER_L: u32 = 0xffeb;
const XK_SUPER_R: u32 = 0xffec;
const XK_ISO_LEVEL3_SHIFT: u32 = 0xfe03;
const XK_T: u32 = 0x0074;
const XK_V: u32 = 0x0076;

const RELEASE_BEFORE_PASTE: &[u32] = &[
    XK_SUPER_L,
    XK_SUPER_R,
    XK_ALT_L,
    XK_ALT_R,
    XK_ISO_LEVEL3_SHIFT,
    XK_SHIFT_L,
    XK_SHIFT_R,
    XK_RETURN,
    XK_KP_ENTER,
    XK_V,
    XK_INSERT,
];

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

fn socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_CLIPBOARD_SERVER") {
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
    if let Ok(s) = env::var("NFUA_CLIPBOARD_CONFIG") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    paths::app_dir(XdgKind::Config, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(ID))
        .join("clipboard.json")
}

fn data_dir() -> PathBuf {
    paths::app_dir(XdgKind::Data, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Data).join("nfua").join(ID))
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "history_size",
        KeySpec::int(25, 1, 500, "unpinned items kept"),
    );
    t.insert(
        "pinned_limit",
        KeySpec::int(100, 1, 500, "most items that can be pinned"),
    );
    t.insert(
        "size_budget_mb",
        KeySpec::int(256, 16, 4096, "disk budget of all unpinned items, in MB"),
    );
    t.insert(
        "persistence",
        KeySpec::bool(true, "keep unpinned history across daemon restarts"),
    );
    t.insert(
        "excluded_apps",
        KeySpec::Names {
            default: Vec::new(),
            most: 64,
            max_len: 128,
            help: "window classes whose copies are not recorded".into(),
        },
    );
    t.insert(
        "position",
        KeySpec::word(
            "tray",
            &["tray", "screen", "window", "mouse"],
            "where the flyout opens",
        ),
    );
    t.insert(
        "emoji_position",
        KeySpec::word(
            "mouse",
            &["tray", "screen", "window", "mouse"],
            "where the emoji and symbol picker opens",
        ),
    );
    t
}

fn rss_kb() -> u64 {
    let Ok(txt) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(val) = rest.split_whitespace().next().and_then(|s| s.parse().ok()) {
                return val;
            }
        }
    }
    0
}

// ---------------------------------------------------------------------------
// Extra X11 Atoms beyond ClipboardManager (secrets, cut, window type)
// ---------------------------------------------------------------------------

struct ExtraAtoms {
    secret_hint: Atom,
    secret_hint_app: Atom,
    kde_cut: Atom,
    gnome_copied: Atom,
    net_active_window: Atom,
    net_wm_window_type: Atom,
    net_wm_window_type_desktop: Atom,
}

impl ExtraAtoms {
    fn intern(conn: &RustConnection) -> Result<Self, String> {
        let intern = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("{e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("{e}"))
        };
        Ok(Self {
            secret_hint: intern(b"x-kde-passwordManagerHint")?,
            secret_hint_app: intern(b"application/x-kde-passwordManagerHint")?,
            kde_cut: intern(b"application/x-kde-cutselection")?,
            gnome_copied: intern(b"x-special/gnome-copied-files")?,
            net_active_window: intern(b"_NET_ACTIVE_WINDOW")?,
            net_wm_window_type: intern(b"_NET_WM_WINDOW_TYPE")?,
            net_wm_window_type_desktop: intern(b"_NET_WM_WINDOW_TYPE_DESKTOP")?,
        })
    }
}

fn active_window(conn: &RustConnection, root: Window, active_atom: Atom) -> Window {
    conn.get_property(false, root, active_atom, AtomEnum::ANY, 0, 2)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 32)
        .and_then(|r| r.value32().and_then(|mut it| it.next()))
        .unwrap_or(0)
}

fn focused_wm_classes(conn: &RustConnection, root: Window, active_atom: Atom) -> Vec<String> {
    let win = active_window(conn, root, active_atom);
    if win == 0 {
        return Vec::new();
    }
    conn.get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::ANY, 0, 256)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 8 && !r.value.is_empty())
        .map(|r| {
            String::from_utf8_lossy(&r.value)
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(str::to_lowercase)
                .collect()
        })
        .unwrap_or_default()
}

fn read_clipboard_targets(
    conn: &RustConnection,
    win: Window,
    clip: &ClipboardManager,
) -> Vec<Atom> {
    let Some(bytes) = clip.read_target(conn, win, false, clip.targets, Duration::from_millis(220))
    else {
        return Vec::new();
    };
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn any_release_key_held(conn: &RustConnection, phys: &PhysicalKeys) -> bool {
    let Ok(Ok(km)) = conn.query_keymap().map(|c| c.reply()) else {
        return false;
    };
    for &ks in RELEASE_BEFORE_PASTE {
        if let Some(kc) = phys.code_for_keysym(ks) {
            let byte = km.keys[(kc / 8) as usize];
            if (byte & (1 << (kc % 8))) != 0 {
                return true;
            }
        }
    }
    false
}

/// Convert an X11 KeyPress `(keycode, state)` to a printable Unicode character,
/// supporting both ASCII/Latin and Ukrainian Cyrillic X11 keysyms across XKB groups.
fn decode_keysym_char(conn: &RustConnection, kc: u8, state: KeyButMask) -> Option<char> {
    let min_kc = conn.setup().min_keycode;
    if kc < min_kc {
        return None;
    }
    let rep = conn.get_keyboard_mapping(kc, 1).ok()?.reply().ok()?;
    let per = rep.keysyms_per_keycode as usize;
    if per == 0 || rep.keysyms.is_empty() {
        return None;
    }
    let shift = state.contains(KeyButMask::SHIFT);
    let caps = state.contains(KeyButMask::LOCK);
    let group = ((u16::from(state) >> 13) & 3) as usize;
    let base_col = if group * 2 < per && rep.keysyms.get(group * 2).copied().unwrap_or(0) != 0 {
        group * 2
    } else {
        0
    };
    let mut sym = rep.keysyms.get(base_col).copied().unwrap_or(0);
    if shift {
        let shifted = rep.keysyms.get(base_col + 1).copied().unwrap_or(0);
        if shifted != 0 {
            sym = shifted;
        }
    }
    let ch = keysym_to_char(sym)?;
    if caps && !shift && ch.is_alphabetic() {
        ch.to_uppercase().next().or(Some(ch))
    } else {
        Some(ch)
    }
}

fn keysym_to_char(sym: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&sym) {
        return char::from_u32(sym);
    }
    if (0x0100_0000..=0x0110_ffff).contains(&sym) {
        return char::from_u32(sym - 0x0100_0000);
    }
    // Legacy X11 Cyrillic keysyms (Ukrainian + Russian)
    let c = match sym {
        0x06a3 => 'ё',
        0x06a4 => 'є',
        0x06a6 => 'і',
        0x06a7 => 'ї',
        0x06ad => 'ґ',
        0x06b3 => 'Ё',
        0x06b4 => 'Є',
        0x06b6 => 'І',
        0x06b7 => 'Ї',
        0x06bd => 'Ґ',
        0x06c0 => 'ю',
        0x06c1 => 'а',
        0x06c2 => 'б',
        0x06c3 => 'ц',
        0x06c4 => 'д',
        0x06c5 => 'е',
        0x06c6 => 'ф',
        0x06c7 => 'г',
        0x06c8 => 'х',
        0x06c9 => 'и',
        0x06ca => 'й',
        0x06cb => 'к',
        0x06cc => 'л',
        0x06cd => 'м',
        0x06ce => 'н',
        0x06cf => 'о',
        0x06d0 => 'п',
        0x06d1 => 'я',
        0x06d2 => 'р',
        0x06d3 => 'с',
        0x06d4 => 'т',
        0x06d5 => 'у',
        0x06d6 => 'ж',
        0x06d7 => 'в',
        0x06d8 => 'ь',
        0x06d9 => 'ы',
        0x06da => 'з',
        0x06db => 'ш',
        0x06dc => 'э',
        0x06dd => 'щ',
        0x06de => 'ч',
        0x06df => 'ъ',
        0x06e0 => 'Ю',
        0x06e1 => 'А',
        0x06e2 => 'Б',
        0x06e3 => 'Ц',
        0x06e4 => 'Д',
        0x06e5 => 'Е',
        0x06e6 => 'Ф',
        0x06e7 => 'Г',
        0x06e8 => 'Х',
        0x06e9 => 'И',
        0x06ea => 'Й',
        0x06eb => 'К',
        0x06ec => 'Л',
        0x06ed => 'М',
        0x06ee => 'Н',
        0x06ef => 'О',
        0x06f0 => 'П',
        0x06f1 => 'Я',
        0x06f2 => 'Р',
        0x06f3 => 'С',
        0x06f4 => 'Т',
        0x06f5 => 'У',
        0x06f6 => 'Ж',
        0x06f7 => 'В',
        0x06f8 => 'Ь',
        0x06f9 => 'Ы',
        0x06fa => 'З',
        0x06fb => 'Ш',
        0x06fc => 'Э',
        0x06fd => 'Щ',
        0x06fe => 'Ч',
        0x06ff => 'Ъ',
        _ => return None,
    };
    Some(c)
}

// ---------------------------------------------------------------------------
// RAII Flyout Grabs (Keyboard + Pointer — compile-time leak-proof!)
// ---------------------------------------------------------------------------

struct FlyoutGrabs<'a> {
    kbd: Option<KeyboardGrabGuard<'a, RustConnection>>,
    ptr: Option<PointerGrabGuard<'a, RustConnection>>,
}

impl<'a> FlyoutGrabs<'a> {
    fn acquire(conn: &'a RustConnection, win: Window) -> Self {
        let mut kbd = None;
        // Retry briefly if hotkey daemon still holds keyboard grab while shortcut releases
        for attempt in 0..8 {
            if let Ok(Some(g)) = KeyboardGrabGuard::acquire(conn, win, true) {
                kbd = Some(g);
                break;
            }
            if attempt < 7 {
                std::thread::sleep(Duration::from_millis(12));
            }
        }
        let ptr_mask =
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let ptr = PointerGrabGuard::acquire(conn, win, true, ptr_mask)
            .ok()
            .flatten();
        Self { kbd, ptr }
    }

    fn has_kbd(&self) -> bool {
        self.kbd.is_some()
    }

    fn has_ptr(&self) -> bool {
        self.ptr.is_some()
    }
}

// ---------------------------------------------------------------------------
// Unified Flyout Runtime (shared by --daemon and --standalone)
// ---------------------------------------------------------------------------

#[inline]
fn smoothing_to_text_mode(s: FontSmoothing) -> nfua_common_rs::text::TextMode {
    match s {
        FontSmoothing::Off => nfua_common_rs::text::TextMode::HardPixel,
        FontSmoothing::On => nfua_common_rs::text::TextMode::Smooth,
    }
}

/// Apply an X11 `SHAPE` rounded-rect bounding mask (or full rect when `radius == 0`)
/// so Modern floating popups have crisp rounded corners even on uncomposited X11.
fn apply_rounded_shape(conn: &RustConnection, win: Window, w: i32, h: i32, radius: i32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.clamp(0, (w.min(h) / 2).max(0));
    if r == 0 {
        let rect = Rectangle {
            x: 0,
            y: 0,
            width: w as u16,
            height: h as u16,
        };
        let _ = conn.shape_rectangles(
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::YX_BANDED,
            win,
            0,
            0,
            &[rect],
        );
        return;
    }
    let mut rects = Vec::with_capacity((r as usize) * 2 + 1);
    let rf = r as f32;
    for y in 0..r {
        let dy = rf - (y as f32 + 0.5);
        let inset = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).ceil() as i32;
        let x0 = inset.clamp(0, w / 2);
        let rw = (w - 2 * x0).max(1);
        rects.push(Rectangle {
            x: x0 as i16,
            y: y as i16,
            width: rw as u16,
            height: 1,
        });
    }
    let mid_h = h - 2 * r;
    if mid_h > 0 {
        rects.push(Rectangle {
            x: 0,
            y: r as i16,
            width: w as u16,
            height: mid_h as u16,
        });
    }
    for y in (h - r).max(r)..h {
        let dy = (y as f32 + 0.5) - (h as f32 - rf);
        let inset = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).ceil() as i32;
        let x0 = inset.clamp(0, w / 2);
        let rw = (w - 2 * x0).max(1);
        rects.push(Rectangle {
            x: x0 as i16,
            y: y as i16,
            width: rw as u16,
            height: 1,
        });
    }
    let _ = conn.shape_rectangles(
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::YX_BANDED,
        win,
        0,
        0,
        &rects,
    );
}

struct FlyoutState {
    shown: bool,
    emoji_mode: bool,
    filter: String,
    tab: FilterTab,
    selected: usize,
    kb_focus: bool,
    scroll: i32,
    hover: Option<HitTarget>,
    pressed: Option<HitTarget>,
    sb_hover: bool,
    /// `(press_y, scroll_at_press, scroll_px_per_thumb_px)`
    sb_drag: Option<(i32, i32, f64)>,
    /// `(press_y, scroll_at_press)` for drag-to-scroll
    content_press: Option<(i32, i32)>,
    content_drag: bool,
    win_x: i32,
    win_y: i32,
    win_w: i32,
    win_h: i32,
    last_shape: Option<(i32, i32, i32)>,
    prev_window: Window,
    open_ms: f64,
    captures: u64,
    pastes: u64,
    restores: u64,
    no_restore: bool,
    layout: PopupLayout,
}

fn load_item_into_clipboard(
    conn: &RustConnection,
    owner_win: Window,
    clip: &mut ClipboardManager,
    store: &ClipStore,
    idx: usize,
    plain: bool,
) -> bool {
    let Some(it) = store.items.get(idx) else {
        return false;
    };
    if plain {
        if let Some(txt) = store.read_plain_text(it) {
            clip.set_text(conn, owner_win, txt);
            return true;
        }
    }
    let fmts = store.read_formats(it);
    if fmts.is_empty() {
        return false;
    }
    match it.kind {
        ItemKind::Image => {
            if let Some((_, png)) = fmts.iter().find(|(m, _)| m == "image/png") {
                clip.set_png(conn, owner_win, png.clone());
                return true;
            }
            if let Some((_, bytes)) = fmts.iter().find(|(m, _)| m.starts_with("image/")) {
                clip.set_png(conn, owner_win, bytes.clone());
                return true;
            }
            false
        }
        ItemKind::Files => {
            if let Some((_, uris)) = fmts.iter().find(|(m, _)| m == "text/uri-list") {
                let s = String::from_utf8_lossy(uris).into_owned();
                clip.set_uri_list(conn, owner_win, s);
                return true;
            }
            if let Some(txt) = store.read_plain_text(it) {
                clip.set_text(conn, owner_win, txt);
                return true;
            }
            false
        }
        ItemKind::Text => {
            let plain_txt = fmts
                .iter()
                .find(|(m, _)| m == "text/plain")
                .map(|(_, b)| String::from_utf8_lossy(b).into_owned());
            let html_txt = fmts
                .iter()
                .find(|(m, _)| m == "text/html")
                .map(|(_, b)| String::from_utf8_lossy(b).into_owned());
            match (plain_txt, html_txt) {
                (Some(p), Some(h)) => {
                    clip.set_rich(conn, owner_win, p, h);
                    true
                }
                (Some(p), None) => {
                    clip.set_text(conn, owner_win, p);
                    true
                }
                (None, Some(h)) => {
                    let stripped = store::strip_html_plain(&h);
                    clip.set_rich(conn, owner_win, stripped, h);
                    true
                }
                (None, None) => false,
            }
        }
    }
}

fn send_xtest_paste(
    conn: &RustConnection,
    root: Window,
    phys: &PhysicalKeys,
    target: Window,
    active_atom: Atom,
    test_mode: bool,
) -> bool {
    if paths::in_automation() || test_mode {
        return false;
    }
    // Wait briefly until trigger/modifier keys are physically released
    let dl = Instant::now() + Duration::from_millis(900);
    while any_release_key_held(conn, phys) && Instant::now() < dl {
        std::thread::sleep(Duration::from_millis(5));
    }
    if target != 0 && active_window(conn, root, active_atom) != target {
        window_geom::raise_and_activate(conn, root, target);
        let fdl = Instant::now() + Duration::from_millis(300);
        while active_window(conn, root, active_atom) != target && Instant::now() < fdl {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if let (Some(ctrl), Some(v)) = (
        phys.code_for_keysym(XK_CONTROL_L),
        phys.code_for_keysym(XK_V),
    ) {
        let _ = xtest::fake_input(conn, xproto::KEY_PRESS_EVENT, ctrl, 0, root, 0, 0, 0);
        let _ = xtest::fake_input(conn, xproto::KEY_PRESS_EVENT, v, 0, root, 0, 0, 0);
        let _ = xtest::fake_input(conn, xproto::KEY_RELEASE_EVENT, v, 0, root, 0, 0, 0);
        let _ = xtest::fake_input(conn, xproto::KEY_RELEASE_EVENT, ctrl, 0, root, 0, 0, 0);
        let _ = conn.sync();
        return true;
    }
    false
}

fn capture_from_clipboard(
    conn: &RustConnection,
    root: Window,
    owner_win: Window,
    clip: &ClipboardManager,
    extra: &ExtraAtoms,
    store: &mut ClipStore,
    settings: &Map<String, Value>,
) -> bool {
    // Check excluded_apps
    let excluded: Vec<String> = settings
        .get("excluded_apps")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_lowercase))
                .collect()
        })
        .unwrap_or_default();
    if !excluded.is_empty() {
        let cls = focused_wm_classes(conn, root, extra.net_active_window);
        if cls.iter().any(|c| excluded.contains(c)) {
            return false;
        }
    }

    let targets = read_clipboard_targets(conn, owner_win, clip);
    // Secret password-manager skip (cannot be turned off)
    for hint_atom in [extra.secret_hint, extra.secret_hint_app] {
        if targets.contains(&hint_atom) {
            if let Some(val) = clip.read_target(conn, owner_win, false, hint_atom, Duration::from_millis(150)) {
                let s = String::from_utf8_lossy(&val);
                if s.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0')
                    .eq_ignore_ascii_case("secret")
                {
                    return false;
                }
            }
        }
    }

    // 1. Files (`text/uri-list` of `file://` URIs)
    if targets.contains(&clip.text_uri_list) {
        if let Some(uri_bytes) = clip.read_target(
            conn,
            owner_win,
            false,
            clip.text_uri_list,
            Duration::from_millis(300),
        ) {
            let mut extra_fmts = Vec::new();
            let mut cut = false;
            if targets.contains(&extra.kde_cut) {
                if let Some(v) =
                    clip.read_target(conn, owner_win, false, extra.kde_cut, Duration::from_millis(120))
                {
                    if String::from_utf8_lossy(&v).trim() == "1" {
                        cut = true;
                    }
                    extra_fmts.push(("application/x-kde-cutselection".into(), v));
                }
            }
            if targets.contains(&extra.gnome_copied) {
                if let Some(v) = clip.read_target(
                    conn,
                    owner_win,
                    false,
                    extra.gnome_copied,
                    Duration::from_millis(120),
                ) {
                    if v.starts_with(b"cut") {
                        cut = true;
                    }
                    extra_fmts.push(("x-special/gnome-copied-files".into(), v));
                }
            }
            if store.add_files(&uri_bytes, cut, extra_fmts) {
                return true;
            }
        }
    }

    // 2. Text (`UTF8_STRING` / `text/plain;charset=utf-8` / `text/plain` / `STRING`, optional `text/html`)
    let has_text_target = targets.is_empty()
        || targets.contains(&clip.utf8_string)
        || targets.contains(&clip.text_plain_utf8)
        || targets.contains(&clip.text_plain)
        || targets.contains(&Atom::from(AtomEnum::STRING));
    if has_text_target {
        if let Some(txt) = clip.read_text(conn, owner_win, false, Duration::from_millis(450)) {
            if !txt.trim().is_empty() {
                let html = if targets.contains(&clip.text_html) {
                    clip.read_target(conn, owner_win, false, clip.text_html, Duration::from_millis(250))
                } else {
                    None
                };
                return store.add_text_with_html(&txt, html.as_deref());
            }
        }
    }

    // 3. PNG image (`image/png`)
    if targets.contains(&clip.image_png) {
        if let Some(png_bytes) = clip.read_target(
            conn,
            owner_win,
            false,
            clip.image_png,
            Duration::from_millis(1200),
        ) {
            return store.add_image_png(&png_bytes);
        }
    }

    false
}

fn show_about(
    conn: &RustConnection,
    screen_num: usize,
    pop_win: Window,
    text_engine: &mut Option<TextEngine>,
    scale: f32,
    light: bool,
    repaint_host: &mut dyn FnMut(),
) {
    let Some(eng) = text_engine.as_mut() else {
        return;
    };
    let info = AboutInfo {
        app_name: "Clipboard",
        version: env!("CARGO_PKG_VERSION"),
        summary: "Instant XFixes clipboard history manager with live search, pinning, image previews, and file paste.",
        bullets: &[
            "Records text, PNG pictures, and copied files atomically to disk",
            "Skips password-manager secret hints and excluded window classes",
            "Survives source-app exit by keeping the newest item on CLIPBOARD",
            "Zero-flicker 200% HiDPI rendering and < 6 MB idle memory when hidden",
        ],
        shortcuts: &[
            ("Win+V / Insert", "Open clipboard history"),
            ("Up / Down / PgUp / PgDn", "Select history card"),
            ("Enter / Space / Click", "Paste selected item"),
            ("Shift+Enter / Shift+Click", "Paste as plain text"),
            ("1 - 9", "Quick-paste visible card"),
            ("Type / Backspace", "Live search filter"),
            ("Delete", "Delete selected card"),
            ("Menu / Shift+F10 / Right-click", "Card options menu"),
            ("F1", "About Clipboard"),
            ("Esc", "Close flyout"),
        ],
        footer: "NFUA OS Desktop",
    };
    dialogs::show_about_dialog(conn, screen_num, pop_win, eng, scale, light, &info, repaint_host);
}

#[allow(clippy::too_many_arguments)]
fn open_card_menu(
    conn: &RustConnection,
    screen_num: usize,
    text_engine: &mut Option<TextEngine>,
    icons: &mut IconLoader,
    store: &mut ClipStore,
    item_idx: usize,
    root_x: i32,
    root_y: i32,
    scale: f32,
    light: bool,
    repaint_host: &mut dyn FnMut(),
) -> Option<String> {
    let eng = text_engine.as_mut()?;
    let it = store.items.get(item_idx)?.clone();
    let mut items = Vec::new();
    items.push(MenuItem::action("delete", "Delete"));
    items.push(
        MenuItem::action("pin", if it.pinned { "Unpin" } else { "Pin" })
            .with_enabled(it.pinned || store.can_pin()),
    );
    if it.kind == ItemKind::Image {
        let found = store.find_screenshot_file(item_idx);
        let label = if found.is_some() {
            "Copy file location"
        } else {
            "Copy file location (not in Screenshots)"
        };
        items.push(MenuItem::action("copy_path", label).with_enabled(found.is_some()));
    }
    items.push(MenuItem::action("clear", "Clear all").with_enabled(store.has_unpinned()));
    if matches!(it.kind, ItemKind::Text | ItemKind::Files) {
        items.push(MenuItem::action("paste_plain", "Paste as plain text"));
    }
    context_menu::show_context_menu_with_expose(
        conn,
        screen_num,
        eng,
        icons,
        &items,
        root_x,
        root_y,
        scale,
        None,
        Some(light),
        Some(repaint_host),
    )
}

fn build_bus_snapshot(store: &ClipStore, current_text: String) -> ClipboardBusSnapshot {
    let ordered = store.ordered_indices("");
    let mut previews = Vec::with_capacity(ordered.len());
    let mut full_texts = Vec::with_capacity(ordered.len());
    for i in ordered {
        if let Some(it) = store.items.get(i) {
            let short: String = it.preview.chars().take(120).collect();
            previews.push(short);
            full_texts.push(
                store
                    .read_plain_text(it)
                    .unwrap_or_else(|| it.preview.clone()),
            );
        }
    }
    let cur = if !current_text.is_empty() {
        current_text
    } else {
        full_texts.first().cloned().unwrap_or_default()
    };
    ClipboardBusSnapshot {
        current_text: cur,
        previews,
        full_texts,
    }
}

fn run_runtime(
    start_shown: bool,
    start_emoji: bool,
    standalone: bool,
    shot_path: Option<PathBuf>,
) -> i32 {
    shm_surface::configure_glibc_allocator();
    install_signals();

    let sock = socket_path();
    let _lock = if standalone {
        None
    } else {
        match InstanceLock::acquire_app(APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                if start_shown {
                    let _ = ipc::ask(&sock, "SHOW", Duration::from_secs(3));
                }
                return 0;
            }
            Err(e) => {
                eprintln!("nfua-clipboard: lock error: {e}");
                return 1;
            }
        }
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-clipboard: X11 connect failed: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;

    let mut clip = match ClipboardManager::new(&conn) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-clipboard: clipboard atoms: {e}");
            return 1;
        }
    };
    let extra = match ExtraAtoms::intern(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("nfua-clipboard: extra atoms: {e}");
            return 1;
        }
    };

    if !standalone {
        let _ = xfixes::query_version(&conn, 5, 0)
            .ok()
            .and_then(|c| c.reply().ok());
        let _ = xfixes::select_selection_input(
            &conn,
            root,
            clip.clipboard,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        );
        let _ = conn.flush();
    }

    let scale = detect_scale_strict(Some(&conn), screen_num);
    let phys_keys = PhysicalKeys::from_connection(&conn);
    let keys = key_table();
    let cfg_path = config_path();
    let mut settings = keys.effective(&config::read(&cfg_path));
    let data_root = data_dir();
    let geom_store = WindowGeomStore::for_app(APP).ok();

    let mut store = ClipStore::open(
        data_root.clone(),
        settings
            .get("history_size")
            .and_then(Value::as_u64)
            .unwrap_or(25) as usize,
        settings
            .get("pinned_limit")
            .and_then(Value::as_u64)
            .unwrap_or(100) as usize,
        settings
            .get("size_budget_mb")
            .and_then(Value::as_u64)
            .unwrap_or(256) as usize,
    );

    if !standalone && settings.get("persistence").and_then(Value::as_bool) == Some(false) {
        store.clear_unpinned();
    }

    let init_w = sc(POPUP_W, scale).max(1) as u16;
    let init_h = sc(HEAD_H + 110, scale).max(1) as u16;
    let pop_mask = EventMask::EXPOSURE
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::STRUCTURE_NOTIFY;
    let (pop_win, pop_gc) = match create_popup_window(&conn, screen_num, 0, 0, init_w, init_h, pop_mask)
    {
        Ok(w) => w,
        Err(e) => {
            eprintln!("nfua-clipboard: create popup: {e}");
            return 1;
        }
    };
    window_geom::set_window_title(&conn, pop_win, "Clipboard");
    window_geom::set_wm_class(&conn, pop_win, APP, "Clipboard");

    let (owner_win, _) = match create_popup_window(
        &conn,
        screen_num,
        -10,
        -10,
        1,
        1,
        EventMask::PROPERTY_CHANGE,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("nfua-clipboard: create owner win: {e}");
            return 1;
        }
    };

    let mut server = if standalone {
        None
    } else {
        match LineServer::bind(&sock) {
            Ok(Some(s)) => Some(s),
            Ok(None) => return 0,
            Err(e) => {
                eprintln!("nfua-clipboard: bind socket: {e}");
                return 1;
            }
        }
    };

    let has_shape = shape::query_version(&conn)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();

    let mut watcher = FileWatcher::new(&[
        theme::theme_file(),
        theme::fonts_file(),
        cfg_path.clone(),
    ])
    .ok();

    let mut theme_cache = ThemeCache::new();
    // Lazy UI resources: keep background XFixes monitor ultra-lean (< 5 MB RSS when hidden!)
    let mut text_engine: Option<TextEngine> = None;
    let mut surface = ShmSurface::new(&conn);
    let mut thumbs = ThumbCache::new();
    let mut icons = IconLoader::new();
    let mut cursors: Option<CursorManager> = None;
    let mut wheel = WheelCoalescer::new();
    let mut grabs: Option<FlyoutGrabs<'_>> = None;

    let wa = effective_workarea(&conn, screen_num);
    let init_layout = PopupLayout::build(
        &store,
        "",
        FilterTab::All,
        &mut text_engine,
        scale,
        wa.height,
        theme_cache.ui_style().is_modern(),
    );
    let emoji_cfg_dir = cfg_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| paths::xdg_base(XdgKind::Config).join("nfua").join(ID));
    let mut emoji_st = EmojiPickerState::open(emoji_cfg_dir);

    let mut st = FlyoutState {
        shown: false,
        emoji_mode: false,
        filter: String::new(),
        tab: FilterTab::All,
        selected: 0,
        kb_focus: true,
        scroll: 0,
        hover: None,
        pressed: None,
        sb_hover: false,
        sb_drag: None,
        content_press: None,
        content_drag: false,
        win_x: 0,
        win_y: 0,
        win_w: init_layout.width,
        win_h: init_layout.height,
        last_shape: None,
        prev_window: 0,
        open_ms: 0.0,
        captures: 0,
        pastes: 0,
        restores: 0,
        no_restore: false,
        layout: init_layout,
    };

    let test_mode = standalone
        || env::var("NFUA_CLIPBOARD_TEST").as_deref() == Ok("1")
        || env::var("NFUA_COMMON_RESTART_TEST")
            .map(|v| !v.is_empty())
            .unwrap_or(false);

    // Helper: hide popup and drop SHM + caches immediately (< 6 MB idle RSS!)
    let hide_popup = |conn: &RustConnection,
                      surface: &mut ShmSurface,
                      thumbs: &mut ThumbCache,
                      icons: &mut IconLoader,
                      cursors: &mut Option<CursorManager>,
                      grabs: &mut Option<FlyoutGrabs<'_>>,
                      st: &mut FlyoutState| {
        grabs.take();
        if let Some(ref mut cm) = cursors {
            cm.set(conn, pop_win, CursorKind::Arrow);
        }
        if st.shown {
            if !st.emoji_mode {
                if let Some(ref gs) = geom_store {
                    save_flyout_geom(gs, st.win_x, st.win_y, st.win_w as u32, st.win_h as u32, scale);
                }
            }
            let _ = conn.unmap_window(pop_win);
            let _ = conn.flush();
            st.shown = false;
        }
        st.emoji_mode = false;
        st.filter.clear();
        st.tab = FilterTab::All;
        st.hover = None;
        st.pressed = None;
        st.sb_hover = false;
        st.sb_drag = None;
        st.content_press = None;
        st.content_drag = false;
        thumbs.clear();
        icons.clear();
        surface.release(conn);
        shm_surface::trim_heap();
    };

    // Helper: rebuild layout, resize surface & window if height changed, render, and present
    let paint_now = |conn: &RustConnection,
                     surface: &mut ShmSurface,
                     text_engine: &mut Option<TextEngine>,
                     thumbs: &mut ThumbCache,
                     icons: &mut IconLoader,
                     theme_cache: &mut ThemeCache,
                     store: &ClipStore,
                     emoji_st: &EmojiPickerState,
                     st: &mut FlyoutState,
                     rebuild_layout: bool,
                     keep_top: bool| {
        let theme_changed = theme_cache.refresh();
        let snap = theme_cache.snapshot();
        let light = snap.apps_mode == ThemeMode::Light;
        let ui_style = theme_cache.ui_style();
        let modern = ui_style.is_modern();
        let accent = snap.accent.clone();
        let want_mode = smoothing_to_text_mode(snap.font_smoothing);
        if theme_changed {
            if let Some(ref mut eng) = text_engine {
                eng.set_mode(want_mode);
            }
            if !modern {
                st.tab = FilterTab::All;
            }
        }
        if st.emoji_mode {
            let ew = sc(EMOJI_W, scale);
            let eh = sc(EMOJI_H, scale);
            if st.win_w != ew || st.win_h != eh {
                st.win_w = ew;
                st.win_h = eh;
                let _ = conn.configure_window(
                    pop_win,
                    &ConfigureWindowAux::new().width(ew as u32).height(eh as u32),
                );
            }
            let win_r = if modern {
                ModernTokens::radius_px(14, st.win_w, st.win_h, scale)
            } else {
                0
            };
            if has_shape && st.last_shape != Some((st.win_w, st.win_h, win_r)) {
                apply_rounded_shape(conn, pop_win, st.win_w, st.win_h, win_r);
                st.last_shape = Some((st.win_w, st.win_h, win_r));
            }
            surface.ensure_size(conn, st.win_w as u32, st.win_h as u32);
            render_emoji_picker(surface, text_engine, emoji_st, scale, light, ui_style, &accent);
            let _ = surface.present(conn, pop_win, pop_gc, depth);
            let _ = conn.flush();
            return;
        }
        let rebuild_layout = rebuild_layout || theme_changed || st.layout.modern != modern;
        if rebuild_layout {
            let wa = effective_workarea(conn, screen_num);
            thumbs.prune(store);
            st.layout = PopupLayout::build(
                store,
                &st.filter,
                st.tab,
                text_engine,
                scale,
                wa.height,
                modern,
            );
            let max_sel = st.layout.cards.len().saturating_sub(1);
            st.selected = st.selected.min(max_sel);
            st.scroll = st.scroll.clamp(0, st.layout.max_scroll());
            if st.layout.width != st.win_w || st.layout.height != st.win_h {
                st.win_w = st.layout.width;
                st.win_h = st.layout.height;
                let mut aux = ConfigureWindowAux::new()
                    .width(st.win_w as u32)
                    .height(st.win_h as u32);
                if keep_top {
                    aux = aux.x(st.win_x).y(st.win_y);
                }
                let _ = conn.configure_window(pop_win, &aux);
            }
        }
        let win_r = if modern {
            ModernTokens::radius_px(14, st.win_w, st.win_h, scale)
        } else {
            0
        };
        if has_shape && st.last_shape != Some((st.win_w, st.win_h, win_r)) {
            apply_rounded_shape(conn, pop_win, st.win_w, st.win_h, win_r);
            st.last_shape = Some((st.win_w, st.win_h, win_r));
        }
        surface.ensure_size(conn, st.win_w as u32, st.win_h as u32);
        let rs = RenderState {
            store,
            layout: &st.layout,
            filter: &st.filter,
            tab: st.tab,
            selected: st.selected,
            kb_focus: st.kb_focus,
            scroll: st.scroll,
            hover: st.hover,
            pressed: st.pressed,
            sb_hover: st.sb_hover,
            sb_drag: st.sb_drag.is_some(),
            light,
            modern,
            accent: &accent,
            now_secs: store::now_secs_f64(),
        };
        render_popup(surface, text_engine, thumbs, icons, &rs);
        let _ = surface.present(conn, pop_win, pop_gc, depth);
        let _ = conn.flush();
    };

    // Helper: open flyout at configured placement (paint BEFORE map_window -> zero flash!)
    let show_popup = |surface: &mut ShmSurface,
                      text_engine: &mut Option<TextEngine>,
                      thumbs: &mut ThumbCache,
                      icons: &mut IconLoader,
                      cursors: &mut Option<CursorManager>,
                      wheel: &mut WheelCoalescer,
                      theme_cache: &mut ThemeCache,
                      store: &ClipStore,
                      settings: &Map<String, Value>,
                      st: &mut FlyoutState,
                      take_grabs: bool|
     -> Option<FlyoutGrabs<'_>> {
        if !standalone && lockwatch::is_session_locked() {
            return None;
        }
        let t0 = Instant::now();
        theme_cache.refresh();
        let snap = theme_cache.snapshot();
        let light = snap.apps_mode == ThemeMode::Light;
        let modern = theme_cache.ui_style().is_modern();
        let accent = snap.accent.clone();
        let want_mode = smoothing_to_text_mode(snap.font_smoothing);
        if text_engine.is_none() {
            *text_engine = TextEngine::new(None);
        }
        if let Some(ref mut eng) = text_engine {
            eng.set_mode(want_mode);
        }
        if cursors.is_none() {
            *cursors = Some(CursorManager::new(&conn, screen_num, scale));
        }
        st.prev_window = active_window(&conn, root, extra.net_active_window);
        st.emoji_mode = false;
        st.filter.clear();
        st.tab = FilterTab::All;
        st.selected = 0;
        st.kb_focus = true;
        st.scroll = 0;
        st.hover = None;
        st.pressed = None;
        st.sb_hover = false;
        st.sb_drag = None;
        st.content_press = None;
        st.content_drag = false;
        wheel.reset();

        let wa = effective_workarea(&conn, screen_num);
        st.layout = PopupLayout::build(
            store,
            &st.filter,
            st.tab,
            text_engine,
            scale,
            wa.height,
            modern,
        );
        st.win_w = st.layout.width;
        st.win_h = st.layout.height;
        let pos_mode = settings
            .get("position")
            .and_then(Value::as_str)
            .unwrap_or("tray");
        let (x, y) = compute_flyout_pos(
            &conn,
            screen_num,
            root,
            wa,
            pos_mode,
            st.prev_window,
            extra.net_wm_window_type,
            extra.net_wm_window_type_desktop,
            &data_root,
            geom_store.as_ref(),
            st.win_w,
            st.win_h,
            scale,
        );
        st.win_x = x;
        st.win_y = y;

        let _ = conn.configure_window(
            pop_win,
            &ConfigureWindowAux::new()
                .x(st.win_x)
                .y(st.win_y)
                .width(st.win_w as u32)
                .height(st.win_h as u32)
                .stack_mode(StackMode::ABOVE),
        );

        let win_r = if modern {
            ModernTokens::radius_px(14, st.win_w, st.win_h, scale)
        } else {
            0
        };
        if has_shape && st.last_shape != Some((st.win_w, st.win_h, win_r)) {
            apply_rounded_shape(&conn, pop_win, st.win_w, st.win_h, win_r);
            st.last_shape = Some((st.win_w, st.win_h, win_r));
        }

        surface.ensure_size(&conn, st.win_w as u32, st.win_h as u32);
        let rs = RenderState {
            store,
            layout: &st.layout,
            filter: &st.filter,
            tab: st.tab,
            selected: st.selected,
            kb_focus: st.kb_focus,
            scroll: st.scroll,
            hover: st.hover,
            pressed: st.pressed,
            sb_hover: st.sb_hover,
            sb_drag: false,
            light,
            modern,
            accent: &accent,
            now_secs: store::now_secs_f64(),
        };
        render_popup(surface, text_engine, thumbs, icons, &rs);
        if !st.shown {
            let _ = conn.map_window(pop_win);
            st.shown = true;
        }
        let _ = surface.present(&conn, pop_win, pop_gc, depth);
        st.open_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if take_grabs {
            Some(FlyoutGrabs::acquire(&conn, pop_win))
        } else {
            None
        }
    };

    let show_emoji_popup = |surface: &mut ShmSurface,
                            text_engine: &mut Option<TextEngine>,
                            cursors: &mut Option<CursorManager>,
                            wheel: &mut WheelCoalescer,
                            theme_cache: &mut ThemeCache,
                            settings: &Map<String, Value>,
                            emoji_st: &mut EmojiPickerState,
                            st: &mut FlyoutState,
                            take_grabs: bool|
     -> Option<FlyoutGrabs<'_>> {
        if !standalone && lockwatch::is_session_locked() {
            return None;
        }
        let t0 = Instant::now();
        theme_cache.refresh();
        let snap = theme_cache.snapshot();
        let light = snap.apps_mode == ThemeMode::Light;
        let ui_style = theme_cache.ui_style();
        let modern = ui_style.is_modern();
        let accent = snap.accent.clone();
        let want_mode = smoothing_to_text_mode(snap.font_smoothing);
        if text_engine.is_none() {
            *text_engine = TextEngine::new(None);
        }
        if let Some(ref mut eng) = text_engine {
            eng.set_mode(want_mode);
        }
        if cursors.is_none() {
            *cursors = Some(CursorManager::new(&conn, screen_num, scale));
        }
        st.prev_window = active_window(&conn, root, extra.net_active_window);
        st.emoji_mode = true;
        st.hover = None;
        st.pressed = None;
        st.sb_hover = false;
        st.sb_drag = None;
        st.content_press = None;
        st.content_drag = false;
        wheel.reset();
        emoji_st.reset_on_open();

        let wa = effective_workarea(&conn, screen_num);
        st.win_w = sc(EMOJI_W, scale);
        st.win_h = sc(EMOJI_H, scale);
        let pos_mode = settings
            .get("emoji_position")
            .and_then(Value::as_str)
            .unwrap_or("mouse");
        let (x, y) = compute_flyout_pos(
            &conn,
            screen_num,
            root,
            wa,
            pos_mode,
            st.prev_window,
            extra.net_wm_window_type,
            extra.net_wm_window_type_desktop,
            &data_root,
            None,
            st.win_w,
            st.win_h,
            scale,
        );
        st.win_x = x;
        st.win_y = y;

        let _ = conn.configure_window(
            pop_win,
            &ConfigureWindowAux::new()
                .x(st.win_x)
                .y(st.win_y)
                .width(st.win_w as u32)
                .height(st.win_h as u32)
                .stack_mode(StackMode::ABOVE),
        );
        let win_r = if modern {
            ModernTokens::radius_px(14, st.win_w, st.win_h, scale)
        } else {
            0
        };
        if has_shape && st.last_shape != Some((st.win_w, st.win_h, win_r)) {
            apply_rounded_shape(&conn, pop_win, st.win_w, st.win_h, win_r);
            st.last_shape = Some((st.win_w, st.win_h, win_r));
        }
        surface.ensure_size(&conn, st.win_w as u32, st.win_h as u32);
        render_emoji_picker(surface, text_engine, emoji_st, scale, light, ui_style, &accent);
        if !st.shown {
            let _ = conn.map_window(pop_win);
            st.shown = true;
        }
        let _ = surface.present(&conn, pop_win, pop_gc, depth);
        let _ = conn.flush();
        st.open_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if take_grabs {
            Some(FlyoutGrabs::acquire(&conn, pop_win))
        } else {
            None
        }
    };

    // Standalone `--shot <path>` fast path (renders 200% HiDPI frame, saves PNG, prints JSON, exits)
    if let Some(shot) = shot_path {
        let _ = show_popup(
            &mut surface,
            &mut text_engine,
            &mut thumbs,
            &mut icons,
            &mut cursors,
            &mut wheel,
            &mut theme_cache,
            &store,
            &settings,
            &mut st,
            false,
        );
        if let Some(parent) = shot.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let rc = match surface.save_png(&shot) {
            Ok(()) => {
                let light = theme_cache.snapshot().apps_mode == ThemeMode::Light;
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "open_ms": (st.open_ms * 100.0).round() / 100.0,
                        "width": st.win_w,
                        "height": st.win_h,
                        "items": store.items.len(),
                        "pinned": store.items.iter().filter(|i| i.pinned).count(),
                        "light": light,
                        "ui_style": theme_cache.ui_style().as_str(),
                        "shot": shot.to_string_lossy(),
                    })
                );
                0
            }
            Err(e) => {
                eprintln!("nfua-clipboard: shot failed: {e}");
                1
            }
        };
        hide_popup(
            &conn,
            &mut surface,
            &mut thumbs,
            &mut icons,
            &mut cursors,
            &mut grabs,
            &mut st,
        );
        if let Some(ref mut cm) = cursors {
            cm.release(&conn);
        }
        let _ = conn.destroy_window(pop_win);
        let _ = conn.destroy_window(owner_win);
        let _ = conn.free_gc(pop_gc);
        let _ = conn.flush();
        return rc;
    }

    if start_emoji {
        grabs = show_emoji_popup(
            &mut surface,
            &mut text_engine,
            &mut cursors,
            &mut wheel,
            &mut theme_cache,
            &settings,
            &mut emoji_st,
            &mut st,
            true,
        );
    } else if start_shown || standalone {
        grabs = show_popup(
            &mut surface,
            &mut text_engine,
            &mut thumbs,
            &mut icons,
            &mut cursors,
            &mut wheel,
            &mut theme_cache,
            &store,
            &settings,
            &mut st,
            true,
        );
    }

    let tray = if !standalone && !test_mode && !paths::in_test() {
        ClipboardTray::start(build_bus_snapshot(&store, String::new()))
    } else {
        None
    };

    let sync_dbus_snap = |store: &ClipStore, tray: &Option<ClipboardTray>, cur_txt: String| {
        if let Some(ref tr) = tray {
            tr.update_snapshot(build_bus_snapshot(store, cur_txt));
        }
    };

    let activate_emoji_item = |idx: usize,
                               conn: &RustConnection,
                               clip: &mut ClipboardManager,
                               emoji_st: &mut EmojiPickerState,
                               surface: &mut ShmSurface,
                               thumbs: &mut ThumbCache,
                               icons: &mut IconLoader,
                               cursors: &mut Option<CursorManager>,
                               grabs: &mut Option<FlyoutGrabs<'_>>,
                               st: &mut FlyoutState| {
        let Some(chosen) = emoji_st.shown_text(idx) else {
            return;
        };
        emoji_st.remember(&chosen);
        let target = st.prev_window;
        clip.set_text(conn, owner_win, chosen);
        hide_popup(conn, surface, thumbs, icons, cursors, grabs, st);
        if send_xtest_paste(
            conn,
            root,
            &phys_keys,
            target,
            extra.net_active_window,
            test_mode,
        ) {
            st.pastes += 1;
        }
    };

    let xfd = conn.stream().as_raw_fd();
    let sfd = server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);
    let ifd = watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let tfd = tray.as_ref().map(ClipboardTray::wake_fd).unwrap_or(-1);

    // Helper closure for activating (pasting) a card by layout index
    let activate_card = |card_idx: usize,
                         plain: bool,
                         conn: &RustConnection,
                         clip: &mut ClipboardManager,
                         store: &mut ClipStore,
                         surface: &mut ShmSurface,
                         thumbs: &mut ThumbCache,
                         icons: &mut IconLoader,
                         cursors: &mut Option<CursorManager>,
                         grabs: &mut Option<FlyoutGrabs<'_>>,
                         st: &mut FlyoutState| {
        let Some(card) = st.layout.cards.get(card_idx) else {
            return;
        };
        let item_idx = card.item_idx;
        let ok = load_item_into_clipboard(conn, owner_win, clip, store, item_idx, plain);
        let target = st.prev_window;
        hide_popup(conn, surface, thumbs, icons, cursors, grabs, st);
        if !ok {
            store.delete_index(item_idx);
            return;
        }
        store.touch(item_idx);
        if send_xtest_paste(
            conn,
            root,
            &phys_keys,
            target,
            extra.net_active_window,
            test_mode,
        ) {
            st.pastes += 1;
        }
    };

    let mut standalone_serving = false;

    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        let mut need_repaint = false;
        let mut need_rebuild = false;
        let mut keep_top_on_rebuild = false;
        let mut quit_after = false;

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::XfixesSelectionNotify(sn) if sn.selection == clip.clipboard => {
                    if sn.owner == owner_win {
                        continue;
                    }
                    if sn.owner == x11rb::NONE {
                        // Original owner quit -> clipboard survival (reclaim newest item)
                        if st.no_restore {
                            st.no_restore = false;
                        } else if !store.items.is_empty()
                            && load_item_into_clipboard(&conn, owner_win, &mut clip, &store, 0, false)
                        {
                            st.restores += 1;
                        }
                        continue;
                    }
                    if capture_from_clipboard(
                        &conn,
                        root,
                        owner_win,
                        &clip,
                        &extra,
                        &mut store,
                        &settings,
                    ) {
                        st.captures += 1;
                        sync_dbus_snap(&store, &tray, String::new());
                        if st.shown && !st.emoji_mode {
                            need_rebuild = true;
                            need_repaint = true;
                        }
                    }
                    shm_surface::trim_heap();
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(ev) => {
                    clip.handle_selection_clear(&ev);
                    if standalone_serving && ev.selection == clip.clipboard {
                        quit_after = true;
                    }
                }
                Event::Expose(e) if e.count == 0 && st.shown => {
                    need_repaint = true;
                }
                Event::LeaveNotify(_) if st.shown => {
                    if st.emoji_mode {
                        if emoji_st.hover.is_some() {
                            emoji_st.hover = None;
                            if let Some(ref mut cm) = cursors {
                                cm.set(&conn, pop_win, CursorKind::Arrow);
                            }
                            need_repaint = true;
                        }
                    } else if st.hover.is_some() || st.sb_hover {
                        st.hover = None;
                        st.sb_hover = false;
                        if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, CursorKind::Arrow);
                        }
                        need_repaint = true;
                    }
                }
                Event::MotionNotify(e) if st.shown => {
                    let ex = i32::from(e.event_x);
                    let ey = i32::from(e.event_y);
                    if st.emoji_mode {
                        let h = if ex >= 0 && ex < st.win_w && ey >= 0 && ey < st.win_h {
                            emoji_st.hit_test(ex, ey, scale)
                        } else {
                            None
                        };
                        if h != emoji_st.hover {
                            emoji_st.hover = h;
                            if let Some(ref mut cm) = cursors {
                                cm.set(
                                    &conn,
                                    pop_win,
                                    if h.is_some() {
                                        CursorKind::Pointer
                                    } else {
                                        CursorKind::Arrow
                                    },
                                );
                            }
                            need_repaint = true;
                        }
                        continue;
                    }
                    let btn_down =
                        e.state.contains(KeyButMask::BUTTON1) || e.state.contains(KeyButMask::BUTTON2);
                    if let Some((y0, s0, k)) = st.sb_drag {
                        if btn_down {
                            let next = (s0 as f64 + (ey - y0) as f64 * k).round() as i32;
                            let clamped = next.clamp(0, st.layout.max_scroll());
                            if clamped != st.scroll {
                                st.scroll = clamped;
                                need_repaint = true;
                            }
                            continue;
                        }
                    }
                    if let Some((y0, s0)) = st.content_press {
                        if btn_down {
                            let drag_px = sc(DRAG_START, scale);
                            if st.content_drag || (ey - y0).abs() > drag_px {
                                if !st.content_drag {
                                    st.content_drag = true;
                                    st.pressed = None;
                                    if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, CursorKind::Grabbing);
                        }
                                }
                                let clamped = (s0 - (ey - y0)).clamp(0, st.layout.max_scroll());
                                if clamped != st.scroll {
                                    st.scroll = clamped;
                                    need_repaint = true;
                                }
                                continue;
                            }
                        }
                    }
                    let h = if ex >= 0 && ex < st.win_w && ey >= 0 && ey < st.win_h {
                        st.layout.hit_test(ex, ey, st.scroll)
                    } else {
                        None
                    };
                    let sbh = h == Some(HitTarget::Scrollbar);
                    if h != st.hover || sbh != st.sb_hover {
                        st.hover = h;
                        st.sb_hover = sbh;
                        if let Some(
                            HitTarget::Card(i)
                            | HitTarget::Pin(i)
                            | HitTarget::Delete(i)
                            | HitTarget::More(i),
                        ) = h
                        {
                            st.selected = i;
                            st.kb_focus = false;
                        }
                        let cur_kind = match h {
                            Some(HitTarget::Clear) if st.layout.header_enabled => CursorKind::Pointer,
                            Some(HitTarget::SearchClear)
                            | Some(HitTarget::Tab(_))
                            | Some(HitTarget::Pin(_))
                            | Some(HitTarget::Delete(_))
                            | Some(HitTarget::More(_))
                            | Some(HitTarget::Card(_)) => CursorKind::Pointer,
                            _ => CursorKind::Arrow,
                        };
                        if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, cur_kind);
                        }
                        need_repaint = true;
                    }
                }
                Event::ButtonPress(e) if st.shown => {
                    let ex = i32::from(e.event_x);
                    let ey = i32::from(e.event_y);

                    // Wheel scroll (Button4/5)
                    if let Some(dir) = WheelCoalescer::dir_from_button(e.detail) {
                        if st.emoji_mode {
                            let prev = emoji_st.scroll;
                            emoji_st.scroll_by(-dir * 42);
                            if emoji_st.scroll != prev {
                                emoji_st.hover = emoji_st.hit_test(ex, ey, scale);
                                need_repaint = true;
                            }
                        } else {
                            let step = sc(72, scale);
                            let next = (st.scroll - dir * step).clamp(0, st.layout.max_scroll());
                            if next != st.scroll {
                                st.scroll = next;
                                st.hover = st.layout.hit_test(ex, ey, st.scroll);
                                need_repaint = true;
                            }
                        }
                        continue;
                    }

                    // Click outside popup window -> dismiss immediately (1:1 with Qt.Popup)
                    let inside = e.event == pop_win
                        && ex >= 0
                        && ex < st.win_w
                        && ey >= 0
                        && ey < st.win_h;
                    if !inside {
                        hide_popup(
                            &conn,
                            &mut surface,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut grabs,
                            &mut st,
                        );
                        if standalone && !standalone_serving {
                            quit_after = true;
                        }
                        continue;
                    }

                    if st.emoji_mode {
                        if e.detail == 1 {
                            match emoji_st.hit_test(ex, ey, scale) {
                                Some(EmojiHit::Tab(i)) => {
                                    emoji_st.set_tab(i);
                                    need_repaint = true;
                                }
                                Some(EmojiHit::Tone) => {
                                    emoji_st.cycle_tone();
                                    need_repaint = true;
                                }
                                Some(EmojiHit::Cat(i)) => {
                                    emoji_st.set_cat(i);
                                    need_repaint = true;
                                }
                                Some(EmojiHit::Cell(i)) => {
                                    emoji_st.sel = i;
                                    activate_emoji_item(
                                        i,
                                        &conn,
                                        &mut clip,
                                        &mut emoji_st,
                                        &mut surface,
                                        &mut thumbs,
                                        &mut icons,
                                        &mut cursors,
                                        &mut grabs,
                                        &mut st,
                                    );
                                    if standalone {
                                        standalone_serving = true;
                                    }
                                }
                                None => {}
                            }
                        }
                        continue;
                    }

                    let h = st.layout.hit_test(ex, ey, st.scroll);
                    st.hover = h;

                    // Right-click on card or action buttons -> native context menu
                    if e.detail == 3 {
                        if let Some(
                            HitTarget::Card(ci)
                            | HitTarget::Pin(ci)
                            | HitTarget::Delete(ci)
                            | HitTarget::More(ci),
                        ) = h
                        {
                            st.selected = ci;
                            let item_idx = st.layout.cards[ci].item_idx;
                            theme_cache.refresh();
                            let light = theme_cache.snapshot().apps_mode == ThemeMode::Light;
                            let rx = i32::from(e.root_x);
                            let ry = i32::from(e.root_y);
                            grabs.take();
                            let mut repaint_cb = || {
                                let _ = surface.present(&conn, pop_win, pop_gc, depth);
                                let _ = conn.flush();
                            };
                            let action = open_card_menu(
                                &conn,
                                screen_num,
                                &mut text_engine,
                                &mut icons,
                                &mut store,
                                item_idx,
                                rx,
                                ry,
                                scale,
                                light,
                                &mut repaint_cb,
                            );
                            grabs = Some(FlyoutGrabs::acquire(&conn, pop_win));
                            match action.as_deref() {
                                Some("delete") => {
                                    store.delete_index(item_idx);
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("pin") => {
                                    let cur = store.items.get(item_idx).is_some_and(|i| i.pinned);
                                    let _ = store.pin_index(item_idx, !cur);
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("clear") => {
                                    store.clear_unpinned();
                                    st.selected = 0;
                                    st.scroll = 0;
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("paste_plain") => {
                                    activate_card(
                                        ci,
                                        true,
                                        &conn,
                                        &mut clip,
                                        &mut store,
                                        &mut surface,
                                        &mut thumbs,
                                        &mut icons,
                                        &mut cursors,
                                        &mut grabs,
                                        &mut st,
                                    );
                                    if standalone {
                                        if store.dirty {
                                            store.save();
                                        }
                                        standalone_serving = true;
                                    }
                                }
                                Some("copy_path") => {
                                    if let Some(p) = store.find_screenshot_file(item_idx) {
                                        clip.set_text(&conn, owner_win, p.clone());
                                        store.add_text(&p);
                                        if standalone {
                                            standalone_serving = true;
                                        }
                                        need_rebuild = true;
                                        need_repaint = true;
                                    }
                                }
                                _ => {
                                    need_repaint = true;
                                }
                            }
                        }
                        continue;
                    }

                    // Middle-click -> drag-to-scroll anywhere
                    if e.detail == 2 {
                        st.content_press = Some((ey, st.scroll));
                        st.content_drag = true;
                        if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, CursorKind::Grabbing);
                        }
                        continue;
                    }

                    // Left-click
                    if e.detail == 1 {
                        if h == Some(HitTarget::Scrollbar) {
                            if let Some((mut track, mut thumb)) =
                                st.layout.scrollbar_rects(st.scroll, true)
                            {
                                if !thumb.contains(ex, ey) {
                                    let denom = (track.h - thumb.h).max(1) as f64;
                                    let frac = ((ey - track.y - thumb.h / 2) as f64 / denom)
                                        .clamp(0.0, 1.0);
                                    st.scroll = (frac * st.layout.max_scroll() as f64).round() as i32;
                                    if let Some((t2, th2)) =
                                        st.layout.scrollbar_rects(st.scroll, true)
                                    {
                                        track = t2;
                                        thumb = th2;
                                    }
                                }
                                let k = st.layout.max_scroll() as f64 / (track.h - thumb.h).max(1) as f64;
                                st.sb_drag = Some((ey, st.scroll, k));
                                st.sb_hover = true;
                                if let Some(ref mut cm) = cursors {
                                    cm.set(&conn, pop_win, CursorKind::Grabbing);
                                }
                                need_repaint = true;
                            }
                            continue;
                        }
                        st.pressed = h;
                        let is_btn = matches!(
                            h,
                            Some(
                                HitTarget::Clear
                                    | HitTarget::SearchClear
                                    | HitTarget::Tab(_)
                                    | HitTarget::Pin(_)
                                    | HitTarget::Delete(_)
                                    | HitTarget::More(_)
                            )
                        );
                        st.content_press = if is_btn { None } else { Some((ey, st.scroll)) };
                        st.content_drag = false;

                        if let Some(HitTarget::More(ci)) = h {
                            st.selected = ci;
                            let item_idx = st.layout.cards[ci].item_idx;
                            theme_cache.refresh();
                            let light = theme_cache.snapshot().apps_mode == ThemeMode::Light;
                            let anchor = st
                                .layout
                                .card_rect(ci, st.scroll)
                                .map(|rc| {
                                    let mr = st.layout.more_rect(rc);
                                    (st.win_x + mr.x, st.win_y + mr.bottom())
                                })
                                .unwrap_or((i32::from(e.root_x), i32::from(e.root_y)));
                            paint_now(
                                &conn,
                                &mut surface,
                                &mut text_engine,
                                &mut thumbs,
                                &mut icons,
                                &mut theme_cache,
                                &store,
                                &emoji_st,
                                &mut st,
                                false,
                                false,
                            );
                            grabs.take();
                            let mut repaint_cb = || {
                                let _ = surface.present(&conn, pop_win, pop_gc, depth);
                                let _ = conn.flush();
                            };
                            let action = open_card_menu(
                                &conn,
                                screen_num,
                                &mut text_engine,
                                &mut icons,
                                &mut store,
                                item_idx,
                                anchor.0,
                                anchor.1,
                                scale,
                                light,
                                &mut repaint_cb,
                            );
                            st.pressed = None;
                            st.content_press = None;
                            grabs = Some(FlyoutGrabs::acquire(&conn, pop_win));
                            match action.as_deref() {
                                Some("delete") => {
                                    store.delete_index(item_idx);
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("pin") => {
                                    let cur = store.items.get(item_idx).is_some_and(|i| i.pinned);
                                    let _ = store.pin_index(item_idx, !cur);
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("clear") => {
                                    store.clear_unpinned();
                                    st.selected = 0;
                                    st.scroll = 0;
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("paste_plain") => {
                                    activate_card(
                                        ci,
                                        true,
                                        &conn,
                                        &mut clip,
                                        &mut store,
                                        &mut surface,
                                        &mut thumbs,
                                        &mut icons,
                                        &mut cursors,
                                        &mut grabs,
                                        &mut st,
                                    );
                                    if standalone {
                                        if store.dirty {
                                            store.save();
                                        }
                                        standalone_serving = true;
                                    }
                                }
                                Some("copy_path") => {
                                    if let Some(p) = store.find_screenshot_file(item_idx) {
                                        clip.set_text(&conn, owner_win, p.clone());
                                        store.add_text(&p);
                                        if standalone {
                                            standalone_serving = true;
                                        }
                                        need_rebuild = true;
                                        need_repaint = true;
                                    }
                                }
                                _ => {
                                    need_repaint = true;
                                }
                            }
                            continue;
                        }
                        need_repaint = true;
                    }
                }
                Event::ButtonRelease(e) if st.shown => {
                    if st.emoji_mode {
                        continue;
                    }
                    if e.detail == 2 {
                        st.content_press = None;
                        st.content_drag = false;
                        if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, CursorKind::Arrow);
                        }
                        continue;
                    }
                    if e.detail != 1 {
                        continue;
                    }
                    let ex = i32::from(e.event_x);
                    let ey = i32::from(e.event_y);
                    let was_drag = st.content_drag || st.sb_drag.is_some();
                    st.content_press = None;
                    st.content_drag = false;
                    if st.sb_drag.is_some() {
                        st.sb_drag = None;
                        st.sb_hover =
                            st.layout.hit_test(ex, ey, st.scroll) == Some(HitTarget::Scrollbar);
                        if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, CursorKind::Arrow);
                        }
                        need_repaint = true;
                        continue;
                    }
                    let h = st.layout.hit_test(ex, ey, st.scroll);
                    let pressed = st.pressed.take();
                    if !was_drag && h.is_some() && h == pressed {
                        match h {
                            Some(HitTarget::Card(ci)) => {
                                let plain = e.state.contains(KeyButMask::SHIFT);
                                activate_card(
                                    ci,
                                    plain,
                                    &conn,
                                    &mut clip,
                                    &mut store,
                                    &mut surface,
                                    &mut thumbs,
                                    &mut icons,
                                    &mut cursors,
                                    &mut grabs,
                                    &mut st,
                                );
                                if standalone {
                                    if store.dirty {
                                        store.save();
                                    }
                                    standalone_serving = true;
                                }
                                continue;
                            }
                            Some(HitTarget::Pin(ci)) => {
                                if let Some(card) = st.layout.cards.get(ci) {
                                    let item_idx = card.item_idx;
                                    let cur = store.items.get(item_idx).is_some_and(|i| i.pinned);
                                    let _ = store.pin_index(item_idx, !cur);
                                    need_rebuild = true;
                                    keep_top_on_rebuild = true;
                                }
                            }
                            Some(HitTarget::Delete(ci)) => {
                                if let Some(card) = st.layout.cards.get(ci) {
                                    let item_idx = card.item_idx;
                                    store.delete_index(item_idx);
                                    need_rebuild = true;
                                    keep_top_on_rebuild = true;
                                }
                            }
                            Some(HitTarget::Tab(tab)) => {
                                if st.tab != tab {
                                    st.tab = tab;
                                    st.selected = 0;
                                    st.scroll = 0;
                                    st.kb_focus = true;
                                    need_rebuild = true;
                                    keep_top_on_rebuild = true;
                                }
                            }
                            Some(HitTarget::SearchClear) => {
                                if !st.filter.is_empty() {
                                    st.filter.clear();
                                    st.selected = 0;
                                    st.scroll = 0;
                                    st.kb_focus = true;
                                    need_rebuild = true;
                                    keep_top_on_rebuild = true;
                                }
                            }
                            Some(HitTarget::Clear) if st.layout.header_enabled => {
                                if st.layout.header_label == "Restore" {
                                    store.restore_cleared();
                                } else {
                                    store.clear_unpinned();
                                }
                                st.selected = 0;
                                st.scroll = 0;
                                need_rebuild = true;
                            }
                            _ => {}
                        }
                    }
                    need_repaint = true;
                }
                Event::KeyPress(e) if st.shown => {
                    let kc = e.detail;
                    let shift = e.state.contains(KeyButMask::SHIFT);
                    let ctrl = e.state.contains(KeyButMask::CONTROL);
                    let alt = e.state.contains(KeyButMask::MOD1);
                    let meta = e.state.contains(KeyButMask::MOD4);
                    if st.emoji_mode {
                        if phys_keys.is_keycode(kc, XK_ESCAPE) {
                            if !emoji_st.filter.is_empty() {
                                emoji_st.filter.clear();
                                emoji_st.sel = 0;
                                emoji_st.scroll = 0;
                                emoji_st.rebuild();
                                need_repaint = true;
                            } else {
                                hide_popup(
                                    &conn,
                                    &mut surface,
                                    &mut thumbs,
                                    &mut icons,
                                    &mut cursors,
                                    &mut grabs,
                                    &mut st,
                                );
                                if standalone && !standalone_serving {
                                    quit_after = true;
                                }
                            }
                        } else if phys_keys.is_keycode(kc, XK_TAB) {
                            let next = if shift {
                                (emoji_st.tab + 2) % 3
                            } else {
                                (emoji_st.tab + 1) % 3
                            };
                            emoji_st.set_tab(next);
                            need_repaint = true;
                        } else if ctrl && phys_keys.is_keycode(kc, XK_T) && emoji_st.tab == 0 {
                            emoji_st.cycle_tone();
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_RETURN)
                            || phys_keys.is_keycode(kc, XK_KP_ENTER)
                        {
                            if !emoji_st.items.is_empty() {
                                activate_emoji_item(
                                    emoji_st.sel,
                                    &conn,
                                    &mut clip,
                                    &mut emoji_st,
                                    &mut surface,
                                    &mut thumbs,
                                    &mut icons,
                                    &mut cursors,
                                    &mut grabs,
                                    &mut st,
                                );
                                if standalone {
                                    standalone_serving = true;
                                }
                            }
                        } else if phys_keys.is_keycode(kc, XK_LEFT) {
                            emoji_st.move_selection(-1, 0);
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_RIGHT) {
                            emoji_st.move_selection(1, 0);
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_UP) {
                            emoji_st.move_selection(0, -1);
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_DOWN) {
                            emoji_st.move_selection(0, 1);
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_PAGE_UP) {
                            emoji_st.move_selection(0, -5);
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_PAGE_DOWN) {
                            emoji_st.move_selection(0, 5);
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_HOME) {
                            emoji_st.sel = 0;
                            emoji_st.ensure_selected_visible();
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_END) && !emoji_st.items.is_empty() {
                            emoji_st.sel = emoji_st.items.len() - 1;
                            emoji_st.ensure_selected_visible();
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_BACKSPACE) {
                            if !emoji_st.filter.is_empty() {
                                emoji_st.filter.pop();
                                emoji_st.sel = 0;
                                emoji_st.scroll = 0;
                                emoji_st.rebuild();
                                need_repaint = true;
                            }
                        } else if !ctrl && !alt && !meta {
                            if let Some(ch) = decode_keysym_char(&conn, kc, e.state) {
                                if !ch.is_control() {
                                    emoji_st.filter.push(ch);
                                    emoji_st.sel = 0;
                                    emoji_st.scroll = 0;
                                    emoji_st.rebuild();
                                    need_repaint = true;
                                }
                            }
                        }
                        continue;
                    }
                    let n = st.layout.cards.len();

                    if phys_keys.is_keycode(kc, XK_ESCAPE) {
                        hide_popup(
                            &conn,
                            &mut surface,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut grabs,
                            &mut st,
                        );
                        if standalone && !standalone_serving {
                            quit_after = true;
                        }
                        continue;
                    }
                    if phys_keys.is_keycode(kc, XK_TAB)
                        && st.layout.modern
                        && !st.layout.tab_rects.is_empty()
                    {
                        let tabs = &st.layout.tab_rects;
                        let cur_i = tabs.iter().position(|(t, _)| *t == st.tab).unwrap_or(0);
                        let next_i = if shift {
                            (cur_i + tabs.len() - 1) % tabs.len()
                        } else {
                            (cur_i + 1) % tabs.len()
                        };
                        st.tab = tabs[next_i].0;
                        st.selected = 0;
                        st.scroll = 0;
                        st.kb_focus = true;
                        need_rebuild = true;
                        keep_top_on_rebuild = true;
                        need_repaint = true;
                        continue;
                    }
                    if phys_keys.is_keycode(kc, XK_F1) {
                        theme_cache.refresh();
                        let light = theme_cache.snapshot().apps_mode == ThemeMode::Light;
                        grabs.take();
                        let mut repaint_cb = || {
                            let _ = surface.present(&conn, pop_win, pop_gc, depth);
                            let _ = conn.flush();
                        };
                        show_about(
                            &conn,
                            screen_num,
                            pop_win,
                            &mut text_engine,
                            scale,
                            light,
                            &mut repaint_cb,
                        );
                        grabs = Some(FlyoutGrabs::acquire(&conn, pop_win));
                        need_repaint = true;
                        continue;
                    }
                    if phys_keys.is_keycode(kc, XK_RETURN)
                        || phys_keys.is_keycode(kc, XK_KP_ENTER)
                        || (phys_keys.is_keycode(kc, XK_SPACE) && st.filter.is_empty())
                    {
                        if n > 0 {
                            activate_card(
                                st.selected,
                                shift,
                                &conn,
                                &mut clip,
                                &mut store,
                                &mut surface,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut grabs,
                                &mut st,
                            );
                            if standalone {
                                if store.dirty {
                                    store.save();
                                }
                                standalone_serving = true;
                            }
                        }
                        continue;
                    }
                    // Quick-paste 1..9 (when filter empty without Ctrl/Alt/Meta, or with Ctrl/Alt)
                    let g0 = phys_keys.group0_keysym(kc);
                    if (0x0031..=0x0039).contains(&g0) && n > 0 {
                        let direct = st.filter.is_empty() && !ctrl && !alt && !meta;
                        let modded = ctrl || alt;
                        if direct || modded {
                            let slot = (g0 - 0x0031) as usize;
                            let vis = st.layout.visible_indices(st.scroll);
                            if let Some(&card_idx) = vis.get(slot) {
                                activate_card(
                                    card_idx,
                                    shift,
                                    &conn,
                                    &mut clip,
                                    &mut store,
                                    &mut surface,
                                    &mut thumbs,
                                    &mut icons,
                                    &mut cursors,
                                    &mut grabs,
                                    &mut st,
                                );
                                if standalone {
                                    if store.dirty {
                                        store.save();
                                    }
                                    standalone_serving = true;
                                }
                            }
                            continue;
                        }
                    }

                    if phys_keys.is_keycode(kc, XK_UP) && n > 0 {
                        st.selected = st.selected.saturating_sub(1);
                        st.kb_focus = true;
                        st.scroll = st.layout.ensure_visible_scroll(st.selected, st.scroll);
                        need_repaint = true;
                    } else if phys_keys.is_keycode(kc, XK_DOWN) && n > 0 {
                        st.selected = (st.selected + 1).min(n - 1);
                        st.kb_focus = true;
                        st.scroll = st.layout.ensure_visible_scroll(st.selected, st.scroll);
                        need_repaint = true;
                    } else if (phys_keys.is_keycode(kc, XK_PAGE_UP)
                        || phys_keys.is_keycode(kc, XK_PAGE_DOWN))
                        && n > 0
                    {
                        let down = phys_keys.is_keycode(kc, XK_PAGE_DOWN);
                        let page = st.win_h - (st.layout.head_h + sc(render::PAD, scale));
                        let cur_y = st.layout.cards[st.selected].y;
                        let target = if down { cur_y + page } else { cur_y - page };
                        let mut best = st
                            .layout
                            .cards
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, c)| (c.y - target).abs())
                            .map(|(i, _)| i)
                            .unwrap_or(st.selected);
                        if best == st.selected {
                            best = if down {
                                (st.selected + 1).min(n - 1)
                            } else {
                                st.selected.saturating_sub(1)
                            };
                        }
                        st.selected = best;
                        st.kb_focus = true;
                        st.scroll = st.layout.ensure_visible_scroll(st.selected, st.scroll);
                        need_repaint = true;
                    } else if phys_keys.is_keycode(kc, XK_HOME) && n > 0 {
                        st.selected = 0;
                        st.kb_focus = true;
                        st.scroll = st.layout.ensure_visible_scroll(0, st.scroll);
                        need_repaint = true;
                    } else if phys_keys.is_keycode(kc, XK_END) && n > 0 {
                        st.selected = n - 1;
                        st.kb_focus = true;
                        st.scroll = st.layout.ensure_visible_scroll(st.selected, st.scroll);
                        need_repaint = true;
                    } else if phys_keys.is_keycode(kc, XK_DELETE) && n > 0 {
                        let item_idx = st.layout.cards[st.selected].item_idx;
                        store.delete_index(item_idx);
                        need_rebuild = true;
                        need_repaint = true;
                    } else if (phys_keys.is_keycode(kc, XK_MENU)
                        || (phys_keys.is_keycode(kc, XK_F10) && shift))
                        && n > 0
                    {
                        st.scroll = st.layout.ensure_visible_scroll(st.selected, st.scroll);
                        paint_now(
                            &conn,
                            &mut surface,
                            &mut text_engine,
                            &mut thumbs,
                            &mut icons,
                            &mut theme_cache,
                            &store,
                            &emoji_st,
                            &mut st,
                            false,
                            false,
                        );
                        let item_idx = st.layout.cards[st.selected].item_idx;
                        theme_cache.refresh();
                        let light = theme_cache.snapshot().apps_mode == ThemeMode::Light;
                        let anchor = st
                            .layout
                            .card_rect(st.selected, st.scroll)
                            .map(|rc| {
                                let mr = st.layout.more_rect(rc);
                                (st.win_x + mr.x, st.win_y + mr.bottom())
                            })
                            .unwrap_or((st.win_x + st.win_w - sc(40, scale), st.win_y + sc(60, scale)));
                        grabs.take();
                        let mut repaint_cb = || {
                            let _ = surface.present(&conn, pop_win, pop_gc, depth);
                            let _ = conn.flush();
                        };
                        let action = open_card_menu(
                            &conn,
                            screen_num,
                            &mut text_engine,
                            &mut icons,
                            &mut store,
                            item_idx,
                            anchor.0,
                            anchor.1,
                            scale,
                            light,
                            &mut repaint_cb,
                        );
                        grabs = Some(FlyoutGrabs::acquire(&conn, pop_win));
                        match action.as_deref() {
                            Some("delete") => {
                                store.delete_index(item_idx);
                                need_rebuild = true;
                                need_repaint = true;
                            }
                            Some("pin") => {
                                let cur = store.items.get(item_idx).is_some_and(|i| i.pinned);
                                let _ = store.pin_index(item_idx, !cur);
                                need_rebuild = true;
                                need_repaint = true;
                            }
                            Some("clear") => {
                                store.clear_unpinned();
                                st.selected = 0;
                                st.scroll = 0;
                                need_rebuild = true;
                                need_repaint = true;
                            }
                            Some("paste_plain") => {
                                activate_card(
                                    st.selected,
                                    true,
                                    &conn,
                                    &mut clip,
                                    &mut store,
                                    &mut surface,
                                    &mut thumbs,
                                    &mut icons,
                                    &mut cursors,
                                    &mut grabs,
                                    &mut st,
                                );
                                if standalone {
                                    if store.dirty {
                                        store.save();
                                    }
                                    standalone_serving = true;
                                }
                            }
                            Some("copy_path") => {
                                if let Some(p) = store.find_screenshot_file(item_idx) {
                                    clip.set_text(&conn, owner_win, p.clone());
                                    store.add_text(&p);
                                    if standalone {
                                        standalone_serving = true;
                                    }
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                            }
                            _ => {
                                need_repaint = true;
                            }
                        }
                    } else if phys_keys.is_keycode(kc, XK_BACKSPACE) {
                        if !st.filter.is_empty() {
                            st.filter.pop();
                            st.selected = 0;
                            st.scroll = 0;
                            st.kb_focus = true;
                            need_rebuild = true;
                            keep_top_on_rebuild = true;
                            need_repaint = true;
                        }
                    } else if !ctrl && !alt && !meta {
                        if let Some(ch) = decode_keysym_char(&conn, kc, e.state) {
                            if !ch.is_control() {
                                st.filter.push(ch);
                                st.selected = 0;
                                st.scroll = 0;
                                st.kb_focus = true;
                                need_rebuild = true;
                                keep_top_on_rebuild = true;
                                need_repaint = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Socket commands (daemon mode)
        let mut settings_changed = false;
        if let Some(ref mut srv) = server {
            let _ = srv.poll_once(|line, _peer| {
                let trimmed = line.trim();
                if let Some(r) = cli::serve_hook(
                    trimmed,
                    &keys,
                    || keys.effective(&config::read(&cfg_path)),
                    |k, v| {
                        let mut obj = Map::new();
                        obj.insert(k.to_string(), v);
                        let res = config::merge_write(&cfg_path, &obj, &[], true)
                            .map(|_| ())
                            .map_err(|e| e.to_string());
                        settings_changed = true;
                        res
                    },
                    || {
                        let th = theme::current_theme();
                        let mut m = Map::new();
                        m.insert("visible".into(), json!(st.shown));
                        m.insert("items".into(), json!(store.items.len()));
                        m.insert(
                            "pinned".into(),
                            json!(store.items.iter().filter(|i| i.pinned).count()),
                        );
                        m.insert("config_file".into(), json!(cfg_path.to_string_lossy()));
                        m.insert("open_ms".into(), json!((st.open_ms * 100.0).round() / 100.0));
                        m.insert(
                            "grab_keyboard".into(),
                            json!(grabs.as_ref().is_some_and(FlyoutGrabs::has_kbd)),
                        );
                        m.insert(
                            "grab_pointer".into(),
                            json!(grabs.as_ref().is_some_and(FlyoutGrabs::has_ptr)),
                        );
                        m.insert(
                            "shm_bytes".into(),
                            json!(surface.width() * surface.height() * 4),
                        );
                        m.insert(
                            "apps_theme".into(),
                            json!(if th.apps_mode == ThemeMode::Light { "light" } else { "dark" }),
                        );
                        m.insert("ui_style".into(), json!(theme::ui_style().as_str()));
                        m
                    },
                ) {
                    return Some(r);
                }

                let mut parts = trimmed.split('\t');
                let cmd = parts.next().unwrap_or("").to_uppercase();
                match cmd.as_str() {
                    "PING" => Some("OK".into()),
                    "SHOW" => {
                        grabs.take();
                        grabs = show_popup(
                            &mut surface,
                            &mut text_engine,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut wheel,
                            &mut theme_cache,
                            &store,
                            &settings,
                            &mut st,
                            true,
                        );
                        Some("OK".into())
                    }
                    "TOGGLE" => {
                        if st.shown && !st.emoji_mode {
                            hide_popup(
                                &conn,
                                &mut surface,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut grabs,
                                &mut st,
                            );
                        } else {
                            grabs.take();
                            grabs = show_popup(
                                &mut surface,
                                &mut text_engine,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut wheel,
                                &mut theme_cache,
                                &store,
                                &settings,
                                &mut st,
                                true,
                            );
                        }
                        Some("OK".into())
                    }
                    "EMOJI" => {
                        grabs.take();
                        grabs = show_emoji_popup(
                            &mut surface,
                            &mut text_engine,
                            &mut cursors,
                            &mut wheel,
                            &mut theme_cache,
                            &settings,
                            &mut emoji_st,
                            &mut st,
                            true,
                        );
                        Some("OK".into())
                    }
                    "EMOJI_TOGGLE" => {
                        if st.shown && st.emoji_mode {
                            hide_popup(
                                &conn,
                                &mut surface,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut grabs,
                                &mut st,
                            );
                        } else {
                            grabs.take();
                            grabs = show_emoji_popup(
                                &mut surface,
                                &mut text_engine,
                                &mut cursors,
                                &mut wheel,
                                &mut theme_cache,
                                &settings,
                                &mut emoji_st,
                                &mut st,
                                true,
                            );
                        }
                        Some("OK".into())
                    }
                    "HIDE" => {
                        hide_popup(
                            &conn,
                            &mut surface,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut grabs,
                            &mut st,
                        );
                        Some("OK".into())
                    }
                    "QUIT" => {
                        hide_popup(
                            &conn,
                            &mut surface,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut grabs,
                            &mut st,
                        );
                        quit_after = true;
                        Some("OK".into())
                    }
                    "STATS" => {
                        let cards: Vec<Value> = st
                            .layout
                            .cards
                            .iter()
                            .map(|c| json!([c.y - st.scroll, c.h]))
                            .collect();
                        let previews: Vec<Value> = store
                            .ordered_indices("")
                            .into_iter()
                            .filter_map(|i| store.items.get(i))
                            .map(|i| {
                                let p: String = i.preview.chars().take(60).collect();
                                json!([i.kind.as_str(), i.pinned, p])
                            })
                            .collect();
                        Some(
                            json!({
                                "items": store.items.len(),
                                "pinned": store.items.iter().filter(|i| i.pinned).count(),
                                "visible": st.shown,
                                "grabbed": grabs.as_ref().is_some_and(FlyoutGrabs::has_kbd),
                                "open_ms": [(st.open_ms * 100.0).round() / 100.0],
                                "pid": std::process::id(),
                                "rss_kb": rss_kb(),
                                "shm_bytes": surface.width() * surface.height() * 4,
                                "captures": st.captures,
                                "pastes": st.pastes,
                                "restores": st.restores,
                                "filter": st.filter,
                                "selected": st.selected,
                                "geometry": [st.win_x, st.win_y, st.win_w, st.win_h],
                                "cards": cards,
                                "scroll": st.scroll,
                                "max_scroll": st.layout.max_scroll(),
                                "previews": previews,
                                "ui_style": theme_cache.ui_style().as_str(),
                            })
                            .to_string(),
                        )
                    }
                    "CLEAR" => {
                        store.clear_unpinned();
                        st.selected = 0;
                        st.scroll = 0;
                        if st.shown {
                            need_rebuild = true;
                            need_repaint = true;
                        }
                        Some("OK".into())
                    }
                    "RESTORE" => {
                        let n = store.restore_cleared();
                        if st.shown {
                            need_rebuild = true;
                            need_repaint = true;
                        }
                        Some(format!("OK {n}"))
                    }
                    "PIN" | "UNPIN" => {
                        let want = cmd == "PIN";
                        let ordered = store.ordered_indices("");
                        let res = parts
                            .next()
                            .ok_or_else(|| "missing argument".to_string())
                            .and_then(|s| s.parse::<usize>().map_err(|_| "bad index".to_string()))
                            .and_then(|disp_i| {
                                let real_i = *ordered
                                    .get(disp_i)
                                    .ok_or_else(|| "no such item".to_string())?;
                                store.pin_index(real_i, want)
                            });
                        match res {
                            Ok(()) => {
                                if st.shown {
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("OK".into())
                            }
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    }
                    "FILTER" if test_mode => {
                        st.filter = parts.next().unwrap_or("").to_string();
                        st.selected = 0;
                        st.scroll = 0;
                        st.kb_focus = true;
                        if st.shown {
                            need_rebuild = true;
                            keep_top_on_rebuild = true;
                            need_repaint = true;
                        }
                        Some(format!("OK {}", store.ordered_indices(&st.filter).len()))
                    }
                    "ADD" if test_mode => {
                        let txt = parts.next().unwrap_or("");
                        store.add_text(txt);
                        if st.shown {
                            need_rebuild = true;
                            need_repaint = true;
                        }
                        Some("OK".into())
                    }
                    "ADD_IMG" if test_mode => {
                        let p = parts.next().unwrap_or("");
                        match fs::read(p) {
                            Ok(bytes) if store.add_image_png(&bytes) => {
                                if st.shown {
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("OK".into())
                            }
                            _ => Some("ERR invalid png".into()),
                        }
                    }
                    "SHOT" if test_mode => {
                        let p = parts.next().unwrap_or("");
                        if st.shown && (need_rebuild || need_repaint) {
                            paint_now(
                                &conn,
                                &mut surface,
                                &mut text_engine,
                                &mut thumbs,
                                &mut icons,
                                &mut theme_cache,
                                &store,
                                &emoji_st,
                                &mut st,
                                need_rebuild,
                                keep_top_on_rebuild,
                            );
                            need_rebuild = false;
                            need_repaint = false;
                        }
                        match surface.save_png(Path::new(p)) {
                            Ok(()) => Some("OK".into()),
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    }
                    _ => Some("ERR unknown command".into()),
                }
            });
        }

        if quit_after {
            break;
        }

        if let Some(ref tr) = tray {
            for act in tr.drain_actions() {
                match act {
                    TrayAction::Toggle(x, y) => {
                        if x > 0 || y > 0 {
                            let s = scale.max(0.5);
                            let lx = (x as f32 / s).round() as i32;
                            let ly = (y as f32 / s).round() as i32;
                            let _ = fs::create_dir_all(&data_root);
                            let _ = fs::write(
                                data_root.join("tray.json"),
                                json!({"x": lx, "y": ly}).to_string(),
                            );
                        }
                        if st.shown && !st.emoji_mode {
                            hide_popup(
                                &conn,
                                &mut surface,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut grabs,
                                &mut st,
                            );
                        } else {
                            grabs.take();
                            grabs = show_popup(
                                &mut surface,
                                &mut text_engine,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut wheel,
                                &mut theme_cache,
                                &store,
                                &settings,
                                &mut st,
                                true,
                            );
                        }
                    }
                    TrayAction::DbusSetText(txt, ack) => {
                        if !txt.is_empty() {
                            clip.set_text(&conn, owner_win, txt.clone());
                            store.add_text(&txt);
                            sync_dbus_snap(&store, &tray, txt);
                            if st.shown && !st.emoji_mode {
                                need_rebuild = true;
                                need_repaint = true;
                            }
                        }
                        if let Some(tx) = ack {
                            let _ = tx.send(());
                        }
                    }
                    TrayAction::DbusShow => {
                        grabs.take();
                        grabs = show_popup(
                            &mut surface,
                            &mut text_engine,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut wheel,
                            &mut theme_cache,
                            &store,
                            &settings,
                            &mut st,
                            true,
                        );
                    }
                    TrayAction::DbusHide => {
                        hide_popup(
                            &conn,
                            &mut surface,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut grabs,
                            &mut st,
                        );
                    }
                    TrayAction::DbusToggle => {
                        if st.shown && !st.emoji_mode {
                            hide_popup(
                                &conn,
                                &mut surface,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut grabs,
                                &mut st,
                            );
                        } else {
                            grabs.take();
                            grabs = show_popup(
                                &mut surface,
                                &mut text_engine,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut wheel,
                                &mut theme_cache,
                                &store,
                                &settings,
                                &mut st,
                                true,
                            );
                        }
                    }
                    TrayAction::DbusShowEmoji => {
                        grabs.take();
                        grabs = show_emoji_popup(
                            &mut surface,
                            &mut text_engine,
                            &mut cursors,
                            &mut wheel,
                            &mut theme_cache,
                            &settings,
                            &mut emoji_st,
                            &mut st,
                            true,
                        );
                    }
                    TrayAction::DbusClear => {
                        store.clear_unpinned();
                        sync_dbus_snap(&store, &tray, String::new());
                        st.selected = 0;
                        st.scroll = 0;
                        if st.shown && !st.emoji_mode {
                            need_rebuild = true;
                            need_repaint = true;
                        }
                    }
                    TrayAction::DbusClearClipboard => {
                        st.no_restore = true;
                        let _ = conn.set_selection_owner(x11rb::NONE, clip.clipboard, x11rb::CURRENT_TIME);
                        let _ = conn.flush();
                        sync_dbus_snap(&store, &tray, String::new());
                    }
                    TrayAction::DbusPin(disp_i, want, ack) => {
                        let ordered = store.ordered_indices("");
                        let ok = ordered
                            .get(disp_i)
                            .and_then(|&real_i| store.pin_index(real_i, want).ok())
                            .is_some();
                        if ok {
                            sync_dbus_snap(&store, &tray, String::new());
                            if st.shown && !st.emoji_mode {
                                need_rebuild = true;
                                need_repaint = true;
                            }
                        }
                        let _ = ack.send(ok);
                    }
                }
            }
        }

        if settings_changed {
            settings = keys.effective(&config::read(&cfg_path));
            store.max_recent = settings
                .get("history_size")
                .and_then(Value::as_u64)
                .unwrap_or(25) as usize;
            store.max_pinned = settings
                .get("pinned_limit")
                .and_then(Value::as_u64)
                .unwrap_or(100) as usize;
            store.budget_bytes = (settings
                .get("size_budget_mb")
                .and_then(Value::as_u64)
                .unwrap_or(256) as usize)
                .saturating_mul(1024 * 1024);
            store.trim();
            store.save();
            if st.shown {
                need_rebuild = true;
                need_repaint = true;
            }
        }

        if let Some(ref mut w) = watcher {
            if !w.drain_changes().is_empty() {
                settings = keys.effective(&config::read(&cfg_path));
                if theme_cache.refresh() {
                    let want_mode = smoothing_to_text_mode(theme_cache.snapshot().font_smoothing);
                    if let Some(ref mut eng) = text_engine {
                        eng.set_mode(want_mode);
                    }
                }
                if st.shown {
                    need_rebuild = true;
                    need_repaint = true;
                }
            }
        }

        if (need_repaint || need_rebuild) && st.shown {
            paint_now(
                &conn,
                &mut surface,
                &mut text_engine,
                &mut thumbs,
                &mut icons,
                &mut theme_cache,
                &store,
                &emoji_st,
                &mut st,
                need_rebuild,
                keep_top_on_rebuild,
            );
        }

        // ZERO idle wakeups: wait indefinitely on X11 + Unix socket listener + active clients + inotify + tray wake pipe!
        let mut pfds = Vec::with_capacity(9);
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        if sfd >= 0 {
            pfds.push(libc::pollfd {
                fd: sfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = server {
            for cfd in srv.client_fds() {
                pfds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        if ifd >= 0 {
            pfds.push(libc::pollfd {
                fd: ifd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if tfd >= 0 {
            pfds.push(libc::pollfd {
                fd: tfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1);
        }
    }

    if !standalone && settings.get("persistence").and_then(Value::as_bool) == Some(false) {
        store.clear_unpinned();
    }
    if store.dirty {
        store.save();
    }
    hide_popup(
        &conn,
        &mut surface,
        &mut thumbs,
        &mut icons,
        &mut cursors,
        &mut grabs,
        &mut st,
    );
    if let Some(ref mut cm) = cursors {
        cm.release(&conn);
    }
    let _ = conn.destroy_window(pop_win);
    let _ = conn.destroy_window(owner_win);
    let _ = conn.free_gc(pop_gc);
    let _ = conn.flush();
    0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipCliAction {
    Help,
    Hook,
    Daemon,
    Standalone(Option<PathBuf>, bool),
    Show,
    Toggle,
    Emoji { toggle: bool },
    Hide,
    Quit,
    Restart,
    Stats,
    Clear,
    Restore,
    Pin(Option<String>),
    Unpin(Option<String>),
    Unknown(String),
}

pub fn parse_cli_action(args: &[String]) -> ClipCliAction {
    if args.iter().any(|s| s == "-h" || s == "--help") {
        return ClipCliAction::Help;
    }
    let a0 = args.first().map(String::as_str).unwrap_or("--show");
    if matches!(a0, "--status" | "--get" | "--set" | "--keys") {
        return ClipCliAction::Hook;
    }
    if args.iter().any(|a| a == "--emoji") {
        if a0 == "--standalone" {
            let shot = args
                .windows(2)
                .find(|w| w[0] == "--shot")
                .map(|w| PathBuf::from(&w[1]));
            return ClipCliAction::Standalone(shot, true);
        }
        let toggle = args.iter().any(|a| a == "--toggle");
        return ClipCliAction::Emoji { toggle };
    }
    match a0 {
        "--daemon" => ClipCliAction::Daemon,
        "--standalone" => {
            let shot = args
                .windows(2)
                .find(|w| w[0] == "--shot")
                .map(|w| PathBuf::from(&w[1]));
            ClipCliAction::Standalone(shot, false)
        }
        "--show" => ClipCliAction::Show,
        "--toggle" => ClipCliAction::Toggle,
        "--hide" => ClipCliAction::Hide,
        "--quit" => ClipCliAction::Quit,
        "--restart" => ClipCliAction::Restart,
        "--stats" => ClipCliAction::Stats,
        "--clear" => ClipCliAction::Clear,
        "--restore" => ClipCliAction::Restore,
        "--pin" => ClipCliAction::Pin(args.get(1).cloned()),
        "--unpin" => ClipCliAction::Unpin(args.get(1).cloned()),
        other => ClipCliAction::Unknown(other.to_string()),
    }
}

fn spawn_detached_daemon() -> bool {
    let mut cmd = paths::self_command("nfua-clipboard");
    cmd.arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    paths::spawn_reaped(&mut cmd).is_ok()
}

fn cmd_restart(sock: &Path) -> i32 {
    if env::vars().any(|(k, _)| k.starts_with("CLAUDE"))
        && env::var("NFUA_CLIPBOARD_SERVER")
            .map(|v| v.is_empty())
            .unwrap_or(true)
    {
        eprintln!(
            "nfua-clipboard: --restart refused inside an automation session without $NFUA_CLIPBOARD_SERVER"
        );
        return 1;
    }
    let _ = ipc::ask(sock, "QUIT", Duration::from_secs(2));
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
    if !spawn_detached_daemon() {
        eprintln!("nfua-clipboard: restart failed");
        return 1;
    }
    let dl2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl2 {
        if matches!(
            ipc::ask(sock, "PING", Duration::from_millis(200)),
            AskResult::Reply(_)
        ) {
            println!("nfua-clipboard: restarted");
            return 0;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    eprintln!("nfua-clipboard: restart timed out");
    1
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let action = parse_cli_action(&args);
    let keys = key_table();
    let sock = socket_path();

    match action {
        ClipCliAction::Help => {
            println!(
                "usage: nfua-clipboard-rs [--daemon | --show | --toggle | --emoji [--toggle] | --hide | --standalone [--emoji] [--shot FILE] | --status | --stats | --get K | --set K=V | --keys [--json] | --pin N | --unpin N | --clear | --restore | --quit | --restart]"
            );
            std::process::exit(0);
        }
        ClipCliAction::Hook => {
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
                    let st = ClipStore::open(data_dir(), 25, 100, 256);
                    let th = theme::current_theme();
                    let mut m = Map::new();
                    m.insert("visible".into(), json!(false));
                    m.insert("items".into(), json!(st.items.len()));
                    m.insert(
                        "pinned".into(),
                        json!(st.items.iter().filter(|i| i.pinned).count()),
                    );
                    m.insert("config_file".into(), json!(config_path().to_string_lossy()));
                    m.insert(
                        "apps_theme".into(),
                        json!(if th.apps_mode == ThemeMode::Light { "light" } else { "dark" }),
                    );
                    m.insert("ui_style".into(), json!(theme::ui_style().as_str()));
                    m
                },
                || ipc::lock_pid(APP),
                &mut out,
                &mut err,
            )
            .unwrap_or(2);
            std::process::exit(rc);
        }
        ClipCliAction::Daemon => std::process::exit(run_runtime(false, false, false, None)),
        ClipCliAction::Standalone(shot, emoji) => {
            std::process::exit(run_runtime(true, emoji, true, shot));
        }
        ClipCliAction::Show => {
            if matches!(ipc::ask(&sock, "SHOW", Duration::from_secs(3)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            std::process::exit(run_runtime(true, false, false, None));
        }
        ClipCliAction::Toggle => {
            if matches!(ipc::ask(&sock, "TOGGLE", Duration::from_secs(3)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            std::process::exit(run_runtime(true, false, false, None));
        }
        ClipCliAction::Emoji { toggle } => {
            let cmd = if toggle { "EMOJI_TOGGLE" } else { "EMOJI" };
            if matches!(ipc::ask(&sock, cmd, Duration::from_secs(3)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            std::process::exit(run_runtime(true, true, false, None));
        }
        ClipCliAction::Hide => {
            let _ = ipc::ask(&sock, "HIDE", Duration::from_secs(2));
            std::process::exit(0);
        }
        ClipCliAction::Quit => {
            let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
            std::process::exit(0);
        }
        ClipCliAction::Restart => std::process::exit(cmd_restart(&sock)),
        ClipCliAction::Stats => {
            if let AskResult::Reply(r) = ipc::ask(&sock, "STATS", Duration::from_secs(2)) {
                println!("{r}");
                std::process::exit(0);
            }
            eprintln!("nfua-clipboard: daemon not running");
            std::process::exit(1);
        }
        ClipCliAction::Clear => {
            if matches!(ipc::ask(&sock, "CLEAR", Duration::from_secs(2)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            eprintln!("nfua-clipboard: daemon not running");
            std::process::exit(1);
        }
        ClipCliAction::Restore => {
            if matches!(ipc::ask(&sock, "RESTORE", Duration::from_secs(2)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            eprintln!("nfua-clipboard: daemon not running");
            std::process::exit(1);
        }
        ClipCliAction::Pin(ref n_opt) | ClipCliAction::Unpin(ref n_opt) => {
            let is_pin = matches!(action, ClipCliAction::Pin(_));
            let flag = if is_pin { "--pin" } else { "--unpin" };
            let Some(n) = n_opt.as_ref() else {
                eprintln!("nfua-clipboard: {flag} requires index N");
                std::process::exit(2);
            };
            let cmd = if is_pin { "PIN" } else { "UNPIN" };
            match ipc::ask(&sock, &format!("{cmd}\t{n}"), Duration::from_secs(2)) {
                AskResult::Reply(r) if r == "OK" => std::process::exit(0),
                AskResult::Reply(r) => {
                    eprintln!("nfua-clipboard: {r}");
                    std::process::exit(1);
                }
                _ => {
                    eprintln!("nfua-clipboard: daemon not running");
                    std::process::exit(1);
                }
            }
        }
        ClipCliAction::Unknown(other) => {
            eprintln!("nfua-clipboard: unknown argument: {other}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_keysym_to_char_latin_and_ukrainian() {
        assert_eq!(keysym_to_char(0x0041), Some('A'));
        assert_eq!(keysym_to_char(0x06a4), Some('є'));
        assert_eq!(keysym_to_char(0x06a6), Some('і'));
        assert_eq!(keysym_to_char(0x06a7), Some('ї'));
        assert_eq!(keysym_to_char(0x06ad), Some('ґ'));
        assert_eq!(keysym_to_char(0x0100_0404), Some('Є'));
        assert_eq!(keysym_to_char(0xff1b), None);
    }

    #[test]
    fn test_cli_emoji_and_restart_parsing() {
        assert_eq!(
            parse_cli_action(&["--emoji".into()]),
            ClipCliAction::Emoji { toggle: false }
        );
        assert_eq!(
            parse_cli_action(&["--emoji".into(), "--toggle".into()]),
            ClipCliAction::Emoji { toggle: true }
        );
        assert_eq!(
            parse_cli_action(&["--toggle".into(), "--emoji".into()]),
            ClipCliAction::Emoji { toggle: true }
        );
        assert_eq!(
            parse_cli_action(&["--restart".into()]),
            ClipCliAction::Restart
        );
        assert_eq!(
            parse_cli_action(&["--daemon".into()]),
            ClipCliAction::Daemon
        );
    }
}
