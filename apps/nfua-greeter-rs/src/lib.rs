//! `nfua-greeter-rs`: Native Rust LightDM Login Greeter with 1:1 NFUA Lock/Login Screen parity.
//!
//! Features:
//! - Exact 1:1 Lock/Login Screen look (`default_picture` beams & glow or wallpaper + 1/8 acrylic
//!   blur/dim scrim, bottom-left 120px Arial clock & date curtain sliding smoothly up to centered
//!   192px circular avatar + username + password box with reveal-eye, Caps Lock tooltip, submit
//!   arrow, bottom-left user list switcher, bottom-right Layout / Network / Session / Accessibility
//!   / Power controls & menus, and canonical strict 90-degree sharp 3x3 NFUA emblem via
//!   `nfua_common_rs::dialogs::draw_nfua_logo_3x3`).
//! - Real LightDM greeter protocol (`liblightdm-gobject-1.so.0` via `dlopen`, fail-closed safe)
//!   + `--preview` / `--test-mode` / `--demo` using `MockBackend` (never touches live LightDM!).
//! - Zero-flicker banded MIT-SHM + offscreen X11 `Pixmap` atomic `copy_area` presentation
//!   (`~10 MB` RSS even at full 4K 3840x2160, `< 15 ms` startup) and HiDPI `CursorManager`.

mod artwork;
mod conf;
mod ldm;
mod render;
mod xkb;

use std::env;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::ipc;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, XK_ESCAPE, XK_RETURN, XK_SPACE,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::json;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, BackPixmap, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux,
    EventMask, Gcontext, Gravity, InputFocus, KeyButMask, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::conf::{GreeterConfig, ScaleSetting};
use crate::ldm::{
    GreeterBackend, LdmEvent, MockBackend, PowerAction, RealLightDmBackend, SecretBuf,
};
use crate::render::{
    BandPresenter, GreeterAssets, GreeterModel, OpenMenu, ViewState, WRONG_TEXT,
};
use crate::xkb::{CtrlShiftChord, ScreenOutput, XkbHandle};

const EXIT_OK: i32 = 0;
const EXIT_FAIL: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_GUARD: i32 = 3;

const XK_BACKSPACE: u32 = 0xff08;
const XK_DELETE: u32 = 0xffff;
const XK_KP_DELETE: u32 = 0xff9f;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_CAPS_LOCK: u32 = 0xffe5;
const XK_NUM_LOCK: u32 = 0xff7f;
const XK_ALT_L: u32 = 0xffe9;
const XK_ALT_R: u32 = 0xffea;
const XK_SUPER_L: u32 = 0xffeb;
const XK_SUPER_R: u32 = 0xffec;
const XK_MENU: u32 = 0xff67;
const XK_ISO_LEVEL3_SHIFT: u32 = 0xfe03;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Overwrite a plain-text password copy with zeros before its memory is freed.
fn zeroize_string(s: String) {
    let mut bytes = s.into_bytes();
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, aligned `&mut u8`; the volatile write keeps the wipe from
        // being optimized away as a dead store.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

fn log_msg(msg: &str) {
    eprintln!("nfua-greeter-rs: {msg}");
}

// ---------------------------------------------------------------------------
// Slide animation helper (OutCubic, 300 ms up / 220 ms down, 1:1 with lockui.py)
// ---------------------------------------------------------------------------

struct SlideAnim {
    active: bool,
    start_val: f32,
    end_val: f32,
    started_at: Instant,
    duration_ms: f32,
}

impl Default for SlideAnim {
    fn default() -> Self {
        Self {
            active: false,
            start_val: 0.0,
            end_val: 0.0,
            started_at: Instant::now(),
            duration_ms: 300.0,
        }
    }
}

impl SlideAnim {
    fn start(&mut self, from: f32, to: f32) {
        if (from - to).abs() < 1e-3 {
            self.active = false;
            return;
        }
        self.active = true;
        self.start_val = from;
        self.end_val = to;
        self.started_at = Instant::now();
        self.duration_ms = if to > from { 300.0 } else { 220.0 };
    }

    fn stop(&mut self) {
        self.active = false;
    }

    fn step(&mut self) -> Option<f32> {
        if !self.active {
            return None;
        }
        let t = (self.started_at.elapsed().as_secs_f32() * 1000.0 / self.duration_ms).clamp(0.0, 1.0);
        // QEasingCurve::OutCubic: 1 - (1 - t)^3
        let eased = 1.0 - (1.0 - t).powi(3);
        let val = self.start_val + (self.end_val - self.start_val) * eased;
        if t >= 1.0 {
            self.active = false;
            Some(self.end_val)
        } else {
            Some(val)
        }
    }
}

// ---------------------------------------------------------------------------
// Controller: owns backend, secret buffer, state transitions, and input handling
// ---------------------------------------------------------------------------

struct Controller<B: GreeterBackend> {
    backend: B,
    model: GreeterModel,
    pw: SecretBuf,
    waiting_prompt: bool,
    pending_submit: bool,
    said_before: String,
    in_signin_auth: bool,
    autologin_cancelled: bool,
    starting: bool,
    preview_mode: bool,
    chord: CtrlShiftChord,
    anim: SlideAnim,
    last_activity: Instant,
    pending_session_user: Option<(String, Instant)>,
    should_exit_ok: bool,
    ui_state_path: Option<PathBuf>,
    last_state_json: String,
}

impl<B: GreeterBackend> Controller<B> {
    fn new(backend: B, model: GreeterModel, preview_mode: bool, ui_state_path: Option<PathBuf>) -> Self {
        Self {
            backend,
            model,
            pw: SecretBuf::new(),
            waiting_prompt: true,
            pending_submit: false,
            said_before: String::new(),
            in_signin_auth: false,
            autologin_cancelled: false,
            starting: false,
            preview_mode,
            chord: CtrlShiftChord::default(),
            anim: SlideAnim::default(),
            last_activity: Instant::now(),
            pending_session_user: None,
            should_exit_ok: false,
            ui_state_path,
            last_state_json: String::new(),
        }
    }

    fn init_backend(&mut self) -> Result<(), String> {
        let resettable = self.model.cfg.resettable;
        let hints = self.backend.connect(resettable).map_err(|e| e.to_string())?;
        if !self.preview_mode {
            log_msg(&format!(
                "connected (default session {:?}, lock {}, select {:?})",
                hints.default_session, hints.lock_hint, hints.select_user
            ));
        }
        self.load_users_and_sessions(&hints);
        self.refresh_power_items();
        Ok(())
    }

    fn load_users_and_sessions(&mut self, hints: &ldm::GreeterHints) {
        let users = if hints.hide_users {
            Vec::new()
        } else {
            self.backend.users()
        };
        let names: Vec<String> = users.iter().map(|u| u.name.clone()).collect();
        let signed_in: Vec<String> = users
            .iter()
            .filter(|u| u.logged_in)
            .map(|u| u.name.clone())
            .collect();
        let times = if users.len() > 1 {
            self.backend.login_times(&names)
        } else {
            Default::default()
        };
        let cached = if self.preview_mode {
            String::new()
        } else {
            conf::load_last_user()
        };
        let (chosen, _why) = conf::choose_user(
            &names,
            &hints.select_user,
            &hints.autologin_user,
            hints.autologin_timeout,
            &times,
            &cached,
            &signed_in,
        );
        self.model.manual = hints.hide_users || hints.show_manual_login || users.is_empty();
        self.model.sel = names
            .iter()
            .position(|n| n == &chosen)
            .map(|i| i as i32)
            .unwrap_or(-1);
        self.model.users = users;

        let sessions = self.backend.sessions();
        let preferred = if !self.model.cfg.session.is_empty() {
            self.model.cfg.session.as_str()
        } else if !hints.default_session.is_empty() {
            hints.default_session.as_str()
        } else {
            ""
        };
        self.model.session_index = sessions
            .iter()
            .position(|s| s.key == preferred)
            .unwrap_or(0);
        self.model.sessions = sessions;
    }

    fn refresh_power_items(&mut self) {
        let mut items = Vec::new();
        for act in [
            PowerAction::Suspend,
            PowerAction::Shutdown,
            PowerAction::Restart,
        ] {
            if self.backend.can_power(act) {
                items.push(act);
            }
        }
        self.model.power_items = items;
    }

    fn selected_user_name(&self) -> Option<String> {
        if self.model.sel >= 0 && (self.model.sel as usize) < self.model.users.len() {
            Some(self.model.users[self.model.sel as usize].name.clone())
        } else {
            None
        }
    }

    fn placeholder(text: &str, secret: bool) -> String {
        let t = text.trim().trim_end_matches(':').trim();
        let low = t.to_ascii_lowercase();
        if secret && matches!(low.as_str(), "password" | "пароль" | "") {
            return "Password".to_string();
        }
        if !secret && matches!(low.as_str(), "login" | "username" | "user name" | "") {
            return "User name".to_string();
        }
        t.to_string()
    }

    fn wipe_secret(&mut self) {
        self.pw.wipe();
        self.model.select_all = false;
        self.model.dots = 0;
        self.drop_revealed();
    }

    /// Hide the revealed password and zero its plain-text copy before freeing it.
    fn drop_revealed(&mut self) {
        if let Some(old) = self.model.revealed_text.take() {
            zeroize_string(old);
        }
    }

    fn sync_reveal(&mut self) {
        if self.model.revealed_text.is_some() {
            if self.pw.is_empty() || !self.model.secret {
                self.drop_revealed();
            } else {
                let fresh = self.pw.as_str().to_string();
                if let Some(old) = self.model.revealed_text.replace(fresh) {
                    zeroize_string(old);
                }
            }
        }
    }

    fn start_auth(&mut self) {
        self.wipe_secret();
        self.model.text.clear();
        self.model.message.clear();
        self.said_before.clear();
        if self.model.sel >= 0 {
            self.model.prompt = "Password".to_string();
            self.model.secret = true;
        } else {
            self.model.prompt = "User name".to_string();
            self.model.secret = false;
        }
        self.waiting_prompt = true;
        self.pending_submit = false;
        if self.backend.in_authentication() {
            let _ = self.backend.cancel_authentication();
        }
        let user = self.selected_user_name();
        match self.backend.authenticate(user.as_deref()) {
            Ok(()) => {
                self.in_signin_auth = true;
            }
            Err(e) => {
                self.show_notice(&format!("Couldn't start signing in.\n{e}"));
            }
        }
    }

    fn cancel_auth(&mut self) {
        self.wipe_secret();
        self.pending_submit = false;
        self.in_signin_auth = false;
        let _ = self.backend.cancel_authentication();
    }

    fn show_notice(&mut self, msg: &str) {
        self.wipe_secret();
        self.model.notice = msg.to_string();
        self.model.state = ViewState::Notice;
        self.model.open_menu = OpenMenu::None;
    }

    fn cancel_autologin(&mut self) {
        if !self.autologin_cancelled && self.backend.hints().autologin_timeout > 0 {
            self.autologin_cancelled = true;
            self.backend.cancel_autologin();
        }
    }

    fn lift(&mut self, instant: bool) {
        self.cancel_autologin();
        if self.model.state == ViewState::Lock {
            self.model.state = ViewState::Signin;
        }
        if instant {
            self.anim.stop();
            self.model.slide = 1.0;
        } else {
            self.anim.start(self.model.slide, 1.0);
        }
        if !self.in_signin_auth && self.model.state == ViewState::Signin {
            self.start_auth();
        }
        self.touch();
    }

    fn back_to_clock(&mut self) {
        self.cancel_auth();
        self.model.open_menu = OpenMenu::None;
        self.model.message.clear();
        self.model.notice.clear();
        self.model.hover = None;
        self.model.pressed = None;
        self.model.state = ViewState::Lock;
        self.anim.start(self.model.slide, 0.0);
    }

    fn touch(&mut self) {
        self.last_activity = Instant::now();
    }

    fn submit(&mut self) {
        if self.model.state != ViewState::Signin {
            return;
        }
        if self.waiting_prompt {
            self.pending_submit = true;
            self.model.state = ViewState::Busy;
            return;
        }
        self.model.state = ViewState::Busy;
        if !self.model.message.is_empty() {
            self.said_before = self.model.message.clone();
        }
        self.model.message.clear();
        self.drop_revealed();

        let res = if self.model.secret {
            self.backend.respond_secret(&mut self.pw)
        } else {
            self.backend.respond_text(&self.model.text)
        };
        self.wipe_secret();
        self.model.text.clear();
        if let Err(e) = res {
            self.show_notice(&format!("Couldn't sign in.\n{e}"));
        }
    }

    fn ok(&mut self) {
        self.model.state = ViewState::Signin;
        self.model.notice.clear();
        self.start_auth();
    }

    fn type_char(&mut self, ch: char) {
        if self.model.state != ViewState::Signin || ch.is_control() {
            return;
        }
        if std::mem::take(&mut self.model.select_all) {
            // Typing over a selection replaces it; a revealed password stays revealed.
            let keep_reveal = self.model.revealed_text.is_some();
            self.clear_input();
            if keep_reveal && self.model.secret {
                self.model.revealed_text = Some(String::new());
            }
        }
        if self.model.secret {
            self.pw.push_char(ch);
            self.model.dots = self.pw.len_chars();
            self.sync_reveal();
        } else if self.model.text.chars().count() < 256 {
            self.model.text.push(ch);
        }
    }

    fn backspace(&mut self) {
        if std::mem::take(&mut self.model.select_all) {
            self.clear_input();
            return;
        }
        if self.model.secret {
            self.pw.pop_char();
            self.model.dots = self.pw.len_chars();
            self.sync_reveal();
        } else {
            self.model.text.pop();
        }
    }

    fn clear_input(&mut self) {
        self.wipe_secret();
        self.model.text.clear();
    }

    /// Ctrl+A: select the whole field (only when it has content), like any text box.
    fn select_all(&mut self) {
        let has_content = if self.model.secret {
            !self.pw.is_empty()
        } else {
            !self.model.text.is_empty()
        };
        self.model.select_all = has_content;
    }

    fn toggle_reveal(&mut self) {
        if !self.model.secret || self.pw.is_empty() {
            self.drop_revealed();
            return;
        }
        if self.model.revealed_text.is_some() {
            self.drop_revealed();
        } else {
            self.model.revealed_text = Some(self.pw.as_str().to_string());
        }
    }

    fn selected_session_key(&self, user: &str) -> Option<String> {
        if let Some(s) = self.model.sessions.get(self.model.session_index) {
            return Some(s.key.clone());
        }
        if !self.model.cfg.session.is_empty() {
            return Some(self.model.cfg.session.clone());
        }
        if let Some(u) = self.model.users.iter().find(|u| u.name == user) {
            if !u.session.is_empty() {
                return Some(u.session.clone());
            }
        }
        let def = self.backend.hints().default_session;
        if def.is_empty() { None } else { Some(def) }
    }

    fn start_session(&mut self, user: &str) {
        if self.starting {
            return;
        }
        self.starting = true;
        let sess = self.selected_session_key(user);
        if let Err(e) = self.backend.start_session(sess.as_deref()) {
            self.starting = false;
            self.show_notice(&format!("Couldn't start the session.\n{e}"));
            return;
        }
        if !self.preview_mode {
            conf::save_last_user(user);
            if !self.model.cfg.resettable {
                self.should_exit_ok = true;
            }
        } else {
            // In preview mode, show Welcome briefly and stay interactive
            self.starting = false;
        }
    }

    fn open_sessions_text(&self, verb: &str) -> String {
        let names: Vec<String> = self
            .model
            .users
            .iter()
            .filter(|u| u.logged_in)
            .map(|u| {
                if u.display_name.is_empty() {
                    u.name.clone()
                } else {
                    u.display_name.clone()
                }
            })
            .collect();
        if names.is_empty() {
            format!("A session is still open on this PC.\nSign it out first, or {verb} from its desktop.")
        } else if names.len() == 1 {
            format!(
                "{} is still signed in to this PC.\nSign out of {} first, or {verb} from its desktop.",
                names[0], names[0]
            )
        } else {
            let last = names.last().cloned().unwrap_or_default();
            let head = names[..names.len() - 1].join(", ");
            format!(
                "{head} and {last} are still signed in to this PC.\nSign out of them first, or {verb} from their desktops."
            )
        }
    }

    fn do_power(&mut self, action: PowerAction) {
        if action != PowerAction::Suspend {
            self.cancel_auth();
            self.model.state = ViewState::Bye;
            self.model.bye_text = match action {
                PowerAction::Shutdown => "Shutting down".to_string(),
                PowerAction::Restart => "Restarting".to_string(),
                PowerAction::Suspend => String::new(),
            };
        }
        match self.backend.do_power(action) {
            Ok(()) => {
                if action == PowerAction::Suspend {
                    self.back_to_clock();
                }
            }
            Err(e) => {
                self.model.state = ViewState::Signin;
                let why = if e.auth_refused {
                    self.open_sessions_text(action.verb())
                } else {
                    e.message
                };
                self.show_notice(&format!("Couldn't {}.\n{why}", action.verb()));
            }
        }
    }

    fn pump_backend(&mut self) -> bool {
        let mut dirty = false;
        for ev in self.backend.pump_events() {
            dirty = true;
            match ev {
                LdmEvent::Prompt { text, secret } => {
                    let first = self.waiting_prompt;
                    self.waiting_prompt = false;
                    let new_prompt = Self::placeholder(&text, secret);
                    if !first || (new_prompt != self.model.prompt || secret != self.model.secret) {
                        if !(first && secret && self.model.secret) {
                            self.wipe_secret();
                            self.model.text.clear();
                        }
                    }
                    self.model.prompt = new_prompt;
                    self.model.secret = secret;
                    if self.model.state == ViewState::Busy {
                        self.model.state = ViewState::Signin;
                    }
                    if self.pending_submit {
                        self.pending_submit = false;
                        self.submit();
                    }
                }
                LdmEvent::Message { text, is_error } => {
                    if is_error && !self.preview_mode {
                        log_msg(&format!("PAM error: {}", text.trim()));
                    }
                    let clean: String = text
                        .chars()
                        .filter(|&c| !c.is_control() || c == '\n')
                        .collect();
                    let new_lines: Vec<String> = clean
                        .lines()
                        .map(|l| l.trim().chars().take(200).collect::<String>())
                        .filter(|l| !l.is_empty())
                        .collect();
                    if !new_lines.is_empty() {
                        let mut combined: Vec<String> = self
                            .model
                            .message
                            .lines()
                            .map(String::from)
                            .collect();
                        combined.extend(new_lines);
                        let start = combined.len().saturating_sub(4);
                        self.model.message = combined[start..].join("\n");
                    }
                }
                LdmEvent::AuthComplete => {
                    self.in_signin_auth = false;
                    if self.backend.is_authenticated() {
                        let user = self.backend.authentication_user();
                        self.model.state = ViewState::Welcome;
                        self.pending_session_user =
                            Some((user, Instant::now() + Duration::from_millis(60)));
                    } else {
                        self.wipe_secret();
                        self.model.text.clear();
                        let default_msg = if self.model.sel >= 0 {
                            WRONG_TEXT
                        } else {
                            "The user name or password is incorrect. Try again."
                        };
                        let msg = if !self.model.message.is_empty() {
                            self.model.message.clone()
                        } else if !self.said_before.is_empty() {
                            format!("{default_msg}\n{}", self.said_before)
                        } else {
                            String::new()
                        };
                        self.said_before.clear();
                        if self.model.sel >= 0 {
                            self.model.state = ViewState::Wrong;
                            self.model.message = msg;
                        } else {
                            self.model.notice = if msg.is_empty() {
                                default_msg.to_string()
                            } else {
                                msg
                            };
                            self.model.state = ViewState::Notice;
                        }
                    }
                }
                LdmEvent::AutologinExpired => {
                    let _ = self.backend.authenticate_autologin();
                }
                LdmEvent::Idle | LdmEvent::Reset => {
                    self.cancel_auth();
                    self.starting = false;
                    self.anim.stop();
                    self.model.state = ViewState::Lock;
                    self.model.slide = 0.0;
                    self.model.open_menu = OpenMenu::None;
                    self.model.message.clear();
                    self.model.notice.clear();
                    let hints = self.backend.hints();
                    self.load_users_and_sessions(&hints);
                    self.refresh_power_items();
                }
            }
        }
        if let Some((ref user, when)) = self.pending_session_user {
            if Instant::now() >= when {
                let u = user.clone();
                self.pending_session_user = None;
                self.start_session(&u);
                dirty = true;
            }
        }
        dirty
    }

    /// Earliest controller deadline: the delayed session start or the idle return to the clock.
    fn next_deadline(&self, idle_timeout_live: bool) -> Option<Instant> {
        let mut dl = self.pending_session_user.as_ref().map(|(_, when)| *when);
        if idle_timeout_live
            && matches!(
                self.model.state,
                ViewState::Signin | ViewState::Wrong | ViewState::Notice
            )
        {
            let idle = self.last_activity + Duration::from_secs(self.model.cfg.idle_seconds as u64);
            dl = Some(dl.map_or(idle, |d| d.min(idle)));
        }
        dl
    }

    fn set_layout(&mut self, group: usize, xkb_h: Option<&XkbHandle>) {
        if group >= self.model.layout_codes.len() {
            return;
        }
        if let Some(xh) = xkb_h {
            xh.lock_group(group);
        }
        self.model.layout_index = group;
        self.model.layout_label = xkb::layout_label(&self.model.layout_codes[group]);
    }

    fn next_layout(&mut self, xkb_h: Option<&XkbHandle>) {
        if self.model.layout_codes.len() > 1 {
            let next = (self.model.layout_index + 1) % self.model.layout_codes.len();
            self.set_layout(next, xkb_h);
        }
    }

    fn sync_xkb(&mut self, xkb_h: Option<&XkbHandle>) -> bool {
        let Some(xh) = xkb_h else {
            return false;
        };
        let (group, caps) = xh.kbd_state();
        let g = if group < self.model.layout_codes.len() {
            group
        } else {
            0
        };
        let label = self
            .model
            .layout_codes
            .get(g)
            .map(|c| xkb::layout_label(c))
            .unwrap_or_else(|| self.model.layout_label.clone());
        if label != self.model.layout_label
            || caps != self.model.caps
            || g != self.model.layout_index
        {
            self.model.layout_label = label;
            self.model.caps = caps;
            self.model.layout_index = g;
            return true;
        }
        false
    }

    fn on_key_press(
        &mut self,
        keycode: u8,
        state: KeyButMask,
        pkeys: &PhysicalKeys,
        xkb_h: Option<&XkbHandle>,
    ) -> bool {
        let (shift, ctrl, alt, caps_mod) = xkb::mod_flags(state);
        let base_ks = pkeys.group0_keysym(keycode);
        self.cancel_autologin();

        // Track Ctrl+Shift chord on press
        if self.chord.on_press(base_ks) {
            return false;
        }
        if matches!(
            base_ks,
            XK_ALT_L
                | XK_ALT_R
                | XK_SUPER_L
                | XK_SUPER_R
                | XK_CAPS_LOCK
                | XK_NUM_LOCK
                | XK_MENU
                | XK_ISO_LEVEL3_SHIFT
        ) {
            return self.sync_xkb(xkb_h);
        }

        if matches!(
            self.model.state,
            ViewState::Busy | ViewState::Welcome | ViewState::Bye
        ) || self.starting
        {
            return false;
        }

        let effective_caps = caps_mod || self.model.caps;
        let level3 = xkb_h.is_some_and(|xh| u16::from(state) & xh.level3_mask() != 0);
        let char_ks = xkb_h
            .map(|xh| xh.keysym_for(keycode, self.model.layout_index, shift, effective_caps, level3))
            .filter(|&k| k != 0)
            .unwrap_or_else(|| pkeys.shifted_keysym(keycode, shift || effective_caps));
        let typed = xkb::keysym_to_char(char_ks);
        let ctrl_only = ctrl && !alt;

        if self.model.state == ViewState::Lock {
            self.lift(false);
            if let Some(ch) = typed {
                if !ch.is_control() && ch != ' ' && !ctrl_only {
                    self.type_char(ch);
                }
            }
            return true;
        }

        self.touch();

        if self.model.open_menu != OpenMenu::None {
            if base_ks == XK_ESCAPE {
                self.model.open_menu = OpenMenu::None;
                return true;
            }
            self.model.open_menu = OpenMenu::None;
        }

        if matches!(self.model.state, ViewState::Wrong | ViewState::Notice) {
            if matches!(base_ks, XK_RETURN | XK_KP_ENTER | XK_ESCAPE | XK_SPACE) {
                self.ok();
                return true;
            }
            return false;
        }

        match base_ks {
            XK_ESCAPE => {
                self.back_to_clock();
                true
            }
            XK_RETURN | XK_KP_ENTER => {
                self.submit();
                true
            }
            XK_BACKSPACE => {
                if ctrl_only {
                    self.clear_input();
                } else {
                    self.backspace();
                }
                true
            }
            XK_DELETE | XK_KP_DELETE => {
                // The caret always sits at the end, so Delete only removes a selection.
                if std::mem::take(&mut self.model.select_all) {
                    self.clear_input();
                }
                true
            }
            0x0075 | 0x0055 if ctrl_only => {
                // Ctrl+U clears password
                self.clear_input();
                true
            }
            0x0061 | 0x0041 if ctrl_only => {
                self.select_all();
                true
            }
            _ if ctrl_only => false,
            _ => {
                if let Some(ch) = typed {
                    self.type_char(ch);
                    true
                } else {
                    // Arrows / Home / End etc. drop a Ctrl+A selection like any text box.
                    std::mem::take(&mut self.model.select_all)
                }
            }
        }
    }

    fn on_key_release(&mut self, keycode: u8, pkeys: &PhysicalKeys, xkb_h: Option<&XkbHandle>) -> bool {
        let base_ks = pkeys.group0_keysym(keycode);
        let mut dirty = false;
        if self.chord.on_release(base_ks) {
            self.next_layout(xkb_h);
            dirty = true;
        }
        if self.sync_xkb(xkb_h) {
            dirty = true;
        }
        dirty
    }

    fn activate(&mut self, name: &str, xkb_h: Option<&XkbHandle>) {
        if matches!(
            self.model.state,
            ViewState::Busy | ViewState::Welcome | ViewState::Bye
        ) {
            return;
        }
        let is_menu_btn = matches!(name, "power" | "layout" | "session" | "a11y")
            || name.starts_with("menu")
            || name.starts_with("lmenu")
            || name.starts_with("smenu")
            || name.starts_with("amenu");
        if !is_menu_btn {
            self.model.open_menu = OpenMenu::None;
        }
        if name != "eye" {
            self.model.select_all = false;
        }

        match name {
            "arrow" if self.model.state == ViewState::Signin => self.submit(),
            "eye" if self.model.state == ViewState::Signin => self.toggle_reveal(),
            "ok" if matches!(self.model.state, ViewState::Wrong | ViewState::Notice) => self.ok(),
            "power" => {
                self.model.open_menu = if self.model.open_menu == OpenMenu::Power {
                    OpenMenu::None
                } else {
                    OpenMenu::Power
                };
            }
            "layout" => {
                if self.model.layout_codes.len() > 1 {
                    self.model.open_menu = if self.model.open_menu == OpenMenu::Layout {
                        OpenMenu::None
                    } else {
                        OpenMenu::Layout
                    };
                }
            }
            "session" => {
                if !self.model.sessions.is_empty() {
                    self.model.open_menu = if self.model.open_menu == OpenMenu::Session {
                        OpenMenu::None
                    } else {
                        OpenMenu::Session
                    };
                }
            }
            "a11y" => {
                self.model.open_menu = if self.model.open_menu == OpenMenu::Accessibility {
                    OpenMenu::None
                } else {
                    OpenMenu::Accessibility
                };
            }
            s if s.starts_with("menu:") => {
                self.model.open_menu = OpenMenu::None;
                let label = &s[5..];
                if let Some(act) = self
                    .model
                    .power_items
                    .iter()
                    .copied()
                    .find(|a| a.label() == label)
                {
                    self.do_power(act);
                }
            }
            s if s.starts_with("lmenu:") => {
                self.model.open_menu = OpenMenu::None;
                if let Ok(idx) = s[6..].parse::<usize>() {
                    self.set_layout(idx, xkb_h);
                }
            }
            s if s.starts_with("smenu:") => {
                self.model.open_menu = OpenMenu::None;
                if let Ok(idx) = s[6..].parse::<usize>() {
                    if idx < self.model.sessions.len() {
                        self.model.session_index = idx;
                    }
                }
            }
            "amenu:high_contrast" => {
                self.model.high_contrast = !self.model.high_contrast;
            }
            "amenu:large_text" => {
                self.model.large_text = !self.model.large_text;
            }
            "amenu:smooth_text" => {
                self.model.cfg.smooth_text = !self.model.cfg.smooth_text;
            }
            s if s.starts_with("user:") => {
                let idx = if s == "user:other" {
                    Some(-1)
                } else {
                    s[5..]
                        .parse::<i32>()
                        .ok()
                        .filter(|&i| i >= 0 && (i as usize) < self.model.users.len())
                };
                let Some(idx) = idx else {
                    return;
                };
                if idx != self.model.sel || self.model.state != ViewState::Signin {
                    self.model.sel = idx;
                    self.model.state = ViewState::Signin;
                    self.start_auth();
                }
            }
            _ => {}
        }
    }

    fn dump_state(&mut self, force: bool) {
        let Some(ref path) = self.ui_state_path else {
            return;
        };
        let rects_json: serde_json::Map<String, serde_json::Value> = self
            .model
            .rects
            .iter()
            .map(|(k, r)| (k.clone(), json!([r.x, r.y, r.w, r.h])))
            .collect();
        let val = json!({
            "pid": std::process::id(),
            "state": self.model.state.as_str(),
            "slide": (self.model.slide * 100.0).round() / 100.0,
            "dots": self.model.dots,
            "revealed": self.model.revealed_text.is_some(),
            "select_all": self.model.select_all,
            "text": if self.model.secret { "" } else { &self.model.text },
            "prompt": self.model.prompt,
            "secret": self.model.secret,
            "message": self.model.message,
            "notice": self.model.notice,
            "layout": self.model.layout_label,
            "caps": self.model.caps,
            "power_menu": self.model.open_menu == OpenMenu::Power,
            "layout_menu": self.model.open_menu == OpenMenu::Layout,
            "session_menu": self.model.open_menu == OpenMenu::Session,
            "a11y_menu": self.model.open_menu == OpenMenu::Accessibility,
            "high_contrast": self.model.high_contrast,
            "large_text": self.model.large_text,
            "smooth_text": self.model.cfg.smooth_text,
            "session": self.model.sessions.get(self.model.session_index).map(|s| s.key.as_str()).unwrap_or(""),
            "power_items": self.model.power_items.iter().map(|a| a.label()).collect::<Vec<_>>(),
            "users": self.model.users.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(),
            "sel": self.model.sel,
            "manual": self.model.manual,
            "hover": self.model.hover,
            "scale": self.model.scale,
            "rects": rects_json,
        });
        let s = val.to_string();
        if force || s != self.last_state_json {
            self.last_state_json = s.clone();
            let tmp = path.with_extension("tmp");
            if fs::write(&tmp, &s).is_ok() {
                let _ = fs::rename(&tmp, path);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Demo presets (exact 1:1 with greeter.py::DEMOS + extra NFUA states)
// ---------------------------------------------------------------------------

fn apply_demo_preset(demo: &str, ctl: &mut Controller<MockBackend>) {
    let m = &mut ctl.model;
    // Standard 2-layout set in demos so Layout menu & switcher match Python 1:1
    m.layout_codes = vec!["us".to_string(), "ua".to_string()];
    m.layout_items = vec![
        ("ENG".to_string(), "English (US)".to_string()),
        ("УКР".to_string(), "Ukrainian".to_string()),
    ];
    m.layout_index = 0;
    m.layout_label = "ENG".to_string();
    m.power_items = vec![PowerAction::Shutdown, PowerAction::Restart];

    match demo {
        "clock" => {
            m.state = ViewState::Lock;
            m.slide = 0.0;
        }
        "signin" => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
        }
        "typing" => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
            for ch in "123456789".chars() {
                ctl.pw.push_char(ch);
            }
            ctl.model.dots = ctl.pw.len_chars();
            ctl.model.hover = Some("arrow".to_string());
        }
        "reveal" => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
            for ch in "nfua2026".chars() {
                ctl.pw.push_char(ch);
            }
            ctl.model.dots = ctl.pw.len_chars();
            ctl.model.revealed_text = Some("nfua2026".to_string());
            ctl.model.hover = Some("eye".to_string());
        }
        "busy" => {
            m.state = ViewState::Busy;
            m.slide = 1.0;
            m.dots = 9;
        }
        "caps" => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
            for ch in "ABC".chars() {
                ctl.pw.push_char(ch);
            }
            ctl.model.dots = 3;
            ctl.model.caps = true;
        }
        "wrong" => {
            m.state = ViewState::Wrong;
            m.slide = 1.0;
            m.hover = Some("ok".to_string());
        }
        "power" => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
            m.power_items = vec![PowerAction::Sleep_or_Suspend(), PowerAction::Shutdown, PowerAction::Restart];
            m.open_menu = OpenMenu::Power;
            m.hover = Some("menu:Shut down".to_string());
        }
        "layout" => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
            m.open_menu = OpenMenu::Layout;
            m.hover = Some("lmenu:1".to_string());
        }
        "layout-ua" => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
            m.dots = 4;
            m.layout_index = 1;
            m.layout_label = "УКР".to_string();
        }
        "session" => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
            m.open_menu = OpenMenu::Session;
            m.hover = Some("smenu:0".to_string());
        }
        "a11y" => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
            m.open_menu = OpenMenu::Accessibility;
            m.hover = Some("amenu:high_contrast".to_string());
        }
        "users" => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
            m.manual = true;
        }
        "other-user" => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
            m.manual = true;
            m.sel = -1;
            m.prompt = "User name".to_string();
            m.secret = false;
            m.text = "maria".to_string();
        }
        "new-password" => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
            m.prompt = "New password".to_string();
            m.message = "You are required to change your password immediately (administrator enforced).".to_string();
        }
        "notice" => {
            m.state = ViewState::Notice;
            m.slide = 1.0;
            m.notice = "Couldn't shut down.\nalex is still signed in to this PC.\nSign out of alex first, or shut down from its desktop.".to_string();
        }
        "welcome" => {
            m.state = ViewState::Welcome;
            m.slide = 1.0;
        }
        _ => {
            m.state = ViewState::Signin;
            m.slide = 1.0;
        }
    }
}

impl PowerAction {
    #[allow(non_snake_case)]
    fn Sleep_or_Suspend() -> Self {
        Self::Suspend
    }
}

// ---------------------------------------------------------------------------
// X11 Window + Event Loop runner
// ---------------------------------------------------------------------------

struct RunOpts {
    preview: bool,
    fullscreen: bool,
    demo: Option<String>,
    shot: Option<PathBuf>,
    wallpaper: Option<PathBuf>,
    multi_user: bool,
    time_str: Option<String>,
    size_override: Option<(u32, u32)>,
    ui_state: Option<PathBuf>,
}

fn write_ready_marker(scale: f32) {
    if let Ok(p) = env::var("NFUA_GREETER_READY") {
        if !p.is_empty() {
            let _ = fs::write(format!("{p}.scale"), format!("{scale}\n"));
            let _ = fs::write(&p, format!("ready {}\n", std::process::id()));
        }
    }
}

fn set_frameless_fullscreen(conn: &RustConnection, win: Window) {
    // _MOTIF_WM_HINTS: flags = 2 (decorations), decorations = 0
    if let Ok(atom) = conn.intern_atom(false, b"_MOTIF_WM_HINTS").and_then(|c| Ok(c.reply())) {
        if let Ok(r) = atom {
            let hints: [u32; 5] = [2, 0, 0, 0, 0];
            let _ = conn.change_property32(PropMode::REPLACE, win, r.atom, r.atom, &hints);
        }
    }
    if let (Ok(st_a), Ok(fs_a)) = (
        conn.intern_atom(false, b"_NET_WM_STATE").and_then(|c| Ok(c.reply())),
        conn.intern_atom(false, b"_NET_WM_STATE_FULLSCREEN").and_then(|c| Ok(c.reply())),
    ) {
        if let (Ok(st), Ok(fs)) = (st_a, fs_a) {
            let _ = conn.change_property32(PropMode::REPLACE, win, st.atom, AtomEnum::ATOM, &[fs.atom]);
        }
    }
}

struct SecondaryCurtain {
    output_idx: usize,
    output: ScreenOutput,
    win: Window,
    gc: Gcontext,
    presenter: BandPresenter,
    assets: GreeterAssets,
}

impl SecondaryCurtain {
    fn create(
        conn: &RustConnection,
        root: Window,
        depth: u8,
        visual: u32,
        output_idx: usize,
        output: ScreenOutput,
        scale: f32,
        cfg: &GreeterConfig,
        high_contrast: bool,
        frameless: bool,
    ) -> Result<Self, String> {
        let win = conn.generate_id().map_err(|e| e.to_string())?;
        let gc = conn.generate_id().map_err(|e| e.to_string())?;
        let aux = CreateWindowAux::new()
            .background_pixmap(BackPixmap::NONE)
            .bit_gravity(Gravity::NORTH_WEST)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::ENTER_WINDOW
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::KEY_PRESS,
            );
        conn.create_window(
            depth,
            win,
            root,
            output.x as i16,
            output.y as i16,
            output.w.max(1) as u16,
            output.h.max(1) as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &aux,
        )
        .map_err(|e| e.to_string())?;
        let _ = conn.create_gc(gc, win, &CreateGCAux::new());
        let _ = conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"NFUA Login Curtain",
        );
        let _ = conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"nfua-greeter\0nfua-greeter\0",
        );
        if frameless {
            set_frameless_fullscreen(conn, win);
        }
        let assets = GreeterAssets::build(output.w.max(1), output.h.max(1), scale, cfg);
        let mut presenter = BandPresenter::new(conn, win, depth, output.w.max(1), output.h.max(1))?;
        let _ = presenter.render_backdrop_only(conn, win, gc, &assets, high_contrast);
        let _ = conn.map_window(win);
        presenter.repaint_expose(conn, win, gc, 0, 0, output.w.max(1) as u16, output.h.max(1) as u16);
        Ok(Self {
            output_idx,
            output,
            win,
            gc,
            presenter,
            assets,
        })
    }

    fn move_to(
        &mut self,
        conn: &RustConnection,
        output_idx: usize,
        output: ScreenOutput,
        scale: f32,
        cfg: &GreeterConfig,
        high_contrast: bool,
    ) {
        let size_changed = self.output.w != output.w || self.output.h != output.h;
        self.output_idx = output_idx;
        self.output = output;
        let _ = conn.configure_window(
            self.win,
            &ConfigureWindowAux::new()
                .x(self.output.x)
                .y(self.output.y)
                .width(self.output.w.max(1))
                .height(self.output.h.max(1))
                .stack_mode(StackMode::BELOW),
        );
        if size_changed {
            self.assets = GreeterAssets::build(self.output.w.max(1), self.output.h.max(1), scale, cfg);
            let _ = self
                .presenter
                .resize(conn, self.win, self.output.w.max(1), self.output.h.max(1));
        }
        let _ = self
            .presenter
            .render_backdrop_only(conn, self.win, self.gc, &self.assets, high_contrast);
        let _ = conn.flush();
    }

    fn release(mut self, conn: &RustConnection) {
        self.presenter.release(conn);
        let _ = conn.free_gc(self.gc);
        let _ = conn.destroy_window(self.win);
    }
}

fn resolve_scale_for_outputs(
    cfg: &GreeterConfig,
    conn: &RustConnection,
    screen_num: usize,
    outs: &[ScreenOutput],
    win_h: u32,
) -> f32 {
    let mut s = if env::var_os("NFUA_SCALE_FACTOR").is_some()
        || env::var_os("NFUA_SCALE").is_some()
        || env::var_os("QT_SCREEN_SCALE_FACTORS").is_some()
    {
        detect_scale_strict(Some(conn), screen_num)
    } else {
        match cfg.scale {
            ScaleSetting::Fixed(v) => v,
            ScaleSetting::Auto => {
                if !outs.is_empty() {
                    xkb::fit_outputs(outs)
                } else {
                    detect_scale_strict(Some(conn), screen_num)
                }
            }
        }
    };
    if !s.is_finite() {
        s = 1.0;
    }
    // Ensure vertical fit (matching screens.py FIT_MIN_HEIGHT = 720)
    while s > 1.0 && (win_h as f32) / s < 720.0 {
        s -= 0.25;
    }
    s.clamp(1.0, 4.0)
}

fn run_with_backend<B: GreeterBackend>(
    backend: B,
    mut cfg: GreeterConfig,
    opts: &RunOpts,
    setup_extra: impl FnOnce(&mut Controller<B>),
) -> i32 {
    let t0 = Instant::now();
    shm_surface::configure_glibc_allocator();
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_sig as *const () as usize as libc::sighandler_t);
    }

    if let Some(ref wp) = opts.wallpaper {
        cfg.picture = wp.to_string_lossy().to_string();
    }

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            log_msg(&format!("X11 connect failed: {e}"));
            return EXIT_FAIL;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let visual = screen.root_visual;

    let outs = xkb::query_outputs(&conn, screen_num);
    let mut active_idx = xkb::pick_primary_index(&outs).unwrap_or(0);
    let primary = outs.get(active_idx);
    let (scr_x, scr_y, scr_w, scr_h, scr_name) = match primary {
        Some(o) => (o.x, o.y, o.w, o.h, o.name.clone()),
        None => (
            0,
            0,
            screen.width_in_pixels as u32,
            screen.height_in_pixels as u32,
            "root".to_string(),
        ),
    };

    let (win_x, win_y, win_w, win_h, frameless) = if let Some((w, h)) = opts.size_override {
        (0, 0, w.max(640), h.max(400), false)
    } else if opts.fullscreen || opts.demo.is_some() || !opts.preview {
        (scr_x, scr_y, scr_w, scr_h, true)
    } else {
        (scr_x, scr_y, scr_w, scr_h, true)
    };
    let scale = resolve_scale_for_outputs(&cfg, &conn, screen_num, &outs, win_h);

    let xkb_h = XkbHandle::open();
    if cfg.numlock && !opts.preview && opts.demo.is_none() {
        if let Some(ref xh) = xkb_h {
            let _ = xh.enable_numlock();
        }
    }

    let pkeys = PhysicalKeys::from_connection(&conn);
    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            log_msg("TextEngine init failed (libfreetype/libfontconfig unavailable)");
            return EXIT_FAIL;
        }
    };
    text.set_mode(if cfg.smooth_text {
        TextMode::Smooth
    } else {
        TextMode::HardPixel
    });

    let mut model = GreeterModel::new(win_w, win_h, scale, cfg.clone());
    model.net_up = conf::network_up();
    if let Some(ref ts) = opts.time_str {
        model.fixed_time = render::parse_fixed_time(ts);
    }

    // Read XKB layouts from root window
    let codes = xkb::read_layouts(&conn, root);
    let descs = xkb::layout_descriptions_for(&codes);
    model.layout_items = codes
        .iter()
        .map(|c| {
            let short = xkb::layout_label(c);
            let long = descs.get(c).cloned().unwrap_or_else(|| c.clone());
            (short, long)
        })
        .collect();
    model.layout_codes = codes;
    if !model.layout_codes.is_empty() {
        model.layout_label = xkb::layout_label(&model.layout_codes[0]);
    }

    let mut ctl = Controller::new(backend, model, opts.preview, opts.ui_state.clone());
    if let Err(e) = ctl.init_backend() {
        log_msg(&format!("backend connect failed: {e}"));
        return EXIT_FAIL;
    }
    if !opts.preview && opts.demo.is_none() {
        ctl.sync_xkb(xkb_h.as_ref());
    }
    setup_extra(&mut ctl);

    // Build compact cached background layers (< 3 MB total RAM!)
    let mut assets = GreeterAssets::build(win_w, win_h, scale, &ctl.model.cfg);

    let win = match conn.generate_id() {
        Ok(id) => id,
        Err(e) => {
            log_msg(&format!("generate_id: {e}"));
            return EXIT_FAIL;
        }
    };
    let gc = match conn.generate_id() {
        Ok(id) => id,
        Err(e) => {
            log_msg(&format!("generate_id gc: {e}"));
            return EXIT_FAIL;
        }
    };

    // Zero-flicker window creation: BackPixmap::NONE prevents X11 background clears!
    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .event_mask(
            EventMask::EXPOSURE
                | EventMask::KEY_PRESS
                | EventMask::KEY_RELEASE
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::STRUCTURE_NOTIFY,
        );
    if let Err(e) = conn.create_window(
        depth,
        win,
        root,
        win_x as i16,
        win_y as i16,
        win_w as u16,
        win_h as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        visual,
        &aux,
    ) {
        log_msg(&format!("create_window: {e}"));
        return EXIT_FAIL;
    }
    let _ = conn.create_gc(gc, win, &CreateGCAux::new());
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"NFUA Login Screen",
    );
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"nfua-greeter\0nfua-greeter\0",
    );
    if frameless {
        set_frameless_fullscreen(&conn, win);
    }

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

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut presenter = match BandPresenter::new(&conn, win, depth, win_w, win_h) {
        Ok(p) => p,
        Err(e) => {
            log_msg(&format!("BandPresenter init failed: {e}"));
            return EXIT_FAIL;
        }
    };

    // Create backdrop curtain windows for every non-primary connected RandR output so secondary
    // monitors never expose raw unpainted X11 root pixels.
    let mut curtains: Vec<SecondaryCurtain> = Vec::new();
    if opts.size_override.is_none() && outs.len() > 1 {
        for (idx, out) in xkb::secondary_outputs(&outs, active_idx) {
            let c_scale = resolve_scale_for_outputs(&ctl.model.cfg, &conn, screen_num, &outs, out.h);
            match SecondaryCurtain::create(
                &conn,
                root,
                depth,
                visual,
                idx,
                out,
                c_scale,
                &ctl.model.cfg,
                ctl.model.high_contrast,
                frameless,
            ) {
                Ok(c) => curtains.push(c),
                Err(e) => log_msg(&format!("secondary curtain init failed: {e}")),
            }
        }
    }

    // Paint initial frame into offscreen Pixmap BEFORE mapping -> ZERO flash!
    if let Err(e) = presenter.render_and_present(&conn, win, gc, &mut text, &mut ctl.model, &mut assets) {
        for c in curtains {
            c.release(&conn);
        }
        log_msg(&format!("initial paint failed: {e}"));
        return EXIT_FAIL;
    }
    let _ = conn.map_window(win);
    let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
    presenter.repaint_expose(&conn, win, gc, 0, 0, win_w as u16, win_h as u16);
    let _ = conn.sync();
    shm_surface::trim_heap();

    let open_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    if !opts.preview && opts.demo.is_none() {
        write_ready_marker(scale);
        let nl = xkb_h.as_ref().and_then(|xh| xh.numlock_on()).unwrap_or(false);
        log_msg(&format!(
            "ready in {open_ms:.1} ms (screen {scr_name} {win_w}x{win_h}, scale {scale}, outputs {}, numlock {nl}, layouts {})",
            outs.len(),
            ctl.model.layout_codes.join(",")
        ));
    }
    ctl.dump_state(true);

    // One-shot PNG capture (`--shot FILE`)
    if let Some(ref sp) = opts.shot {
        let res = presenter.save_png_banded(sp, &mut text, &mut ctl.model, &mut assets);
        for c in curtains {
            c.release(&conn);
        }
        cursors.release(&conn);
        presenter.release(&conn);
        let _ = conn.free_gc(gc);
        let _ = conn.destroy_window(win);
        let _ = conn.flush();
        match res {
            Ok(()) => {
                println!(
                    "{}",
                    json!({
                        "open_ms": open_ms,
                        "width": win_w,
                        "height": win_h,
                        "scale": scale,
                        "state": ctl.model.state.as_str(),
                        "shot": sp,
                    })
                );
                return EXIT_OK;
            }
            Err(e) => {
                log_msg(&format!("save_png failed: {e}"));
                return EXIT_FAIL;
            }
        }
    }

    // Helper closure to re-anchor the active login UI to `new_idx` and swap the displaced curtain
    // back onto the previous active monitor so every connected output stays painted.
    let mut prev_high_contrast = ctl.model.high_contrast;

    // Main zero-flicker event loop (X11 + GLib pump + OutCubic slide animation + minute clock)
    let xfd = conn.stream().as_raw_fd();
    // Caps Lock / layout changes arrive as XKB StateNotify; poll XkbGetState only without them.
    let xkb_events = if opts.preview { None } else { xkb::enable_xkb_state_events(&conn) };
    let mut last_minute = current_minute_key();
    let mut last_kbd_poll = Instant::now();
    let mut last_ptr_poll = Instant::now();
    let mut running = true;
    // An event x11rb buffered while waiting for a reply: `poll()` on the socket can't see it.
    let mut carried_event: Option<Event> = None;

    while running && !STOP.load(Ordering::SeqCst) {
        let mut need_redraw = false;
        let mut last_motion: Option<(i32, i32)> = None;
        let mut switch_output: Option<usize> = None;
        let mut xkb_state_changed = false;

        while let Some(ev) = carried_event
            .take()
            .or_else(|| conn.poll_for_event().ok().flatten())
        {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win {
                        // Instant 0.05ms VRAM repaint from back_pix (zero re-render, zero flicker)
                        presenter.repaint_expose(
                            &conn,
                            win,
                            gc,
                            ex.x as i16,
                            ex.y as i16,
                            ex.width,
                            ex.height,
                        );
                    } else if let Some(curtain) = curtains.iter().find(|c| c.win == ex.window) {
                        curtain.presenter.repaint_expose(
                            &conn,
                            curtain.win,
                            curtain.gc,
                            ex.x as i16,
                            ex.y as i16,
                            ex.width,
                            ex.height,
                        );
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == wm_protocols && cm.data.as_data32()[0] == wm_delete {
                        running = false;
                    }
                }
                Event::EnterNotify(en) => {
                    if opts.size_override.is_none() && outs.len() > 1 {
                        if let Some(c) = curtains.iter().find(|c| c.win == en.event) {
                            if c.output_idx != active_idx {
                                switch_output = Some(c.output_idx);
                            }
                        }
                    }
                }
                Event::MotionNotify(mn) => {
                    if mn.event == win {
                        // Coalesce high-rate mouse motion bursts
                        last_motion = Some((mn.event_x as i32, mn.event_y as i32));
                    } else if opts.size_override.is_none() && outs.len() > 1 {
                        if let Some(c) = curtains.iter().find(|c| c.win == mn.event) {
                            if c.output_idx != active_idx {
                                switch_output = Some(c.output_idx);
                            }
                        }
                    }
                }
                Event::ButtonPress(bp) => {
                    if bp.event != win {
                        if let Some(c) = curtains.iter().find(|c| c.win == bp.event) {
                            switch_output = Some(c.output_idx);
                        }
                        if bp.detail == 1 || bp.detail == 4 || bp.detail == 5 {
                            ctl.cancel_autologin();
                            if ctl.model.state == ViewState::Lock {
                                ctl.lift(false);
                                need_redraw = true;
                            }
                        }
                        continue;
                    }
                    if bp.detail == 4 || bp.detail == 5 {
                        // Mouse wheel lifts clock curtain
                        ctl.cancel_autologin();
                        if ctl.model.state == ViewState::Lock {
                            ctl.lift(false);
                            need_redraw = true;
                        }
                    } else if bp.detail == 1 {
                        ctl.cancel_autologin();
                        if ctl.model.state == ViewState::Lock {
                            ctl.lift(false);
                            need_redraw = true;
                        } else {
                            ctl.touch();
                            let h = ctl.model.hit(bp.event_x as i32, bp.event_y as i32);
                            if ctl.model.pressed != h {
                                ctl.model.pressed = h;
                                need_redraw = true;
                            }
                        }
                    }
                }
                Event::ButtonRelease(br) => {
                    if br.event == win && br.detail == 1 && ctl.model.state != ViewState::Lock {
                        let h = ctl.model.hit(br.event_x as i32, br.event_y as i32);
                        let pressed = ctl.model.pressed.take();
                        if let (Some(p), Some(hit_name)) = (pressed, h.as_deref()) {
                            if p == hit_name {
                                ctl.activate(hit_name, xkb_h.as_ref());
                            }
                        } else if ctl.model.open_menu != OpenMenu::None && h.is_none() {
                            ctl.model.open_menu = OpenMenu::None;
                        }
                        need_redraw = true;
                    }
                }
                Event::KeyPress(kp) => {
                    if ctl.on_key_press(kp.detail, kp.state, &pkeys, xkb_h.as_ref()) {
                        need_redraw = true;
                    }
                }
                Event::KeyRelease(kr) => {
                    if ctl.on_key_release(kr.detail, &pkeys, xkb_h.as_ref()) {
                        need_redraw = true;
                    }
                }
                Event::Unknown(ref raw) => {
                    if xkb_events.is_some_and(|first| xkb::is_xkb_state_notify(raw, first)) {
                        xkb_state_changed = true;
                    }
                }
                _ => {}
            }
        }

        // Also poll root pointer position periodically when multiple outputs exist so monitor
        // transitions are never missed even if an EnterNotify was coalesced or grabbed.
        if opts.size_override.is_none()
            && outs.len() > 1
            && switch_output.is_none()
            && last_ptr_poll.elapsed() >= Duration::from_millis(120)
        {
            last_ptr_poll = Instant::now();
            if let Ok(Ok(qp)) = conn.query_pointer(root).map(|c| c.reply()) {
                if let Some(ptr_idx) = xkb::output_index_at(&outs, qp.root_x as i32, qp.root_y as i32) {
                    if ptr_idx != active_idx {
                        switch_output = Some(ptr_idx);
                    }
                }
            }
        }

        // Re-anchor active login UI onto the monitor under the pointer
        if let Some(new_idx) = switch_output {
            if new_idx != active_idx && new_idx < outs.len() {
                let old_idx = active_idx;
                let target = outs[new_idx].clone();
                let old_out = outs[old_idx].clone();
                active_idx = new_idx;
                let size_changed = ctl.model.width != target.w || ctl.model.height != target.h;
                let new_scale =
                    resolve_scale_for_outputs(&ctl.model.cfg, &conn, screen_num, &outs, target.h);
                ctl.model.width = target.w.max(1);
                ctl.model.height = target.h.max(1);
                ctl.model.scale = new_scale;
                ctl.model.open_menu = OpenMenu::None;
                ctl.model.hover = None;
                ctl.model.pressed = None;

                let _ = conn.configure_window(
                    win,
                    &ConfigureWindowAux::new()
                        .x(target.x)
                        .y(target.y)
                        .width(target.w.max(1))
                        .height(target.h.max(1))
                        .stack_mode(StackMode::ABOVE),
                );
                if size_changed {
                    assets = GreeterAssets::build(
                        target.w.max(1),
                        target.h.max(1),
                        new_scale,
                        &ctl.model.cfg,
                    );
                    let _ = presenter.resize(&conn, win, target.w.max(1), target.h.max(1));
                }
                if let Some(curtain) = curtains.iter_mut().find(|c| c.output_idx == new_idx) {
                    let old_scale = resolve_scale_for_outputs(
                        &ctl.model.cfg,
                        &conn,
                        screen_num,
                        &outs,
                        old_out.h,
                    );
                    curtain.move_to(
                        &conn,
                        old_idx,
                        old_out,
                        old_scale,
                        &ctl.model.cfg,
                        ctl.model.high_contrast,
                    );
                }
                let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
                need_redraw = true;
            }
        }

        // Keep secondary curtains in sync if high-contrast accessibility mode is toggled
        if ctl.model.high_contrast != prev_high_contrast {
            prev_high_contrast = ctl.model.high_contrast;
            for c in &mut curtains {
                let _ = c.presenter.render_backdrop_only(
                    &conn,
                    c.win,
                    c.gc,
                    &c.assets,
                    prev_high_contrast,
                );
            }
        }

        // Process coalesced pointer motion + HiDPI CursorManager
        if let Some((mx, my)) = last_motion {
            if ctl.model.slide > 0.0 {
                let h = ctl.model.hit(mx, my);
                if h != ctl.model.hover {
                    ctl.model.hover = h.clone();
                    need_redraw = true;
                }
                let kind = if ctl.model.in_text_field(mx, my) {
                    CursorKind::Text
                } else if h.is_some()
                    && !matches!(
                        h.as_deref(),
                        Some("menu" | "lmenu" | "smenu" | "amenu")
                    )
                {
                    CursorKind::Pointer
                } else {
                    CursorKind::Arrow
                };
                cursors.set(&conn, win, kind);
            } else {
                cursors.set(&conn, win, CursorKind::Arrow);
            }
        }

        // Pump LightDM / MockBackend events
        if ctl.pump_backend() {
            need_redraw = true;
        }
        if ctl.should_exit_ok {
            break;
        }

        // Step slide animation (~120 Hz smooth curtain)
        if let Some(val) = ctl.anim.step() {
            ctl.model.slide = val;
            need_redraw = true;
        }

        // XKB / Caps Lock: event-driven (StateNotify), or a 250 ms XkbGetState poll as fallback
        let kbd_poll_due = xkb_events.is_none()
            && !opts.preview
            && last_kbd_poll.elapsed() >= Duration::from_millis(KBD_POLL_MS);
        if kbd_poll_due {
            last_kbd_poll = Instant::now();
        }
        if !opts.preview && (xkb_state_changed || kbd_poll_due) && ctl.sync_xkb(xkb_h.as_ref()) {
            need_redraw = true;
        }
        // Minute clock tick (also refreshes the network indicator)
        if ctl.model.fixed_time.is_none() {
            let mk = current_minute_key();
            if mk != last_minute {
                last_minute = mk;
                ctl.model.net_up = conf::network_up();
                need_redraw = true;
            }
        }
        // Idle return to the clock view
        if matches!(
            ctl.model.state,
            ViewState::Signin | ViewState::Wrong | ViewState::Notice
        ) && !opts.preview
        {
            let idle_s = Duration::from_secs(ctl.model.cfg.idle_seconds as u64);
            if ctl.last_activity.elapsed() >= idle_s {
                ctl.back_to_clock();
                need_redraw = true;
            }
        }

        if need_redraw && running {
            let _ = presenter.render_and_present(
                &conn,
                win,
                gc,
                &mut text,
                &mut ctl.model,
                &mut assets,
            );
            ctl.dump_state(false);
        }

        if !running || STOP.load(Ordering::SeqCst) {
            break;
        }

        // Sleep until the X socket / a backend fd is readable or the next real deadline: zero
        // periodic wakeups while the login screen sits idle.
        let now = Instant::now();
        let mut deadlines: Vec<Instant> = Vec::with_capacity(4);
        if let Some(d) = ctl.next_deadline(!opts.preview) {
            deadlines.push(d);
        }
        if ctl.model.fixed_time.is_none() {
            deadlines.push(now + ms_until_next_minute());
        }
        if xkb_events.is_none() && !opts.preview {
            deadlines.push(last_kbd_poll + Duration::from_millis(KBD_POLL_MS));
        }
        if opts.size_override.is_none() && outs.len() > 1 {
            deadlines.push(last_ptr_poll + Duration::from_millis(PTR_POLL_MS));
        }
        let _ = conn.flush();
        carried_event = conn.poll_for_event().ok().flatten();
        let mut timeout_ms = loop_timeout_ms(
            now,
            &deadlines,
            ctl.anim.active,
            ctl.backend.has_pending() || carried_event.is_some(),
        );

        let backend_poll = ctl.backend.poll_prepare();
        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(8);
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        let n_backend = match backend_poll {
            Some((fds, backend_timeout)) => {
                timeout_ms = merge_timeout(timeout_ms, backend_timeout);
                let n = fds.len();
                pfds.extend(fds);
                Some(n)
            }
            None => {
                // Backend can't expose its fds: bounded polling keeps it serviced.
                timeout_ms = merge_timeout(timeout_ms, FALLBACK_POLL_MS);
                None
            }
        };
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
        if n_backend.is_some() {
            ctl.backend.poll_finish(&mut pfds[1..]);
        }
    }

    ctl.wipe_secret();
    for c in curtains {
        c.release(&conn);
    }
    cursors.release(&conn);
    presenter.release(&conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();

    if ctl.should_exit_ok || STOP.load(Ordering::SeqCst) || opts.preview {
        EXIT_OK
    } else {
        EXIT_FAIL
    }
}

/// Fallback XKB state poll period when XKB StateNotify isn't available.
const KBD_POLL_MS: u64 = 250;
/// Multi-monitor pointer re-check period (catches EnterNotify lost under a grab).
const PTR_POLL_MS: u64 = 120;
/// Poll period when the backend can't expose its file descriptors.
const FALLBACK_POLL_MS: i32 = 25;
/// Slide animation frame period (~120 Hz).
const ANIM_FRAME_MS: i32 = 8;
/// Safety cap for a single wait (also bounds a signal that lands just before `poll`).
const MAX_WAIT_MS: i32 = 30_000;

/// `poll()` timeout for one loop pass: 0 with work queued, one frame while animating, otherwise
/// the time until the earliest deadline (rounded up so the deadline has passed on wake-up).
fn loop_timeout_ms(now: Instant, deadlines: &[Instant], animating: bool, work_queued: bool) -> i32 {
    if work_queued {
        return 0;
    }
    let mut t = MAX_WAIT_MS;
    if animating {
        t = t.min(ANIM_FRAME_MS);
    }
    for d in deadlines {
        let left = d.saturating_duration_since(now);
        let ms = left.as_micros().div_ceil(1000).min(MAX_WAIT_MS as u128) as i32;
        t = t.min(ms);
    }
    t.max(0)
}

/// Combine a loop timeout with a backend timeout (`-1` = none).
fn merge_timeout(ours: i32, backend: i32) -> i32 {
    if backend < 0 {
        ours
    } else {
        ours.min(backend)
    }
}

/// Time until the next wall-clock minute starts (+5 ms so the minute key has changed).
fn ms_until_next_minute() -> Duration {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let into = now.as_millis() % 60_000;
    Duration::from_millis((60_000 - into) as u64 + 5)
}

fn current_minute_key() -> i64 {
    let mut now: libc::time_t = 0;
    unsafe {
        libc::time(&mut now);
    }
    now / 60
}

fn parse_size(raw: &str) -> Option<(u32, u32)> {
    let (a, b) = raw.split_once('x').or_else(|| raw.split_once('X'))?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

fn check_test_guard() -> bool {
    if conf::in_test_harness() && env::var("NFUA_GREETER_TEST").ok().as_deref() == Some("1") {
        let disp = env::var("DISPLAY").unwrap_or_default();
        let bus = env::var("DBUS_SYSTEM_BUS_ADDRESS").unwrap_or_default();
        let d0 = disp.split('.').next().unwrap_or("");
        if bus.is_empty()
            || bus.contains("/run/dbus")
            || bus.contains("/var/run/dbus")
            || d0.is_empty()
            || d0 == ":0"
        {
            log_msg("test mode requires a private system bus and hidden display: refusing");
            return false;
        }
    }
    true
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-greeter-rs {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Usage: nfua-greeter-rs [OPTIONS]\n\
             \n\
             Options:\n\
               --status                  Print installation status JSON (no display/LightDM)\n\
               --check                   Run self-check JSON (no display/LightDM)\n\
               --preview, --test-mode    Interactive preview using MockBackend (safe on hidden Xvfb)\n\
               --demo STATE              Render demo preset (clock|signin|typing|caps|wrong|power|layout|users|other-user|session|a11y|reveal|notice|welcome)\n\
               --shot FILE               Capture PNG and exit\n\
               --time \"YYYY-MM-DD HH:MM\" Fixed clock timestamp for deterministic captures\n\
               --wallpaper PATH          Override background picture\n\
               --avatar PATH             Override primary user avatar\n\
               --user NAME               Primary user name in preview/demo mode\n\
               --users N                 Number of users in preview/demo mode (>=2 enables switcher)\n\
               --state STATE             Initial state in preview mode (clock|signin|typing|caps|users|power|layout|wrong|other-user|session|a11y)\n\
               --fullscreen              Use full primary monitor geometry\n\
               --size WxH                Explicit window geometry in preview mode\n\
               --ui-state FILE           Write live UI state JSON (zero secrets) for automated tests\n\
               --get / --set / --keys    Standard NFUA shell config hooks"
        );
        return;
    }

    if args.iter().any(|a| a == "--status") {
        println!("{}", serde_json::to_string_pretty(&conf::status_report()).unwrap_or_default());
        return;
    }

    let cfg = GreeterConfig::load(None);
    if args.iter().any(|a| a == "--check") {
        let (rep, ok) = conf::self_check(&cfg, ldm::probe_liblightdm());
        println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
        std::process::exit(if ok { EXIT_OK } else { EXIT_FAIL });
    }

    // Standard NFUA shell config hooks (`--get`, `--set`, `--keys`, `--quit`)
    let sock = ipc::socket_path("nfua-greeter", false);
    let cfg_json = paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("greeter")
        .join("config.json");
    let mut keys = KeyTable::new();
    keys.insert("signin_picture", KeySpec::bool(true, "Blurred picture behind sign-in view"));
    keys.insert("clock_24h", KeySpec::bool(true, "24-hour clock format"));
    keys.insert("show_date", KeySpec::bool(true, "Show date under clock"));
    keys.insert("smooth_text", KeySpec::bool(true, "Smooth anti-aliased text on login screen"));
    keys.insert("show_power", KeySpec::bool(true, "Show power menu button"));
    keys.insert("show_network", KeySpec::bool(false, "Show network indicator"));
    keys.insert("idle_seconds", KeySpec::int(60, 10, 600, "Idle timeout back to clock curtain"));
    if let Some(code) = cli::try_offline_hooks(&args, &sock, &cfg_json, &keys) {
        std::process::exit(code);
    }

    let arg_val = |flag: &str| -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };

    let demo = arg_val("--demo");
    let shot = arg_val("--shot").map(PathBuf::from);
    let preview = args.iter().any(|a| a == "--preview" || a == "--test-mode");
    let fullscreen = args.iter().any(|a| a == "--fullscreen");
    let wallpaper = arg_val("--wallpaper").map(PathBuf::from);
    let avatar = arg_val("--avatar").unwrap_or_default();
    let user = arg_val("--user").unwrap_or_else(|| "alex".to_string());
    let users_n: usize = arg_val("--users")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            if matches!(demo.as_deref(), Some("users" | "other-user")) {
                2
            } else {
                1
            }
        });
    let time_str = arg_val("--time").or_else(|| {
        if demo.is_some() {
            Some("2026-12-02 10:24".to_string())
        } else {
            None
        }
    });
    let size_override = arg_val("--size").and_then(|s| parse_size(&s));
    let ui_state = arg_val("--ui-state")
        .map(PathBuf::from)
        .or_else(|| {
            conf::in_test_harness()
                .then(|| env::var("NFUA_GREETER_UI_STATE").ok())
                .flatten()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });
    let start_state = arg_val("--state");

    let opts = RunOpts {
        preview: preview || demo.is_some(),
        fullscreen,
        demo: demo.clone(),
        shot: shot.clone(),
        wallpaper,
        multi_user: users_n > 1,
        time_str,
        size_override,
        ui_state,
    };

    // --demo mode: strictly hidden display only, with --shot
    if let Some(ref demo_name) = demo {
        let disp = env::var("DISPLAY").unwrap_or_default();
        let d0 = disp.split('.').next().unwrap_or("");
        if d0.is_empty() || d0 == ":0" || shot.is_none() {
            log_msg("--demo draws only on a hidden screen, with --shot FILE");
            std::process::exit(EXIT_USAGE);
        }
        let mut backend = MockBackend::new(&user, opts.multi_user, &avatar);
        if demo_name == "clock" {
            if let Some(u) = backend.users_list.first_mut() {
                u.logged_in = false;
            }
        }
        let dn = demo_name.clone();
        let code = run_with_backend(backend, cfg, &opts, move |ctl| {
            apply_demo_preset(&dn, ctl);
        });
        std::process::exit(code);
    }

    // --preview / --test-mode: interactive MockBackend (never touches LightDM!)
    if preview {
        let backend = MockBackend::new(&user, opts.multi_user, &avatar);
        let st = start_state.clone();
        let has_shot = opts.shot.is_some();
        let code = run_with_backend(backend, cfg, &opts, move |ctl| {
            // Ensure preview has 2 layouts (ENG + УКР) so layout switcher & Ctrl+Shift work everywhere
            if ctl.model.layout_codes.len() < 2 {
                ctl.model.layout_codes = vec!["us".to_string(), "ua".to_string()];
                ctl.model.layout_items = vec![
                    ("ENG".to_string(), "English (US)".to_string()),
                    ("УКР".to_string(), "Ukrainian".to_string()),
                ];
                ctl.model.layout_label = "ENG".to_string();
                ctl.model.layout_index = 0;
            }
            if let Some(ref s) = st {
                apply_demo_preset(s, ctl);
                if ctl.model.state == ViewState::Signin && !ctl.in_signin_auth {
                    // Ready for live typing in preview
                    let _ = ctl.backend.authenticate(ctl.selected_user_name().as_deref());
                    ctl.in_signin_auth = true;
                    ctl.pump_backend();
                }
            } else if has_shot {
                // Default --test-mode --shot renders the full sign-in screen
                apply_demo_preset("signin", ctl);
            } else {
                // Interactive preview starts on clock curtain unless --state given
                ctl.model.state = ViewState::Lock;
                ctl.model.slide = 0.0;
            }
        });
        std::process::exit(code);
    }

    // Real LightDM greeter mode (fail-closed!)
    if !check_test_guard() {
        std::process::exit(EXIT_GUARD);
    }
    if env::var_os("LIGHTDM_TO_SERVER_FD").is_none() || env::var_os("LIGHTDM_FROM_SERVER_FD").is_none() {
        log_msg("not started by LightDM (missing LIGHTDM_TO_SERVER_FD / LIGHTDM_FROM_SERVER_FD)");
        std::process::exit(EXIT_USAGE);
    }

    let backend = match RealLightDmBackend::open() {
        Ok(b) => b,
        Err(e) => {
            log_msg(&format!("failed to initialize liblightdm: {e}"));
            std::process::exit(EXIT_FAIL);
        }
    };
    let code = run_with_backend(backend, cfg, &opts, |_| {});
    std::process::exit(code);
}

// ---------------------------------------------------------------------------
// Comprehensive Unit + Pixel + Live X11 xtest Integration Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_ini_config_parsing_and_clamping() {
        let ini = "\
            # comment\n\
            [greeter]\n\
            picture=/tmp/bg.png\n\
            signin-picture=false\n\
            clock-24h=no\n\
            show-date=0\n\
            smooth-text=off\n\
            scale=2.1\n\
            show-power=true\n\
            show-network=yes\n\
            show-users=true\n\
            numlock=false\n\
            cursor-theme=NFUA-Cursors\n\
            cursor-size=48\n\
            idle-seconds=9999\n\
            font-family=Arial\n\
            session=xfce\n\
            resettable=false\n";
        let c = GreeterConfig::parse_ini(ini);
        assert_eq!(c.picture, "/tmp/bg.png");
        assert!(!c.signin_picture);
        assert!(!c.clock_24h);
        assert!(!c.show_date);
        assert!(!c.smooth_text);
        assert_eq!(c.scale, ScaleSetting::Fixed(2.0));
        assert!(c.show_power);
        assert!(c.show_network);
        assert_eq!(c.show_users, conf::ShowUsers::Always);
        assert!(!c.numlock);
        assert_eq!(c.cursor_theme, "NFUA-Cursors");
        assert_eq!(c.cursor_size, conf::CursorSizeSetting::Fixed(48));
        assert_eq!(c.idle_seconds, 600); // clamped to 600
        assert_eq!(c.font_family, "Arial");
        assert_eq!(c.session, "xfce");
        assert!(!c.resettable);
    }

    #[test]
    fn test_choose_user_priority_order() {
        let names = vec!["alice".into(), "bob".into(), "carol".into()];
        let mut times = HashMap::new();
        times.insert("bob".into(), 2000u64);
        times.insert("alice".into(), 1000u64);

        // 1. select_hint wins
        let (u, _) = conf::choose_user(&names, "carol", "alice", 5, &times, "alice", &[]);
        assert_eq!(u, "carol");

        // 2. autologin timer wins when timeout > 0
        let (u, _) = conf::choose_user(&names, "", "alice", 5, &times, "carol", &[]);
        assert_eq!(u, "alice");

        // 3. AccountsService LoginTime wins for multi-user
        let (u, _) = conf::choose_user(&names, "", "alice", 0, &times, "carol", &[]);
        assert_eq!(u, "bob");

        // 4. Cached last user when no login_times
        let (u, _) = conf::choose_user(&names, "", "alice", 0, &HashMap::new(), "carol", &[]);
        assert_eq!(u, "carol");

        // 5. Open session fallback
        let (u, _) = conf::choose_user(
            &names,
            "",
            "",
            0,
            &HashMap::new(),
            "",
            &["bob".to_string()],
        );
        assert_eq!(u, "bob");
    }

    #[test]
    fn test_secret_buf_utf8_and_wipe() {
        let mut sb = SecretBuf::new();
        sb.push_char('A');
        sb.push_char('Ї'); // 2-byte UTF-8 Ukrainian letter
        sb.push_char('!');
        assert_eq!(sb.len_chars(), 3);
        assert_eq!(sb.as_str(), "AЇ!");
        sb.pop_char();
        assert_eq!(sb.as_str(), "AЇ");
        sb.pop_char();
        assert_eq!(sb.as_str(), "A");
        sb.wipe();
        assert!(sb.is_empty());
        assert_eq!(sb.as_str(), "");
    }

    #[test]
    fn test_ctrl_shift_chord_clean_vs_dirty() {
        const CTRL_L: u32 = 0xffe3;
        const SHIFT_L: u32 = 0xffe1;
        let mut c = CtrlShiftChord::default();

        // Clean Ctrl+Shift release -> switches!
        assert!(c.on_press(CTRL_L));
        assert!(c.on_press(SHIFT_L));
        assert!(c.on_release(SHIFT_L));
        assert!(!c.on_release(CTRL_L));

        // Dirty Ctrl+Shift+A -> must NOT switch!
        assert!(c.on_press(CTRL_L));
        assert!(c.on_press(SHIFT_L));
        assert!(!c.on_press(0x0061)); // 'a'
        assert!(!c.on_release(SHIFT_L));
        assert!(!c.on_release(CTRL_L));
    }

    #[test]
    fn test_keysym_to_char_latin_and_ukrainian() {
        assert_eq!(xkb::keysym_to_char(0x0041), Some('A'));
        assert_eq!(xkb::keysym_to_char(0x06a6), Some('і'));
        assert_eq!(xkb::keysym_to_char(0x06b7), Some('Ї'));
        assert_eq!(xkb::keysym_to_char(0x06c1), Some('а'));
        assert_eq!(xkb::keysym_to_char(0xffb5), Some('5'));
        assert_eq!(xkb::keysym_to_char(XK_RETURN), None);
    }

    #[test]
    fn test_altgr_level3_and_shift_caps_case_selection() {
        use crate::xkb::{keysym_to_char, pick_level_keysym};
        let ch = |levels, shift, caps, l3| keysym_to_char(pick_level_keysym(levels, shift, caps, l3));
        // Ukrainian <AD07>: г Г ґ Ґ (ґ is AltGr+г in the standard ua layout)
        let ghe = [0x06c7, 0x06e7, 0x06ad, 0x06bd];
        assert_eq!(ch(ghe, false, false, false), Some('г'));
        assert_eq!(ch(ghe, false, false, true), Some('ґ'));
        assert_eq!(ch(ghe, true, false, true), Some('Ґ'));
        assert_eq!(ch(ghe, false, true, true), Some('Ґ'));
        assert_eq!(ch(ghe, true, true, true), Some('ґ'));
        // Ukrainian <AD12>: ї Ї
        let yi = [0x06a7, 0x06b7, 0, 0];
        assert_eq!(ch(yi, false, false, false), Some('ї'));
        assert_eq!(ch(yi, true, false, false), Some('Ї'));
        // Key without level 3: AltGr falls back to levels 1/2
        let a = [0x61, 0x41, 0, 0];
        assert_eq!(ch(a, false, false, true), Some('a'));
        // Caps Lock inverts letters only; Shift+Caps types lowercase like the session does
        assert_eq!(ch(a, false, true, false), Some('A'));
        assert_eq!(ch(a, true, true, false), Some('a'));
        assert_eq!(ch(a, true, false, false), Some('A'));
        let one = [0x31, 0x21, 0, 0];
        assert_eq!(ch(one, false, true, false), Some('1'));
        assert_eq!(ch(one, true, true, false), Some('!'));
        // Ukrainian letter with Caps Lock and no explicit upper level still uppercases
        assert_eq!(ch([0x06c7, 0, 0, 0], false, true, false), Some('Г'));
    }

    #[test]
    fn test_ctrl_a_select_all_replace_and_clear() {
        let backend = MockBackend::new("alex", false, "");
        let model = GreeterModel::new(1920, 1080, 1.0, GreeterConfig::default());
        let mut ctl = Controller::new(backend, model, true, None);
        ctl.init_backend().unwrap();
        ctl.lift(true);
        ctl.pump_backend();
        assert_eq!(ctl.model.state, ViewState::Signin);

        // Empty field: Ctrl+A selects nothing
        ctl.select_all();
        assert!(!ctl.model.select_all);

        // Ctrl+A then Backspace clears the whole password
        for c in "пароль".chars() {
            ctl.type_char(c);
        }
        ctl.select_all();
        assert!(ctl.model.select_all);
        ctl.backspace();
        assert_eq!(ctl.model.dots, 0);
        assert!(ctl.pw.is_empty());
        assert!(!ctl.model.select_all);

        // Ctrl+A then typing replaces the selection; a revealed password stays revealed
        for c in "abc".chars() {
            ctl.type_char(c);
        }
        ctl.activate("eye", None);
        ctl.select_all();
        ctl.activate("eye", None);
        ctl.activate("eye", None);
        assert!(ctl.model.select_all, "eye clicks keep the selection");
        ctl.type_char('ґ');
        assert_eq!(ctl.pw.as_str(), "ґ");
        assert_eq!(ctl.model.dots, 1);
        assert_eq!(ctl.model.revealed_text.as_deref(), Some("ґ"));
        assert!(!ctl.model.select_all);

        // Plain Backspace without a selection removes one character only
        ctl.type_char('x');
        ctl.backspace();
        assert_eq!(ctl.pw.as_str(), "ґ");

        // Other clicks and submits drop the selection
        ctl.select_all();
        ctl.activate("layout", None);
        assert!(!ctl.model.select_all);
        ctl.select_all();
        ctl.submit();
        assert!(!ctl.model.select_all);

        // Non-secret (user name) field works the same way
        ctl.pump_backend();
        ctl.activate("ok", None);
        ctl.model.sel = -1;
        ctl.start_auth();
        ctl.pump_backend();
        assert!(!ctl.model.secret);
        for c in "maria".chars() {
            ctl.type_char(c);
        }
        ctl.select_all();
        ctl.type_char('o');
        assert_eq!(ctl.model.text, "o");
    }

    #[test]
    fn test_clock_and_fixed_time_formatting() {
        let ft = render::parse_fixed_time("2026-12-02 10:24").expect("valid date");
        let (t24, ap24, d24) = render::format_clock_date(true, Some(ft));
        assert_eq!(t24, "10:24");
        assert_eq!(ap24, None);
        assert_eq!(d24, "Wednesday, December 2");

        let ft_pm = render::parse_fixed_time("2026-12-02 15:05").expect("valid pm");
        let (t12, ap12, _) = render::format_clock_date(false, Some(ft_pm));
        assert_eq!(t12, "3:05");
        assert_eq!(ap12, Some("PM"));
    }

    #[test]
    fn test_mock_controller_full_auth_and_menus() {
        let backend = MockBackend::new("alex", true, "");
        let model = GreeterModel::new(1920, 1080, 1.0, GreeterConfig::default());
        let mut ctl = Controller::new(backend, model, true, None);
        ctl.init_backend().unwrap();
        ctl.model.layout_codes = vec!["us".into(), "ua".into()];
        ctl.model.layout_items = vec![
            ("ENG".into(), "English (US)".into()),
            ("УКР".into(), "Ukrainian".into()),
        ];

        // Start on lock curtain -> lift -> prompt arrives
        assert_eq!(ctl.model.state, ViewState::Lock);
        ctl.lift(true);
        ctl.pump_backend();
        assert_eq!(ctl.model.state, ViewState::Signin);
        assert_eq!(ctl.model.prompt, "Password");
        assert!(ctl.model.secret);

        // Type password & toggle reveal-eye
        for ch in "wrong".chars() {
            ctl.type_char(ch);
        }
        assert_eq!(ctl.model.dots, 5);
        assert!(ctl.model.revealed_text.is_none());
        ctl.activate("eye", None);
        assert_eq!(ctl.model.revealed_text.as_deref(), Some("wrong"));
        ctl.activate("eye", None);
        assert!(ctl.model.revealed_text.is_none());

        // Submit wrong password -> Wrong state -> OK -> back to Signin
        ctl.submit();
        ctl.pump_backend();
        assert_eq!(ctl.model.state, ViewState::Wrong);
        assert_eq!(ctl.model.dots, 0);
        ctl.activate("ok", None);
        ctl.pump_backend();
        assert_eq!(ctl.model.state, ViewState::Signin);

        // Switch to Other user -> username prompt -> password prompt
        ctl.activate("user:other", None);
        ctl.pump_backend();
        assert_eq!(ctl.model.sel, -1);
        assert!(!ctl.model.secret);
        assert_eq!(ctl.model.prompt, "User name");
        for ch in "maria".chars() {
            ctl.type_char(ch);
        }
        ctl.submit();
        ctl.pump_backend();
        assert!(ctl.model.secret);
        assert_eq!(ctl.model.prompt, "Password");

        // Switch back to alex and submit valid mock password ("nfua") -> Welcome!
        ctl.activate("user:0", None);
        ctl.pump_backend();
        for ch in "nfua".chars() {
            ctl.type_char(ch);
        }
        ctl.submit();
        ctl.pump_backend();
        assert_eq!(ctl.model.state, ViewState::Welcome);

        // Accessibility & layout & power menus
        ctl.model.state = ViewState::Signin;
        ctl.activate("a11y", None);
        assert_eq!(ctl.model.open_menu, OpenMenu::Accessibility);
        ctl.activate("amenu:high_contrast", None);
        assert!(ctl.model.high_contrast);
        ctl.activate("amenu:large_text", None);
        assert!(ctl.model.large_text);

        ctl.activate("layout", None);
        assert_eq!(ctl.model.open_menu, OpenMenu::Layout);
        ctl.activate("lmenu:1", None);
        assert_eq!(ctl.model.layout_label, "УКР");

        ctl.activate("power", None);
        assert_eq!(ctl.model.open_menu, OpenMenu::Power);
        ctl.activate("menu:Shut down", None);
        assert_eq!(ctl.model.state, ViewState::Notice);
        assert!(ctl.model.notice.contains("Preview mode"));
    }

    /// `$DISPLAY` only when it names a private test server (`:100` and up).
    fn hidden_test_display() -> Option<String> {
        let d = env::var("DISPLAY").ok()?;
        let num: u32 = d.strip_prefix(':')?.split('.').next()?.parse().ok()?;
        (num >= 100).then_some(d)
    }

    #[test]
    fn test_hidden_test_display_filter() {
        let parse = |d: &str| -> Option<u32> {
            let n: u32 = d.strip_prefix(':')?.split('.').next()?.parse().ok()?;
            (n >= 100).then_some(n)
        };
        assert_eq!(parse(":0"), None);
        assert_eq!(parse(":1"), None);
        assert_eq!(parse(":99.0"), None);
        assert_eq!(parse(":141"), Some(141));
        assert_eq!(parse("localhost:141"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn test_nfua_logo_3x3_strict_90_deg_sharp_corners() {
        // Verify NFUA 3x3 Logo Rule #1: strictly sharp 90-degree corners (ZERO rounded/blended pixels)
        // Only ever on a private test display (>= :100), never the user's session screen.
        let Some(disp) = hidden_test_display() else {
            eprintln!("no hidden test DISPLAY (>= :100): skipped");
            return;
        };
        let (conn, _) = match RustConnection::connect(Some(&disp)) {
            Ok(c) => c,
            Err(_) => return,
        };
        let mut surf = nfua_common_rs::shm_surface::ShmSurface::new(&conn);
        surf.ensure_size(&conn, 128, 128);
        surf.clear((0, 0, 0));
        nfua_common_rs::dialogs::draw_nfua_logo_3x3(&mut surf, 16, 16, 52);

        let mut blue_px = 0usize;
        let mut yellow_px = 0usize;
        let mut other_nonblack = 0usize;
        for px in surf.pixels().chunks_exact(4) {
            let rgb = (px[2], px[1], px[0]);
            if rgb == nfua_common_rs::dialogs::NFUA_LOGO_BLUE {
                blue_px += 1;
            } else if rgb == nfua_common_rs::dialogs::NFUA_LOGO_YELLOW {
                yellow_px += 1;
            } else if rgb != (0, 0, 0) {
                other_nonblack += 1;
            }
        }
        surf.release(&conn);
        assert!(blue_px > 0 && yellow_px > 0, "logo must draw 8 blue + 1 yellow square");
        assert_eq!(
            other_nonblack, 0,
            "NFUA 3x3 logo must have strict 90-deg sharp corners with ZERO anti-aliased/rounded pixels"
        );
        // 8 outer squares vs 1 center square -> exact 8:1 pixel area ratio!
        assert_eq!(blue_px, yellow_px * 8);
    }

    #[test]
    fn test_status_and_self_check_json() {
        let st = conf::status_report();
        assert_eq!(st["app"], "nfua-greeter");
        assert_eq!(st["backend"], "rust");
        let cfg = GreeterConfig::default();
        let (chk, ok) = conf::self_check(&cfg, true);
        assert!(ok);
        assert_eq!(chk["ok"], true);
        assert_eq!(chk["picture"], "(built-in blue)");
    }

    #[test]
    fn test_artwork_degenerate_sizes_never_panic() {
        // 1 px wide/high sources used to hit `clamp(0.0, sw - 1.001)` with max < min.
        for (w, h) in [(1, 1), (1, 50), (50, 1), (0, 0), (0, 10), (2, 2)] {
            let img = artwork::RgbImage::solid(w, h, (10, 20, 30));
            let out = img.resize_bilinear(64, 36);
            assert_eq!(out.data.len(), 64 * 36 * 3, "{w}x{h}");
            let acr = img.acrylic_blur(1, 1, 0.0);
            assert_eq!(acr.data.len(), (acr.w * acr.h * 3) as usize);
            let acr = img.acrylic_blur(u32::MAX, u32::MAX, f32::NAN);
            assert_eq!(acr.data.len(), (acr.w * acr.h * 3) as usize);
        }
        // A truncated buffer (corrupt decode) must not index out of range either.
        let bad = artwork::RgbImage { w: 100, h: 100, data: vec![0; 10] };
        assert_eq!(bad.resize_bilinear(8, 8).data.len(), 8 * 8 * 3);
        // 1x1 colour survives resize exactly.
        let one = artwork::RgbImage::solid(1, 1, (200, 100, 50));
        assert_eq!(&one.resize_bilinear(3, 3).data[..3], &[200, 100, 50]);
    }

    #[test]
    fn test_keysyms_shared_table_ukrainian_only_plus_keypad() {
        // Shared nfua_common_rs table: Ukrainian letters decode, non-Ukrainian Cyrillic does not.
        assert_eq!(xkb::keysym_to_char(0x06ad), Some('ґ'));
        assert_eq!(xkb::keysym_to_char(0x06a4), Some('є'));
        for ks in [0x06a3u32, 0x06b3, 0x06d9, 0x06dc, 0x06df, 0x06f9, 0x06fc, 0x06ff] {
            assert_eq!(xkb::keysym_to_char(ks), None, "{ks:#x}");
        }
        // Keypad stays accepted in password fields.
        assert_eq!(xkb::keysym_to_char(0xffb0), Some('0'));
        assert_eq!(xkb::keysym_to_char(0xffb9), Some('9'));
        assert_eq!(xkb::keysym_to_char(0xffaa), Some('*'));
        assert_eq!(xkb::keysym_to_char(0xffaf), Some('/'));
        // Latin-1 upper half and Unicode keysyms; control code points rejected.
        assert_eq!(xkb::keysym_to_char(0x00e9), Some('é'));
        assert_eq!(xkb::keysym_to_char(0x0100_0491), Some('ґ'));
        assert_eq!(xkb::keysym_to_char(0x0100_0007), None);
        assert_eq!(xkb::keysym_to_char(0xffff_ffff), None);
        // Same level-picking rules as every other NFUA text field.
        let lv = [0x06c7, 0x06e7, 0x06ad, 0x06bd];
        for &(sh, caps, l3) in &[(false, false, false), (true, false, true), (true, true, true)] {
            assert_eq!(
                xkb::pick_level_keysym(lv, sh, caps, l3),
                nfua_common_rs::xkb::pick_level_keysym(lv, sh, caps, l3)
            );
        }
        // Layout badges: unlisted codes get the generic upper-case fallback.
        assert_eq!(xkb::layout_label("ua"), "УКР");
        assert_eq!(xkb::layout_label("ru"), "RU");
        assert_eq!(xkb::layout_label(""), "");
        assert_eq!(xkb::layout_label("ґґґґ"), "ҐҐҐ");
    }

    #[test]
    fn test_loop_timeout_is_deadline_driven_not_periodic() {
        let now = Instant::now();
        // Idle with no deadlines: one long sleep, no periodic wakeups.
        assert_eq!(loop_timeout_ms(now, &[], false, false), MAX_WAIT_MS);
        // Queued work never waits.
        assert_eq!(loop_timeout_ms(now, &[now + Duration::from_secs(5)], true, true), 0);
        // Animation frames.
        assert_eq!(loop_timeout_ms(now, &[], true, false), ANIM_FRAME_MS);
        // Earliest deadline wins, rounded up to whole ms.
        let t = loop_timeout_ms(
            now,
            &[now + Duration::from_millis(900), now + Duration::from_micros(40_200)],
            false,
            false,
        );
        assert_eq!(t, 41);
        // Past deadlines → 0, far deadlines → capped.
        assert_eq!(loop_timeout_ms(now + Duration::from_secs(1), &[now], false, false), 0);
        assert_eq!(
            loop_timeout_ms(now, &[now + Duration::from_secs(3600)], false, false),
            MAX_WAIT_MS
        );
        assert_eq!(merge_timeout(500, -1), 500);
        assert_eq!(merge_timeout(500, 20), 20);
        assert_eq!(merge_timeout(5, 20), 5);
        let m = ms_until_next_minute();
        assert!(m > Duration::from_millis(0) && m <= Duration::from_millis(60_005));
    }

    #[test]
    fn test_controller_deadlines_and_reveal_wipe() {
        let backend = MockBackend::new("alex", false, "");
        let mut cfg = GreeterConfig::default();
        cfg.idle_seconds = 60;
        let model = GreeterModel::new(1280, 720, 1.0, cfg);
        let mut ctl = Controller::new(backend, model, true, None);
        ctl.init_backend().unwrap();
        // Clock view: no controller deadline at all.
        assert!(ctl.next_deadline(true).is_none());
        ctl.lift(true);
        assert!(ctl.backend.has_pending());
        ctl.pump_backend();
        assert!(!ctl.backend.has_pending());
        let dl = ctl.next_deadline(true).expect("idle deadline in sign-in view");
        let left = dl.saturating_duration_since(Instant::now());
        assert!(left > Duration::from_secs(58) && left <= Duration::from_secs(60));
        assert!(ctl.next_deadline(false).is_none());
        // A pending session start is an earlier deadline.
        ctl.pending_session_user = Some(("alex".into(), Instant::now() + Duration::from_millis(60)));
        let dl2 = ctl.next_deadline(false).unwrap();
        assert!(dl2.saturating_duration_since(Instant::now()) <= Duration::from_millis(60));
        ctl.pending_session_user = None;

        // Revealed password copy is dropped on every wipe path.
        for ch in "пароль1".chars() {
            ctl.type_char(ch);
        }
        ctl.toggle_reveal();
        assert_eq!(ctl.model.revealed_text.as_deref(), Some("пароль1"));
        ctl.backspace();
        assert_eq!(ctl.model.revealed_text.as_deref(), Some("пароль"));
        ctl.clear_input();
        assert!(ctl.model.revealed_text.is_none());
        assert_eq!(ctl.model.dots, 0);
        ctl.type_char('x');
        ctl.toggle_reveal();
        ctl.back_to_clock();
        assert!(ctl.model.revealed_text.is_none());
    }

    #[test]
    fn test_sync_xkb_and_activate_with_hostile_inputs() {
        let backend = MockBackend::new("alex", true, "");
        let model = GreeterModel::new(640, 400, 1.0, GreeterConfig::default());
        let mut ctl = Controller::new(backend, model, true, None);
        ctl.init_backend().unwrap();
        ctl.model.layout_codes.clear();
        // No layouts at all: layout actions are no-ops, never an index panic.
        ctl.set_layout(0, None);
        ctl.next_layout(None);
        assert!(!ctl.sync_xkb(None));
        ctl.lift(true);
        ctl.pump_backend();
        for name in [
            "lmenu:", "lmenu:999999999999999999999", "smenu:-1", "smenu:4294967296", "user:",
            "user:-7", "user:99", "menu:", "menu:Format disk", "amenu:", "", "\u{0}",
        ] {
            ctl.activate(name, None);
        }
        // Out-of-range / malformed user indices are ignored: the selection stays valid.
        assert!(ctl.model.sel >= 0 && (ctl.model.sel as usize) < ctl.model.users.len());
        assert!(ctl.selected_user_name().is_some());
        // Oversized / control-laden typing is bounded and filtered.
        ctl.activate("user:other", None);
        ctl.pump_backend();
        assert!(!ctl.model.secret);
        for _ in 0..1000 {
            ctl.type_char('ґ');
        }
        ctl.type_char('\u{7}');
        assert_eq!(ctl.model.text.chars().count(), 256);
    }

    #[test]
    fn test_ini_chaos_garbage_never_panics() {
        let samples: Vec<String> = vec![
            String::new(),
            "\0\0\0".into(),
            "[greeter\nscale=nan\nscale=inf\nscale=-1e40\nidle-seconds=-99999999999\n".into(),
            "[greeter]\nscale=\ncursor-size=1e30\ncursor-size=-5\nidle-seconds=abc\n".into(),
            "[greeter]\n".to_string() + &"picture=".repeat(10_000),
            "=\n==\n[]\n[greeter]\n=x\nfont-family=$(rm -rf ~)\ncursor-theme=../../etc\n".into(),
            String::from_utf8_lossy(&[0xff, 0xfe, b'[', 0x80, b']', b'\n', 0xc3]).into_owned(),
        ];
        for s in &samples {
            let cfg = GreeterConfig::parse_ini(s);
            assert!((10..=600).contains(&cfg.idle_seconds));
            if let ScaleSetting::Fixed(v) = cfg.scale {
                assert!(v.is_finite() && (1.0..=4.0).contains(&v));
            }
            assert!(!cfg.font_family.contains("$("));
            assert!(!cfg.cursor_theme.contains('/'));
        }
    }

    #[test]
    fn test_glib_poll_cycle_dispatches_timeouts() {
        // Real libglib: a 20 ms GLib timeout must surface as a ≤20 ms poll timeout and fire
        // on finish(), proving the prepare/query/poll/check/dispatch glue (no LightDM needed).
        use std::sync::atomic::AtomicUsize;
        static FIRED: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn on_timeout(_: *mut std::ffi::c_void) -> std::ffi::c_int {
            FIRED.fetch_add(1, Ordering::SeqCst);
            0 // G_SOURCE_REMOVE
        }
        let Some(mut gp) = ldm::GlibPoll::open() else {
            eprintln!("libglib-2.0 not available: skipped");
            return;
        };
        type FnTimeoutAdd = unsafe extern "C" fn(
            u32,
            extern "C" fn(*mut std::ffi::c_void) -> std::ffi::c_int,
            *mut std::ffi::c_void,
        ) -> u32;
        let add: FnTimeoutAdd = unsafe {
            let name = std::ffi::CString::new("libglib-2.0.so.0").unwrap();
            let lib = libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            assert!(!lib.is_null());
            let sym = std::ffi::CString::new("g_timeout_add").unwrap();
            let p = libc::dlsym(lib, sym.as_ptr());
            assert!(!p.is_null());
            std::mem::transmute::<*mut std::ffi::c_void, FnTimeoutAdd>(p)
        };
        let Some((mut fds, t0)) = gp.prepare() else {
            eprintln!("GLib default context owned elsewhere: skipped");
            return;
        };
        gp.finish(&mut fds);
        let _ = t0;
        unsafe { add(20, on_timeout, std::ptr::null_mut()) };
        let started = Instant::now();
        while FIRED.load(Ordering::SeqCst) == 0 && started.elapsed() < Duration::from_secs(2) {
            let (mut fds, t) = gp.prepare().expect("context acquirable");
            assert!(t <= 20, "GLib timeout {t} must bound the wait");
            let t = if t < 0 { 50 } else { t };
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, t) };
            gp.finish(&mut fds);
        }
        assert_eq!(FIRED.load(Ordering::SeqCst), 1);
        // Idle context afterwards: GLib reports no deadline of its own.
        let (mut fds, t) = gp.prepare().unwrap();
        gp.finish(&mut fds);
        assert!(t == -1 || t > 20, "unexpected leftover GLib deadline {t}");
        // Unbalanced prepare is closed by the next prepare / Drop without deadlock.
        let _ = gp.prepare();
        let _ = gp.prepare();
        drop(gp);
    }

    #[test]
    fn test_artwork_default_picture_and_acrylic() {
        let pic = artwork::RgbImage::default_picture(320, 180);
        assert_eq!(pic.data.len(), 320 * 180 * 3);
        let acr = pic.acrylic_blur(1920, 1080, 60.0);
        assert!(acr.w >= 64 && acr.h >= 36);
        let av = artwork::AvatarBitmap::procedural_default(96);
        assert_eq!(av.rgba.len(), 96 * 96 * 4);
        // Corners outside circle must be transparent
        assert_eq!(av.rgba[3], 0);
        // Center pixel must be opaque
        let mid = ((48 * 96) + 48) * 4 + 3;
        assert_eq!(av.rgba[mid], 255);
    }

    #[test]
    fn test_live_x11_xtest_interactive_preview() {
        use std::process::{Child, Command, Stdio};
        use x11rb::protocol::xtest::ConnectionExt as XtestExt;

        struct XvfbGuard {
            child: Child,
        }
        impl Drop for XvfbGuard {
            fn drop(&mut self) {
                unsafe {
                    libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
                }
                let dl = Instant::now() + Duration::from_millis(500);
                while Instant::now() < dl {
                    if self.child.try_wait().ok().flatten().is_some() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        struct ProcGuard {
            child: Child,
        }
        impl Drop for ProcGuard {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        // Pick a free display >= :100 (preferring :336..:339, falling back to :630..:649 if stale locks exist)
        // `NFUA_GREETER_TEST_DISPLAY=:N` (N >= 100) pins the display the test may start.
        let mut chosen_disp: Option<String> = env::var("NFUA_GREETER_TEST_DISPLAY")
            .ok()
            .filter(|d| {
                d.strip_prefix(':')
                    .and_then(|n| n.parse::<u32>().ok())
                    .is_some_and(|n| n >= 100)
            });
        let candidates: Vec<u32> = if chosen_disp.is_some() {
            Vec::new()
        } else {
            (336u32..=339).chain(630u32..=649).collect()
        };
        for d in candidates {
            let lock = format!("/tmp/.X{d}-lock");
            let sock = format!("/tmp/.X11-unix/X{d}");
            if !std::path::Path::new(&lock).exists() && !std::path::Path::new(&sock).exists() {
                chosen_disp = Some(format!(":{d}"));
                break;
            }
        }
        let disp = chosen_disp.expect("free display in :336..:339 or :630..:649");
        let disp_num = &disp[1..];
        let xvfb = Command::new("prlimit")
            .args([
                "--core=1:1",
                "Xvfb",
                &disp,
                "-screen",
                "0",
                "1280x720x24",
                "-nolisten",
                "tcp",
                "-dpi",
                "96",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb");
        let _xvfb_guard = XvfbGuard { child: xvfb };

        let sock_path = format!("/tmp/.X11-unix/X{disp_num}");
        let dl = Instant::now() + Duration::from_secs(4);
        while !std::path::Path::new(&sock_path).exists() {
            assert!(Instant::now() < dl, "Xvfb timed out");
            std::thread::sleep(Duration::from_millis(25));
        }

        let tmp = env::temp_dir().join(format!("nfua-greeter-xtest-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);
        let state_file = tmp.join("ui-state.json");
        let exe = env::current_exe().expect("test exe");
        // `NFUA_GREETER_TEST_BIN` pins the binary under test; otherwise locate the compiled
        // nfua-greeter-rs binary (release or debug)
        let pinned = env::var_os("NFUA_GREETER_TEST_BIN")
            .map(PathBuf::from)
            .filter(|p| p.is_file());
        let bin = pinned
            .or_else(|| {
                exe.ancestors().find_map(|p| {
                    let rel = p.join("release").join("nfua-greeter-rs");
                    if rel.is_file() {
                        return Some(rel);
                    }
                    let dbg = p.join("debug").join("nfua-greeter-rs");
                    if dbg.is_file() {
                        return Some(dbg);
                    }
                    None
                })
            })
            .expect("compiled nfua-greeter-rs binary");

        let child = Command::new("prlimit")
            .args([
                "--core=1:1",
                bin.to_str().unwrap(),
                "--preview",
                "--users",
                "2",
                "--size",
                "1280x720",
                "--time",
                "2026-12-02 10:24",
                "--ui-state",
                state_file.to_str().unwrap(),
            ])
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_RUNTIME_DIR", &tmp)
            .env("XDG_CONFIG_HOME", tmp.join("cfg"))
            .env("XDG_CACHE_HOME", tmp.join("cache"))
            .env("NFUA_SCALE_FACTOR", "1")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-greeter-rs preview");
        let _proc_guard = ProcGuard { child };

        let read_state = || -> Option<serde_json::Value> {
            let txt = fs::read_to_string(&state_file).ok()?;
            serde_json::from_str(&txt).ok()
        };
        let wait_for = |pred: &dyn Fn(&serde_json::Value) -> bool| -> serde_json::Value {
            let until = Instant::now() + Duration::from_secs(4);
            while Instant::now() < until {
                if let Some(v) = read_state() {
                    if pred(&v) {
                        return v;
                    }
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            panic!("timed out waiting for UI state; last={:?}", read_state());
        };

        let st0 = wait_for(&|v| v["state"] == "lock");
        assert_eq!(st0["slide"], 0.0);

        let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb");
        let root = conn.setup().roots[screen_num].root;
        let pkeys = PhysicalKeys::from_connection(&conn);

        let click = |x: i16, y: i16| {
            let _ = conn.xtest_fake_input(6, 0, 0, root, x, y, 0); // MotionNotify
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(20));
            let _ = conn.xtest_fake_input(4, 1, 0, root, x, y, 0); // ButtonPress 1
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(20));
            let _ = conn.xtest_fake_input(5, 1, 0, root, x, y, 0); // ButtonRelease 1
            let _ = conn.flush();
        };
        let click_rect = |v: &serde_json::Value, key: &str| {
            let r = v["rects"][key]
                .as_array()
                .unwrap_or_else(|| panic!("missing rect {key} in {v}"));
            let x = (r[0].as_i64().unwrap() + r[2].as_i64().unwrap() / 2) as i16;
            let y = (r[1].as_i64().unwrap() + r[3].as_i64().unwrap() / 2) as i16;
            click(x, y);
        };
        let tap_key = |sym: u32| {
            let kc = pkeys.code_for_keysym(sym).expect("keycode");
            let _ = conn.xtest_fake_input(2, kc, 0, root, 0, 0, 0); // KeyPress
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(15));
            let _ = conn.xtest_fake_input(3, kc, 0, root, 0, 0, 0); // KeyRelease
            let _ = conn.flush();
        };

        // 1. Click clock curtain -> lifts smoothly to signin!
        click(640, 360);
        let st1 = wait_for(&|v| v["state"] == "signin" && v["slide"].as_f64().unwrap_or(0.0) >= 0.99);
        assert_eq!(st1["prompt"], "Password");

        // 2. Type 4 chars via real XTEST KeyPress -> dots == 4
        for ch in ['a', 'b', 'c', 'd'] {
            tap_key(ch as u32);
        }
        let st2 = wait_for(&|v| v["dots"] == 4 && v["rects"]["eye"].is_array());

        // 3. Click reveal-eye button -> revealed == true
        click_rect(&st2, "eye");
        let st3 = wait_for(&|v| v["revealed"] == true);

        // 4. Click submit arrow with wrong password -> state == "wrong"
        click_rect(&st3, "arrow");
        let st4 = wait_for(&|v| v["state"] == "wrong" && v["rects"]["ok"].is_array());

        // 5. Click OK button -> back to signin
        click_rect(&st4, "ok");
        let st5 = wait_for(&|v| v["state"] == "signin" && v["dots"] == 0);

        // 6. Click Layout button -> pick Ukrainian -> layout == "УКР"
        click_rect(&st5, "layout");
        let st6 = wait_for(&|v| v["layout_menu"] == true && v["rects"]["lmenu:1"].is_array());
        click_rect(&st6, "lmenu:1");
        let st7 = wait_for(&|v| v["layout"] == "УКР" && v["layout_menu"] == false);

        // 7. Click Accessibility button -> toggle High contrast
        click_rect(&st7, "a11y");
        let st8 = wait_for(&|v| v["a11y_menu"] == true && v["rects"]["amenu:high_contrast"].is_array());
        click_rect(&st8, "amenu:high_contrast");
        let st9 = wait_for(&|v| v["high_contrast"] == true);

        // 8. Click Session button -> select session 0
        click_rect(&st9, "session");
        let st10 = wait_for(&|v| v["session_menu"] == true && v["rects"]["smenu:0"].is_array());
        click_rect(&st10, "smenu:0");
        let st11 = wait_for(&|v| v["session_menu"] == false);

        // 9. Click "Other user" in bottom-left user switcher -> sel == -1, non-secret prompt
        click_rect(&st11, "user:other");
        let st12 = wait_for(&|v| v["sel"] == -1 && v["secret"] == false && v["prompt"] == "User name");

        // 10. Click Power -> Shut down -> safe preview notice (never touches host power!)
        click_rect(&st12, "power");
        let st13 = wait_for(&|v| v["power_menu"] == true && v["rects"]["menu:Shut down"].is_array());
        click_rect(&st13, "menu:Shut down");
        let st14 = wait_for(&|v| v["state"] == "notice");
        assert!(st14["notice"].as_str().unwrap_or("").contains("Preview mode"));

        // 11. Dismiss notice (OK) then Escape -> slides back to clock curtain!
        click_rect(&st14, "ok");
        let _ = wait_for(&|v| v["state"] == "signin");
        tap_key(XK_ESCAPE);
        let st15 = wait_for(&|v| v["state"] == "lock" && v["slide"].as_f64().unwrap_or(1.0) <= 0.01);
        assert_eq!(st15["state"], "lock");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_multi_monitor_outputs_and_pointer_transitions() {
        let outs = vec![
            ScreenOutput {
                name: "DP-1".into(),
                x: 0,
                y: 0,
                w: 3840,
                h: 2160,
                mm_w: 700,
                mm_h: 394,
                primary: true,
            },
            ScreenOutput {
                name: "HDMI-1".into(),
                x: 3840,
                y: 0,
                w: 1920,
                h: 1080,
                mm_w: 527,
                mm_h: 296,
                primary: false,
            },
            ScreenOutput {
                name: "DP-2".into(),
                x: -1920,
                y: 0,
                w: 1920,
                h: 1080,
                mm_w: 527,
                mm_h: 296,
                primary: false,
            },
        ];

        assert_eq!(xkb::pick_primary_index(&outs), Some(0));
        let secs = xkb::secondary_outputs(&outs, 0);
        assert_eq!(secs.len(), 2);
        assert_eq!(secs[0].0, 1);
        assert_eq!(secs[0].1.name, "HDMI-1");
        assert_eq!(secs[1].0, 2);
        assert_eq!(secs[1].1.name, "DP-2");

        // Pointer transitions across monitors
        assert_eq!(xkb::output_index_at(&outs, 100, 100), Some(0));
        assert_eq!(xkb::output_index_at(&outs, 3840, 540), Some(1));
        assert_eq!(xkb::output_index_at(&outs, -100, 500), Some(2));
        assert_eq!(xkb::output_index_at(&outs, 9999, 9999), None);

        // fit_outputs clamps 4K 2.0 scale down so secondary 1080p still has >= 720 logical height (1080 / 1.5 = 720)
        assert!((xkb::fit_outputs(&outs) - 1.5).abs() < 0.01);
    }
}
