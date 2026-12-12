//! Display Manager Greeter protocol bindings:
//! - Native `nfua-dm` IPC (`NfuaDmBackend` over inherited Unix `socketpair` `NFUA_DM_FD`, zero GLib).
//! - Legacy LightDM fallback (`liblightdm-gobject-1.so.0` via `dlopen` when `LIGHTDM_TO_SERVER_FD` is set).
//! - Standalone `MockBackend` for `--preview`, `--test-mode`, `--demo`, and unit tests.
//!
//! Fail-closed invariants:
//! - Never caches or logs secrets; `SecretBuf` zeroes every byte with `write_volatile`
//!   immediately after `respond()`, on `backspace()`, on `wipe()`, and on `Drop`.
//! - Preview / Test / Demo mode uses `MockBackend`: never loads `liblightdm` or invokes real
//!   power actions on the host!

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};
use std::fs;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const PROMPT_SECRET: c_int = 1;
const MESSAGE_ERROR: c_int = 1;

const SECRET_MAX_CHARS: usize = 512;
const SECRET_BUF_CAP: usize = SECRET_MAX_CHARS * 4 + 1;

enum SecretBacking {
    Mmap {
        ptr: *mut u8,
        cap: usize,
        locked: bool,
    },
    Heap(Vec<u8>),
}

/// Secure UTF-8 password buffer backed by a dedicated `mmap` + `mlock` + `MADV_DONTDUMP` page
/// (with a clean fallback if `mlock` fails under a small `RLIMIT_MEMLOCK` or if `mmap` fails).
/// Tracks per-character byte lengths for `Backspace` and wipes every byte via `write_volatile`
/// + `compiler_fence` on `pop_char`, `wipe`, and `Drop`.
pub struct SecretBuf {
    backing: SecretBacking,
    len: usize,
    char_lens: Vec<usize>,
}

// SAFETY: `SecretBuf` uniquely owns its private anonymous `mmap` mapping (or heap `Vec`),
// with no shared mutable aliasing.
unsafe impl Send for SecretBuf {}

impl Default for SecretBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretBuf {
    pub fn new() -> Self {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_size = if page > 0 { page as usize } else { 4096 };
        let cap = SECRET_BUF_CAP.div_ceil(page_size) * page_size;
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                cap,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        let backing = if ptr != libc::MAP_FAILED && !ptr.is_null() {
            // Best-effort mlock (gracefully tolerates tiny test RLIMIT_MEMLOCK) + MADV_DONTDUMP.
            let locked = unsafe { libc::mlock(ptr, cap) } == 0;
            unsafe {
                let _ = libc::madvise(ptr, cap, libc::MADV_DONTDUMP);
            }
            SecretBacking::Mmap {
                ptr: ptr.cast::<u8>(),
                cap,
                locked,
            }
        } else {
            SecretBacking::Heap(vec![0u8; SECRET_BUF_CAP])
        };
        Self {
            backing,
            len: 0,
            char_lens: Vec::with_capacity(SECRET_MAX_CHARS),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_mmap_backed(&self) -> bool {
        matches!(self.backing, SecretBacking::Mmap { .. })
    }

    fn cap(&self) -> usize {
        match &self.backing {
            SecretBacking::Mmap { cap, .. } => *cap,
            SecretBacking::Heap(v) => v.len(),
        }
    }

    fn as_ptr(&self) -> *const u8 {
        match &self.backing {
            SecretBacking::Mmap { ptr, .. } => *ptr,
            SecretBacking::Heap(v) => v.as_ptr(),
        }
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        match &mut self.backing {
            SecretBacking::Mmap { ptr, .. } => *ptr,
            SecretBacking::Heap(v) => v.as_mut_ptr(),
        }
    }

    pub fn push_char(&mut self, ch: char) {
        if self.char_lens.len() >= SECRET_MAX_CHARS {
            return;
        }
        let mut tmp = [0u8; 4];
        let s = ch.encode_utf8(&mut tmp);
        let n = s.len();
        if self.len + n + 1 > self.cap() {
            for b in &mut tmp {
                unsafe { ptr::write_volatile(b, 0) };
            }
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
            return;
        }
        let dst = self.as_mut_ptr();
        for (i, &b) in s.as_bytes().iter().enumerate() {
            unsafe { ptr::write_volatile(dst.add(self.len + i), b) };
        }
        for b in &mut tmp {
            unsafe { ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        self.len += n;
        self.char_lens.push(n);
    }

    pub fn pop_char(&mut self) {
        if let Some(n) = self.char_lens.pop() {
            let new_len = self.len.saturating_sub(n);
            let dst = self.as_mut_ptr();
            for i in new_len..self.len {
                unsafe { ptr::write_volatile(dst.add(i), 0) };
            }
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
            self.len = new_len;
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
        let slice = unsafe { std::slice::from_raw_parts(self.as_ptr(), self.len) };
        std::str::from_utf8(slice).unwrap_or("")
    }

    /// Zero every byte in place and clear lengths.
    pub fn wipe(&mut self) {
        let cap = self.cap();
        let dst = self.as_mut_ptr();
        for i in 0..cap {
            unsafe { ptr::write_volatile(dst.add(i), 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        self.len = 0;
        self.char_lens.clear();
    }

    /// Execute `f` with a temporary NUL-terminated pointer into our own buffer, then re-zero NUL.
    pub fn with_c_ptr<T>(&mut self, f: impl FnOnce(*const c_char) -> T) -> T {
        let idx = self.len;
        let dst = self.as_mut_ptr();
        unsafe { ptr::write_volatile(dst.add(idx), 0) };
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        let res = f(self.as_ptr().cast::<c_char>());
        let dst = self.as_mut_ptr();
        unsafe { ptr::write_volatile(dst.add(idx), 0) };
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        res
    }
}

impl Drop for SecretBuf {
    fn drop(&mut self) {
        self.wipe();
        if let SecretBacking::Mmap { ptr, cap, locked } = self.backing {
            unsafe {
                if locked {
                    let _ = libc::munlock(ptr.cast(), cap);
                }
                let _ = libc::munmap(ptr.cast(), cap);
            }
        }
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
    /// The display manager closed the IPC socket or it failed: the greeter must exit.
    Disconnected,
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

    /// True once the link to the display manager is gone for good (the greeter must exit).
    fn disconnected(&self) -> bool {
        false
    }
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
                // GLib/GObject/LightDM register static GType strings and must never be unmapped.
                let p = libc::dlopen(
                    cs.as_ptr(),
                    libc::RTLD_LAZY | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
                );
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
        if secret.as_str().as_bytes().contains(&0) {
            secret.wipe();
            return Err(LdmError {
                message: "password must not contain NUL bytes".to_string(),
                auth_refused: false,
            });
        }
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
            // Never dlclose GLib/GObject/liblightdm-gobject (loaded with RTLD_NODELETE).
            let _ = (self.lib_ldm, self.lib_gobj, self.lib_glib);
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
            key: "nfua-rust".to_string(),
            name: "NFUA OS".to_string(),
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
    #[cfg(test)]
    pub autologin_started: bool,
}

impl MockBackend {
    pub fn new(primary_user: &str, multi_user: bool, avatar: &str) -> Self {
        let mut users = vec![UserInfo {
            name: primary_user.to_string(),
            display_name: primary_user.to_string(),
            image: avatar.to_string(),
            session: "nfua-rust".to_string(),
            logged_in: true,
        }];
        if multi_user {
            users.push(UserInfo {
                name: "maria".to_string(),
                display_name: "Maria".to_string(),
                image: String::new(),
                session: "nfua-rust".to_string(),
                logged_in: false,
            });
        }
        let sessions = discover_system_sessions();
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
            #[cfg(test)]
            autologin_started: false,
        }
    }

    #[cfg(test)]
    pub fn push_test_event(&mut self, ev: LdmEvent) {
        self.pending_events.push_back(ev);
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
                .unwrap_or_else(|| "nfua-rust".to_string()),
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
        #[cfg(test)]
        {
            self.autologin_started = true;
        }
        Ok(())
    }

    fn cancel_autologin(&mut self) {}

    fn respond_secret(&mut self, secret: &mut SecretBuf) -> Result<(), LdmError> {
        if secret.as_str().as_bytes().contains(&0) {
            secret.wipe();
            return Err(LdmError {
                message: "password must not contain NUL bytes".to_string(),
                auth_refused: false,
            });
        }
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

// ---------------------------------------------------------------------------
// Native Rust Display Manager (`nfua-dm`) Backend over inherited `NFUA_DM_FD`
// ---------------------------------------------------------------------------

/// Maximum client -> server IPC frame payload size (strictly 64 KiB).
pub const NFUA_DM_MAX_CLIENT_FRAME: usize = 64 * 1024;
/// Backwards-compatible alias for the client frame cap (64 KiB).
pub const NFUA_DM_MAX_FRAME: usize = NFUA_DM_MAX_CLIENT_FRAME;
/// Maximum server -> greeter IPC frame payload size (512 KiB for large `ListUsers`).
pub const NFUA_DM_MAX_SERVER_FRAME: usize = 512 * 1024;
/// Default cumulative write deadline for a single greeter -> daemon IPC send.
const NFUA_DM_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Probe whether native `nfua-dm` binary or active `NFUA_DM_FD` channel is available.
pub fn probe_nfua_dm() -> bool {
    if std::env::var_os("NFUA_DM_FD").is_some() {
        return true;
    }
    [
        "/usr/bin/nfua-dm",
        "/usr/sbin/nfua-dm",
        "/usr/libexec/nfua/nfua-dm",
        "/usr/local/bin/nfua-dm",
    ]
    .iter()
    .any(|p| std::path::Path::new(p).is_file())
}

fn zeroize_slice(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe { ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

fn zeroize_vec_cap(buf: &mut Vec<u8>) {
    zeroize_slice(buf.as_mut_slice());
    for slot in buf.spare_capacity_mut() {
        unsafe { ptr::write_volatile(slot.as_mut_ptr(), 0) };
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
    buf.clear();
}

/// Zero-GLib greeter backend communicating directly with `nfua-dm` over an inherited
/// full-duplex Unix `socketpair` (`NFUA_DM_FD`) using 4-byte length-prefixed JSON frames.
pub struct NfuaDmBackend {
    fd: c_int,
    read_buf: Vec<u8>,
    closed: bool,
    stop_flag: Option<&'static AtomicBool>,
    hints: GreeterHints,
    users_list: Vec<UserInfo>,
    login_times_map: HashMap<String, u64>,
    sessions_list: Vec<SessionInfo>,
    can_suspend_flag: bool,
    can_shutdown_flag: bool,
    can_restart_flag: bool,
    in_auth: bool,
    authenticated: bool,
    auth_user: String,
    pending_events: VecDeque<LdmEvent>,
    disconnect_reported: bool,
    /// Greeter-side id of the current authentication attempt, echoed by nfua-dm as `auth_id`.
    auth_seq: u64,
}

impl NfuaDmBackend {
    /// Open backend from inherited `NFUA_DM_FD` environment variable.
    pub fn from_env() -> Result<Self, LdmError> {
        let raw = std::env::var("NFUA_DM_FD").map_err(|_| LdmError {
            message: "missing NFUA_DM_FD environment variable".to_string(),
            auth_refused: false,
        })?;
        let fd: c_int = raw.trim().parse().map_err(|_| LdmError {
            message: format!("invalid NFUA_DM_FD value: {raw:?}"),
            auth_refused: false,
        })?;
        if fd < 3 {
            return Err(LdmError {
                message: format!("refusing reserved NFUA_DM_FD={fd}"),
                auth_refused: false,
            });
        }
        Self::from_fd(fd)
    }

    /// Take ownership of an open Unix stream file descriptor connected to `nfua-dm`.
    pub fn from_fd(fd: c_int) -> Result<Self, LdmError> {
        if fd < 0 {
            return Err(LdmError {
                message: format!("invalid socket fd {fd}"),
                auth_refused: false,
            });
        }
        // Validate descriptor and mark CLOEXEC so child processes never inherit it.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(LdmError {
                message: format!("NFUA_DM_FD={fd} is not an open descriptor"),
                auth_refused: false,
            });
        }
        unsafe {
            let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
        Ok(Self {
            fd,
            read_buf: Vec::with_capacity(4096),
            closed: false,
            stop_flag: None,
            hints: GreeterHints::default(),
            users_list: Vec::new(),
            login_times_map: HashMap::new(),
            sessions_list: Vec::new(),
            can_suspend_flag: false,
            can_shutdown_flag: false,
            can_restart_flag: false,
            in_auth: false,
            authenticated: false,
            auth_user: String::new(),
            pending_events: VecDeque::new(),
            disconnect_reported: false,
            auth_seq: 0,
        })
    }

    /// Mark the IPC link dead and queue exactly one [`LdmEvent::Disconnected`].
    fn mark_closed(&mut self) {
        self.closed = true;
        self.in_auth = false;
        self.authenticated = false;
        if !self.disconnect_reported {
            self.disconnect_reported = true;
            self.pending_events.push_back(LdmEvent::Disconnected);
        }
    }

    /// True when an event carries an `auth_id` from an older authentication attempt.
    fn is_stale_auth_event(&self, val: &serde_json::Value) -> bool {
        val.get("auth_id")
            .and_then(|v| v.as_u64())
            .is_some_and(|id| id != self.auth_seq)
    }

    /// Attach a process-wide stop signal flag so blocked IPC reads/writes exit promptly on SIGTERM.
    pub fn set_stop_flag(&mut self, stop: &'static AtomicBool) {
        self.stop_flag = Some(stop);
    }

    fn is_stopped(&self) -> bool {
        self.stop_flag.is_some_and(|s| s.load(Ordering::SeqCst))
    }

    fn write_all_fd(&mut self, data: &[u8]) -> Result<(), LdmError> {
        self.write_all_fd_with_timeout(data, NFUA_DM_WRITE_TIMEOUT)
    }

    fn write_all_fd_with_timeout(&mut self, mut data: &[u8], timeout: Duration) -> Result<(), LdmError> {
        if self.closed {
            return Err(LdmError {
                message: "nfua-dm IPC socket is closed".to_string(),
                auth_refused: false,
            });
        }
        let deadline = Instant::now() + timeout;
        while !data.is_empty() {
            if self.is_stopped() {
                return Err(LdmError {
                    message: "nfua-dm IPC write aborted by stop signal".to_string(),
                    auth_refused: false,
                });
            }
            let n = unsafe {
                libc::send(
                    self.fd,
                    data.as_ptr().cast::<c_void>(),
                    data.len(),
                    libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
                )
            };
            if n > 0 {
                data = &data[n as usize..];
            } else if n == 0 {
                self.mark_closed();
                return Err(LdmError {
                    message: "nfua-dm IPC closed while writing".to_string(),
                    auth_refused: false,
                });
            } else {
                let err = std::io::Error::last_os_error();
                let raw = err.raw_os_error().unwrap_or(0);
                if raw == libc::EINTR {
                    if Instant::now() >= deadline {
                        return Err(LdmError {
                            message: "nfua-dm IPC write timed out".to_string(),
                            auth_refused: false,
                        });
                    }
                    continue;
                }
                if raw == libc::EAGAIN || raw == libc::EWOULDBLOCK {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(LdmError {
                            message: "nfua-dm IPC write timed out".to_string(),
                            auth_refused: false,
                        });
                    }
                    let rem = deadline.saturating_duration_since(now);
                    let poll_ms = rem.as_millis().clamp(1, 250) as c_int;
                    let mut pfd = libc::pollfd {
                        fd: self.fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let prc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
                    if prc < 0 {
                        let perr = std::io::Error::last_os_error();
                        if perr.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        self.mark_closed();
                        return Err(LdmError {
                            message: format!("nfua-dm IPC write poll failed: {perr}"),
                            auth_refused: false,
                        });
                    }
                    if prc > 0
                        && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                    {
                        self.mark_closed();
                        return Err(LdmError {
                            message: "nfua-dm IPC peer closed or errored while writing".to_string(),
                            auth_refused: false,
                        });
                    }
                    continue;
                }
                self.mark_closed();
                return Err(LdmError {
                    message: format!("nfua-dm IPC write failed: {err}"),
                    auth_refused: false,
                });
            }
        }
        Ok(())
    }

    fn write_frame_bytes(&mut self, payload: &[u8]) -> Result<(), LdmError> {
        if payload.is_empty() || payload.len() > NFUA_DM_MAX_CLIENT_FRAME {
            return Err(LdmError {
                message: format!("invalid IPC frame size {}", payload.len()),
                auth_refused: false,
            });
        }
        let header = (payload.len() as u32).to_be_bytes();
        self.write_all_fd(&header)?;
        self.write_all_fd(payload)
    }

    fn send_json(&mut self, val: &serde_json::Value) -> Result<(), LdmError> {
        let bytes = serde_json::to_vec(val).map_err(|e| LdmError {
            message: format!("IPC serialize failed: {e}"),
            auth_refused: false,
        })?;
        self.write_frame_bytes(&bytes)
    }

    fn try_pop_frame(&mut self) -> Result<Option<serde_json::Value>, LdmError> {
        if self.read_buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([
            self.read_buf[0],
            self.read_buf[1],
            self.read_buf[2],
            self.read_buf[3],
        ]) as usize;
        if len == 0 || len > NFUA_DM_MAX_SERVER_FRAME {
            self.mark_closed();
            zeroize_vec_cap(&mut self.read_buf);
            return Err(LdmError {
                message: format!("nfua-dm sent invalid frame length {len}"),
                auth_refused: false,
            });
        }
        if self.read_buf.len() < 4 + len {
            return Ok(None);
        }
        let parsed = serde_json::from_slice::<serde_json::Value>(&self.read_buf[4..4 + len])
            .map_err(|e| LdmError {
                message: format!("nfua-dm sent invalid JSON: {e}"),
                auth_refused: false,
            });
        zeroize_slice(&mut self.read_buf[..4 + len]);
        self.read_buf.drain(..4 + len);
        parsed.map(Some)
    }

    fn handle_event_value(&mut self, val: &serde_json::Value) -> bool {
        if val.get("type").and_then(|v| v.as_str()) != Some("event") {
            return false;
        }
        let kind = val.get("event").and_then(|v| v.as_str()).unwrap_or("");
        if matches!(kind, "prompt" | "message" | "auth_complete") && self.is_stale_auth_event(val) {
            // Late frame from a cancelled attempt: consume it so it can't touch the new one.
            return true;
        }
        match kind {
            "prompt" => {
                let text = val
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let secret = val
                    .get("secret")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                self.pending_events.push_back(LdmEvent::Prompt { text, secret });
            }
            "message" => {
                let text = val
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let is_error = val
                    .get("is_error")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                self.pending_events
                    .push_back(LdmEvent::Message { text, is_error });
            }
            "auth_complete" => {
                self.in_auth = false;
                self.authenticated = val
                    .get("authenticated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Some(u) = val.get("user").and_then(|v| v.as_str()) {
                    if !u.is_empty() {
                        self.auth_user = u.to_string();
                    }
                }
                self.pending_events.push_back(LdmEvent::AuthComplete);
            }
            "autologin_expired" => {
                self.pending_events.push_back(LdmEvent::AutologinExpired);
            }
            "idle" => {
                self.pending_events.push_back(LdmEvent::Idle);
            }
            "reset" => {
                self.in_auth = false;
                self.authenticated = false;
                self.pending_events.push_back(LdmEvent::Reset);
            }
            _ => {}
        }
        true
    }

    /// Non-blockingly drain any buffered frames from `nfua-dm` into `pending_events`.
    fn drain_nonblocking(&mut self) -> Result<(), LdmError> {
        if self.closed {
            return Ok(());
        }
        let mut tmp = [0u8; 4096];
        loop {
            let n = unsafe {
                libc::recv(
                    self.fd,
                    tmp.as_mut_ptr().cast::<c_void>(),
                    tmp.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n > 0 {
                self.read_buf.extend_from_slice(&tmp[..n as usize]);
                zeroize_slice(&mut tmp[..n as usize]);
                if self.read_buf.len() > NFUA_DM_MAX_SERVER_FRAME * 2 {
                    self.mark_closed();
                    zeroize_vec_cap(&mut self.read_buf);
                    return Err(LdmError {
                        message: "nfua-dm IPC read buffer overflow".to_string(),
                        auth_refused: false,
                    });
                }
            } else if n == 0 {
                self.mark_closed();
                break;
            } else {
                let raw = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if raw == libc::EINTR {
                    continue;
                }
                if raw == libc::EAGAIN || raw == libc::EWOULDBLOCK {
                    break;
                }
                self.mark_closed();
                return Err(LdmError {
                    message: format!("nfua-dm IPC read failed: errno {raw}"),
                    auth_refused: false,
                });
            }
        }
        while let Some(frame) = self.try_pop_frame()? {
            let _ = self.handle_event_value(&frame);
        }
        Ok(())
    }

    fn read_next_frame_blocking(&mut self, timeout_ms: i32) -> Result<serde_json::Value, LdmError> {
        if let Some(frame) = self.try_pop_frame()? {
            return Ok(frame);
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1) as u64);
        let mut tmp = [0u8; 4096];
        loop {
            if self.closed {
                return Err(LdmError {
                    message: "nfua-dm disconnected".to_string(),
                    auth_refused: false,
                });
            }
            if self.is_stopped() {
                return Err(LdmError {
                    message: "nfua-dm IPC read aborted by stop signal".to_string(),
                    auth_refused: false,
                });
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(LdmError {
                    message: "nfua-dm IPC reply timed out".to_string(),
                    auth_refused: false,
                });
            }
            let rem = deadline.saturating_duration_since(now);
            let poll_ms = rem.as_millis().clamp(1, 250) as c_int;
            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
            if rc < 0 {
                let raw = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if raw == libc::EINTR {
                    continue;
                }
                return Err(LdmError {
                    message: format!("nfua-dm IPC poll failed: errno {raw}"),
                    auth_refused: false,
                });
            }
            if rc == 0 {
                continue;
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                self.mark_closed();
                return Err(LdmError {
                    message: "nfua-dm IPC socket error".to_string(),
                    auth_refused: false,
                });
            }
            let n = unsafe {
                libc::recv(
                    self.fd,
                    tmp.as_mut_ptr().cast::<c_void>(),
                    tmp.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n > 0 {
                self.read_buf.extend_from_slice(&tmp[..n as usize]);
                zeroize_slice(&mut tmp[..n as usize]);
                if self.read_buf.len() > NFUA_DM_MAX_SERVER_FRAME * 2 {
                    self.mark_closed();
                    zeroize_vec_cap(&mut self.read_buf);
                    return Err(LdmError {
                        message: "nfua-dm IPC read buffer overflow".to_string(),
                        auth_refused: false,
                    });
                }
                if let Some(frame) = self.try_pop_frame()? {
                    return Ok(frame);
                }
            } else if n == 0 {
                self.mark_closed();
                return Err(LdmError {
                    message: "nfua-dm closed IPC connection".to_string(),
                    auth_refused: false,
                });
            } else {
                let raw = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if raw == libc::EINTR || raw == libc::EAGAIN || raw == libc::EWOULDBLOCK {
                    continue;
                }
                self.mark_closed();
                return Err(LdmError {
                    message: format!("nfua-dm IPC recv failed: errno {raw}"),
                    auth_refused: false,
                });
            }
        }
    }

    fn read_rpc_reply(&mut self) -> Result<serde_json::Value, LdmError> {
        loop {
            let frame = self.read_next_frame_blocking(10_000)?;
            if self.handle_event_value(&frame) {
                continue;
            }
            if frame.get("type").and_then(|v| v.as_str()) == Some("error") {
                let message = frame
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("nfua-dm refused the request")
                    .to_string();
                let auth_refused = frame
                    .get("auth_refused")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                return Err(LdmError {
                    message,
                    auth_refused,
                });
            }
            return Ok(frame);
        }
    }

    fn rpc(&mut self, req: &serde_json::Value) -> Result<serde_json::Value, LdmError> {
        self.send_json(req)?;
        self.read_rpc_reply()
    }
}

impl Drop for NfuaDmBackend {
    fn drop(&mut self) {
        zeroize_vec_cap(&mut self.read_buf);
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

impl GreeterBackend for NfuaDmBackend {
    fn connect(&mut self, resettable: bool) -> Result<GreeterHints, LdmError> {
        let hints_val = self.rpc(&serde_json::json!({
            "type": "connect",
            "resettable": resettable,
        }))?;
        self.hints = GreeterHints {
            default_session: hints_val
                .get("default_session")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            hide_users: hints_val
                .get("hide_users")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            show_manual_login: hints_val
                .get("show_manual_login")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            lock_hint: hints_val
                .get("lock_hint")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            select_user: hints_val
                .get("select_user")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            autologin_user: hints_val
                .get("autologin_user")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            autologin_timeout: hints_val
                .get("autologin_timeout")
                .and_then(|v| v.as_i64())
                .unwrap_or(0) as i32,
        };

        let users_val = self.rpc(&serde_json::json!({ "type": "list_users" }))?;
        self.users_list.clear();
        self.login_times_map.clear();
        if let Some(arr) = users_val.get("users").and_then(|v| v.as_array()) {
            for item in arr {
                let name = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    continue;
                }
                let disp = item
                    .get("display_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let display_name = if disp.is_empty() {
                    name.clone()
                } else {
                    disp.to_string()
                };
                let image = item
                    .get("image")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let session = item
                    .get("session")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let logged_in = item
                    .get("logged_in")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Some(lt) = item.get("login_time").and_then(|v| v.as_u64()) {
                    if lt > 0 {
                        self.login_times_map.insert(name.clone(), lt);
                    }
                }
                self.users_list.push(UserInfo {
                    name,
                    display_name,
                    image,
                    session,
                    logged_in,
                });
            }
        }

        let sessions_val = self.rpc(&serde_json::json!({ "type": "list_sessions" }))?;
        self.sessions_list.clear();
        if let Some(arr) = sessions_val.get("sessions").and_then(|v| v.as_array()) {
            for item in arr {
                let key = item
                    .get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if key.is_empty() {
                    continue;
                }
                let name_raw = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let name = if name_raw.is_empty() {
                    key.clone()
                } else {
                    name_raw.to_string()
                };
                self.sessions_list.push(SessionInfo { key, name });
            }
        }
        if self.sessions_list.is_empty() {
            self.sessions_list = discover_system_sessions();
        }

        let power_val = self.rpc(&serde_json::json!({ "type": "can_power" }))?;
        self.can_suspend_flag = power_val
            .get("suspend")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        self.can_shutdown_flag = power_val
            .get("shutdown")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        self.can_restart_flag = power_val
            .get("restart")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        Ok(self.hints.clone())
    }

    fn hints(&self) -> GreeterHints {
        self.hints.clone()
    }

    fn users(&self) -> Vec<UserInfo> {
        self.users_list.clone()
    }

    fn sessions(&self) -> Vec<SessionInfo> {
        self.sessions_list.clone()
    }

    fn login_times(&self, names: &[String]) -> HashMap<String, u64> {
        let mut out = HashMap::new();
        for n in names {
            if let Some(&t) = self.login_times_map.get(n) {
                out.insert(n.clone(), t);
            }
        }
        out
    }

    fn can_power(&self, action: PowerAction) -> bool {
        match action {
            PowerAction::Suspend => self.can_suspend_flag,
            PowerAction::Shutdown => self.can_shutdown_flag,
            PowerAction::Restart => self.can_restart_flag,
        }
    }

    fn do_power(&mut self, action: PowerAction) -> Result<(), LdmError> {
        let act = match action {
            PowerAction::Suspend => "suspend",
            PowerAction::Shutdown => "shutdown",
            PowerAction::Restart => "restart",
        };
        let _ = self.rpc(&serde_json::json!({
            "type": "power",
            "action": act,
        }))?;
        Ok(())
    }

    fn authenticate(&mut self, user: Option<&str>) -> Result<(), LdmError> {
        self.in_auth = true;
        self.authenticated = false;
        self.auth_user = user.unwrap_or("").to_string();
        self.auth_seq = self.auth_seq.wrapping_add(1);
        let res = self.rpc(&serde_json::json!({
            "type": "authenticate",
            "user": user,
            "auth_id": self.auth_seq,
        }));
        if res.is_err() {
            self.in_auth = false;
        }
        res.map(|_| ())
    }

    fn authenticate_autologin(&mut self) -> Result<(), LdmError> {
        self.in_auth = true;
        self.authenticated = false;
        self.auth_user = self.hints.autologin_user.clone();
        self.auth_seq = self.auth_seq.wrapping_add(1);
        let res = self.rpc(&serde_json::json!({
            "type": "authenticate_autologin",
            "auth_id": self.auth_seq,
        }));
        if res.is_err() {
            self.in_auth = false;
        }
        res.map(|_| ())
    }

    fn cancel_autologin(&mut self) {
        let _ = self.rpc(&serde_json::json!({ "type": "cancel_autologin" }));
    }

    fn respond_secret(&mut self, secret: &mut SecretBuf) -> Result<(), LdmError> {
        // Strictly reject embedded NUL bytes and wipe secret immediately.
        if secret.as_str().as_bytes().contains(&0) {
            secret.wipe();
            return Err(LdmError {
                message: "password must not contain NUL bytes".to_string(),
                auth_refused: false,
            });
        }
        // Pre-allocate worst-case JSON-escaped capacity (frame text + `len * 6`) so `serde_json`
        // NEVER reallocates and leaves plaintext bytes in an unwiped heap allocation.
        let mut payload = Vec::with_capacity(128 + secret.as_str().len().saturating_mul(6));
        payload.extend_from_slice(br#"{"type":"respond","response":"#);
        let ser_res = serde_json::to_writer(&mut payload, secret.as_str());
        // Bind the reply to the attempt it answers; nfua-dm refuses a reply for another one.
        payload.extend_from_slice(format!(r#","secret":true,"auth_id":{}}}"#, self.auth_seq).as_bytes());
        secret.wipe();
        if let Err(e) = ser_res {
            zeroize_vec_cap(&mut payload);
            return Err(LdmError {
                message: format!("IPC secret serialize failed: {e}"),
                auth_refused: false,
            });
        }
        let send_res = self.write_frame_bytes(&payload);
        zeroize_vec_cap(&mut payload);
        send_res?;
        let _ = self.read_rpc_reply()?;
        Ok(())
    }

    fn respond_text(&mut self, text: &str) -> Result<(), LdmError> {
        let _ = self.rpc(&serde_json::json!({
            "type": "respond",
            "response": text,
            "secret": false,
            "auth_id": self.auth_seq,
        }))?;
        Ok(())
    }

    fn cancel_authentication(&mut self) -> Result<(), LdmError> {
        if !self.in_auth && !self.authenticated {
            return Ok(());
        }
        // Any frame still in flight for the cancelled attempt is now stale.
        self.auth_seq = self.auth_seq.wrapping_add(1);
        let _ = self.rpc(&serde_json::json!({ "type": "cancel_auth" }))?;
        self.in_auth = false;
        self.authenticated = false;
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

    fn start_session(&mut self, session: Option<&str>) -> Result<(), LdmError> {
        let _ = self.rpc(&serde_json::json!({
            "type": "start_session",
            "session": session,
        }))?;
        Ok(())
    }

    fn pump_events(&mut self) -> Vec<LdmEvent> {
        let _ = self.drain_nonblocking();
        self.pending_events.drain(..).collect()
    }

    fn has_pending(&self) -> bool {
        !self.pending_events.is_empty()
    }

    fn disconnected(&self) -> bool {
        self.closed
    }

    fn poll_prepare(&mut self) -> Option<(Vec<libc::pollfd>, i32)> {
        if self.closed || self.fd < 0 {
            // A dead link never becomes readable again: wake at once so the caller exits.
            return Some((Vec::new(), 0));
        }
        let timeout = if self.has_pending() { 0 } else { -1 };
        Some((
            vec![libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            }],
            timeout,
        ))
    }

    fn poll_finish(&mut self, fds: &mut [libc::pollfd]) {
        if let Some(pfd) = fds.first() {
            let hangup = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
            if (pfd.revents & (libc::POLLIN | hangup)) != 0 {
                let _ = self.drain_nonblocking();
            }
            // A hung-up socket stays "ready" forever: never let it turn into a busy loop.
            if (pfd.revents & hangup) != 0 && !self.closed {
                self.mark_closed();
            }
        }
    }
}
