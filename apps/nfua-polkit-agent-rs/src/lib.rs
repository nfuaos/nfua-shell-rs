//! `nfua-polkit-agent-rs`: Native drop-in Rust `org.freedesktop.PolicyKit1.AuthenticationAgent`.
//!
//! 1:1 visual and behavioral parity with `nfua-polkit-agent`:
//! - Native `zbus` `org.freedesktop.PolicyKit1.AuthenticationAgent` exported at
//!   `/org/nfua/PolicyKit1/AuthenticationAgent` with Authority registration and sender validation.
//! - Standard Polkit helper backend (`/run/polkit/agent-helper.socket` +
//!   `/usr/lib/polkit-1/polkit-agent-helper-1`) with volatile secret zeroization.
//! - Zero-flicker X11 MIT-SHM dialog at 100%–200% HiDPI with `window_geom` always-on-top,
//!   HiDPI themed `xcursor`, live XKB layout pill & Caps Lock warning, and `< 4 MB` idle RSS.

mod agent;
mod classify;
mod helper;
mod icons;
mod kbd;
mod local_tr;
mod secret;
mod ui;

use std::collections::HashMap;
use std::env;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{self, detect_scale_strict, ShmSurface};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeCache, ThemeMode, ThemeTarget};
use nfua_common_rs::window_geom::{self, ZeroFlickerWindow};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xkb;
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, EventMask, GrabMode, GrabStatus, KeyButMask,
    NotifyMode, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::agent::{AgentQueue, AuthRequest, OBJECT_PATH};
use crate::classify::RawIdentity;
use crate::helper::{HelperEvent, HelperSession};
use crate::kbd::KbdWatcher;
use crate::secret::{
    is_test_mode, secrets_allowed, wipe_slice, zeroized_from_bytes, ZeroizedString,
    HARDENING_FAILED_LOG,
};
use crate::ui::{compute_layout, render_dialog, DialogState, HitTarget, Palette, DIALOG_LOGICAL_W};

const APP: &str = "nfua-polkit-agent";
const VERSION: &str = "0.1.0";

const XK_BACKSPACE: u32 = 0xff08;
const XK_TAB: u32 = 0xff09;
const XK_RETURN: u32 = 0xff0d;
const XK_ESCAPE: u32 = 0xff1b;
const XK_HOME: u32 = 0xff50;
const XK_LEFT: u32 = 0xff51;
const XK_RIGHT: u32 = 0xff53;
const XK_UP: u32 = 0xff52;
const XK_DOWN: u32 = 0xff54;
const XK_END: u32 = 0xff57;
const XK_KP_UP: u32 = 0xff97;
const XK_KP_DOWN: u32 = 0xff99;
const XK_F4: u32 = 0xffc1;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_CAPS_LOCK: u32 = 0xffe5;
const XK_DELETE: u32 = 0xffff;

/// Caret blink half-period (must match `DialogState::tick_caret_blink`).
const CARET_BLINK: Duration = ui::CARET_BLINK;
/// How often an open dialog re-checks the theme snapshot.
const THEME_CHECK: Duration = Duration::from_millis(500);
/// Minimum delay after mapping before Enter or Approve is accepted (prevents accidental/race approval).
const SUBMIT_ARM_DELAY: Duration = Duration::from_millis(400);
/// Cooldown after closing one dialog before opening the next queued prompt.
const INTER_PROMPT_DELAY: Duration = Duration::from_millis(750);
/// Maximum time spent retrying an X11 keyboard grab immediately after map.
const KBD_GRAB_RETRY_BUDGET: Duration = Duration::from_secs(1);
/// While another program keeps the keyboard, try to take it again this often.
const KBD_GRAB_RETRY_EVERY: Duration = Duration::from_millis(250);

/// Poll timeout for the earliest of `deadlines` (`None` = not armed), rounded up to whole
/// milliseconds and kept within 1..=1000 so a stale clock can never spin or sleep forever.
fn next_wake_ms(deadlines: &[Option<Duration>]) -> i32 {
    let next = deadlines
        .iter()
        .flatten()
        .min()
        .copied()
        .unwrap_or(Duration::from_secs(1));
    let ms = next.as_micros().div_ceil(1000);
    i32::try_from(ms).unwrap_or(1000).clamp(1, 1000)
}

/// Block in `poll(2)` until one of `fds` (negative entries are ignored) is readable, a signal
/// arrives, or `timeout_ms` passes (`-1` = no timeout).
fn poll_readable(fds: &[i32], timeout_ms: i32) {
    let mut pfds: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // SAFETY: `pfds` is a valid, exclusively borrowed array of `pfds.len()` `pollfd` structs.
    unsafe {
        libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
    }
}

static SIG_STOP: AtomicBool = AtomicBool::new(false);
/// Write end of the daemon's wake pipe (`-1` = none): the signal handler pokes it so a stop
/// request can never be lost between the loop's flag check and its `poll`.
static SIG_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_sig(_: libc::c_int) {
    SIG_STOP.store(true, Ordering::SeqCst);
    let fd = SIG_WAKE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: `write(2)` is async-signal-safe; errno is saved and restored around it so the
        // interrupted code never sees a changed value.
        unsafe {
            let errno = libc::__errno_location();
            let saved = *errno;
            let b = [1u8];
            let _ = libc::write(fd, b.as_ptr().cast::<libc::c_void>(), 1);
            *errno = saved;
        }
    }
}

/// True when `fd` reports a hang-up or error (the X server went away).
fn fd_hung_up(fd: i32) -> bool {
    if fd < 0 {
        return false;
    }
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: One valid `pollfd`, zero timeout.
    let rc = unsafe { libc::poll(&mut p, 1, 0) };
    rc > 0 && p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

/// Core input events another client sent with `SendEvent` instead of the server generating them
/// (the `0x80` bit of the response type). They never reach the password field or the buttons.
fn is_synthetic_input(ev: &Event) -> bool {
    matches!(
        ev,
        Event::KeyPress(_)
            | Event::KeyRelease(_)
            | Event::ButtonPress(_)
            | Event::ButtonRelease(_)
            | Event::MotionNotify(_)
            | Event::FocusIn(_)
            | Event::FocusOut(_)
    ) && ev.sent_event()
}

/// One `GrabKeyboard` on `win`; `true` when the server granted it (also when we already hold it).
fn grab_keyboard_once(conn: &RustConnection, win: Window) -> bool {
    conn.grab_keyboard(
        false,
        win,
        x11rb::CURRENT_TIME,
        GrabMode::ASYNC,
        GrabMode::ASYNC,
    )
    .ok()
    .and_then(|c| c.reply().ok())
    .is_some_and(|r| r.status == GrabStatus::SUCCESS)
}

/// Where a submitted secret goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubmitRoute {
    /// Answer the PAM prompt of the running conversation.
    Reply,
    /// Start a new conversation for the selected account.
    Start,
}

/// A reply only goes into a running conversation that authenticates the selected account; in
/// every other case a fresh one is started (the old one is ended first).
fn submit_route(awaiting_prompt: bool, helper_user: Option<&str>, selected: &str) -> SubmitRoute {
    if awaiting_prompt && helper_user == Some(selected) {
        SubmitRoute::Reply
    } else {
        SubmitRoute::Start
    }
}

fn install_signals() {
    // SAFETY: Standard async-signal-safe handler writing an AtomicBool.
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
    if let Ok(s) = env::var("NFUA_POLKIT_AGENT_SERVER") {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return if trimmed.starts_with('/') {
                PathBuf::from(trimmed)
            } else {
                paths::runtime_dir().join(format!("{trimmed}.sock"))
            };
        }
    }
    ipc::socket_path(APP, false)
}

fn config_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("polkit-agent")
        .join("config.json")
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "show_details",
        KeySpec::bool(false, "Expand Action ID & details inside auth prompt by default"),
    );
    t.insert(
        "timeout_sec",
        KeySpec::int(120, 15, 600, "Maximum prompt wait before auto-cancel"),
    );
    t
}

fn stopped_status_json() -> Map<String, Value> {
    let mut st = Map::new();
    st.insert("running".into(), json!(false));
    st.insert("registered".into(), json!(false));
    st.insert("visible".into(), json!(false));
    st.insert("pending_count".into(), json!(0));
    st.insert("active_action".into(), Value::Null);
    st.insert("object_path".into(), json!(OBJECT_PATH));
    st.insert("tray_icon".into(), json!(false));
    for (k, v) in theme::status_fields(ThemeTarget::Apps) {
        st.insert(k, v);
    }
    st
}

fn cmd_status() -> i32 {
    let sock = socket_path();
    match ipc::ask(&sock, "STATUS", Duration::from_secs(2)) {
        AskResult::Reply(r) => {
            if let Ok(val) = serde_json::from_str::<Value>(&r) {
                if let Ok(pretty) = serde_json::to_string_pretty(&val) {
                    println!("{pretty}");
                    return 0;
                }
            }
            println!("{r}");
            0
        }
        AskResult::NoServer => {
            let st = stopped_status_json();
            if let Ok(pretty) = serde_json::to_string_pretty(&Value::Object(st)) {
                println!("{pretty}");
            }
            0
        }
        AskResult::NoReply => {
            let mut st = stopped_status_json();
            st.insert(
                "note".into(),
                json!("agent socket present but did not answer"),
            );
            if let Ok(pretty) = serde_json::to_string_pretty(&Value::Object(st)) {
                println!("{pretty}");
            }
            0
        }
    }
}

// ---------------------------------------------------------------------------
// X11 Keymap Decoder (shared `nfua_common_rs::xkb` rules + keypad / NumLock levels)
// ---------------------------------------------------------------------------

/// Core keymap of the dialog's X connection. Text decoding goes through the shared
/// [`xkb::CoreKeymap`] (US + Ukrainian groups, AltGr levels, Caps Lock on letters only); the raw
/// columns are kept only for the keypad, whose digits live on level 2 behind NumLock.
struct KeymapTable {
    min_kc: u8,
    per: usize,
    syms: Vec<u32>,
    core: xkb::CoreKeymap,
    level3_mask: u16,
}

impl KeymapTable {
    fn from_connection(conn: &RustConnection) -> Self {
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let (per, syms) = match conn.get_keyboard_mapping(min_kc, count).map(|c| c.reply()) {
            Ok(Ok(rep)) => (rep.keysyms_per_keycode as usize, rep.keysyms),
            _ => (0, Vec::new()),
        };
        let mut table = Self::from_parts(min_kc, per, syms, xkb::DEFAULT_LEVEL3_MASK);
        if !table.core.is_empty() {
            table.level3_mask = xkb::level3_mask(conn, &table.core);
        }
        table
    }

    fn from_parts(min_kc: u8, per: usize, syms: Vec<u32>, level3_mask: u16) -> Self {
        let core = xkb::CoreKeymap::from_parts(min_kc, per, syms.clone());
        Self {
            min_kc,
            per,
            syms,
            core,
            level3_mask,
        }
    }

    /// Raw keysym of column `col` (0 when out of range).
    fn column(&self, keycode: u8, col: usize) -> u32 {
        if self.per == 0 || keycode < self.min_kc || col >= self.per {
            return 0;
        }
        let base = (keycode - self.min_kc) as usize * self.per;
        self.syms.get(base + col).copied().unwrap_or(0)
    }

    /// Unshifted keysym of the first group (control keys and Ctrl shortcuts).
    fn group0_keysym(&self, keycode: u8) -> u32 {
        self.column(keycode, 0)
    }

    /// True when Alt (Mod1) is held and Mod1 is not also the AltGr modifier: Alt+key combos
    /// must never type characters into the password field.
    fn is_alt_combo(&self, state: u16) -> bool {
        state & xkb::STATE_MOD1 != 0 && self.level3_mask & xkb::STATE_MOD1 == 0
    }

    fn decode_char(&self, keycode: u8, state: u16, group: usize) -> Option<char> {
        // X11 keypad keys put navigation keysyms (KP_Insert/KP_End/...) at level 1 and the
        // digits / decimal (KP_0..KP_9, KP_Decimal, KP_Separator) at level 2, selected by
        // NumLock (Mod2) XOR Shift.
        let kp_level2 = self.column(keycode, 1);
        if matches!(kp_level2, 0xffb0..=0xffb9 | 0xffae | 0xffac) {
            let numlock = state & STATE_MOD2 != 0;
            let shift = state & xkb::STATE_SHIFT != 0;
            let sym = if numlock ^ shift {
                kp_level2
            } else {
                self.column(keycode, 0)
            };
            return keysym_to_char(sym);
        }
        let group_bits = ((group.min(3) as u16) & 0x3) << 13;
        let st = (state & !(0x3 << 13)) | group_bits;
        keysym_to_char(self.core.lookup_with_level3(keycode, st, self.level3_mask))
    }
}

const STATE_MOD2: u16 = 1 << 4;

/// Printable character of a keysym: keypad operators/digits here, everything else (Latin-1,
/// Unicode, the Ukrainian Cyrillic keysyms) through the shared [`xkb::keysym_to_char`].
fn keysym_to_char(ks: u32) -> Option<char> {
    match ks {
        0xffb0..=0xffb9 => char::from_u32(('0' as u32) + (ks - 0xffb0)),
        0xffae => Some('.'),
        0xffac => Some(','),
        0xffaa => Some('*'),
        0xffab => Some('+'),
        0xffad => Some('-'),
        0xffaf => Some('/'),
        0xffbd => Some('='),
        0xff80 => Some(' '),
        _ => xkb::keysym_to_char(ks),
    }
}

/// Identity drop-down key handling: `Toggle` for Alt+Down / F4, `Prev` / `Next` for Up / Down
/// while the list is open. `None` leaves the key to the password field.
fn dropdown_key_step(ks: u32, state: u16, dropdown_open: bool) -> Option<ui::IdentityKey> {
    let down = ks == XK_DOWN || ks == XK_KP_DOWN;
    let up = ks == XK_UP || ks == XK_KP_UP;
    if ks == XK_F4 || (down && state & xkb::STATE_MOD1 != 0) {
        return Some(ui::IdentityKey::Toggle);
    }
    if !dropdown_open {
        return None;
    }
    if up {
        Some(ui::IdentityKey::Prev)
    } else if down {
        Some(ui::IdentityKey::Next)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Active X11 Dialog Session (created on demand, destroyed on hide for < 4 MB idle)
// ---------------------------------------------------------------------------

enum DialogAction {
    Continue,
    FinishedOk,
    FinishedCancel(String),
}

struct ActiveDialog {
    conn: RustConnection,
    screen_num: usize,
    scale: f32,
    zf: ZeroFlickerWindow,
    surface: ShmSurface,
    text: TextEngine,
    cursors: CursorManager,
    clipboard: Option<ClipboardManager>,
    keymap: KeymapTable,
    kbd: KbdWatcher,
    theme_cache: ThemeCache,
    mode_pin: Option<ThemeMode>,
    state: DialogState,
    request: AuthRequest,
    helper: HelperSession,
    mapped: bool,
    cur_w: u32,
    cur_h: u32,
    last_theme_check: Instant,
    /// Last key press or click of the user (starts at map): the prompt timeout counts from here.
    last_activity: Instant,
    mapped_at: Instant,
    timeout_sec: u64,
    /// Next keyboard grab attempt while another program holds the keyboard.
    next_grab_try: Option<Instant>,
    /// The X connection failed: no more requests on it, and no Xlib calls at all.
    x_lost: bool,
    /// Queue the request came from (daemon only): cancellation and owner changes are rechecked
    /// against it before input is accepted and before the request is completed.
    queue: Option<Arc<Mutex<AgentQueue>>>,
}

impl ActiveDialog {
    fn open(
        req: AuthRequest,
        demo: bool,
        mode_pin: Option<ThemeMode>,
        default_details_open: bool,
        timeout_sec: u64,
        wake_pipe_w: i32,
        cached_text: Option<TextEngine>,
    ) -> Result<Self, String> {
        let _ = i18n::reload_active_locale();
        let (conn, screen_num) =
            RustConnection::connect(None).map_err(|e| format!("X11 connect failed: {e}"))?;
        let scale = detect_scale_strict(Some(&conn), screen_num);
        let mut theme_cache = ThemeCache::new();
        let _ = theme_cache.refresh();
        let snap = theme_cache.snapshot().clone();

        let mut text = match cached_text {
            Some(eng) => eng,
            None => {
                let font_fam = theme::ui_font_family();
                TextEngine::new(font_fam.as_deref())
                    .ok_or_else(|| i18n::tr("Failed to initialize FreeType TextEngine").to_string())?
            }
        };
        text.set_mode(match snap.font_smoothing {
            FontSmoothing::Off => TextMode::HardPixel,
            FontSmoothing::On => TextMode::Smooth,
        });

        let mut state = DialogState::new(
            req.action_id.clone(),
            req.message.clone(),
            req.details.clone(),
            &req.identities,
            demo,
        );
        state.details_open = default_details_open;

        let root_win = conn.setup().roots[screen_num].root;
        let mut kbd = KbdWatcher::open(&conn, root_win);
        let _ = kbd.refresh();
        state.kbd_label = kbd.layout_label();
        state.caps_on = kbd.caps_on();

        compute_layout(&mut state, &mut text, scale);
        let w = state.layout.width_px.max(((DIALOG_LOGICAL_W as f32) * scale).round() as u32);
        let h = state.layout.height_px.max(1);

        let screen = &conn.setup().roots[screen_num];
        let scr_w = i32::from(screen.width_in_pixels);
        let scr_h = i32::from(screen.height_in_pixels);
        let init_x = (scr_w - w as i32) / 2;
        let init_y = (scr_h - h as i32) / 2;
        let (cx, cy, cw, ch) =
            window_geom::clamp_to_workarea(&conn, screen_num, init_x, init_y, w, h, w, h);

        let ev_mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE;

        let zf = window_geom::create_zero_flicker_window(
            &conn,
            screen_num,
            cx,
            cy,
            cw,
            ch,
            cw,
            ch,
            Some((cw, ch)),
            ev_mask,
        )?;

        window_geom::set_window_title(&conn, zf.window, i18n::tr("Authentication Required"));
        window_geom::set_wm_class(&conn, zf.window, APP, APP);
        set_dialog_window_type(&conn, zf.window);
        window_geom::set_always_on_top(&conn, zf.root, zf.window, true);

        let mut surface = ShmSurface::new(&conn);
        surface.ensure_size(&conn, cw, ch);

        let eff_mode = mode_pin.unwrap_or(snap.apps_mode);
        let pal = Palette::resolve(eff_mode, &snap.accent).match_frame(eff_mode);
        render_dialog(&mut surface, &mut text, &state, &pal, scale);

        // Zero-flicker presentation: paint backbuffer BEFORE map_window, then map + present + raise!
        let _ = conn.map_window(zf.window);
        let _ = surface.present(&conn, zf.window, zf.gc, zf.depth);
        window_geom::raise_and_activate(&conn, zf.root, zf.window);
        let _ = conn.sync();

        let mut kbd_grabbed = false;
        if !demo {
            let grab_deadline = Instant::now() + KBD_GRAB_RETRY_BUDGET;
            loop {
                let ok = grab_keyboard_once(&conn, zf.window);
                if ok {
                    kbd_grabbed = true;
                    break;
                }
                if Instant::now() >= grab_deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        let has_x_focus = conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.focus == zf.window);
        state.kbd_grabbed = kbd_grabbed;
        state.has_x_focus = has_x_focus;
        // A real prompt types only into our own grab: with focus alone another client could
        // still read or steal the keys.
        state.grab_required = !demo && !is_test_mode();
        state.sync_focus();
        if state.input_focused {
            render_dialog(&mut surface, &mut text, &state, &pal, scale);
            let _ = surface.present(&conn, zf.window, zf.gc, zf.depth);
        }
        let _ = conn.flush();
        let mapped_at = Instant::now();

        let cursors = CursorManager::new(&conn, screen_num, scale);
        let clipboard = ClipboardManager::new(&conn).ok();
        let keymap = KeymapTable::from_connection(&conn);
        let helper = HelperSession::new(wake_pipe_w);

        let mut dlg = Self {
            conn,
            screen_num,
            scale,
            zf,
            surface,
            text,
            cursors,
            clipboard,
            keymap,
            kbd,
            theme_cache,
            mode_pin,
            state,
            request: req,
            helper,
            mapped: true,
            cur_w: cw,
            cur_h: ch,
            last_theme_check: Instant::now(),
            last_activity: mapped_at,
            mapped_at,
            timeout_sec,
            next_grab_try: (!demo && !kbd_grabbed).then(|| mapped_at + KBD_GRAB_RETRY_EVERY),
            x_lost: false,
            queue: None,
        };
        if dlg.state.keyboard_hint_visible() {
            // Say why typing is off right away (the note changes the dialog height).
            dlg.relayout_and_paint();
        }
        Ok(dlg)
    }

    /// Take the keyboard (again). Returns `true` when the grab state changed.
    fn try_grab_keyboard(&mut self) -> bool {
        if self.state.demo || self.x_lost {
            return false;
        }
        let ok = grab_keyboard_once(&self.conn, self.zf.window);
        self.next_grab_try = (!ok).then(|| Instant::now() + KBD_GRAB_RETRY_EVERY);
        if ok == self.state.kbd_grabbed {
            return false;
        }
        self.state.kbd_grabbed = ok;
        self.state.sync_focus();
        self.state.reset_caret_blink();
        true
    }

    /// The server dropped our grab (window unmapped): typing stops until it is back.
    fn grab_lost(&mut self) -> bool {
        if self.state.demo || !self.state.kbd_grabbed {
            return false;
        }
        self.state.kbd_grabbed = false;
        self.state.sync_focus();
        self.next_grab_try = Some(Instant::now() + KBD_GRAB_RETRY_EVERY);
        true
    }

    /// Periodic grab retry while the dialog is shown without the keyboard.
    fn tick_grab(&mut self) -> bool {
        match self.next_grab_try {
            Some(at) if Instant::now() >= at => self.try_grab_keyboard(),
            _ => false,
        }
    }

    /// Whether the request is still wanted: not cancelled by polkitd and from the current
    /// authority owner. Requests without a D-Bus reply (preview / mock) always are.
    fn request_live(&self) -> bool {
        match (&self.queue, &self.request.reply) {
            (Some(q), Some(_)) => q.lock().map(|g| g.is_live(&self.request)).unwrap_or(false),
            _ => true,
        }
    }

    /// Check (without reading events) whether the X server went away. Must run before anything
    /// touches the Xlib keyboard watcher, which would end the process on a dead connection.
    fn connection_lost(&mut self) -> bool {
        if !self.x_lost && (fd_hung_up(self.x_fd()) || fd_hung_up(self.kbd_fd())) {
            self.x_lost = true;
        }
        self.x_lost
    }

    /// A running PAM conversation belongs to the account it was started for: once another
    /// account is selected it is ended, so nothing typed afterwards can reach its prompt.
    fn sync_helper_identity(&mut self) {
        let Some(helper_user) = self.helper.active_user().map(str::to_owned) else {
            return;
        };
        let selected = self
            .state
            .active_identity()
            .map(|i| i.username.as_str())
            .unwrap_or("");
        if helper_user != selected {
            self.helper.cancel();
            if self.state.awaiting_pam_prompt {
                self.state.awaiting_pam_prompt = false;
                self.state.prompt_label = i18n::tr("Password:").into();
                self.state.echo_on = false;
                self.state.revealed = false;
            }
            self.state.set_busy(false, "");
        }
    }

    /// Paste from `CLIPBOARD` into the field; the transferred bytes are wiped right after use.
    fn paste_clipboard(&mut self) -> bool {
        let Some(ref cb) = self.clipboard else {
            return false;
        };
        let deadline = Instant::now() + Duration::from_millis(120);
        let targets = [
            cb.utf8_string,
            cb.text_plain_utf8,
            cb.text_plain,
            AtomEnum::STRING.into(),
        ];
        for target in targets {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            if let Some(bytes) = cb.read_target(&self.conn, self.zf.window, false, target, left) {
                let pasted: ZeroizedString = zeroized_from_bytes(bytes);
                self.state.insert_text(&pasted);
                drop(pasted);
                return true;
            }
        }
        false
    }

    fn x_fd(&self) -> i32 {
        self.conn.stream().as_raw_fd()
    }

    fn kbd_fd(&self) -> i32 {
        self.kbd.fd()
    }

    fn shm_bytes(&self) -> u64 {
        u64::from(self.surface.width()) * u64::from(self.surface.height()) * 4
    }

    fn palette(&self) -> Palette {
        let snap = self.theme_cache.snapshot();
        let mode = self.mode_pin.unwrap_or(snap.apps_mode);
        Palette::resolve(mode, &snap.accent).match_frame(mode)
    }

    fn relayout_and_paint(&mut self) {
        compute_layout(&mut self.state, &mut self.text, self.scale);
        let target_w = self.state.layout.width_px.max(1);
        let target_h = self.state.layout.height_px.max(1);

        if target_w != self.cur_w || target_h != self.cur_h {
            let (cur_x, cur_y) = window_geom::query_outer_geometry(
                &self.conn,
                self.zf.root,
                self.zf.window,
            )
            .map(|(x, y, _, _)| (x, y))
            .unwrap_or_else(|| {
                let scr = &self.conn.setup().roots[self.screen_num];
                (
                    (i32::from(scr.width_in_pixels) - target_w as i32) / 2,
                    (i32::from(scr.height_in_pixels) - target_h as i32) / 2,
                )
            });

            let (cx, cy, cw, ch) = window_geom::clamp_to_workarea(
                &self.conn,
                self.screen_num,
                cur_x,
                cur_y,
                target_w,
                target_h,
                target_w,
                target_h,
            );
            window_geom::apply_normal_hints(
                &self.conn,
                self.zf.window,
                cx,
                cy,
                cw,
                ch,
                cw,
                ch,
                Some((cw, ch)),
            );
            let _ = self.conn.configure_window(
                self.zf.window,
                &ConfigureWindowAux::new()
                    .x(cx)
                    .y(cy)
                    .width(cw)
                    .height(ch),
            );
            self.cur_w = cw;
            self.cur_h = ch;
            self.surface.ensure_size(&self.conn, cw, ch);
        }

        let pal = self.palette();
        render_dialog(&mut self.surface, &mut self.text, &self.state, &pal, self.scale);
        let _ = self
            .surface
            .present(&self.conn, self.zf.window, self.zf.gc, self.zf.depth);
        let _ = self.conn.flush();
    }

    fn save_png(&self, path: &Path) -> Result<(), String> {
        self.surface.save_png(path)
    }

    fn check_theme_and_kbd(&mut self) -> bool {
        let mut dirty = false;
        if self.last_theme_check.elapsed() >= THEME_CHECK {
            self.last_theme_check = Instant::now();
            let prev_loc = i18n::active_locale();
            let next_loc = i18n::reload_active_locale();
            if next_loc != prev_loc {
                window_geom::set_window_title(
                    &self.conn,
                    self.zf.window,
                    i18n::tr("Authentication Required"),
                );
                dirty = true;
            }
            if self.theme_cache.refresh() {
                let sm = self.theme_cache.snapshot().font_smoothing;
                self.text.set_mode(match sm {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                });
                dirty = true;
            }
        }
        if self.kbd.drain_and_refresh() {
            let lbl = self.kbd.layout_label();
            let caps = self.kbd.caps_on();
            if lbl != self.state.kbd_label || caps != self.state.caps_on {
                self.state.kbd_label = lbl;
                self.state.caps_on = caps;
                dirty = true;
            }
        }
        if self.state.tick_caret_blink() {
            dirty = true;
        }
        dirty
    }

    /// Milliseconds until the next timed event of the open dialog (caret blink, theme check,
    /// prompt timeout) so the event loop sleeps exactly that long instead of polling at 10 Hz.
    fn poll_timeout_ms(&self) -> i32 {
        let blink = if self.state.input_focused && !self.state.busy {
            Some(CARET_BLINK.saturating_sub(self.state.caret_blink_at.elapsed()))
        } else {
            None
        };
        let theme = THEME_CHECK.saturating_sub(self.last_theme_check.elapsed());
        let prompt = if !self.state.demo && self.timeout_sec > 0 {
            Some(Duration::from_secs(self.timeout_sec).saturating_sub(self.last_activity.elapsed()))
        } else {
            None
        };
        let grab = self
            .next_grab_try
            .map(|at| at.saturating_duration_since(Instant::now()));
        next_wake_ms(&[blink, Some(theme), prompt, grab])
    }

    fn is_submit_armed(&self) -> bool {
        self.mapped_at.elapsed() >= SUBMIT_ARM_DELAY
    }

    fn submit_approve(&mut self) -> bool {
        if !self.is_submit_armed() {
            return false;
        }
        if self.state.demo {
            self.state.error_text.clear();
            self.state.info_text =
                i18n::tr("Preview mode: authorization dialog is ready (no system change).").into();
            self.state.clear_secret();
            return true;
        }
        if self.state.busy {
            return false;
        }
        if !self.request_live() {
            // Cancelled meanwhile: the event loop ends the dialog; nothing is sent.
            self.state.clear_secret();
            return false;
        }
        if !self.state.echo_on && self.state.secret.is_empty() {
            self.state.error_text = i18n::tr("Please enter your password.").into();
            return true;
        }
        self.sync_helper_identity();
        let username = self
            .state
            .active_identity()
            .map(|i| i.username.clone())
            .unwrap_or_default();
        let route = submit_route(
            self.state.awaiting_pam_prompt,
            self.helper.active_user(),
            &username,
        );
        let secret_buf = self.state.secret.take_secret();
        self.state.cursor_pos = 0;
        self.state.select_all = false;
        self.state.awaiting_pam_prompt = false;

        if route == SubmitRoute::Reply {
            self.state.set_busy(true, i18n::tr("Verifying response..."));
            self.helper.submit_response(secret_buf);
            return true;
        }
        self.state.error_text.clear();
        let cookie = self.request.cookie.clone();
        self.state.set_busy(true, i18n::tr("Verifying credentials..."));
        self.helper.start(&username, &cookie, Some(secret_buf));
        true
    }

    fn poll_helper_events(&mut self) -> (DialogAction, bool) {
        let events = self.helper.poll_events();
        if events.is_empty() {
            return (DialogAction::Continue, false);
        }
        let mut dirty = false;
        for ev in events {
            match ev {
                HelperEvent::PromptRequested { echo_on, prompt } => {
                    // A new question gets the full answer time.
                    self.last_activity = Instant::now();
                    self.state.awaiting_pam_prompt = true;
                    self.state.prompt_label = i18n::tr_dyn(&prompt).into_owned();
                    self.state.echo_on = echo_on;
                    self.state.revealed = false;
                    self.state.set_busy(false, "");
                    self.state.sync_focus();
                    dirty = true;
                }
                HelperEvent::InfoMessage(msg) => {
                    self.state.info_text = msg;
                    dirty = true;
                }
                HelperEvent::ErrorMessage(msg) => {
                    self.state.error_text = msg;
                    dirty = true;
                }
                HelperEvent::Completed { ok, error } => {
                    self.state.awaiting_pam_prompt = false;
                    if ok {
                        self.state.clear_secret();
                        return (DialogAction::FinishedOk, false);
                    }
                    self.state.set_busy(false, "");
                    self.state.prompt_label = i18n::tr("Password:").into();
                    self.state.echo_on = false;
                    self.state.revealed = false;
                    self.state.sync_focus();
                    self.state.error_text = if error.is_empty() {
                        i18n::tr("Incorrect password. Please try again.").into()
                    } else {
                        error
                    };
                    dirty = true;
                }
            }
        }
        (DialogAction::Continue, dirty)
    }

    fn poll_x11_events(&mut self) -> (DialogAction, bool) {
        let mut dirty = false;
        let mut latest_motion: Option<(i32, i32)> = None;

        loop {
            let ev = match self.conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    // The X server is gone: end the prompt instead of polling a dead socket.
                    self.x_lost = true;
                    self.state.clear_secret();
                    return (
                        DialogAction::FinishedCancel(local_tr::tr(local_tr::DISPLAY_LOST).into()),
                        false,
                    );
                }
            };
            if is_synthetic_input(&ev) {
                continue;
            }
            match ev {
                Event::Expose(e) => {
                    if e.count == 0 {
                        dirty = true;
                    }
                }
                Event::MappingNotify(_) => {
                    self.keymap = KeymapTable::from_connection(&self.conn);
                    // A new keymap may also bring a new layout list (e.g. `us` -> `us,ua`):
                    // without this the layout pill stays stale and cannot switch.
                    let root = self.zf.root;
                    if self.kbd.reload_layouts(&self.conn, root) {
                        self.state.kbd_label = self.kbd.layout_label();
                        self.state.caps_on = self.kbd.caps_on();
                        dirty = true;
                    }
                }
                Event::MapNotify(m) if m.window == self.zf.window => {
                    if !self.state.kbd_grabbed {
                        dirty |= self.try_grab_keyboard();
                    }
                }
                Event::UnmapNotify(u) if u.window == self.zf.window => {
                    // An unviewable window loses its grab; take it again once shown.
                    dirty |= self.grab_lost();
                }
                Event::FocusIn(_) => {
                    if !self.state.kbd_grabbed {
                        self.try_grab_keyboard();
                    }
                    self.state.has_x_focus = true;
                    self.state.sync_focus();
                    self.state.reset_caret_blink();
                    dirty = true;
                    if self.kbd.refresh() {
                        self.state.kbd_label = self.kbd.layout_label();
                        self.state.caps_on = self.kbd.caps_on();
                    }
                }
                Event::FocusOut(f) => {
                    self.state.has_x_focus = false;
                    if f.mode == NotifyMode::UNGRAB && self.state.kbd_grabbed {
                        // A grab ended: make sure ours is still in place.
                        self.state.kbd_grabbed = false;
                        self.try_grab_keyboard();
                    }
                    self.state.sync_focus();
                    dirty = true;
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == self.zf.wm_protocols
                        && cm.data.as_data32().first().copied() == Some(self.zf.wm_delete_window)
                    {
                        self.state.clear_secret();
                        return (
                            DialogAction::FinishedCancel(
                                i18n::tr("Authentication dialog closed by user").into(),
                            ),
                            false,
                        );
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref mut cb) = self.clipboard {
                        cb.handle_selection_request(&self.conn, &req);
                    }
                }
                Event::SelectionClear(ev) => {
                    if let Some(ref mut cb) = self.clipboard {
                        cb.handle_selection_clear(&ev);
                    }
                }
                Event::MotionNotify(m) => {
                    latest_motion = Some((i32::from(m.event_x), i32::from(m.event_y)));
                }
                Event::LeaveNotify(_) => {
                    if self.state.hover != HitTarget::None {
                        self.state.hover = HitTarget::None;
                        self.cursors
                            .set(&self.conn, self.zf.window, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    self.last_activity = Instant::now();
                    if !self.state.kbd_grabbed && !self.state.demo {
                        dirty |= self.try_grab_keyboard();
                    }
                    if bp.detail == 1 {
                        let px = i32::from(bp.event_x);
                        let py = i32::from(bp.event_y);
                        let hit = self.state.layout.hit_test(px, py, self.state.dropdown_open);
                        if self.state.dropdown_open
                            && !matches!(hit, HitTarget::IdentityCombo | HitTarget::IdentityOption(_))
                        {
                            self.state.dropdown_open = false;
                            dirty = true;
                        }
                        self.state.pressed = hit;
                        if hit == HitTarget::PasswordField && !self.state.busy {
                            if !self.state.has_x_focus && !self.state.kbd_grabbed {
                                window_geom::raise_and_activate(
                                    &self.conn,
                                    self.zf.root,
                                    self.zf.window,
                                );
                            }
                            self.state.sync_focus();
                            self.state.reset_caret_blink();
                            dirty = true;
                        } else if matches!(hit, HitTarget::CancelBtn | HitTarget::ApproveBtn) {
                            dirty = true;
                        }
                    }
                }
                Event::ButtonRelease(br) => {
                    if br.detail == 1 {
                        let px = i32::from(br.event_x);
                        let py = i32::from(br.event_y);
                        let hit = self.state.layout.hit_test(px, py, self.state.dropdown_open);
                        let was_pressed = self.state.pressed;
                        self.state.pressed = HitTarget::None;
                        if hit == was_pressed {
                            match hit {
                                HitTarget::DetailsToggle => {
                                    self.state.toggle_details();
                                    dirty = true;
                                }
                                HitTarget::IdentityCombo if !self.state.busy => {
                                    self.state.dropdown_open = !self.state.dropdown_open;
                                    dirty = true;
                                }
                                HitTarget::IdentityOption(idx) if !self.state.busy => {
                                    if self.state.select_identity(idx) {
                                        self.sync_helper_identity();
                                        self.state.reset_caret_blink();
                                    }
                                    self.state.dropdown_open = false;
                                    dirty = true;
                                }
                                HitTarget::EyeToggle if !self.state.busy && !self.state.echo_on => {
                                    self.state.toggle_reveal();
                                    dirty = true;
                                }
                                HitTarget::KbdPill => {
                                    if self.kbd.cycle_layout() {
                                        self.state.kbd_label = self.kbd.layout_label();
                                        self.state.caps_on = self.kbd.caps_on();
                                        dirty = true;
                                    }
                                }
                                HitTarget::CancelBtn => {
                                    self.state.clear_secret();
                                    return (
                                        DialogAction::FinishedCancel(
                                            i18n::tr("Authentication dialog was dismissed by the user")
                                                .into(),
                                        ),
                                        false,
                                    );
                                }
                                HitTarget::ApproveBtn if !self.state.busy => {
                                    if self.submit_approve() {
                                        dirty = true;
                                    }
                                }
                                _ => {
                                    dirty = true;
                                }
                            }
                        } else if was_pressed != HitTarget::None {
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    self.last_activity = Instant::now();
                    let ks = self.keymap.group0_keysym(kp.detail);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);

                    // Keep Caps Lock status synced live from X11 modifier state too
                    if ks == XK_CAPS_LOCK {
                        let _ = self.kbd.refresh();
                        self.state.caps_on = self.kbd.caps_on();
                        dirty = true;
                        continue;
                    }
                    let lock_bit = kp.state.contains(KeyButMask::LOCK);
                    if lock_bit != self.state.caps_on && self.kbd.fd() < 0 {
                        self.state.caps_on = lock_bit;
                        dirty = true;
                    }

                    if !self.state.input_focused {
                        continue;
                    }
                    if ks == XK_ESCAPE {
                        if self.state.dropdown_open {
                            self.state.dropdown_open = false;
                            dirty = true;
                        } else {
                            self.state.clear_secret();
                            return (
                                DialogAction::FinishedCancel(
                                    i18n::tr("Authentication dialog was dismissed by the user").into(),
                                ),
                                false,
                            );
                        }
                    } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                        if self.state.dropdown_open {
                            self.state.dropdown_open = false;
                            dirty = true;
                        } else if !self.state.busy && self.submit_approve() {
                            dirty = true;
                        }
                    } else if let Some(step) = dropdown_key_step(
                        ks,
                        u16::from(kp.state),
                        self.state.dropdown_open,
                    ) {
                        // Keyboard path into the identity drop-down: Alt+Down / F4 opens or
                        // closes it, Up / Down pick the previous / next account while it is open.
                        if self.state.handle_identity_key(step) {
                            self.sync_helper_identity();
                            self.state.reset_caret_blink();
                            dirty = true;
                        }
                    } else if ks == XK_TAB {
                        self.state.sync_focus();
                        self.state.reset_caret_blink();
                        dirty = true;
                    } else if ctrl && (ks == b'a' as u32 || ks == b'A' as u32) {
                        self.state.select_all_input();
                        self.state.reset_caret_blink();
                        dirty = true;
                    } else if ctrl && (ks == b'u' as u32 || ks == b'U' as u32) {
                        self.state.clear_secret();
                        self.state.reset_caret_blink();
                        dirty = true;
                    } else if ctrl && (ks == b'v' as u32 || ks == b'V' as u32) {
                        if self.paste_clipboard() {
                            self.state.reset_caret_blink();
                            dirty = true;
                        }
                    } else if ks == XK_BACKSPACE {
                        self.state.backspace();
                        self.state.reset_caret_blink();
                        dirty = true;
                    } else if ks == XK_DELETE {
                        self.state.delete_forward();
                        self.state.reset_caret_blink();
                        dirty = true;
                    } else if ks == XK_LEFT {
                        self.state.move_left();
                        self.state.reset_caret_blink();
                        dirty = true;
                    } else if ks == XK_RIGHT {
                        self.state.move_right();
                        self.state.reset_caret_blink();
                        dirty = true;
                    } else if ks == XK_HOME {
                        self.state.move_home();
                        self.state.reset_caret_blink();
                        dirty = true;
                    } else if ks == XK_END {
                        self.state.move_end();
                        self.state.reset_caret_blink();
                        dirty = true;
                    } else if !ctrl && !self.keymap.is_alt_combo(u16::from(kp.state)) {
                        if let Some(ch) = self.keymap.decode_char(
                            kp.detail,
                            u16::from(kp.state),
                            self.kbd.active_group(),
                        ) {
                            let mut buf = [0u8; 4];
                            self.state.insert_text(ch.encode_utf8(&mut buf));
                            wipe_slice(&mut buf);
                            self.state.reset_caret_blink();
                            dirty = true;
                        }
                    }
                }
                Event::KeyRelease(kr) => {
                    let ks = self.keymap.group0_keysym(kr.detail);
                    if ks == XK_CAPS_LOCK {
                        let _ = self.kbd.refresh();
                        if self.kbd.caps_on() != self.state.caps_on {
                            self.state.caps_on = self.kbd.caps_on();
                            dirty = true;
                        }
                    }
                }
                _ => {}
            }
        }

        // Coalesced pointer hover update (zero flicker on rapid motion!)
        if let Some((mx, my)) = latest_motion {
            let hit = self.state.layout.hit_test(mx, my, self.state.dropdown_open);
            if hit != self.state.hover {
                self.state.hover = hit;
                let cur = self.state.layout.cursor_for(hit, self.state.busy);
                self.cursors.set(&self.conn, self.zf.window, cur);
                dirty = true;
            }
        }

        if !self.state.demo
            && self.timeout_sec > 0
            && self.last_activity.elapsed() >= Duration::from_secs(self.timeout_sec)
        {
            self.state.clear_secret();
            return (
                DialogAction::FinishedCancel(i18n::tr("Authentication prompt timed out").into()),
                false,
            );
        }

        (DialogAction::Continue, dirty)
    }

    fn close(mut self) -> TextEngine {
        // Keyboard and secret first: ending the helper can take a moment, and neither the grab
        // nor the typed text may outlive the dialog by that long.
        if self.connection_lost() {
            // No Xlib call may touch the dead connection (it would end the process).
            self.kbd.abandon();
        }
        if self.state.kbd_grabbed {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
            self.state.kbd_grabbed = false;
            self.state.sync_focus();
        }
        self.state.clear_secret();
        if self.mapped {
            let _ = self.conn.unmap_window(self.zf.window);
            self.mapped = false;
        }
        let _ = self.conn.flush();
        self.helper.cancel();
        self.surface.release(&self.conn);
        self.cursors.release(&self.conn);
        let _ = self.conn.destroy_window(self.zf.window);
        let _ = self.conn.free_gc(self.zf.gc);
        let _ = self.conn.flush();
        self.text
    }
}

fn set_dialog_window_type(conn: &RustConnection, win: u32) {
    let Ok(Ok(wt)) = conn
        .intern_atom(false, b"_NET_WM_WINDOW_TYPE")
        .map(|c| c.reply())
    else {
        return;
    };
    let Ok(Ok(dlg)) = conn
        .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DIALOG")
        .map(|c| c.reply())
    else {
        return;
    };
    let _ = conn.change_property32(PropMode::REPLACE, win, wt.atom, AtomEnum::ATOM, &[dlg.atom]);
}

// ---------------------------------------------------------------------------
// Daemon Mode (Zero Idle SHM, < 4 MB RSS, Native zbus Agent)
// ---------------------------------------------------------------------------

fn run_daemon(standalone: bool) -> i32 {
    let _ = i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    // Fail closed: without core dumps off and ptrace blocked, no password is ever asked for.
    let secrets_ok = secrets_allowed();
    if !secrets_ok {
        eprintln!("{APP}: {HARDENING_FAILED_LOG}");
    }
    install_signals();

    let sock = socket_path();
    let _lock = if standalone {
        None
    } else {
        match InstanceLock::acquire_at(&sock.with_extension("lock"), Duration::ZERO) {
            Ok(Some(l)) => Some(l),
            Ok(None) => return 0,
            Err(e) => {
                eprintln!("{APP}: lock failed: {e}");
                return 1;
            }
        }
    };

    let mut server = match LineServer::bind(&sock) {
        Ok(Some(s)) => s,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("{APP}: socket bind failed: {e}");
            return 1;
        }
    };

    let mut pipe_fds = [-1i32; 2];
    // SAFETY: Creating a standard non-blocking CLOEXEC wakeup pipe.
    if unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        eprintln!("{APP}: pipe2 failed");
        return 1;
    }
    let wake_r = pipe_fds[0];
    let wake_w = pipe_fds[1];
    SIG_WAKE_FD.store(wake_w, Ordering::SeqCst);

    let test_mode = is_test_mode();
    let queue = Arc::new(Mutex::new(AgentQueue::new(wake_w, test_mode)));
    let dbus_ready = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::new(AtomicBool::new(false));

    let dbus_thread = agent::spawn_dbus_thread(
        Arc::clone(&queue),
        Arc::clone(&dbus_ready),
        Arc::clone(&stop_flag),
    );

    let keys = key_table();
    let mut active: Option<ActiveDialog> = None;
    let mut cached_text: Option<TextEngine> = None;
    let mut trimmed_after_dbus = false;
    let mut prompts_handled: u64 = 0;
    let mut last_dialog_closed_at: Option<Instant> = None;

    // Trim allocator before entering idle poll loop so idle RSS stays minimal.
    shm_surface::trim_heap();

    let sfd = server.listener_fd();

    while !SIG_STOP.load(Ordering::SeqCst) {
        // 1. Drain wake pipe
        let mut drain = [0u8; 64];
        // SAFETY: Reading from our non-blocking pipe fd.
        unsafe {
            while libc::read(wake_r, drain.as_mut_ptr().cast::<libc::c_void>(), drain.len()) > 0 {}
        }
        // A signal that arrived before the drain left no byte behind: check the flag again.
        if SIG_STOP.load(Ordering::SeqCst) {
            break;
        }
        if !trimmed_after_dbus && dbus_ready.load(Ordering::Relaxed) {
            trimmed_after_dbus = true;
            shm_surface::trim_heap();
        }

        // Fail-closed: if the session locks on any tick, immediately cancel active/pending
        // prompts and drop any X11 keyboard grab before xsecurelock needs the display.
        let session_locked_now = if test_mode {
            env::var("NFUA_LOCK_STATE").is_ok() && lockwatch::is_session_locked()
        } else {
            lockwatch::is_session_locked()
        };
        if session_locked_now {
            if let Some(d) = active.take() {
                d.request.cancel(i18n::tr("Session is locked"));
                cached_text = Some(d.close());
                shm_surface::trim_heap();
                last_dialog_closed_at = Some(Instant::now());
            }
            if let Ok(mut g) = queue.lock() {
                g.cancel_all(i18n::tr("Session is locked"));
            }
        }

        // 2. Process D-Bus cancellations & pending queue
        let mut next_req: Option<AuthRequest> = None;
        let mut has_pending = false;
        let mut cancel_active = false;
        if let Ok(mut g) = queue.lock() {
            let mut cancel_reason = i18n::tr("Authentication canceled by PolicyKit daemon");
            if let Some(d) = active.as_ref().filter(|d| d.request.reply.is_some()) {
                if d.request.owner_gen != g.owner_gen {
                    cancel_active = true;
                    cancel_reason = i18n::tr("PolicyKit daemon disconnected");
                } else if g.cancelled.contains(&d.request.cookie) {
                    cancel_active = true;
                }
            }
            g.cancelled.clear();
            if cancel_active {
                if let Some(dlg) = active.take() {
                    dlg.request.cancel(cancel_reason);
                    cached_text = Some(dlg.close());
                    shm_surface::trim_heap();
                    last_dialog_closed_at = Some(Instant::now());
                }
            }
            if active.is_none() && !session_locked_now {
                let cooled_down = last_dialog_closed_at
                    .map(|t| t.elapsed() >= INTER_PROMPT_DELAY)
                    .unwrap_or(true);
                if cooled_down {
                    next_req = g.pending.pop_front();
                } else {
                    has_pending = !g.pending.is_empty();
                }
            }
        }

        if let Some(req) = next_req {
            if session_locked_now {
                req.cancel(i18n::tr("Session is locked"));
            } else if !secrets_ok {
                eprintln!(
                    "{APP}: refused request {}: {HARDENING_FAILED_LOG}",
                    req.action_id
                );
                req.cancel(local_tr::tr(local_tr::HARDENING_FAILED));
            } else {
                let eff = keys.effective(&config::read(&config_path()));
                let def_det = eff
                    .get("show_details")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let timeout_sec = eff
                    .get("timeout_sec")
                    .and_then(Value::as_u64)
                    .unwrap_or(120);
                prompts_handled += 1;
                match ActiveDialog::open(
                    req.clone(),
                    false,
                    None,
                    def_det,
                    timeout_sec,
                    wake_w,
                    cached_text.take(),
                ) {
                    Ok(mut dlg) => {
                        dlg.queue = Some(Arc::clone(&queue));
                        // Opening takes a moment: a cancel or owner change meanwhile ends it
                        // before any input is read.
                        if dlg.request_live() {
                            active = Some(dlg);
                        } else {
                            dlg.request
                                .cancel(i18n::tr("Authentication canceled by PolicyKit daemon"));
                            cached_text = Some(dlg.close());
                            shm_surface::trim_heap();
                            last_dialog_closed_at = Some(Instant::now());
                        }
                    }
                    Err(e) => {
                        eprintln!("{APP}: dialog open failed: {e}");
                        req.cancel(i18n::tr("Failed to display authentication dialog"));
                    }
                }
            }
        }

        // 3. Process active dialog X11 + helper + theme/kbd events
        if active.as_mut().is_some_and(ActiveDialog::connection_lost) {
            if let Some(d) = active.take() {
                eprintln!("{APP}: display connection lost, closing the prompt");
                d.request.cancel(local_tr::tr(local_tr::DISPLAY_LOST));
                cached_text = Some(d.close());
                shm_surface::trim_heap();
                last_dialog_closed_at = Some(Instant::now());
            }
        }
        if let Some(ref mut dlg) = active {
            let mut dirty = dlg.check_theme_and_kbd();
            dirty |= dlg.tick_grab();
            let (h_act, h_dirty) = dlg.poll_helper_events();
            dirty |= h_dirty;
            let act = match h_act {
                DialogAction::Continue => {
                    let (x_act, x_dirty) = dlg.poll_x11_events();
                    dirty |= x_dirty;
                    x_act
                }
                other => other,
            };

            match act {
                DialogAction::Continue => {
                    if dirty {
                        dlg.relayout_and_paint();
                    }
                }
                DialogAction::FinishedOk => {
                    if let Some(d) = active.take() {
                        // Never report success for a request polkitd cancelled meanwhile.
                        if d.request_live() {
                            d.request.complete_ok();
                        } else {
                            d.request
                                .cancel(i18n::tr("Authentication canceled by PolicyKit daemon"));
                        }
                        cached_text = Some(d.close());
                        shm_surface::trim_heap();
                        last_dialog_closed_at = Some(Instant::now());
                    }
                    if let Ok(g) = queue.lock() {
                        if !g.pending.is_empty() {
                            has_pending = true;
                        }
                    }
                }
                DialogAction::FinishedCancel(reason) => {
                    if let Some(d) = active.take() {
                        d.request.cancel(&reason);
                        cached_text = Some(d.close());
                        shm_surface::trim_heap();
                        last_dialog_closed_at = Some(Instant::now());
                    }
                    if let Ok(g) = queue.lock() {
                        if !g.pending.is_empty() {
                            has_pending = true;
                        }
                    }
                }
            }
        }

        // 4. Process Unix socket IPC commands
        let mut quit_now = false;
        let _ = server.poll_once(|line, _peer| {
            let trimmed = line.trim();
            if let Some(r) = cli::serve_hook(
                trimmed,
                &keys,
                || keys.effective(&config::read(&config_path())),
                |k, v| {
                    let mut obj = Map::new();
                    obj.insert(k.to_string(), v);
                    config::merge_write(&config_path(), &obj, &[], true)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                },
                || {
                    let (registered, pending_count, last_err) = queue
                        .lock()
                        .map(|g| (g.registered, g.pending.len(), g.last_error.clone()))
                        .unwrap_or((false, 0, String::new()));
                    let mut st = Map::new();
                    st.insert("running".into(), json!(true));
                    st.insert("pid".into(), json!(std::process::id()));
                    st.insert("registered".into(), json!(registered));
                    st.insert("dbus_ready".into(), json!(dbus_ready.load(Ordering::Relaxed)));
                    st.insert("visible".into(), json!(active.is_some()));
                    st.insert("pending_count".into(), json!(pending_count));
                    st.insert(
                        "active_action".into(),
                        active
                            .as_ref()
                            .map(|d| json!(d.request.action_id))
                            .unwrap_or(Value::Null),
                    );
                    st.insert("object_path".into(), json!(OBJECT_PATH));
                    st.insert("tray_icon".into(), json!(false));
                    st.insert("prompts_handled".into(), json!(prompts_handled));
                    st.insert(
                        "shm_bytes".into(),
                        json!(active.as_ref().map(|d| d.shm_bytes()).unwrap_or(0)),
                    );
                    if !last_err.is_empty() {
                        st.insert("registration_error".into(), json!(last_err));
                    }
                    for (k, v) in theme::status_fields(ThemeTarget::Apps) {
                        st.insert(k, v);
                    }
                    st
                },
            ) {
                return Some(r);
            }

            let mut parts = trimmed.splitn(2, ' ');
            let verb = parts.next().unwrap_or("").to_uppercase();
            let rest = parts.next().unwrap_or("").trim();
            match verb.as_str() {
                "PING" => Some("PONG".into()),
                "MOCK_PROMPT" if test_mode => {
                    if let Some(old) = active.take() {
                        old.request.cancel(i18n::tr("Replaced by mock prompt"));
                        cached_text = Some(old.close());
                        last_dialog_closed_at = Some(Instant::now());
                    }
                    let mut details = HashMap::new();
                    details.insert("program".into(), "/usr/bin/nfua-settings".into());
                    details.insert("unit".into(), "system-tuning".into());
                    let req = AuthRequest {
                        action_id: "io.github.nfuaos.settings.apply".into(),
                        message: if rest.is_empty() {
                            i18n::tr("Authentication is required to apply system configuration changes")
                                .into()
                        } else {
                            rest.to_string()
                        },
                        details,
                        cookie: "mock-cookie-1".into(),
                        identities: vec![RawIdentity::UnixUser(classify::current_uid())],
                        reply: None,
                        owner_gen: 0,
                    };
                    prompts_handled += 1;
                    match ActiveDialog::open(req, true, None, false, 0, wake_w, cached_text.take())
                    {
                        Ok(dlg) => {
                            active = Some(dlg);
                            Some("OK".into())
                        }
                        Err(e) => Some(format!("ERR {e}")),
                    }
                }
                "HIDE" => {
                    if let Some(d) = active.take() {
                        d.request.cancel(i18n::tr("Hidden via IPC"));
                        cached_text = Some(d.close());
                        shm_surface::trim_heap();
                        last_dialog_closed_at = Some(Instant::now());
                    }
                    Some("OK".into())
                }
                "SHOT" if test_mode && !rest.is_empty() => {
                    if let Some(ref d) = active {
                        match d.save_png(Path::new(rest)) {
                            Ok(()) => Some("OK".into()),
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    } else {
                        Some("ERR not visible".into())
                    }
                }
                "STATE" if test_mode => {
                    if let Some(ref d) = active {
                        Some(d.state.test_state_json().to_string())
                    } else {
                        Some(json!({"visible": false}).to_string())
                    }
                }
                "QUIT" => {
                    quit_now = true;
                    Some("OK".into())
                }
                _ => Some("ERR unknown command".into()),
            }
        });

        if quit_now {
            break;
        }

        // 5. Block cleanly in `poll()` until an X11, IPC (listener AND accepted clients: a
        //    request split over several reads must wake us too), KBD, or D-Bus/helper wakeup.
        let mut fds = vec![
            sfd,
            wake_r,
            active.as_ref().map_or(-1, ActiveDialog::x_fd),
            active.as_ref().map_or(-1, ActiveDialog::kbd_fd),
        ];
        fds.extend(server.client_fds());
        let timeout_ms = if let Some(ref dlg) = active {
            dlg.poll_timeout_ms()
        } else if has_pending {
            let rem = last_dialog_closed_at
                .map(|t| INTER_PROMPT_DELAY.saturating_sub(t.elapsed()))
                .unwrap_or(Duration::ZERO);
            let ms = rem.as_micros().div_ceil(1000);
            i32::try_from(ms).unwrap_or(750).clamp(1, 750)
        } else {
            -1
        };
        poll_readable(&fds, timeout_ms);
    }

    stop_flag.store(true, Ordering::SeqCst);
    dbus_thread.thread().unpark();
    if let Some(d) = active.take() {
        d.request.cancel(i18n::tr("Authentication agent shutting down"));
        d.close();
    }
    if let Ok(mut g) = queue.lock() {
        g.cancel_all(i18n::tr("Authentication agent shutting down"));
    }
    let _ = dbus_thread.join();
    SIG_WAKE_FD.store(-1, Ordering::SeqCst);
    // SAFETY: Closing our owned wake pipe fds.
    unsafe {
        libc::close(wake_r);
        libc::close(wake_w);
    }
    0
}

// ---------------------------------------------------------------------------
// Preview / Demo / Standalone Mode (Never Registers on Polkit, Never Runs Helper)
// ---------------------------------------------------------------------------

struct PreviewOpts {
    destructive: bool,
    mode_pin: Option<ThemeMode>,
    multi_user: bool,
    expanded: bool,
    caps: bool,
    error_msg: Option<String>,
    shot_path: Option<PathBuf>,
    test_sock: Option<PathBuf>,
}

fn build_demo_request(destructive: bool, multi_user: bool) -> AuthRequest {
    let cur_uid = classify::current_uid();
    let mut idents = vec![RawIdentity::UnixUser(cur_uid)];
    if multi_user && cur_uid != 0 {
        idents.push(RawIdentity::UnixUser(0));
    }
    if destructive {
        let mut details = HashMap::new();
        details.insert("program".into(), "/usr/bin/nfua-diskmgmt".into());
        details.insert("device".into(), "/dev/nvme0n1p3".into());
        details.insert("filesystem".into(), "ext4".into());
        AuthRequest {
            action_id: "io.github.nfuaos.diskmgmt.format".into(),
            message:
                i18n::tr("Format partition /dev/nvme0n1p3 as ext4 (all existing data on this volume will be erased)")
                    .into(),
            details,
            cookie: "demo-destructive-cookie".into(),
            identities: idents,
            reply: None,
            owner_gen: 0,
        }
    } else {
        let mut details = HashMap::new();
        details.insert("program".into(), "/usr/bin/nfua-settings".into());
        details.insert("unit".into(), "system-tuning".into());
        AuthRequest {
            action_id: "io.github.nfuaos.settings.apply".into(),
            message: i18n::tr("Authentication is required to apply system configuration changes").into(),
            details,
            cookie: "demo-standard-cookie".into(),
            identities: idents,
            reply: None,
            owner_gen: 0,
        }
    }
}

fn run_preview(opts: PreviewOpts) -> i32 {
    let _ = i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    install_signals();

    let req = build_demo_request(opts.destructive, opts.multi_user);
    let mut dlg = match ActiveDialog::open(req, true, opts.mode_pin, opts.expanded, 0, -1, None) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{APP}: failed to open preview dialog: {e}");
            return 1;
        }
    };

    let mut need_repaint = false;
    if opts.caps {
        dlg.kbd.set_caps_override(true);
        dlg.state.caps_on = true;
        need_repaint = true;
    }
    if let Some(ref err) = opts.error_msg {
        dlg.state.error_text = err.clone();
        need_repaint = true;
    }
    if need_repaint {
        dlg.relayout_and_paint();
    }

    if let Some(ref sp) = opts.shot_path {
        if let Err(e) = dlg.save_png(sp) {
            eprintln!("{APP}: shot failed: {e}");
            dlg.close();
            return 1;
        }
        dlg.close();
        return 0;
    }

    let mut test_srv = opts
        .test_sock
        .as_ref()
        .and_then(|p| LineServer::bind(p).ok().flatten());

    while !SIG_STOP.load(Ordering::SeqCst) {
        if dlg.connection_lost() {
            eprintln!("{APP}: display connection lost");
            break;
        }
        let mut dirty = dlg.check_theme_and_kbd();
        let (act, x_dirty) = dlg.poll_x11_events();
        dirty |= x_dirty;

        match act {
            DialogAction::Continue => {
                if dirty {
                    dlg.relayout_and_paint();
                }
            }
            DialogAction::FinishedOk | DialogAction::FinishedCancel(_) => break,
        }

        let mut quit_now = false;
        if let Some(ref mut srv) = test_srv {
            let _ = srv.poll_once(|line, _peer| {
                let trimmed = line.trim();
                let mut parts = trimmed.splitn(2, ' ');
                let verb = parts.next().unwrap_or("").to_uppercase();
                let rest = parts.next().unwrap_or("").trim();
                match verb.as_str() {
                    "PING" => Some("PONG".into()),
                    "STATE" => Some(dlg.state.test_state_json().to_string()),
                    "SET_CAPS" => {
                        let on = rest == "1" || rest.eq_ignore_ascii_case("true");
                        dlg.kbd.set_caps_override(on);
                        dlg.state.caps_on = on;
                        dlg.relayout_and_paint();
                        Some("OK".into())
                    }
                    "SHOT" if !rest.is_empty() => match dlg.save_png(Path::new(rest)) {
                        Ok(()) => Some("OK".into()),
                        Err(e) => Some(format!("ERR {e}")),
                    },
                    "QUIT" => {
                        quit_now = true;
                        Some("OK".into())
                    }
                    _ => Some("ERR unknown".into()),
                }
            });
        }
        if quit_now {
            break;
        }

        let mut fds = vec![dlg.x_fd(), dlg.kbd_fd()];
        if let Some(ref srv) = test_srv {
            fds.push(srv.listener_fd());
            fds.extend(srv.client_fds());
        }
        poll_readable(&fds, dlg.poll_timeout_ms());
    }

    dlg.close();
    0
}

fn print_help() {
    println!(
        "NFUA OS Polkit Authentication Agent ({APP}).\n\n\
         Usage:\n  \
           {APP} --daemon [--standalone]                 run resident user-space authentication agent\n  \
           {APP} --preview [--destructive] [--light|--dark] [--multi-user] [--expanded]\n                                                show read-only UI preview dialog\n  \
           {APP} --demo [--destructive] [--light|--dark] alias for --preview\n  \
           {APP} --standalone                            open standalone read-only preview dialog\n  \
           {APP} --status [--json]                       print daemon status JSON\n  \
           {APP} --get KEY | --set KEY=VAL | --keys      inspect or update agent config\n  \
           {APP} --quit                                  stop the running agent daemon\n  \
           {APP} --version | --help"
    );
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();

    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        print_help();
        std::process::exit(0);
    }
    if matches!(args.first().map(String::as_str), Some("--version")) {
        println!("{APP} {VERSION}");
        std::process::exit(0);
    }

    if args.iter().any(|a| a == "--status") {
        for a in &args {
            if a != "--status" && a != "--json" {
                eprintln!("{APP}: unknown argument {a}");
                std::process::exit(2);
            }
        }
        std::process::exit(cmd_status());
    }

    if args.iter().any(|a| a == "--quit") {
        for a in &args {
            if a != "--quit" {
                eprintln!("{APP}: unknown argument {a}");
                std::process::exit(2);
            }
        }
        let _ = ipc::ask(&socket_path(), "QUIT", Duration::from_secs(3));
        std::process::exit(0);
    }

    let keys = key_table();
    if args
        .iter()
        .any(|a| a == "--get" || a == "--set" || a == "--keys")
    {
        if let Some(rc) = cli::try_offline_hooks(&args, &socket_path(), &config_path(), &keys) {
            std::process::exit(rc);
        }
    }

    let has_daemon = args.iter().any(|a| a == "--daemon" || a == "--resident");
    let has_preview = args.iter().any(|a| a == "--preview" || a == "--demo");
    let has_standalone = args.iter().any(|a| a == "--standalone");

    if has_preview || (has_standalone && !has_daemon) {
        let mut opts = PreviewOpts {
            destructive: false,
            mode_pin: None,
            multi_user: false,
            expanded: false,
            caps: false,
            error_msg: None,
            shot_path: None,
            test_sock: None,
        };
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--preview" | "--demo" | "--standalone" => {}
                "--destructive" | "--amber" => opts.destructive = true,
                "--light" => opts.mode_pin = Some(ThemeMode::Light),
                "--dark" => opts.mode_pin = Some(ThemeMode::Dark),
                "--multi-user" => opts.multi_user = true,
                "--expanded" => opts.expanded = true,
                "--caps" => opts.caps = true,
                "--error" => {
                    i += 1;
                    if let Some(val) = args.get(i) {
                        opts.error_msg = Some(val.clone());
                    } else {
                        eprintln!("{APP}: --error requires a message");
                        std::process::exit(2);
                    }
                }
                "--shot" => {
                    i += 1;
                    if let Some(val) = args.get(i) {
                        opts.shot_path = Some(PathBuf::from(val));
                    } else {
                        eprintln!("{APP}: --shot requires a file path");
                        std::process::exit(2);
                    }
                }
                "--test-sock" => {
                    i += 1;
                    if let Some(val) = args.get(i) {
                        opts.test_sock = Some(PathBuf::from(val));
                    } else {
                        eprintln!("{APP}: --test-sock requires a socket path");
                        std::process::exit(2);
                    }
                }
                other => {
                    eprintln!("{APP}: unknown argument {other}");
                    std::process::exit(2);
                }
            }
            i += 1;
        }
        std::process::exit(run_preview(opts));
    }

    // Daemon mode (default when no args or `--daemon` / `--resident`)
    for a in &args {
        if a != "--daemon" && a != "--resident" && a != "--standalone" {
            eprintln!("{APP}: unknown argument {a} (see --help)");
            std::process::exit(2);
        }
    }
    std::process::exit(run_daemon(has_standalone));
}

#[cfg(test)]
pub(crate) struct TestLocaleGuard(String);

#[cfg(test)]
impl Drop for TestLocaleGuard {
    fn drop(&mut self) {
        let _ = i18n::set_active_locale(&self.0);
    }
}

#[cfg(test)]
pub(crate) fn test_locale_guard(code: &str) -> (std::sync::MutexGuard<'static, ()>, TestLocaleGuard) {
    static TEST_LOCALE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let lk = TEST_LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = i18n::active_locale();
    let _ = i18n::set_active_locale(code);
    (lk, TestLocaleGuard(prev))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_polkit_i18n_uk_and_en() {
        let (_lk, _restore) = test_locale_guard("uk");
        assert_ne!(i18n::tr("Approve"), "Approve");
        assert_ne!(i18n::tr("Destructive Action — Confirm"), "Destructive Action — Confirm");
        let st = DialogState::new(
            "io.github.nfuaos.diskmgmt.format".into(),
            "Authentication is required to apply system configuration changes".into(),
            HashMap::new(),
            &[RawIdentity::UnixUser(1000)],
            true,
        );
        assert_eq!(st.prompt_label, i18n::tr("Password:"));
        assert_eq!(st.app_badge, i18n::tr("Disk Management").to_uppercase());
        assert_eq!(st.primary_msg, i18n::tr("Authentication is required to apply system configuration changes"));
        if let Some(mut eng) = TextEngine::new(None) {
            let mut st = st;
            compute_layout(&mut st, &mut eng, 2.0);
            assert_eq!(st.layout.width_px, 840);
            assert!(st.layout.cancel_btn.x + st.layout.cancel_btn.w < st.layout.approve_btn.x);
        }
    }

    #[test]
    fn test_polkit_key_table() {
        let kt = key_table();
        let eff = kt.effective(&Map::new());
        assert_eq!(eff.get("timeout_sec").and_then(|v| v.as_i64()), Some(120));
        assert_eq!(eff.get("show_details").and_then(|v| v.as_bool()), Some(false));
    }

    #[test]
    fn test_keysym_to_char_ascii_and_ukrainian() {
        assert_eq!(keysym_to_char(b'A' as u32), Some('A'));
        assert_eq!(keysym_to_char(b'!' as u32), Some('!'));
        assert_eq!(keysym_to_char(0x06a6), Some('і'));
        assert_eq!(keysym_to_char(0x06b7), Some('Ї'));
        assert_eq!(keysym_to_char(0x0100_20ac), Some('€'));
        assert_eq!(keysym_to_char(0xffb0), Some('0'));
        assert_eq!(keysym_to_char(0xffb5), Some('5'));
        assert_eq!(keysym_to_char(0xffb9), Some('9'));
        assert_eq!(keysym_to_char(0xffae), Some('.'));
        assert_eq!(keysym_to_char(0xffab), Some('+'));
        assert_eq!(keysym_to_char(0xffad), Some('-'));
        assert_eq!(keysym_to_char(0xffaa), Some('*'));
        assert_eq!(keysym_to_char(0xffaf), Some('/'));
        assert_eq!(keysym_to_char(XK_ESCAPE), None);
    }

    #[test]
    fn test_stopped_status_contract() {
        let st = stopped_status_json();
        assert_eq!(st.get("running").and_then(Value::as_bool), Some(false));
        assert_eq!(st.get("registered").and_then(Value::as_bool), Some(false));
        assert_eq!(st.get("visible").and_then(Value::as_bool), Some(false));
        assert_eq!(st.get("pending_count").and_then(Value::as_u64), Some(0));
        assert_eq!(st.get("tray_icon").and_then(Value::as_bool), Some(false));
        assert_eq!(
            st.get("object_path").and_then(Value::as_str),
            Some(OBJECT_PATH)
        );
    }

    const G2: u16 = 1 << 13;

    /// Keycodes 10.. with 6 columns (G1L1 G1L2 G2L1 G2L2 G2L3 G2L4, like `us,ua`):
    /// 10 = a/A/ф/Ф, 11 = u/U/г/Г + AltGr ґ/Ґ, 12 = keypad End/1, 13 = 1/!.
    fn us_ua_table() -> KeymapTable {
        KeymapTable::from_parts(
            10,
            6,
            vec![
                0x61, 0x41, 0x06c6, 0x06e6, 0, 0, //
                0x75, 0x55, 0x06c7, 0x06e7, 0x06ad, 0x06bd, //
                0xff9c, 0xffb1, 0, 0, 0, 0, //
                0x31, 0x21, 0, 0, 0, 0,
            ],
            xkb::STATE_MOD5,
        )
    }

    #[test]
    fn test_decode_us_ua_caps_altgr_and_keypad() {
        let t = us_ua_table();
        let shift = xkb::STATE_SHIFT;
        let caps = xkb::STATE_LOCK;
        assert_eq!(t.decode_char(10, 0, 0), Some('a'));
        assert_eq!(t.decode_char(10, shift, 0), Some('A'));
        assert_eq!(t.decode_char(10, caps, 0), Some('A'));
        assert_eq!(t.decode_char(10, caps | shift, 0), Some('a'));
        assert_eq!(t.decode_char(10, 0, 1), Some('ф'));
        assert_eq!(t.decode_char(10, caps, 1), Some('Ф'));
        // Stale group bits in the core state are replaced by the live XKB group.
        assert_eq!(t.decode_char(10, G2, 0), Some('a'));
        // AltGr on the Ukrainian group: г → ґ, Shift+AltGr → Ґ.
        assert_eq!(t.decode_char(11, 0, 1), Some('г'));
        assert_eq!(t.decode_char(11, xkb::STATE_MOD5, 1), Some('ґ'));
        assert_eq!(t.decode_char(11, xkb::STATE_MOD5 | shift, 1), Some('Ґ'));
        // Caps Lock never touches digits / punctuation.
        assert_eq!(t.decode_char(13, caps, 0), Some('1'));
        assert_eq!(t.decode_char(13, shift, 0), Some('!'));
        // Keypad: NumLock (Mod2) XOR Shift picks the digit; End is not text.
        assert_eq!(t.decode_char(12, STATE_MOD2, 0), Some('1'));
        assert_eq!(t.decode_char(12, STATE_MOD2, 1), Some('1'));
        assert_eq!(t.decode_char(12, 0, 0), None);
        assert_eq!(t.decode_char(12, STATE_MOD2 | shift, 0), None);
        // Unknown keycodes / empty keymaps / absurd groups never panic.
        assert_eq!(t.decode_char(9, 0, 0), None);
        assert_eq!(t.decode_char(255, 0, 7), None);
        let empty = KeymapTable::from_parts(8, 0, Vec::new(), 0);
        assert_eq!(empty.decode_char(10, shift, 0), None);
        assert_eq!(empty.group0_keysym(10), 0);
        assert_eq!(t.group0_keysym(11), 0x75);
    }

    #[test]
    fn test_alt_combo_is_not_text_unless_alt_is_altgr() {
        let t = us_ua_table();
        assert!(t.is_alt_combo(xkb::STATE_MOD1));
        assert!(!t.is_alt_combo(xkb::STATE_MOD5));
        assert!(!t.is_alt_combo(0));
        let alt_is_altgr = KeymapTable::from_parts(10, 2, vec![0x61, 0x41], xkb::STATE_MOD1);
        assert!(!alt_is_altgr.is_alt_combo(xkb::STATE_MOD1));
    }

    #[test]
    fn test_no_russian_only_letters_are_decoded() {
        // Legacy Cyrillic keysyms of letters outside the Ukrainian alphabet decode to nothing.
        for ks in [0x06a3, 0x06b3, 0x06d9, 0x06f9, 0x06dc, 0x06fc, 0x06df, 0x06ff] {
            assert_eq!(keysym_to_char(ks), None, "keysym {ks:#x}");
        }
    }

    #[test]
    fn test_dropdown_key_step() {
        use crate::ui::IdentityKey;
        assert_eq!(dropdown_key_step(XK_F4, 0, false), Some(IdentityKey::Toggle));
        assert_eq!(dropdown_key_step(XK_DOWN, xkb::STATE_MOD1, false), Some(IdentityKey::Toggle));
        assert_eq!(dropdown_key_step(XK_DOWN, 0, false), None);
        assert_eq!(dropdown_key_step(XK_DOWN, 0, true), Some(IdentityKey::Next));
        assert_eq!(dropdown_key_step(XK_KP_UP, 0, true), Some(IdentityKey::Prev));
        assert_eq!(dropdown_key_step(XK_LEFT, 0, true), None);
    }

    #[test]
    fn test_reply_never_reaches_another_accounts_prompt() {
        use SubmitRoute::{Reply, Start};
        assert_eq!(submit_route(true, Some("alice"), "alice"), Reply);
        // Account switched while alice's second prompt waits: a fresh start for root.
        assert_eq!(submit_route(true, Some("alice"), "root"), Start);
        assert_eq!(submit_route(true, None, "root"), Start);
        assert_eq!(submit_route(false, Some("alice"), "alice"), Start);
        assert_eq!(submit_route(false, None, "alice"), Start);
    }

    #[test]
    fn test_synthetic_input_events_are_recognised() {
        use x11rb::protocol::xproto::{ButtonPressEvent, KeyPressEvent, KEY_PRESS_EVENT};
        let key = KeyPressEvent {
            response_type: KEY_PRESS_EVENT,
            detail: 38,
            sequence: 0,
            time: 0,
            root: 1,
            event: 2,
            child: 0,
            root_x: 0,
            root_y: 0,
            event_x: 0,
            event_y: 0,
            state: KeyButMask::default(),
            same_screen: true,
        };
        assert!(!is_synthetic_input(&Event::KeyPress(key)));
        let sent = KeyPressEvent {
            response_type: KEY_PRESS_EVENT | 0x80,
            ..key
        };
        assert!(is_synthetic_input(&Event::KeyPress(sent)));
        assert!(is_synthetic_input(&Event::KeyRelease(sent)));
        let click = ButtonPressEvent {
            response_type: x11rb::protocol::xproto::BUTTON_PRESS_EVENT | 0x80,
            detail: 1,
            sequence: 0,
            time: 0,
            root: 1,
            event: 2,
            child: 0,
            root_x: 0,
            root_y: 0,
            event_x: 0,
            event_y: 0,
            state: KeyButMask::default(),
            same_screen: true,
        };
        assert!(is_synthetic_input(&Event::ButtonPress(click)));
        assert!(is_synthetic_input(&Event::ButtonRelease(click)));
        // A window manager's close request is a sent event too and must still work.
        let close =
            x11rb::protocol::xproto::ClientMessageEvent::new(32, 2, 3u32, [4u32, 0, 0, 0, 0]);
        let close = x11rb::protocol::xproto::ClientMessageEvent {
            response_type: close.response_type | 0x80,
            ..close
        };
        assert!(!is_synthetic_input(&Event::ClientMessage(close)));
    }

    #[test]
    fn test_stop_signal_wakes_the_idle_loop() {
        let mut fds = [-1i32; 2];
        // SAFETY: Fresh non-blocking pipe for this test.
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) },
            0
        );
        SIG_WAKE_FD.store(fds[1], Ordering::SeqCst);
        on_sig(libc::SIGTERM);
        SIG_WAKE_FD.store(-1, Ordering::SeqCst);
        assert!(SIG_STOP.swap(false, Ordering::SeqCst));
        let mut p = libc::pollfd {
            fd: fds[0],
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: One valid pollfd; the byte must already be there (no waiting).
        assert_eq!(unsafe { libc::poll(&mut p, 1, 0) }, 1);
        // The handler leaves errno as it found it.
        // SAFETY: Reading/writing this thread's errno.
        unsafe {
            *libc::__errno_location() = libc::EINTR;
        }
        on_sig(libc::SIGINT);
        assert_eq!(unsafe { *libc::__errno_location() }, libc::EINTR);
        SIG_STOP.store(false, Ordering::SeqCst);
        // A closed peer reads as a hang-up (used to notice a dead X server).
        // SAFETY: Closing our own pipe ends.
        unsafe {
            libc::close(fds[1]);
        }
        assert!(fd_hung_up(fds[0]));
        assert!(!fd_hung_up(-1));
        // SAFETY: Closing the read end.
        unsafe {
            libc::close(fds[0]);
        }
    }

    #[test]
    fn test_next_wake_ms_bounds() {
        let ms = Duration::from_millis;
        assert_eq!(next_wake_ms(&[]), 1000);
        assert_eq!(next_wake_ms(&[None, None]), 1000);
        assert_eq!(next_wake_ms(&[Some(ms(530)), Some(ms(500)), None]), 500);
        // Already due → 1 ms (never 0 = busy spin, never negative = sleep forever).
        assert_eq!(next_wake_ms(&[Some(Duration::ZERO)]), 1);
        assert_eq!(next_wake_ms(&[Some(Duration::from_micros(1500))]), 2);
        assert_eq!(next_wake_ms(&[Some(Duration::from_secs(3600))]), 1000);
        assert_eq!(next_wake_ms(&[Some(Duration::MAX)]), 1000);
    }
}
