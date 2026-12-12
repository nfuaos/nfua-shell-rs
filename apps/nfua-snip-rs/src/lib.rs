//! `nfua-snip-rs`: 1:1 native Rust 4K MIT-SHM screenshot, region/window/color-picker,
//! marker editor, OCR, and post-capture bar daemon & standalone tool for NFUA OS.
//!
//! - Instant 4K MIT-SHM root capture (`< 30 ms`) with zero-flicker 160 Hz dirty-rect drag.
//! - Uses `nfua_common_rs::{xcursor, clipboard, shm_surface, text, theme, window_geom, wheel}`
//!   and RAII grab guards so leaked X11 grabs are compile-time impossible.
//! - R12 grab-safe polling (`XQueryPointer` + `XQueryKeymap` with layout-independent physical
//!   keycodes) so snips and delayed countdowns work seamlessly even under foreign grabs.
//! - Immediately drops the 32 MB 4K frame + detaches MIT-SHM + `malloc_trim(0)` on hide/save/cancel.

mod capture;
mod draw;
mod editor;

use std::collections::{HashSet, VecDeque};
use std::env;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::dialogs::{self, ModalHost, UnsavedChoice};
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, create_popup_window, detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeTarget};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::shm;
use x11rb::protocol::xproto::{
    Allow, ConfigureWindowAux, ConnectionExt, EventMask, GrabMode, GrabStatus, MapState,
    StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::capture::{is_agent_env_key, OcrOutcome, RawFrame};
use crate::draw::{
    DragButton, HintAction, OverlayMode, OverlayRenderState, PxRect,
};
use crate::editor::{EditorAction, EditorWin, PinnedWin, PostBarAction, PostBarWin};

const APP: &str = "snip";
const DRAG_MIN_LOGICAL: f32 = 4.0;
const GRAB_RETRY_ATTEMPTS: usize = 5;
const GRAB_RETRY_STEP_MS: u64 = 10;
const GRAB_BG_RETRY_MS: u64 = 30;
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(200);
const OVERLAY_TIMEOUT: Duration = Duration::from_secs(120);
const QUICK_SAVE_TOAST_MS: u64 = 1600;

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
    let raw = env::var("DISPLAY").unwrap_or_default();
    let trimmed = if let Some(colon) = raw.rfind(':') {
        if let Some(dot) = raw[colon..].find('.') {
            &raw[..colon + dot]
        } else {
            raw.as_str()
        }
    } else {
        raw.as_str()
    };
    trimmed.replace('/', "_")
}

fn socket_path() -> PathBuf {
    paths::runtime_dir().join(format!("snip{}.sock", display_tag()))
}

fn painted_marker_path() -> PathBuf {
    paths::runtime_dir().join(format!("snip{}.painted", display_tag()))
}

fn config_path() -> PathBuf {
    if let Ok(s) = env::var("SNIP_CONFIG") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("snip")
        .join("settings.json")
}

fn lock_poll_due(last_poll: Option<Instant>, now: Instant, interval: Duration) -> bool {
    last_poll.is_none_or(|t| now.saturating_duration_since(t) >= interval)
}

fn overlay_timed_out(opened_at: Option<Instant>, now: Instant, max_age: Duration) -> bool {
    opened_at.is_some_and(|at| now.saturating_duration_since(at) >= max_age)
}

fn absolutize_output_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--output FILE is needed".into());
    }
    if trimmed.contains('\0') || trimmed.contains('\n') || trimmed.contains('\r') {
        return Err("--output FILE contains invalid control characters".into());
    }
    let expanded = expand_tilde(raw);
    if expanded.is_absolute() {
        return Ok(expanded);
    }
    std::path::absolute(&expanded)
        .map_err(|e| format!("cannot resolve output path {raw:?}: {e}"))
}

fn session_locked() -> bool {
    if env::var("SNIP_TEST").as_deref() == Ok("1") {
        if let Ok(v) = env::var("SNIP_LOCKED") {
            return matches!(v.trim(), "1" | "true" | "yes" | "on");
        }
    }
    lockwatch::is_session_locked()
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "save_dir",
        KeySpec::text(
            "~/Desktop/Screenshots",
            512,
            false,
            "folder for the PNGs (created when missing)",
        ),
    );
    t.insert(
        "file_prefix",
        KeySpec::text("Snip", 32, false, "<prefix>_YYYYMMDD_HHMMSS_N.png"),
    );
    t.insert(
        "default_delay",
        KeySpec::int(0, 0, 30, "seconds before every Print snip (0 = none)"),
    );
    t.insert(
        "long_delay",
        KeySpec::int(9, 1, 60, "seconds for the overlay key 9 (3 and 5 are fixed)"),
    );
    t.insert(
        "ocr_langs",
        KeySpec::text(
            "auto",
            64,
            false,
            "\"auto\" = eng+ukr as installed, or e.g. eng, eng+ukr",
        ),
    );
    t.insert(
        "marker_width",
        KeySpec::int(4, 1, 20, "editor marker, logical px"),
    );
    t.insert(
        "marker_color",
        KeySpec::word(
            "red",
            &["red", "yellow", "green", "blue", "black", "white"],
            "colour the editor starts with",
        ),
    );
    t.insert(
        "png_quality",
        KeySpec::int(80, 0, 100, "PNG quality: 80 = fast zlib level 1, 100 = smallest"),
    );
    t.insert(
        "post_capture_bar",
        KeySpec::bool(
            false,
            "show floating micro-bar after snip (Pin, Copy text, Annotate, Show in folder)",
        ),
    );
    t
}

fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        return paths::home_dir().join(rest);
    }
    if p == "~" {
        return paths::home_dir();
    }
    PathBuf::from(p)
}

fn effective_save_dir(settings: &Map<String, Value>) -> PathBuf {
    if let Ok(d) = env::var("SNIP_DIR") {
        if !d.is_empty() {
            return expand_tilde(&d);
        }
    }
    let s = settings
        .get("save_dir")
        .and_then(|v| v.as_str())
        .unwrap_or("~/Desktop/Screenshots");
    expand_tilde(s)
}

fn setting_i64(settings: &Map<String, Value>, key: &str, default: i64) -> i64 {
    settings.get(key).and_then(|v| v.as_i64()).unwrap_or(default)
}

fn setting_bool(settings: &Map<String, Value>, key: &str, default: bool) -> bool {
    settings
        .get(key)
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

fn setting_str<'a>(settings: &'a Map<String, Value>, key: &str, default: &'a str) -> &'a str {
    settings
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or(default)
}

// ---------------------------------------------------------------------------
// RAII Best-Effort Grab Guard (R12-safe: failure to grab NEVER cancels snip!)
// ---------------------------------------------------------------------------

/// Keyboard + pointer grab for the overlay, held as one unit: both or neither.
///
/// A half grab (keyboard without pointer, or the other way round) is never kept: the part
/// that succeeded is released at once and the overlay runs on the R12 keymap / pointer
/// polling until a later retry gets both. The guard also carries its own lifetime
/// deadline, which the host loop enforces independently of the overlay state.
struct BestEffortGrab<'a> {
    conn: &'a RustConnection,
    held: bool,
    last_retry: Instant,
    expires_at: Instant,
}

impl<'a> BestEffortGrab<'a> {
    fn grab_kbd(conn: &RustConnection, win: Window) -> bool {
        conn.grab_keyboard(
            true,
            win,
            x11rb::CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.status == GrabStatus::SUCCESS)
    }

    fn grab_ptr(conn: &RustConnection, win: Window, cursor: u32) -> bool {
        conn.grab_pointer(
            true,
            win,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            cursor,
            x11rb::CURRENT_TIME,
        )
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.status == GrabStatus::SUCCESS)
    }

    /// Take keyboard and pointer together. If either fails, whatever was taken is released
    /// before returning `false`, so the server never sees a half grab from us.
    fn grab_both(conn: &RustConnection, win: Window, cursor: u32) -> bool {
        if !Self::grab_kbd(conn, win) {
            return false;
        }
        if Self::grab_ptr(conn, win, cursor) {
            return true;
        }
        let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = conn.flush();
        false
    }

    /// Acquire keyboard + pointer grabs with bounded retry so launches from Desktop
    /// double-click or launcher menus settle cleanly without ever blocking or cancelling
    /// under permanent foreign grabs (R12).
    fn try_acquire_with_retry(
        conn: &'a RustConnection,
        win: Window,
        cursor: u32,
        max_attempts: usize,
        step_ms: u64,
        lifetime: Duration,
    ) -> Self {
        let mut held = false;
        let attempts = max_attempts.max(1);
        for attempt in 0..attempts {
            held = Self::grab_both(conn, win, cursor);
            if held {
                break;
            }
            if attempt + 1 < attempts {
                std::thread::sleep(Duration::from_millis(step_ms));
            }
        }
        let _ = conn.flush();
        let now = Instant::now();
        Self {
            conn,
            held,
            last_retry: now,
            expires_at: now + lifetime,
        }
    }

    /// Non-blocking periodic retry while overlay is open: picks up both grabs the instant a
    /// transient Desktop double-click release completes.
    fn retry_missing(&mut self, win: Window, cursor: u32) {
        if self.held || self.last_retry.elapsed() < Duration::from_millis(GRAB_BG_RETRY_MS) {
            return;
        }
        self.held = Self::grab_both(self.conn, win, cursor);
        self.last_retry = Instant::now();
        let _ = self.conn.flush();
    }

    fn expired(&self, now: Instant) -> bool {
        now >= self.expires_at
    }
}

impl Drop for BestEffortGrab<'_> {
    fn drop(&mut self) {
        if self.held {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        }
        let _ = self
            .conn
            .allow_events(Allow::ASYNC_BOTH, x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
    }
}

// ---------------------------------------------------------------------------
// Ready / painted markers: never written on the grab-owning thread
// ---------------------------------------------------------------------------

/// Write `1` to a marker file without ever blocking and without following a symlink.
///
/// The path is opened `O_NOFOLLOW | O_NONBLOCK`, so a FIFO without a reader fails with
/// `ENXIO` instead of waiting. What was opened must be a regular file owned by us; any
/// other target (FIFO with a reader, device, symlink, foreign file) is replaced by a fresh
/// private file renamed into place, which never opens the old target at all.
fn write_marker_file(path: &Path) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let opened = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path);
    if let Ok(mut f) = opened {
        let own_regular = f
            .metadata()
            .is_ok_and(|m| m.file_type().is_file() && m.uid() == paths::effective_uid());
        if own_regular {
            f.set_len(0)?;
            return f.write_all(b"1");
        }
    }

    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "marker path has no file name"))?;
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let tmp = dir.join(format!(
        ".{}.{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let res = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&tmp)
        .and_then(|mut f| f.write_all(b"1"))
        .and_then(|_| fs::rename(&tmp, path));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Write a marker from a short-lived worker thread, so a slow or hostile path can never
/// stall the thread that owns the overlay grabs. Best effort: nothing is reported back.
fn write_marker_detached(path: PathBuf) {
    let _ = std::thread::Builder::new()
        .name("snip-marker".into())
        .spawn(move || {
            let _ = write_marker_file(&path);
        });
}

/// Caller-supplied ready marker (`-` or empty means none).
fn ready_marker_path(raw: Option<&str>) -> Option<PathBuf> {
    raw.filter(|s| !s.is_empty() && *s != "-").map(PathBuf::from)
}

// ---------------------------------------------------------------------------
// Window Enumeration & Physical Keymap Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum OverlayKey {
    Esc,
    W,
    T,
    C,
    B,
    K3,
    K5,
    K9,
    K0,
}

struct OverlayKeycodes {
    esc: Option<u8>,
    w: Option<u8>,
    t: Option<u8>,
    c: Option<u8>,
    b: Option<u8>,
    k3: Option<u8>,
    k5: Option<u8>,
    k9: Option<u8>,
    k0: Option<u8>,
    kp3: Option<u8>,
    kp5: Option<u8>,
    kp9: Option<u8>,
    kp0: Option<u8>,
}

impl OverlayKeycodes {
    const ALL_KEYS: [OverlayKey; 9] = [
        OverlayKey::Esc,
        OverlayKey::W,
        OverlayKey::T,
        OverlayKey::C,
        OverlayKey::B,
        OverlayKey::K3,
        OverlayKey::K5,
        OverlayKey::K9,
        OverlayKey::K0,
    ];

    fn from_phys(phys: &PhysicalKeys) -> Self {
        Self {
            esc: phys.code_for_keysym(XK_ESCAPE).or(Some(9)),
            w: phys.code_for_keysym(0x0077).or(Some(25)),
            t: phys.code_for_keysym(0x0074).or(Some(28)),
            c: phys.code_for_keysym(0x0063).or(Some(54)),
            b: phys.code_for_keysym(0x0062).or(Some(56)),
            k3: phys.code_for_keysym(0x0033).or(Some(12)),
            k5: phys.code_for_keysym(0x0035).or(Some(14)),
            k9: phys.code_for_keysym(0x0039).or(Some(18)),
            k0: phys.code_for_keysym(0x0030).or(Some(19)),
            kp3: phys.code_for_keysym(0xffb3),
            kp5: phys.code_for_keysym(0xffb5),
            kp9: phys.code_for_keysym(0xffb9),
            kp0: phys.code_for_keysym(0xffb0),
        }
    }

    fn is_down(&self, keymap: &[u8; 32], k: OverlayKey) -> bool {
        match k {
            OverlayKey::Esc => key_down_in_keymap(keymap, self.esc),
            OverlayKey::W => key_down_in_keymap(keymap, self.w),
            OverlayKey::T => key_down_in_keymap(keymap, self.t),
            OverlayKey::C => key_down_in_keymap(keymap, self.c),
            OverlayKey::B => key_down_in_keymap(keymap, self.b),
            OverlayKey::K3 => {
                key_down_in_keymap(keymap, self.k3) || key_down_in_keymap(keymap, self.kp3)
            }
            OverlayKey::K5 => {
                key_down_in_keymap(keymap, self.k5) || key_down_in_keymap(keymap, self.kp5)
            }
            OverlayKey::K9 => {
                key_down_in_keymap(keymap, self.k9) || key_down_in_keymap(keymap, self.kp9)
            }
            OverlayKey::K0 => {
                key_down_in_keymap(keymap, self.k0) || key_down_in_keymap(keymap, self.kp0)
            }
        }
    }

    fn resolve_keycode(&self, kc: u8) -> Option<OverlayKey> {
        let m = Some(kc);
        if m == self.esc {
            Some(OverlayKey::Esc)
        } else if m == self.w {
            Some(OverlayKey::W)
        } else if m == self.t {
            Some(OverlayKey::T)
        } else if m == self.c {
            Some(OverlayKey::C)
        } else if m == self.b {
            Some(OverlayKey::B)
        } else if m == self.k3 || m == self.kp3 {
            Some(OverlayKey::K3)
        } else if m == self.k5 || m == self.kp5 {
            Some(OverlayKey::K5)
        } else if m == self.k9 || m == self.kp9 {
            Some(OverlayKey::K9)
        } else if m == self.k0 || m == self.kp0 {
            Some(OverlayKey::K0)
        } else {
            None
        }
    }
}

fn key_down_in_keymap(keymap: &[u8; 32], kc: Option<u8>) -> bool {
    let Some(k) = kc else {
        return false;
    };
    let byte = (k / 8) as usize;
    let bit = k % 8;
    byte < 32 && ((keymap[byte] >> bit) & 1) != 0
}

/// Enumerate visible top-level windows (topmost first, including override-redirect popups
/// matching Python `window_rects`), skipping our own windows.
fn list_window_rects(conn: &RustConnection, root: Window, skip: &[Window]) -> Vec<PxRect> {
    let Some(rep) = conn.query_tree(root).ok().and_then(|c| c.reply().ok()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for &w in rep.children.iter().rev() {
        if skip.contains(&w) {
            continue;
        }
        let Ok(attr) = conn
            .get_window_attributes(w)
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            continue;
        };
        if attr.map_state != MapState::VIEWABLE || attr.class != WindowClass::INPUT_OUTPUT {
            continue;
        }
        let Ok(g) = conn
            .get_geometry(w)
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            continue;
        };
        if g.width < 24 || g.height < 24 {
            continue;
        }
        let bw = g.border_width as i32;
        out.push(PxRect::new(
            g.x as i32,
            g.y as i32,
            g.width as i32 + 2 * bw,
            g.height as i32 + 2 * bw,
        ));
    }
    out
}

/// Every window this process owns, so window-capture mode never offers our own
/// overlay, editor, post-capture bar, toast or pinned snips as a target.
fn own_windows(
    ov_win: Window,
    clip_win: Window,
    editor_win: &Option<EditorWin>,
    post_bar: &Option<PostBarWin>,
    toast_win: &Option<ToastState>,
    pinned_wins: &[PinnedWin],
) -> Vec<Window> {
    let mut skip = vec![ov_win, clip_win];
    skip.extend(editor_win.as_ref().map(|e| e.zfw.window));
    skip.extend(post_bar.as_ref().map(|b| b.win));
    skip.extend(toast_win.as_ref().map(|t| t.win));
    skip.extend(pinned_wins.iter().map(|p| p.win));
    skip
}

/// Poll timeout (ms) for the main loop: the time until the earliest pending deadline,
/// rounded up, or `-1` (sleep until an event) when nothing is due. `tick_ms` is a fixed
/// fast tick for states that must poll the server (overlay / countdown keymap) or a
/// worker (OCR).
fn poll_timeout_ms(now: Instant, tick_ms: Option<i32>, deadlines: &[Option<Instant>]) -> i32 {
    let mut best: Option<i32> = tick_ms;
    for d in deadlines.iter().flatten() {
        let ms = d.saturating_duration_since(now).as_micros().div_ceil(1000);
        let ms = ms.min(i32::MAX as u128) as i32;
        best = Some(best.map_or(ms, |b| b.min(ms)));
    }
    best.unwrap_or(-1)
}

fn hovered_window_rect(windows: &[PxRect], px: i32, py: i32, scr_w: i32, scr_h: i32) -> Option<PxRect> {
    for &r in windows {
        if r.contains(px, py) {
            let clamped = r.clamp(scr_w, scr_h);
            if !clamped.is_empty() {
                return Some(clamped);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Toast Popup State
// ---------------------------------------------------------------------------

struct ToastState {
    win: Window,
    gc: u32,
    depth: u8,
    surface: ShmSurface,
    expires_at: Instant,
}

impl ToastState {
    fn open(
        conn: &RustConnection,
        screen_num: usize,
        text: &mut Option<TextEngine>,
        msg: String,
        ms: u64,
        scale: f32,
    ) -> Option<Self> {
        let scr = &conn.setup().roots[screen_num];
        let scr_w = scr.width_in_pixels as i32;
        let scr_h = scr.height_in_pixels as i32;
        let depth = scr.root_depth;
        let (w, h) = draw::toast_dims(text, &msg, scale);
        let (px, py) = conn
            .query_pointer(scr.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (r.root_x as i32, r.root_y as i32))
            .unwrap_or((scr_w / 2, scr_h / 2));
        let off = (16.0 * scale).round() as i32;
        let wx = (px + off).min(scr_w - w as i32).max(0);
        let wy = (py + off).min(scr_h - h as i32).max(0);
        let (win, gc) = create_popup_window(
            conn,
            screen_num,
            wx as i16,
            wy as i16,
            w as u16,
            h as u16,
            EventMask::EXPOSURE,
        )
        .ok()?;
        let mut surface = ShmSurface::new(conn);
        surface.ensure_size(conn, w, h);
        draw::render_toast(&mut surface, text, &msg, scale);
        let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        let _ = conn.map_window(win);
        let _ = surface.present(conn, win, gc, depth);
        let _ = conn.flush();
        Some(Self {
            win,
            gc,
            depth,
            surface,
            expires_at: Instant::now() + Duration::from_millis(ms),
        })
    }

    fn destroy(mut self, conn: &RustConnection) {
        self.surface.release(conn);
        let _ = conn.destroy_window(self.win);
        let _ = conn.free_gc(self.gc);
        let _ = conn.flush();
    }
}

fn quick_save_toast_message(path: &Path) -> String {
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Screenshot.png");
    format!("Screenshot saved: {fname}")
}

/// Standalone `--quick-save` runner: captures full active monitor, saves atomic PNG into
/// `effective_save_dir`, copies to X11 clipboard while showing a 1.6 s toast, then exits cleanly.
fn run_quick_save_standalone(keys: &KeyTable) -> i32 {
    shm_surface::configure_glibc_allocator();
    install_signals();
    if session_locked() {
        eprintln!("snip: session is locked");
        return 1;
    }
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("snip: cannot open display: {e}");
            return 1;
        }
    };
    let scr = &conn.setup().roots[screen_num];
    let root = scr.root;
    let scr_w = scr.width_in_pixels as u32;
    let scr_h = scr.height_in_pixels as u32;
    let shm_ok = shm::query_version(&conn)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    let eff = keys.effective(&config::read(&config_path()));
    let save_dir = effective_save_dir(&eff);
    let q = setting_i64(&eff, "png_quality", 80);

    let (saved_path, png_bytes) =
        match capture::do_quick_save(&conn, root, scr_w, scr_h, shm_ok, &save_dir, q) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("snip: {e}");
                return 1;
            }
        };

    println!("{}", saved_path.display());
    let _ = io::Write::flush(&mut io::stdout());

    let mut clipboard = ClipboardManager::new(&conn).ok();
    let clip_win = create_popup_window(
        &conn,
        screen_num,
        -10,
        -10,
        1,
        1,
        EventMask::PROPERTY_CHANGE,
    )
    .ok()
    .map(|(w, _)| w);
    if let (Some(ref mut cb), Some(cw)) = (&mut clipboard, clip_win) {
        cb.set_png(&conn, cw, png_bytes);
    }

    let scale = detect_scale_strict(Some(&conn), screen_num);
    let ui_fam = theme::ui_font_family();
    let mut text_engine = TextEngine::new(ui_fam.as_deref());
    if let Some(ref mut eng) = text_engine {
        eng.set_mode(match theme::font_smoothing() {
            FontSmoothing::Off => TextMode::HardPixel,
            FontSmoothing::On => TextMode::Smooth,
        });
    }

    let msg = quick_save_toast_message(&saved_path);
    let toast = ToastState::open(
        &conn,
        screen_num,
        &mut text_engine,
        msg,
        QUICK_SAVE_TOAST_MS,
        scale,
    );
    if let Some(toast) = toast {
        let xfd = conn.stream().as_raw_fd();
        while !STOP_REQUESTED.load(Ordering::Relaxed) {
            while let Ok(Some(ev)) = conn.poll_for_event() {
                match ev {
                    Event::SelectionRequest(req) => {
                        if let Some(ref mut cb) = clipboard {
                            cb.handle_selection_request(&conn, &req);
                        }
                    }
                    Event::SelectionClear(ev) => {
                        if let Some(ref mut cb) = clipboard {
                            cb.handle_selection_clear(&ev);
                        }
                    }
                    Event::Expose(e) if e.count == 0 && e.window == toast.win => {
                        let _ = toast.surface.present(&conn, toast.win, toast.gc, toast.depth);
                    }
                    _ => {}
                }
            }
            let _ = conn.flush();
            let now = Instant::now();
            if now >= toast.expires_at {
                break;
            }
            let timeout_ms = poll_timeout_ms(now, None, &[Some(toast.expires_at)]);
            let mut pfd = libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe {
                libc::poll(&mut pfd, 1, timeout_ms);
            }
        }
        toast.destroy(&conn);
    }
    if let Some(cw) = clip_win {
        let _ = conn.destroy_window(cw);
        let _ = conn.flush();
    }
    0
}

// ---------------------------------------------------------------------------
// Initial Launch Request (shared between Daemon & Standalone modes)
// ---------------------------------------------------------------------------

/// Store one `--set` / `SET` value in the settings file.
fn apply_setting(key: &str, value: Value) -> Result<(), String> {
    let mut obj = Map::new();
    obj.insert(key.to_string(), value);
    config::merge_write(&config_path(), &obj, &[], true)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Socket verbs that start or change a capture; refused while the unsaved-changes prompt
/// is open (the user has to answer it first).
const CAPTURE_VERBS: &[&str] = &[
    "snip", "snipwin", "snippaint", "pickcolor", "snipbar", "quicksave", "full", "delay",
    "cancel", "shot",
];

/// What happened on the socket while the unsaved-changes prompt was open.
#[derive(Debug, Default)]
struct PromptOutcome {
    quit: bool,
    settings_changed: bool,
    clip_lost: bool,
}

/// Socket reply while the unsaved-changes prompt is open. Status and settings keep
/// working; captures get a clean `ERR busy` instead of a timeout.
fn prompt_ipc_reply(
    line: &str,
    keys: &KeyTable,
    status: &Map<String, Value>,
    stats: &str,
    outcome: &mut PromptOutcome,
) -> String {
    let trimmed = line.trim();
    if let Some(r) = cli::serve_hook(
        trimmed,
        keys,
        || keys.effective(&config::read(&config_path())),
        |k, v| {
            outcome.settings_changed = true;
            apply_setting(k, v)
        },
        || status.clone(),
    ) {
        return r;
    }
    match trimmed.split_whitespace().next().unwrap_or("") {
        "PING" => "PONG".into(),
        "QUIT" => {
            outcome.quit = true;
            "OK".into()
        }
        "stats" => stats.to_string(),
        verb if CAPTURE_VERBS.contains(&verb) => "ERR busy".into(),
        _ => "ERR unknown command".into(),
    }
}

/// Keeps the daemon alive while the editor's unsaved-changes prompt runs its own loop:
/// CLIPBOARD requests are answered live, the socket is served, our other windows repaint,
/// and every other event is queued in order and replayed once the prompt closes.
struct PromptHost<'a> {
    conn: &'a RustConnection,
    clipboard: &'a mut ClipboardManager,
    server: Option<&'a mut LineServer>,
    keys: &'a KeyTable,
    status: &'a Map<String, Value>,
    stats: &'a str,
    editor: Window,
    pinned: &'a [PinnedWin],
    post_bar: Option<&'a PostBarWin>,
    toast: Option<&'a ToastState>,
    deferred: &'a mut Vec<Event>,
    outcome: &'a mut PromptOutcome,
}

impl PromptHost<'_> {
    /// Repaint one of our own non-editor windows; `false` if `win` is none of them.
    fn present_own(&self, win: Window) -> bool {
        if let Some(pw) = self.pinned.iter().find(|p| p.win == win) {
            let _ = pw.surface.present(self.conn, pw.win, pw.gc, pw.depth);
        } else if let Some(b) = self.post_bar.filter(|b| b.win == win) {
            let _ = b.surface.present(self.conn, b.win, b.gc, b.depth);
        } else if let Some(t) = self.toast.filter(|t| t.win == win) {
            let _ = t.surface.present(self.conn, t.win, t.gc, t.depth);
        } else {
            return false;
        }
        let _ = self.conn.flush();
        true
    }
}

impl ModalHost for PromptHost<'_> {
    fn foreign_event(&mut self, ev: Event) {
        match ev {
            Event::SelectionRequest(req) => {
                self.clipboard.handle_selection_request(self.conn, &req);
            }
            Event::SelectionClear(sc) => {
                self.clipboard.handle_selection_clear(&sc);
                if !self.clipboard.owns_clipboard() {
                    self.outcome.clip_lost = true;
                }
            }
            Event::Expose(e) if e.count == 0 && self.present_own(e.window) => {}
            // The prompt is modal for the editor: input aimed at it is dropped, not queued,
            // so nothing typed or clicked there replays after the prompt closes.
            Event::KeyPress(e) if e.event == self.editor => {}
            Event::KeyRelease(e) if e.event == self.editor => {}
            Event::ButtonPress(e) if e.event == self.editor => {}
            Event::ButtonRelease(e) if e.event == self.editor => {}
            Event::MotionNotify(e) if e.event == self.editor => {}
            Event::ClientMessage(e) if e.window == self.editor => {}
            other => self.deferred.push(other),
        }
    }

    fn wait_fds(&mut self, fds: &mut Vec<std::os::fd::RawFd>) {
        if let Some(srv) = self.server.as_deref() {
            fds.push(srv.listener_fd());
            fds.extend(srv.client_fds_iter());
        }
    }

    fn service(&mut self) {
        let Some(srv) = self.server.as_deref_mut() else {
            return;
        };
        let (keys, status, stats) = (self.keys, self.status, self.stats);
        let outcome = &mut *self.outcome;
        let _ = srv.poll_once(|line, _peer| Some(prompt_ipc_reply(line, keys, status, stats, outcome)));
    }

    fn wants_close(&self) -> bool {
        self.outcome.quit
    }
}

#[derive(Debug, Clone)]
struct SnipRequest {
    mode: OverlayMode,
    open_in_paint: bool,
    force_bar: Option<bool>,
    ready_file: Option<String>,
}

// ---------------------------------------------------------------------------
// Unified Event Loop Host (Resident Daemon OR Standalone One-Shot)
// ---------------------------------------------------------------------------

fn run_host(daemon_mode: bool, initial_req: Option<SnipRequest>) -> i32 {
    shm_surface::configure_glibc_allocator();
    install_signals();

    let tag = display_tag();
    let sock = socket_path();
    let lock_name = if daemon_mode {
        format!("snip{tag}.daemon")
    } else {
        format!("snip{tag}")
    };
    let mut instance_lock = match InstanceLock::acquire_app(&lock_name) {
        Ok(Some(l)) => Some(l),
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("snip: lock error: {e}");
            return 1;
        }
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("snip: cannot open display: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let scr_w = screen.width_in_pixels as u32;
    let scr_h = screen.height_in_pixels as u32;

    let shm_ok = shm::query_version(&conn)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    let mut clipboard = match ClipboardManager::new(&conn) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("snip: clipboard init: {e}");
            return 1;
        }
    };

    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let phys_keys = PhysicalKeys::from_connection(&conn);
    let okc = OverlayKeycodes::from_phys(&phys_keys);
    let keys = key_table();
    let mut settings = keys.effective(&config::read(&config_path()));

    let (ov_win, ov_gc) = match create_popup_window(
        &conn,
        screen_num,
        0,
        0,
        scr_w as u16,
        scr_h as u16,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("snip: create overlay window: {e}");
            return 1;
        }
    };

    // Tiny hidden clipboard owner window
    let (clip_win, _) = match create_popup_window(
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
            eprintln!("snip: create clip window: {e}");
            return 1;
        }
    };

    let mut server = if daemon_mode {
        match LineServer::bind(&sock) {
            Ok(Some(s)) => Some(s),
            Ok(None) => return 0,
            Err(e) => {
                eprintln!("snip: bind socket: {e}");
                return 1;
            }
        }
    } else {
        None
    };

    let mut watcher = FileWatcher::new(&[
        theme::theme_file(),
        theme::fonts_file(),
        config_path(),
        i18n::locale_file(),
    ])
    .ok();
    let mut active_locale = i18n::active_locale();

    let mut apps_theme = theme::current_theme().mode(ThemeTarget::Apps);
    let mut text_mode = match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    };
    let ui_fam = theme::ui_font_family();
    let mut text_engine = TextEngine::new(ui_fam.as_deref());
    if let Some(ref mut eng) = text_engine {
        eng.set_mode(text_mode);
    }
    let mut ov_surface = ShmSurface::new(&conn);

    // Overlay state (all 4K frame memory dropped immediately on close!)
    let mut overlay_open = false;
    let mut overlay_opened_at: Option<Instant> = None;
    let mut lock_poll_at: Option<Instant> = None;
    let mut overlay_mode = OverlayMode::Region;
    let mut overlay_started = false;
    let mut overlay_open_in_paint = false;
    let mut overlay_force_bar: Option<bool> = None;
    let mut raw_frame: Option<RawFrame> = None;
    let mut grab_guard: Option<BestEffortGrab<'_>> = None;
    let mut drag_btn: Option<DragButton> = None;
    let mut drag_start: (i32, i32) = (0, 0);
    let mut drag_cur: (i32, i32) = (0, 0);
    let mut dragged = false;
    let mut press_from_poll = false;
    let mut last_btn_mask: u16 = 0;
    let mut prev_keymap = [0u8; 32];
    let mut key_seen: HashSet<OverlayKey> = HashSet::new();
    let mut color_fmt_idx: u8 = 0;
    let mut cached_windows: Option<Vec<PxRect>> = None;
    let mut win_hover: Option<PxRect> = None;
    let mut hint_hits: Vec<(PxRect, HintAction)> = Vec::new();
    let mut hint_pressed: Option<HintAction> = None;
    let mut deco_bounds = PxRect::default();

    // Countdown state
    let mut countdown_until: Option<Instant> = None;
    let mut countdown_shoot_at: Option<Instant> = None;
    let mut countdown_last_sec: u64 = 0;
    let mut countdown_req: Option<SnipRequest> = None;

    // Secondary windows (Editor, PostCaptureBar, PinnedWindows, Toast)
    let mut editor_win: Option<EditorWin> = None;
    let mut post_bar: Option<PostBarWin> = None;
    let mut pinned_wins: Vec<PinnedWin> = Vec::new();
    let mut toast_win: Option<ToastState> = None;

    // Async OCR worker channel
    let mut ocr_rx: Option<Receiver<OcrOutcome>> = None;
    let mut ocr_quit_on_empty = false;

    // Standalone lifecycle tracking
    let mut standalone_delivered_at: Option<Instant> = None;
    let mut standalone_clip_lost = false;
    let mut last_saved: Option<String> = None;

    let since_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let test_mode = env::var("SNIP_TEST").as_deref() == Ok("1")
        || env::var("NFUA_COMMON_RESTART_TEST")
            .map(|v| !v.is_empty())
            .unwrap_or(false);

    // X events read ahead of the main drain (inside a reply wait) or held back while a
    // prompt was open; always handled before new events.
    let mut pending_events: VecDeque<Event> = VecDeque::new();

    // Helper: close overlay & immediately release 32 MB 4K frame + SHM + glibc heap!
    macro_rules! close_overlay {
        () => {{
            grab_guard.take();
            if overlay_open {
                let _ = conn.unmap_window(ov_win);
                let _ = conn.sync();
                overlay_open = false;
            }
            overlay_opened_at = None;
            drag_btn = None;
            dragged = false;
            overlay_started = false;
            cached_windows = None;
            win_hover = None;
            hint_hits.clear();
            hint_pressed = None;
            deco_bounds = PxRect::default();
            raw_frame = None;
            ov_surface.release(&conn);
            shm_surface::trim_heap();
        }};
    }

    macro_rules! snip_status {
        ($prompt_open:expr) => {{
            let held = grab_guard.as_ref().is_some_and(|g| g.held);
            let mut st = Map::new();
            st.insert("since".into(), json!(since_ts));
            st.insert("overlay_open".into(), json!(overlay_open));
            st.insert(
                "color_picker_open".into(),
                json!(overlay_open && overlay_mode == OverlayMode::ColorPicker),
            );
            st.insert("editor_open".into(), json!(editor_win.is_some()));
            st.insert("prompt_open".into(), json!($prompt_open));
            st.insert(
                "countdown".into(),
                json!(countdown_until.is_some() || countdown_shoot_at.is_some()),
            );
            st.insert("bar_open".into(), json!(post_bar.is_some()));
            st.insert("pinned_count".into(), json!(pinned_wins.len()));
            // Keyboard and pointer are only ever held together (never a half grab).
            st.insert("grab_keyboard".into(), json!(held));
            st.insert("grab_pointer".into(), json!(held));
            st.insert("socket".into(), json!(sock.to_string_lossy()));
            st.insert("config".into(), json!(config_path().to_string_lossy()));
            st.insert("config_exists".into(), json!(config_path().exists()));
            st.insert(
                "save_dir_effective".into(),
                json!(effective_save_dir(&settings).to_string_lossy()),
            );
            st.insert("last_saved".into(), json!(last_saved));
            for (k, v) in theme::status_fields(ThemeTarget::Apps) {
                st.insert(k, v);
            }
            if let Some(ref ed) = editor_win {
                st.insert("editor_theme".into(), ed.theme_info());
                st.insert("editor_strokes".into(), json!(ed.canvas.stroke_count()));
                st.insert("editor_can_redo".into(), json!(ed.canvas.can_redo()));
            }
            st
        }};
    }

    // The grab carries its own deadline: checked at the top of every loop pass and for
    // every drained event, so a busy loop or an event flood cannot keep it alive.
    macro_rules! enforce_grab_deadline {
        () => {{
            if grab_guard.as_ref().is_some_and(|g| g.expired(Instant::now())) {
                close_overlay!();
            }
        }};
    }

    macro_rules! close_editor_discard {
        () => {{
            if let Some(ed_owned) = editor_win.take() {
                let quality = setting_i64(&settings, "png_quality", 80);
                if let Ok(png) = capture::encode_bgra_png(
                    &ed_owned.canvas.composited,
                    ed_owned.img_w,
                    0,
                    0,
                    ed_owned.img_w,
                    ed_owned.img_h,
                    quality,
                ) {
                    clipboard.set_png(&conn, clip_win, png);
                }
                ed_owned.destroy(&conn);
                if !daemon_mode {
                    instance_lock.take();
                    standalone_delivered_at = Some(Instant::now());
                    standalone_clip_lost = false;
                }
                shm_surface::trim_heap();
            }
        }};
    }

    macro_rules! request_close_editor {
        () => {{
            let needs_prompt = editor_win
                .as_ref()
                .is_some_and(|ed| ed.canvas.stroke_count() > 0);
            if needs_prompt {
                // No overlay grab may outlive into the prompt: it would steal the prompt's
                // input, and the prompt's loop does not run the grab deadline.
                if overlay_open || grab_guard.is_some() {
                    close_overlay!();
                }
                // The prompt runs its own loop; it keeps answering the socket from this
                // snapshot (nothing it reports can change while the prompt is open).
                let status_snapshot = snip_status!(true);
                let stats_snapshot = json!({
                    "overlay_open": overlay_open,
                    "editor_open": editor_win.is_some(),
                    "has_raw_frame": raw_frame.is_some(),
                    "shm_bytes": ov_surface.width() * ov_surface.height() * 4,
                })
                .to_string();
                let mut deferred: Vec<Event> = Vec::new();
                let mut outcome = PromptOutcome::default();
                let choice = if let (Some(ed), Some(eng)) =
                    (editor_win.as_ref(), text_engine.as_mut())
                {
                    let light = ed.mode == nfua_common_rs::theme::ThemeMode::Light;
                    let mut repaint_cb = || {
                        let _ = ed.surface.present(&conn, ed.zfw.window, ed.zfw.gc, ed.zfw.depth);
                        let _ = conn.flush();
                    };
                    let mut host = PromptHost {
                        conn: &conn,
                        clipboard: &mut clipboard,
                        server: server.as_mut(),
                        keys: &keys,
                        status: &status_snapshot,
                        stats: &stats_snapshot,
                        editor: ed.zfw.window,
                        pinned: &pinned_wins,
                        post_bar: post_bar.as_ref(),
                        toast: toast_win.as_ref(),
                        deferred: &mut deferred,
                        outcome: &mut outcome,
                    };
                    dialogs::show_unsaved_changes_dialog_hosted(
                        &conn,
                        screen_num,
                        ed.zfw.window,
                        eng,
                        scale,
                        light,
                        i18n::tr("Snip"),
                        &mut repaint_cb,
                        &mut host,
                    )
                } else {
                    UnsavedChoice::DontSave
                };
                // Events for other windows waited in order; replay them before new ones.
                pending_events.extend(deferred);
                if outcome.clip_lost {
                    standalone_clip_lost = true;
                    shm_surface::trim_heap();
                }
                if outcome.settings_changed {
                    settings = keys.effective(&config::read(&config_path()));
                }
                if outcome.quit {
                    STOP_REQUESTED.store(true, Ordering::SeqCst);
                }
                match choice {
                    UnsavedChoice::Save => {
                        if let Some(ed_owned) = editor_win.take() {
                            let bgra = ed_owned.canvas.composited.clone();
                            let (iw, ih) = (ed_owned.img_w, ed_owned.img_h);
                            ed_owned.destroy(&conn);
                            deliver_capture!(bgra, iw, ih, false, Some(false), None);
                        }
                    }
                    UnsavedChoice::DontSave => {
                        close_editor_discard!();
                    }
                    UnsavedChoice::Cancel => {}
                }
            } else {
                close_editor_discard!();
            }
        }};
    }

    macro_rules! dispatch_editor_action {
        ($act:expr) => {{
            match $act {
                EditorAction::Save { open_in_paint } => {
                    if let Some(ed_owned) = editor_win.take() {
                        let bgra = ed_owned.canvas.composited.clone();
                        let (iw, ih) = (ed_owned.img_w, ed_owned.img_h);
                        ed_owned.destroy(&conn);
                        deliver_capture!(bgra, iw, ih, open_in_paint, Some(false), None);
                    }
                }
                EditorAction::CopyImage => {
                    if let Some(ed) = editor_win.as_mut() {
                        let quality = setting_i64(&settings, "png_quality", 80);
                        if let Ok(png) = capture::encode_bgra_png(
                            &ed.canvas.composited,
                            ed.img_w,
                            0,
                            0,
                            ed.img_w,
                            ed.img_h,
                            quality,
                        ) {
                            clipboard.set_png(&conn, clip_win, png);
                            ed.clip_dirty_at = None;
                            show_toast!(i18n::tr("Copied").to_string(), 1600);
                        }
                    }
                }
                EditorAction::Pin => {
                    if let Some(ed) = editor_win.as_ref() {
                        let bgra = ed.canvas.composited.clone();
                        let (iw, ih) = (ed.img_w, ed.img_h);
                        if let Ok(pw) = PinnedWin::open(
                            &conn,
                            screen_num,
                            &mut text_engine,
                            bgra,
                            iw,
                            ih,
                            None,
                            scale,
                        ) {
                            pinned_wins.push(pw);
                        }
                    }
                }
                EditorAction::CopyText => {
                    if let Some(ed) = editor_win.as_ref() {
                        let base = ed.canvas.base.clone();
                        let (iw, ih) = (ed.img_w, ed.img_h);
                        start_ocr!(base, iw, ih, true);
                    }
                }
                EditorAction::Close => {
                    request_close_editor!();
                }
                EditorAction::None => {}
            }
        }};
    }

    macro_rules! show_toast {
        ($msg:expr, $ms:expr) => {{
            if let Some(old) = toast_win.take() {
                old.destroy(&conn);
            }
            toast_win = ToastState::open(&conn, screen_num, &mut text_engine, $msg, $ms, scale);
        }};
    }

    macro_rules! start_countdown {
        ($secs:expr, $req:expr) => {{
            close_overlay!();
            let req: SnipRequest = $req;
            if let Some(rf) = ready_marker_path(req.ready_file.as_deref()) {
                write_marker_detached(rf);
            }
            let secs = ($secs as u64).max(1);
            countdown_until = Some(Instant::now() + Duration::from_secs(secs));
            countdown_shoot_at = None;
            countdown_last_sec = secs;
            countdown_req = Some(req);
            lock_poll_at = Some(Instant::now());
            let (cw, ch, lh) = draw::countdown_dims(&mut text_engine, scale);
            ov_surface.ensure_size(&conn, cw, ch);
            draw::render_countdown(&mut ov_surface, &mut text_engine, secs, scale);
            let _ = conn.configure_window(
                ov_win,
                &ConfigureWindowAux::new()
                    .x((scr_w as i32 - cw as i32 - lh).max(0))
                    .y(lh)
                    .width(cw)
                    .height(ch)
                    .stack_mode(StackMode::ABOVE),
            );
            cursors.set(&conn, ov_win, CursorKind::Pointer);
            let _ = conn.map_window(ov_win);
            let _ = ov_surface.present(&conn, ov_win, ov_gc, depth);
            let _ = conn.flush();
            if let Some(km) = conn.query_keymap().ok().and_then(|c| c.reply().ok()) {
                prev_keymap = km.keys;
            }
        }};
    }

    macro_rules! open_overlay {
        ($req:expr) => {{
            let req: SnipRequest = $req;
            let do_dim = req.mode != OverlayMode::ColorPicker;
            ov_surface.ensure_size(&conn, scr_w, scr_h);
            match capture::grab_root_and_prepare_overlay(
                &conn,
                root,
                scr_w as u16,
                scr_h as u16,
                shm_ok,
                ov_surface.pixels_mut(),
                do_dim,
            ) {
                Ok(frame) => {
                    let (px, py, mask) = conn
                        .query_pointer(root)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .map(|r| (r.root_x as i32, r.root_y as i32, r.mask.bits()))
                        .unwrap_or((scr_w as i32 / 2, scr_h as i32 / 2, 0));
                    drag_cur = (px, py);
                    last_btn_mask = mask & 0x0700;
                    drag_btn = None;
                    dragged = false;
                    press_from_poll = false;
                    overlay_started = false;
                    overlay_mode = req.mode;
                    overlay_open_in_paint = req.open_in_paint;
                    overlay_force_bar = req.force_bar;
                    key_seen.clear();
                    if let Some(km) = conn.query_keymap().ok().and_then(|c| c.reply().ok()) {
                        prev_keymap = km.keys;
                    }
                    if req.mode == OverlayMode::Window {
                        let skip = own_windows(
                            ov_win,
                            clip_win,
                            &editor_win,
                            &post_bar,
                            &toast_win,
                            &pinned_wins,
                        );
                        let wins = list_window_rects(&conn, root, &skip);
                        win_hover = hovered_window_rect(&wins, px, py, scr_w as i32, scr_h as i32);
                        cached_windows = Some(wins);
                    } else {
                        cached_windows = None;
                        win_hover = None;
                    }

                    let bar_on = overlay_force_bar
                        .unwrap_or_else(|| setting_bool(&settings, "post_capture_bar", false));
                    let st = OverlayRenderState {
                        raw_bgra: &frame,
                        scr_w,
                        scr_h,
                        scale,
                        mode: overlay_mode,
                        started: overlay_started,
                        bar_on,
                        drag_btn: None,
                        sel: None,
                        win_hover,
                        cursor: drag_cur,
                        color_fmt_idx,
                    };
                    let out =
                        draw::render_overlay_decorations_only(&mut ov_surface, &mut text_engine, &st);
                    hint_hits = out.hit_regions;
                    deco_bounds = out.deco_bounds;
                    raw_frame = Some(frame);

                    cursors.set(&conn, ov_win, CursorKind::Crosshair);
                    let _ = conn.configure_window(
                        ov_win,
                        &ConfigureWindowAux::new()
                            .x(0)
                            .y(0)
                            .width(scr_w)
                            .height(scr_h)
                            .stack_mode(StackMode::ABOVE),
                    );
                    let _ = conn.map_window(ov_win);
                    overlay_open = true;
                    let now_open = Instant::now();
                    overlay_opened_at = Some(now_open);
                    lock_poll_at = Some(now_open);
                    let _ = ov_surface.present(&conn, ov_win, ov_gc, depth);

                    let cross_cur = cursors.cursor_id(&conn, CursorKind::Crosshair);
                    grab_guard = Some(BestEffortGrab::try_acquire_with_retry(
                        &conn,
                        ov_win,
                        cross_cur,
                        GRAB_RETRY_ATTEMPTS,
                        GRAB_RETRY_STEP_MS,
                        OVERLAY_TIMEOUT,
                    ));

                    // Markers are written off this thread: it owns the grabs now, and a
                    // FIFO or a hung filesystem at a marker path must never stall it.
                    write_marker_detached(painted_marker_path());
                    if let Some(rf) = ready_marker_path(req.ready_file.as_deref()) {
                        write_marker_detached(rf);
                    }
                    Ok(())
                }
                Err(e) => {
                    ov_surface.release(&conn);
                    Err(e)
                }
            }
        }};
    }

    macro_rules! start_ocr {
        ($img_bgra:expr, $iw:expr, $ih:expr, $keep_open:expr) => {{
            let langs = setting_str(&settings, "ocr_langs", "auto").to_string();
            let (tx, rx) = mpsc::channel();
            let bgra_owned: Vec<u8> = $img_bgra;
            let iw: u32 = $iw;
            let ih: u32 = $ih;
            ocr_rx = Some(rx);
            ocr_quit_on_empty = !daemon_mode && !$keep_open;
            std::thread::spawn(move || {
                let res = capture::run_ocr(&bgra_owned, iw, ih, &langs);
                let _ = tx.send(res);
            });
        }};
    }

    macro_rules! deliver_capture {
        ($img_bgra:expr, $iw:expr, $ih:expr, $open_paint:expr, $show_bar:expr, $src_rect:expr) => {{
            let img_bgra: Vec<u8> = $img_bgra;
            let iw: u32 = $iw;
            let ih: u32 = $ih;
            let open_paint: bool = $open_paint;
            let show_bar: Option<bool> = $show_bar;
            let src_rect: Option<PxRect> = $src_rect;
            let quality = setting_i64(&settings, "png_quality", 80);
            if let Ok(png_bytes) = capture::encode_bgra_png(&img_bgra, iw, 0, 0, iw, ih, quality) {
                clipboard.set_png(&conn, clip_win, png_bytes.clone());
                let dir = effective_save_dir(&settings);
                let prefix = setting_str(&settings, "file_prefix", "Snip");
                let saved = match capture::write_new_snip_file(&dir, prefix, &png_bytes) {
                    Ok(p) => {
                        last_saved = Some(p.to_string_lossy().into_owned());
                        Some(p)
                    }
                    Err(e) => {
                        let msg = if i18n::current_locale() == "en" {
                            format!("Could not save screenshot: {e}")
                        } else {
                            format!("{}: {e}", i18n::tr("Saving failed"))
                        };
                        show_toast!(msg, 3500);
                        None
                    }
                };
                if open_paint {
                    if let Some(ref p) = saved {
                        capture::open_in_paint_app(p);
                    }
                }
                let want_bar = show_bar
                    .unwrap_or_else(|| setting_bool(&settings, "post_capture_bar", false))
                    && !open_paint;
                if want_bar {
                    if let Some(old) = post_bar.take() {
                        old.destroy(&conn);
                    }
                    post_bar = PostBarWin::open(
                        &conn,
                        screen_num,
                        &mut text_engine,
                        img_bgra,
                        iw,
                        ih,
                        saved,
                        src_rect,
                        scale,
                        apps_theme,
                    )
                    .ok();
                }
                if !daemon_mode {
                    instance_lock.take(); // Release one-shot lock so next snip can start
                    standalone_delivered_at = Some(Instant::now());
                    standalone_clip_lost = false;
                }
            }
            shm_surface::trim_heap();
        }};
    }

    macro_rules! deliver_delayed_full_shot {
        ($req:expr) => {{
            let req: SnipRequest = $req;
            if let Ok(raw) = capture::capture_root_shm(
                &conn,
                root,
                scr_w as u16,
                scr_h as u16,
                shm_ok,
            ) {
                let quality = setting_i64(&settings, "png_quality", 80);
                let png_res = capture::encode_bgra_png(&raw, scr_w, 0, 0, scr_w, scr_h, quality);
                if let Ok(png_bytes) = png_res {
                    clipboard.set_png(&conn, clip_win, png_bytes.clone());
                    let dir = effective_save_dir(&settings);
                    let prefix = setting_str(&settings, "file_prefix", "Snip");
                    let saved = match capture::write_new_snip_file(&dir, prefix, &png_bytes) {
                        Ok(p) => {
                            last_saved = Some(p.to_string_lossy().into_owned());
                            show_toast!(i18n::tr("Saved & copied").to_string(), 1800);
                            Some(p)
                        }
                        Err(e) => {
                            let msg = if i18n::current_locale() == "en" {
                                format!("Could not save screenshot: {e}")
                            } else {
                                format!("{}: {e}", i18n::tr("Saving failed"))
                            };
                            show_toast!(msg, 3500);
                            None
                        }
                    };
                    if req.open_in_paint {
                        if let Some(ref p) = saved {
                            capture::open_in_paint_app(p);
                        }
                    }
                    let want_bar = req
                        .force_bar
                        .unwrap_or_else(|| setting_bool(&settings, "post_capture_bar", false))
                        && !req.open_in_paint;
                    if want_bar {
                        let img_bgra = raw.into_vec();
                        if let Some(old) = post_bar.take() {
                            old.destroy(&conn);
                        }
                        post_bar = PostBarWin::open(
                            &conn,
                            screen_num,
                            &mut text_engine,
                            img_bgra,
                            scr_w,
                            scr_h,
                            saved,
                            None,
                            scale,
                            apps_theme,
                        )
                        .ok();
                    } else {
                        drop(raw);
                    }
                    if !daemon_mode {
                        instance_lock.take(); // Release one-shot lock so next snip can start
                        standalone_delivered_at = Some(Instant::now());
                        standalone_clip_lost = false;
                    }
                } else {
                    drop(raw);
                }
            }
            ov_surface.release(&conn);
            shm_surface::trim_heap();
        }};
    }

    let mut need_full_repaint = false;
    let mut need_dirty_repaint = false;

    macro_rules! trigger_hint_action {
        ($act:expr, $pos:expr) => {{
            let pos = $pos;
            match $act {
                HintAction::PickColor => {
                    overlay_mode = OverlayMode::ColorPicker;
                    drag_cur = pos;
                    need_full_repaint = true;
                }
                HintAction::Fullscreen => {
                    if let Some(frame) = raw_frame.take() {
                        let bgra = frame.into_vec();
                        let op = overlay_open_in_paint;
                        let fb = overlay_force_bar;
                        close_overlay!();
                        deliver_capture!(bgra, scr_w, scr_h, op, fb, None);
                    }
                }
                HintAction::WindowMode => {
                    overlay_mode = OverlayMode::Window;
                    let skip = own_windows(
                        ov_win,
                        clip_win,
                        &editor_win,
                        &post_bar,
                        &toast_win,
                        &pinned_wins,
                    );
                    let wins = list_window_rects(&conn, root, &skip);
                    win_hover = hovered_window_rect(&wins, pos.0, pos.1, scr_w as i32, scr_h as i32);
                    cached_windows = Some(wins);
                    need_full_repaint = true;
                }
                HintAction::TextMode => {
                    overlay_mode = OverlayMode::TextOcr;
                    need_full_repaint = true;
                }
                HintAction::ToggleBar => {
                    let cur = overlay_force_bar
                        .unwrap_or_else(|| setting_bool(&settings, "post_capture_bar", false));
                    overlay_force_bar = Some(!cur);
                    need_full_repaint = true;
                }
                HintAction::Delay3 => {
                    let next_req = SnipRequest {
                        mode: OverlayMode::Region,
                        open_in_paint: overlay_open_in_paint,
                        force_bar: overlay_force_bar,
                        ready_file: None,
                    };
                    start_countdown!(3, next_req);
                }
                HintAction::Cancel => {
                    close_overlay!();
                }
            }
        }};
    }

    // Standalone initial request
    if let Some(req) = initial_req {
        if session_locked() {
            return 0;
        }
        let def_delay = if req.mode == OverlayMode::ColorPicker {
            0
        } else {
            setting_i64(&settings, "default_delay", 0).max(0) as u64
        };
        if def_delay > 0 {
            start_countdown!(def_delay, req);
        } else if let Err(e) = open_overlay!(req) {
            eprintln!("snip: {e}");
            return 1;
        }
    }

    let xfd = conn.stream().as_raw_fd();
    let sfd = server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);
    let ifd = watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);

    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        enforce_grab_deadline!();

        // 1. Drain X11 events (coalescing MotionNotify for 160 Hz zero-lag drag!)
        let mut latest_ov_motion: Option<(i32, i32)> = None;
        let mut latest_ed_motion: Option<(i32, i32)> = None;
        let mut ed_canvas_dirty = false;
        let mut latest_bar_motion: Option<(i32, i32)> = None;
        let mut latest_pin_motion: Option<(Window, i32, i32, i32, i32)> = None;

        while let Some(ev) = pending_events
            .pop_front()
            .or_else(|| conn.poll_for_event().ok().flatten())
        {
            enforce_grab_deadline!();
            match ev {
                Event::SelectionRequest(req) => {
                    clipboard.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(ev) => {
                    clipboard.handle_selection_clear(&ev);
                    if !clipboard.owns_clipboard() {
                        standalone_clip_lost = true;
                        shm_surface::trim_heap();
                    }
                }
                Event::Expose(e) if e.count == 0 => {
                    if e.window == ov_win && overlay_open {
                        need_full_repaint = true;
                    } else if e.window == ov_win && countdown_until.is_some() {
                        let _ = ov_surface.present(&conn, ov_win, ov_gc, depth);
                    } else if let Some(ref mut ed) = editor_win {
                        if e.window == ed.zfw.window {
                            let _ = ed.surface.present(&conn, ed.zfw.window, ed.zfw.gc, ed.zfw.depth);
                        }
                    }
                    if let Some(ref b) = post_bar {
                        if e.window == b.win {
                            let _ = b.surface.present(&conn, b.win, b.gc, b.depth);
                        }
                    }
                    if let Some(ref t) = toast_win {
                        if e.window == t.win {
                            let _ = t.surface.present(&conn, t.win, t.gc, t.depth);
                        }
                    }
                    for pw in &pinned_wins {
                        if e.window == pw.win {
                            let _ = pw.surface.present(&conn, pw.win, pw.gc, pw.depth);
                        }
                    }
                }
                Event::DestroyNotify(e) => {
                    // Editor killed from outside (xkill, WM force-close): drop its state so
                    // later events / --status never touch a dead window id.
                    if editor_win.as_ref().is_some_and(|ed| ed.zfw.window == e.window) {
                        if let Some(ed_owned) = editor_win.take() {
                            ed_owned.forget(&conn);
                            if !daemon_mode {
                                instance_lock.take();
                                standalone_delivered_at = Some(Instant::now());
                                standalone_clip_lost = false;
                            }
                            shm_surface::trim_heap();
                        }
                    }
                }
                Event::ConfigureNotify(e) => {
                    if let Some(ref mut ed) = editor_win {
                        if e.window == ed.zfw.window {
                            ed.resize(e.width as u32, e.height as u32, &conn, &mut text_engine);
                        }
                    }
                }
                Event::ClientMessage(cm) => {
                    if editor_win.as_ref().is_some_and(|ed| {
                        cm.window == ed.zfw.window
                            && cm.type_ == ed.zfw.wm_protocols
                            && cm.data.as_data32()[0] == ed.zfw.wm_delete_window
                    }) {
                        request_close_editor!();
                    }
                }
                Event::MotionNotify(m) => {
                    if m.event == ov_win && overlay_open {
                        latest_ov_motion = Some((m.root_x as i32, m.root_y as i32));
                    } else if let Some(ed) = editor_win.as_mut().filter(|e| e.zfw.window == m.event) {
                        if ed.is_drawing() {
                            // Every point counts while drawing (curves stay curves);
                            // only the present is coalesced to once per batch.
                            if ed.extend_stroke(m.event_x as i32, m.event_y as i32) {
                                ed_canvas_dirty = true;
                            }
                        } else {
                            latest_ed_motion = Some((m.event_x as i32, m.event_y as i32));
                        }
                    } else if post_bar.as_ref().is_some_and(|b| b.win == m.event) {
                        latest_bar_motion = Some((m.event_x as i32, m.event_y as i32));
                    } else if pinned_wins.iter().any(|p| p.win == m.event) {
                        latest_pin_motion = Some((
                            m.event,
                            m.event_x as i32,
                            m.event_y as i32,
                            m.root_x as i32,
                            m.root_y as i32,
                        ));
                    }
                }
                Event::EnterNotify(e) => {
                    if let Some(ref mut b) = post_bar {
                        if e.event == b.win {
                            b.expires_at = None;
                        }
                    }
                }
                Event::LeaveNotify(e) => {
                    if let Some(ref mut b) = post_bar {
                        if e.event == b.win {
                            b.expires_at = Some(Instant::now() + Duration::from_secs(4));
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    if kp.event == ov_win && overlay_open {
                        if let Some(ok) = okc.resolve_keycode(kp.detail) {
                            if !key_seen.contains(&ok) {
                                key_seen.insert(ok);
                                handle_overlay_key(
                                    ok,
                                    &conn,
                                    root,
                                    ov_win,
                                    clip_win,
                                    scr_w,
                                    scr_h,
                                    scale,
                                    &settings,
                                    &mut overlay_open,
                                    &mut overlay_opened_at,
                                    &mut overlay_mode,
                                    &mut overlay_started,
                                    &mut overlay_open_in_paint,
                                    &mut overlay_force_bar,
                                    &mut raw_frame,
                                    &mut grab_guard,
                                    &mut drag_btn,
                                    &mut dragged,
                                    &mut drag_cur,
                                    &mut cached_windows,
                                    &mut win_hover,
                                    &mut hint_hits,
                                    &mut deco_bounds,
                                    &mut ov_surface,
                                    &mut text_engine,
                                    &mut cursors,
                                    &mut countdown_until,
                                    &mut countdown_shoot_at,
                                    &mut countdown_last_sec,
                                    &mut countdown_req,
                                    &mut prev_keymap,
                                    &editor_win,
                                    &post_bar,
                                    &toast_win,
                                    &pinned_wins,
                                    &mut need_full_repaint,
                                    ov_gc,
                                    depth,
                                );
                            }
                        }
                    } else if let Some(ed) = editor_win.as_mut().filter(|e| e.zfw.window == kp.event) {
                        let ctrl = (kp.state.bits() & 0x04) != 0;
                        let shift = (kp.state.bits() & 0x01) != 0;
                        let sym = phys_keys.group0_keysym(kp.detail);
                        let act = ed.handle_key(sym, ctrl, shift, &conn, &mut text_engine);
                        dispatch_editor_action!(act);
                    } else if pinned_wins.iter().any(|p| p.win == kp.event)
                        && phys_keys.is_keycode(kp.detail, XK_ESCAPE)
                    {
                        if let Some(idx) = pinned_wins.iter().position(|p| p.win == kp.event) {
                            let pw = pinned_wins.remove(idx);
                            pw.destroy(&conn);
                        }
                    }
                }
                Event::ButtonPress(bp) => {
                    if bp.event == ov_win && countdown_until.is_some() {
                        // Click countdown pill -> shoot immediately!
                        countdown_until = None;
                        let _ = conn.unmap_window(ov_win);
                        let _ = conn.sync();
                        ov_surface.release(&conn);
                        countdown_shoot_at = Some(Instant::now() + Duration::from_millis(150));
                    } else if bp.event == ov_win && overlay_open {
                        let pos = (bp.root_x as i32, bp.root_y as i32);
                        let btn = match bp.detail {
                            1 => Some((DragButton::Left, 0x0100u16)),
                            2 => Some((DragButton::Middle, 0x0200u16)),
                            3 => Some((DragButton::Right, 0x0400u16)),
                            _ => None,
                        };
                        if let Some((b, bit)) = btn {
                            last_btn_mask |= bit;
                            if press_from_poll && drag_btn == Some(b) {
                                if !dragged {
                                    drag_start = pos;
                                }
                                press_from_poll = false;
                                need_dirty_repaint = true;
                            } else if drag_btn.is_none() {
                                // Arm clickable hint pill actions on press; dispatch on matching ButtonRelease.
                                if b == DragButton::Left && !overlay_started && overlay_mode == OverlayMode::Region {
                                    if let Some(&(_, act)) = hint_hits.iter().find(|(rc, _)| rc.contains(pos.0, pos.1)) {
                                        hint_pressed = Some(act);
                                        continue;
                                    }
                                }
                                if !overlay_started {
                                    overlay_started = true;
                                    need_full_repaint = true;
                                }
                                drag_btn = Some(b);
                                drag_start = pos;
                                drag_cur = pos;
                                dragged = false;
                                press_from_poll = false;
                                if overlay_mode == OverlayMode::Window {
                                    if let Some(ref wins) = cached_windows {
                                        win_hover = hovered_window_rect(
                                            wins,
                                            pos.0,
                                            pos.1,
                                            scr_w as i32,
                                            scr_h as i32,
                                        );
                                    }
                                }
                            }
                        }
                    } else if let Some(ed) = editor_win.as_mut().filter(|e| e.zfw.window == bp.event) {
                        let act = ed.handle_button_press(
                            bp.event_x as i32,
                            bp.event_y as i32,
                            bp.detail,
                            &conn,
                            &mut text_engine,
                        );
                        dispatch_editor_action!(act);
                    } else if let Some(ref mut b) = post_bar {
                        if bp.event == b.win {
                            b.handle_button_press(
                                bp.event_x as i32,
                                bp.event_y as i32,
                                bp.detail,
                                &conn,
                                &mut text_engine,
                            );
                        }
                    } else if let Some(idx) = pinned_wins.iter().position(|p| p.win == bp.event) {
                        let should_close = pinned_wins[idx].handle_button_press(
                            (bp.event_x as i32, bp.event_y as i32),
                            (bp.root_x as i32, bp.root_y as i32),
                            bp.detail,
                            bp.time,
                            &conn,
                            &mut text_engine,
                        );
                        if should_close {
                            let pw = pinned_wins.remove(idx);
                            pw.destroy(&conn);
                        }
                    }
                }
                Event::ButtonRelease(br) => {
                    if br.event == ov_win && overlay_open {
                        let pos = (br.root_x as i32, br.root_y as i32);
                        let btn = match br.detail {
                            1 => Some((DragButton::Left, 0x0100u16)),
                            2 => Some((DragButton::Middle, 0x0200u16)),
                            3 => Some((DragButton::Right, 0x0400u16)),
                            _ => None,
                        };
                        if let Some((b, bit)) = btn {
                            last_btn_mask &= !bit;
                            if b == DragButton::Left {
                                if let Some(armed) = hint_pressed.take() {
                                    if !overlay_started
                                        && overlay_mode == OverlayMode::Region
                                        && hint_hits
                                            .iter()
                                            .any(|(rc, a)| *a == armed && rc.contains(pos.0, pos.1))
                                    {
                                        trigger_hint_action!(armed, pos);
                                    }
                                    continue;
                                }
                            }
                            if drag_btn == Some(b) {
                                drag_cur = pos;
                                let min_d = (DRAG_MIN_LOGICAL * scale).round().max(4.0) as i32;
                                if b != DragButton::Middle && overlay_mode != OverlayMode::ColorPicker
                                    && (drag_cur.0 - drag_start.0).abs().max((drag_cur.1 - drag_start.1).abs()) >= min_d {
                                        dragged = true;
                                    }
                                // Execute release action!
                                match finish_overlay_release(
                                    b,
                                    overlay_mode,
                                    dragged,
                                    drag_start,
                                    drag_cur,
                                    win_hover,
                                    scr_w,
                                    scr_h,
                                    min_d,
                                    &raw_frame,
                                    &mut color_fmt_idx,
                                ) {
                                    ReleaseAction::RepaintFull => {
                                        drag_btn = None;
                                        dragged = false;
                                        need_full_repaint = true;
                                    }
                                    ReleaseAction::ResetClick => {
                                        drag_btn = None;
                                        dragged = false;
                                        need_dirty_repaint = true;
                                    }
                                    ReleaseAction::PickColor(txt) => {
                                        close_overlay!();
                                        clipboard.set_text(&conn, clip_win, txt.clone());
                                        show_toast!(format!("{} {txt}", i18n::tr("Copied")), 1600);
                                        if !daemon_mode {
                                            instance_lock.take();
                                            standalone_delivered_at = Some(Instant::now());
                                            standalone_clip_lost = false;
                                        }
                                    }
                                    ReleaseAction::Capture { rect, edit, ocr } => {
                                        if let Some(frame) = raw_frame.take() {
                                            let op = overlay_open_in_paint;
                                            let fb = overlay_force_bar;
                                            let (cropped, cw, ch) = if let Some(rc) = rect {
                                                capture::crop_bgra(
                                                    &frame,
                                                    scr_w,
                                                    scr_h,
                                                    rc.x as u32,
                                                    rc.y as u32,
                                                    rc.w as u32,
                                                    rc.h as u32,
                                                )
                                            } else {
                                                (frame.into_vec(), scr_w, scr_h)
                                            };
                                            close_overlay!();
                                            if ocr {
                                                start_ocr!(cropped, cw, ch, false);
                                            } else if edit {
                                                if let Some(old) = editor_win.take() {
                                                    old.destroy(&conn);
                                                }
                                                let mw = setting_i64(&settings, "marker_width", 4);
                                                let mc = setting_str(&settings, "marker_color", "red");
                                                let quality = setting_i64(&settings, "png_quality", 80);
                                                if let Ok(png) = capture::encode_bgra_png(
                                                    &cropped, cw, 0, 0, cw, ch, quality,
                                                ) {
                                                    clipboard.set_png(&conn, clip_win, png);
                                                }
                                                if let Ok(ed) = EditorWin::open(
                                                    &conn,
                                                    screen_num,
                                                    &mut text_engine,
                                                    cropped,
                                                    cw,
                                                    ch,
                                                    scale,
                                                    apps_theme,
                                                    mw,
                                                    mc,
                                                ) {
                                                    editor_win = Some(ed);
                                                }
                                            } else {
                                                deliver_capture!(cropped, cw, ch, op, fb, rect);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else if let Some(ed) = editor_win.as_mut().filter(|e| e.zfw.window == br.event) {
                        let act = ed.handle_button_release(
                            br.detail,
                            br.event_x as i32,
                            br.event_y as i32,
                            &conn,
                            &mut text_engine,
                        );
                        dispatch_editor_action!(act);
                    } else if let Some(ref mut b) = post_bar {
                        if br.event == b.win {
                            let act = b.handle_button_release(
                                br.event_x as i32,
                                br.event_y as i32,
                                br.detail,
                                &conn,
                                &mut text_engine,
                            );
                            if act != PostBarAction::None {
                                if let Some(b_owned) = post_bar.take() {
                                    let bgra = b_owned.img_bgra.clone();
                                    let (iw, ih) = (b_owned.img_w, b_owned.img_h);
                                    let path = b_owned.saved_path.clone();
                                    let rect = b_owned.src_rect;
                                    b_owned.destroy(&conn);
                                    match act {
                                        PostBarAction::Pin => {
                                            if let Ok(pw) = PinnedWin::open(
                                                &conn,
                                                screen_num,
                                                &mut text_engine,
                                                bgra,
                                                iw,
                                                ih,
                                                rect,
                                                scale,
                                            ) {
                                                pinned_wins.push(pw);
                                            }
                                        }
                                        PostBarAction::Ocr => {
                                            start_ocr!(bgra, iw, ih, true);
                                        }
                                        PostBarAction::Annotate => {
                                            if let Some(old) = editor_win.take() {
                                                old.destroy(&conn);
                                            }
                                            let mw = setting_i64(&settings, "marker_width", 4);
                                            let mc = setting_str(&settings, "marker_color", "red");
                                            if let Ok(ed) = EditorWin::open(
                                                &conn,
                                                screen_num,
                                                &mut text_engine,
                                                bgra,
                                                iw,
                                                ih,
                                                scale,
                                                apps_theme,
                                                mw,
                                                mc,
                                            ) {
                                                editor_win = Some(ed);
                                            }
                                        }
                                        PostBarAction::ShowFolder => {
                                            let dir = effective_save_dir(&settings);
                                            capture::show_in_folder(path.as_deref(), &dir);
                                        }
                                        PostBarAction::Dismiss | PostBarAction::None => {}
                                    }
                                }
                            }
                        }
                    } else if let Some(idx) = pinned_wins.iter().position(|p| p.win == br.event) {
                        let should_close = pinned_wins[idx].handle_button_release(
                            br.detail,
                            (br.event_x as i32, br.event_y as i32),
                            (br.root_x as i32, br.root_y as i32),
                            &conn,
                            &mut text_engine,
                        );
                        if should_close {
                            let pw = pinned_wins.remove(idx);
                            pw.destroy(&conn);
                        }
                    }
                }
                _ => {}
            }
        }

        // Apply coalesced MotionNotify events
        if let Some(pos) = latest_ov_motion {
            if overlay_open && pos != drag_cur {
                drag_cur = pos;
                if overlay_mode == OverlayMode::ColorPicker {
                    need_dirty_repaint = true;
                } else if overlay_mode == OverlayMode::Window && drag_btn.is_none() {
                    if let Some(ref wins) = cached_windows {
                        let hit = hovered_window_rect(wins, pos.0, pos.1, scr_w as i32, scr_h as i32);
                        if hit != win_hover {
                            win_hover = hit;
                            need_dirty_repaint = true;
                        }
                    }
                } else if matches!(drag_btn, Some(DragButton::Left | DragButton::Right)) {
                    let min_d = (DRAG_MIN_LOGICAL * scale).round() as i32;
                    if (drag_cur.0 - drag_start.0).abs().max((drag_cur.1 - drag_start.1).abs()) >= min_d {
                        dragged = true;
                    }
                    need_dirty_repaint = true;
                } else if !overlay_started && overlay_mode == OverlayMode::Region {
                    let on_btn = hint_hits.iter().any(|(rc, _)| rc.contains(pos.0, pos.1));
                    cursors.set(
                        &conn,
                        ov_win,
                        if on_btn {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Crosshair
                        },
                    );
                }
            }
        }
        if ed_canvas_dirty {
            if let Some(ref mut ed) = editor_win {
                ed.present_canvas(&conn);
            }
        }
        if let Some((ex, ey)) = latest_ed_motion {
            if let Some(ref mut ed) = editor_win {
                ed.handle_motion(ex, ey, &conn, &mut text_engine, &mut cursors);
            }
        }
        if let Some((bx, by)) = latest_bar_motion {
            if let Some(ref mut b) = post_bar {
                b.handle_motion(bx, by, &conn, &mut text_engine, &mut cursors);
            }
        }
        if let Some((pw_id, ex, ey, rx, ry)) = latest_pin_motion {
            if let Some(pw) = pinned_wins.iter_mut().find(|p| p.win == pw_id) {
                pw.handle_motion(ex, ey, rx, ry, &conn, &mut text_engine);
            }
        }

        // 2. Check Editor 500ms live clipboard update timer
        if let Some(ref mut ed) = editor_win {
            if ed.check_clip_timer() {
                let quality = setting_i64(&settings, "png_quality", 80);
                if let Ok(png) = capture::encode_bgra_png(
                    &ed.canvas.composited,
                    ed.img_w,
                    0,
                    0,
                    ed.img_w,
                    ed.img_h,
                    quality,
                ) {
                    clipboard.set_png(&conn, clip_win, png);
                }
            }
        }

        // 3. Check PostCaptureBar & Toast expiry timers
        if let Some(ref b) = post_bar {
            if b.expires_at.is_some_and(|at| Instant::now() >= at) {
                if let Some(old) = post_bar.take() {
                    old.destroy(&conn);
                }
            }
        }
        if let Some(ref t) = toast_win {
            if Instant::now() >= t.expires_at {
                if let Some(old) = toast_win.take() {
                    old.destroy(&conn);
                }
            }
        }

        // 4. Check async OCR completion
        if let Some(ref rx) = ocr_rx {
            if let Ok(outcome) = rx.try_recv() {
                ocr_rx = None;
                match outcome {
                    OcrOutcome::Text(txt) => {
                        let n = txt.chars().count();
                        clipboard.set_text(&conn, clip_win, txt);
                        let msg = if i18n::current_locale() == "en" {
                            format!("Text copied ({n} characters)")
                        } else {
                            format!("{}: {n}", i18n::tr("Copied"))
                        };
                        show_toast!(msg, 1600);
                        if !daemon_mode {
                            instance_lock.take();
                            standalone_delivered_at = Some(Instant::now());
                            standalone_clip_lost = false;
                        }
                    }
                    OcrOutcome::NoText => {
                        show_toast!(i18n::tr("No text found").to_string(), 1600);
                        if ocr_quit_on_empty {
                            instance_lock.take();
                            standalone_clip_lost = true;
                        }
                    }
                    OcrOutcome::MissingTesseract => {
                        show_toast!(
                            i18n::tr("Text recognition needs tesseract (not installed)").to_string(),
                            2500
                        );
                        if ocr_quit_on_empty {
                            instance_lock.take();
                            standalone_clip_lost = true;
                        }
                    }
                    OcrOutcome::TimedOut => {
                        show_toast!(i18n::tr("Text recognition timed out").to_string(), 1600);
                        if ocr_quit_on_empty {
                            instance_lock.take();
                            standalone_clip_lost = true;
                        }
                    }
                    OcrOutcome::Failed(_) => {
                        show_toast!(i18n::tr("Text recognition failed").to_string(), 1600);
                        if ocr_quit_on_empty {
                            instance_lock.take();
                            standalone_clip_lost = true;
                        }
                    }
                }
            }
        }

        // 5. Security guard: poll lockwatch every 200 ms while overlay or countdown is active
        //    and close/cancel immediately on session lock (+ 120s overlay safety timeout).
        let lock_guard_active =
            overlay_open || countdown_until.is_some() || countdown_shoot_at.is_some();
        if lock_guard_active {
            let now = Instant::now();
            if lock_poll_due(lock_poll_at, now, LOCK_POLL_INTERVAL) {
                lock_poll_at = Some(now);
                if session_locked() {
                    countdown_until = None;
                    countdown_shoot_at = None;
                    countdown_req = None;
                    if !overlay_open {
                        let _ = conn.unmap_window(ov_win);
                        let _ = conn.sync();
                        ov_surface.release(&conn);
                    }
                    close_overlay!();
                }
            }
            if overlay_open && overlay_timed_out(overlay_opened_at, Instant::now(), OVERLAY_TIMEOUT) {
                close_overlay!();
            }
        } else {
            lock_poll_at = None;
        }

        // 5b. Countdown timer & 150ms post-hide shoot delay (R12-safe!)
        // When the timer expires (or countdown pill is clicked early), immediately capture
        // the full screen via MIT-SHM, save PNG to save_dir, push image/png to CLIPBOARD,
        // and show "Saved & copied" toast — never reopening the region overlay!
        if let Some(shoot_at) = countdown_shoot_at {
            if Instant::now() >= shoot_at {
                countdown_shoot_at = None;
                let req = countdown_req.take().unwrap_or(SnipRequest {
                    mode: OverlayMode::Region,
                    open_in_paint: false,
                    force_bar: None,
                    ready_file: None,
                });
                if !session_locked() {
                    grab_guard.take();
                    deliver_delayed_full_shot!(req);
                }
            }
        } else if let Some(until) = countdown_until {
            let now = Instant::now();
            if now >= until {
                countdown_until = None;
                let _ = conn.unmap_window(ov_win);
                let _ = conn.sync();
                ov_surface.release(&conn);
                countdown_shoot_at = Some(Instant::now() + Duration::from_millis(150));
            } else {
                if let Some(km) = conn.query_keymap().ok().and_then(|c| c.reply().ok()) {
                    if key_down_in_keymap(&km.keys, okc.esc)
                        && !key_down_in_keymap(&prev_keymap, okc.esc)
                    {
                        countdown_until = None;
                        countdown_req = None;
                        let _ = conn.unmap_window(ov_win);
                        let _ = conn.flush();
                        ov_surface.release(&conn);
                        shm_surface::trim_heap();
                    }
                    prev_keymap = km.keys;
                }
                if countdown_until.is_some() {
                    let rem = (until - now).as_secs() + 1;
                    if rem != countdown_last_sec {
                        countdown_last_sec = rem;
                        draw::render_countdown(&mut ov_surface, &mut text_engine, rem, scale);
                        let _ = ov_surface.present(&conn, ov_win, ov_gc, depth);
                        let _ = conn.flush();
                    }
                }
            }
        }

        // 6. Background grab retry + R12-safe active overlay XQueryKeymap + XQueryPointer poll
        if overlay_open {
            if let Some(ref mut g) = grab_guard {
                if !g.held {
                    let cur_kind = if !overlay_started
                        && overlay_mode == OverlayMode::Region
                        && hint_hits.iter().any(|(rc, _)| rc.contains(drag_cur.0, drag_cur.1))
                    {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Crosshair
                    };
                    let cur_id = cursors.cursor_id(&conn, cur_kind);
                    g.retry_missing(ov_win, cur_id);
                }
            }
            if let Some(km) = conn.query_keymap().ok().and_then(|c| c.reply().ok()) {
                for k in OverlayKeycodes::ALL_KEYS {
                    let down = okc.is_down(&km.keys, k);
                    if !down {
                        key_seen.remove(&k);
                    } else if !okc.is_down(&prev_keymap, k) && !key_seen.contains(&k) {
                        key_seen.insert(k);
                        handle_overlay_key(
                            k,
                            &conn,
                            root,
                            ov_win,
                            clip_win,
                            scr_w,
                            scr_h,
                            scale,
                            &settings,
                            &mut overlay_open,
                            &mut overlay_opened_at,
                            &mut overlay_mode,
                            &mut overlay_started,
                            &mut overlay_open_in_paint,
                            &mut overlay_force_bar,
                            &mut raw_frame,
                            &mut grab_guard,
                            &mut drag_btn,
                            &mut dragged,
                            &mut drag_cur,
                            &mut cached_windows,
                            &mut win_hover,
                            &mut hint_hits,
                            &mut deco_bounds,
                            &mut ov_surface,
                            &mut text_engine,
                            &mut cursors,
                            &mut countdown_until,
                            &mut countdown_shoot_at,
                            &mut countdown_last_sec,
                            &mut countdown_req,
                            &mut prev_keymap,
                            &editor_win,
                            &post_bar,
                            &toast_win,
                            &pinned_wins,
                            &mut need_full_repaint,
                            ov_gc,
                            depth,
                        );
                        if !overlay_open {
                            break;
                        }
                    }
                }
                prev_keymap = km.keys;
            }
        }

        if overlay_open {
            let ptr_grabbed = grab_guard.as_ref().is_some_and(|g| g.held);
            if !ptr_grabbed {
                if let Some(qp) = conn.query_pointer(root).ok().and_then(|c| c.reply().ok()) {
                    let pos = (qp.root_x as i32, qp.root_y as i32);
                    let mask = qp.mask.bits() & 0x0700;

                    // Rising button edges (R12 fallback when another client holds pointer grab)
                    let mut hint_handled = false;
                    for (bit, btn) in [
                        (0x0100u16, DragButton::Left),
                        (0x0400u16, DragButton::Right),
                        (0x0200u16, DragButton::Middle),
                    ] {
                        if (mask & bit) != 0 && (last_btn_mask & bit) == 0 && drag_btn.is_none() {
                            if btn == DragButton::Left
                                && !overlay_started
                                && overlay_mode == OverlayMode::Region
                            {
                                if let Some(&(_, act)) =
                                    hint_hits.iter().find(|(rc, _)| rc.contains(pos.0, pos.1))
                                {
                                    hint_pressed = Some(act);
                                    hint_handled = true;
                                    break;
                                }
                            }
                            if !overlay_started {
                                overlay_started = true;
                                need_full_repaint = true;
                            }
                            drag_btn = Some(btn);
                            drag_start = pos;
                            drag_cur = pos;
                            dragged = false;
                            press_from_poll = true;
                        }
                    }

                    if !hint_handled && overlay_open {
                        // Motion while polling
                        if pos != drag_cur {
                            drag_cur = pos;
                            if overlay_mode == OverlayMode::ColorPicker {
                                need_dirty_repaint = true;
                            } else if overlay_mode == OverlayMode::Window && drag_btn.is_none() {
                                if let Some(ref wins) = cached_windows {
                                    let hit = hovered_window_rect(
                                        wins,
                                        pos.0,
                                        pos.1,
                                        scr_w as i32,
                                        scr_h as i32,
                                    );
                                    if hit != win_hover {
                                        win_hover = hit;
                                        need_dirty_repaint = true;
                                    }
                                }
                            } else if matches!(drag_btn, Some(DragButton::Left | DragButton::Right)) {
                                let min_d = (DRAG_MIN_LOGICAL * scale).round() as i32;
                                if (drag_cur.0 - drag_start.0)
                                    .abs()
                                    .max((drag_cur.1 - drag_start.1).abs())
                                    >= min_d
                                {
                                    dragged = true;
                                }
                                need_dirty_repaint = true;
                            }
                        }

                        // Falling button edges
                        for (bit, btn) in [
                            (0x0100u16, DragButton::Left),
                            (0x0400u16, DragButton::Right),
                            (0x0200u16, DragButton::Middle),
                        ] {
                            if btn == DragButton::Left
                                && (last_btn_mask & bit) != 0
                                && (mask & bit) == 0
                            {
                                if let Some(armed) = hint_pressed.take() {
                                    if !overlay_started
                                        && overlay_mode == OverlayMode::Region
                                        && hint_hits
                                            .iter()
                                            .any(|(rc, a)| *a == armed && rc.contains(pos.0, pos.1))
                                    {
                                        trigger_hint_action!(armed, pos);
                                    }
                                    continue;
                                }
                            }
                            if (last_btn_mask & bit) != 0 && (mask & bit) == 0 && drag_btn == Some(btn) {
                                let min_d = (DRAG_MIN_LOGICAL * scale).round().max(4.0) as i32;
                                match finish_overlay_release(
                                    btn,
                                    overlay_mode,
                                    dragged,
                                    drag_start,
                                    drag_cur,
                                    win_hover,
                                    scr_w,
                                    scr_h,
                                    min_d,
                                    &raw_frame,
                                    &mut color_fmt_idx,
                                ) {
                                    ReleaseAction::RepaintFull => {
                                        drag_btn = None;
                                        dragged = false;
                                        need_full_repaint = true;
                                    }
                                    ReleaseAction::ResetClick => {
                                        drag_btn = None;
                                        dragged = false;
                                        need_dirty_repaint = true;
                                    }
                                    ReleaseAction::PickColor(txt) => {
                                        close_overlay!();
                                        clipboard.set_text(&conn, clip_win, txt.clone());
                                        show_toast!(format!("{} {txt}", i18n::tr("Copied")), 1600);
                                        if !daemon_mode {
                                            instance_lock.take();
                                            standalone_delivered_at = Some(Instant::now());
                                            standalone_clip_lost = false;
                                        }
                                    }
                                    ReleaseAction::Capture { rect, edit, ocr } => {
                                        if let Some(frame) = raw_frame.take() {
                                            let op = overlay_open_in_paint;
                                            let fb = overlay_force_bar;
                                            let (cropped, cw, ch) = if let Some(rc) = rect {
                                                capture::crop_bgra(
                                                    &frame,
                                                    scr_w,
                                                    scr_h,
                                                    rc.x as u32,
                                                    rc.y as u32,
                                                    rc.w as u32,
                                                    rc.h as u32,
                                                )
                                            } else {
                                                (frame.into_vec(), scr_w, scr_h)
                                            };
                                            close_overlay!();
                                            if ocr {
                                                start_ocr!(cropped, cw, ch, false);
                                            } else if edit {
                                                if let Some(old) = editor_win.take() {
                                                    old.destroy(&conn);
                                                }
                                                let mw = setting_i64(&settings, "marker_width", 4);
                                                let mc = setting_str(&settings, "marker_color", "red");
                                                let quality = setting_i64(&settings, "png_quality", 80);
                                                if let Ok(png) = capture::encode_bgra_png(
                                                    &cropped, cw, 0, 0, cw, ch, quality,
                                                ) {
                                                    clipboard.set_png(&conn, clip_win, png);
                                                }
                                                if let Ok(ed) = EditorWin::open(
                                                    &conn,
                                                    screen_num,
                                                    &mut text_engine,
                                                    cropped,
                                                    cw,
                                                    ch,
                                                    scale,
                                                    apps_theme,
                                                    mw,
                                                    mc,
                                                ) {
                                                    editor_win = Some(ed);
                                                }
                                            } else {
                                                deliver_capture!(cropped, cw, ch, op, fb, rect);
                                            }
                                        }
                                    }
                                }
                                break;
                            }
                        }
                    }
                    last_btn_mask = mask;
                }
            }
        }

        // 7. Daemon Unix socket commands
        let mut quit_after = false;
        let mut settings_changed = false;
        if let Some(ref mut srv) = server {
            let _ = srv.poll_once(|line, _peer| {
                let trimmed = line.trim();
                if let Some(r) = cli::serve_hook(
                    trimmed,
                    &keys,
                    || keys.effective(&config::read(&config_path())),
                    |k, v| {
                        settings_changed = true;
                        apply_setting(k, v)
                    },
                    || snip_status!(false),
                ) {
                    return Some(r);
                }

                let parts: Vec<&str> = trimmed.split_whitespace().collect();
                match parts.first().copied().unwrap_or("") {
                    "PING" => Some("PONG".into()),
                    "QUIT" => {
                        close_overlay!();
                        quit_after = true;
                        Some("OK".into())
                    }
                    "stats" => {
                        if parts.get(1) == Some(&"trim") {
                            shm_surface::trim_heap();
                        }
                        Some(
                            json!({
                                "overlay_open": overlay_open,
                                "editor_open": editor_win.is_some(),
                                "has_raw_frame": raw_frame.is_some(),
                                "shm_bytes": ov_surface.width() * ov_surface.height() * 4,
                            })
                            .to_string(),
                        )
                    }
                    "full" => {
                        let full_parts: Vec<&str> = trimmed.splitn(4, ' ').collect();
                        if full_parts.len() != 4 {
                            return Some("ERR unknown command".into());
                        }
                        if session_locked() {
                            return Some("ERR locked".into());
                        }
                        let out_p = Path::new(full_parts[3].trim());
                        if full_parts[3].trim().is_empty() || !out_p.is_absolute() {
                            return Some("ERR output path must be absolute".into());
                        }
                        let at_a = if full_parts[1] == "-" { None } else { Some(full_parts[1]) };
                        let mon_a = if full_parts[2] == "-" { None } else { Some(full_parts[2]) };
                        let q = setting_i64(&settings, "png_quality", 80);
                        match capture::do_full_shot(
                            &conn,
                            root,
                            scr_w,
                            scr_h,
                            shm_ok,
                            at_a,
                            mon_a,
                            out_p,
                            q,
                        ) {
                            Ok(p) => Some(format!("ok {}", p.to_string_lossy())),
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    }
                    "quicksave" => {
                        if session_locked() {
                            return Some("ERR locked".into());
                        }
                        if overlay_open {
                            close_overlay!();
                        }
                        settings = keys.effective(&config::read(&config_path()));
                        let dir = effective_save_dir(&settings);
                        let q = setting_i64(&settings, "png_quality", 80);
                        match capture::do_quick_save(&conn, root, scr_w, scr_h, shm_ok, &dir, q) {
                            Ok((p, png_bytes)) => {
                                clipboard.set_png(&conn, clip_win, png_bytes);
                                last_saved = Some(p.to_string_lossy().into_owned());
                                show_toast!(quick_save_toast_message(&p), QUICK_SAVE_TOAST_MS);
                                Some(format!("ok {}", p.to_string_lossy()))
                            }
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    }
                    verb @ ("snip" | "snipwin" | "snippaint" | "pickcolor" | "snipbar") => {
                        if session_locked() {
                            return Some("ERR locked".into());
                        }
                        // Print during countdown -> shoot now!
                        if countdown_until.is_some() {
                            countdown_until = None;
                            let _ = conn.unmap_window(ov_win);
                            let _ = conn.sync();
                            ov_surface.release(&conn);
                            countdown_shoot_at = Some(Instant::now() + Duration::from_millis(150));
                            return Some("ok".into());
                        }
                        // If the dimmed overlay is already open (e.g. double Print press or
                        // duplicate hotkey trigger), NEVER re-grab the root window — doing so
                        // would screenshot our own dimmed overlay! Keep the clean un-dimmed
                        // `raw_frame`, update mode/flags if requested, and repaint cleanly.
                        if overlay_open && raw_frame.is_some() {
                            let new_mode = match verb {
                                "pickcolor" => OverlayMode::ColorPicker,
                                "snipwin" => OverlayMode::Window,
                                _ => OverlayMode::Region,
                            };
                            if overlay_mode != new_mode {
                                overlay_mode = new_mode;
                                if overlay_mode == OverlayMode::Window {
                                    let skip = own_windows(
                                        ov_win,
                                        clip_win,
                                        &editor_win,
                                        &post_bar,
                                        &toast_win,
                                        &pinned_wins,
                                    );
                                    let wins = list_window_rects(&conn, root, &skip);
                                    win_hover = hovered_window_rect(
                                        &wins,
                                        drag_cur.0,
                                        drag_cur.1,
                                        scr_w as i32,
                                        scr_h as i32,
                                    );
                                    cached_windows = Some(wins);
                                }
                            }
                            if verb == "snippaint" {
                                overlay_open_in_paint = true;
                            }
                            if verb == "snipbar" {
                                overlay_force_bar = Some(true);
                            }
                            need_full_repaint = true;
                            return Some("ok".into());
                        }
                        settings = keys.effective(&config::read(&config_path()));
                        let ready = parts
                            .get(2)
                            .copied()
                            .filter(|&s| s != "-")
                            .map(String::from);
                        let req = SnipRequest {
                            mode: match verb {
                                "pickcolor" => OverlayMode::ColorPicker,
                                "snipwin" => OverlayMode::Window,
                                _ => OverlayMode::Region,
                            },
                            open_in_paint: verb == "snippaint",
                            force_bar: if verb == "snipbar" { Some(true) } else { None },
                            ready_file: ready,
                        };
                        let def_delay = if verb == "pickcolor" {
                            0
                        } else {
                            setting_i64(&settings, "default_delay", 0).max(0) as u64
                        };
                        if def_delay > 0 {
                            start_countdown!(def_delay, req);
                            return Some("ok".into());
                        }
                        grab_guard.take();
                        match open_overlay!(req) {
                            Ok(()) => Some("ok".into()),
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    }
                    "delay" if parts.len() == 2 => {
                        if session_locked() {
                            return Some("ERR locked".into());
                        }
                        let ms = parts[1].parse::<u64>().unwrap_or(200).clamp(50, 60_000);
                        close_overlay!();
                        let now_delay = Instant::now();
                        countdown_until = Some(now_delay + Duration::from_millis(ms));
                        countdown_shoot_at = None;
                        countdown_last_sec = (ms / 1000).max(1);
                        countdown_req = Some(SnipRequest {
                            mode: OverlayMode::Region,
                            open_in_paint: false,
                            force_bar: None,
                            ready_file: None,
                        });
                        lock_poll_at = Some(now_delay);
                        Some("ok".into())
                    }
                    "cancel" => {
                        countdown_until = None;
                        countdown_shoot_at = None;
                        countdown_req = None;
                        close_overlay!();
                        Some("OK".into())
                    }
                    "shot" if test_mode && parts.len() == 2 => {
                        let out_p = Path::new(parts[1]);
                        let res = if overlay_open || countdown_until.is_some() {
                            ov_surface.save_png(out_p)
                        } else if let Some(ref ed) = editor_win {
                            ed.surface.save_png(out_p)
                        } else if let Some(ref b) = post_bar {
                            b.surface.save_png(out_p)
                        } else {
                            Err("no active surface".into())
                        };
                        match res {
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
        if settings_changed {
            settings = keys.effective(&config::read(&config_path()));
        }

        // 8. Live config / theme.json / fonts.json / locale.json updates via inotify
        if let Some(ref mut w) = watcher {
            if !w.drain_changes().is_empty() {
                settings = keys.effective(&config::read(&config_path()));
                let new_locale = i18n::reload_active_locale();
                let locale_changed = new_locale != active_locale;
                if locale_changed {
                    active_locale = new_locale;
                }
                let new_theme = theme::current_theme().mode(ThemeTarget::Apps);
                if new_theme != apps_theme {
                    apps_theme = new_theme;
                    if let Some(ref mut ed) = editor_win {
                        ed.set_theme(apps_theme, &conn, &mut text_engine);
                    }
                    if let Some(ref mut b) = post_bar {
                        b.mode = apps_theme;
                        b.render(&mut text_engine);
                        let _ = b.surface.present(&conn, b.win, b.gc, b.depth);
                    }
                }
                if locale_changed {
                    if let Some(ref mut ed) = editor_win {
                        ed.refresh_locale(&conn, &mut text_engine);
                    }
                    if let Some(ref mut b) = post_bar {
                        b.refresh_locale(&conn, &mut text_engine);
                    }
                    if overlay_open {
                        need_full_repaint = true;
                    }
                }
                let new_mode = match theme::font_smoothing() {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                };
                if new_mode != text_mode {
                    text_mode = new_mode;
                    if let Some(ref mut eng) = text_engine {
                        eng.set_mode(new_mode);
                    }
                }
            }
        }

        // 9. Repaint active overlay (full or fast dirty-rect!)
        if overlay_open && (need_full_repaint || need_dirty_repaint) {
            if let Some(ref frame) = raw_frame {
                let sel = if dragged && matches!(drag_btn, Some(DragButton::Left | DragButton::Right)) {
                    let x0 = drag_start.0.min(drag_cur.0).clamp(0, scr_w as i32 - 1);
                    let y0 = drag_start.1.min(drag_cur.1).clamp(0, scr_h as i32 - 1);
                    let x1 = drag_start.0.max(drag_cur.0).clamp(0, scr_w as i32 - 1);
                    let y1 = drag_start.1.max(drag_cur.1).clamp(0, scr_h as i32 - 1);
                    Some(PxRect::new(x0, y0, x1 - x0 + 1, y1 - y0 + 1))
                } else {
                    None
                };
                let bar_on = overlay_force_bar
                    .unwrap_or_else(|| setting_bool(&settings, "post_capture_bar", false));
                let st = OverlayRenderState {
                    raw_bgra: frame,
                    scr_w,
                    scr_h,
                    scale,
                    mode: overlay_mode,
                    started: overlay_started,
                    bar_on,
                    drag_btn,
                    sel,
                    win_hover,
                    cursor: drag_cur,
                    color_fmt_idx,
                };
                let out = if need_full_repaint {
                    draw::render_overlay_full(&mut ov_surface, &mut text_engine, &st)
                } else {
                    draw::render_overlay_dirty(&mut ov_surface, &mut text_engine, &st, deco_bounds)
                };
                if need_full_repaint || !out.hit_regions.is_empty() {
                    hint_hits = out.hit_regions;
                }
                deco_bounds = out.deco_bounds;
                let _ = ov_surface.present(&conn, ov_win, ov_gc, depth);
                let _ = conn.flush();
            }
            need_full_repaint = false;
            need_dirty_repaint = false;
        }

        // 10. Standalone exit check:
        // - If cancelled without delivering -> exit immediately.
        // - Once delivered -> stay alive invisibly serving X11 CLIPBOARD SelectionRequest
        //   at 0.00% CPU (poll(-1)) until Event::SelectionClear (or SIGTERM).
        if !daemon_mode {
            let ui_active = overlay_open
                || countdown_until.is_some()
                || countdown_shoot_at.is_some()
                || editor_win.is_some()
                || post_bar.is_some()
                || !pinned_wins.is_empty()
                || toast_win.is_some()
                || ocr_rx.is_some();
            if !ui_active
                && (standalone_delivered_at.is_none()
                    || standalone_clip_lost
                    || !clipboard.owns_clipboard())
            {
                break;
            }
        }

        // 11. Flush outgoing X11 requests & drain any events already buffered inside x11rb
        //     (e.g. SelectionRequest read during a .reply()/.sync()) before sleeping in poll!
        let _ = conn.flush();
        while let Ok(Some(ev)) = conn.poll_for_event() {
            pending_events.push_back(ev);
        }
        if !pending_events.is_empty() || STOP_REQUESTED.load(Ordering::Relaxed) {
            continue;
        }

        // Zero idle wakeups when hidden! 6ms poll during active overlay!
        // Zero idle wakeups otherwise: toast / post-bar expiry, the editor's live
        // clipboard update and the post-hide shot wake exactly at their deadline
        // (a hovered post bar has no deadline and sleeps until the next event).
        let tick = if overlay_open {
            Some(6) // R12 keymap / pointer polling while the overlay is up
        } else if countdown_until.is_some() || ocr_rx.is_some() {
            Some(25) // countdown Esc keymap poll, OCR worker result
        } else {
            None
        };
        let lock_deadline = (overlay_open || countdown_until.is_some() || countdown_shoot_at.is_some())
            .then(|| lock_poll_at.map_or_else(Instant::now, |t| t + LOCK_POLL_INTERVAL));
        let overlay_deadline = if overlay_open {
            overlay_opened_at.map(|at| at + OVERLAY_TIMEOUT)
        } else {
            None
        };
        let grab_deadline = grab_guard.as_ref().map(|g| g.expires_at);
        let timeout_ms = poll_timeout_ms(
            Instant::now(),
            tick,
            &[
                lock_deadline,
                overlay_deadline,
                grab_deadline,
                countdown_shoot_at,
                toast_win.as_ref().map(|t| t.expires_at),
                post_bar.as_ref().and_then(|b| b.expires_at),
                editor_win.as_ref().and_then(|e| e.clip_dirty_at),
            ],
        );

        let pfds = [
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
        ];
        let mut active_fds: Vec<libc::pollfd> = pfds
            .into_iter()
            .filter(|p| p.fd >= 0)
            .collect();
        if let Some(ref srv) = server {
            for cfd in srv.client_fds() {
                if cfd >= 0 {
                    active_fds.push(libc::pollfd {
                        fd: cfd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
            }
        }
        unsafe {
            libc::poll(
                active_fds.as_mut_ptr(),
                active_fds.len() as libc::nfds_t,
                timeout_ms,
            );
        }
    }

    // Clean teardown
    grab_guard.take();
    if overlay_open {
        let _ = conn.unmap_window(ov_win);
        let _ = conn.sync();
    }
    drop(raw_frame);
    ov_surface.release(&conn);
    shm_surface::trim_heap();
    if let Some(ed) = editor_win.take() {
        ed.destroy(&conn);
    }
    if let Some(b) = post_bar.take() {
        b.destroy(&conn);
    }
    if let Some(t) = toast_win.take() {
        t.destroy(&conn);
    }
    for pw in pinned_wins.drain(..) {
        pw.destroy(&conn);
    }
    cursors.release(&conn);
    let _ = conn.destroy_window(ov_win);
    let _ = conn.destroy_window(clip_win);
    let _ = conn.free_gc(ov_gc);
    let _ = conn.flush();
    0
}

#[allow(clippy::too_many_arguments)]
fn handle_overlay_key(
    k: OverlayKey,
    conn: &RustConnection,
    root: Window,
    ov_win: Window,
    clip_win: Window,
    scr_w: u32,
    scr_h: u32,
    scale: f32,
    settings: &Map<String, Value>,
    overlay_open: &mut bool,
    overlay_opened_at: &mut Option<Instant>,
    overlay_mode: &mut OverlayMode,
    overlay_started: &mut bool,
    overlay_open_in_paint: &mut bool,
    overlay_force_bar: &mut Option<bool>,
    raw_frame: &mut Option<RawFrame>,
    grab_guard: &mut Option<BestEffortGrab<'_>>,
    drag_btn: &mut Option<DragButton>,
    dragged: &mut bool,
    drag_cur: &mut (i32, i32),
    cached_windows: &mut Option<Vec<PxRect>>,
    win_hover: &mut Option<PxRect>,
    hint_hits: &mut Vec<(PxRect, HintAction)>,
    deco_bounds: &mut PxRect,
    ov_surface: &mut ShmSurface,
    text_engine: &mut Option<TextEngine>,
    cursors: &mut CursorManager,
    countdown_until: &mut Option<Instant>,
    countdown_shoot_at: &mut Option<Instant>,
    countdown_last_sec: &mut u64,
    countdown_req: &mut Option<SnipRequest>,
    prev_keymap: &mut [u8; 32],
    editor_win: &Option<EditorWin>,
    post_bar: &Option<PostBarWin>,
    toast_win: &Option<ToastState>,
    pinned_wins: &[PinnedWin],
    need_full_repaint: &mut bool,
    ov_gc: u32,
    depth: u8,
) {
    match k {
        OverlayKey::Esc => {
            grab_guard.take();
            if *overlay_open {
                let _ = conn.unmap_window(ov_win);
                let _ = conn.sync();
                *overlay_open = false;
            }
            *overlay_opened_at = None;
            *drag_btn = None;
            *dragged = false;
            *overlay_started = false;
            *cached_windows = None;
            *win_hover = None;
            hint_hits.clear();
            *deco_bounds = PxRect::default();
            *raw_frame = None;
            ov_surface.release(conn);
            shm_surface::trim_heap();
        }
        OverlayKey::W => {
            if *overlay_mode == OverlayMode::Window {
                *overlay_mode = OverlayMode::Region;
                *win_hover = None;
            } else {
                *overlay_mode = OverlayMode::Window;
                if cached_windows.is_none() {
                    let skip =
                        own_windows(ov_win, clip_win, editor_win, post_bar, toast_win, pinned_wins);
                    *cached_windows = Some(list_window_rects(conn, root, &skip));
                }
                if let Some(ref wins) = cached_windows {
                    *win_hover = hovered_window_rect(wins, drag_cur.0, drag_cur.1, scr_w as i32, scr_h as i32);
                }
            }
            *need_full_repaint = true;
        }
        OverlayKey::T => {
            *overlay_mode = if *overlay_mode == OverlayMode::TextOcr {
                OverlayMode::Region
            } else {
                OverlayMode::TextOcr
            };
            *win_hover = None;
            *need_full_repaint = true;
        }
        OverlayKey::C => {
            *overlay_mode = if *overlay_mode == OverlayMode::ColorPicker {
                OverlayMode::Region
            } else {
                OverlayMode::ColorPicker
            };
            *win_hover = None;
            *drag_btn = None;
            *dragged = false;
            *need_full_repaint = true;
        }
        OverlayKey::B => {
            let cur = overlay_force_bar
                .unwrap_or_else(|| setting_bool(settings, "post_capture_bar", false));
            *overlay_force_bar = Some(!cur);
            *need_full_repaint = true;
        }
            OverlayKey::K3 | OverlayKey::K5 | OverlayKey::K9 | OverlayKey::K0 => {
            let secs = match k {
                OverlayKey::K3 => 3u64,
                OverlayKey::K5 => 5u64,
                _ => setting_i64(settings, "long_delay", 9).clamp(1, 60) as u64,
            };
            grab_guard.take();
            if *overlay_open {
                let _ = conn.unmap_window(ov_win);
                let _ = conn.sync();
                *overlay_open = false;
            }
            *overlay_opened_at = None;
            *drag_btn = None;
            *dragged = false;
            *overlay_started = false;
            *cached_windows = None;
            *win_hover = None;
            hint_hits.clear();
            *deco_bounds = PxRect::default();
            *raw_frame = None;
            ov_surface.release(conn);
            shm_surface::trim_heap();

            *countdown_until = Some(Instant::now() + Duration::from_secs(secs));
            *countdown_shoot_at = None;
            *countdown_last_sec = secs;
            *countdown_req = Some(SnipRequest {
                mode: OverlayMode::Region,
                open_in_paint: *overlay_open_in_paint,
                force_bar: *overlay_force_bar,
                ready_file: None,
            });
            let (cw, ch, lh) = draw::countdown_dims(text_engine, scale);
            ov_surface.ensure_size(conn, cw, ch);
            draw::render_countdown(ov_surface, text_engine, secs, scale);
            let _ = conn.configure_window(
                ov_win,
                &ConfigureWindowAux::new()
                    .x((scr_w as i32 - cw as i32 - lh).max(0))
                    .y(lh)
                    .width(cw)
                    .height(ch)
                    .stack_mode(StackMode::ABOVE),
            );
            cursors.set(conn, ov_win, CursorKind::Pointer);
            let _ = conn.map_window(ov_win);
            let _ = ov_surface.present(conn, ov_win, ov_gc, depth);
            let _ = conn.flush();
            if let Some(km) = conn.query_keymap().ok().and_then(|c| c.reply().ok()) {
                *prev_keymap = km.keys;
            }
        }
    }
}

#[derive(Debug, PartialEq)]
enum ReleaseAction {
    RepaintFull,
    ResetClick,
    PickColor(String),
    Capture {
        rect: Option<PxRect>,
        edit: bool,
        ocr: bool,
    },
}

#[allow(clippy::too_many_arguments)]
fn finish_overlay_release(
    btn: DragButton,
    mode: OverlayMode,
    dragged: bool,
    start: (i32, i32),
    cur: (i32, i32),
    win_hover: Option<PxRect>,
    scr_w: u32,
    scr_h: u32,
    min_dim: i32,
    raw_frame: &Option<RawFrame>,
    color_fmt_idx: &mut u8,
) -> ReleaseAction {
    if mode == OverlayMode::ColorPicker {
        if btn == DragButton::Right {
            *color_fmt_idx = (*color_fmt_idx + 1) % 3;
            return ReleaseAction::RepaintFull;
        }
        if btn == DragButton::Left {
            if let Some(ref bgra) = raw_frame {
                let (r, g, b) = draw::sample_rgb(bgra, scr_w, scr_h, cur.0, cur.1);
                return ReleaseAction::PickColor(draw::format_color(r, g, b, *color_fmt_idx));
            }
        }
        return ReleaseAction::ResetClick;
    }

    if btn == DragButton::Middle {
        return ReleaseAction::Capture {
            rect: None,
            edit: false,
            ocr: false,
        };
    }

    let min_side = min_dim.max(4);

    if mode == OverlayMode::TextOcr && dragged {
        let rc = inclusive_rect(start, cur, scr_w, scr_h);
        if rc.w >= min_side && rc.h >= min_side {
            return ReleaseAction::Capture {
                rect: Some(rc),
                edit: false,
                ocr: true,
            };
        }
        return ReleaseAction::ResetClick;
    }

    if mode == OverlayMode::Window && !dragged {
        if let Some(rc) = win_hover {
            if rc.w >= min_side && rc.h >= min_side {
                return ReleaseAction::Capture {
                    rect: Some(rc),
                    edit: btn == DragButton::Right,
                    ocr: false,
                };
            }
        }
    }

    if dragged {
        let rc = inclusive_rect(start, cur, scr_w, scr_h);
        if rc.w >= min_side && rc.h >= min_side {
            return ReleaseAction::Capture {
                rect: Some(rc),
                edit: btn == DragButton::Right,
                ocr: false,
            };
        }
    }

    ReleaseAction::ResetClick
}

fn inclusive_rect(a: (i32, i32), b: (i32, i32), scr_w: u32, scr_h: u32) -> PxRect {
    let x0 = a.0.min(b.0).clamp(0, scr_w as i32 - 1);
    let y0 = a.1.min(b.1).clamp(0, scr_h as i32 - 1);
    let x1 = a.0.max(b.0).clamp(0, scr_w as i32 - 1);
    let y1 = a.1.max(b.1).clamp(0, scr_h as i32 - 1);
    PxRect::new(x0, y0, x1 - x0 + 1, y1 - y0 + 1)
}

// ---------------------------------------------------------------------------
// CLI Dispatch & Daemon Lifecycle (--restart / --start-daemon)
// ---------------------------------------------------------------------------

const DAEMON_UNIT: &str = "nfua-snip";
const DAEMON_UNIT_DESCRIPTION: &str = "Screenshot tool (Print, Win+Shift+S)";
const OLD_DAEMON_UNITS: &[&str] = &["snip-daemon"];

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Help,
    Hook,
    Daemon,
    Restart,
    StartDaemon,
    Quit,
    Full,
    QuickSave,
    Interactive,
}

fn parse_cli_action(args: &[String]) -> CliAction {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        return CliAction::Help;
    }
    if let Some(a0) = args.first().map(String::as_str) {
        match a0 {
            "--status" | "--get" | "--set" | "--keys" => return CliAction::Hook,
            "--daemon" => return CliAction::Daemon,
            "--restart" => return CliAction::Restart,
            "--start-daemon" => return CliAction::StartDaemon,
            "--quit" => return CliAction::Quit,
            _ => {}
        }
    }
    if args.iter().any(|a| a == "--quick-save") {
        return CliAction::QuickSave;
    }
    if args.iter().any(|a| a == "--full") {
        return CliAction::Full;
    }
    CliAction::Interactive
}

fn parse_quick_save_args(args: &[String]) -> Result<bool, String> {
    let mut standalone = false;
    for a in args {
        match a.as_str() {
            "--quick-save" => {}
            "--standalone" => standalone = true,
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    Ok(standalone)
}

fn daemon_command_argv_for(exe: &Path) -> Vec<String> {
    let exe_str = exe.to_string_lossy().into_owned();
    let is_multicall = exe
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n == "nfua-shell-bin");
    if is_multicall {
        vec![exe_str, "nfua-snip".into(), "--daemon".into()]
    } else {
        vec![exe_str, "--daemon".into()]
    }
}

fn busy_status_fields(reply: &str) -> Vec<&'static str> {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(reply) else {
        return Vec::new();
    };
    let mut busy = Vec::new();
    for &k in &["overlay_open", "editor_open", "countdown"] {
        if map.get(k).and_then(Value::as_bool).unwrap_or(false) {
            busy.push(k);
        }
    }
    busy
}


fn read_proc_env(pid: u32) -> Option<Vec<(String, String)>> {
    let raw = fs::read(format!("/proc/{pid}/environ")).ok()?;
    let mut out = Vec::new();
    for entry in raw.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(entry);
        if let Some((k, v)) = s.split_once('=') {
            if !k.is_empty() {
                out.push((k.to_string(), v.to_string()));
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn clean_daemon_env(pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    pairs
        .into_iter()
        .filter(|(k, _)| !is_agent_env_key(k))
        .collect()
}

fn find_session_env_for_display(tag: &str) -> Option<(Vec<(String, String)>, String)> {
    let my_uid = unsafe { libc::geteuid() };
    let Ok(rd) = fs::read_dir("/proc") else {
        return None;
    };
    let mut candidates: Vec<(u32, String)> = Vec::new();
    for ent in rd.flatten() {
        let Ok(pid) = ent.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) else {
            continue;
        };
        let name = comm.trim();
        if !matches!(name, "xfce4-session" | "xfsettingsd" | "xfwm4") {
            continue;
        }
        if let Ok(meta) = fs::metadata(format!("/proc/{pid}")) {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != my_uid {
                continue;
            }
        }
        candidates.push((pid, name.to_string()));
    }
    for (pid, name) in candidates {
        if let Some(env_pairs) = read_proc_env(pid) {
            if env_pairs.iter().any(|(k, v)| {
                nfua_common_rs::agent_gate::is_agent_env_key(k.as_bytes())
                    || nfua_common_rs::agent_gate::is_agent_env_pair(k.as_bytes(), v.as_bytes())
            }) {
                continue;
            }
            let disp = env_pairs
                .iter()
                .find(|(k, _)| k == "DISPLAY")
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            let ptag = disp
                .rfind(':')
                .and_then(|c| disp[c..].find('.').map(|d| &disp[..c + d]))
                .unwrap_or(disp)
                .replace('/', "_");
            if tag.is_empty() || ptag == tag {
                return Some((clean_daemon_env(env_pairs), format!("{name} (pid {pid})")));
            }
        }
    }
    None
}

fn stop_old_daemon_units() {
    for &unit in OLD_DAEMON_UNITS {
        let svc = format!("{unit}.service");
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "stop", &svc])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "reset-failed", &svc])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

fn start_snip_unit(daemon_env: &[(String, String)], exe_argv: &[String]) -> Result<(), String> {
    let mut cmd = std::process::Command::new("systemd-run");
    cmd.args([
        "--user",
        "--collect",
        &format!("--unit={DAEMON_UNIT}"),
        "--property=Restart=on-failure",
        &format!("--description={DAEMON_UNIT_DESCRIPTION}"),
    ]);
    for (k, v) in daemon_env {
        if !k.is_empty() && !k.contains('=') && !v.contains('\0') {
            cmd.arg(format!("--setenv={k}={v}"));
        }
    }
    cmd.arg("--");
    cmd.args(exe_argv);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let out = cmd.output().map_err(|e| format!("systemd-run: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn wait_for_daemon_pong(sock: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if ipc::ask(sock, ipc::PING, Duration::from_millis(250)) == AskResult::Reply("PONG".into()) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn cmd_restart(sock: &Path) -> i32 {
    if paths::in_test() || env::var("SNIP_TEST").as_deref() == Ok("1") {
        eprintln!("snip: --restart refused inside a test session");
        return 1;
    }
    let status_reply = match ipc::ask(sock, "STATUS", Duration::from_secs(2)) {
        AskResult::Reply(r) => Some(r),
        _ => None,
    };
    if let Some(ref reply) = status_reply {
        let busy = busy_status_fields(reply);
        if !busy.is_empty() {
            eprintln!(
                "snip: not restarted, a snip is open ({}); try again when it is closed",
                busy.join(", ")
            );
            return 1;
        }
    }

    let tag = display_tag();
    let old_pid = status_reply
        .as_deref()
        .and_then(|r| serde_json::from_str::<Value>(r).ok())
        .and_then(|v| v.get("pid").and_then(Value::as_u64))
        .map(|p| p as u32);

    let (daemon_env, donor) = if let Some(pid) = old_pid {
        if let Some(penv) = read_proc_env(pid) {
            if !penv.iter().any(|(k, v)| {
                nfua_common_rs::agent_gate::is_agent_env_key(k.as_bytes())
                    || nfua_common_rs::agent_gate::is_agent_env_pair(k.as_bytes(), v.as_bytes())
            }) {
                (clean_daemon_env(penv), format!("the running daemon (pid {pid})"))
            } else if let Some(found) = find_session_env_for_display(&tag) {
                found
            } else {
                eprintln!("snip: no desktop session found to take the environment from");
                return 1;
            }
        } else if let Some(found) = find_session_env_for_display(&tag) {
            found
        } else {
            eprintln!("snip: no desktop session found to take the environment from");
            return 1;
        }
    } else if paths::in_automation() {
        match find_session_env_for_display(&tag) {
            Some(found) => found,
            None => {
                eprintln!("snip: no desktop session found to take the environment from");
                return 1;
            }
        }
    } else {
        (clean_daemon_env(env::vars().collect()), "this session".into())
    };

    let Ok(exe) = env::current_exe() else {
        eprintln!("snip: restart failed: cannot determine executable path");
        return 1;
    };
    let exe_argv = daemon_command_argv_for(&exe);

    let _ = ipc::ask(sock, "QUIT", Duration::from_secs(3));
    let stop_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < stop_deadline {
        if ipc::ask(sock, ipc::PING, Duration::from_millis(200)) == AskResult::NoServer {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "reset-failed", &format!("{DAEMON_UNIT}.service")])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    stop_old_daemon_units();

    if let Err(detail) = start_snip_unit(&daemon_env, &exe_argv) {
        eprintln!("snip: restart failed: {detail}; environment from {donor}");
        return 1;
    }
    if !wait_for_daemon_pong(sock, Duration::from_secs(10)) {
        eprintln!("snip: restart failed: daemon did not answer PING; environment from {donor}");
        return 1;
    }
    println!("snip: restarted: systemd user unit {DAEMON_UNIT}; environment from {donor}");
    0
}

fn cmd_start_daemon(sock: &Path) -> i32 {
    if ipc::ask(sock, ipc::PING, Duration::from_millis(500)) == AskResult::Reply("PONG".into()) {
        println!("snip: the daemon is already running");
        return 0;
    }
    if paths::in_test() || env::var("SNIP_TEST").as_deref() == Ok("1") {
        eprintln!("snip: --start-daemon refused inside a test session");
        return 1;
    }

    let tag = display_tag();
    let (daemon_env, donor) = if paths::in_automation() {
        match find_session_env_for_display(&tag) {
            Some(found) => found,
            None => {
                eprintln!("snip: no desktop session found to take the environment from");
                return 1;
            }
        }
    } else {
        (clean_daemon_env(env::vars().collect()), "this session".into())
    };

    let Ok(exe) = env::current_exe() else {
        eprintln!("snip: daemon not started: cannot determine executable path");
        return 1;
    };
    let exe_argv = daemon_command_argv_for(&exe);

    stop_old_daemon_units();
    if let Err(detail) = start_snip_unit(&daemon_env, &exe_argv) {
        eprintln!("snip: daemon not started: {detail}; environment from {donor}");
        return 1;
    }
    if !wait_for_daemon_pong(sock, Duration::from_secs(10)) {
        eprintln!("snip: daemon not started: started but not answering; environment from {donor}");
        return 1;
    }
    println!("snip: daemon started: systemd user unit {DAEMON_UNIT}; environment from {donor}");
    0
}

/// Answer from the daemon socket for a client request.
#[derive(Debug, PartialEq, Eq)]
enum DaemonAnswer {
    Reply(String),
    /// Nothing is listening: safe to do the work in this process instead.
    Absent,
    /// The daemon took the request but did not answer in time. It may still act on it, so
    /// this process must not start a second overlay or capture of its own.
    Pending,
}

/// Classify one [`ipc::ask`] result. A missing reply only counts as "daemon absent" when a
/// fresh probe finds nobody listening (the daemon died); a live but slow daemon is pending.
fn classify_daemon_answer(first: AskResult, probe: impl FnOnce() -> AskResult) -> DaemonAnswer {
    match first {
        AskResult::Reply(r) => DaemonAnswer::Reply(r),
        AskResult::NoServer => DaemonAnswer::Absent,
        AskResult::NoReply => match probe() {
            AskResult::NoServer => DaemonAnswer::Absent,
            _ => DaemonAnswer::Pending,
        },
    }
}

fn ask_daemon(sock: &Path, line: &str, timeout: Duration) -> DaemonAnswer {
    classify_daemon_answer(ipc::ask(sock, line, timeout), || {
        ipc::ask(sock, ipc::PING, Duration::from_millis(300))
    })
}

fn daemon_reply_error(reply: &str) -> String {
    match reply {
        "ERR busy" => "busy: answer the open snip prompt first".into(),
        r => r.strip_prefix("ERR ").unwrap_or(r).to_string(),
    }
}

fn print_help() {
    println!(
        "usage: nfua-snip-rs [--region]      the snipping overlay (drag / middle-click / right-drag)\n\
         \x20      nfua-snip-rs --window        start directly in window capture mode\n\
         \x20      nfua-snip-rs --paint         snip and open saved screenshot in Paint\n\
         \x20      nfua-snip-rs --pick-color    zoomed 11x11 screen color picker (#RRGGBB / rgb / hsl)\n\
         \x20      nfua-snip-rs --bar           snip with post-capture micro-bar\n\
         \x20      nfua-snip-rs --standalone    one-shot mode without talking to daemon\n\
         \x20      nfua-snip-rs --quick-save    instant full-screen PNG to screenshots folder + clipboard\n\
         \x20      nfua-snip-rs --full [--at X,Y | --monitor NAME] --output FILE\n\
         \x20      nfua-snip-rs --daemon        resident daemon mode\n\
         \x20      nfua-snip-rs --restart       restart the daemon (user unit nfua-snip)\n\
         \x20      nfua-snip-rs --start-daemon  start the daemon as user unit nfua-snip unless running\n\
         \x20      nfua-snip-rs --status | --get KEY | --set KEY VALUE | --keys [--json] | --quit"
    );
}

fn parse_full_args(args: &[String]) -> Result<(Option<String>, Option<String>, PathBuf), String> {
    let mut flat: Vec<String> = Vec::new();
    for a in args {
        if let Some((k, v)) = a.split_once('=') {
            if matches!(k, "--at" | "--monitor" | "--output" | "-o") {
                flat.push(k.to_string());
                flat.push(v.to_string());
                continue;
            }
        }
        flat.push(a.clone());
    }
    let mut at_arg = None;
    let mut mon_arg = None;
    let mut out_arg = None;
    let mut i = 0;
    while i < flat.len() {
        match flat[i].as_str() {
            "--full" | "--standalone" => {
                i += 1;
            }
            "--at" => {
                let v = flat.get(i + 1).ok_or("--at needs a value")?;
                let (xs, ys) = v
                    .split_once(',')
                    .ok_or_else(|| format!("--at wants X,Y (real pixels), got {v:?}"))?;
                if xs.parse::<i32>().is_err() || ys.parse::<i32>().is_err() {
                    return Err(format!("--at wants X,Y (real pixels), got {v:?}"));
                }
                at_arg = Some(v.clone());
                i += 2;
            }
            "--monitor" => {
                let v = flat.get(i + 1).ok_or("--monitor needs a value")?;
                mon_arg = Some(v.clone());
                i += 2;
            }
            "--output" | "-o" => {
                let v = flat.get(i + 1).ok_or("--output needs a value")?;
                out_arg = Some(absolutize_output_path(v)?);
                i += 2;
            }
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    if at_arg.is_some() && mon_arg.is_some() {
        return Err("--at and --monitor exclude each other".into());
    }
    let out = out_arg.ok_or("--output FILE is needed")?;
    Ok((at_arg, mon_arg, out))
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    let keys = key_table();
    let sock = socket_path();
    let daemon_lock_name = format!("snip{}.daemon", display_tag());

    match parse_cli_action(&args) {
        CliAction::Help => {
            print_help();
            std::process::exit(0);
        }
        CliAction::Hook => {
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
                    let eff = keys.effective(&config::read(&config_path()));
                    let mut m = Map::new();
                    m.insert("overlay_open".into(), json!(false));
                    m.insert("color_picker_open".into(), json!(false));
                    m.insert("editor_open".into(), json!(false));
                    m.insert("countdown".into(), json!(false));
                    m.insert("bar_open".into(), json!(false));
                    m.insert("pinned_count".into(), json!(0));
                    m.insert("socket".into(), json!(sock.to_string_lossy()));
                    m.insert("config".into(), json!(config_path().to_string_lossy()));
                    m.insert("config_exists".into(), json!(config_path().exists()));
                    m.insert(
                        "save_dir_effective".into(),
                        json!(effective_save_dir(&eff).to_string_lossy()),
                    );
                    for (k, v) in theme::status_fields(ThemeTarget::Apps) {
                        m.insert(k, v);
                    }
                    m
                },
                || ipc::lock_pid(&daemon_lock_name),
                &mut out,
                &mut err,
            )
            .unwrap_or(2);
            std::process::exit(rc);
        }
        CliAction::Daemon => {
            std::process::exit(run_host(true, None));
        }
        CliAction::Restart => {
            std::process::exit(cmd_restart(&sock));
        }
        CliAction::StartDaemon => {
            std::process::exit(cmd_start_daemon(&sock));
        }
        CliAction::Quit => {
            let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
            std::process::exit(0);
        }
        CliAction::QuickSave => {
            let standalone_flag = match parse_quick_save_args(&args) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("snip: {e}");
                    std::process::exit(2);
                }
            };
            let standalone = standalone_flag || env::var("SNIP_NO_DAEMON").as_deref() == Ok("1");
            if !standalone {
                match ask_daemon(&sock, "quicksave", Duration::from_secs(20)) {
                    DaemonAnswer::Reply(r) => {
                        if let Some(p) = r.strip_prefix("ok ") {
                            println!("{p}");
                            std::process::exit(0);
                        }
                        if !r.starts_with("ERR unknown command") {
                            eprintln!("snip: {}", daemon_reply_error(&r));
                            std::process::exit(1);
                        }
                    }
                    DaemonAnswer::Pending => {
                        eprintln!("snip: the daemon did not answer in time; not saving a second copy");
                        std::process::exit(1);
                    }
                    DaemonAnswer::Absent => {}
                }
            }
            std::process::exit(run_quick_save_standalone(&keys));
        }
        CliAction::Full | CliAction::Interactive => {}
    }

    // --full [--at X,Y | --monitor NAME] --output FILE
    if args.iter().any(|a| a == "--full") {
        let (at_arg, mon_arg, out_path) = match parse_full_args(&args) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("snip: {e}");
                std::process::exit(2);
            }
        };
        let standalone = args.iter().any(|a| a == "--standalone")
            || env::var("SNIP_NO_DAEMON").as_deref() == Ok("1");
        if !standalone {
            let line = format!(
                "full {} {} {}",
                at_arg.as_deref().unwrap_or("-"),
                mon_arg.as_deref().unwrap_or("-"),
                out_path.to_string_lossy()
            );
            match ask_daemon(&sock, &line, Duration::from_secs(20)) {
                DaemonAnswer::Reply(r) => {
                    if let Some(p) = r.strip_prefix("ok ") {
                        println!("{p}");
                        std::process::exit(0);
                    }
                    if !r.starts_with("ERR unknown command") {
                        eprintln!("snip: {}", daemon_reply_error(&r));
                        std::process::exit(1);
                    }
                }
                DaemonAnswer::Pending => {
                    eprintln!("snip: the daemon did not answer in time; it may still write the file");
                    std::process::exit(1);
                }
                DaemonAnswer::Absent => {}
            }
        }
        if session_locked() {
            eprintln!("snip: session is locked");
            std::process::exit(1);
        }
        let (conn, screen_num) = match RustConnection::connect(None) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("snip: cannot open display: {e}");
                std::process::exit(1);
            }
        };
        let scr = &conn.setup().roots[screen_num];
        let shm_ok = shm::query_version(&conn)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        let eff = keys.effective(&config::read(&config_path()));
        let q = setting_i64(&eff, "png_quality", 80);
        match capture::do_full_shot(
            &conn,
            scr.root,
            scr.width_in_pixels as u32,
            scr.height_in_pixels as u32,
            shm_ok,
            at_arg.as_deref(),
            mon_arg.as_deref(),
            &out_path,
            q,
        ) {
            Ok(p) => {
                println!("{}", p.display());
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("snip: {e}");
                std::process::exit(1);
            }
        }
    }

    // Parse interactive overlay flags (--region, --window, --paint, --pick-color, --bar, --standalone)
    let mut mode = OverlayMode::Region;
    let mut open_in_paint = false;
    let mut force_bar: Option<bool> = None;
    let mut standalone = env::var("SNIP_NO_DAEMON").as_deref() == Ok("1");

    for a in &args {
        match a.as_str() {
            "--region" => mode = OverlayMode::Region,
            "--window" => mode = OverlayMode::Window,
            "--pick-color" => mode = OverlayMode::ColorPicker,
            "--paint" => open_in_paint = true,
            "--bar" => force_bar = Some(true),
            "--standalone" => standalone = true,
            other => {
                eprintln!("snip: unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }

    let ready = env::var("SNIP_READY_FILE").ok().filter(|s| !s.is_empty());

    // Try running daemon first unless --standalone / SNIP_NO_DAEMON=1
    if !standalone {
        let verb = if mode == OverlayMode::ColorPicker {
            "pickcolor"
        } else if mode == OverlayMode::Window {
            "snipwin"
        } else if open_in_paint {
            "snippaint"
        } else if force_bar == Some(true) {
            "snipbar"
        } else {
            "snip"
        };
        // The daemon's "ok" is the ready acknowledgement: it is sent once the overlay is
        // up and the grab attempt is done. The ready marker is written here, in the
        // client, so the daemon never touches a caller-chosen path.
        let cmd = format!("{verb} cli -");
        match ask_daemon(&sock, &cmd, Duration::from_secs(3)) {
            DaemonAnswer::Reply(r) if r.starts_with("ok") => {
                if let Some(rf) = ready_marker_path(ready.as_deref()) {
                    if let Err(e) = write_marker_file(&rf) {
                        eprintln!("snip: ready marker {}: {e}", rf.display());
                    }
                }
                std::process::exit(0);
            }
            DaemonAnswer::Reply(r) if r.starts_with("ERR locked") => std::process::exit(0),
            DaemonAnswer::Reply(r) => {
                eprintln!("snip: {}", daemon_reply_error(&r));
                std::process::exit(1);
            }
            DaemonAnswer::Pending => {
                // A slow daemon may still open its overlay; a second one here would fight
                // it for the grab.
                eprintln!("snip: the daemon did not answer in time; not opening a second overlay");
                std::process::exit(1);
            }
            DaemonAnswer::Absent => {
                // Daemon not running -> seamlessly fall back to standalone one-shot!
            }
        }
    }

    let req = SnipRequest {
        mode,
        open_in_paint,
        force_bar,
        ready_file: ready,
    };
    std::process::exit(run_host(false, Some(req)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_bgra_png_roundtrip() {
        let mut bgra = vec![0u8; 4 * 4 * 4];
        for px in bgra.as_chunks_mut::<4>().0 {
            px[0] = 0x10; // B
            px[1] = 0x20; // G
            px[2] = 0x30; // R
            px[3] = 0xff;
        }
        let png_data = capture::encode_bgra_png(&bgra, 4, 0, 0, 4, 4, 80).unwrap();
        assert_eq!(&png_data[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn test_format_color_1to1_python() {
        assert_eq!(draw::format_color(255, 0, 0, 0), "#FF0000");
        assert_eq!(draw::format_color(255, 0, 0, 1), "rgb(255, 0, 0)");
        assert_eq!(draw::format_color(255, 0, 0, 2), "hsl(0, 100%, 50%)");
        assert_eq!(draw::format_color(128, 128, 128, 2), "hsl(0, 0%, 50%)");
        assert_eq!(draw::format_color(0, 128, 128, 0), "#008080");
        assert_eq!(draw::format_color(0, 128, 128, 2), "hsl(180, 100%, 25%)");
    }

    #[test]
    fn test_daily_incrementing_filename() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-snip-name-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p1 = capture::write_new_snip_file(&dir, "Snip", b"png1").unwrap();
        let p2 = capture::write_new_snip_file(&dir, "Snip", b"png2").unwrap();
        assert!(p1.file_name().unwrap().to_str().unwrap().ends_with("_1.png"));
        assert!(p2.file_name().unwrap().to_str().unwrap().ends_with("_2.png"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_clean_launch_env_strips_agent_vars() {
        env::set_var("CLAUDECODE_TEST_VAR", "1");
        env::set_var("ANTIGRAVITY_TEST_VAR", "1");
        env::set_var("AGY_TEST_VAR", "1");
        let clean = capture::clean_launch_env();
        assert!(!clean.iter().any(|(k, _)| k.starts_with("CLAUDE")));
        assert!(!clean.iter().any(|(k, _)| k.starts_with("ANTIGRAVITY_")));
        assert!(!clean.iter().any(|(k, _)| k.starts_with("AGY_")));
        env::remove_var("CLAUDECODE_TEST_VAR");
        env::remove_var("ANTIGRAVITY_TEST_VAR");
        env::remove_var("AGY_TEST_VAR");
    }

    #[test]
    fn test_poll_timeout_sleeps_forever_when_idle_and_wakes_at_deadlines() {
        let now = Instant::now();
        assert_eq!(poll_timeout_ms(now, None, &[None, None]), -1, "idle = no wakeups");
        assert_eq!(poll_timeout_ms(now, Some(6), &[None]), 6);
        let d = now + Duration::from_millis(1800);
        assert_eq!(poll_timeout_ms(now, None, &[Some(d)]), 1800, "toast: one wakeup");
        assert_eq!(poll_timeout_ms(now, Some(25), &[Some(d)]), 25, "tick wins when sooner");
        let soon = now + Duration::from_micros(300);
        assert_eq!(poll_timeout_ms(now, None, &[Some(d), Some(soon)]), 1, "rounded up, never 0 early");
        let past = now - Duration::from_millis(5);
        assert_eq!(poll_timeout_ms(now, None, &[Some(past)]), 0);
    }

    #[test]
    fn test_ocr_large_output_does_not_deadlock_on_full_pipe() {
        // A fake `tesseract` that prints 200 KB (> 64 KiB pipe buffer) and exits. Before the
        // reader thread, it blocked on write forever and the OCR always ended "timed out".
        use std::os::unix::fs::PermissionsExt;
        let dir = env::temp_dir().join(format!("nfua-snip-ocr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("tesseract");
        fs::write(
            &fake,
            "#!/bin/sh\ncat >/dev/null\nhead -c 200000 /dev/zero | tr '\\0' 'a'\necho\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let old_path = env::var_os("PATH").unwrap_or_default();
        let mut parts = vec![dir.clone()];
        parts.extend(env::split_paths(&old_path));
        env::set_var("PATH", env::join_paths(parts).unwrap());
        env::set_var("SNIP_OCR_TIMEOUT_MS", "5000");
        let img = [0xffu8; 4 * 8 * 8];
        let t0 = Instant::now();
        let out = capture::run_ocr(&img, 8, 8, "eng");
        env::set_var("PATH", &old_path);
        env::remove_var("SNIP_OCR_TIMEOUT_MS");
        let _ = fs::remove_dir_all(&dir);
        match out {
            capture::OcrOutcome::Text(t) => assert_eq!(t.len(), 200_000),
            other => panic!("expected the full text, got {other:?}"),
        }
        assert!(t0.elapsed() < Duration::from_secs(4), "must not wait for the timeout");
    }

    #[test]
    fn test_file_prefix_cannot_escape_save_dir() {
        assert_eq!(capture::sanitize_file_prefix("Snip"), "Snip");
        assert_eq!(capture::sanitize_file_prefix("../../etc/x"), "_._.._etc_x");
        assert_eq!(capture::sanitize_file_prefix(".hidden"), "_hidden");
        assert_eq!(capture::sanitize_file_prefix("a\0b\nc"), "a_b_c");
        assert_eq!(capture::sanitize_file_prefix(""), "Snip");
        assert_eq!(capture::sanitize_file_prefix("Знімок"), "Знімок");
        let dir = env::temp_dir().join(format!("nfua-snip-prefix-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let p = capture::write_new_snip_file(&dir, "../escape", b"x").unwrap();
        assert_eq!(p.parent(), Some(dir.as_path()), "file stays inside save_dir");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_corrupt_config_falls_back_to_defaults() {
        let keys = key_table();
        let dir = env::temp_dir().join(format!("nfua-snip-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cases: [&[u8]; 7] = [
            b"",
            b"{",
            b"null",
            b"[1,2]",
            b"{\"marker_width\": \"huge\", \"png_quality\": -5, \"save_dir\": 7}",
            b"\xff\xfe\x00 not utf-8",
            b"{\"default_delay\": 99999999999999999999}",
        ];
        for (i, raw) in cases.iter().enumerate() {
            let f = dir.join(format!("settings{i}.json"));
            fs::write(&f, raw).unwrap();
            let eff = keys.effective(&config::read(&f));
            let mw = setting_i64(&eff, "marker_width", 4);
            assert!((1..=20).contains(&mw), "marker_width {mw} from case {i}");
            let q = setting_i64(&eff, "png_quality", 80);
            assert!((0..=100).contains(&q), "png_quality {q} from case {i}");
            let d = setting_i64(&eff, "default_delay", 0);
            assert!((0..=30).contains(&d), "default_delay {d} from case {i}");
            assert!(!effective_save_dir(&eff).as_os_str().is_empty());
        }
        // Missing file and missing folder behave like an empty config.
        let eff = keys.effective(&config::read(&dir.join("nope/settings.json")));
        assert_eq!(setting_str(&eff, "file_prefix", "?"), "Snip");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_keymap_helper_and_inclusive_rect() {
        let mut km = [0u8; 32];
        km[1] = 1 << 1; // keycode 9 (Escape)
        assert!(key_down_in_keymap(&km, Some(9)));
        assert!(!key_down_in_keymap(&km, Some(10)));
        assert!(!key_down_in_keymap(&km, None));

        let r = inclusive_rect((600, 480), (1640, 1220), 3840, 2160);
        assert_eq!(r, PxRect::new(600, 480, 1041, 741));
    }

    #[test]
    fn test_parse_full_args() {
        let a = vec![
            "--full".into(),
            "--at=100,200".into(),
            "--output".into(),
            "/tmp/out.png".into(),
        ];
        let (at, mon, out) = parse_full_args(&a).unwrap();
        assert_eq!(at.as_deref(), Some("100,200"));
        assert_eq!(mon, None);
        assert_eq!(out, PathBuf::from("/tmp/out.png"));

        // Conflicting --at and --monitor -> Err
        let bad = vec![
            "--full".into(),
            "--at".into(),
            "1,2".into(),
            "--monitor".into(),
            "HDMI-0".into(),
            "--output".into(),
            "/tmp/x.png".into(),
        ];
        assert!(parse_full_args(&bad).is_err());
    }

    #[test]
    fn test_key_table_defaults_match_python() {
        let kt = key_table();
        let eff = kt.effective(&Map::new());
        assert_eq!(eff["save_dir"], json!("~/Desktop/Screenshots"));
        assert_eq!(eff["file_prefix"], json!("Snip"));
        assert_eq!(eff["default_delay"], json!(0));
        assert_eq!(eff["long_delay"], json!(9));
        assert_eq!(eff["ocr_langs"], json!("auto"));
        assert_eq!(eff["marker_width"], json!(4));
        assert_eq!(eff["marker_color"], json!("red"));
        assert_eq!(eff["png_quality"], json!(80));
        assert_eq!(eff["post_capture_bar"], json!(false));
    }

    #[test]
    fn test_restart_and_start_daemon_cli_parsing() {
        assert_eq!(parse_cli_action(&["--restart".into()]), CliAction::Restart);
        assert_eq!(
            parse_cli_action(&["--start-daemon".into()]),
            CliAction::StartDaemon
        );
        assert_eq!(parse_cli_action(&["--daemon".into()]), CliAction::Daemon);
        assert_eq!(parse_cli_action(&["--quit".into()]), CliAction::Quit);
        assert_eq!(parse_cli_action(&["--status".into()]), CliAction::Hook);
        assert_eq!(
            parse_cli_action(&["--restart".into(), "--help".into()]),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_action(&["--full".into(), "--output".into(), "/tmp/a.png".into()]),
            CliAction::Full
        );
        assert_eq!(parse_cli_action(&["--quick-save".into()]), CliAction::QuickSave);
        assert_eq!(
            parse_cli_action(&["--quick-save".into(), "--standalone".into()]),
            CliAction::QuickSave
        );
        assert_eq!(
            parse_cli_action(&["--quick-save".into(), "--help".into()]),
            CliAction::Help
        );
        assert_eq!(parse_cli_action(&["--bar".into()]), CliAction::Interactive);

        // Multi-call vs standalone daemon command construction
        assert_eq!(
            daemon_command_argv_for(Path::new("/usr/lib/nfua-os/nfua-shell-bin")),
            vec!["/usr/lib/nfua-os/nfua-shell-bin", "nfua-snip", "--daemon"]
        );
        assert_eq!(
            daemon_command_argv_for(Path::new("/usr/local/bin/nfua-snip-rs")),
            vec!["/usr/local/bin/nfua-snip-rs", "--daemon"]
        );

        // Busy status detection matches Python restart_daemon guard
        assert_eq!(
            busy_status_fields(r#"{"overlay_open":true,"editor_open":false,"countdown":true}"#),
            vec!["overlay_open", "countdown"]
        );
        assert!(busy_status_fields(r#"{"overlay_open":false}"#).is_empty());
        assert!(busy_status_fields("not json").is_empty());
    }

    #[test]
    fn test_i18n_uk_snip_labels() {
        let prev = i18n::active_locale();
        let _ = i18n::set_active_locale("uk");
        let snip = i18n::tr("Snip");
        let undo = i18n::tr("Undo");
        let save = i18n::tr("Save");
        let pin = i18n::tr("Pin on screen");
        let bar = i18n::tr(" [Bar: ON]");
        let _ = i18n::set_active_locale(&prev);
        assert_eq!(snip, "Фрагмент");
        assert_eq!(undo, "Скасувати");
        assert_eq!(save, "Зберегти");
        assert_eq!(pin, "Закріпити на екрані");
        assert_eq!(bar, " [Панель: УВІМК.]");
    }

    #[test]
    fn test_laser34_snip_security_guards() {
        use std::os::unix::fs::PermissionsExt;

        // 1. Relative -o paths are absolutized against cwd
        let a = vec!["--full".into(), "-o".into(), "rel_shot.png".into()];
        let (_, _, out) = parse_full_args(&a).unwrap();
        assert!(out.is_absolute(), "relative -o must be absolutized: {out:?}");
        assert!(out.ends_with("rel_shot.png"));

        let a_eq = vec!["--full".into(), "-o=eq_shot.png".into()];
        let (_, _, out_eq) = parse_full_args(&a_eq).unwrap();
        assert!(out_eq.is_absolute());
        assert!(out_eq.ends_with("eq_shot.png"));

        // Empty or control chars in -o rejected
        assert!(absolutize_output_path("").is_err());
        assert!(absolutize_output_path("/tmp/bad\n.png").is_err());

        // 2. Editor resize dims capped safely (prevents huge ConfigureNotify SHM OOM)
        assert_eq!(editor::clamp_editor_dims(0, 100, 3840, 2160), None);
        assert_eq!(editor::clamp_editor_dims(65535, 65535, 3840, 2160), Some((3840, 2160)));
        assert_eq!(editor::clamp_editor_dims(1200, 800, 3840, 2160), Some((1200, 800)));

        // 3. Safe 0600 file creation, no clobber, and u32::MAX filename counter doesn't hang
        let dir = env::temp_dir().join(format!("nfua-snip-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let atomic_p = dir.join("atomic.png");
        capture::write_atomic_bytes(&atomic_p, b"pngdata").unwrap();
        let mode_a = fs::metadata(&atomic_p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_a, 0o600);

        let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::localtime_r(&secs, &mut tm); }
        let day = format!("{:04}{:02}{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday);
        let max_sentinel = dir.join(format!("Snip_{day}_000000_{}.png", u32::MAX));
        fs::write(&max_sentinel, b"max").unwrap();
        let saved = capture::write_new_snip_file(&dir, "Snip", b"png2").unwrap();
        let mode_s = fs::metadata(&saved).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_s, 0o600);
        assert_ne!(saved, max_sentinel);

        // 4. Lockwatch poll + 120s overlay timeout helpers
        let base = Instant::now();
        assert!(lock_poll_due(None, base, LOCK_POLL_INTERVAL));
        assert!(!lock_poll_due(Some(base), base + Duration::from_millis(199), LOCK_POLL_INTERVAL));
        assert!(lock_poll_due(Some(base), base + Duration::from_millis(200), LOCK_POLL_INTERVAL));
        assert!(!overlay_timed_out(Some(base), base + Duration::from_secs(119), OVERLAY_TIMEOUT));
        assert!(overlay_timed_out(Some(base), base + Duration::from_secs(120), OVERLAY_TIMEOUT));

        // 5. Invalid OCR lang flag rejected
        assert_eq!(capture::resolve_ocr_langs("-badflag"), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_finish_overlay_release_rejects_tiny_1x1_captures() {
        let mut fmt = 0u8;
        // 1x1 degenerate drag back to start must ResetClick, never emit a 1x1 PNG
        assert_eq!(
            finish_overlay_release(
                DragButton::Left,
                OverlayMode::Region,
                true,
                (500, 500),
                (500, 500),
                None,
                3840,
                2160,
                8,
                &None,
                &mut fmt,
            ),
            ReleaseAction::ResetClick
        );
        // 1-pixel-tall horizontal sliver must also ResetClick
        assert_eq!(
            finish_overlay_release(
                DragButton::Left,
                OverlayMode::Region,
                true,
                (500, 500),
                (700, 500),
                None,
                3840,
                2160,
                8,
                &None,
                &mut fmt,
            ),
            ReleaseAction::ResetClick
        );
        // Tiny 1x1 window hover must not capture
        assert_eq!(
            finish_overlay_release(
                DragButton::Left,
                OverlayMode::Window,
                false,
                (10, 10),
                (10, 10),
                Some(PxRect::new(10, 10, 1, 1)),
                3840,
                2160,
                8,
                &None,
                &mut fmt,
            ),
            ReleaseAction::ResetClick
        );
        // Valid 200x100 region succeeds cleanly
        assert_eq!(
            finish_overlay_release(
                DragButton::Left,
                OverlayMode::Region,
                true,
                (100, 100),
                (299, 199),
                None,
                3840,
                2160,
                8,
                &None,
                &mut fmt,
            ),
            ReleaseAction::Capture {
                rect: Some(PxRect::new(100, 100, 200, 100)),
                edit: false,
                ocr: false,
            }
        );
    }

    #[test]
    fn test_quick_save_cli_and_screenshot_filename_generation() {
        assert_eq!(parse_cli_action(&["--quick-save".into()]), CliAction::QuickSave);
        assert_eq!(parse_quick_save_args(&["--quick-save".into()]), Ok(false));
        assert_eq!(
            parse_quick_save_args(&["--quick-save".into(), "--standalone".into()]),
            Ok(true)
        );
        assert!(parse_quick_save_args(&["--quick-save".into(), "--bogus".into()]).is_err());

        let dir = env::temp_dir()
            .join(format!("nfua-snip-quicksave-{}", std::process::id()))
            .join("nested");
        let _ = fs::remove_dir_all(dir.parent().unwrap());

        let p1 = capture::write_new_snip_file(&dir, capture::QUICK_SAVE_PREFIX, b"png1").unwrap();
        let p2 = capture::write_new_snip_file(&dir, capture::QUICK_SAVE_PREFIX, b"png2").unwrap();
        let n1 = p1.file_name().unwrap().to_str().unwrap();
        let n2 = p2.file_name().unwrap().to_str().unwrap();
        assert!(n1.starts_with("Screenshot_") && n1.ends_with("_1.png"), "got {n1}");
        assert!(n2.starts_with("Screenshot_") && n2.ends_with("_2.png"), "got {n2}");
        assert_eq!(quick_save_toast_message(&p1), format!("Screenshot saved: {n1}"));

        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn test_marker_file_never_blocks_never_follows_links() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let dir = env::temp_dir().join(format!("nfua-snip-marker-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let is_marker = |p: &Path| {
            fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file())
                && fs::read(p).is_ok_and(|b| b == b"1")
        };

        // New file: created private.
        let plain = dir.join("plain");
        write_marker_file(&plain).unwrap();
        assert!(is_marker(&plain));
        assert_eq!(fs::metadata(&plain).unwrap().permissions().mode() & 0o777, 0o600);
        // Existing own file: rewritten in place.
        fs::write(&plain, b"old contents").unwrap();
        write_marker_file(&plain).unwrap();
        assert!(is_marker(&plain));

        // FIFO without a reader: must return at once (a blocking open would hang here).
        let fifo = dir.join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let t0 = Instant::now();
        write_marker_file(&fifo).unwrap();
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert!(is_marker(&fifo), "FIFO replaced by a regular marker");
        assert!(!fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());

        // Symlink: the target stays untouched, the link becomes the marker.
        let victim = dir.join("victim");
        fs::write(&victim, b"keep").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        write_marker_file(&link).unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        assert!(is_marker(&link));

        // A directory is refused, and no temp file is left behind.
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        assert!(write_marker_file(&sub).is_err());
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

        assert_eq!(ready_marker_path(None), None);
        assert_eq!(ready_marker_path(Some("-")), None);
        assert_eq!(ready_marker_path(Some("")), None);
        assert_eq!(ready_marker_path(Some("/x/y")), Some(PathBuf::from("/x/y")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_client_falls_back_only_when_the_daemon_is_absent() {
        let probe_gone = || AskResult::NoServer;
        let probe_alive = || AskResult::Reply("PONG".into());
        let probe_hung = || AskResult::NoReply;
        assert_eq!(
            classify_daemon_answer(AskResult::Reply("ok".into()), probe_alive),
            DaemonAnswer::Reply("ok".into())
        );
        assert_eq!(classify_daemon_answer(AskResult::NoServer, probe_alive), DaemonAnswer::Absent);
        // Timed out but still there: the request may still open an overlay.
        assert_eq!(classify_daemon_answer(AskResult::NoReply, probe_alive), DaemonAnswer::Pending);
        assert_eq!(classify_daemon_answer(AskResult::NoReply, probe_hung), DaemonAnswer::Pending);
        // Took the request and died: X dropped its grabs, standalone is safe.
        assert_eq!(classify_daemon_answer(AskResult::NoReply, probe_gone), DaemonAnswer::Absent);
        assert_eq!(daemon_reply_error("ERR busy"), "busy: answer the open snip prompt first");
        assert_eq!(daemon_reply_error("ERR locked"), "locked");
    }

    #[test]
    fn test_prompt_socket_answers_status_and_refuses_captures() {
        let keys = key_table();
        let mut status = Map::new();
        status.insert("prompt_open".into(), json!(true));
        status.insert("editor_open".into(), json!(true));
        let stats = r#"{"overlay_open":false}"#;
        let mut out = PromptOutcome::default();

        let st: Value =
            serde_json::from_str(&prompt_ipc_reply("STATUS", &keys, &status, stats, &mut out)).unwrap();
        assert_eq!(st["prompt_open"], json!(true));
        assert_eq!(st["running"], json!(true));
        assert_eq!(prompt_ipc_reply("PING", &keys, &status, stats, &mut out), "PONG");
        assert_eq!(prompt_ipc_reply("stats trim", &keys, &status, stats, &mut out), stats);
        for verb in CAPTURE_VERBS {
            assert_eq!(
                prompt_ipc_reply(&format!("{verb} cli -"), &keys, &status, stats, &mut out),
                "ERR busy",
                "{verb}"
            );
        }
        assert_eq!(prompt_ipc_reply("bogus", &keys, &status, stats, &mut out), "ERR unknown command");
        assert!(!out.quit && !out.settings_changed);
        assert_eq!(prompt_ipc_reply("QUIT", &keys, &status, stats, &mut out), "OK");
        assert!(out.quit);
    }

    #[test]
    fn test_grab_deadline_bounds_the_poll_timeout() {
        let now = Instant::now();
        let grab_deadline = Some(now + Duration::from_millis(40));
        // Even with no tick and later deadlines, the wait never outlives the grab.
        assert_eq!(
            poll_timeout_ms(now, None, &[Some(now + OVERLAY_TIMEOUT), grab_deadline]),
            40
        );
        assert_eq!(poll_timeout_ms(now, Some(6), &[grab_deadline]), 6);
    }
}
