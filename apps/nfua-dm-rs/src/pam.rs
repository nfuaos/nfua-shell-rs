//! Pure-Rust Linux-PAM (`libpam.so.0`) dynamic FFI wrapper + safe conversation bridge.
//!
//! Zero C header build dependencies: loads `libpam.so.0` via `dlopen(3)` and resolves all
//! lifecycle symbols (`pam_start`, `pam_set_item`, `pam_get_item`, `pam_authenticate`,
//! `pam_acct_mgmt`, `pam_chauthtok`, `pam_setcred`, `pam_open_session`, `pam_close_session`,
//! `pam_getenvlist`, `pam_putenv`, `pam_strerror`, `pam_end`).
//!
//! The live PAM transaction only ever runs inside the `nfua-dm --session-worker` subprocess
//! (see [`crate::worker`]); the long-lived daemon never holds a `pam_handle_t`.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::xauth::{zeroize_bytes, zeroize_vec_cap};

// Linux-PAM return codes
pub const PAM_SUCCESS: c_int = 0;
pub const PAM_SYSTEM_ERR: c_int = 4;
pub const PAM_AUTH_ERR: c_int = 7;
pub const PAM_CRED_INSUFFICIENT: c_int = 8;
pub const PAM_USER_UNKNOWN: c_int = 10;
pub const PAM_MAXTRIES: c_int = 11;
pub const PAM_NEW_AUTHTOK_REQD: c_int = 12;
pub const PAM_CONV_ERR: c_int = 19;
pub const PAM_ABORT: c_int = 26;

// Linux-PAM message styles
pub const PAM_PROMPT_ECHO_OFF: c_int = 1;
pub const PAM_PROMPT_ECHO_ON: c_int = 2;
pub const PAM_ERROR_MSG: c_int = 3;
pub const PAM_TEXT_INFO: c_int = 4;

// Linux-PAM item types
pub const PAM_USER: c_int = 2;
pub const PAM_TTY: c_int = 3;
pub const PAM_XDISPLAY: c_int = 11;

// Linux-PAM credential flags
pub const PAM_ESTABLISH_CRED: c_int = 0x0002;
pub const PAM_DELETE_CRED: c_int = 0x0004;
// Linux-PAM chauthtok flags
pub const PAM_CHANGE_EXPIRED_AUTHTOK: c_int = 0x0020;

/// Zeroizing string container for PAM prompt responses (never logged).
pub struct SecretString(Vec<u8>);

impl SecretString {
    pub fn new(s: String) -> Self {
        Self(s.into_bytes())
    }

    pub fn from_bytes(b: Vec<u8>) -> Self {
        Self(b)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("")
    }

    pub fn wipe(&mut self) {
        zeroize_vec_cap(&mut self.0);
    }
}

/// Which PAM call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PamPhase {
    Start,
    Authenticate,
    AccountMgmt,
    ChangeExpiredAuthtok,
    UserValidation,
    SetCred,
    OpenSession,
}

/// A failed PAM step: the numeric Linux-PAM result, where it happened, and the
/// (possibly localized) `pam_strerror` text for logs and non-credential errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PamFailure {
    pub code: c_int,
    pub phase: PamPhase,
    pub message: String,
}

impl PamFailure {
    pub fn new(code: c_int, phase: PamPhase, message: impl Into<String>) -> Self {
        Self {
            code,
            phase,
            message: message.into(),
        }
    }

    /// Wrong credentials (the greeter shows its own localized text): decided from the numeric
    /// result of `pam_authenticate`, never from the wording of the error.
    pub fn is_credential_failure(&self) -> bool {
        self.phase == PamPhase::Authenticate
            && matches!(
                self.code,
                PAM_AUTH_ERR | PAM_CRED_INSUFFICIENT | PAM_USER_UNKNOWN | PAM_MAXTRIES
            )
    }
}

impl std::fmt::Display for PamFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} failed (PAM code {}): {}", self.phase, self.code, self.message)
    }
}

/// Validate a canonical username returned by `pam_get_item(PAM_USER)`.
///
/// Rejects empty names, names > 256 bytes, `.` / `..`, leading `-`, control characters,
/// whitespace, path separators (`/`), and passwd delimiters (`:`).
pub fn validate_pam_username(name: &str) -> Result<&str, String> {
    if name.is_empty() || name.len() > 256 {
        return Err("canonical PAM_USER is empty or too long".to_string());
    }
    if name == "." || name == ".." || name.starts_with('-') {
        return Err(format!("invalid canonical PAM_USER: {name:?}"));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'@' | b'$'))
    {
        return Err(format!("canonical PAM_USER contains disallowed characters: {name:?}"));
    }
    Ok(name)
}

/// Validate canonical `PAM_USER` after `pam_acct_mgmt`, rejecting empty/invalid usernames and
/// unexpected autologin user remaps when `expected_autologin_user` is `Some`.
pub fn validate_canonical_pam_user(
    canonical: Option<&str>,
    expected_autologin_user: Option<&str>,
) -> Result<String, String> {
    let raw = canonical.ok_or_else(|| "pam_get_item(PAM_USER) returned no user".to_string())?;
    let valid = validate_pam_username(raw)?;
    if let Some(expected) = expected_autologin_user {
        if valid != expected {
            return Err(format!(
                "unexpected PAM autologin user remap from {expected:?} to {valid:?}"
            ));
        }
    }
    Ok(valid.to_string())
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString([REDACTED])")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.wipe();
    }
}

/// Deserialize straight into the zeroizing buffer, without an intermediate `String`.
impl<'de> serde::Deserialize<'de> for SecretString {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = SecretString;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<SecretString, E> {
                Ok(SecretString(v.as_bytes().to_vec()))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<SecretString, E> {
                Ok(SecretString(v.into_bytes()))
            }
        }
        d.deserialize_str(V)
    }
}

#[repr(C)]
pub struct PamMessage {
    pub msg_style: c_int,
    pub msg: *const c_char,
}

#[repr(C)]
pub struct PamResponse {
    pub resp: *mut c_char,
    pub resp_retcode: c_int,
}

pub type PamConvFn = unsafe extern "C" fn(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut c_void,
) -> c_int;

#[repr(C)]
pub struct PamConv {
    pub conv: Option<PamConvFn>,
    pub appdata_ptr: *mut c_void,
}

type PamHandle = c_void;

type FnPamStart = unsafe extern "C" fn(
    service_name: *const c_char,
    user: *const c_char,
    pam_conversation: *const PamConv,
    pamh: *mut *mut PamHandle,
) -> c_int;
type FnPamEnd = unsafe extern "C" fn(pamh: *mut PamHandle, pam_status: c_int) -> c_int;
type FnPamSetItem =
    unsafe extern "C" fn(pamh: *mut PamHandle, item_type: c_int, item: *const c_void) -> c_int;
type FnPamGetItem =
    unsafe extern "C" fn(pamh: *const PamHandle, item_type: c_int, item: *mut *const c_void) -> c_int;
type FnPamSimple = unsafe extern "C" fn(pamh: *mut PamHandle, flags: c_int) -> c_int;
type FnPamGetenvlist = unsafe extern "C" fn(pamh: *mut PamHandle) -> *mut *mut c_char;
type FnPamPutenv = unsafe extern "C" fn(pamh: *mut PamHandle, name_value: *const c_char) -> c_int;
type FnPamStrerror = unsafe extern "C" fn(pamh: *mut PamHandle, errnum: c_int) -> *const c_char;

const REQUIRED_SYMBOLS: &[&str] = &[
    "pam_start",
    "pam_end",
    "pam_set_item",
    "pam_get_item",
    "pam_authenticate",
    "pam_acct_mgmt",
    "pam_chauthtok",
    "pam_setcred",
    "pam_open_session",
    "pam_close_session",
    "pam_getenvlist",
    "pam_putenv",
    "pam_strerror",
];

/// Dynamically loaded `libpam.so.0` function table.
pub struct PamLib {
    lib: *mut c_void,
    pam_start: FnPamStart,
    pam_end: FnPamEnd,
    pam_set_item: FnPamSetItem,
    pam_get_item: FnPamGetItem,
    pam_authenticate: FnPamSimple,
    pam_acct_mgmt: FnPamSimple,
    pam_chauthtok: FnPamSimple,
    pam_setcred: FnPamSimple,
    pam_open_session: FnPamSimple,
    pam_close_session: FnPamSimple,
    pam_getenvlist: FnPamGetenvlist,
    pam_putenv: FnPamPutenv,
    pam_strerror: FnPamStrerror,
}

// SAFETY: `PamLib` holds immutable function pointers into process-global `libpam.so.0`
// loaded with `RTLD_NODELETE`.
unsafe impl Send for PamLib {}
unsafe impl Sync for PamLib {}

impl PamLib {
    /// Load `libpam.so.0` via `dlopen` and resolve all required symbols.
    pub fn open() -> Result<Self, String> {
        unsafe {
            let soname = CString::new("libpam.so.0").unwrap();
            let lib = libc::dlopen(
                soname.as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
            );
            if lib.is_null() {
                return Err("failed to dlopen libpam.so.0".to_string());
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let cs = CString::new($name).unwrap();
                    let p = libc::dlsym(lib, cs.as_ptr());
                    if p.is_null() {
                        return Err(format!("libpam.so.0 missing symbol {}", $name));
                    }
                    std::mem::transmute::<*mut c_void, $ty>(p)
                }};
            }
            Ok(Self {
                lib,
                pam_start: sym!("pam_start", FnPamStart),
                pam_end: sym!("pam_end", FnPamEnd),
                pam_set_item: sym!("pam_set_item", FnPamSetItem),
                pam_get_item: sym!("pam_get_item", FnPamGetItem),
                pam_authenticate: sym!("pam_authenticate", FnPamSimple),
                pam_acct_mgmt: sym!("pam_acct_mgmt", FnPamSimple),
                pam_chauthtok: sym!("pam_chauthtok", FnPamSimple),
                pam_setcred: sym!("pam_setcred", FnPamSimple),
                pam_open_session: sym!("pam_open_session", FnPamSimple),
                pam_close_session: sym!("pam_close_session", FnPamSimple),
                pam_getenvlist: sym!("pam_getenvlist", FnPamGetenvlist),
                pam_putenv: sym!("pam_putenv", FnPamPutenv),
                pam_strerror: sym!("pam_strerror", FnPamStrerror),
            })
        }
    }

    fn strerror(&self, pamh: *mut PamHandle, rc: c_int) -> String {
        unsafe {
            let p = (self.pam_strerror)(pamh, rc);
            if p.is_null() {
                format!("PAM error {rc}")
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }
}

impl Drop for PamLib {
    fn drop(&mut self) {
        // Loaded with RTLD_NODELETE; keep handle resident for PAM module stability.
        let _ = self.lib;
    }
}

/// Probe `libpam.so.0` and verify every required PAM FFI symbol resolves.
pub fn probe_libpam() -> Result<Vec<&'static str>, String> {
    let _lib = PamLib::open()?;
    Ok(REQUIRED_SYMBOLS.to_vec())
}

/// Messages emitted by an active authentication transaction to the IPC loop.
#[derive(Debug)]
pub enum ConvEvent {
    Prompt { text: String, secret: bool },
    Message { text: String, is_error: bool },
    AuthComplete {
        authenticated: bool,
        username: String,
        error: Option<String>,
        session: Option<Box<dyn AuthSessionHandle>>,
    },
}

/// Replies sent from the IPC loop back to the waiting PAM conversation.
#[derive(Debug)]
pub enum ConvReply {
    Response(SecretString),
    Cancel,
}

/// Wakeup notifier callback invoked whenever an in-process authenticator emits a `ConvEvent`.
pub type WakeFn = Box<dyn Fn() + Send + Sync>;

/// One side of a PAM conversation (the session worker relays it over its socket).
pub trait Conversation {
    /// Ask the user. `None` aborts the conversation (`PAM_CONV_ERR`): cancel or disconnect.
    fn prompt(&mut self, text: &str, secret: bool) -> Option<SecretString>;
    /// Informational (`PAM_TEXT_INFO`) or error (`PAM_ERROR_MSG`) text for the user.
    fn message(&mut self, text: &str, is_error: bool);
}

struct ConvHolder {
    conv: Box<dyn Conversation>,
    interactive: bool,
}

unsafe extern "C" fn pam_conv_callback(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut c_void,
) -> c_int {
    if num_msg <= 0 || msg.is_null() || resp.is_null() || appdata_ptr.is_null() {
        return PAM_CONV_ERR;
    }
    let count = num_msg as usize;
    let holder = &mut *(appdata_ptr as *mut ConvHolder);

    let alloc = libc::calloc(count, std::mem::size_of::<PamResponse>()) as *mut PamResponse;
    if alloc.is_null() {
        return PAM_CONV_ERR;
    }

    let cleanup = |allocated: usize| {
        for j in 0..allocated {
            let p = (*alloc.add(j)).resp;
            if !p.is_null() {
                let len = libc::strlen(p);
                let slice = std::slice::from_raw_parts_mut(p.cast::<u8>(), len);
                zeroize_bytes(slice);
                libc::free(p.cast::<c_void>());
            }
        }
        libc::free(alloc.cast::<c_void>());
        *resp = ptr::null_mut();
    };

    for i in 0..count {
        let m = *msg.add(i);
        if m.is_null() {
            cleanup(i);
            return PAM_CONV_ERR;
        }
        let text = if (*m).msg.is_null() {
            String::new()
        } else {
            CStr::from_ptr((*m).msg).to_string_lossy().into_owned()
        };
        match (*m).msg_style {
            PAM_PROMPT_ECHO_OFF | PAM_PROMPT_ECHO_ON => {
                if !holder.interactive {
                    cleanup(i);
                    return PAM_CONV_ERR;
                }
                let secret = (*m).msg_style == PAM_PROMPT_ECHO_OFF;
                let Some(mut sec) = holder.conv.prompt(&text, secret) else {
                    cleanup(i);
                    return PAM_CONV_ERR;
                };
                let bytes = sec.as_bytes();
                // Strictly reject embedded NUL bytes instead of silently truncating.
                if bytes.contains(&0) {
                    sec.wipe();
                    cleanup(i);
                    return PAM_CONV_ERR;
                }
                let clean_len = bytes.len();
                let c_buf = libc::malloc(clean_len + 1) as *mut u8;
                if c_buf.is_null() {
                    sec.wipe();
                    cleanup(i);
                    return PAM_CONV_ERR;
                }
                if clean_len > 0 {
                    ptr::copy_nonoverlapping(bytes.as_ptr(), c_buf, clean_len);
                }
                *c_buf.add(clean_len) = 0;
                sec.wipe();
                (*alloc.add(i)).resp = c_buf.cast::<c_char>();
                (*alloc.add(i)).resp_retcode = 0;
            }
            PAM_ERROR_MSG => holder.conv.message(&text, true),
            PAM_TEXT_INFO => holder.conv.message(&text, false),
            _ => {
                cleanup(i);
                return PAM_CONV_ERR;
            }
        }
    }

    *resp = alloc;
    PAM_SUCCESS
}

/// An authenticated identity handed from the IPC loop to the daemon's session runner.
pub trait AuthSessionHandle: Send + std::fmt::Debug {
    fn username(&self) -> &str;
    /// The session worker process that owns this identity's PAM transaction (`None` for mocks).
    fn into_worker(self: Box<Self>) -> Option<crate::worker::WorkerHandle> {
        None
    }
}

/// Live Linux-PAM transaction. Only constructed inside the `--session-worker` process.
pub struct PamSession {
    lib: PamLib,
    pamh: *mut PamHandle,
    _conv: Box<ConvHolder>,
    interactive: bool,
    username: String,
    cred_established: bool,
    session_open: bool,
    last_rc: c_int,
}

impl std::fmt::Debug for PamSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PamSession")
            .field("username", &self.username)
            .field("cred_established", &self.cred_established)
            .field("session_open", &self.session_open)
            .finish()
    }
}

impl PamSession {
    /// `pam_start` for `service` with an optional initial user.
    pub fn start(
        service: &str,
        user: Option<&str>,
        conv: Box<dyn Conversation>,
        interactive: bool,
    ) -> Result<Self, String> {
        let lib = PamLib::open()?;
        let mut holder = Box::new(ConvHolder { conv, interactive });
        let pam_conv = PamConv {
            conv: Some(pam_conv_callback),
            appdata_ptr: (&mut *holder as *mut ConvHolder).cast::<c_void>(),
        };
        let c_svc = CString::new(service).map_err(|e| format!("invalid PAM service: {e}"))?;
        let c_user = match user {
            Some(u) if !u.is_empty() => {
                Some(CString::new(u).map_err(|e| format!("invalid username: {e}"))?)
            }
            _ => None,
        };
        let mut pamh: *mut PamHandle = ptr::null_mut();
        // Linux-PAM copies the `pam_conv` struct, so the stack value may go out of scope; the
        // boxed `ConvHolder` it points at lives as long as the handle.
        let rc = unsafe {
            (lib.pam_start)(
                c_svc.as_ptr(),
                c_user.as_ref().map_or(ptr::null(), |c| c.as_ptr()),
                &pam_conv,
                &mut pamh,
            )
        };
        if rc != PAM_SUCCESS || pamh.is_null() {
            if !pamh.is_null() {
                unsafe {
                    let _ = (lib.pam_end)(pamh, rc);
                }
            }
            return Err(format!("pam_start({service}) failed: code {rc}"));
        }
        Ok(Self {
            lib,
            pamh,
            _conv: holder,
            interactive,
            username: user.unwrap_or("").to_string(),
            cred_established: false,
            session_open: false,
            last_rc: PAM_SUCCESS,
        })
    }

    fn set_str_item(&mut self, item_type: c_int, val: &str) -> Result<(), String> {
        let cs = CString::new(val).map_err(|e| format!("invalid PAM item: {e}"))?;
        let rc = unsafe { (self.lib.pam_set_item)(self.pamh, item_type, cs.as_ptr().cast()) };
        self.last_rc = rc;
        if rc != PAM_SUCCESS {
            return Err(self.lib.strerror(self.pamh, rc));
        }
        Ok(())
    }

    /// `PAM_TTY`. For X11 sessions this is the display string (`":0"`), matching LightDM, so
    /// `pam_systemd` registers the same `TTY`/`Display` pair. Login accounting (wtmp/btmp) is
    /// written by the session worker itself, as LightDM does.
    pub fn set_tty(&mut self, tty: &str) {
        if !tty.is_empty() {
            let _ = self.set_str_item(PAM_TTY, tty);
        }
    }

    pub fn set_xdisplay(&mut self, display: &str) {
        if !display.is_empty() {
            let _ = self.set_str_item(PAM_XDISPLAY, display);
        }
    }

    fn get_canonical_user(&self) -> Result<String, String> {
        let mut ptr_u: *const c_void = ptr::null();
        let rc = unsafe { (self.lib.pam_get_item)(self.pamh, PAM_USER, &mut ptr_u) };
        if rc != PAM_SUCCESS || ptr_u.is_null() {
            return Err(format!(
                "pam_get_item(PAM_USER) failed: {}",
                self.lib.strerror(self.pamh, rc)
            ));
        }
        let raw = unsafe { CStr::from_ptr(ptr_u.cast::<c_char>()) }
            .to_str()
            .map_err(|_| "canonical PAM_USER is not valid UTF-8".to_string())?;
        Ok(raw.to_string())
    }

    /// `pam_authenticate` + `pam_acct_mgmt` (+ `pam_chauthtok(PAM_CHANGE_EXPIRED_AUTHTOK)` when
    /// the account requires a new password and the conversation is interactive), then
    /// validate the canonical `PAM_USER`. Autologin (`interactive == false`) additionally
    /// rejects any remap away from the requested user.
    pub fn authenticate(&mut self) -> Result<(), PamFailure> {
        let fail = |s: &Self, rc: c_int, phase| PamFailure::new(rc, phase, s.lib.strerror(s.pamh, rc));
        let rc = unsafe { (self.lib.pam_authenticate)(self.pamh, 0) };
        self.last_rc = rc;
        if rc != PAM_SUCCESS {
            return Err(fail(self, rc, PamPhase::Authenticate));
        }

        let rc = unsafe { (self.lib.pam_acct_mgmt)(self.pamh, 0) };
        self.last_rc = rc;
        if rc == PAM_NEW_AUTHTOK_REQD {
            if !self.interactive {
                return Err(fail(self, rc, PamPhase::AccountMgmt));
            }
            // The change goes through the service's `password` stack (`common-password`),
            // which carries `pam_gnome_keyring`, so the login keyring follows the new password.
            let rc2 = unsafe { (self.lib.pam_chauthtok)(self.pamh, PAM_CHANGE_EXPIRED_AUTHTOK) };
            self.last_rc = rc2;
            if rc2 != PAM_SUCCESS {
                return Err(fail(self, rc2, PamPhase::ChangeExpiredAuthtok));
            }
        } else if rc != PAM_SUCCESS {
            return Err(fail(self, rc, PamPhase::AccountMgmt));
        }

        let user_err = |m: String| PamFailure::new(PAM_SYSTEM_ERR, PamPhase::UserValidation, m);
        let canonical_raw = self.get_canonical_user().map_err(user_err)?;
        let requested = self.username.clone();
        let expected_autologin = if self.interactive {
            None
        } else {
            Some(requested.as_str())
        };
        self.username = validate_canonical_pam_user(Some(canonical_raw.as_str()), expected_autologin)
            .map_err(user_err)?;
        Ok(())
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn put_env(&mut self, key: &str, val: &str) -> Result<(), String> {
        let kv = CString::new(format!("{key}={val}")).map_err(|e| format!("pam_putenv: {e}"))?;
        let rc = unsafe { (self.lib.pam_putenv)(self.pamh, kv.as_ptr()) };
        self.last_rc = rc;
        if rc != PAM_SUCCESS {
            return Err(self.lib.strerror(self.pamh, rc));
        }
        Ok(())
    }

    /// `pam_setcred(ESTABLISH)` then `pam_open_session` (LightDM order).
    ///
    /// Each step is recorded as attempted BEFORE it runs: when a stack fails part-way, the
    /// modules that already succeeded hold resources, so [`PamSession::close_session`] runs the
    /// compensating `pam_close_session` / `pam_setcred(DELETE)` for a partial open as well.
    pub fn open_session(&mut self) -> Result<(), PamFailure> {
        if !self.cred_established {
            self.cred_established = true;
            let rc = unsafe { (self.lib.pam_setcred)(self.pamh, PAM_ESTABLISH_CRED) };
            self.last_rc = rc;
            if rc != PAM_SUCCESS {
                return Err(PamFailure::new(
                    rc,
                    PamPhase::SetCred,
                    format!("pam_setcred(ESTABLISH): {}", self.lib.strerror(self.pamh, rc)),
                ));
            }
        }
        if !self.session_open {
            self.session_open = true;
            let rc = unsafe { (self.lib.pam_open_session)(self.pamh, 0) };
            self.last_rc = rc;
            if rc != PAM_SUCCESS {
                return Err(PamFailure::new(
                    rc,
                    PamPhase::OpenSession,
                    format!("pam_open_session: {}", self.lib.strerror(self.pamh, rc)),
                ));
            }
        }
        Ok(())
    }

    pub fn env_list(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let list = unsafe { (self.lib.pam_getenvlist)(self.pamh) };
        if list.is_null() {
            return out;
        }
        unsafe {
            let mut cur = list;
            while !(*cur).is_null() {
                let s = CStr::from_ptr(*cur).to_string_lossy().into_owned();
                if let Some((k, v)) = s.split_once('=') {
                    out.push((k.to_string(), v.to_string()));
                }
                libc::free((*cur).cast::<c_void>());
                cur = cur.add(1);
            }
            libc::free(list.cast::<c_void>());
        }
        out
    }

    /// `pam_close_session` then `pam_setcred(DELETE)` for every step that was attempted
    /// (including a partially failed open); idempotent.
    pub fn close_session(&mut self) {
        if self.session_open {
            let rc = unsafe { (self.lib.pam_close_session)(self.pamh, 0) };
            self.last_rc = rc;
            self.session_open = false;
        }
        if self.cred_established {
            let rc = unsafe { (self.lib.pam_setcred)(self.pamh, PAM_DELETE_CRED) };
            self.last_rc = rc;
            self.cred_established = false;
        }
    }
}

impl Drop for PamSession {
    fn drop(&mut self) {
        self.close_session();
        if !self.pamh.is_null() {
            unsafe {
                let _ = (self.lib.pam_end)(self.pamh, self.last_rc);
            }
            self.pamh = ptr::null_mut();
        }
    }
}

enum TxKind {
    /// In-process authenticator (mocks / tests) talking over channels.
    Channel {
        events: Receiver<ConvEvent>,
        replies: Option<Sender<ConvReply>>,
        cancelled: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    },
    /// Real PAM running in an isolated `--session-worker` subprocess.
    Worker(crate::worker::WorkerAuth),
}

/// Active authentication transaction returned by [`Authenticator::start_auth`].
pub struct AuthTransaction {
    kind: TxKind,
}

impl AuthTransaction {
    /// Channel-backed transaction (in-process authenticators).
    pub fn new(
        events: Receiver<ConvEvent>,
        replies: Sender<ConvReply>,
        cancelled: Arc<AtomicBool>,
        join: std::thread::JoinHandle<()>,
    ) -> Self {
        Self {
            kind: TxKind::Channel {
                events,
                replies: Some(replies),
                cancelled,
                join: Some(join),
            },
        }
    }

    /// Worker-process-backed transaction.
    pub fn from_worker(w: crate::worker::WorkerAuth) -> Self {
        Self {
            kind: TxKind::Worker(w),
        }
    }

    /// File descriptor to `poll` for new events (`None` = rely on the wake notifier).
    pub fn poll_fd(&self) -> Option<RawFd> {
        match &self.kind {
            TxKind::Channel { .. } => None,
            TxKind::Worker(w) => w.poll_fd(),
        }
    }

    /// Next pending event without blocking.
    pub fn try_event(&mut self) -> Option<ConvEvent> {
        match &mut self.kind {
            TxKind::Channel { events, .. } => events.try_recv().ok(),
            TxKind::Worker(w) => w.try_event(),
        }
    }

    /// Wait up to `timeout` for the next event.
    pub fn recv_event_timeout(&mut self, timeout: Duration) -> Option<ConvEvent> {
        match &mut self.kind {
            TxKind::Channel { events, .. } => events.recv_timeout(timeout).ok(),
            TxKind::Worker(w) => w.recv_event_timeout(timeout),
        }
    }

    /// Send a conversation reply to the waiting PAM conversation.
    pub fn send_reply(&mut self, reply: ConvReply) -> bool {
        match &mut self.kind {
            TxKind::Channel { replies, .. } => {
                replies.as_ref().is_some_and(|tx| tx.send(reply).is_ok())
            }
            TxKind::Worker(w) => w.send_reply(reply),
        }
    }

    fn cancel_inner(&mut self) {
        match &mut self.kind {
            TxKind::Channel {
                replies,
                cancelled,
                join,
                ..
            } => {
                cancelled.store(true, Ordering::SeqCst);
                // Send best-effort Cancel AND drop the Sender BEFORE waiting so any further
                // `recv()` in a multi-prompt module immediately gets `Err(Disconnected)`.
                if let Some(tx) = replies.take() {
                    let _ = tx.send(ConvReply::Cancel);
                    drop(tx);
                }
                if let Some(j) = join.take() {
                    // Bounded short wait so a slow worker thread cannot wedge the IPC loop.
                    let deadline = Instant::now() + Duration::from_millis(200);
                    while !j.is_finished() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    if j.is_finished() {
                        let _ = j.join();
                    }
                }
            }
            TxKind::Worker(w) => w.cancel(),
        }
    }

    pub fn cancel(mut self) {
        self.cancel_inner();
    }
}

impl Drop for AuthTransaction {
    fn drop(&mut self) {
        self.cancel_inner();
    }
}

/// Pluggable authentication backend (`WorkerAuthenticator` in production, `MockAuthenticator`
/// in tests).
pub trait Authenticator: Send + Sync {
    fn start_auth(
        &self,
        service: &str,
        user: Option<String>,
        interactive: bool,
        wake: WakeFn,
    ) -> AuthTransaction;
}

/// Deterministic mock session handle for `--test-mode` and socketpair integration tests.
#[derive(Debug)]
pub struct MockSessionHandle {
    pub user: String,
}

impl AuthSessionHandle for MockSessionHandle {
    fn username(&self) -> &str {
        &self.user
    }
}

/// Mock PAM authenticator accepting configured `(user, password)` pairs and autologin users.
pub struct MockAuthenticator {
    pub valid_password: String,
    pub autologin_user: String,
}

impl Authenticator for MockAuthenticator {
    fn start_auth(
        &self,
        _service: &str,
        user: Option<String>,
        interactive: bool,
        wake: WakeFn,
    ) -> AuthTransaction {
        let (ev_tx, ev_rx) = mpsc::channel();
        let (rep_tx, rep_rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancelled);
        let valid_pw = self.valid_password.clone();
        let auto_u = self.autologin_user.clone();

        let join = std::thread::spawn(move || {
            if cancel_worker.load(Ordering::SeqCst) {
                return;
            }
            if !interactive {
                let target = user.unwrap_or_else(|| auto_u.clone());
                let ok = validate_canonical_pam_user(
                    Some(target.as_str()),
                    if auto_u.is_empty() {
                        None
                    } else {
                        Some(auto_u.as_str())
                    },
                )
                .is_ok();
                let _ = ev_tx.send(ConvEvent::AuthComplete {
                    authenticated: ok,
                    username: target.clone(),
                    error: if ok {
                        None
                    } else {
                        Some("Autologin user not permitted".into())
                    },
                    session: if ok {
                        Some(Box::new(MockSessionHandle { user: target }))
                    } else {
                        None
                    },
                });
                wake();
                return;
            }

            let resolved_user = match user {
                Some(u) if !u.is_empty() => u,
                _ => {
                    let _ = ev_tx.send(ConvEvent::Prompt {
                        text: "login:".into(),
                        secret: false,
                    });
                    wake();
                    match rep_rx.recv() {
                        Ok(ConvReply::Response(mut s)) => {
                            if cancel_worker.load(Ordering::SeqCst) || s.as_bytes().contains(&0) {
                                s.wipe();
                                return;
                            }
                            let u = s.as_str().trim().to_string();
                            s.wipe();
                            u
                        }
                        _ => {
                            let _ = ev_tx.send(ConvEvent::AuthComplete {
                                authenticated: false,
                                username: String::new(),
                                error: Some("Cancelled".into()),
                                session: None,
                            });
                            wake();
                            return;
                        }
                    }
                }
            };

            if cancel_worker.load(Ordering::SeqCst) {
                return;
            }
            let _ = ev_tx.send(ConvEvent::Prompt {
                text: "Password:".into(),
                secret: true,
            });
            wake();

            let ok = match rep_rx.recv() {
                Ok(ConvReply::Response(mut pw)) => {
                    let matches = !cancel_worker.load(Ordering::SeqCst)
                        && !pw.as_bytes().contains(&0)
                        && validate_pam_username(&resolved_user).is_ok()
                        && pw.as_str() == valid_pw;
                    pw.wipe();
                    matches
                }
                _ => false,
            };

            if cancel_worker.load(Ordering::SeqCst) {
                return;
            }
            if !ok {
                let _ = ev_tx.send(ConvEvent::Message {
                    text: "Authentication failed".into(),
                    is_error: true,
                });
            }
            let _ = ev_tx.send(ConvEvent::AuthComplete {
                authenticated: ok,
                username: resolved_user.clone(),
                // Wrong credentials carry no user-facing error (the greeter shows its own
                // localized text), exactly like the real session worker.
                error: None,
                session: if ok {
                    Some(Box::new(MockSessionHandle {
                        user: resolved_user,
                    }))
                } else {
                    None
                },
            });
            wake();
        });

        AuthTransaction::new(ev_rx, rep_tx, cancelled, join)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_probe_libpam_resolves_all_symbols() {
        let syms = probe_libpam().expect("libpam.so.0 should load and export all symbols");
        assert!(syms.contains(&"pam_start"));
        assert!(syms.contains(&"pam_authenticate"));
        assert!(syms.contains(&"pam_acct_mgmt"));
        assert!(syms.contains(&"pam_setcred"));
        assert!(syms.contains(&"pam_open_session"));
        assert!(syms.contains(&"pam_close_session"));
        assert!(syms.contains(&"pam_getenvlist"));
        assert!(syms.contains(&"pam_end"));
        assert!(syms.contains(&"pam_chauthtok"));
        assert_eq!(syms.len(), 13);
    }

    #[test]
    fn test_secret_string_wipe_full_capacity_and_redacted_debug() {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(b"super-secret-123-extra-bytes-in-spare-cap");
        buf.truncate(16);
        let mut s = SecretString::from_bytes(buf);
        assert_eq!(format!("{s:?}"), "SecretString([REDACTED])");
        assert_eq!(s.as_str(), "super-secret-123");
        let cap = s.0.capacity();
        assert!(cap >= 64);
        s.wipe();
        assert!(s.as_bytes().is_empty());
        // Verify full 0..cap backing memory was wiped to 0.
        let raw_cap = unsafe { std::slice::from_raw_parts(s.0.as_ptr(), cap) };
        assert!(raw_cap.iter().all(|&b| b == 0));
    }

    #[test]
    fn test_canonical_pam_user_validation() {
        assert_eq!(validate_canonical_pam_user(Some("alice"), None).unwrap(), "alice");
        assert_eq!(
            validate_canonical_pam_user(Some("alice"), Some("alice")).unwrap(),
            "alice"
        );
        // Empty / missing / invalid chars must fail closed
        assert!(validate_canonical_pam_user(None, None).is_err());
        assert!(validate_canonical_pam_user(Some(""), None).is_err());
        assert!(validate_canonical_pam_user(Some(".."), None).is_err());
        assert!(validate_canonical_pam_user(Some("../root"), None).is_err());
        assert!(validate_canonical_pam_user(Some("alice:0:0"), None).is_err());
        assert!(validate_canonical_pam_user(Some("-evil"), None).is_err());
        assert!(validate_canonical_pam_user(Some("alice\0bob"), None).is_err());
        // Unexpected autologin remap MUST be rejected
        assert!(validate_canonical_pam_user(Some("root"), Some("alice")).is_err());
    }

    struct ScriptedConv {
        answers: Vec<Vec<u8>>,
        seen_prompts: std::rc::Rc<std::cell::RefCell<Vec<(String, bool)>>>,
        messages: std::rc::Rc<std::cell::RefCell<Vec<(String, bool)>>>,
    }

    impl Conversation for ScriptedConv {
        fn prompt(&mut self, text: &str, secret: bool) -> Option<SecretString> {
            self.seen_prompts.borrow_mut().push((text.to_string(), secret));
            if self.answers.is_empty() {
                None
            } else {
                Some(SecretString::from_bytes(self.answers.remove(0)))
            }
        }
        fn message(&mut self, text: &str, is_error: bool) {
            self.messages.borrow_mut().push((text.to_string(), is_error));
        }
    }

    fn call_conv(holder: &mut ConvHolder, msgs: &[(c_int, &str)]) -> (c_int, Vec<Option<Vec<u8>>>) {
        let cstrs: Vec<CString> = msgs.iter().map(|(_, t)| CString::new(*t).unwrap()).collect();
        let pm: Vec<PamMessage> = msgs
            .iter()
            .zip(&cstrs)
            .map(|((style, _), c)| PamMessage {
                msg_style: *style,
                msg: c.as_ptr(),
            })
            .collect();
        let mut ptrs: Vec<*const PamMessage> = pm.iter().map(|m| m as *const PamMessage).collect();
        let mut resp_ptr: *mut PamResponse = ptr::null_mut();
        let rc = unsafe {
            pam_conv_callback(
                msgs.len() as c_int,
                ptrs.as_mut_ptr(),
                &mut resp_ptr,
                (holder as *mut ConvHolder).cast::<c_void>(),
            )
        };
        let mut out = Vec::new();
        if !resp_ptr.is_null() {
            for i in 0..msgs.len() {
                unsafe {
                    let r = (*resp_ptr.add(i)).resp;
                    if r.is_null() {
                        out.push(None);
                    } else {
                        out.push(Some(CStr::from_ptr(r).to_bytes().to_vec()));
                        libc::free(r.cast());
                    }
                }
            }
            unsafe { libc::free(resp_ptr.cast()) };
        }
        (rc, out)
    }

    #[test]
    fn test_pam_conv_callback_rejects_embedded_nul_password() {
        let prompts = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut holder = ConvHolder {
            conv: Box::new(ScriptedConv {
                answers: vec![b"pass\0word".to_vec()],
                seen_prompts: prompts.clone(),
                messages: Default::default(),
            }),
            interactive: true,
        };
        let (rc, out) = call_conv(&mut holder, &[(PAM_PROMPT_ECHO_OFF, "Password:")]);
        assert_eq!(rc, PAM_CONV_ERR);
        assert!(out.is_empty());
        assert_eq!(prompts.borrow().as_slice(), &[("Password:".to_string(), true)]);
    }

    #[test]
    fn test_pam_conv_callback_multi_message_and_non_interactive() {
        let prompts = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let msgs = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut holder = ConvHolder {
            conv: Box::new(ScriptedConv {
                answers: vec![b"old".to_vec(), b"new".to_vec()],
                seen_prompts: prompts.clone(),
                messages: msgs.clone(),
            }),
            interactive: true,
        };
        let (rc, out) = call_conv(
            &mut holder,
            &[
                (PAM_TEXT_INFO, "Password expired"),
                (PAM_PROMPT_ECHO_OFF, "Current password:"),
                (PAM_ERROR_MSG, "too short"),
                (PAM_PROMPT_ECHO_OFF, "New password:"),
            ],
        );
        assert_eq!(rc, PAM_SUCCESS);
        assert_eq!(out[1].as_deref(), Some(&b"old"[..]));
        assert_eq!(out[3].as_deref(), Some(&b"new"[..]));
        assert_eq!(msgs.borrow().len(), 2);
        assert!(msgs.borrow()[1].1, "PAM_ERROR_MSG must be flagged as error");

        // Autologin conversations must never prompt.
        let mut holder2 = ConvHolder {
            conv: Box::new(ScriptedConv {
                answers: vec![b"x".to_vec()],
                seen_prompts: prompts.clone(),
                messages: msgs.clone(),
            }),
            interactive: false,
        };
        let before = prompts.borrow().len();
        let (rc2, _) = call_conv(&mut holder2, &[(PAM_PROMPT_ECHO_OFF, "Password:")]);
        assert_eq!(rc2, PAM_CONV_ERR);
        assert_eq!(prompts.borrow().len(), before);
    }

    #[test]
    fn test_auth_transaction_cancel_non_deadlocking_on_multi_prompt_pam() {
        let (ev_tx, ev_rx) = mpsc::channel();
        let (rep_tx, rep_rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancelled);

        // Simulate a multi-prompt PAM module (3 sequential prompts) that keeps calling recv()
        let join = std::thread::spawn(move || {
            for idx in 0..3 {
                let _ = ev_tx.send(ConvEvent::Prompt {
                    text: format!("Prompt {idx}:"),
                    secret: true,
                });
                match rep_rx.recv() {
                    Ok(ConvReply::Response(_)) => continue,
                    Ok(ConvReply::Cancel) => {
                        // Even if a stubborn PAM module ignores the first Cancel and tries
                        // a second prompt, dropping `replies` guarantees the next recv()
                        // returns `Err(Disconnected)` instead of deadlocking!
                        if !cancel_worker.load(Ordering::SeqCst) {
                            continue;
                        }
                        let _ = rep_rx.recv();
                        return;
                    }
                    Err(_) => return,
                }
            }
        });

        let mut tx = AuthTransaction::new(ev_rx, rep_tx, cancelled, join);
        assert!(matches!(
            tx.recv_event_timeout(Duration::from_secs(1)),
            Some(ConvEvent::Prompt { .. })
        ));
        let t0 = Instant::now();
        tx.cancel();
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "AuthTransaction::cancel deadlocked or took too long"
        );
    }

    #[test]
    fn test_auth_transaction_cancel_detaches_slow_pam_worker() {
        let (_ev_tx, ev_rx) = mpsc::channel();
        let (rep_tx, _rep_rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));

        let join = std::thread::spawn(|| {
            // Simulate a wedged/slow PAM module (e.g. pam_faildelay or network LDAP timeout)
            std::thread::sleep(Duration::from_secs(5));
        });

        let tx = AuthTransaction::new(ev_rx, rep_tx, cancelled, join);
        let t0 = Instant::now();
        tx.cancel();
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "AuthTransaction::cancel blocked on slow PAM module"
        );
    }
}
