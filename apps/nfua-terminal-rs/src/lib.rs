//! `nfua-terminal-rs`: 1:1 Pure-Rust X11 MIT-SHM Terminal Emulator for NFUA OS.
//!
//! Features:
//! - Zero GTK / zero VTE: pure `libc::openpty` + full VT100/ANSI/xterm-256color/TrueColor grid.
//! - Zero-flicker uncomposited 160 Hz X11 (`BackPixmap::NONE`, `NorthWest` gravity, `ShmSurface`
//!   sync barrier, drain-before-poll, cell-change-gated `MotionNotify` coalescing).
//! - Exact 1:1 NFUA Dark & Crisp White/Light themes + 1-click White/Dark toggle on the tab bar.
//! - Easy Mode (Notepad-style editing: smart `Ctrl+C`/`Ctrl+V`/`Ctrl+A`/`Ctrl+Z`, `Shift+Arrows`
//!   selection, `Ctrl+Backspace`/`Ctrl+Delete`, click-on-prompt cursor positioning) + 1-click
//!   `Mode: Easy` / `Mode: Standard` toggle.
//! - Real X11 `CLIPBOARD` & `PRIMARY` protocol + respects `EnablePrimaryPaste` setting.
//! - Silky drag-select, double-click word select, triple-click line select, draggable scrollbar,
//!   multi-tab bar, split panes, inline `Ctrl+F` search, Cheat Sheet overlay, right-click & app
//!   `context_menu`, US+Ukrainian (`є і ї ґ`) input, and R26 local ghost-text autocomplete.

mod clipboard;
mod cursor;
mod geometry;
mod pty;
mod suggest;
mod ui;
mod vt;

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clipboard::{read_enable_primary_paste, X11Clipboard};
use nfua_common_rs::xkb::{self, keysym_to_char, CoreKeymap};
use cursor::{CursorKind, CursorManager};
use geometry::{
    clamp_to_workarea, load_saved_geometry, parse_cli_geometry, query_window_geometry,
    resolve_cli_geometry, set_initial_maximized, set_wm_normal_hints, windows_path, CliGeometry,
    GeomAtoms, GeometryTracker, MIN_WIN_H, MIN_WIN_W,
};
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::{self, LineServer};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE,
    XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::theme::{self, ThemeCache, ThemeMode};
use nfua_common_rs::x11::{self, Rect};
use nfua_common_rs::xdnd::XdndTarget;
use pty::PtyPane;
use serde_json::{json, Map, Value};
use suggest::{
    has_control_chars, inspect_paste, shell_quote_path, strip_trailing_newlines, LocalSuggester,
    SuggestionPopup,
};
use ui::{
    calc_pane_cols_rows, layout_tab_panes, pane_grid_origin, render_terminal, top_chrome_height_px,
    CloseTarget, CursorShape, HitRect, NavDir, PrefsView, RenderState, SplitDir, Tab, TermModal,
    UiPalette, PT_TO_PX,
};
use vt::{encode_mouse_event, MouseMode, SearchMatch, UrlSpan};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, BackPixmap, ClientMessageData, ClientMessageEvent, ConfigureWindowAux, ConnectionExt,
    CreateGCAux, CreateWindowAux, EventMask, Gravity, KeyButMask, Mapping, PropMode, StackMode, WindowClass,
    CLIENT_MESSAGE_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const DEFAULT_WIN_W: i32 = 920;
const DEFAULT_WIN_H: i32 = 580;
const WHEEL_BURST_MS: u64 = 45;
/// Scrollback lines moved per wheel event (the 3x wheel driver sends 3 events per notch).
const SCROLLBACK_LINES_PER_EVENT: usize = 1;

const XK_BACKSPACE: u32 = 0xff08;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_INSERT: u32 = 0xff63;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_KP_ADD: u32 = 0xffab;
const XK_KP_SUBTRACT: u32 = 0xffad;
const XK_KP_0: u32 = 0xffb0;
const XK_F1: u32 = 0xffbe;
const XK_F11: u32 = 0xffc8;
const XK_F12: u32 = 0xffc9;
const XK_CONTROL_L: u32 = 0xffe3;
const XK_CONTROL_R: u32 = 0xffe4;

static STOP: AtomicBool = AtomicBool::new(false);
/// Write end of the signal self-pipe (-1 until `install_signals`): the handler pokes it so a
/// SIGTERM landing between the `STOP` check and `poll(2)` still wakes the loop at once.
static SIG_PIPE_W: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
static SIG_PIPE_R: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    let fd = SIG_PIPE_W.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: async-signal-safe write of one byte to our own non-blocking pipe.
        unsafe {
            libc::write(fd, b"x".as_ptr().cast(), 1);
        }
    }
}

const BLINK_PERIOD: Duration = Duration::from_millis(530);
/// The caret stops blinking (stays solid) this long after the last key press.
const BLINK_IDLE_STOP: Duration = Duration::from_secs(15);
const THEME_FALLBACK_POLL: Duration = Duration::from_secs(2);
const REAP_RETRY: Duration = Duration::from_millis(200);

fn blink_active(enabled: bool, focused: bool, since_input: Duration) -> bool {
    enabled && focused && since_input < BLINK_IDLE_STOP
}

/// `poll(2)` timeout for the next deadline: -1 (block) when none, else ms rounded up, >= 0.
fn poll_timeout_ms(now: Instant, next: Option<Instant>) -> libc::c_int {
    match next {
        None => -1,
        Some(d) => {
            let left = d.saturating_duration_since(now);
            let ms = left.as_micros().div_ceil(1000);
            ms.min(60_000) as libc::c_int
        }
    }
}

fn install_signals() {
    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-int buffer; flags make both ends non-blocking + CLOEXEC.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } == 0 {
        SIG_PIPE_R.store(fds[0], Ordering::SeqCst);
        SIG_PIPE_W.store(fds[1], Ordering::SeqCst);
    }
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_sig as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_sig as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGHUP,
            on_sig as *const () as usize as libc::sighandler_t,
        );
    }
}

fn settings_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_TERMINAL_CONFIG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("terminal")
        .join("settings.json")
}

fn build_key_table() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "mode",
        KeySpec::word(
            "easy",
            &["standard", "easy"],
            "input mode: easy (smart Ctrl+C/V default) or standard (classic Linux)",
        ),
    );
    keys.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            "colour theme: follow shell, dark, or light",
        ),
    );
    keys.insert(
        "font_family",
        KeySpec::text(
            "default",
            128,
            false,
            "monospace font family, or 'default' for system mono role",
        ),
    );
    keys.insert(
        "font_size",
        KeySpec::int(11, 6, 48, "terminal font size in points"),
    );
    keys.insert(
        "scrollback_lines",
        KeySpec::int(10000, 100, 200000, "scrollback history lines"),
    );
    keys.insert(
        "helper_bar",
        KeySpec::bool(false, "show the optional beginner helper toolbar when in Easy mode"),
    );
    keys.insert(
        "suggestions",
        KeySpec::bool(
            true,
            "show local IDE-style command suggestions and inline ghost-text completion",
        ),
    );
    keys.insert(
        "easy_right_click_paste",
        KeySpec::bool(true, "in Easy mode, right-click pastes when nothing is selected"),
    );
    keys.insert(
        "safe_paste_warn",
        KeySpec::bool(
            true,
            "in Easy mode, confirm multi-line or risky commands before pasting",
        ),
    );
    keys.insert(
        "cursor_shape",
        KeySpec::word(
            "block",
            &["block", "ibeam", "underline"],
            "terminal cursor shape",
        ),
    );
    keys.insert("cursor_blink", KeySpec::bool(true, "blink terminal cursor"));
    keys.insert("audible_bell", KeySpec::bool(false, "play bell sound on BEL"));
    keys.insert(
        "confirm_close_running",
        KeySpec::bool(
            true,
            "warn before closing a tab with an active foreground command",
        ),
    );
    keys.insert(
        "osc52_write",
        KeySpec::bool(
            true,
            "allow OSC 52 clipboard writes from the active pane of a focused window",
        ),
    );
    keys
}

#[derive(Debug, Clone)]
struct TermConfig {
    mode: String,
    theme: String,
    font_family: String,
    font_size: i32,
    scrollback_lines: usize,
    helper_bar: bool,
    suggestions: bool,
    easy_right_click_paste: bool,
    safe_paste_warn: bool,
    cursor_shape: CursorShape,
    cursor_blink: bool,
    audible_bell: bool,
    confirm_close_running: bool,
    osc52_write: bool,
}

impl TermConfig {
    fn load(path: &Path) -> Self {
        let map = config::read(path);
        let get_str = |k: &str, def: &str| {
            map.get(k)
                .and_then(Value::as_str)
                .unwrap_or(def)
                .to_string()
        };
        let get_bool = |k: &str, def: bool| map.get(k).and_then(Value::as_bool).unwrap_or(def);
        let get_i64 = |k: &str, def: i64| map.get(k).and_then(Value::as_i64).unwrap_or(def);

        let mode = match get_str("mode", "easy").as_str() {
            "standard" => "standard".into(),
            _ => "easy".into(),
        };
        let theme_s = match get_str("theme", "follow").as_str() {
            "dark" => "dark".into(),
            "light" => "light".into(),
            _ => "follow".into(),
        };
        Self {
            mode,
            theme: theme_s,
            font_family: get_str("font_family", "default"),
            font_size: get_i64("font_size", 11).clamp(6, 48) as i32,
            scrollback_lines: get_i64("scrollback_lines", 10000).clamp(100, 200000) as usize,
            helper_bar: get_bool("helper_bar", false),
            suggestions: get_bool("suggestions", true),
            easy_right_click_paste: get_bool("easy_right_click_paste", true),
            safe_paste_warn: get_bool("safe_paste_warn", true),
            cursor_shape: CursorShape::from_str(&get_str("cursor_shape", "block")),
            cursor_blink: get_bool("cursor_blink", true),
            audible_bell: get_bool("audible_bell", false),
            confirm_close_running: get_bool("confirm_close_running", true),
            osc52_write: get_bool("osc52_write", true),
        }
    }

    fn is_easy(&self) -> bool {
        self.mode == "easy"
    }

    fn prefs_view(&self) -> PrefsView {
        PrefsView {
            font_size: self.font_size as f32,
            scrollback_lines: self.scrollback_lines,
            cursor_shape: self.cursor_shape.as_str(),
            easy_mode: self.is_easy(),
            audible_bell: self.audible_bell,
            safe_paste_warn: self.safe_paste_warn,
            confirm_close_running: self.confirm_close_running,
            suggestions: self.suggestions,
        }
    }

    fn effective_dark(&self, shell_snap: &theme::ThemeSnapshot) -> bool {
        match self.theme.as_str() {
            "dark" => true,
            "light" => false,
            _ => shell_snap.apps_mode != ThemeMode::Light,
        }
    }

    fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("mode".into(), json!(self.mode));
        m.insert("theme".into(), json!(self.theme));
        m.insert("font_family".into(), json!(self.font_family));
        m.insert("font_size".into(), json!(self.font_size));
        m.insert("scrollback_lines".into(), json!(self.scrollback_lines));
        m.insert("helper_bar".into(), json!(self.helper_bar));
        m.insert("suggestions".into(), json!(self.suggestions));
        m.insert(
            "easy_right_click_paste".into(),
            json!(self.easy_right_click_paste),
        );
        m.insert("safe_paste_warn".into(), json!(self.safe_paste_warn));
        m.insert("cursor_shape".into(), json!(self.cursor_shape.as_str()));
        m.insert("cursor_blink".into(), json!(self.cursor_blink));
        m.insert("audible_bell".into(), json!(self.audible_bell));
        m.insert(
            "confirm_close_running".into(),
            json!(self.confirm_close_running),
        );
        m.insert("osc52_write".into(), json!(self.osc52_write));
        m
    }

    fn apply_key(&mut self, key: &str, val: &Value) -> Result<(), String> {
        match key {
            "mode" => {
                if let Some(s) = val.as_str() {
                    self.mode = s.to_string();
                }
            }
            "theme" => {
                if let Some(s) = val.as_str() {
                    self.theme = s.to_string();
                }
            }
            "font_family" => {
                if let Some(s) = val.as_str() {
                    self.font_family = s.to_string();
                }
            }
            "font_size" => {
                if let Some(n) = val.as_i64() {
                    self.font_size = n.clamp(6, 48) as i32;
                }
            }
            "scrollback_lines" => {
                if let Some(n) = val.as_i64() {
                    self.scrollback_lines = n.clamp(100, 200000) as usize;
                }
            }
            "helper_bar" => {
                if let Some(b) = val.as_bool() {
                    self.helper_bar = b;
                }
            }
            "suggestions" => {
                if let Some(b) = val.as_bool() {
                    self.suggestions = b;
                }
            }
            "easy_right_click_paste" => {
                if let Some(b) = val.as_bool() {
                    self.easy_right_click_paste = b;
                }
            }
            "safe_paste_warn" => {
                if let Some(b) = val.as_bool() {
                    self.safe_paste_warn = b;
                }
            }
            "cursor_shape" => {
                if let Some(s) = val.as_str() {
                    self.cursor_shape = CursorShape::from_str(s);
                }
            }
            "cursor_blink" => {
                if let Some(b) = val.as_bool() {
                    self.cursor_blink = b;
                }
            }
            "audible_bell" => {
                if let Some(b) = val.as_bool() {
                    self.audible_bell = b;
                }
            }
            "confirm_close_running" => {
                if let Some(b) = val.as_bool() {
                    self.confirm_close_running = b;
                }
            }
            "osc52_write" => {
                if let Some(b) = val.as_bool() {
                    self.osc52_write = b;
                }
            }
            _ => return Err(format!("unknown key {key:?}")),
        }
        Ok(())
    }

    fn persist_changes(&self, path: &Path, changes: Map<String, Value>) {
        if changes.is_empty() {
            return;
        }
        let _ = config::merge_write(path, &changes, &[], true);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragMode {
    None,
    SelectChar {
        pane_id: u64,
        anchor: (usize, usize),
        moved: bool,
    },
    SelectWord {
        pane_id: u64,
        anchor_row: usize,
        anchor_word: (usize, usize),
    },
    SelectLine {
        pane_id: u64,
        anchor_row: usize,
    },
    Scrollbar {
        pane_id: u64,
    },
    PtyMouse {
        pane_id: u64,
        button: u8,
        last_cell: (usize, usize),
    },
}

/// Coalesces 3-event scroll-multiplier wheel bursts within `WHEEL_BURST_MS` so one physical wheel
/// notch produces 1 discrete step (1 font-zoom step, or 1 report to a mouse-aware PTY program).
/// Scrollback is NOT coalesced: it moves `SCROLLBACK_LINES_PER_EVENT` for every event.
#[derive(Default)]
struct WheelBurstCoalescer {
    last_time: Option<Instant>,
    last_dir: u8,
    skipped_in_burst: u8,
}

impl WheelBurstCoalescer {
    fn accept(&mut self, dir: u8) -> bool {
        let now = Instant::now();
        if self.last_dir == dir
            && self
                .last_time
                .is_some_and(|t| now.duration_since(t) < Duration::from_millis(WHEEL_BURST_MS))
            && self.skipped_in_burst < 2
        {
            self.skipped_in_burst += 1;
            return false;
        }
        self.last_dir = dir;
        self.last_time = Some(now);
        self.skipped_in_burst = 0;
        true
    }
}

fn open_url_detached(url: &str) {
    if !(url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:")) {
        return;
    }
    if let Ok(log_path) = env::var("NFUA_TERMINAL_OPEN_LOG") {
        if !log_path.is_empty() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
                let _ = writeln!(f, "{url}");
            }
            return;
        }
    }
    if let Ok(mut child) = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

fn spawn_new_window(cwd: &Path) {
    if let Ok(log_path) = env::var("NFUA_TERMINAL_SPAWN_LOG") {
        if !log_path.is_empty() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
                let _ = writeln!(f, "{}", cwd.display());
            }
            return;
        }
    }
    let _ = paths::spawn_reaped(
        paths::self_command("nfua-terminal")
            .arg("--standalone")
            .arg("--cwd")
            .arg(cwd)
            .env_remove("NFUA_TERMINAL_SERVER")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
}

fn send_fullscreen_toggle(
    conn: &RustConnection,
    root: u32,
    win: u32,
    net_wm_state: u32,
    net_wm_state_fullscreen: u32,
) {
    if net_wm_state == 0 || net_wm_state_fullscreen == 0 {
        return;
    }
    let ev = ClientMessageEvent {
        response_type: CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: win,
        type_: net_wm_state,
        // 2 = _NET_WM_STATE_TOGGLE, source indication 1 = normal application
        data: ClientMessageData::from([2u32, net_wm_state_fullscreen, 0, 1, 0]),
    };
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ev,
    );
    let _ = conn.flush();
}

/// Encode a key event into VT100/xterm PTY bytes (with full xterm modifier encoding,
/// DECCKM `app_cursor_keys`, Alt-ESC prefix, and UTF-8/Ukrainian keysym support).
fn encode_pty_key(
    g0: u32,
    ks: u32,
    app_ck: bool,
    shift: bool,
    alt: bool,
    ctrl: bool,
) -> Option<Vec<u8>> {
    let mod_param: u8 =
        1 + (if shift { 1 } else { 0 }) + (if alt { 2 } else { 0 }) + (if ctrl { 4 } else { 0 });
    let modified_csi = |suffix: char| -> Vec<u8> {
        format!("\x1b[1;{mod_param}{suffix}").into_bytes()
    };
    let modified_tilde = |code: u8| -> Vec<u8> {
        if mod_param > 1 {
            format!("\x1b[{code};{mod_param}~").into_bytes()
        } else {
            format!("\x1b[{code}~").into_bytes()
        }
    };

    match g0 {
        XK_RETURN | XK_KP_ENTER => Some(if alt { b"\x1b\r".to_vec() } else { b"\r".to_vec() }),
        XK_BACKSPACE => {
            if alt {
                Some(b"\x1b\x7f".to_vec())
            } else {
                Some(vec![0x7f])
            }
        }
        XK_TAB => {
            if shift {
                Some(b"\x1b[Z".to_vec())
            } else {
                Some(b"\t".to_vec())
            }
        }
        XK_ESCAPE => Some(vec![0x1b]),
        XK_UP => Some(if mod_param > 1 {
            modified_csi('A')
        } else if app_ck {
            b"\x1bOA".to_vec()
        } else {
            b"\x1b[A".to_vec()
        }),
        XK_DOWN => Some(if mod_param > 1 {
            modified_csi('B')
        } else if app_ck {
            b"\x1bOB".to_vec()
        } else {
            b"\x1b[B".to_vec()
        }),
        XK_RIGHT => Some(if mod_param > 1 {
            modified_csi('C')
        } else if app_ck {
            b"\x1bOC".to_vec()
        } else {
            b"\x1b[C".to_vec()
        }),
        XK_LEFT => Some(if mod_param > 1 {
            modified_csi('D')
        } else if app_ck {
            b"\x1bOD".to_vec()
        } else {
            b"\x1b[D".to_vec()
        }),
        XK_HOME => Some(if mod_param > 1 {
            modified_csi('H')
        } else if app_ck {
            b"\x1bOH".to_vec()
        } else {
            b"\x1b[H".to_vec()
        }),
        XK_END => Some(if mod_param > 1 {
            modified_csi('F')
        } else if app_ck {
            b"\x1bOF".to_vec()
        } else {
            b"\x1b[F".to_vec()
        }),
        XK_INSERT => Some(modified_tilde(2)),
        XK_DELETE => Some(modified_tilde(3)),
        XK_PAGE_UP => Some(modified_tilde(5)),
        XK_PAGE_DOWN => Some(modified_tilde(6)),
        k if (XK_F1..=XK_F12).contains(&k) => {
            let idx = k - XK_F1;
            let seq = match idx {
                0 => {
                    if mod_param > 1 {
                        modified_csi('P')
                    } else {
                        b"\x1bOP".to_vec()
                    }
                }
                1 => {
                    if mod_param > 1 {
                        modified_csi('Q')
                    } else {
                        b"\x1bOQ".to_vec()
                    }
                }
                2 => {
                    if mod_param > 1 {
                        modified_csi('R')
                    } else {
                        b"\x1bOR".to_vec()
                    }
                }
                3 => {
                    if mod_param > 1 {
                        modified_csi('S')
                    } else {
                        b"\x1bOS".to_vec()
                    }
                }
                4 => modified_tilde(15),
                5 => modified_tilde(17),
                6 => modified_tilde(18),
                7 => modified_tilde(19),
                8 => modified_tilde(20),
                9 => modified_tilde(21),
                10 => modified_tilde(23),
                _ => modified_tilde(24),
            };
            Some(seq)
        }
        _ if ctrl && (b'a' as u32..=b'z' as u32).contains(&g0) => {
            let b = (g0 - b'a' as u32 + 1) as u8;
            Some(if alt { vec![0x1b, b] } else { vec![b] })
        }
        _ if ctrl && g0 == b' ' as u32 => Some(vec![0x00]),
        _ if ctrl && g0 == b'[' as u32 => Some(vec![0x1b]),
        _ if ctrl && g0 == b'\\' as u32 => Some(vec![0x1c]),
        _ if ctrl && g0 == b']' as u32 => Some(vec![0x1d]),
        _ if ctrl && g0 == b'6' as u32 => Some(vec![0x1e]),
        _ if ctrl && g0 == b'-' as u32 => Some(vec![0x1f]),
        _ => keysym_to_char(ks).map(|ch| {
            let mut out = Vec::with_capacity(5);
            if alt {
                out.push(0x1b);
            }
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            out
        }),
    }
}

struct LaunchOpts {
    cwd: Option<PathBuf>,
    exec_cmd: Option<Vec<String>>,
    mode_override: Option<String>,
    title_override: Option<String>,
    geometry: Option<CliGeometry>,
    standalone: bool,
    shot: Option<PathBuf>,
    shot_selection: bool,
}

fn parse_launch_opts(args: &[String]) -> Result<LaunchOpts, String> {
    let mut cwd = None;
    let mut exec_cmd = None;
    let mut mode_override = None;
    let mut title_override = None;
    let mut geometry = None;
    let mut standalone = false;
    let mut shot = None;
    let mut shot_selection = false;
    let mut i = 0;

    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--cwd" | "--working-directory" => {
                let Some(val) = args.get(i + 1) else {
                    return Err(format!("{a} needs a directory path"));
                };
                cwd = Some(PathBuf::from(val));
                i += 2;
            }
            "-T" | "-title" | "--title" => {
                let Some(val) = args.get(i + 1) else {
                    return Err(format!("{a} needs a title"));
                };
                title_override = Some(val.clone());
                i += 2;
            }
            "--mode" => {
                let Some(val) = args.get(i + 1) else {
                    return Err("--mode must be 'standard' or 'easy'".into());
                };
                if val != "standard" && val != "easy" {
                    return Err("--mode must be 'standard' or 'easy'".into());
                }
                mode_override = Some(val.clone());
                i += 2;
            }
            "--geometry" => {
                let Some(val) = args.get(i + 1) else {
                    return Err("--geometry needs a WxH+X+Y specification".into());
                };
                geometry = Some(parse_cli_geometry(val)?);
                i += 2;
            }
            "--standalone" | "--new-window" | "--tab" => {
                if a == "--standalone" {
                    standalone = true;
                }
                i += 1;
            }
            "--shot" => {
                let Some(val) = args.get(i + 1) else {
                    return Err("--shot needs a file path".into());
                };
                shot = Some(PathBuf::from(val));
                i += 2;
            }
            "--shot-selection" => {
                shot_selection = true;
                i += 1;
            }
            "-e" | "-x" | "--" => {
                let rest = &args[i + 1..];
                if rest.is_empty() {
                    return Err(format!("{a} needs a command"));
                }
                exec_cmd = Some(rest.to_vec());
                break;
            }
            _ => {
                if let Some(val) = a
                    .strip_prefix("--cwd=")
                    .or_else(|| a.strip_prefix("--working-directory="))
                {
                    cwd = Some(PathBuf::from(val));
                    i += 1;
                } else if let Some(val) = a.strip_prefix("--title=") {
                    title_override = Some(val.to_string());
                    i += 1;
                } else if let Some(val) = a.strip_prefix("--mode=") {
                    if val != "standard" && val != "easy" {
                        return Err("--mode must be 'standard' or 'easy'".into());
                    }
                    mode_override = Some(val.to_string());
                    i += 1;
                } else if let Some(val) = a.strip_prefix("--geometry=") {
                    geometry = Some(parse_cli_geometry(val)?);
                    i += 1;
                } else {
                    return Err(format!("unknown argument {a} (see --help)"));
                }
            }
        }
    }

    Ok(LaunchOpts {
        cwd,
        exec_cmd,
        mode_override,
        title_override,
        geometry,
        standalone,
        shot,
        shot_selection,
    })
}

fn save_surface_png(surf: &ShmSurface, path: &Path) -> Result<(), String> {
    let w = surf.width();
    let h = surf.height();
    if w == 0 || h == 0 {
        return Err("empty surface".into());
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let src = surf.pixels();
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    for (s, d) in src.as_chunks::<4>().0.iter().zip(rgba.as_chunks_mut::<4>().0.iter_mut()) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
    }
    writer.write_image_data(&rgba).map_err(|e| e.to_string())
}

fn bench_seq_100k() -> i32 {
    let cmd = vec!["/bin/sh".into(), "-c".into(), "seq 1 100000".into()];
    let t0 = Instant::now();
    let mut pane = match PtyPane::spawn(1, 100, 32, true, 10000, None, Some(&cmd)) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("bench_seq spawn failed: {e}");
            return 1;
        }
    };
    while pane.alive {
        let mut pfd = libc::pollfd {
            fd: pane.master_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut pfd, 1, 50);
        }
        pane.read_available();
    }
    let ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
    let last_line = pane
        .grid
        .cells
        .chunks(pane.grid.cols.max(1))
        .rev()
        .map(|row| vt::cells_text(row).trim().to_string())
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    println!(
        "{}",
        json!({
            "seq_100k_ms": ms,
            "scrollback_lines": pane.grid.scrollback.len(),
            "last_line": last_line,
        })
    );
    0
}

fn measure_mono_metrics(text: &mut TextEngine, eff_pt: i32, scale: f32) -> (f32, i32, i32, i32) {
    let mono_px = (eff_pt as f32) * PT_TO_PX;
    let cell_w = ((text.measure_width("MMMMMMMMMM", mono_px, scale, FontRole::Mono) + 5) / 10).max(6);
    let (ascent, _, lh) = text.line_metrics(mono_px, scale, FontRole::Mono);
    let cell_h = (lh + ((1.0 * scale).round() as i32)).max(12);
    (mono_px, cell_w, cell_h, ascent)
}

fn point_to_cell(
    pane: &PtyPane,
    mx: i32,
    my: i32,
    cell_w: i32,
    cell_h: i32,
    scale: f32,
) -> (usize, usize) {
    let (gx, gy, _, _) = pane_grid_origin(pane.rect, scale);
    let c = ((mx - gx).max(0) / cell_w.max(1)).min(pane.grid.cols.saturating_sub(1) as i32) as usize;
    let r = ((my - gy).max(0) / cell_h.max(1)).min(pane.grid.rows.saturating_sub(1) as i32) as usize;
    (r, c)
}

fn scrollbar_y_to_offset(pane: &PtyPane, my: i32, scale: f32) -> usize {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let (_, py, _, ph) = pane.rect;
    let top_bar_h = s(ui::PANE_TOP_ACCENT_H).max(2);
    let sb_y = py + top_bar_h;
    let sb_h = (ph - top_bar_h).max(1);
    let sb_max = pane.grid.scrollback.len();
    if sb_max == 0 {
        return 0;
    }
    let frac = ((my - sb_y) as f32 / sb_h as f32).clamp(0.0, 1.0);
    (((1.0 - frac) * (sb_max as f32)).round() as usize).min(sb_max)
}

fn set_window_title(conn: &RustConnection, win: u32, title: &str) {
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    );
    if let Ok(Ok(net_wm_name)) = conn.intern_atom(false, b"_NET_WM_NAME").map(|c| c.reply()) {
        if let Ok(Ok(utf8)) = conn.intern_atom(false, b"UTF8_STRING").map(|c| c.reply()) {
            let _ = conn.change_property8(
                PropMode::REPLACE,
                win,
                net_wm_name.atom,
                utf8.atom,
                title.as_bytes(),
            );
        }
    }
}

fn run_terminal(opts: LaunchOpts) -> i32 {
    let t_start = Instant::now();
    let mut last_locale = i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    install_signals();

    let cfg_path = settings_path();
    let key_table = build_key_table();
    let mut cfg = TermConfig::load(&cfg_path);
    if let Some(ref m) = opts.mode_override {
        cfg.mode = m.clone();
    }

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-terminal-rs: X11 failed: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mut pkeys = PhysicalKeys::from_connection(&conn);
    // XKB-aware text input: without `XkbUseExtension` the server strips the active layout
    // group from core key states, so a switched-to Ukrainian layout typed Latin letters.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut keymap = CoreKeymap::from_connection(&conn);
    let mut level3_mask = xkb::level3_mask(&conn, &keymap);
    let mut clip = X11Clipboard::new(&conn);
    let enable_primary_paste = read_enable_primary_paste(Some(&conn), screen_num);

    let mut theme_cache = ThemeCache::new();
    let mut dark = cfg.effective_dark(theme_cache.snapshot());
    let mut pal = UiPalette::build(dark, &theme_cache.snapshot().accent);

    let mut text = TextEngine::new(None).expect("TextEngine");
    text.set_mode(TextMode::from(theme_cache.snapshot().font_smoothing));
    let mut icons = IconLoader::new();

    let mut font_zoom: i32 = 0;
    let eff_font_pt = |c: &TermConfig, z: i32| (c.font_size + z).clamp(6, 48);
    let (mut mono_px, mut cell_w, mut cell_h, mut ascent) =
        measure_mono_metrics(&mut text, eff_font_pt(&cfg, font_zoom), scale);

    let screen_rect = Rect {
        x: 0,
        y: 0,
        width: i32::from(screen.width_in_pixels),
        height: i32::from(screen.height_in_pixels),
    };
    let workarea = x11::workarea(&conn, root, screen_rect);
    let geom_atoms = GeomAtoms::intern(&conn);
    let win_cfg_path = windows_path();
    let default_w = ((DEFAULT_WIN_W as f32) * scale).round() as i32;
    let default_h = ((DEFAULT_WIN_H as f32) * scale).round() as i32;

    let (init_x, init_y, mut cur_w, mut cur_h, has_explicit_pos, restored_maximized, restored_geom) =
        if let Some(cli_g) = opts.geometry {
            let (g, has_pos) = resolve_cli_geometry(cli_g, workarea, default_w, default_h);
            (g.x, g.y, g.w as u32, g.h as u32, has_pos, false, None)
        } else if opts.shot.is_none() {
            if let Some(saved) = load_saved_geometry(&win_cfg_path, scale) {
                let c = clamp_to_workarea(saved, workarea);
                (c.x, c.y, c.w as u32, c.h as u32, true, c.maximized, Some(c))
            } else {
                let c = clamp_to_workarea(
                    geometry::WindowGeom {
                        x: 120,
                        y: 90,
                        w: default_w,
                        h: default_h,
                        maximized: false,
                    },
                    workarea,
                );
                (c.x, c.y, c.w as u32, c.h as u32, false, false, None)
            }
        } else {
            (120, 90, default_w as u32, default_h as u32, false, false, None)
        };

    let win = conn.generate_id().unwrap();
    let gc = conn.generate_id().unwrap();
    // Zero-flicker uncomposited X11 window: BackPixmap::NONE + NorthWest gravity + no graphics_exposures!
    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .event_mask(
            EventMask::EXPOSURE
                | EventMask::STRUCTURE_NOTIFY
                | EventMask::PROPERTY_CHANGE
                | EventMask::KEY_PRESS
                | EventMask::KEY_RELEASE
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::LEAVE_WINDOW
                | EventMask::FOCUS_CHANGE,
        );
    let _ = conn.create_window(
        depth,
        win,
        root,
        init_x as i16,
        init_y as i16,
        cur_w as u16,
        cur_h as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &aux,
    );
    set_wm_normal_hints(&conn, win, init_x, init_y, cur_w, cur_h, has_explicit_pos);
    if has_explicit_pos {
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(init_x)
                .y(init_y)
                .width(cur_w)
                .height(cur_h),
        );
    }
    if restored_maximized {
        set_initial_maximized(&conn, win, &geom_atoms);
    }
    let mut geom_tracker = GeometryTracker::new(
        win_cfg_path,
        scale,
        opts.geometry.is_none() && opts.shot.is_none(),
        restored_geom,
        if has_explicit_pos && !restored_maximized {
            Some((init_x, init_y, cur_w, cur_h))
        } else {
            None
        },
    );
    let _ = conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0));
    set_window_title(
        &conn,
        win,
        opts.title_override
            .as_deref()
            .unwrap_or_else(|| i18n::tr("NFUA Terminal")),
    );
    nfua_common_rs::window_geom::set_wm_class(&conn, win, "nfua-terminal", "nfua-terminal");
    nfua_common_rs::window_icon::set_window_icon(&conn, win, "nfua-terminal");
    let wm_protocols = conn
        .intern_atom(false, b"WM_PROTOCOLS")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    let wm_delete = conn
        .intern_atom(false, b"WM_DELETE_WINDOW")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    if wm_protocols != 0 && wm_delete != 0 {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            wm_protocols,
            AtomEnum::ATOM,
            &[wm_delete],
        );
    }

    let net_wm_state_fullscreen = conn
        .intern_atom(false, b"_NET_WM_STATE_FULLSCREEN")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    let mut cursors = CursorManager::new(&conn, root, scale);

    // IPC LineServer (skip shared socket in --standalone unless $NFUA_TERMINAL_SERVER explicitly set)
    let mut server: Option<LineServer> = if opts.shot.is_some() {
        None
    } else if opts.standalone {
        env::var("NFUA_TERMINAL_SERVER")
            .ok()
            .filter(|s| !s.is_empty())
            .and_then(|_| {
                let sp = ipc::socket_path("nfua-terminal", false);
                LineServer::bind(&sp).ok().flatten()
            })
    } else {
        let sp = ipc::socket_path("nfua-terminal", false);
        LineServer::bind(&sp).ok().flatten()
    };

    let mut next_pane_id: u64 = 1;
    let mut alloc_pane_id = || {
        let id = next_pane_id;
        next_pane_id += 1;
        id
    };

    let top_h0 = top_chrome_height_px(cfg.is_easy(), cfg.helper_bar, false, scale);
    let content_rect0 = (0, top_h0, cur_w as i32, (cur_h as i32 - top_h0).max(32));
    let (cols0, rows0) = calc_pane_cols_rows(content_rect0, cell_w, cell_h, scale);

    let mut suggester = LocalSuggester::load();
    let first_pane = match PtyPane::spawn(
        alloc_pane_id(),
        cols0,
        rows0,
        dark,
        cfg.scrollback_lines,
        opts.cwd.as_deref(),
        opts.exec_cmd.as_deref(),
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("nfua-terminal-rs: {e}");
            return 1;
        }
    };
    let mut tabs = vec![Tab::new(first_pane)];
    layout_tab_panes(&mut tabs[0], content_rect0, cell_w, cell_h, scale);
    let mut active_tab: usize = 0;

    let mut search_open = false;
    let mut search_query = String::new();
    let mut search_case = false;
    let mut search_matches: Vec<SearchMatch> = Vec::new();
    let mut search_idx: usize = 0;
    let mut cheatsheet_open = false;
    let mut modal = TermModal::None;
    let mut suggestion_popup = SuggestionPopup::default();
    let mut last_bell = Instant::now() - Duration::from_secs(5);
    let mut xdnd = XdndTarget::new(&conn).ok();
    if let Some(ref xd) = xdnd {
        let _ = xd.advertise(&conn, win);
    }
    let mut hovered_id: Option<String> = None;
    let mut hovered_url: Option<(u64, UrlSpan)> = None;
    let mut last_mouse_pos: Option<(i32, i32)> = None;
    let mut last_pty_hover_cell: Option<(u64, usize, usize)> = None;
    let mut fullscreen = false;
    let mut pty_wheel_burst = WheelBurstCoalescer::default();
    let mut zoom_wheel_burst = WheelBurstCoalescer::default();
    let mut drag = DragMode::None;
    let mut last_click_time = Instant::now() - Duration::from_secs(5);
    let mut last_click_cell: Option<(u64, usize, usize)> = None;
    let mut click_streak: u8 = 0;
    let mut cursor_blink_on = true;
    let mut last_blink_toggle = Instant::now();
    let mut last_theme_poll = Instant::now();
    // Idle CPU: the caret only blinks while the window has focus and for
    // `BLINK_IDLE_STOP` after the last key, then it stays solid and the loop sleeps.
    let mut win_focused = false;
    let mut last_input = Instant::now();
    // Theme / font / locale changes arrive through inotify; a slow stat() poll is only the fallback.
    let mut theme_watcher =
        FileWatcher::new(&[theme::theme_file(), theme::fonts_file(), i18n::locale_file()]).ok();
    let mut repaint_count: u64 = 0;

    let mut surface = ShmSurface::new(&conn);
    surface.ensure_size(&conn, cur_w, cur_h);

    let (mut hits, mut last_redraw_ms) = render_terminal(
        &mut surface,
        &mut text,
        &RenderState {
            tabs: &tabs,
            active_tab,
            pal: &pal,
            suggester: &suggester,
            easy_mode: cfg.is_easy(),
            helper_bar: cfg.helper_bar,
            suggestions_enabled: cfg.suggestions,
            search_open,
            search_query: &search_query,
            search_case,
            search_matches: &search_matches,
            search_idx,
            cheatsheet_open,
            modal: &modal,
            prefs: cfg.prefs_view(),
            suggestion_popup: Some(&suggestion_popup),
            cursor_shape: cfg.cursor_shape,
            cursor_blink_on: true,
            hovered_id: hovered_id.as_deref(),
            hovered_url: None,
            mono_px,
            cell_w,
            cell_h,
            ascent,
            scale,
            demo_ghost_mode: false,
        },
    );
    repaint_count += 1;

    let _ = conn.map_window(win);
    let _ = surface.present(&conn, win, gc, depth);
    let _ = conn.flush();
    let cold_open_ms = (t_start.elapsed().as_secs_f64() * 100000.0).round() / 100.0;

    // Showcase / benchmark `--shot PNG` path
    if let Some(ref sp) = opts.shot {
        let demo_sug = LocalSuggester::from_entries(
            vec![
                "cargo test -p nfua-terminal-rs --offline".into(),
                "nfua-shell --status".into(),
            ],
            vec![],
        );
        tabs[0].active_pane_mut().grid.title = "~".into();
        tabs[0].active_pane_mut().grid.clear_all();
        let demo_text = "\x1b[32muser@nfua-os\x1b[0m:\x1b[34m~\x1b[0m$ echo \"Hello NFUA OS — Привіт Київ є і ї ґ 0123456789\"\r\n\
             Hello NFUA OS — Привіт Київ є і ї ґ 0123456789\r\n\
             \x1b[32muser@nfua-os\x1b[0m:\x1b[34m~\x1b[0m$ printf truecolor-bar\r\n\
             \x1b[48;2;239;68;68m   \x1b[48;2;249;115;22m   \x1b[48;2;245;158;11m   \
             \x1b[48;2;34;197;94m   \x1b[48;2;6;182;212m   \x1b[48;2;59;130;246m   \
             \x1b[48;2;139;92;246m   \x1b[48;2;236;72;153m   \x1b[0m  24-bit TrueColor OK\r\n\
             \x1b[32muser@nfua-os\x1b[0m:\x1b[34m~\x1b[0m$ cargo te";
        tabs[0].active_pane_mut().grid.feed(demo_text.as_bytes());
        if opts.shot_selection {
            tabs[0].active_pane_mut().sel_start = Some((1, 0));
            tabs[0].active_pane_mut().sel_end = Some((1, 45));
        }
        let (_, redraw_ms) = render_terminal(
            &mut surface,
            &mut text,
            &RenderState {
                tabs: &tabs,
                active_tab: 0,
                pal: &pal,
                suggester: &demo_sug,
                easy_mode: cfg.is_easy(),
                helper_bar: cfg.helper_bar,
                suggestions_enabled: cfg.suggestions,
                search_open: false,
                search_query: "",
                search_case: false,
                search_matches: &[],
                search_idx: 0,
                cheatsheet_open: false,
                modal: &TermModal::None,
                prefs: cfg.prefs_view(),
                suggestion_popup: None,
                cursor_shape: cfg.cursor_shape,
                cursor_blink_on: true,
                hovered_id: None,
                hovered_url: None,
                mono_px,
                cell_w,
                cell_h,
                ascent,
                scale,
                demo_ghost_mode: true,
            },
        );
        let _ = surface.present(&conn, win, gc, depth);
        let _ = conn.flush();
        let _ = save_surface_png(&surface, sp);
        println!(
            "{}",
            json!({
                "cold_open_ms": cold_open_ms,
                "redraw_ms": redraw_ms,
                "shot": sp.display().to_string(),
            })
        );
        cursors.free(&conn);
        surface.release(&conn);
        return 0;
    }

    let xfd = conn.stream().as_raw_fd();
    let mut last_win_title = opts
        .title_override
        .clone()
        .unwrap_or_else(|| i18n::tr("NFUA Terminal").into());

    // Helper closure for relayouting active tab
    let relayout_all = |tabs: &mut [Tab],
                        cur_w: u32,
                        cur_h: u32,
                        cfg: &TermConfig,
                        search_open: bool,
                        cell_w: i32,
                        cell_h: i32,
                        scale: f32| {
        let th = top_chrome_height_px(cfg.is_easy(), cfg.helper_bar, search_open, scale);
        let crect = (0, th, cur_w as i32, (cur_h as i32 - th).max(32));
        for t in tabs.iter_mut() {
            layout_tab_panes(t, crect, cell_w, cell_h, scale);
        }
    };

    let apply_theme_refresh = |cfg: &TermConfig,
                               snap: &theme::ThemeSnapshot,
                               dark: &mut bool,
                               pal: &mut UiPalette,
                               tabs: &mut [Tab],
                               text: &mut TextEngine| {
        let new_dark = cfg.effective_dark(snap);
        let new_pal = UiPalette::build(new_dark, &snap.accent);
        *dark = new_dark;
        *pal = new_pal;
        text.set_mode(TextMode::from(snap.font_smoothing));
        for t in tabs.iter_mut() {
            for p in &mut t.panes {
                p.grid.set_theme(new_dark);
                p.grid.set_max_scrollback(cfg.scrollback_lines);
            }
        }
    };

    let recompute_search = |pane: &mut PtyPane,
                            query: &str,
                            match_case: bool,
                            matches: &mut Vec<SearchMatch>,
                            idx: &mut usize| {
        *matches = pane.grid.search(query, match_case);
        if matches.is_empty() {
            *idx = 0;
        } else {
            *idx = matches.len() - 1;
            pane.grid.scroll_to_abs_row(matches[*idx].abs_row);
        }
    };

    let mut need_repaint = false;

    while !STOP.load(Ordering::SeqCst) && !tabs.is_empty() {
        // 0. Reap shells of closed tabs/panes that have exited since (no zombies).
        pty::reap_closed_shells();

        // 1. Read PTY output from all panes in all tabs (+ apply OSC 52 clipboard writes!)
        for (ti, t) in tabs.iter_mut().enumerate() {
            let tab_active_pane = t.active_pane_id;
            for p in &mut t.panes {
                if p.read_available() {
                    if let Some(clip_txt) = p.grid.pending_clipboard.take() {
                        if cfg.osc52_write
                            && win_focused
                            && ti == active_tab
                            && p.id == tab_active_pane
                        {
                            clip.set_clipboard(&conn, win, clip_txt);
                        }
                    }
                    if p.take_bell() && cfg.audible_bell && last_bell.elapsed() >= Duration::from_millis(200) {
                        last_bell = Instant::now();
                        let _ = conn.bell(0);
                        let _ = conn.flush();
                        let bell_snd = Path::new("/usr/share/sounds/freedesktop/stereo/bell.oga");
                        if bell_snd.is_file() {
                            let _ = paths::spawn_reaped(
                                Command::new("paplay")
                                    .arg(bell_snd)
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null()),
                            );
                        }
                    }
                    if ti == active_tab {
                        need_repaint = true;
                        if cfg.suggestions {
                            let cwd_now = p.current_dir();
                            let typed = p.current_typed_command();
                            suggestion_popup.update(typed.as_deref(), &suggester, &cwd_now);
                        } else {
                            suggestion_popup.clear();
                        }
                    }
                }
            }
        }

        // Remove exited panes / tabs cleanly
        let mut t_idx = 0;
        while t_idx < tabs.len() {
            let dead_ids: Vec<u64> = tabs[t_idx]
                .panes
                .iter()
                .filter(|p| !p.alive)
                .map(|p| p.id)
                .collect();
            for did in dead_ids {
                tabs[t_idx].panes.retain(|p| p.id != did);
                if tabs[t_idx].panes.is_empty() {
                    break;
                }
                let _ = tabs[t_idx].root.remove_leaf(did);
                if tabs[t_idx].active_pane_id == did {
                    tabs[t_idx].active_pane_id = tabs[t_idx].panes[0].id;
                }
                need_repaint = true;
            }
            if tabs[t_idx].panes.is_empty() {
                tabs.remove(t_idx);
                need_repaint = true;
            } else {
                t_idx += 1;
            }
        }
        if tabs.is_empty() {
            break;
        }
        if active_tab >= tabs.len() {
            active_tab = tabs.len() - 1;
            need_repaint = true;
        }

        // 2. Live theme/font/locale watcher: inotify (zero idle wakeups), stat() fallback every 2 s.
        let theme_due = match theme_watcher.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => last_theme_poll.elapsed() >= THEME_FALLBACK_POLL,
        };
        if theme_due {
            last_theme_poll = Instant::now();
            let cur_locale = i18n::reload_active_locale();
            if cur_locale != last_locale {
                last_locale = cur_locale;
                need_repaint = true;
            }
            if theme_cache.refresh() {
                apply_theme_refresh(
                    &cfg,
                    theme_cache.snapshot(),
                    &mut dark,
                    &mut pal,
                    &mut tabs,
                    &mut text,
                );
                let (mpx, cw, ch, asc) =
                    measure_mono_metrics(&mut text, eff_font_pt(&cfg, font_zoom), scale);
                mono_px = mpx;
                cell_w = cw;
                cell_h = ch;
                ascent = asc;
                relayout_all(
                    &mut tabs,
                    cur_w,
                    cur_h,
                    &cfg,
                    search_open,
                    cell_w,
                    cell_h,
                    scale,
                );
                need_repaint = true;
            }
        }

        // 3. Cursor blink timer (530ms), only while focused and recently typed in.
        let blinking = blink_active(cfg.cursor_blink, win_focused, last_input.elapsed());
        if blinking && last_blink_toggle.elapsed() >= BLINK_PERIOD {
            last_blink_toggle = Instant::now();
            cursor_blink_on = !cursor_blink_on;
            need_repaint = true;
        } else if !blinking && !cursor_blink_on {
            // Blink stopped (focus lost / idle / option off): park the caret visible.
            cursor_blink_on = true;
            need_repaint = true;
        }

        // 4. Service Unix socket IPC commands (`PING`, `STATUS`, `GET`, `SET`, `SHOT`, `SHOW`, `QUIT`)
        if let Some(ref mut srv) = server {
            let mut ipc_shot: Option<PathBuf> = None;
            let mut ipc_settings_dirty = false;
            srv.poll_once(|line, _pid| {
                if line == "PING" {
                    return Some("PONG".into());
                }
                if line == "QUIT" {
                    STOP.store(true, Ordering::SeqCst);
                    return Some("OK".into());
                }
                if line == "SHOW" {
                    let _ = conn.map_window(win);
                    let _ = conn.configure_window(
                        win,
                        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                    );
                    let _ = conn.flush();
                    need_repaint = true;
                    return Some("OK".into());
                }
                if let Some(path_str) = line.strip_prefix("SHOT ") {
                    ipc_shot = Some(PathBuf::from(path_str.trim()));
                    return Some("OK".into());
                }
                if line == "HITS" {
                    let list: Vec<Value> = hits
                        .iter()
                        .map(|h| json!({"id": h.id, "x": h.x, "y": h.y, "w": h.w, "h": h.h}))
                        .collect();
                    return Some(Value::Array(list).to_string());
                }
                if line == "SCREEN" {
                    let ap = tabs[active_tab].active_pane();
                    let lines: Vec<String> = (0..ap.grid.rows)
                        .map(|r| {
                            vt::cells_text(ap.grid.visible_row(r)).trim_end().to_string()
                        })
                        .collect();
                    return Some(json!(lines).to_string());
                }
                let cfg_snap = cfg.clone();
                cli::serve_hook(
                    line,
                    &key_table,
                    || cfg_snap.to_map(),
                    |k, v| {
                        cfg.apply_key(k, &v)?;
                        let mut chg = Map::new();
                        chg.insert(k.to_string(), v);
                        cfg.persist_changes(&cfg_path, chg);
                        ipc_settings_dirty = true;
                        Ok(())
                    },
                    || {
                        let pane_count: usize = tabs.iter().map(|t| t.panes.len()).sum();
                        let ap = tabs[active_tab].active_pane();
                        let sel_txt = ap.selected_text();
                        let (gx, gy, _, _) = pane_grid_origin(ap.rect, scale);
                        let mut st = Map::new();
                        st.insert("visible".into(), json!(true));
                        st.insert("win_id".into(), json!(win));
                        if let Some(g) = geom_tracker.last_normal() {
                            st.insert("window_x".into(), json!(g.x));
                            st.insert("window_y".into(), json!(g.y));
                            st.insert("window_w".into(), json!(g.w));
                            st.insert("window_h".into(), json!(g.h));
                        } else {
                            st.insert("window_x".into(), json!(init_x));
                            st.insert("window_y".into(), json!(init_y));
                            st.insert("window_w".into(), json!(cur_w));
                            st.insert("window_h".into(), json!(cur_h));
                        }
                        st.insert("mode".into(), json!(cfg_snap.mode));
                        st.insert("easy_mode".into(), json!(cfg_snap.is_easy()));
                        st.insert("tabs".into(), json!(tabs.len()));
                        st.insert("active_tab".into(), json!(active_tab));
                        st.insert("panes".into(), json!(pane_count));
                        st.insert("helper_bar".into(), json!(cfg_snap.helper_bar));
                        st.insert("suggestions".into(), json!(cfg_snap.suggestions));
                        st.insert("font_family".into(), json!(cfg_snap.font_family));
                        st.insert("font_size".into(), json!(eff_font_pt(&cfg_snap, font_zoom)));
                        st.insert(
                            "font_smoothing".into(),
                            json!(theme_cache.snapshot().font_smoothing.as_str()),
                        );
                        st.insert("theme".into(), json!(if dark { "dark" } else { "light" }));
                        st.insert("theme_setting".into(), json!(cfg_snap.theme));
                        st.insert("theme_which".into(), json!("apps"));
                        st.insert("dark".into(), json!(dark));
                        st.insert("selected_text".into(), json!(sel_txt));
                        st.insert("search_open".into(), json!(search_open));
                        st.insert("repaints".into(), json!(repaint_count));
                        st.insert("cold_open_ms".into(), json!(cold_open_ms));
                        st.insert("redraw_ms".into(), json!(last_redraw_ms));
                        st.insert("grid_x".into(), json!(gx));
                        st.insert("grid_y".into(), json!(gy));
                        st.insert("cell_w".into(), json!(cell_w));
                        st.insert("cell_h".into(), json!(cell_h));
                        st.insert("cur_row".into(), json!(ap.grid.cur_row));
                        st.insert("cur_col".into(), json!(ap.grid.cur_col));
                        st.insert("cur_line".into(), json!(ap.grid.current_row_text()));
                        st.insert("scrollback_lines".into(), json!(ap.grid.scrollback.len()));
                        st.insert("scroll_offset".into(), json!(ap.grid.scroll_offset));
                        st.insert("alt_screen".into(), json!(ap.grid.alt_screen));
                        st.insert("mouse_mode".into(), json!(ap.grid.mouse_mode.as_str()));
                        st.insert("mouse_sgr".into(), json!(ap.grid.mouse_sgr));
                        st.insert("focus_reporting".into(), json!(ap.grid.focus_reporting));
                        st.insert("fullscreen".into(), json!(fullscreen));
                        st.insert("active_pane_id".into(), json!(ap.id));
                        st.insert("cursor_kind".into(), json!(cursors.active().as_str()));
                        st.insert("clipboard_text".into(), json!(clip.clipboard_text));
                        st.insert(
                            "hovered_url".into(),
                            json!(hovered_url.as_ref().map(|(_, u)| u.url.as_str()).unwrap_or("")),
                        );
                        st
                    },
                )
            });

            if ipc_settings_dirty {
                apply_theme_refresh(
                    &cfg,
                    theme_cache.snapshot(),
                    &mut dark,
                    &mut pal,
                    &mut tabs,
                    &mut text,
                );
                let (mpx, cw, ch, asc) =
                    measure_mono_metrics(&mut text, eff_font_pt(&cfg, font_zoom), scale);
                mono_px = mpx;
                cell_w = cw;
                cell_h = ch;
                ascent = asc;
                relayout_all(
                    &mut tabs,
                    cur_w,
                    cur_h,
                    &cfg,
                    search_open,
                    cell_w,
                    cell_h,
                    scale,
                );
                need_repaint = true;
            }

            if let Some(shot_p) = ipc_shot {
                // Ensure latest frame is painted before saving PNG
                let (h, rms) = render_terminal(
                    &mut surface,
                    &mut text,
                    &RenderState {
                        tabs: &tabs,
                        active_tab,
                        pal: &pal,
                        suggester: &suggester,
                        easy_mode: cfg.is_easy(),
                        helper_bar: cfg.helper_bar,
                        suggestions_enabled: cfg.suggestions,
                        search_open,
                        search_query: &search_query,
                        search_case,
                        search_matches: &search_matches,
                        search_idx,
                        cheatsheet_open,
                        modal: &modal,
                        prefs: cfg.prefs_view(),
                        suggestion_popup: Some(&suggestion_popup),
                        cursor_shape: cfg.cursor_shape,
                        cursor_blink_on: true,
                        hovered_id: hovered_id.as_deref(),
                        hovered_url: hovered_url
                            .as_ref()
                            .map(|(p, u)| (*p, u.row, u.start_col, u.end_col)),
                        mono_px,
                        cell_w,
                        cell_h,
                        ascent,
                        scale,
                        demo_ghost_mode: false,
                    },
                );
                hits = h;
                last_redraw_ms = rms;
                let _ = surface.present(&conn, win, gc, depth);
                let _ = conn.flush();
                let _ = save_surface_png(&surface, &shot_p);
                need_repaint = false;
            }
        }

        // 5. Drain ALL queued X11 events BEFORE `libc::poll()` (coalescing MotionNotify + ConfigureNotify!)
        let mut pending_motion: Option<(i32, i32, KeyButMask)> = None;
        let mut pending_resize: Option<(u32, u32)> = None;
        let mut geom_check_needed = false;
        let mut verify_restore_needed = false;

        while let Ok(Some(ev)) = conn.poll_for_event() {
            // Flush coalesced motion before handling a button/key event so coordinates stay ordered!
            if !matches!(ev, Event::MotionNotify(_)) {
                if let Some((mx, my, mstate)) = pending_motion.take() {
                    last_mouse_pos = Some((mx, my));
                    if handle_motion(
                        mx,
                        my,
                        mstate,
                        &mut drag,
                        &mut tabs[active_tab],
                        &hits,
                        &mut hovered_id,
                        &mut hovered_url,
                        &mut last_pty_hover_cell,
                        &mut cursors,
                        &conn,
                        win,
                        cell_w,
                        cell_h,
                        scale,
                    ) {
                        need_repaint = true;
                    }
                }
            }

            match ev {
                Event::Expose(ex) => {
                    if ex.count == 0 {
                        need_repaint = true;
                    }
                }
                Event::MappingNotify(m) if m.request != Mapping::POINTER => {
                    // Keyboard layout / keymap changed after start (setxkbmap, a newly
                    // added layout, on-screen keyboards, synthetic input tools): reload
                    // it, otherwise keys that were not mapped at launch are ignored.
                    keymap = CoreKeymap::from_connection(&conn);
                    level3_mask = xkb::level3_mask(&conn, &keymap);
                    pkeys = PhysicalKeys::from_connection(&conn);
                }
                // XKB-aware clients get XKB NewKeyboardNotify / MapNotify instead.
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    keymap = CoreKeymap::from_connection(&conn);
                    level3_mask = xkb::level3_mask(&conn, &keymap);
                    pkeys = PhysicalKeys::from_connection(&conn);
                }
                Event::ConfigureNotify(e) if e.window == win => {
                    let nw = (e.width as u32).max(MIN_WIN_W as u32);
                    let nh = (e.height as u32).max(MIN_WIN_H as u32);
                    if nw != cur_w || nh != cur_h {
                        pending_resize = Some((nw, nh));
                    }
                    geom_check_needed = true;
                }
                Event::MapNotify(e) if e.window == win => {
                    verify_restore_needed = true;
                    geom_check_needed = true;
                }
                Event::ReparentNotify(e) if e.window == win => {
                    verify_restore_needed = true;
                    geom_check_needed = true;
                }
                Event::PropertyNotify(e) if e.window == win => {
                    if e.atom == geom_atoms.net_frame_extents {
                        verify_restore_needed = true;
                        geom_check_needed = true;
                    } else if e.atom == geom_atoms.net_wm_state {
                        geom_check_needed = true;
                        if net_wm_state_fullscreen != 0 {
                            if let Ok(Ok(rep)) = conn
                                .get_property(
                                    false,
                                    win,
                                    geom_atoms.net_wm_state,
                                    AtomEnum::ATOM,
                                    0,
                                    32,
                                )
                                .map(|c| c.reply())
                            {
                                if let Some(mut it) = rep.value32() {
                                    fullscreen = it.any(|a| a == net_wm_state_fullscreen);
                                }
                            }
                        }
                    }
                }
                Event::LeaveNotify(_) => {
                    last_mouse_pos = None;
                    last_pty_hover_cell = None;
                    cursors.set_cursor(&conn, win, CursorKind::Default);
                    if hovered_id.take().is_some() || hovered_url.take().is_some() {
                        need_repaint = true;
                    }
                }
                Event::FocusIn(_) => {
                    win_focused = true;
                    last_input = Instant::now();
                    cursor_blink_on = true;
                    last_blink_toggle = Instant::now();
                    let ap = tabs[active_tab].active_pane();
                    if ap.grid.focus_reporting {
                        ap.write_bytes(b"\x1b[I");
                    }
                    need_repaint = true;
                }
                Event::FocusOut(_) => {
                    win_focused = false;
                    if hovered_url.take().is_some() {
                        need_repaint = true;
                    }
                    let ap = tabs[active_tab].active_pane();
                    if ap.grid.focus_reporting {
                        ap.write_bytes(b"\x1b[O");
                    }
                }
                Event::ClientMessage(cm) => {
                    if wm_delete != 0 && cm.data.as_data32()[0] == wm_delete {
                        if cfg.confirm_close_running {
                            let busy = tabs
                                .iter()
                                .flat_map(|t| t.panes.iter())
                                .find_map(|p| p.foreground_process_name());
                            if let Some(proc_name) = busy {
                                modal = TermModal::ConfirmClose {
                                    target: CloseTarget::Window,
                                    proc_name,
                                };
                                need_repaint = true;
                            } else {
                                STOP.store(true, Ordering::SeqCst);
                            }
                        } else {
                            STOP.store(true, Ordering::SeqCst);
                        }
                    } else if let Some(ref mut xd) = xdnd {
                        let _ = xd.handle_client_message(&conn, win, &cm);
                    }
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(sc) => {
                    clip.handle_selection_clear(sc.selection);
                }
                Event::SelectionNotify(sn) => {
                    if let Some(ref mut xd) = xdnd {
                        if let Some(paths) = xd.handle_selection_notify(&conn, win, &sn) {
                            if !paths.is_empty() {
                                let joined = paths
                                    .iter()
                                    .map(|p| shell_quote_path(p))
                                    .collect::<Vec<_>>()
                                    .join(" ")
                                    + " ";
                                if cfg.safe_paste_warn {
                                    let chk = inspect_paste(&joined);
                                    if chk.needs_confirm {
                                        modal = TermModal::SafePaste(chk);
                                        need_repaint = true;
                                        continue;
                                    }
                                }
                                tabs[active_tab].active_pane().write_paste(&joined);
                                need_repaint = true;
                                continue;
                            }
                        }
                    }
                    if let Some(pasted) = clip.handle_selection_notify(&conn, win, &sn) {
                        if cfg.is_easy() && cfg.safe_paste_warn {
                            let chk = inspect_paste(&pasted);
                            if chk.needs_confirm {
                                modal = TermModal::SafePaste(chk);
                                need_repaint = true;
                                continue;
                            }
                        }
                        let pane = tabs[active_tab].active_pane_mut();
                        if cfg.is_easy() {
                            pane.delete_prompt_selection_with_suffix(&[]);
                        }
                        pane.write_paste(&pasted);
                        need_repaint = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    let mx = bp.event_x as i32;
                    let my = bp.event_y as i32;
                    let shift = bp.state.contains(KeyButMask::SHIFT);
                    let ctrl = bp.state.contains(KeyButMask::CONTROL);
                    let alt = bp.state.contains(KeyButMask::MOD1);
                    last_mouse_pos = Some((mx, my));

                    // Modal overlay click handling (SafePaste / ConfirmClose / Preferences / About)
                    if !matches!(modal, TermModal::None) && bp.detail == 1 {
                        if let Some(h) = hits.iter().find(|h| h.contains(mx, my)).cloned() {
                            match h.id.as_str() {
                                "modal:cancel" => {
                                    modal = TermModal::None;
                                }
                                "modal:paste_raw" => {
                                    if let TermModal::SafePaste(chk) = std::mem::take(&mut modal) {
                                        let pane = tabs[active_tab].active_pane_mut();
                                        if cfg.is_easy() {
                                            pane.delete_prompt_selection_with_suffix(&[]);
                                        }
                                        pane.write_paste(&chk.text);
                                    }
                                }
                                "modal:paste_strip" => {
                                    if let TermModal::SafePaste(chk) = std::mem::take(&mut modal) {
                                        let cleaned = strip_trailing_newlines(&chk.text);
                                        let pane = tabs[active_tab].active_pane_mut();
                                        if cfg.is_easy() {
                                            pane.delete_prompt_selection_with_suffix(&[]);
                                        }
                                        pane.write_paste(&cleaned);
                                    }
                                }
                                "modal:close_confirm" => {
                                    if let TermModal::ConfirmClose { target, .. } = std::mem::take(&mut modal) {
                                        match target {
                                            CloseTarget::Window => {
                                                STOP.store(true, Ordering::SeqCst);
                                            }
                                            CloseTarget::Tab(idx) => {
                                                if idx < tabs.len() {
                                                    tabs.remove(idx);
                                                    if tabs.is_empty() {
                                                        STOP.store(true, Ordering::SeqCst);
                                                    } else {
                                                        active_tab = active_tab.min(tabs.len() - 1);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                "pref:font_dec" | "pref:font_inc" | "pref:font_reset" => {
                                    cfg.font_size = match h.id.as_str() {
                                        "pref:font_dec" => (cfg.font_size - 1).max(7),
                                        "pref:font_inc" => (cfg.font_size + 1).min(28),
                                        _ => 11,
                                    };
                                    font_zoom = 0;
                                    let mut chg = Map::new();
                                    chg.insert("font_size".into(), json!(cfg.font_size));
                                    cfg.persist_changes(&cfg_path, chg);
                                    let (mpx, cw, ch, asc) = measure_mono_metrics(&mut text, eff_font_pt(&cfg, font_zoom), scale);
                                    mono_px = mpx;
                                    cell_w = cw;
                                    cell_h = ch;
                                    ascent = asc;
                                    relayout_all(&mut tabs, cur_w, cur_h, &cfg, search_open, cell_w, cell_h, scale);
                                }
                                "pref:scrollback" => {
                                    cfg.scrollback_lines = match cfg.scrollback_lines {
                                        0..=2000 => 5000,
                                        2001..=5000 => 10000,
                                        5001..=10000 => 25000,
                                        10001..=25000 => 50000,
                                        _ => 2000,
                                    };
                                    let mut chg = Map::new();
                                    chg.insert("scrollback_lines".into(), json!(cfg.scrollback_lines));
                                    cfg.persist_changes(&cfg_path, chg);
                                }
                                "pref:cursor" => {
                                    cfg.cursor_shape = match cfg.cursor_shape {
                                        CursorShape::Block => CursorShape::IBeam,
                                        CursorShape::IBeam => CursorShape::Underline,
                                        CursorShape::Underline => CursorShape::Block,
                                    };
                                    let mut chg = Map::new();
                                    chg.insert("cursor_shape".into(), json!(cfg.cursor_shape.as_str()));
                                    cfg.persist_changes(&cfg_path, chg);
                                }
                                "pref:mode" => {
                                    cfg.mode = if cfg.is_easy() { "standard".into() } else { "easy".into() };
                                    let mut chg = Map::new();
                                    chg.insert("mode".into(), json!(cfg.mode));
                                    cfg.persist_changes(&cfg_path, chg);
                                    relayout_all(&mut tabs, cur_w, cur_h, &cfg, search_open, cell_w, cell_h, scale);
                                }
                                "pref:bell" => {
                                    cfg.audible_bell = !cfg.audible_bell;
                                    let mut chg = Map::new();
                                    chg.insert("audible_bell".into(), json!(cfg.audible_bell));
                                    cfg.persist_changes(&cfg_path, chg);
                                }
                                "pref:safe_paste" => {
                                    cfg.safe_paste_warn = !cfg.safe_paste_warn;
                                    let mut chg = Map::new();
                                    chg.insert("safe_paste_warn".into(), json!(cfg.safe_paste_warn));
                                    cfg.persist_changes(&cfg_path, chg);
                                }
                                "pref:confirm_close" => {
                                    cfg.confirm_close_running = !cfg.confirm_close_running;
                                    let mut chg = Map::new();
                                    chg.insert("confirm_close_running".into(), json!(cfg.confirm_close_running));
                                    cfg.persist_changes(&cfg_path, chg);
                                }
                                "pref:suggestions" => {
                                    cfg.suggestions = !cfg.suggestions;
                                    if !cfg.suggestions {
                                        suggestion_popup.clear();
                                    }
                                    let mut chg = Map::new();
                                    chg.insert("suggestions".into(), json!(cfg.suggestions));
                                    cfg.persist_changes(&cfg_path, chg);
                                }
                                "modal:backdrop" => {
                                    if matches!(modal, TermModal::Preferences | TermModal::About) {
                                        modal = TermModal::None;
                                    }
                                }
                                _ => {}
                            }
                        }
                        need_repaint = true;
                        continue;
                    }

                    // SuggestionPopup row click
                    if suggestion_popup.open && bp.detail == 1 {
                        if let Some(h) = hits.iter().find(|h| h.contains(mx, my)).cloned() {
                            if let Some(idx) = h.id.strip_prefix("sug:").and_then(|n| n.parse::<usize>().ok()) {
                                if let Some(item) = suggestion_popup.items.get(idx).cloned() {
                                    if !has_control_chars(&item.insert_suffix) {
                                        tabs[active_tab]
                                            .active_pane()
                                            .write_bytes(item.insert_suffix.as_bytes());
                                    }
                                    suggestion_popup.clear();
                                    need_repaint = true;
                                    continue;
                                }
                            }
                        }
                        suggestion_popup.dismiss();
                        need_repaint = true;
                    }

                    // Dismiss cheatsheet if clicking outside it
                    if cheatsheet_open {
                        let on_card = hits
                            .iter()
                            .any(|h| (h.id == "cheatsheet_card" || h.id == "cheatsheet") && h.contains(mx, my));
                        if !on_card {
                            cheatsheet_open = false;
                            need_repaint = true;
                        }
                    }

                    if bp.detail == 4 || bp.detail == 5 {
                        // Ctrl+Wheel Up/Down: font zoom with WHEEL_BURST_MS coalescing!
                        if ctrl {
                            if zoom_wheel_burst.accept(bp.detail) {
                                font_zoom = if bp.detail == 4 {
                                    (font_zoom + 1).min(16)
                                } else {
                                    (font_zoom - 1).max(-5)
                                };
                                let (mpx, cw, ch, asc) = measure_mono_metrics(
                                    &mut text,
                                    eff_font_pt(&cfg, font_zoom),
                                    scale,
                                );
                                mono_px = mpx;
                                cell_w = cw;
                                cell_h = ch;
                                ascent = asc;
                                relayout_all(
                                    &mut tabs,
                                    cur_w,
                                    cur_h,
                                    &cfg,
                                    search_open,
                                    cell_w,
                                    cell_h,
                                    scale,
                                );
                                need_repaint = true;
                            }
                            continue;
                        }
                        // Focus hovered pane or fall back to active pane
                        let target_pid =
                            pane_at_point(&tabs[active_tab], mx, my).unwrap_or(tabs[active_tab].active_pane_id);
                        if let Some(pane) = tabs[active_tab].pane_by_id_mut(target_pid) {
                            // PTY mouse wheel reporting (unless Shift bypasses!)
                            if pane.grid.mouse_reporting_active() && !shift {
                                if pty_wheel_burst.accept(bp.detail) {
                                    let (r, c) = point_to_cell(pane, mx, my, cell_w, cell_h, scale);
                                    let btn = if bp.detail == 4 { 64 } else { 65 };
                                    if let Some(seq) = encode_mouse_event(
                                        btn,
                                        c,
                                        r,
                                        true,
                                        pane.grid.mouse_sgr,
                                        shift,
                                        alt,
                                        ctrl,
                                        false,
                                    ) {
                                        pane.write_bytes(&seq);
                                    }
                                }
                                continue;
                            }
                            // Smooth scrollback: 1 line per event (or 1 arrow key in alt_screen!), so the
                            // 3x wheel driver gives 3 lines per notch and fast spins lose nothing.
                            if pane.grid.alt_screen {
                                let seq: &[u8] = match (bp.detail == 4, pane.grid.app_cursor_keys) {
                                    (true, true) => b"\x1bOA",
                                    (true, false) => b"\x1b[A",
                                    (false, true) => b"\x1bOB",
                                    (false, false) => b"\x1b[B",
                                };
                                pane.write_bytes(seq);
                            } else {
                                let max_s = pane.grid.scrollback.len();
                                let prev = pane.grid.scroll_offset;
                                pane.grid.scroll_offset = if bp.detail == 4 {
                                    (prev + SCROLLBACK_LINES_PER_EVENT).min(max_s)
                                } else {
                                    prev.saturating_sub(SCROLLBACK_LINES_PER_EVENT)
                                };
                                if pane.grid.scroll_offset != prev {
                                    need_repaint = true;
                                }
                            }
                        }
                        continue;
                    }

                    if bp.detail == 2 {
                        // Middle-click on tab closes tab; PTY mouse reporting when active & !Shift; else PRIMARY paste!
                        if let Some(h) = hits.iter().find(|h| h.contains(mx, my)).cloned() {
                            if let Some(ti) =
                                h.id.strip_prefix("tab:").and_then(|n| n.parse::<usize>().ok())
                            {
                                if ti < tabs.len() {
                                    if cfg.confirm_close_running {
                                        if let Some(pname) = tabs[ti].panes.iter().find_map(|p| p.foreground_process_name()) {
                                            modal = TermModal::ConfirmClose { target: CloseTarget::Tab(ti), proc_name: pname };
                                            need_repaint = true;
                                            continue;
                                        }
                                    }
                                    tabs.remove(ti);
                                    if tabs.is_empty() {
                                        break;
                                    }
                                    active_tab = active_tab.min(tabs.len() - 1);
                                    need_repaint = true;
                                }
                                continue;
                            }
                        }
                        if let Some(pid) = pane_at_point(&tabs[active_tab], mx, my) {
                            if let Some(pane) = tabs[active_tab].pane_by_id(pid) {
                                if pane.grid.mouse_reporting_active() && !shift {
                                    let (r, c) = point_to_cell(pane, mx, my, cell_w, cell_h, scale);
                                    if let Some(seq) = encode_mouse_event(
                                        1,
                                        c,
                                        r,
                                        true,
                                        pane.grid.mouse_sgr,
                                        shift,
                                        alt,
                                        ctrl,
                                        false,
                                    ) {
                                        pane.write_bytes(&seq);
                                    }
                                    drag = DragMode::PtyMouse {
                                        pane_id: pid,
                                        button: 2,
                                        last_cell: (r, c),
                                    };
                                    continue;
                                }
                            }
                        }
                        if enable_primary_paste {
                            if let Some(pasted) = clip.request_paste(&conn, win, true) {
                                if cfg.is_easy() && cfg.safe_paste_warn {
                                    let chk = inspect_paste(&pasted);
                                    if chk.needs_confirm {
                                        modal = TermModal::SafePaste(chk);
                                        need_repaint = true;
                                        continue;
                                    }
                                }
                                let pane = tabs[active_tab].active_pane_mut();
                                if cfg.is_easy() {
                                    pane.delete_prompt_selection_with_suffix(&[]);
                                }
                                pane.write_paste(&pasted);
                            }
                        }
                        continue;
                    }

                    if bp.detail == 3 {
                        // Focus pane under pointer first
                        if let Some(pid) = pane_at_point(&tabs[active_tab], mx, my) {
                            tabs[active_tab].active_pane_id = pid;
                            // Forward right-click to PTY when mouse reporting active & !Shift
                            if let Some(pane) = tabs[active_tab].pane_by_id(pid) {
                                if pane.grid.mouse_reporting_active() && !shift {
                                    let (r, c) = point_to_cell(pane, mx, my, cell_w, cell_h, scale);
                                    if let Some(seq) = encode_mouse_event(
                                        2,
                                        c,
                                        r,
                                        true,
                                        pane.grid.mouse_sgr,
                                        shift,
                                        alt,
                                        ctrl,
                                        false,
                                    ) {
                                        pane.write_bytes(&seq);
                                    }
                                    drag = DragMode::PtyMouse {
                                        pane_id: pid,
                                        button: 3,
                                        last_cell: (r, c),
                                    };
                                    continue;
                                }
                            }
                        }
                        // Right-click context menu!
                        let has_sel = !tabs[active_tab].active_pane().selected_text().is_empty();
                        let menu = vec![
                            MenuItem::action("copy", i18n::tr("Copy"))
                                .with_shortcut("Ctrl+Shift+C")
                                .with_enabled(has_sel),
                            MenuItem::action("paste", i18n::tr("Paste"))
                                .with_shortcut("Ctrl+Shift+V"),
                            MenuItem::action("select_all", i18n::tr("Select All"))
                                .with_shortcut("Ctrl+A"),
                            MenuItem::Separator,
                            MenuItem::action("clear", i18n::tr("Clear")),
                            MenuItem::action("new_tab", i18n::tr("New Tab"))
                                .with_shortcut("Ctrl+Shift+T"),
                            MenuItem::action("split_h", i18n::tr("Split Horizontal"))
                                .with_shortcut("Ctrl+Shift+O"),
                            MenuItem::action("split_v", i18n::tr("Split Vertical"))
                                .with_shortcut("Ctrl+Shift+E"),
                            MenuItem::Separator,
                            MenuItem::action("zoom_in", i18n::tr("Zoom In"))
                                .with_shortcut("Ctrl++"),
                            MenuItem::action("zoom_out", i18n::tr("Zoom Out"))
                                .with_shortcut("Ctrl+-"),
                            MenuItem::action("zoom_reset", i18n::tr("Reset Zoom"))
                                .with_shortcut("Ctrl+0"),
                        ];
                        if let Some(act) = context_menu::show_context_menu(
                            &conn,
                            screen_num,
                            &mut text,
                            &mut icons,
                            &menu,
                            bp.root_x as i32,
                            bp.root_y as i32,
                            scale,
                            None,
                        ) {
                            match act.as_str() {
                                "copy" => {
                                    let sel = tabs[active_tab].active_pane().selected_text();
                                    clip.set_clipboard(&conn, win, sel);
                                }
                                "paste" => {
                                    if let Some(pasted) = clip.request_paste(&conn, win, false) {
                                        if cfg.is_easy() && cfg.safe_paste_warn {
                                            let chk = inspect_paste(&pasted);
                                            if chk.needs_confirm {
                                                modal = TermModal::SafePaste(chk);
                                                need_repaint = true;
                                                continue;
                                            }
                                        }
                                        tabs[active_tab].active_pane().write_paste(&pasted);
                                    }
                                }
                                "select_all" => {
                                    tabs[active_tab].active_pane_mut().select_all();
                                }
                                "clear" => {
                                    tabs[active_tab].active_pane_mut().grid.clear_all();
                                    tabs[active_tab].active_pane().write_bytes(b"\x0c");
                                }
                                "new_tab" => {
                                    let cwd_now = tabs[active_tab].active_pane().current_dir();
                                    let th = top_chrome_height_px(
                                        cfg.is_easy(),
                                        cfg.helper_bar,
                                        search_open,
                                        scale,
                                    );
                                    let crect = (0, th, cur_w as i32, (cur_h as i32 - th).max(32));
                                    let (nc, nr) = calc_pane_cols_rows(crect, cell_w, cell_h, scale);
                                    if let Ok(np) = PtyPane::spawn(
                                        alloc_pane_id(),
                                        nc,
                                        nr,
                                        dark,
                                        cfg.scrollback_lines,
                                        Some(&cwd_now),
                                        None,
                                    ) {
                                        let mut nt = Tab::new(np);
                                        layout_tab_panes(&mut nt, crect, cell_w, cell_h, scale);
                                        tabs.push(nt);
                                        active_tab = tabs.len() - 1;
                                    }
                                }
                                "split_h" | "split_v" => {
                                    let dir = if act == "split_h" {
                                        SplitDir::Horizontal
                                    } else {
                                        SplitDir::Vertical
                                    };
                                    let cwd_now = tabs[active_tab].active_pane().current_dir();
                                    let nid = alloc_pane_id();
                                    if let Ok(np) = PtyPane::spawn(
                                        nid,
                                        40,
                                        20,
                                        dark,
                                        cfg.scrollback_lines,
                                        Some(&cwd_now),
                                        None,
                                    ) {
                                        let target = tabs[active_tab].active_pane_id;
                                        tabs[active_tab].root.split_leaf(target, nid, dir);
                                        tabs[active_tab].panes.push(np);
                                        tabs[active_tab].active_pane_id = nid;
                                        relayout_all(
                                            &mut tabs,
                                            cur_w,
                                            cur_h,
                                            &cfg,
                                            search_open,
                                            cell_w,
                                            cell_h,
                                            scale,
                                        );
                                    }
                                }
                                "zoom_in" | "zoom_out" | "zoom_reset" => {
                                    font_zoom = match act.as_str() {
                                        "zoom_in" => (font_zoom + 1).min(16),
                                        "zoom_out" => (font_zoom - 1).max(-5),
                                        _ => 0,
                                    };
                                    let (mpx, cw, ch, asc) = measure_mono_metrics(
                                        &mut text,
                                        eff_font_pt(&cfg, font_zoom),
                                        scale,
                                    );
                                    mono_px = mpx;
                                    cell_w = cw;
                                    cell_h = ch;
                                    ascent = asc;
                                    relayout_all(
                                        &mut tabs,
                                        cur_w,
                                        cur_h,
                                        &cfg,
                                        search_open,
                                        cell_w,
                                        cell_h,
                                        scale,
                                    );
                                }
                                _ => {}
                            }
                        }
                        need_repaint = true;
                        continue;
                    }

                    if bp.detail == 1 {
                        // Check UI hit targets first (tabs, buttons, search bar, scrollbar)
                        if let Some(h) = hits.iter().find(|h| h.contains(mx, my)).cloned() {
                            if h.id == "new_tab" {
                                let cwd_now = tabs[active_tab].active_pane().current_dir();
                                let th = top_chrome_height_px(
                                    cfg.is_easy(),
                                    cfg.helper_bar,
                                    search_open,
                                    scale,
                                );
                                let crect = (0, th, cur_w as i32, (cur_h as i32 - th).max(32));
                                let (nc, nr) = calc_pane_cols_rows(crect, cell_w, cell_h, scale);
                                if let Ok(np) = PtyPane::spawn(
                                    alloc_pane_id(),
                                    nc,
                                    nr,
                                    dark,
                                    cfg.scrollback_lines,
                                    Some(&cwd_now),
                                    None,
                                ) {
                                    let mut nt = Tab::new(np);
                                    layout_tab_panes(&mut nt, crect, cell_w, cell_h, scale);
                                    tabs.push(nt);
                                    active_tab = tabs.len() - 1;
                                    need_repaint = true;
                                }
                                continue;
                            }
                            if h.id == "split_h" || h.id == "split_v" {
                                let dir = if h.id == "split_h" {
                                    SplitDir::Horizontal
                                } else {
                                    SplitDir::Vertical
                                };
                                let cwd_now = tabs[active_tab].active_pane().current_dir();
                                let nid = alloc_pane_id();
                                if let Ok(np) = PtyPane::spawn(
                                    nid,
                                    40,
                                    20,
                                    dark,
                                    cfg.scrollback_lines,
                                    Some(&cwd_now),
                                    None,
                                ) {
                                    let target = tabs[active_tab].active_pane_id;
                                    tabs[active_tab].root.split_leaf(target, nid, dir);
                                    tabs[active_tab].panes.push(np);
                                    tabs[active_tab].active_pane_id = nid;
                                    relayout_all(
                                        &mut tabs,
                                        cur_w,
                                        cur_h,
                                        &cfg,
                                        search_open,
                                        cell_w,
                                        cell_h,
                                        scale,
                                    );
                                    need_repaint = true;
                                }
                                continue;
                            }
                            if h.id == "find" {
                                search_open = !search_open;
                                if !search_open {
                                    search_matches.clear();
                                }
                                relayout_all(
                                    &mut tabs,
                                    cur_w,
                                    cur_h,
                                    &cfg,
                                    search_open,
                                    cell_w,
                                    cell_h,
                                    scale,
                                );
                                need_repaint = true;
                                continue;
                            }
                            if h.id == "search_close" {
                                search_open = false;
                                search_matches.clear();
                                relayout_all(
                                    &mut tabs,
                                    cur_w,
                                    cur_h,
                                    &cfg,
                                    search_open,
                                    cell_w,
                                    cell_h,
                                    scale,
                                );
                                need_repaint = true;
                                continue;
                            }
                            if h.id == "search_case" {
                                search_case = !search_case;
                                recompute_search(
                                    tabs[active_tab].active_pane_mut(),
                                    &search_query,
                                    search_case,
                                    &mut search_matches,
                                    &mut search_idx,
                                );
                                need_repaint = true;
                                continue;
                            }
                            if h.id == "search_prev" && !search_matches.is_empty() {
                                search_idx = if search_idx == 0 {
                                    search_matches.len() - 1
                                } else {
                                    search_idx - 1
                                };
                                tabs[active_tab]
                                    .active_pane_mut()
                                    .grid
                                    .scroll_to_abs_row(search_matches[search_idx].abs_row);
                                need_repaint = true;
                                continue;
                            }
                            if h.id == "search_next" && !search_matches.is_empty() {
                                search_idx = (search_idx + 1) % search_matches.len();
                                tabs[active_tab]
                                    .active_pane_mut()
                                    .grid
                                    .scroll_to_abs_row(search_matches[search_idx].abs_row);
                                need_repaint = true;
                                continue;
                            }
                            if h.id == "toggle_mode" {
                                cfg.mode = if cfg.is_easy() {
                                    "standard".into()
                                } else {
                                    "easy".into()
                                };
                                let mut chg = Map::new();
                                chg.insert("mode".into(), json!(cfg.mode));
                                cfg.persist_changes(&cfg_path, chg);
                                relayout_all(
                                    &mut tabs,
                                    cur_w,
                                    cur_h,
                                    &cfg,
                                    search_open,
                                    cell_w,
                                    cell_h,
                                    scale,
                                );
                                need_repaint = true;
                                continue;
                            }
                            if h.id == "toggle_theme" {
                                // 1-Click White / Dark Mode flip!
                                cfg.theme = if dark {
                                    "light".into()
                                } else {
                                    "dark".into()
                                };
                                let mut chg = Map::new();
                                chg.insert("theme".into(), json!(cfg.theme));
                                cfg.persist_changes(&cfg_path, chg);
                                apply_theme_refresh(
                                    &cfg,
                                    theme_cache.snapshot(),
                                    &mut dark,
                                    &mut pal,
                                    &mut tabs,
                                    &mut text,
                                );
                                need_repaint = true;
                                continue;
                            }
                            if h.id == "cheatsheet" {
                                cheatsheet_open = !cheatsheet_open;
                                need_repaint = true;
                                continue;
                            }
                            if h.id == "cheatsheet_card" {
                                continue;
                            }
                            if h.id == "clear" {
                                tabs[active_tab].active_pane_mut().grid.clear_all();
                                tabs[active_tab].active_pane().write_bytes(b"\x0c");
                                need_repaint = true;
                                continue;
                            }
                            if h.id == "menu" {
                                let app_menu = vec![
                                    MenuItem::action("new_tab", i18n::tr("New Tab"))
                                        .with_shortcut("Ctrl+Shift+T"),
                                    MenuItem::action("split_h", i18n::tr("Split Horizontal"))
                                        .with_shortcut("Ctrl+Shift+O"),
                                    MenuItem::action("split_v", i18n::tr("Split Vertical"))
                                        .with_shortcut("Ctrl+Shift+E"),
                                    MenuItem::action("find", i18n::tr("Find in Scrollback"))
                                        .with_shortcut("Ctrl+F"),
                                    MenuItem::Separator,
                                    MenuItem::action(
                                        "toggle_mode",
                                        i18n::tr("Easy / Notepad Mode"),
                                    )
                                    .with_mark(if cfg.is_easy() {
                                        MenuMark::Check
                                    } else {
                                        MenuMark::None
                                    }),
                                    MenuItem::action(
                                        "toggle_theme",
                                        if dark {
                                            i18n::tr("Switch to White Mode")
                                        } else {
                                            i18n::tr("Switch to Dark Mode")
                                        },
                                    ),
                                    MenuItem::action(
                                        "toggle_helper",
                                        i18n::tr("Beginner Helper Bar"),
                                    )
                                    .with_mark(if cfg.helper_bar {
                                        MenuMark::Check
                                    } else {
                                        MenuMark::None
                                    }),
                                    MenuItem::action(
                                        "toggle_suggest",
                                        i18n::tr("Command Suggestions"),
                                    )
                                    .with_mark(if cfg.suggestions {
                                        MenuMark::Check
                                    } else {
                                        MenuMark::None
                                    }),
                                    MenuItem::Separator,
                                    MenuItem::action("clear", i18n::tr("Clear Screen")),
                                    MenuItem::action("zoom_in", i18n::tr("Zoom In"))
                                        .with_shortcut("Ctrl++"),
                                    MenuItem::action("zoom_out", i18n::tr("Zoom Out"))
                                        .with_shortcut("Ctrl+-"),
                                    MenuItem::action("zoom_reset", i18n::tr("Reset Zoom"))
                                        .with_shortcut("Ctrl+0"),
                                    MenuItem::Separator,
                                    MenuItem::action("preferences", i18n::tr("Preferences...")),
                                    MenuItem::action("about", i18n::tr("About Terminal")),
                                ];
                                if let Some(act) = context_menu::show_context_menu(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut icons,
                                    &app_menu,
                                    bp.root_x as i32,
                                    bp.root_y as i32,
                                    scale,
                                    None,
                                ) {
                                    match act.as_str() {
                                        "new_tab" => {
                                            let cwd_now = tabs[active_tab].active_pane().current_dir();
                                            let th = top_chrome_height_px(
                                                cfg.is_easy(),
                                                cfg.helper_bar,
                                                search_open,
                                                scale,
                                            );
                                            let crect =
                                                (0, th, cur_w as i32, (cur_h as i32 - th).max(32));
                                            let (nc, nr) =
                                                calc_pane_cols_rows(crect, cell_w, cell_h, scale);
                                            if let Ok(np) = PtyPane::spawn(
                                                alloc_pane_id(),
                                                nc,
                                                nr,
                                                dark,
                                                cfg.scrollback_lines,
                                                Some(&cwd_now),
                                                None,
                                            ) {
                                                let mut nt = Tab::new(np);
                                                layout_tab_panes(
                                                    &mut nt, crect, cell_w, cell_h, scale,
                                                );
                                                tabs.push(nt);
                                                active_tab = tabs.len() - 1;
                                            }
                                        }
                                        "split_h" | "split_v" => {
                                            let dir = if act == "split_h" {
                                                SplitDir::Horizontal
                                            } else {
                                                SplitDir::Vertical
                                            };
                                            let cwd_now = tabs[active_tab].active_pane().current_dir();
                                            let nid = alloc_pane_id();
                                            if let Ok(np) = PtyPane::spawn(
                                                nid,
                                                40,
                                                20,
                                                dark,
                                                cfg.scrollback_lines,
                                                Some(&cwd_now),
                                                None,
                                            ) {
                                                let target = tabs[active_tab].active_pane_id;
                                                tabs[active_tab].root.split_leaf(target, nid, dir);
                                                tabs[active_tab].panes.push(np);
                                                tabs[active_tab].active_pane_id = nid;
                                                relayout_all(
                                                    &mut tabs,
                                                    cur_w,
                                                    cur_h,
                                                    &cfg,
                                                    search_open,
                                                    cell_w,
                                                    cell_h,
                                                    scale,
                                                );
                                            }
                                        }
                                        "find" => {
                                            search_open = !search_open;
                                            relayout_all(
                                                &mut tabs,
                                                cur_w,
                                                cur_h,
                                                &cfg,
                                                search_open,
                                                cell_w,
                                                cell_h,
                                                scale,
                                            );
                                        }
                                        "toggle_mode" => {
                                            cfg.mode = if cfg.is_easy() {
                                                "standard".into()
                                            } else {
                                                "easy".into()
                                            };
                                            let mut chg = Map::new();
                                            chg.insert("mode".into(), json!(cfg.mode));
                                            cfg.persist_changes(&cfg_path, chg);
                                            relayout_all(
                                                &mut tabs,
                                                cur_w,
                                                cur_h,
                                                &cfg,
                                                search_open,
                                                cell_w,
                                                cell_h,
                                                scale,
                                            );
                                        }
                                        "toggle_theme" => {
                                            cfg.theme = if dark {
                                                "light".into()
                                            } else {
                                                "dark".into()
                                            };
                                            let mut chg = Map::new();
                                            chg.insert("theme".into(), json!(cfg.theme));
                                            cfg.persist_changes(&cfg_path, chg);
                                            apply_theme_refresh(
                                                &cfg,
                                                theme_cache.snapshot(),
                                                &mut dark,
                                                &mut pal,
                                                &mut tabs,
                                                &mut text,
                                            );
                                        }
                                        "toggle_helper" => {
                                            cfg.helper_bar = !cfg.helper_bar;
                                            if cfg.helper_bar && !cfg.is_easy() {
                                                cfg.mode = "easy".into();
                                            }
                                            let mut chg = Map::new();
                                            chg.insert("helper_bar".into(), json!(cfg.helper_bar));
                                            chg.insert("mode".into(), json!(cfg.mode));
                                            cfg.persist_changes(&cfg_path, chg);
                                            relayout_all(
                                                &mut tabs,
                                                cur_w,
                                                cur_h,
                                                &cfg,
                                                search_open,
                                                cell_w,
                                                cell_h,
                                                scale,
                                            );
                                        }
                                        "toggle_suggest" => {
                                            cfg.suggestions = !cfg.suggestions;
                                            let mut chg = Map::new();
                                            chg.insert("suggestions".into(), json!(cfg.suggestions));
                                            cfg.persist_changes(&cfg_path, chg);
                                        }
                                        "clear" => {
                                            tabs[active_tab].active_pane_mut().grid.clear_all();
                                            tabs[active_tab].active_pane().write_bytes(b"\x0c");
                                        }
                                        "zoom_in" | "zoom_out" | "zoom_reset" => {
                                            font_zoom = match act.as_str() {
                                                "zoom_in" => (font_zoom + 1).min(16),
                                                "zoom_out" => (font_zoom - 1).max(-5),
                                                _ => 0,
                                            };
                                            let (mpx, cw, ch, asc) = measure_mono_metrics(
                                                &mut text,
                                                eff_font_pt(&cfg, font_zoom),
                                                scale,
                                            );
                                            mono_px = mpx;
                                            cell_w = cw;
                                            cell_h = ch;
                                            ascent = asc;
                                            relayout_all(
                                                &mut tabs,
                                                cur_w,
                                                cur_h,
                                                &cfg,
                                                search_open,
                                                cell_w,
                                                cell_h,
                                                scale,
                                            );
                                        }
                                        "preferences" => {
                                            modal = TermModal::Preferences;
                                        }
                                        "about" => {
                                            modal = TermModal::About;
                                        }
                                        _ => {}
                                    }
                                }
                                need_repaint = true;
                                continue;
                            }
                            if let Some(ci) =
                                h.id.strip_prefix("close:").and_then(|n| n.parse::<usize>().ok())
                            {
                                if ci < tabs.len() {
                                    if cfg.confirm_close_running {
                                        if let Some(pname) = tabs[ci].panes.iter().find_map(|p| p.foreground_process_name()) {
                                            modal = TermModal::ConfirmClose { target: CloseTarget::Tab(ci), proc_name: pname };
                                            need_repaint = true;
                                            continue;
                                        }
                                    }
                                    tabs.remove(ci);
                                    if tabs.is_empty() {
                                        break;
                                    }
                                    active_tab = active_tab.min(tabs.len() - 1);
                                    need_repaint = true;
                                }
                                continue;
                            }
                            if let Some(ti) =
                                h.id.strip_prefix("tab:").and_then(|n| n.parse::<usize>().ok())
                            {
                                if ti < tabs.len() && ti != active_tab {
                                    active_tab = ti;
                                    need_repaint = true;
                                }
                                continue;
                            }
                            if let Some(pid) =
                                h.id.strip_prefix("sb:").and_then(|n| n.parse::<u64>().ok())
                            {
                                tabs[active_tab].active_pane_id = pid;
                                if let Some(p) = tabs[active_tab].pane_by_id_mut(pid) {
                                    let new_off = scrollbar_y_to_offset(p, my, scale);
                                    if p.grid.scroll_offset != new_off {
                                        p.grid.scroll_offset = new_off;
                                        need_repaint = true;
                                    }
                                    drag = DragMode::Scrollbar { pane_id: pid };
                                }
                                continue;
                            }
                            if h.id == "search_field" {
                                continue;
                            }
                        }

                        // Click inside a terminal pane -> Ctrl+Click URL, PTY mouse reporting, or selection!
                        if let Some(pid) = pane_at_point(&tabs[active_tab], mx, my) {
                            if tabs[active_tab].active_pane_id != pid {
                                tabs[active_tab].active_pane_id = pid;
                                need_repaint = true;
                            }
                            if let Some(p) = tabs[active_tab].pane_by_id_mut(pid) {
                                let (r, c) = point_to_cell(p, mx, my, cell_w, cell_h, scale);

                                // Ctrl+Left-Click: open plain URL or OSC 8 hyperlink under pointer!
                                if ctrl && !alt {
                                    if let Some(span) = p.grid.url_at(r, c) {
                                        open_url_detached(&span.url);
                                        continue;
                                    }
                                }

                                // PTY mouse reporting (when active AND Shift is NOT held!)
                                if p.grid.mouse_reporting_active() && !shift {
                                    if let Some(seq) = encode_mouse_event(
                                        0,
                                        c,
                                        r,
                                        true,
                                        p.grid.mouse_sgr,
                                        shift,
                                        alt,
                                        ctrl,
                                        false,
                                    ) {
                                        p.write_bytes(&seq);
                                    }
                                    drag = DragMode::PtyMouse {
                                        pane_id: pid,
                                        button: 1,
                                        last_cell: (r, c),
                                    };
                                    continue;
                                }

                                let now = Instant::now();
                                let same_spot = last_click_cell.is_some_and(|(lp, lr, lc)| {
                                    lp == pid && lr == r && lc.abs_diff(c) <= 1
                                });
                                if same_spot && now.duration_since(last_click_time) <= Duration::from_millis(400) {
                                    click_streak = (click_streak % 3) + 1;
                                } else {
                                    click_streak = 1;
                                }
                                last_click_time = now;
                                last_click_cell = Some((pid, r, c));

                                match click_streak {
                                    2 => {
                                        // Double-click: select word!
                                        let (ws, we) = p.grid.word_bounds_at(r, c);
                                        p.prompt_sel = None;
                                        p.sel_start = Some((r, ws));
                                        p.sel_end = Some((r, we));
                                        drag = DragMode::SelectWord {
                                            pane_id: pid,
                                            anchor_row: r,
                                            anchor_word: (ws, we),
                                        };
                                        need_repaint = true;
                                    }
                                    3 => {
                                        // Triple-click: select entire line!
                                        let (ls, le) = p.grid.line_bounds_at(r);
                                        p.prompt_sel = None;
                                        p.sel_start = Some((r, ls));
                                        p.sel_end = Some((r, le));
                                        drag = DragMode::SelectLine {
                                            pane_id: pid,
                                            anchor_row: r,
                                        };
                                        need_repaint = true;
                                    }
                                    _ => {
                                        // Single-click: clear old selection (only repaint if one existed),
                                        // wait for actual motion before highlighting a selection!
                                        if p.clear_selection() {
                                            need_repaint = true;
                                        }
                                        drag = DragMode::SelectChar {
                                            pane_id: pid,
                                            anchor: (r, c),
                                            moved: false,
                                        };
                                    }
                                }
                            }
                        }
                    }
                }
                Event::MotionNotify(mn) => {
                    pending_motion = Some((mn.event_x as i32, mn.event_y as i32, mn.state));
                }
                Event::ButtonRelease(br) => {
                    if let DragMode::PtyMouse {
                        pane_id, button, ..
                    } = drag
                    {
                        if br.detail == button {
                            drag = DragMode::None;
                            if let Some(p) = tabs[active_tab].pane_by_id(pane_id) {
                                if p.grid.mouse_reporting_active() {
                                    let (r, c) = point_to_cell(
                                        p,
                                        br.event_x as i32,
                                        br.event_y as i32,
                                        cell_w,
                                        cell_h,
                                        scale,
                                    );
                                    let btn_code = button.saturating_sub(1).min(2);
                                    if let Some(seq) = encode_mouse_event(
                                        btn_code,
                                        c,
                                        r,
                                        false,
                                        p.grid.mouse_sgr,
                                        br.state.contains(KeyButMask::SHIFT),
                                        br.state.contains(KeyButMask::MOD1),
                                        br.state.contains(KeyButMask::CONTROL),
                                        false,
                                    ) {
                                        p.write_bytes(&seq);
                                    }
                                }
                            }
                            continue;
                        }
                    }
                    if br.detail != 1 {
                        continue;
                    }
                    let prev_drag = drag;
                    drag = DragMode::None;
                    match prev_drag {
                        DragMode::SelectChar {
                            pane_id,
                            anchor: (r, c),
                            moved: false,
                        } => {
                            // Easy Mode click-on-prompt-line cursor positioning!
                            if cfg.is_easy() {
                                if let Some(p) = tabs[active_tab].pane_by_id(pane_id) {
                                    if let Some((cur_row, pstart, line_end)) = p.prompt_edit_info()
                                    {
                                        if r == cur_row && c >= pstart && c <= line_end {
                                            let target_col = c;
                                            let cur_col = p.grid.cur_col;
                                            if target_col < cur_col {
                                                let steps = cur_col - target_col;
                                                let seq = b"\x1b[D".repeat(steps.min(256));
                                                p.write_bytes(&seq);
                                            } else if target_col > cur_col {
                                                let steps = target_col - cur_col;
                                                let seq = b"\x1b[C".repeat(steps.min(256));
                                                p.write_bytes(&seq);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        DragMode::SelectChar {
                            pane_id,
                            moved: true,
                            ..
                        }
                        | DragMode::SelectWord { pane_id, .. }
                        | DragMode::SelectLine { pane_id, .. } => {
                            // Sync PRIMARY selection on finished mouse drag (if non-empty)
                            if let Some(p) = tabs[active_tab].pane_by_id(pane_id) {
                                let txt = p.selected_text();
                                if !txt.is_empty() && enable_primary_paste {
                                    clip.set_primary(&conn, win, txt);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Event::KeyRelease(kr) => {
                    let g0 = pkeys.group0_keysym(kr.detail);
                    if g0 == XK_CONTROL_L || g0 == XK_CONTROL_R {
                        if let Some((mx, my)) = last_mouse_pos {
                            if update_hover_url_and_cursor(
                                mx,
                                my,
                                false,
                                &tabs[active_tab],
                                &hits,
                                &mut hovered_url,
                                &mut cursors,
                                &conn,
                                win,
                                cell_w,
                                cell_h,
                                scale,
                            ) {
                                need_repaint = true;
                            }
                        } else if hovered_url.take().is_some() {
                            need_repaint = true;
                        }
                    }
                }
                Event::KeyPress(e) => {
                    let ctrl = e.state.contains(KeyButMask::CONTROL);
                    let shift = e.state.contains(KeyButMask::SHIFT);
                    let alt = e.state.contains(KeyButMask::MOD1);
                    let g0 = pkeys.group0_keysym(e.detail);
                    let ks = keymap.lookup_with_level3(e.detail, e.state.bits(), level3_mask);

                    // Update Ctrl hover URL & hand cursor immediately when Control is pressed!
                    if g0 == XK_CONTROL_L || g0 == XK_CONTROL_R {
                        if let Some((mx, my)) = last_mouse_pos {
                            if update_hover_url_and_cursor(
                                mx,
                                my,
                                true,
                                &tabs[active_tab],
                                &hits,
                                &mut hovered_url,
                                &mut cursors,
                                &conn,
                                win,
                                cell_w,
                                cell_h,
                                scale,
                            ) {
                                need_repaint = true;
                            }
                        }
                        continue;
                    }

                    // Ignore bare modifier keys (Shift/Ctrl/Alt/Super/Caps/ISO_Level3) so pressing
                    // Ctrl before C never clears the active text selection!
                    if (0xffe1..=0xffee).contains(&g0) || g0 == 0xfe03 || g0 == 0xff7e {
                        continue;
                    }

                    cursor_blink_on = true;
                    last_blink_toggle = Instant::now();
                    last_input = Instant::now();

                    // Active modal keyboard handling (Esc cancels, Enter confirms/closes)
                    if !matches!(modal, TermModal::None) {
                        if g0 == XK_ESCAPE {
                            modal = TermModal::None;
                            need_repaint = true;
                        } else if matches!(g0, XK_RETURN | XK_KP_ENTER) {
                            match std::mem::take(&mut modal) {
                                TermModal::SafePaste(chk) => {
                                    let pane = tabs[active_tab].active_pane_mut();
                                    if cfg.is_easy() {
                                        pane.delete_prompt_selection_with_suffix(&[]);
                                    }
                                    pane.write_paste(&chk.text);
                                }
                                TermModal::ConfirmClose { target, .. } => match target {
                                    CloseTarget::Window => STOP.store(true, Ordering::SeqCst),
                                    CloseTarget::Tab(idx) => {
                                        if idx < tabs.len() {
                                            tabs.remove(idx);
                                            if tabs.is_empty() {
                                                STOP.store(true, Ordering::SeqCst);
                                            } else {
                                                active_tab = active_tab.min(tabs.len() - 1);
                                            }
                                        }
                                    }
                                },
                                _ => {}
                            }
                            need_repaint = true;
                        }
                        continue;
                    }

                    // Dismiss cheatsheet on Esc
                    if cheatsheet_open && g0 == XK_ESCAPE {
                        cheatsheet_open = false;
                        need_repaint = true;
                        continue;
                    }

                    // Ctrl+Space: force-open / toggle interactive SuggestionPopup
                    if ctrl && !alt && !shift && g0 == 0x0020 && cfg.suggestions {
                        if suggestion_popup.open {
                            suggestion_popup.dismiss();
                        } else {
                            let pane = tabs[active_tab].active_pane();
                            let cwd_now = pane.current_dir();
                            let typed = pane.current_typed_command();
                            suggestion_popup.force_open(typed.as_deref(), &suggester, &cwd_now);
                        }
                        need_repaint = true;
                        continue;
                    }

                    // SuggestionPopup keyboard navigation (Up/Down/Tab/Esc when open!)
                    if suggestion_popup.open && !ctrl && !alt && !shift && !search_open {
                        if g0 == XK_DOWN {
                            suggestion_popup.move_sel(1);
                            need_repaint = true;
                            continue;
                        }
                        if g0 == XK_UP {
                            suggestion_popup.move_sel(-1);
                            need_repaint = true;
                            continue;
                        }
                        if g0 == XK_TAB {
                            if let Some(suf) = suggestion_popup.selected_suffix().map(ToOwned::to_owned) {
                                if !has_control_chars(&suf) {
                                    tabs[active_tab].active_pane().write_bytes(suf.as_bytes());
                                }
                                suggestion_popup.clear();
                                need_repaint = true;
                                continue;
                            }
                        }
                        if g0 == XK_ESCAPE {
                            suggestion_popup.dismiss();
                            need_repaint = true;
                            continue;
                        }
                    }

                    // Inline search bar key handling when open
                    if search_open {
                        match g0 {
                            XK_ESCAPE => {
                                search_open = false;
                                search_matches.clear();
                                relayout_all(
                                    &mut tabs,
                                    cur_w,
                                    cur_h,
                                    &cfg,
                                    search_open,
                                    cell_w,
                                    cell_h,
                                    scale,
                                );
                                need_repaint = true;
                                continue;
                            }
                            XK_RETURN | XK_KP_ENTER => {
                                if !search_matches.is_empty() {
                                    if shift {
                                        search_idx = if search_idx == 0 {
                                            search_matches.len() - 1
                                        } else {
                                            search_idx - 1
                                        };
                                    } else {
                                        search_idx = (search_idx + 1) % search_matches.len();
                                    }
                                    tabs[active_tab]
                                        .active_pane_mut()
                                        .grid
                                        .scroll_to_abs_row(search_matches[search_idx].abs_row);
                                    need_repaint = true;
                                }
                                continue;
                            }
                            XK_BACKSPACE => {
                                search_query.pop();
                                recompute_search(
                                    tabs[active_tab].active_pane_mut(),
                                    &search_query,
                                    search_case,
                                    &mut search_matches,
                                    &mut search_idx,
                                );
                                need_repaint = true;
                                continue;
                            }
                            _ if !ctrl && !alt => {
                                if let Some(ch) = keysym_to_char(ks) {
                                    search_query.push(ch);
                                    recompute_search(
                                        tabs[active_tab].active_pane_mut(),
                                        &search_query,
                                        search_case,
                                        &mut search_matches,
                                        &mut search_idx,
                                    );
                                    need_repaint = true;
                                    continue;
                                }
                            }
                            _ => {}
                        }
                    }

                    // F11: Toggle Fullscreen via _NET_WM_STATE_FULLSCREEN
                    if g0 == XK_F11 && !ctrl && !alt && !shift {
                        fullscreen = !fullscreen;
                        send_fullscreen_toggle(
                            &conn,
                            root,
                            win,
                            geom_atoms.net_wm_state,
                            net_wm_state_fullscreen,
                        );
                        need_repaint = true;
                        continue;
                    }

                    // Shift+Insert: standard Linux terminal paste (PRIMARY if enabled else CLIPBOARD)
                    if shift && !ctrl && !alt && g0 == XK_INSERT {
                        if let Some(pasted) = clip.request_paste(&conn, win, enable_primary_paste) {
                            if cfg.is_easy() && cfg.safe_paste_warn {
                                let chk = inspect_paste(&pasted);
                                if chk.needs_confirm {
                                    modal = TermModal::SafePaste(chk);
                                    need_repaint = true;
                                    continue;
                                }
                            }
                            let pane = tabs[active_tab].active_pane_mut();
                            if cfg.is_easy() {
                                pane.delete_prompt_selection_with_suffix(&[]);
                            }
                            pane.write_paste(&pasted);
                            need_repaint = true;
                        }
                        continue;
                    }

                    // Alt+1..9 / Alt+0: direct tab jump when multiple tabs exist (passes to PTY on single tab!)
                    if alt && !ctrl && !shift && tabs.len() > 1 {
                        if (b'1' as u32..=b'9' as u32).contains(&g0) {
                            let idx = (g0 - b'1' as u32) as usize;
                            if idx < tabs.len() && idx != active_tab {
                                active_tab = idx;
                                need_repaint = true;
                            }
                            continue;
                        }
                        if g0 == b'0' as u32 {
                            let last = tabs.len() - 1;
                            if last != active_tab {
                                active_tab = last;
                                need_repaint = true;
                            }
                            continue;
                        }
                    }

                    // Alt+Shift+Arrows: spatial split-pane navigation when tab has splits!
                    if alt
                        && shift
                        && !ctrl
                        && tabs[active_tab].panes.len() > 1
                        && matches!(g0, XK_LEFT | XK_RIGHT | XK_UP | XK_DOWN)
                    {
                        let dir = match g0 {
                            XK_LEFT => NavDir::Left,
                            XK_RIGHT => NavDir::Right,
                            XK_UP => NavDir::Up,
                            _ => NavDir::Down,
                        };
                        if tabs[active_tab].focus_pane_direction(dir) {
                            need_repaint = true;
                        }
                        continue;
                    }

                    // Shift+PageUp / Shift+PageDown scrollback
                    if shift && !ctrl && !alt && (g0 == XK_PAGE_UP || g0 == XK_PAGE_DOWN) {
                        let pane = tabs[active_tab].active_pane_mut();
                        if !pane.grid.alt_screen {
                            let step = pane.grid.rows.saturating_sub(2).max(1);
                            let max_s = pane.grid.scrollback.len();
                            if g0 == XK_PAGE_UP {
                                pane.grid.scroll_offset = (pane.grid.scroll_offset + step).min(max_s);
                            } else {
                                pane.grid.scroll_offset = pane.grid.scroll_offset.saturating_sub(step);
                            }
                            need_repaint = true;
                            continue;
                        }
                    }

                    // Window / Tab / Split / Zoom / Hardened Linux physical shortcuts (US + Ukrainian safe via g0!)
                    if ctrl && !alt {
                        // Zoom controls
                        if g0 == b'+' as u32 || g0 == b'=' as u32 || g0 == XK_KP_ADD {
                            font_zoom = (font_zoom + 1).min(16);
                            let (mpx, cw, ch, asc) =
                                measure_mono_metrics(&mut text, eff_font_pt(&cfg, font_zoom), scale);
                            mono_px = mpx;
                            cell_w = cw;
                            cell_h = ch;
                            ascent = asc;
                            relayout_all(
                                &mut tabs, cur_w, cur_h, &cfg, search_open, cell_w, cell_h, scale,
                            );
                            need_repaint = true;
                            continue;
                        }
                        if g0 == b'-' as u32 || g0 == XK_KP_SUBTRACT {
                            font_zoom = (font_zoom - 1).max(-5);
                            let (mpx, cw, ch, asc) =
                                measure_mono_metrics(&mut text, eff_font_pt(&cfg, font_zoom), scale);
                            mono_px = mpx;
                            cell_w = cw;
                            cell_h = ch;
                            ascent = asc;
                            relayout_all(
                                &mut tabs, cur_w, cur_h, &cfg, search_open, cell_w, cell_h, scale,
                            );
                            need_repaint = true;
                            continue;
                        }
                        if g0 == b'0' as u32 || g0 == XK_KP_0 {
                            font_zoom = 0;
                            let (mpx, cw, ch, asc) =
                                measure_mono_metrics(&mut text, eff_font_pt(&cfg, font_zoom), scale);
                            mono_px = mpx;
                            cell_w = cw;
                            cell_h = ch;
                            ascent = asc;
                            relayout_all(
                                &mut tabs, cur_w, cur_h, &cfg, search_open, cell_w, cell_h, scale,
                            );
                            need_repaint = true;
                            continue;
                        }

                        if shift {
                            if g0 == b't' as u32 || g0 == b'T' as u32 {
                                let cwd_now = tabs[active_tab].active_pane().current_dir();
                                let th = top_chrome_height_px(
                                    cfg.is_easy(),
                                    cfg.helper_bar,
                                    search_open,
                                    scale,
                                );
                                let crect = (0, th, cur_w as i32, (cur_h as i32 - th).max(32));
                                let (nc, nr) = calc_pane_cols_rows(crect, cell_w, cell_h, scale);
                                if let Ok(np) = PtyPane::spawn(
                                    alloc_pane_id(),
                                    nc,
                                    nr,
                                    dark,
                                    cfg.scrollback_lines,
                                    Some(&cwd_now),
                                    None,
                                ) {
                                    let mut nt = Tab::new(np);
                                    layout_tab_panes(&mut nt, crect, cell_w, cell_h, scale);
                                    tabs.push(nt);
                                    active_tab = tabs.len() - 1;
                                    need_repaint = true;
                                }
                                continue;
                            }
                            if g0 == b'n' as u32 || g0 == b'N' as u32 {
                                let cwd_now = tabs[active_tab].active_pane().current_dir();
                                spawn_new_window(&cwd_now);
                                continue;
                            }
                            if g0 == b'q' as u32 || g0 == b'Q' as u32 {
                                if cfg.confirm_close_running {
                                    let busy = tabs
                                        .iter()
                                        .flat_map(|t| t.panes.iter())
                                        .find_map(|p| p.foreground_process_name());
                                    if let Some(pname) = busy {
                                        modal = TermModal::ConfirmClose {
                                            target: CloseTarget::Window,
                                            proc_name: pname,
                                        };
                                        need_repaint = true;
                                        continue;
                                    }
                                }
                                STOP.store(true, Ordering::SeqCst);
                                break;
                            }
                            if g0 == b'w' as u32 || g0 == b'W' as u32 {
                                if cfg.confirm_close_running {
                                    if let Some(pname) = tabs[active_tab]
                                        .panes
                                        .iter()
                                        .find_map(|p| p.foreground_process_name())
                                    {
                                        modal = TermModal::ConfirmClose {
                                            target: CloseTarget::Tab(active_tab),
                                            proc_name: pname,
                                        };
                                        need_repaint = true;
                                        continue;
                                    }
                                }
                                tabs.remove(active_tab);
                                if tabs.is_empty() {
                                    break;
                                }
                                active_tab = active_tab.min(tabs.len() - 1);
                                need_repaint = true;
                                continue;
                            }
                            if g0 == b'k' as u32 || g0 == b'K' as u32 {
                                // Clear screen AND clear scrollback buffer!
                                let p = tabs[active_tab].active_pane_mut();
                                p.grid.feed(b"\x1b[3J\x1b[2J\x1b[H");
                                p.grid.scrollback.clear();
                                p.grid.scroll_offset = 0;
                                p.clear_selection();
                                if !p.grid.alt_screen && !p.has_foreground_child() {
                                    p.write_bytes(b"\x0c");
                                }
                                need_repaint = true;
                                continue;
                            }
                            if g0 == b'r' as u32 || g0 == b'R' as u32 {
                                // Hard Reset terminal state (RIS)!
                                let p = tabs[active_tab].active_pane_mut();
                                p.grid.hard_reset();
                                p.clear_selection();
                                if !p.has_foreground_child() {
                                    p.write_bytes(b"\x0c");
                                }
                                need_repaint = true;
                                continue;
                            }
                            if g0 == b'o' as u32 || g0 == b'O' as u32 {
                                let cwd_now = tabs[active_tab].active_pane().current_dir();
                                let nid = alloc_pane_id();
                                if let Ok(np) = PtyPane::spawn(
                                    nid,
                                    40,
                                    20,
                                    dark,
                                    cfg.scrollback_lines,
                                    Some(&cwd_now),
                                    None,
                                ) {
                                    let target = tabs[active_tab].active_pane_id;
                                    tabs[active_tab]
                                        .root
                                        .split_leaf(target, nid, SplitDir::Horizontal);
                                    tabs[active_tab].panes.push(np);
                                    tabs[active_tab].active_pane_id = nid;
                                    relayout_all(
                                        &mut tabs,
                                        cur_w,
                                        cur_h,
                                        &cfg,
                                        search_open,
                                        cell_w,
                                        cell_h,
                                        scale,
                                    );
                                    need_repaint = true;
                                }
                                continue;
                            }
                            if g0 == b'e' as u32 || g0 == b'E' as u32 {
                                let cwd_now = tabs[active_tab].active_pane().current_dir();
                                let nid = alloc_pane_id();
                                if let Ok(np) = PtyPane::spawn(
                                    nid,
                                    40,
                                    20,
                                    dark,
                                    cfg.scrollback_lines,
                                    Some(&cwd_now),
                                    None,
                                ) {
                                    let target = tabs[active_tab].active_pane_id;
                                    tabs[active_tab]
                                        .root
                                        .split_leaf(target, nid, SplitDir::Vertical);
                                    tabs[active_tab].panes.push(np);
                                    tabs[active_tab].active_pane_id = nid;
                                    relayout_all(
                                        &mut tabs,
                                        cur_w,
                                        cur_h,
                                        &cfg,
                                        search_open,
                                        cell_w,
                                        cell_h,
                                        scale,
                                    );
                                    need_repaint = true;
                                }
                                continue;
                            }
                            if g0 == b'f' as u32 || g0 == b'F' as u32 {
                                search_open = !search_open;
                                relayout_all(
                                    &mut tabs,
                                    cur_w,
                                    cur_h,
                                    &cfg,
                                    search_open,
                                    cell_w,
                                    cell_h,
                                    scale,
                                );
                                need_repaint = true;
                                continue;
                            }
                            if g0 == b'c' as u32 || g0 == b'C' as u32 {
                                let sel = tabs[active_tab].active_pane().selected_text();
                                if !sel.is_empty() {
                                    clip.set_clipboard(&conn, win, sel);
                                }
                                continue;
                            }
                            if g0 == b'v' as u32 || g0 == b'V' as u32 {
                                if let Some(pasted) = clip.request_paste(&conn, win, false) {
                                    if cfg.is_easy() && cfg.safe_paste_warn {
                                        let chk = inspect_paste(&pasted);
                                        if chk.needs_confirm {
                                            modal = TermModal::SafePaste(chk);
                                            need_repaint = true;
                                            continue;
                                        }
                                    }
                                    let pane = tabs[active_tab].active_pane_mut();
                                    if cfg.is_easy() {
                                        pane.delete_prompt_selection_with_suffix(&[]);
                                    }
                                    pane.write_paste(&pasted);
                                    need_repaint = true;
                                }
                                continue;
                            }
                            // Ctrl+Shift+Up/Down: spatial split-pane navigation
                            if matches!(g0, XK_UP | XK_DOWN) && tabs[active_tab].panes.len() > 1 {
                                let dir = if g0 == XK_UP {
                                    NavDir::Up
                                } else {
                                    NavDir::Down
                                };
                                if tabs[active_tab].focus_pane_direction(dir) {
                                    need_repaint = true;
                                }
                                continue;
                            }
                            // Ctrl+Shift+Left/Right: word-select on prompt line in Easy Mode (single pane or active prompt_sel),
                            // OR spatial split-pane navigation when tab has splits!
                            if matches!(g0, XK_LEFT | XK_RIGHT) {
                                let has_splits = tabs[active_tab].panes.len() > 1;
                                let want_prompt_word_sel = cfg.is_easy()
                                    && (!has_splits
                                        || tabs[active_tab].active_pane().prompt_sel.is_some())
                                    && tabs[active_tab].active_pane().prompt_edit_info().is_some();
                                if want_prompt_word_sel {
                                    let p = tabs[active_tab].active_pane_mut();
                                    if let Some((cur_row, pstart, line_end)) = p.prompt_edit_info()
                                    {
                                        let (anchor, cur_active) = match p.prompt_sel {
                                            Some(ps) if ps.row == cur_row => (ps.anchor, ps.active),
                                            _ => (
                                                p.grid.cur_col.clamp(pstart, line_end),
                                                p.grid.cur_col.clamp(pstart, line_end),
                                            ),
                                        };
                                        let next_active = if g0 == XK_LEFT {
                                            p.word_step_left(pstart, cur_active)
                                        } else {
                                            p.word_step_right(line_end, cur_active)
                                        };
                                        p.set_prompt_selection(cur_row, anchor, next_active);
                                        need_repaint = true;
                                        continue;
                                    }
                                } else if has_splits {
                                    let dir = if g0 == XK_LEFT {
                                        NavDir::Left
                                    } else {
                                        NavDir::Right
                                    };
                                    if tabs[active_tab].focus_pane_direction(dir) {
                                        need_repaint = true;
                                    }
                                    continue;
                                }
                            }
                        } else {
                            // Ctrl (without Shift)
                            if g0 == XK_TAB {
                                if tabs[active_tab].panes.len() > 1 {
                                    tabs[active_tab].cycle_pane();
                                } else if tabs.len() > 1 {
                                    active_tab = (active_tab + 1) % tabs.len();
                                }
                                need_repaint = true;
                                continue;
                            }
                            if g0 == XK_PAGE_UP && tabs.len() > 1 {
                                active_tab = if active_tab == 0 {
                                    tabs.len() - 1
                                } else {
                                    active_tab - 1
                                };
                                need_repaint = true;
                                continue;
                            }
                            if g0 == XK_PAGE_DOWN && tabs.len() > 1 {
                                active_tab = (active_tab + 1) % tabs.len();
                                need_repaint = true;
                                continue;
                            }

                            // Easy Mode editing shortcuts — STRICT auto-disengage inside alt_screen OR foreground child!
                            let easy_at_prompt = cfg.is_easy()
                                && !tabs[active_tab].active_pane().grid.alt_screen
                                && !tabs[active_tab].active_pane().has_foreground_child();
                            if easy_at_prompt {
                                if g0 == b'f' as u32 || g0 == b'F' as u32 {
                                    search_open = !search_open;
                                    relayout_all(
                                        &mut tabs,
                                        cur_w,
                                        cur_h,
                                        &cfg,
                                        search_open,
                                        cell_w,
                                        cell_h,
                                        scale,
                                    );
                                    need_repaint = true;
                                    continue;
                                }
                                if g0 == b'c' as u32 || g0 == b'C' as u32 {
                                    let sel = tabs[active_tab].active_pane().selected_text();
                                    if !sel.is_empty() {
                                        clip.set_clipboard(&conn, win, sel);
                                        tabs[active_tab].active_pane_mut().clear_selection();
                                        need_repaint = true;
                                    } else {
                                        tabs[active_tab].active_pane().write_bytes(&[0x03]);
                                    }
                                    continue;
                                }
                                if g0 == b'x' as u32 || g0 == b'X' as u32 {
                                    let p = tabs[active_tab].active_pane_mut();
                                    if p.active_prompt_span().is_some() {
                                        let sel = p.selected_text();
                                        if !sel.is_empty() {
                                            clip.set_clipboard(&conn, win, sel);
                                        }
                                        p.delete_prompt_selection_with_suffix(&[]);
                                        need_repaint = true;
                                        continue;
                                    }
                                    // No prompt selection -> pass Ctrl+X (\x18) through to shell
                                }
                                if g0 == b'v' as u32 || g0 == b'V' as u32 {
                                    if let Some(pasted) = clip.request_paste(&conn, win, false) {
                                        if cfg.safe_paste_warn {
                                            let chk = inspect_paste(&pasted);
                                            if chk.needs_confirm {
                                                modal = TermModal::SafePaste(chk);
                                                need_repaint = true;
                                                continue;
                                            }
                                        }
                                        let p = tabs[active_tab].active_pane_mut();
                                        p.delete_prompt_selection_with_suffix(&[]);
                                        p.write_paste(&pasted);
                                        need_repaint = true;
                                    }
                                    continue;
                                }
                                if g0 == b'a' as u32 || g0 == b'A' as u32 {
                                    let p = tabs[active_tab].active_pane_mut();
                                    if let Some((cur_row, pstart, line_end)) = p.prompt_edit_info()
                                    {
                                        if pstart < line_end {
                                            p.set_prompt_selection(cur_row, pstart, line_end);
                                        } else {
                                            p.select_all();
                                        }
                                    } else {
                                        p.select_all();
                                    }
                                    need_repaint = true;
                                    continue;
                                }
                                if g0 == b'z' as u32 || g0 == b'Z' as u32 {
                                    // Readline Undo (Ctrl+_) at interactive shell prompt!
                                    let p = tabs[active_tab].active_pane_mut();
                                    p.clear_selection();
                                    p.write_bytes(&[0x1f]);
                                    need_repaint = true;
                                    continue;
                                }
                                if g0 == XK_BACKSPACE {
                                    let p = tabs[active_tab].active_pane_mut();
                                    p.clear_selection();
                                    p.write_bytes(&[0x17]);
                                    continue;
                                }
                                if g0 == XK_DELETE {
                                    let p = tabs[active_tab].active_pane_mut();
                                    p.clear_selection();
                                    p.write_bytes(b"\x1bd");
                                    continue;
                                }
                                if g0 == XK_LEFT {
                                    let p = tabs[active_tab].active_pane_mut();
                                    p.clear_selection();
                                    p.write_bytes(b"\x1b[1;5D");
                                    continue;
                                }
                                if g0 == XK_RIGHT {
                                    let p = tabs[active_tab].active_pane_mut();
                                    p.clear_selection();
                                    p.write_bytes(b"\x1b[1;5C");
                                    continue;
                                }
                            }
                        }
                    }

                    // Shift+Left/Right/Home/End: Easy Mode prompt-line selection OR Standard scrollback jump!
                    if shift
                        && !ctrl
                        && !alt
                        && matches!(g0, XK_LEFT | XK_RIGHT | XK_HOME | XK_END)
                    {
                        let p = tabs[active_tab].active_pane_mut();
                        if cfg.is_easy() {
                            if let Some((cur_row, pstart, line_end)) = p.prompt_edit_info() {
                                let (anchor, cur_active) = match p.prompt_sel {
                                    Some(ps) if ps.row == cur_row => (ps.anchor, ps.active),
                                    _ => (
                                        p.grid.cur_col.clamp(pstart, line_end),
                                        p.grid.cur_col.clamp(pstart, line_end),
                                    ),
                                };
                                let next_active = match g0 {
                                    XK_LEFT => cur_active.saturating_sub(1).max(pstart),
                                    XK_RIGHT => (cur_active + 1).min(line_end),
                                    XK_HOME => pstart,
                                    XK_END => line_end,
                                    _ => cur_active,
                                };
                                p.set_prompt_selection(cur_row, anchor, next_active);
                                need_repaint = true;
                                continue;
                            }
                        }
                        // Standard Linux Shift+Home / Shift+End scrollback top / bottom (when not in alt_screen)
                        if matches!(g0, XK_HOME | XK_END) && !p.grid.alt_screen {
                            let new_off = if g0 == XK_HOME {
                                p.grid.scrollback.len()
                            } else {
                                0
                            };
                            if p.grid.scroll_offset != new_off {
                                p.grid.scroll_offset = new_off;
                                need_repaint = true;
                            }
                            continue;
                        }
                    }

                    // Jump back to live bottom on normal typing
                    let pane = tabs[active_tab].active_pane_mut();
                    if pane.grid.scroll_offset != 0 {
                        pane.grid.scroll_offset = 0;
                        need_repaint = true;
                    }

                    // Easy Mode active prompt-line selection editing:
                    // Backspace/Delete deletes selected span, Left/Right collapses to span edge,
                    // ANY printable character replaces the selected span immediately!
                    if cfg.is_easy() && !ctrl && !alt {
                        if let Some((_, _, sel_start, sel_end)) = pane.active_prompt_span() {
                            match g0 {
                                XK_BACKSPACE | XK_DELETE => {
                                    pane.delete_prompt_selection_with_suffix(&[]);
                                    need_repaint = true;
                                    continue;
                                }
                                XK_LEFT | XK_RIGHT if !shift => {
                                    let target = if g0 == XK_LEFT { sel_start } else { sel_end };
                                    let cur_col = pane.grid.cur_col;
                                    pane.clear_selection();
                                    if target < cur_col {
                                        let seq = b"\x1b[D".repeat((cur_col - target).min(256));
                                        pane.write_bytes(&seq);
                                    } else if target > cur_col {
                                        let seq = b"\x1b[C".repeat((target - cur_col).min(256));
                                        pane.write_bytes(&seq);
                                    }
                                    need_repaint = true;
                                    continue;
                                }
                                _ => {
                                    if let Some(ch) = keysym_to_char(ks) {
                                        let mut utf8 = [0u8; 4];
                                        let encoded = ch.encode_utf8(&mut utf8).as_bytes();
                                        pane.delete_prompt_selection_with_suffix(encoded);
                                        need_repaint = true;
                                        continue;
                                    }
                                }
                            }
                        }
                    }

                    // R26 Ghost-Text: Esc dismisses, Right / End accepts!
                    if !ctrl && !alt && !shift {
                        if g0 == XK_ESCAPE {
                            if pane
                                .compute_ghost(&suggester, cfg.suggestions, false)
                                .is_some()
                            {
                                let prefix = pane.grid.current_line_prefix();
                                if let Some(typed) = LocalSuggester::extract_typed_command(
                                    &prefix,
                                    pane.grid.osc133_at_prompt,
                                    pane.grid.osc133_prompt_col,
                                ) {
                                    pane.dismissed_ghost_for = Some(typed.to_string());
                                    need_repaint = true;
                                    continue;
                                }
                            }
                        } else if matches!(g0, XK_RIGHT | XK_END) {
                            if let Some(ghost) =
                                pane.compute_ghost(&suggester, cfg.suggestions, false)
                            {
                                pane.dismissed_ghost_for = None;
                                if !has_control_chars(&ghost) {
                                    pane.write_bytes(ghost.as_bytes());
                                }
                                continue;
                            }
                        } else if matches!(g0, XK_RETURN | XK_KP_ENTER) {
                            // Record command into R26 session history!
                            let prefix = pane.grid.current_line_prefix();
                            if let Some(typed) = LocalSuggester::extract_typed_command(
                                &prefix,
                                pane.grid.osc133_at_prompt,
                                pane.grid.osc133_prompt_col,
                            ) {
                                suggester.record_session_command(typed);
                            }
                            pane.dismissed_ghost_for = None;
                        }
                    }

                    // Clear selection on typing
                    if pane.clear_selection() {
                        need_repaint = true;
                    }

                    // Translate key to PTY bytes (with full xterm modifier params, DECCKM, Alt, UTF-8/Ukrainian!)
                    let app_ck = pane.grid.app_cursor_keys;
                    if let Some(b) = encode_pty_key(g0, ks, app_ck, shift, alt, ctrl) {
                        pane.write_bytes(&b);
                    }
                }
                _ => {}
            }
        }

        if verify_restore_needed {
            geom_tracker.maybe_verify_restore(&conn, win, root, &geom_atoms);
        }
        if geom_check_needed {
            if let Some(q) = query_window_geometry(&conn, win, root, &geom_atoms) {
                geom_tracker.record_queried(q);
            }
        }
        geom_tracker.tick_debounce();

        // Apply coalesced resize (at most once per frame!)
        if let Some((nw, nh)) = pending_resize.take() {
            cur_w = nw;
            cur_h = nh;
            surface.ensure_size(&conn, cur_w, cur_h);
            relayout_all(
                &mut tabs,
                cur_w,
                cur_h,
                &cfg,
                search_open,
                cell_w,
                cell_h,
                scale,
            );
            need_repaint = true;
        }

        // Apply coalesced MotionNotify (ONLY sets need_repaint if cell or hover ACTUALLY changed!)
        if let Some((mx, my, mstate)) = pending_motion.take() {
            last_mouse_pos = Some((mx, my));
            if handle_motion(
                mx,
                my,
                mstate,
                &mut drag,
                &mut tabs[active_tab],
                &hits,
                &mut hovered_id,
                &mut hovered_url,
                &mut last_pty_hover_cell,
                &mut cursors,
                &conn,
                win,
                cell_w,
                cell_h,
                scale,
            ) {
                need_repaint = true;
            }
        }

        if STOP.load(Ordering::SeqCst) || tabs.is_empty() {
            break;
        }

        // Sync window title with active tab
        if opts.title_override.is_none() {
            let want_title = format!(
                "{} — {}",
                tabs[active_tab].title(),
                i18n::tr("NFUA Terminal")
            );
            if want_title != last_win_title {
                set_window_title(&conn, win, &want_title);
                last_win_title = want_title;
            }
        }

        // 6. Repaint & atomic MIT-SHM present (with sync barrier)
        if need_repaint {
            let (h, rms) = render_terminal(
                &mut surface,
                &mut text,
                &RenderState {
                    tabs: &tabs,
                    active_tab,
                    pal: &pal,
                    suggester: &suggester,
                    easy_mode: cfg.is_easy(),
                    helper_bar: cfg.helper_bar,
                    suggestions_enabled: cfg.suggestions,
                    search_open,
                    search_query: &search_query,
                    search_case,
                    search_matches: &search_matches,
                    search_idx,
                    cheatsheet_open,
                    modal: &modal,
                    prefs: cfg.prefs_view(),
                    suggestion_popup: Some(&suggestion_popup),
                    cursor_shape: cfg.cursor_shape,
                    cursor_blink_on: if cfg.cursor_blink {
                        cursor_blink_on
                    } else {
                        true
                    },
                    hovered_id: hovered_id.as_deref(),
                    hovered_url: hovered_url
                        .as_ref()
                        .map(|(p, u)| (*p, u.row, u.start_col, u.end_col)),
                    mono_px,
                    cell_w,
                    cell_h,
                    ascent,
                    scale,
                    demo_ghost_mode: false,
                },
            );
            hits = h;
            last_redraw_ms = rms;
            repaint_count += 1;
            let _ = surface.present(&conn, win, gc, depth);
            let _ = conn.flush();
            need_repaint = false;

            // Crucial zero-stall rule: `surface.present()` calls `conn.sync()`, which may have
            // buffered X11 events inside `x11rb`. Loop immediately to drain `conn.poll_for_event()`
            // before ever blocking in `libc::poll()`!
            continue;
        }

        // 7. Block cleanly in `poll(2)` across X11 fd + all PTY fds + IPC server & client fds
        let mut pfds = Vec::with_capacity(8);
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        for t in &tabs {
            for p in &t.panes {
                if p.alive {
                    pfds.push(libc::pollfd {
                        fd: p.master_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
            }
        }
        if let Some(ref srv) = server {
            pfds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                pfds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        if let Some(ref w) = theme_watcher {
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let sig_r = SIG_PIPE_R.load(Ordering::SeqCst);
        if sig_r >= 0 {
            pfds.push(libc::pollfd {
                fd: sig_r,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // Sleep exactly until the next timed job; with nothing pending, block until an event.
        let now = Instant::now();
        let mut deadlines: Vec<Instant> = Vec::with_capacity(5);
        if blink_active(cfg.cursor_blink, win_focused, last_input.elapsed()) {
            deadlines.push(last_blink_toggle + BLINK_PERIOD);
            deadlines.push(last_input + BLINK_IDLE_STOP);
        }
        if theme_watcher.is_none() {
            deadlines.push(last_theme_poll + THEME_FALLBACK_POLL);
        }
        if let Some(d) = geom_tracker.next_deadline() {
            deadlines.push(d);
        }
        if pty::reap_closed_shells() > 0 {
            deadlines.push(now + REAP_RETRY);
        }
        let timeout_ms = poll_timeout_ms(now, deadlines.into_iter().min());
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
        if sig_r >= 0 {
            let mut sink = [0u8; 64];
            // SAFETY: non-blocking read from our own pipe into a stack buffer.
            while unsafe { libc::read(sig_r, sink.as_mut_ptr().cast(), sink.len()) } > 0 {}
        }
    }

    geom_tracker.save_on_exit(&conn, win, root, &geom_atoms);
    cursors.free(&conn);
    surface.release(&conn);
    0
}

#[allow(clippy::too_many_arguments)]
fn update_hover_url_and_cursor(
    mx: i32,
    my: i32,
    ctrl_held: bool,
    tab: &Tab,
    hits: &[HitRect],
    hovered_url: &mut Option<(u64, UrlSpan)>,
    cursors: &mut CursorManager,
    conn: &RustConnection,
    win: u32,
    cell_w: i32,
    cell_h: i32,
    scale: f32,
) -> bool {
    let over_ui = hits.iter().any(|h| h.contains(mx, my));
    let mut new_url: Option<(u64, UrlSpan)> = None;
    let mut desired_cursor = CursorKind::Default;

    if !over_ui {
        if let Some(pid) = pane_at_point(tab, mx, my) {
            desired_cursor = CursorKind::IBeam;
            if ctrl_held {
                if let Some(p) = tab.pane_by_id(pid) {
                    let (r, c) = point_to_cell(p, mx, my, cell_w, cell_h, scale);
                    if let Some(span) = p.grid.url_at(r, c) {
                        desired_cursor = CursorKind::Hand;
                        new_url = Some((pid, span));
                    }
                }
            }
        }
    }

    cursors.set_cursor(conn, win, desired_cursor);
    if *hovered_url != new_url {
        *hovered_url = new_url;
        true
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_motion(
    mx: i32,
    my: i32,
    mstate: KeyButMask,
    drag: &mut DragMode,
    tab: &mut Tab,
    hits: &[HitRect],
    hovered_id: &mut Option<String>,
    hovered_url: &mut Option<(u64, UrlSpan)>,
    last_pty_hover_cell: &mut Option<(u64, usize, usize)>,
    cursors: &mut CursorManager,
    conn: &RustConnection,
    win: u32,
    cell_w: i32,
    cell_h: i32,
    scale: f32,
) -> bool {
    match *drag {
        DragMode::PtyMouse {
            pane_id,
            button,
            ref mut last_cell,
        } => {
            if let Some(p) = tab.pane_by_id(pane_id) {
                if p.grid.mouse_report_motion(true) {
                    let cell = point_to_cell(p, mx, my, cell_w, cell_h, scale);
                    if cell != *last_cell {
                        *last_cell = cell;
                        let btn_code = button.saturating_sub(1).min(2);
                        if let Some(seq) = encode_mouse_event(
                            btn_code,
                            cell.1,
                            cell.0,
                            true,
                            p.grid.mouse_sgr,
                            mstate.contains(KeyButMask::SHIFT),
                            mstate.contains(KeyButMask::MOD1),
                            mstate.contains(KeyButMask::CONTROL),
                            true,
                        ) {
                            p.write_bytes(&seq);
                        }
                    }
                }
            }
            false
        }
        DragMode::SelectChar {
            pane_id,
            anchor,
            ref mut moved,
        } => {
            if let Some(p) = tab.pane_by_id_mut(pane_id) {
                let cell = point_to_cell(p, mx, my, cell_w, cell_h, scale);
                if cell != anchor {
                    *moved = true;
                }
                if *moved {
                    let prev = (p.sel_start, p.sel_end);
                    p.prompt_sel = None;
                    p.sel_start = Some(anchor);
                    p.sel_end = Some(cell);
                    return (p.sel_start, p.sel_end) != prev;
                }
            }
            false
        }
        DragMode::SelectWord {
            pane_id,
            anchor_row,
            anchor_word,
        } => {
            if let Some(p) = tab.pane_by_id_mut(pane_id) {
                let (r, c) = point_to_cell(p, mx, my, cell_w, cell_h, scale);
                let (ws, we) = p.grid.word_bounds_at(r, c);
                let prev = (p.sel_start, p.sel_end);
                p.prompt_sel = None;
                if (r, ws) < (anchor_row, anchor_word.0) {
                    p.sel_start = Some((r, ws));
                    p.sel_end = Some((anchor_row, anchor_word.1));
                } else {
                    p.sel_start = Some((anchor_row, anchor_word.0));
                    p.sel_end = Some((r, we));
                }
                return (p.sel_start, p.sel_end) != prev;
            }
            false
        }
        DragMode::SelectLine {
            pane_id,
            anchor_row,
        } => {
            if let Some(p) = tab.pane_by_id_mut(pane_id) {
                let (r, _) = point_to_cell(p, mx, my, cell_w, cell_h, scale);
                let (sr, er) = if r < anchor_row {
                    (r, anchor_row)
                } else {
                    (anchor_row, r)
                };
                let (ls, _) = p.grid.line_bounds_at(sr);
                let (_, le) = p.grid.line_bounds_at(er);
                let prev = (p.sel_start, p.sel_end);
                p.prompt_sel = None;
                p.sel_start = Some((sr, ls));
                p.sel_end = Some((er, le));
                return (p.sel_start, p.sel_end) != prev;
            }
            false
        }
        DragMode::Scrollbar { pane_id } => {
            if let Some(p) = tab.pane_by_id_mut(pane_id) {
                let new_off = scrollbar_y_to_offset(p, my, scale);
                if p.grid.scroll_offset != new_off {
                    p.grid.scroll_offset = new_off;
                    return true;
                }
            }
            false
        }
        DragMode::None => {
            let new_hov = hits
                .iter()
                .find(|h| h.contains(mx, my))
                .map(|h| h.id.clone());
            let mut dirty = false;
            if *hovered_id != new_hov {
                *hovered_id = new_hov;
                dirty = true;
            }
            // Any-event (`?1003h`) hover motion reporting (bypassed when Shift is held!)
            let shift = mstate.contains(KeyButMask::SHIFT);
            if !shift && hovered_id.is_none() {
                if let Some(pid) = pane_at_point(tab, mx, my) {
                    if let Some(p) = tab.pane_by_id(pid) {
                        if p.grid.mouse_mode == MouseMode::Any {
                            let (r, c) = point_to_cell(p, mx, my, cell_w, cell_h, scale);
                            if *last_pty_hover_cell != Some((pid, r, c)) {
                                *last_pty_hover_cell = Some((pid, r, c));
                                if let Some(seq) = encode_mouse_event(
                                    3,
                                    c,
                                    r,
                                    true,
                                    p.grid.mouse_sgr,
                                    shift,
                                    mstate.contains(KeyButMask::MOD1),
                                    mstate.contains(KeyButMask::CONTROL),
                                    true,
                                ) {
                                    p.write_bytes(&seq);
                                }
                            }
                        }
                    }
                }
            }
            if update_hover_url_and_cursor(
                mx,
                my,
                mstate.contains(KeyButMask::CONTROL),
                tab,
                hits,
                hovered_url,
                cursors,
                conn,
                win,
                cell_w,
                cell_h,
                scale,
            ) {
                dirty = true;
            }
            dirty
        }
    }
}

fn pane_at_point(tab: &Tab, mx: i32, my: i32) -> Option<u64> {
    for p in &tab.panes {
        let (x, y, w, h) = p.rect;
        if mx >= x && mx < x + w && my >= y && my < y + h {
            return Some(p.id);
        }
    }
    None
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-terminal 0.1.0");
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "NFUA Terminal (`nfua-terminal-rs`)\n\
             \n\
             Usage:\n\
               nfua-terminal-rs [--cwd DIR] [-T TITLE] [--mode easy|standard] [--geometry WxH+X+Y]\n\
                                [--standalone] [-e CMD... | -- CMD...]\n\
               nfua-terminal-rs --status | --get KEY | --set KEY VAL | --keys [--json] | --quit\n\
               nfua-terminal-rs --shot PNG [--shot-selection] | --bench-seq | --version | --help"
        );
        return;
    }

    let sock = ipc::socket_path("nfua-terminal", false);
    let cfg = settings_path();
    let keys = build_key_table();
    if let Some(code) = cli::try_offline_hooks(&args, &sock, &cfg, &keys) {
        std::process::exit(code);
    }
    if args.first().map(String::as_str) == Some("--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        std::process::exit(0);
    }
    if args.iter().any(|a| a == "--bench-seq") {
        std::process::exit(bench_seq_100k());
    }

    let opts = match parse_launch_opts(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("nfua-terminal: {e}");
            std::process::exit(2);
        }
    };
    std::process::exit(run_terminal(opts));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_idle_poll_timeout_blocks_without_deadlines() {
        let now = Instant::now();
        assert_eq!(poll_timeout_ms(now, None), -1);
        assert_eq!(poll_timeout_ms(now, Some(now)), 0);
        // Past deadlines never give a negative (= infinite) timeout.
        assert_eq!(poll_timeout_ms(now + Duration::from_secs(1), Some(now)), 0);
        assert_eq!(poll_timeout_ms(now, Some(now + Duration::from_micros(1))), 1);
        assert_eq!(poll_timeout_ms(now, Some(now + Duration::from_millis(530))), 530);
        assert_eq!(poll_timeout_ms(now, Some(now + Duration::from_secs(3600))), 60_000);
    }

    #[test]
    fn test_blink_only_while_focused_and_recently_typed() {
        assert!(blink_active(true, true, Duration::ZERO));
        assert!(!blink_active(false, true, Duration::ZERO));
        assert!(!blink_active(true, false, Duration::ZERO));
        assert!(!blink_active(true, true, BLINK_IDLE_STOP));
    }

    fn test_locale_guard(lang: &str) -> std::sync::MutexGuard<'static, ()> {
        static LOCALE_MTX: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCALE_MTX.lock().unwrap_or_else(|e| e.into_inner());
        let _ = nfua_common_rs::i18n::set_active_locale(lang);
        guard
    }

    #[test]
    fn test_i18n_uk_terminal_labels() {
        let _lg = test_locale_guard("uk");
        assert_eq!(i18n::tr("NFUA Terminal"), "Термінал NFUA");
        assert_eq!(i18n::tr("Find in Scrollback"), "Знайти в історії буфера");
        assert_eq!(i18n::tr("Terminal Preferences"), "Параметри термінала");
        let chk = inspect_paste("sudo rm -rf /tmp/foo");
        assert!(chk.reasons.iter().any(|r| r.contains("sudo")));
        let _ = i18n::set_active_locale("en");
    }
}
