//! LightDM Greeter protocol bindings (`liblightdm-gobject-1.so.0` via `dlopen`) + `MockBackend`.
//!
//! Mirrors `nfua-greeter/greeter/ldm.py` 1:1:
//! - Fail-closed: never caches or logs secrets; `SecretBuf` zeroes every byte with `write_volatile`
//!   immediately after `respond()`, on `backspace()`, on `wipe()`, and on `Drop`.
//! - Real mode speaks directly to the installed LightDM daemon over `LIGHTDM_TO_SERVER_FD` /
//!   `LIGHTDM_FROM_SERVER_FD` through `liblightdm-gobject-1.so.0`, pumping GLib's default main
//!   context synchronously in the X11 event loop (zero background threads).
//! - Preview / Test / Demo mode uses `MockBackend`: never loads `liblightdm` or invokes real
//!   power actions on the host!

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};
use std::fs;
use std::ptr;
use std::sync::Mutex;

const PROMPT_SECRET: c_int = 1;
const MESSAGE_ERROR: c_int = 1;

/// Secure UTF-8 password buffer that tracks per-character byte lengths for `Backspace`
/// and wipes every byte via `ptr::write_volatile` on wipe / drop.
#[derive(Default)]
pub struct SecretBuf {
    bytes: Vec<u8>,
    char_lens: Vec<usize>,
}

impl SecretBuf {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_char(&mut self, ch: char) {
        if self.char_lens.len() >= 512 {
            return;
        }
        let mut tmp = [0u8; 4];
        let s = ch.encode_utf8(&mut tmp);
        self.bytes.extend_from_slice(s.as_bytes());
        self.char_lens.push(s.len());
    }

    pub fn pop_char(&mut self) {
        if let Some(n) = self.char_lens.pop() {
            let new_len = self.bytes.len().saturating_sub(n);
            for b in &mut self.bytes[new_len..] {
                unsafe { ptr::write_volatile(b, 0) };
            }
            self.bytes.truncate(new_len);
        }
    }

    pub fn len_chars(&self) -> usize {
        self.char_lens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.char_lens.is_empty()
    }

    /// Plaintext view strictly for reveal-eye rendering or `MockBackend` comparison (never logged).
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes).unwrap_or("")
    }

    /// Zero every byte in place and clear lengths.
    pub fn wipe(&mut self) {
        for b in &mut self.bytes {
            unsafe { ptr::write_volatile(b, 0) };
        }
        self.bytes.clear();
        self.char_lens.clear();
    }

    /// Execute `f` with a temporary NUL-terminated pointer into our own buffer, then remove NUL.
    pub fn with_c_ptr<T>(&mut self, f: impl FnOnce(*const c_char) -> T) -> T {
        self.bytes.push(0);
        let res = f(self.bytes.as_ptr().cast::<c_char>());
        if let Some(last) = self.bytes.last_mut() {
            unsafe { ptr::write_volatile(last, 0) };
        }
        self.bytes.pop();
        res
    }
}

impl Drop for SecretBuf {
    fn drop(&mut self) {
        self.wipe();
    }
}

#[derive(Debug, Clone)]
pub struct UserInfo {
    pub name: String,
    pub display_name: String,
    pub image: String,
    pub session: String,
    pub logged_in: bool,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub key: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Suspend,
    Shutdown,
    Restart,
}

impl PowerAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Suspend => "Sleep",
            Self::Shutdown => "Shut down",
            Self::Restart => "Restart",
        }
    }

    pub fn verb(self) -> &'static str {
        match self {
            Self::Suspend => "sleep",
            Self::Shutdown => "shut down",
            Self::Restart => "restart",
        }
    }
}

#[derive(Debug, Clone)]
pub enum LdmEvent {
    Prompt { text: String, secret: bool },
    Message { text: String, is_error: bool },
    AuthComplete,
    AutologinExpired,
    Idle,
    Reset,
}

#[derive(Debug, Clone, Default)]
pub struct GreeterHints {
    pub default_session: String,
    pub hide_users: bool,
    pub show_manual_login: bool,
    pub lock_hint: bool,
    pub select_user: String,
    pub autologin_user: String,
    pub autologin_timeout: i32,
}

#[derive(Debug, Clone)]
pub struct LdmError {
    pub message: String,
    pub auth_refused: bool,
}

impl std::fmt::Display for LdmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub trait GreeterBackend {
    fn connect(&mut self, resettable: bool) -> Result<GreeterHints, LdmError>;
    fn hints(&self) -> GreeterHints;
    fn users(&self) -> Vec<UserInfo>;
    fn sessions(&self) -> Vec<SessionInfo>;
    fn login_times(&self, _names: &[String]) -> HashMap<String, u64> {
        HashMap::new()
    }
    fn can_power(&self, action: PowerAction) -> bool;
    fn do_power(&mut self, action: PowerAction) -> Result<(), LdmError>;
    fn authenticate(&mut self, user: Option<&str>) -> Result<(), LdmError>;
    fn authenticate_autologin(&mut self) -> Result<(), LdmError>;
    fn cancel_autologin(&mut self);
    fn respond_secret(&mut self, secret: &mut SecretBuf) -> Result<(), LdmError>;
    fn respond_text(&mut self, text: &str) -> Result<(), LdmError>;
    fn cancel_authentication(&mut self) -> Result<(), LdmError>;
    fn in_authentication(&self) -> bool;
    fn is_authenticated(&self) -> bool;
    fn authentication_user(&self) -> String;
    fn start_session(&mut self, session: Option<&str>) -> Result<(), LdmError>;
    fn pump_events(&mut self) -> Vec<LdmEvent>;

    /// True when events are already queued and the next `pump_events` must not wait.
    fn has_pending(&self) -> bool {
        false
    }

    /// Start one blocking-wait cycle: the file descriptors the backend needs watched and the
    /// longest the caller may sleep (ms, `-1` = no backend deadline). `None` = the backend
    /// can't tell, so the caller must fall back to short polling. Every `Some` must be
    /// followed by exactly one [`GreeterBackend::poll_finish`] with the same fds (revents filled).
    fn poll_prepare(&mut self) -> Option<(Vec<libc::pollfd>, i32)> {
        Some((Vec::new(), -1))
    }

    /// Finish the cycle opened by [`GreeterBackend::poll_prepare`] (dispatches ready sources).
    fn poll_finish(&mut self, _fds: &mut [libc::pollfd]) {}
}

// ---------------------------------------------------------------------------
// GLib default-main-context integration (prepare / query / poll / check / dispatch)
// ---------------------------------------------------------------------------

type FnGMainContextDefault = unsafe extern "C" fn() -> *mut c_void;
type FnGMainContextAcquire = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnGMainContextRelease = unsafe extern "C" fn(*mut c_void);
type FnGMainContextPrepare = unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int;
type FnGMainContextQuery =
    unsafe extern "C" fn(*mut c_void, c_int, *mut c_int, *mut libc::pollfd, c_int) -> c_int;
type FnGMainContextCheck = unsafe extern "C" fn(*mut c_void, c_int, *mut libc::pollfd, c_int) -> c_int;
type FnGMainContextDispatch = unsafe extern "C" fn(*mut c_void);

/// Lets the X11 loop sleep in one `poll()` on the X socket **and** GLib's sources (the LightDM
/// pipes, GDBus wakeups, the autologin timer) instead of waking every few ms to iterate GLib.
/// `GPollFD` (`gint fd; gushort events; gushort revents`) has the same layout as `struct pollfd`
/// on Linux, and GLib's `G_IO_*` bits equal the `POLL*` bits.
pub struct GlibPoll {
    lib: *mut c_void,
    ctx: *mut c_void,
    acquire: FnGMainContextAcquire,
    release: FnGMainContextRelease,
    prepare: FnGMainContextPrepare,
    query: FnGMainContextQuery,
    check: FnGMainContextCheck,
    dispatch: FnGMainContextDispatch,
    max_priority: c_int,
    open_cycle: bool,
}

const _: () = assert!(std::mem::size_of::<libc::pollfd>() == 8);

impl GlibPoll {
    /// Load the GLib main-context API; `None` when `libglib-2.0.so.0` or a symbol is missing.
    pub fn open() -> Option<Self> {
        unsafe {
            let name = CString::new("libglib-2.0.so.0").ok()?;
            let lib = libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if lib.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let cs = CString::new($name).ok()?;
                    let p = libc::dlsym(lib, cs.as_ptr());
                    if p.is_null() {
                        libc::dlclose(lib);
                        return None;
                    }
                    std::mem::transmute::<*mut c_void, $ty>(p)
                }};
            }
            let ctx_default = sym!("g_main_context_default", FnGMainContextDefault);
            let acquire = sym!("g_main_context_acquire", FnGMainContextAcquire);
            let release = sym!("g_main_context_release", FnGMainContextRelease);
            let prepare = sym!("g_main_context_prepare", FnGMainContextPrepare);
            let query = sym!("g_main_context_query", FnGMainContextQuery);
            let check = sym!("g_main_context_check", FnGMainContextCheck);
            let dispatch = sym!("g_main_context_dispatch", FnGMainContextDispatch);
            let ctx = ctx_default();
            if ctx.is_null() {
                libc::dlclose(lib);
                return None;
            }
            Some(Self {
                lib,
                ctx,
                acquire,
                release,
                prepare,
                query,
                check,
                dispatch,
                max_priority: 0,
                open_cycle: false,
            })
        }
    }

    /// `g_main_context_acquire` + `prepare` + `query`: fds to watch and GLib's timeout in ms
    /// (`0` when a source is already ready, `-1` for none). `None` if the context is owned by
    /// another thread.
    pub fn prepare(&mut self) -> Option<(Vec<libc::pollfd>, i32)> {
        if self.open_cycle {
            // A previous cycle was never finished: close it so acquire/release stay balanced.
            self.finish(&mut []);
        }
        unsafe {
            if (self.acquire)(self.ctx) == 0 {
                return None;
            }
            let mut prio: c_int = 0;
            let ready = (self.prepare)(self.ctx, &mut prio) != 0;
            let mut timeout: c_int = -1;
            let mut fds: Vec<libc::pollfd> = vec![libc::pollfd { fd: -1, events: 0, revents: 0 }; 8];
            loop {
                let cap = fds.len().min(c_int::MAX as usize) as c_int;
                let n = (self.query)(self.ctx, prio, &mut timeout, fds.as_mut_ptr(), cap);
                let n = n.max(0) as usize;
                if n > fds.len() && n <= 4096 {
                    fds.resize(n, libc::pollfd { fd: -1, events: 0, revents: 0 });
                    continue;
                }
                fds.truncate(n.min(fds.len()));
                break;
            }
            for f in fds.iter_mut() {
                f.revents = 0;
            }
            self.max_priority = prio;
            self.open_cycle = true;
            Some((fds, if ready { 0 } else { timeout }))
        }
    }

    /// `g_main_context_check` + `dispatch` + `release` with the fds from [`GlibPoll::prepare`].
    pub fn finish(&mut self, fds: &mut [libc::pollfd]) {
        if !self.open_cycle {
            return;
        }
        self.open_cycle = false;
        unsafe {
            let n = fds.len().min(c_int::MAX as usize) as c_int;
            let ptr = if fds.is_empty() { ptr::null_mut() } else { fds.as_mut_ptr() };
            (self.check)(self.ctx, self.max_priority, ptr, n);
            (self.dispatch)(self.ctx);
            (self.release)(self.ctx);
        }
    }
}

impl Drop for GlibPoll {
    fn drop(&mut self) {
        if self.open_cycle {
            self.finish(&mut []);
        }
        // The library stays loaded for the process lifetime (GLib can't be safely unloaded
        // once its default context exists); drop only our extra handle reference.
        if !self.lib.is_null() {
            unsafe {
                libc::dlclose(self.lib);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Real LightDM C ABI bindings via `dlopen`
// ---------------------------------------------------------------------------

#[repr(C)]
struct GError {
    domain: u32,
    code: c_int,
    message: *const c_char,
}

#[repr(C)]
struct GList {
    data: *mut c_void,
    next: *mut GList,
    prev: *mut GList,
}

type FnGErrorFree = unsafe extern "C" fn(*mut GError);
type FnGMainContextIter = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnGSignalConnectData = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const c_void,
    *mut c_void,
    *const c_void,
    c_int,
) -> c_ulong;
type FnGObjectUnref = unsafe extern "C" fn(*mut c_void);

type FnGreeterNew = unsafe extern "C" fn() -> *mut c_void;
type FnSetResettable = unsafe extern "C" fn(*mut c_void, c_int);
type FnConnectSync = unsafe extern "C" fn(*mut c_void, *mut *mut GError) -> c_int;
type FnGetStr = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type FnGetBool = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnGetInt = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnCancelAutologin = unsafe extern "C" fn(*mut c_void);
type FnAuth = unsafe extern "C" fn(*mut c_void, *const c_char, *mut *mut GError) -> c_int;
type FnAuthAuto = unsafe extern "C" fn(*mut c_void, *mut *mut GError) -> c_int;
type FnRespond = unsafe extern "C" fn(*mut c_void, *const c_char, *mut *mut GError) -> c_int;
type FnCancelAuth = unsafe extern "C" fn(*mut c_void, *mut *mut GError) -> c_int;
type FnStartSession = unsafe extern "C" fn(*mut c_void, *const c_char, *mut *mut GError) -> c_int;
type FnCanPower = unsafe extern "C" fn() -> c_int;
type FnDoPower = unsafe extern "C" fn(*mut *mut GError) -> c_int;
type FnUserListInst = unsafe extern "C" fn() -> *mut c_void;
type FnUserListUsers = unsafe extern "C" fn(*mut c_void) -> *mut GList;
type FnGetSessions = unsafe extern "C" fn() -> *mut GList;

unsafe fn cstr_to_string(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

unsafe extern "C" fn cb_show_prompt(
    _greeter: *mut c_void,
    text: *const c_char,
    prompt_type: c_int,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let queue = &*(user_data as *const Mutex<VecDeque<LdmEvent>>);
    if let Ok(mut q) = queue.lock() {
        q.push_back(LdmEvent::Prompt {
            text: cstr_to_string(text),
            secret: prompt_type == PROMPT_SECRET,
        });
    }
}

unsafe extern "C" fn cb_show_message(
    _greeter: *mut c_void,
    text: *const c_char,
    msg_type: c_int,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let queue = &*(user_data as *const Mutex<VecDeque<LdmEvent>>);
    if let Ok(mut q) = queue.lock() {
        q.push_back(LdmEvent::Message {
            text: cstr_to_string(text),
            is_error: msg_type == MESSAGE_ERROR,
        });
    }
}

unsafe extern "C" fn cb_auth_complete(_greeter: *mut c_void, user_data: *mut c_void) {
    if let Some(q) = (user_data as *const Mutex<VecDeque<LdmEvent>>).as_ref() {
        if let Ok(mut guard) = q.lock() {
            guard.push_back(LdmEvent::AuthComplete);
        }
    }
}

unsafe extern "C" fn cb_autologin_expired(_greeter: *mut c_void, user_data: *mut c_void) {
    if let Some(q) = (user_data as *const Mutex<VecDeque<LdmEvent>>).as_ref() {
        if let Ok(mut guard) = q.lock() {
            guard.push_back(LdmEvent::AutologinExpired);
        }
    }
}

unsafe extern "C" fn cb_idle(_greeter: *mut c_void, user_data: *mut c_void) {
    if let Some(q) = (user_data as *const Mutex<VecDeque<LdmEvent>>).as_ref() {
        if let Ok(mut guard) = q.lock() {
            guard.push_back(LdmEvent::Idle);
        }
    }
}

unsafe extern "C" fn cb_reset(_greeter: *mut c_void, user_data: *mut c_void) {
    if let Some(q) = (user_data as *const Mutex<VecDeque<LdmEvent>>).as_ref() {
        if let Ok(mut guard) = q.lock() {
            guard.push_back(LdmEvent::Reset);
        }
    }
}

/// Probe whether `liblightdm-gobject-1.so.0` is loadable (used by `--check`).
pub fn probe_liblightdm() -> bool {
    unsafe {
        let Ok(name) = CString::new("liblightdm-gobject-1.so.0") else {
            return false;
        };
        let lib = libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
        if lib.is_null() {
            return false;
        }
        libc::dlclose(lib);
        true
    }
}

pub struct RealLightDmBackend {
    lib_glib: *mut c_void,
    lib_gobj: *mut c_void,
    lib_ldm: *mut c_void,
    greeter: *mut c_void,
    events: Box<Mutex<VecDeque<LdmEvent>>>,

    g_error_free: FnGErrorFree,
    g_main_iter: FnGMainContextIter,
    g_object_unref: FnGObjectUnref,
    glib_poll: Option<GlibPoll>,

    set_resettable: FnSetResettable,
    connect_sync: FnConnectSync,
    default_session: FnGetStr,
    hide_users: FnGetBool,
    manual_login: FnGetBool,
    lock_hint: FnGetBool,
    select_user: FnGetStr,
    autologin_user: FnGetStr,
    autologin_timeout: FnGetInt,
    cancel_autologin_fn: FnCancelAutologin,
    authenticate_fn: FnAuth,
    authenticate_autologin_fn: FnAuthAuto,
    respond_fn: FnRespond,
    cancel_auth_fn: FnCancelAuth,
    in_auth_fn: FnGetBool,
    is_auth_fn: FnGetBool,
    auth_user_fn: FnGetStr,
    start_session_fn: FnStartSession,

    can_suspend: FnCanPower,
    can_restart: FnCanPower,
    can_shutdown: FnCanPower,
    do_suspend: FnDoPower,
    do_restart: FnDoPower,
    do_shutdown: FnDoPower,

    user_list_inst: FnUserListInst,
    user_list_users: FnUserListUsers,
    user_name: FnGetStr,
    user_display_name: FnGetStr,
    user_image: FnGetStr,
    user_session: FnGetStr,
    user_logged_in: FnGetBool,

    get_sessions: FnGetSessions,
    session_key: FnGetStr,
    session_name: FnGetStr,
}

impl RealLightDmBackend {
    pub fn open() -> Result<Self, LdmError> {
        unsafe {
            let dl = |soname: &str| -> Result<*mut c_void, LdmError> {
                let cs = CString::new(soname).map_err(|e| LdmError {
                    message: e.to_string(),
                    auth_refused: false,
                })?;
                let p = libc::dlopen(cs.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
                if p.is_null() {
                    return Err(LdmError {
                        message: format!("failed to dlopen {soname}"),
                        auth_refused: false,
                    });
                }
                Ok(p)
            };
            let lib_glib = dl("libglib-2.0.so.0")?;
            let lib_gobj = dl("libgobject-2.0.so.0")?;
            let lib_ldm = dl("liblightdm-gobject-1.so.0")?;

            macro_rules! sym {
                ($lib:expr, $name:literal, $ty:ty) => {{
                    let cs = CString::new($name).unwrap();
                    let p = libc::dlsym($lib, cs.as_ptr());
                    if p.is_null() {
                        return Err(LdmError {
                            message: format!("missing symbol {}", $name),
                            auth_refused: false,
                        });
                    }
                    std::mem::transmute::<*mut c_void, $ty>(p)
                }};
            }

            let g_error_free = sym!(lib_glib, "g_error_free", FnGErrorFree);
            let g_main_iter = sym!(lib_glib, "g_main_context_iteration", FnGMainContextIter);
            let g_sig_connect = sym!(lib_gobj, "g_signal_connect_data", FnGSignalConnectData);
            let g_object_unref = sym!(lib_gobj, "g_object_unref", FnGObjectUnref);

            let greeter_new = sym!(lib_ldm, "lightdm_greeter_new", FnGreeterNew);
            let greeter = greeter_new();
            if greeter.is_null() {
                return Err(LdmError {
                    message: "lightdm_greeter_new returned NULL".to_string(),
                    auth_refused: false,
                });
            }

            let events = Box::new(Mutex::new(VecDeque::new()));
            let ev_ptr = (&*events as *const Mutex<VecDeque<LdmEvent>>) as *mut c_void;

            let wire = |sig: &str, cb: *const c_void| {
                let cs = CString::new(sig).unwrap();
                g_sig_connect(greeter, cs.as_ptr(), cb, ev_ptr, ptr::null(), 0);
            };
            wire("show-prompt", cb_show_prompt as *const c_void);
            wire("show-message", cb_show_message as *const c_void);
            wire("authentication-complete", cb_auth_complete as *const c_void);
            wire(
                "autologin-timer-expired",
                cb_autologin_expired as *const c_void,
            );
            wire("idle", cb_idle as *const c_void);
            wire("reset", cb_reset as *const c_void);

            Ok(Self {
                lib_glib,
                lib_gobj,
                lib_ldm,
                greeter,
                events,
                g_error_free,
                g_main_iter,
                g_object_unref,
                glib_poll: GlibPoll::open(),
                set_resettable: sym!(lib_ldm, "lightdm_greeter_set_resettable", FnSetResettable),
                connect_sync: sym!(
                    lib_ldm,
                    "lightdm_greeter_connect_to_daemon_sync",
                    FnConnectSync
                ),
                default_session: sym!(
                    lib_ldm,
                    "lightdm_greeter_get_default_session_hint",
                    FnGetStr
                ),
                hide_users: sym!(lib_ldm, "lightdm_greeter_get_hide_users_hint", FnGetBool),
                manual_login: sym!(
                    lib_ldm,
                    "lightdm_greeter_get_show_manual_login_hint",
                    FnGetBool
                ),
                lock_hint: sym!(lib_ldm, "lightdm_greeter_get_lock_hint", FnGetBool),
                select_user: sym!(lib_ldm, "lightdm_greeter_get_select_user_hint", FnGetStr),
                autologin_user: sym!(lib_ldm, "lightdm_greeter_get_autologin_user_hint", FnGetStr),
                autologin_timeout: sym!(
                    lib_ldm,
                    "lightdm_greeter_get_autologin_timeout_hint",
                    FnGetInt
                ),
                cancel_autologin_fn: sym!(
                    lib_ldm,
                    "lightdm_greeter_cancel_autologin",
                    FnCancelAutologin
                ),
                authenticate_fn: sym!(lib_ldm, "lightdm_greeter_authenticate", FnAuth),
                authenticate_autologin_fn: sym!(
                    lib_ldm,
                    "lightdm_greeter_authenticate_autologin",
                    FnAuthAuto
                ),
                respond_fn: sym!(lib_ldm, "lightdm_greeter_respond", FnRespond),
                cancel_auth_fn: sym!(
                    lib_ldm,
                    "lightdm_greeter_cancel_authentication",
                    FnCancelAuth
                ),
                in_auth_fn: sym!(lib_ldm, "lightdm_greeter_get_in_authentication", FnGetBool),
                is_auth_fn: sym!(lib_ldm, "lightdm_greeter_get_is_authenticated", FnGetBool),
                auth_user_fn: sym!(lib_ldm, "lightdm_greeter_get_authentication_user", FnGetStr),
                start_session_fn: sym!(
                    lib_ldm,
                    "lightdm_greeter_start_session_sync",
                    FnStartSession
                ),
                can_suspend: sym!(lib_ldm, "lightdm_get_can_suspend", FnCanPower),
                can_restart: sym!(lib_ldm, "lightdm_get_can_restart", FnCanPower),
                can_shutdown: sym!(lib_ldm, "lightdm_get_can_shutdown", FnCanPower),
                do_suspend: sym!(lib_ldm, "lightdm_suspend", FnDoPower),
                do_restart: sym!(lib_ldm, "lightdm_restart", FnDoPower),
                do_shutdown: sym!(lib_ldm, "lightdm_shutdown", FnDoPower),
                user_list_inst: sym!(lib_ldm, "lightdm_user_list_get_instance", FnUserListInst),
                user_list_users: sym!(lib_ldm, "lightdm_user_list_get_users", FnUserListUsers),
                user_name: sym!(lib_ldm, "lightdm_user_get_name", FnGetStr),
                user_display_name: sym!(lib_ldm, "lightdm_user_get_display_name", FnGetStr),
                user_image: sym!(lib_ldm, "lightdm_user_get_image", FnGetStr),
                user_session: sym!(lib_ldm, "lightdm_user_get_session", FnGetStr),
                user_logged_in: sym!(lib_ldm, "lightdm_user_get_logged_in", FnGetBool),
                get_sessions: sym!(lib_ldm, "lightdm_get_sessions", FnGetSessions),
                session_key: sym!(lib_ldm, "lightdm_session_get_key", FnGetStr),
                session_name: sym!(lib_ldm, "lightdm_session_get_name", FnGetStr),
            })
        }
    }

    unsafe fn check_gerr(&self, ok: c_int, err: *mut GError) -> Result<(), LdmError> {
        if !err.is_null() {
            let msg = cstr_to_string((*err).message);
            (self.g_error_free)(err);
            let auth_refused = msg.contains("InteractiveAuthorizationRequired")
                || msg.contains("AccessDenied")
                || msg.contains("Authorization");
            return Err(LdmError {
                message: if msg.is_empty() {
                    "LightDM error".to_string()
                } else {
                    msg
                },
                auth_refused,
            });
        }
        if ok == 0 {
            return Err(LdmError {
                message: "LightDM refused the request".to_string(),
                auth_refused: false,
            });
        }
        Ok(())
    }
}

impl GreeterBackend for RealLightDmBackend {
    fn connect(&mut self, resettable: bool) -> Result<GreeterHints, LdmError> {
        unsafe {
            if resettable {
                (self.set_resettable)(self.greeter, 1);
            }
            let mut err: *mut GError = ptr::null_mut();
            let ok = (self.connect_sync)(self.greeter, &mut err);
            self.check_gerr(ok, err)?;
        }
        Ok(self.hints())
    }

    fn hints(&self) -> GreeterHints {
        unsafe {
            GreeterHints {
                default_session: cstr_to_string((self.default_session)(self.greeter)),
                hide_users: (self.hide_users)(self.greeter) != 0,
                show_manual_login: (self.manual_login)(self.greeter) != 0,
                lock_hint: (self.lock_hint)(self.greeter) != 0,
                select_user: cstr_to_string((self.select_user)(self.greeter)),
                autologin_user: cstr_to_string((self.autologin_user)(self.greeter)),
                autologin_timeout: (self.autologin_timeout)(self.greeter),
            }
        }
    }

    fn users(&self) -> Vec<UserInfo> {
        let mut out = Vec::new();
        unsafe {
            let list = (self.user_list_inst)();
            if list.is_null() {
                return out;
            }
            let mut node = (self.user_list_users)(list);
            while !node.is_null() {
                let u = (*node).data;
                if !u.is_null() {
                    let name = cstr_to_string((self.user_name)(u));
                    let disp = cstr_to_string((self.user_display_name)(u));
                    out.push(UserInfo {
                        display_name: if disp.is_empty() { name.clone() } else { disp },
                        name,
                        image: cstr_to_string((self.user_image)(u)),
                        session: cstr_to_string((self.user_session)(u)),
                        logged_in: (self.user_logged_in)(u) != 0,
                    });
                }
                node = (*node).next;
            }
        }
        out
    }

    fn sessions(&self) -> Vec<SessionInfo> {
        let mut out = Vec::new();
        unsafe {
            let mut node = (self.get_sessions)();
            while !node.is_null() {
                let s = (*node).data;
                if !s.is_null() {
                    let key = cstr_to_string((self.session_key)(s));
                    let name = cstr_to_string((self.session_name)(s));
                    if !key.is_empty() {
                        out.push(SessionInfo {
                            name: if name.is_empty() { key.clone() } else { name },
                            key,
                        });
                    }
                }
                node = (*node).next;
            }
        }
        if out.is_empty() {
            discover_system_sessions()
        } else {
            out
        }
    }

    fn can_power(&self, action: PowerAction) -> bool {
        unsafe {
            match action {
                PowerAction::Suspend => (self.can_suspend)() != 0,
                PowerAction::Shutdown => (self.can_shutdown)() != 0,
                PowerAction::Restart => (self.can_restart)() != 0,
            }
        }
    }

    fn do_power(&mut self, action: PowerAction) -> Result<(), LdmError> {
        unsafe {
            let mut err: *mut GError = ptr::null_mut();
            let ok = match action {
                PowerAction::Suspend => (self.do_suspend)(&mut err),
                PowerAction::Shutdown => (self.do_shutdown)(&mut err),
                PowerAction::Restart => (self.do_restart)(&mut err),
            };
            self.check_gerr(ok, err)
        }
    }

    fn authenticate(&mut self, user: Option<&str>) -> Result<(), LdmError> {
        unsafe {
            let cs = user.and_then(|u| CString::new(u).ok());
            let ptr_u = cs.as_ref().map_or(ptr::null(), |c| c.as_ptr());
            let mut err: *mut GError = ptr::null_mut();
            let ok = (self.authenticate_fn)(self.greeter, ptr_u, &mut err);
            self.check_gerr(ok, err)
        }
    }

    fn authenticate_autologin(&mut self) -> Result<(), LdmError> {
        unsafe {
            let mut err: *mut GError = ptr::null_mut();
            let ok = (self.authenticate_autologin_fn)(self.greeter, &mut err);
            self.check_gerr(ok, err)
        }
    }

    fn cancel_autologin(&mut self) {
        unsafe {
            (self.cancel_autologin_fn)(self.greeter);
        }
    }

    fn respond_secret(&mut self, secret: &mut SecretBuf) -> Result<(), LdmError> {
        let mut err: *mut GError = ptr::null_mut();
        let ok = secret.with_c_ptr(|p| unsafe { (self.respond_fn)(self.greeter, p, &mut err) });
        unsafe { self.check_gerr(ok, err) }
    }

    fn respond_text(&mut self, text: &str) -> Result<(), LdmError> {
        let cs = CString::new(text).unwrap_or_default();
        unsafe {
            let mut err: *mut GError = ptr::null_mut();
            let ok = (self.respond_fn)(self.greeter, cs.as_ptr(), &mut err);
            self.check_gerr(ok, err)
        }
    }

    fn cancel_authentication(&mut self) -> Result<(), LdmError> {
        if !self.in_authentication() {
            return Ok(());
        }
        unsafe {
            let mut err: *mut GError = ptr::null_mut();
            let ok = (self.cancel_auth_fn)(self.greeter, &mut err);
            self.check_gerr(ok, err)
        }
    }

    fn in_authentication(&self) -> bool {
        unsafe { (self.in_auth_fn)(self.greeter) != 0 }
    }

    fn is_authenticated(&self) -> bool {
        unsafe { (self.is_auth_fn)(self.greeter) != 0 }
    }

    fn authentication_user(&self) -> String {
        unsafe { cstr_to_string((self.auth_user_fn)(self.greeter)) }
    }

    fn start_session(&mut self, session: Option<&str>) -> Result<(), LdmError> {
        let cs = session.and_then(|s| CString::new(s).ok());
        let ptr_s = cs.as_ref().map_or(ptr::null(), |c| c.as_ptr());
        unsafe {
            let mut err: *mut GError = ptr::null_mut();
            let ok = (self.start_session_fn)(self.greeter, ptr_s, &mut err);
            self.check_gerr(ok, err)
        }
    }

    fn pump_events(&mut self) -> Vec<LdmEvent> {
        unsafe {
            for _ in 0..50 {
                if (self.g_main_iter)(ptr::null_mut(), 0) == 0 {
                    break;
                }
            }
        }
        let mut out = Vec::new();
        if let Ok(mut q) = self.events.lock() {
            while let Some(ev) = q.pop_front() {
                out.push(ev);
            }
        }
        out
    }

    fn has_pending(&self) -> bool {
        self.events.lock().map(|q| !q.is_empty()).unwrap_or(false)
    }

    fn poll_prepare(&mut self) -> Option<(Vec<libc::pollfd>, i32)> {
        self.glib_poll.as_mut()?.prepare()
    }

    fn poll_finish(&mut self, fds: &mut [libc::pollfd]) {
        if let Some(gp) = self.glib_poll.as_mut() {
            gp.finish(fds);
        }
    }
}

impl Drop for RealLightDmBackend {
    fn drop(&mut self) {
        // Close any open GLib poll cycle while libglib is still certainly loaded.
        drop(self.glib_poll.take());
        unsafe {
            if !self.greeter.is_null() {
                (self.g_object_unref)(self.greeter);
            }
            if !self.lib_ldm.is_null() {
                libc::dlclose(self.lib_ldm);
            }
            if !self.lib_gobj.is_null() {
                libc::dlclose(self.lib_gobj);
            }
            if !self.lib_glib.is_null() {
                libc::dlclose(self.lib_glib);
            }
        }
    }
}

/// Discover available X11 sessions from `/usr/share/xsessions/*.desktop`.
pub fn discover_system_sessions() -> Vec<SessionInfo> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir("/usr/share/xsessions") {
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for ent in entries {
            let path = ent.path();
            if path.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Some(key) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(String::from)
            else {
                continue;
            };
            let mut name = key.clone();
            if let Ok(txt) = fs::read_to_string(&path) {
                for line in txt.lines() {
                    if let Some(rest) = line.strip_prefix("Name=") {
                        let trimmed = rest.trim();
                        if !trimmed.is_empty() {
                            name = trimmed.to_string();
                            break;
                        }
                    }
                }
            }
            out.push(SessionInfo { key, name });
        }
    }
    if out.is_empty() {
        out.push(SessionInfo {
            key: "xfce".to_string(),
            name: "Xfce Session".to_string(),
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Standalone Mock Backend for `--preview`, `--test-mode`, `--demo`, and unit tests
// ---------------------------------------------------------------------------

pub struct MockBackend {
    pub users_list: Vec<UserInfo>,
    pub sessions_list: Vec<SessionInfo>,
    pub can_suspend_flag: bool,
    pub allow_power_flag: bool,
    pub show_manual: bool,
    in_auth: bool,
    authenticated: bool,
    auth_user: String,
    expecting_username: bool,
    pending_events: VecDeque<LdmEvent>,
    pub valid_password: String,
}

impl MockBackend {
    pub fn new(primary_user: &str, multi_user: bool, avatar: &str) -> Self {
        let mut users = vec![UserInfo {
            name: primary_user.to_string(),
            display_name: primary_user.to_string(),
            image: avatar.to_string(),
            session: "xfce".to_string(),
            logged_in: true,
        }];
        if multi_user {
            users.push(UserInfo {
                name: "maria".to_string(),
                display_name: "Maria".to_string(),
                image: String::new(),
                session: "xfce".to_string(),
                logged_in: false,
            });
        }
        let mut sessions = discover_system_sessions();
        if sessions.len() == 1 {
            // Keep preview session picker realistic
            if !sessions.iter().any(|s| s.key == "xfce") {
                sessions.insert(
                    0,
                    SessionInfo {
                        key: "xfce".to_string(),
                        name: "Xfce Session".to_string(),
                    },
                );
            }
        }
        Self {
            users_list: users,
            sessions_list: sessions,
            can_suspend_flag: true,
            allow_power_flag: false, // preview refuses host power cleanly with notice
            show_manual: multi_user,
            in_auth: false,
            authenticated: false,
            auth_user: String::new(),
            expecting_username: false,
            pending_events: VecDeque::new(),
            valid_password: "nfua".to_string(),
        }
    }
}

impl GreeterBackend for MockBackend {
    fn connect(&mut self, _resettable: bool) -> Result<GreeterHints, LdmError> {
        Ok(self.hints())
    }

    fn hints(&self) -> GreeterHints {
        GreeterHints {
            default_session: self
                .sessions_list
                .first()
                .map(|s| s.key.clone())
                .unwrap_or_else(|| "xfce".to_string()),
            hide_users: false,
            show_manual_login: self.show_manual,
            lock_hint: false,
            select_user: String::new(),
            autologin_user: String::new(),
            autologin_timeout: 0,
        }
    }

    fn users(&self) -> Vec<UserInfo> {
        self.users_list.clone()
    }

    fn sessions(&self) -> Vec<SessionInfo> {
        self.sessions_list.clone()
    }

    fn can_power(&self, action: PowerAction) -> bool {
        match action {
            PowerAction::Suspend => self.can_suspend_flag,
            PowerAction::Shutdown | PowerAction::Restart => true,
        }
    }

    fn do_power(&mut self, action: PowerAction) -> Result<(), LdmError> {
        if self.allow_power_flag {
            return Ok(());
        }
        Err(LdmError {
            message: format!(
                "Preview mode: {} simulated (host power untouched).",
                action.verb()
            ),
            auth_refused: false,
        })
    }

    fn authenticate(&mut self, user: Option<&str>) -> Result<(), LdmError> {
        self.in_auth = true;
        self.authenticated = false;
        self.pending_events.clear();
        match user {
            Some(u) if !u.is_empty() => {
                self.auth_user = u.to_string();
                self.expecting_username = false;
                self.pending_events.push_back(LdmEvent::Prompt {
                    text: "Password:".to_string(),
                    secret: true,
                });
            }
            _ => {
                self.auth_user.clear();
                self.expecting_username = true;
                self.pending_events.push_back(LdmEvent::Prompt {
                    text: "login:".to_string(),
                    secret: false,
                });
            }
        }
        Ok(())
    }

    fn authenticate_autologin(&mut self) -> Result<(), LdmError> {
        Ok(())
    }

    fn cancel_autologin(&mut self) {}

    fn respond_secret(&mut self, secret: &mut SecretBuf) -> Result<(), LdmError> {
        self.authenticated = !secret.is_empty() && secret.as_str() == self.valid_password;
        self.in_auth = false;
        self.pending_events.push_back(LdmEvent::AuthComplete);
        Ok(())
    }

    fn respond_text(&mut self, text: &str) -> Result<(), LdmError> {
        if self.expecting_username {
            self.auth_user = text.trim().to_string();
            self.expecting_username = false;
            self.pending_events.push_back(LdmEvent::Prompt {
                text: "Password:".to_string(),
                secret: true,
            });
        } else {
            self.authenticated = text == self.valid_password;
            self.in_auth = false;
            self.pending_events.push_back(LdmEvent::AuthComplete);
        }
        Ok(())
    }

    fn cancel_authentication(&mut self) -> Result<(), LdmError> {
        self.in_auth = false;
        self.authenticated = false;
        self.expecting_username = false;
        self.pending_events.clear();
        Ok(())
    }

    fn in_authentication(&self) -> bool {
        self.in_auth
    }

    fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    fn authentication_user(&self) -> String {
        self.auth_user.clone()
    }

    fn start_session(&mut self, _session: Option<&str>) -> Result<(), LdmError> {
        Ok(())
    }

    fn pump_events(&mut self) -> Vec<LdmEvent> {
        self.pending_events.drain(..).collect()
    }

    fn has_pending(&self) -> bool {
        !self.pending_events.is_empty()
    }
}
