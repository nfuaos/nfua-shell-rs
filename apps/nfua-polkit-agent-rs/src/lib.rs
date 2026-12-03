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
mod secret;
mod ui;

use std::collections::HashMap;
use std::env;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{self, detect_scale_strict, ShmSurface};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeCache, ThemeMode, ThemeTarget};
use nfua_common_rs::window_geom::{self, ZeroFlickerWindow};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, EventMask, KeyButMask, PropMode,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::agent::{AgentQueue, AuthRequest, OBJECT_PATH};
use crate::classify::RawIdentity;
use crate::helper::{HelperEvent, HelperSession};
use crate::kbd::KbdWatcher;
use crate::secret::{harden_memory, is_test_mode};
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
const XK_END: u32 = 0xff57;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_CAPS_LOCK: u32 = 0xffe5;
const XK_DELETE: u32 = 0xffff;

static SIG_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    SIG_STOP.store(true, Ordering::SeqCst);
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
// X11 Keymap Decoder (group-aware US + Ukrainian + Unicode safe)
// ---------------------------------------------------------------------------

struct KeymapTable {
    min_kc: u8,
    per: usize,
    syms: Vec<u32>,
}

impl KeymapTable {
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

    fn group0_keysym(&self, keycode: u8) -> u32 {
        self.lookup_sym(keycode, 0, false)
    }

    fn lookup_sym(&self, keycode: u8, group: usize, shifted: bool) -> u32 {
        if self.per == 0 || keycode < self.min_kc {
            return 0;
        }
        let base = (keycode - self.min_kc) as usize * self.per;
        let col = group * 2 + usize::from(shifted);
        let sym = if col < self.per {
            self.syms.get(base + col).copied().unwrap_or(0)
        } else {
            0
        };
        if sym != 0 {
            return sym;
        }
        let col0 = group * 2;
        if col0 < self.per {
            let s0 = self.syms.get(base + col0).copied().unwrap_or(0);
            if s0 != 0 {
                return s0;
            }
        }
        let fallback_col = usize::from(shifted);
        if fallback_col < self.per {
            let sf = self.syms.get(base + fallback_col).copied().unwrap_or(0);
            if sf != 0 {
                return sf;
            }
        }
        self.syms.get(base).copied().unwrap_or(0)
    }

    fn decode_char(&self, keycode: u8, state: KeyButMask, group: usize) -> Option<char> {
        let shift = state.contains(KeyButMask::SHIFT);
        let caps = state.contains(KeyButMask::LOCK);
        let numlock = state.contains(KeyButMask::MOD2);
        let base_sym = self.lookup_sym(keycode, group, false);
        let shifted_sym = self.lookup_sym(keycode, group, true);
        // X11 keypad keys put navigation keysyms (KP_Insert/KP_End/...) at level 0
        // and digits/decimal (KP_0..KP_9, KP_Decimal, KP_Separator) at level 1,
        // selected when NumLock (MOD2) XOR Shift is active.
        let is_keypad_numlock = matches!(shifted_sym, 0xffb0..=0xffb9 | 0xffae | 0xffac);
        let is_letter = keysym_to_char(base_sym).is_some_and(char::is_alphabetic);
        let effective_shift = if is_keypad_numlock {
            numlock ^ shift
        } else if is_letter {
            shift ^ caps
        } else {
            shift
        };
        let sym = if effective_shift {
            if shifted_sym != 0 {
                shifted_sym
            } else {
                base_sym
            }
        } else {
            base_sym
        };
        let ch = keysym_to_char(sym)?;
        if is_letter && effective_shift && shifted_sym == base_sym {
            ch.to_uppercase().next()
        } else {
            Some(ch)
        }
    }
}

fn keysym_to_char(ks: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&ks) || (0x00a0..=0x00ff).contains(&ks) {
        return char::from_u32(ks);
    }
    if (0x0100_0100..=0x0110_ffff).contains(&ks) {
        return char::from_u32(ks & 0x00ff_ffff);
    }
    // Standard X11 Numpad / Keypad character keysyms
    match ks {
        0xffb0..=0xffb9 => return char::from_u32(('0' as u32) + (ks - 0xffb0)),
        0xffae => return Some('.'),
        0xffac => return Some(','),
        0xffaa => return Some('*'),
        0xffab => return Some('+'),
        0xffad => return Some('-'),
        0xffaf => return Some('/'),
        0xffbd => return Some('='),
        0xff80 => return Some(' '),
        _ => {}
    }
    // Standard X11 Cyrillic keysyms (including Ukrainian letters)
    let c = match ks {
        0x06a4 => 'є',
        0x06a6 => 'і',
        0x06a7 => 'ї',
        0x06ad => 'ґ',
        0x06b4 => 'Є',
        0x06b6 => 'І',
        0x06b7 => 'Ї',
        0x06bd => 'Ґ',
        0x06a3 => 'ё',
        0x06b3 => 'Ё',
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
    opened_at: Instant,
    timeout_sec: u64,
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
                    .ok_or_else(|| "Failed to initialize FreeType TextEngine".to_string())?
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

        window_geom::set_window_title(&conn, zf.window, "Authentication Required");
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
        let _ = conn.flush();

        let cursors = CursorManager::new(&conn, screen_num, scale);
        let clipboard = ClipboardManager::new(&conn).ok();
        let keymap = KeymapTable::from_connection(&conn);
        let helper = HelperSession::new(wake_pipe_w);

        Ok(Self {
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
            opened_at: Instant::now(),
            timeout_sec,
        })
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
        if self.last_theme_check.elapsed() >= Duration::from_millis(250) {
            self.last_theme_check = Instant::now();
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

    fn submit_approve(&mut self) -> bool {
        if self.state.demo {
            self.state.error_text.clear();
            self.state.info_text =
                "Preview mode: authorization dialog is ready (no system change).".into();
            self.state.clear_secret();
            return true;
        }
        let secret_buf = self.state.secret.take_secret();
        self.state.cursor_pos = 0;
        self.state.select_all = false;

        if self.state.awaiting_pam_prompt {
            self.state.awaiting_pam_prompt = false;
            self.state.set_busy(true, "Verifying response...");
            self.helper.submit_response(secret_buf);
            return true;
        }
        if self.state.busy {
            // Drop zeroizes `secret_buf` immediately.
            return false;
        }
        self.state.error_text.clear();
        let username = self
            .state
            .active_identity()
            .map(|i| i.username.clone())
            .unwrap_or_default();
        let cookie = self.request.cookie.clone();
        self.state.set_busy(true, "Verifying credentials...");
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
                    self.state.awaiting_pam_prompt = true;
                    self.state.prompt_label = prompt;
                    self.state.echo_on = echo_on;
                    self.state.revealed = false;
                    self.state.set_busy(false, "");
                    self.state.input_focused = true;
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
                    self.state.prompt_label = "Password:".into();
                    self.state.echo_on = false;
                    self.state.revealed = false;
                    self.state.input_focused = true;
                    self.state.error_text = if error.is_empty() {
                        "Incorrect password. Please try again.".into()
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

        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.count == 0 {
                        dirty = true;
                    }
                }
                Event::MappingNotify(_) => {
                    self.keymap = KeymapTable::from_connection(&self.conn);
                }
                Event::FocusIn(_) => {
                    if self.kbd.refresh() {
                        self.state.kbd_label = self.kbd.layout_label();
                        self.state.caps_on = self.kbd.caps_on();
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == self.zf.wm_protocols
                        && cm.data.as_data32().first().copied() == Some(self.zf.wm_delete_window)
                    {
                        self.state.clear_secret();
                        return (
                            DialogAction::FinishedCancel(
                                "Authentication dialog closed by user".into(),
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
                            self.state.input_focused = true;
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
                                    if idx < self.state.identities.len() {
                                        self.state.selected_identity = idx;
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
                                            "Authentication dialog was dismissed by the user"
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

                    if ks == XK_ESCAPE {
                        if self.state.dropdown_open {
                            self.state.dropdown_open = false;
                            dirty = true;
                        } else {
                            self.state.clear_secret();
                            return (
                                DialogAction::FinishedCancel(
                                    "Authentication dialog was dismissed by the user".into(),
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
                    } else if ks == XK_TAB {
                        self.state.input_focused = true;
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
                        if let Some(ref mut cb) = self.clipboard {
                            if let Some(mut pasted) =
                                cb.read_text(&self.conn, self.zf.window, false, Duration::from_millis(120))
                            {
                                self.state.insert_text(&pasted);
                                self.state.reset_caret_blink();
                                // SAFETY: Best-effort wipe of temporary paste buffer.
                                unsafe {
                                    crate::secret::wipe_slice(pasted.as_bytes_mut());
                                }
                                dirty = true;
                            }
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
                    } else if !ctrl {
                        if let Some(ch) =
                            self.keymap.decode_char(kp.detail, kp.state, self.kbd.active_group())
                        {
                            let mut buf = [0u8; 4];
                            self.state.insert_text(ch.encode_utf8(&mut buf));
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
            && self.opened_at.elapsed() >= Duration::from_secs(self.timeout_sec)
        {
            self.state.clear_secret();
            return (
                DialogAction::FinishedCancel("Authentication prompt timed out".into()),
                false,
            );
        }

        (DialogAction::Continue, dirty)
    }

    fn close(mut self) -> TextEngine {
        self.helper.cancel();
        self.state.clear_secret();
        if self.mapped {
            let _ = self.conn.unmap_window(self.zf.window);
            self.mapped = false;
        }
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
    shm_surface::configure_glibc_allocator();
    let _ = harden_memory(false);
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
        if !trimmed_after_dbus && dbus_ready.load(Ordering::Relaxed) {
            trimmed_after_dbus = true;
            shm_surface::trim_heap();
        }

        // 2. Process D-Bus cancellations & pending queue
        let mut next_req: Option<AuthRequest> = None;
        let mut cancel_active = false;
        if let Ok(mut g) = queue.lock() {
            let cancelled: Vec<String> = g.cancelled.drain(..).collect();
            for c in cancelled {
                if active.as_ref().is_some_and(|d| d.request.cookie == c) {
                    cancel_active = true;
                }
            }
            if cancel_active {
                if let Some(dlg) = active.take() {
                    dlg.request.cancel("Authentication canceled by PolicyKit daemon");
                    cached_text = Some(dlg.close());
                    shm_surface::trim_heap();
                }
            }
            if active.is_none() {
                next_req = g.pending.pop_front();
            }
        }

        if let Some(req) = next_req {
            if !test_mode && lockwatch::is_session_locked() {
                req.cancel("Session is locked");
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
                    Ok(dlg) => {
                        active = Some(dlg);
                    }
                    Err(e) => {
                        eprintln!("{APP}: dialog open failed: {e}");
                        req.cancel("Failed to display authentication dialog");
                    }
                }
            }
        }

        // 3. Process active dialog X11 + helper + theme/kbd events
        if let Some(ref mut dlg) = active {
            let mut dirty = dlg.check_theme_and_kbd();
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
                        d.request.complete_ok();
                        cached_text = Some(d.close());
                        shm_surface::trim_heap();
                    }
                    // Immediately wake next queued request if any
                    if let Ok(g) = queue.lock() {
                        if !g.pending.is_empty() {
                            g.wake();
                        }
                    }
                }
                DialogAction::FinishedCancel(reason) => {
                    if let Some(d) = active.take() {
                        d.request.cancel(&reason);
                        cached_text = Some(d.close());
                        shm_surface::trim_heap();
                    }
                    if let Ok(g) = queue.lock() {
                        if !g.pending.is_empty() {
                            g.wake();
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
                        old.request.cancel("Replaced by mock prompt");
                        cached_text = Some(old.close());
                    }
                    let mut details = HashMap::new();
                    details.insert("program".into(), "/usr/bin/nfua-settings".into());
                    details.insert("unit".into(), "system-tuning".into());
                    let req = AuthRequest {
                        action_id: "io.github.nfuaos.settings.apply".into(),
                        message: if rest.is_empty() {
                            "Authentication is required to apply system configuration changes"
                                .into()
                        } else {
                            rest.to_string()
                        },
                        details,
                        cookie: "mock-cookie-1".into(),
                        identities: vec![RawIdentity::UnixUser(classify::current_uid())],
                        reply: None,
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
                        d.request.cancel("Hidden via IPC");
                        cached_text = Some(d.close());
                        shm_surface::trim_heap();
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

        // 5. Block cleanly in `poll()` until an X11, IPC, KBD, or D-Bus/helper wakeup arrives.
        let mut pfds = [
            libc::pollfd {
                fd: sfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_r,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: active.as_ref().map(|d| d.x_fd()).unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: active.as_ref().map(|d| d.kbd_fd()).unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout_ms = if active.is_some() { 100 } else { -1 };
        // SAFETY: Valid array of 4 `pollfd` structs.
        unsafe {
            libc::poll(pfds.as_mut_ptr(), 4, timeout_ms);
        }
    }

    stop_flag.store(true, Ordering::SeqCst);
    if let Some(d) = active.take() {
        d.request.cancel("Authentication agent shutting down");
        d.close();
    }
    if let Ok(mut g) = queue.lock() {
        g.cancel_all("Authentication agent shutting down");
    }
    let _ = dbus_thread.join();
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
                "Format partition /dev/nvme0n1p3 as ext4 (all existing data on this volume will be erased)"
                    .into(),
            details,
            cookie: "demo-destructive-cookie".into(),
            identities: idents,
            reply: None,
        }
    } else {
        let mut details = HashMap::new();
        details.insert("program".into(), "/usr/bin/nfua-settings".into());
        details.insert("unit".into(), "system-tuning".into());
        AuthRequest {
            action_id: "io.github.nfuaos.settings.apply".into(),
            message: "Authentication is required to apply system configuration changes".into(),
            details,
            cookie: "demo-standard-cookie".into(),
            identities: idents,
            reply: None,
        }
    }
}

fn run_preview(opts: PreviewOpts) -> i32 {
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

        let mut pfds = [
            libc::pollfd {
                fd: dlg.x_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: dlg.kbd_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: test_srv.as_ref().map(|s| s.listener_fd()).unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: Valid array of 3 `pollfd` structs.
        unsafe {
            libc::poll(pfds.as_mut_ptr(), 3, 100);
        }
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
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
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
mod tests {
    use super::*;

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
}
