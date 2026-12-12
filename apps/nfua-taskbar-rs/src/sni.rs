//! Native zero-bloat `org.kde.StatusNotifierWatcher` (SNI) + Action Center `Unseen` watcher
//! via `dlopen("libdbus-1.so.3")`.
//!
//! - Zero external D-Bus crate dependencies (keeps `Cargo.lock` untouched and idle RSS lean).
//! - Sets `dbus_connection_set_exit_on_disconnect(conn, 0)` so test bus shutdown never kills us.
//! - Runs on a single lightweight worker thread that signals the main `poll()` loop via a pipe fd
//!   ONLY when SNI items or Action Center unread count actually change (0% idle CPU).

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::glyphs::{scale_rgba, IconRgba};

const DBUS_BUS_SESSION: c_int = 0;
const DBUS_NAME_FLAG_DO_NOT_QUEUE: c_uint = 0x4;
const DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER: c_int = 1;
const DBUS_REQUEST_NAME_REPLY_ALREADY_OWNER: c_int = 4;

const DBUS_MESSAGE_TYPE_METHOD_CALL: c_int = 1;
const DBUS_MESSAGE_TYPE_SIGNAL: c_int = 4;
const DBUS_DISPATCH_DATA_REMAINS: c_int = 0;

const DBUS_TYPE_INVALID: c_int = 0;
const DBUS_TYPE_BYTE: c_int = b'y' as c_int;
const DBUS_TYPE_BOOLEAN: c_int = b'b' as c_int;
const DBUS_TYPE_INT32: c_int = b'i' as c_int;
const DBUS_TYPE_UINT32: c_int = b'u' as c_int;
const DBUS_TYPE_STRING: c_int = b's' as c_int;
const DBUS_TYPE_OBJECT_PATH: c_int = b'o' as c_int;
const DBUS_TYPE_ARRAY: c_int = b'a' as c_int;
const DBUS_TYPE_VARIANT: c_int = b'v' as c_int;
const DBUS_TYPE_STRUCT: c_int = b'r' as c_int;
const DBUS_TYPE_DICT_ENTRY: c_int = b'e' as c_int;

#[repr(C)]
struct DBusError {
    name: *const c_char,
    message: *const c_char,
    dummy: c_uint,
    padding1: *mut c_void,
}

#[repr(C)]
struct DBusMessageIter {
    dummy1: *mut c_void,
    dummy2: *mut c_void,
    dummy3: u32,
    dummy4: c_int,
    dummy5: c_int,
    dummy6: c_int,
    dummy7: c_int,
    dummy8: c_int,
    dummy9: c_int,
    dummy10: c_int,
    dummy11: c_int,
    pad1: c_int,
    pad2: *mut c_void,
    pad3: *mut c_void,
}

type FnErrorInit = unsafe extern "C" fn(*mut DBusError);
type FnErrorFree = unsafe extern "C" fn(*mut DBusError);
type FnErrorIsSet = unsafe extern "C" fn(*const DBusError) -> c_int;
type FnBusGetPrivate = unsafe extern "C" fn(c_int, *mut DBusError) -> *mut c_void;
type FnConnOpenPrivate = unsafe extern "C" fn(*const c_char, *mut DBusError) -> *mut c_void;
type FnBusRegister = unsafe extern "C" fn(*mut c_void, *mut DBusError) -> c_int;
type FnConnSetExit = unsafe extern "C" fn(*mut c_void, c_int);
type FnConnClose = unsafe extern "C" fn(*mut c_void);
type FnConnUnref = unsafe extern "C" fn(*mut c_void);
type FnConnReadWrite = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnConnPopMessage = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnConnGetUnixFd = unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int;
type FnConnGetDispatchStatus = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnConnSend = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut u32) -> c_int;
type FnConnFlush = unsafe extern "C" fn(*mut c_void);
type FnConnSendWithReplyBlock =
    unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, *mut DBusError) -> *mut c_void;
type FnBusRequestName =
    unsafe extern "C" fn(*mut c_void, *const c_char, c_uint, *mut DBusError) -> c_int;
type FnBusAddMatch = unsafe extern "C" fn(*mut c_void, *const c_char, *mut DBusError);
type FnBusGetUniqueName = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type FnMsgGetType = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnMsgIsMethodCall =
    unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnMsgIsSignal = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnMsgGetSender = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type FnMsgGetPath = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type FnMsgGetMember = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type FnMsgNewMethodCall =
    unsafe extern "C" fn(*const c_char, *const c_char, *const c_char, *const c_char) -> *mut c_void;
type FnMsgNewMethodReturn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnMsgNewSignal =
    unsafe extern "C" fn(*const c_char, *const c_char, *const c_char) -> *mut c_void;
type FnMsgUnref = unsafe extern "C" fn(*mut c_void);
type FnIterInit = unsafe extern "C" fn(*mut c_void, *mut DBusMessageIter) -> c_int;
type FnIterInitAppend = unsafe extern "C" fn(*mut c_void, *mut DBusMessageIter);
type FnIterGetArgType = unsafe extern "C" fn(*mut DBusMessageIter) -> c_int;
type FnIterGetBasic = unsafe extern "C" fn(*mut DBusMessageIter, *mut c_void);
type FnIterNext = unsafe extern "C" fn(*mut DBusMessageIter) -> c_int;
type FnIterRecurse = unsafe extern "C" fn(*mut DBusMessageIter, *mut DBusMessageIter);
type FnIterGetFixedArray =
    unsafe extern "C" fn(*mut DBusMessageIter, *mut c_void, *mut c_int);
type FnIterAppendBasic =
    unsafe extern "C" fn(*mut DBusMessageIter, c_int, *const c_void) -> c_int;
type FnIterOpenContainer =
    unsafe extern "C" fn(*mut DBusMessageIter, c_int, *const c_char, *mut DBusMessageIter) -> c_int;
type FnIterCloseContainer =
    unsafe extern "C" fn(*mut DBusMessageIter, *mut DBusMessageIter) -> c_int;

struct LibDbus {
    lib: *mut c_void,
    error_init: FnErrorInit,
    error_free: FnErrorFree,
    error_is_set: FnErrorIsSet,
    bus_get_private: FnBusGetPrivate,
    conn_open_private: FnConnOpenPrivate,
    bus_register: FnBusRegister,
    conn_set_exit: FnConnSetExit,
    conn_close: FnConnClose,
    conn_unref: FnConnUnref,
    conn_read_write: FnConnReadWrite,
    conn_pop_message: FnConnPopMessage,
    conn_get_unix_fd: Option<FnConnGetUnixFd>,
    conn_get_dispatch_status: Option<FnConnGetDispatchStatus>,
    conn_send: FnConnSend,
    conn_flush: FnConnFlush,
    conn_send_with_reply_block: FnConnSendWithReplyBlock,
    bus_request_name: FnBusRequestName,
    bus_add_match: FnBusAddMatch,
    bus_get_unique_name: FnBusGetUniqueName,
    msg_get_type: FnMsgGetType,
    msg_is_method_call: FnMsgIsMethodCall,
    msg_is_signal: FnMsgIsSignal,
    msg_get_sender: FnMsgGetSender,
    msg_get_path: FnMsgGetPath,
    msg_get_member: FnMsgGetMember,
    msg_new_method_call: FnMsgNewMethodCall,
    msg_new_method_return: FnMsgNewMethodReturn,
    msg_new_signal: FnMsgNewSignal,
    msg_unref: FnMsgUnref,
    iter_init: FnIterInit,
    iter_init_append: FnIterInitAppend,
    iter_get_arg_type: FnIterGetArgType,
    iter_get_basic: FnIterGetBasic,
    iter_next: FnIterNext,
    iter_recurse: FnIterRecurse,
    iter_get_fixed_array: FnIterGetFixedArray,
    iter_append_basic: FnIterAppendBasic,
    iter_open_container: FnIterOpenContainer,
    iter_close_container: FnIterCloseContainer,
}

unsafe impl Send for LibDbus {}

impl LibDbus {
    unsafe fn load() -> Option<Self> {
        let cname = CString::new("libdbus-1.so.3").ok()?;
        let lib = libc::dlopen(cname.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
        if lib.is_null() {
            return None;
        }
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let c = CString::new($name).ok()?;
                let p = libc::dlsym(lib, c.as_ptr());
                if p.is_null() {
                    libc::dlclose(lib);
                    return None;
                }
                std::mem::transmute::<*mut c_void, $ty>(p)
            }};
        }
        macro_rules! opt_sym {
            ($name:literal, $ty:ty) => {{
                CString::new($name).ok().and_then(|c| {
                    let p = libc::dlsym(lib, c.as_ptr());
                    (!p.is_null()).then(|| std::mem::transmute::<*mut c_void, $ty>(p))
                })
            }};
        }
        Some(Self {
            lib,
            error_init: sym!("dbus_error_init", FnErrorInit),
            error_free: sym!("dbus_error_free", FnErrorFree),
            error_is_set: sym!("dbus_error_is_set", FnErrorIsSet),
            bus_get_private: sym!("dbus_bus_get_private", FnBusGetPrivate),
            conn_open_private: sym!("dbus_connection_open_private", FnConnOpenPrivate),
            bus_register: sym!("dbus_bus_register", FnBusRegister),
            conn_set_exit: sym!("dbus_connection_set_exit_on_disconnect", FnConnSetExit),
            conn_close: sym!("dbus_connection_close", FnConnClose),
            conn_unref: sym!("dbus_connection_unref", FnConnUnref),
            conn_read_write: sym!("dbus_connection_read_write", FnConnReadWrite),
            conn_pop_message: sym!("dbus_connection_pop_message", FnConnPopMessage),
            conn_get_unix_fd: opt_sym!("dbus_connection_get_unix_fd", FnConnGetUnixFd),
            conn_get_dispatch_status: opt_sym!("dbus_connection_get_dispatch_status", FnConnGetDispatchStatus),
            conn_send: sym!("dbus_connection_send", FnConnSend),
            conn_flush: sym!("dbus_connection_flush", FnConnFlush),
            conn_send_with_reply_block: sym!("dbus_connection_send_with_reply_and_block", FnConnSendWithReplyBlock),
            bus_request_name: sym!("dbus_bus_request_name", FnBusRequestName),
            bus_add_match: sym!("dbus_bus_add_match", FnBusAddMatch),
            bus_get_unique_name: sym!("dbus_bus_get_unique_name", FnBusGetUniqueName),
            msg_get_type: sym!("dbus_message_get_type", FnMsgGetType),
            msg_is_method_call: sym!("dbus_message_is_method_call", FnMsgIsMethodCall),
            msg_is_signal: sym!("dbus_message_is_signal", FnMsgIsSignal),
            msg_get_sender: sym!("dbus_message_get_sender", FnMsgGetSender),
            msg_get_path: sym!("dbus_message_get_path", FnMsgGetPath),
            msg_get_member: sym!("dbus_message_get_member", FnMsgGetMember),
            msg_new_method_call: sym!("dbus_message_new_method_call", FnMsgNewMethodCall),
            msg_new_method_return: sym!("dbus_message_new_method_return", FnMsgNewMethodReturn),
            msg_new_signal: sym!("dbus_message_new_signal", FnMsgNewSignal),
            msg_unref: sym!("dbus_message_unref", FnMsgUnref),
            iter_init: sym!("dbus_message_iter_init", FnIterInit),
            iter_init_append: sym!("dbus_message_iter_init_append", FnIterInitAppend),
            iter_get_arg_type: sym!("dbus_message_iter_get_arg_type", FnIterGetArgType),
            iter_get_basic: sym!("dbus_message_iter_get_basic", FnIterGetBasic),
            iter_next: sym!("dbus_message_iter_next", FnIterNext),
            iter_recurse: sym!("dbus_message_iter_recurse", FnIterRecurse),
            iter_get_fixed_array: sym!("dbus_message_iter_get_fixed_array", FnIterGetFixedArray),
            iter_append_basic: sym!("dbus_message_iter_append_basic", FnIterAppendBasic),
            iter_open_container: sym!("dbus_message_iter_open_container", FnIterOpenContainer),
            iter_close_container: sym!("dbus_message_iter_close_container", FnIterCloseContainer),
        })
    }
}

impl Drop for LibDbus {
    fn drop(&mut self) {
        if !self.lib.is_null() {
            unsafe { libc::dlclose(self.lib) };
            self.lib = std::ptr::null_mut();
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct SniItem {
    pub service: String,
    pub bus: String,
    pub path: String,
    pub id: String,
    pub title: String,
    pub status: String,
    pub icon_name: String,
    pub icon_theme_path: String,
    pub pixmap: Option<IconRgba>,
    pub pid: u32,
    pub menu_path: Option<String>,
    pub item_is_menu: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbusMenuItem {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub is_separator: bool,
    pub checked: Option<bool>,
    pub children: Vec<DbusMenuItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivateResult {
    Ok,
    Unsupported(String),
    TimedOut,
}

#[derive(Debug, Clone)]
pub enum SniCommand {
    Activate { bus: String, path: String, x: i32, y: i32 },
    SecondaryActivate { bus: String, path: String, x: i32, y: i32 },
    ContextMenu { bus: String, path: String, x: i32, y: i32 },
    DbusMenuClick { bus: String, menu_path: String, id: i32 },
    Scroll { bus: String, path: String, delta: i32, vertical: bool },
    ToggleActionCenter,
}

#[derive(Default)]
struct SharedState {
    items: Vec<SniItem>,
    unread_count: u32,
    own_watcher: bool,
    commands: Vec<SniCommand>,
    /// Property probes the worker has made (first probes, bounded retries, signal refreshes).
    probe_count: u64,
    /// Items still waiting for a bounded retry.
    retry_pending: usize,
}

pub struct SniWatcher {
    shared: Arc<Mutex<SharedState>>,
    stop: Arc<AtomicBool>,
    wake_rx: c_int,
    wake_tx: c_int,
    cmd_wake_rx: c_int,
    cmd_wake_tx: c_int,
    handle: Option<JoinHandle<()>>,
}

impl SniWatcher {
    pub fn start(target_icon_px: u32) -> Self {
        Self::start_on(None, target_icon_px)
    }

    /// Run the watcher on a private bus at `address` instead of the session bus (tests).
    #[cfg(test)]
    pub(crate) fn start_on_address(address: &str, target_icon_px: u32) -> Self {
        Self::start_on(Some(address.to_string()), target_icon_px)
    }

    fn start_on(address: Option<String>, target_icon_px: u32) -> Self {
        let mut fds = [0 as c_int; 2];
        let (rx, tx) = unsafe {
            if libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) == 0 {
                (fds[0], fds[1])
            } else {
                (-1, -1)
            }
        };
        let mut cmd_fds = [0 as c_int; 2];
        let (cmd_rx, cmd_tx) = unsafe {
            if libc::pipe2(cmd_fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) == 0 {
                (cmd_fds[0], cmd_fds[1])
            } else {
                (-1, -1)
            }
        };

        let shared = Arc::new(Mutex::new(SharedState::default()));
        let stop = Arc::new(AtomicBool::new(false));

        let has_bus = address.is_some()
            || std::env::var("DBUS_SESSION_BUS_ADDRESS")
                .map(|s| !s.is_empty())
                .unwrap_or(false);

        let handle = if has_bus {
            let sh = Arc::clone(&shared);
            let st = Arc::clone(&stop);
            Some(thread::spawn(move || unsafe {
                run_dbus_worker(sh, st, tx, cmd_rx, target_icon_px, address);
            }))
        } else {
            None
        };

        Self {
            shared,
            stop,
            wake_rx: rx,
            wake_tx: tx,
            cmd_wake_rx: cmd_rx,
            cmd_wake_tx: cmd_tx,
            handle,
        }
    }

    pub fn has_bus(&self) -> bool {
        self.handle.is_some()
    }

    pub fn wake_fd(&self) -> c_int {
        self.wake_rx
    }

    pub fn drain_wake(&self) {
        if self.wake_rx >= 0 {
            let mut buf = [0u8; 64];
            unsafe {
                while libc::read(self.wake_rx, buf.as_mut_ptr() as *mut c_void, buf.len()) > 0 {}
            }
        }
    }

    pub fn snapshot(&self) -> (Vec<SniItem>, u32, bool) {
        if let Ok(g) = self.shared.lock() {
            (g.items.clone(), g.unread_count, g.own_watcher)
        } else {
            (Vec::new(), 0, false)
        }
    }

    /// `(property probes made so far, items still waiting for a bounded retry)`.
    pub fn probe_stats(&self) -> (u64, usize) {
        if let Ok(g) = self.shared.lock() {
            (g.probe_count, g.retry_pending)
        } else {
            (0, 0)
        }
    }

    pub fn inject_test_item(&self, item: SniItem) {
        if let Ok(mut g) = self.shared.lock() {
            g.items.retain(|it| it.id != item.id);
            g.items.push(item);
        }
        notify_pipe(self.wake_tx);
    }

    pub fn remove_test_item(&self, id: &str) {
        if let Ok(mut g) = self.shared.lock() {
            g.items.retain(|it| it.id != id);
        }
        notify_pipe(self.wake_tx);
    }

    pub fn send_command(&self, cmd: SniCommand) {
        if let Ok(mut g) = self.shared.lock() {
            g.commands.push(cmd);
        }
        notify_pipe(self.cmd_wake_tx);
    }

    pub fn activate_dbus_menu_item(&self, bus: &str, menu_path: &str, id: i32) {
        self.send_command(SniCommand::DbusMenuClick {
            bus: bus.to_string(),
            menu_path: menu_path.to_string(),
            id,
        });
    }
}

impl Drop for SniWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        notify_pipe(self.cmd_wake_tx);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        unsafe {
            if self.wake_rx >= 0 {
                libc::close(self.wake_rx);
            }
            if self.wake_tx >= 0 {
                libc::close(self.wake_tx);
            }
            if self.cmd_wake_rx >= 0 {
                libc::close(self.cmd_wake_rx);
            }
            if self.cmd_wake_tx >= 0 {
                libc::close(self.cmd_wake_tx);
            }
        }
    }
}

fn drain_pipe(fd: c_int) {
    if fd >= 0 {
        let mut buf = [0u8; 64];
        unsafe {
            while libc::read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) > 0 {}
        }
    }
}

fn notify_pipe(fd: c_int) {
    if fd >= 0 {
        let b = 1u8;
        unsafe {
            let _ = libc::write(fd, &b as *const u8 as *const c_void, 1);
        }
    }
}

unsafe fn iter_read_string(d: &LibDbus, it: &mut DBusMessageIter) -> Option<String> {
    let t = (d.iter_get_arg_type)(it);
    if t == DBUS_TYPE_STRING || t == DBUS_TYPE_OBJECT_PATH {
        let mut p: *const c_char = std::ptr::null();
        (d.iter_get_basic)(it, &mut p as *mut _ as *mut c_void);
        if !p.is_null() {
            return Some(CStr::from_ptr(p).to_string_lossy().into_owned());
        }
    }
    None
}

const SNI_IFACE: &str = "org.kde.StatusNotifierItem";

/// One `GetAll` round-trip for a freshly registered item. Generous enough for a toolkit that is
/// still finishing its start-up, but it only ever blocks the SNI worker thread, never the bar.
const SNI_GETALL_TIMEOUT_MS: c_int = 500;
/// Per-property `Get` fallback for items whose `GetAll` is broken (each one is quick or skipped).
const SNI_GET_TIMEOUT_MS: c_int = 250;

/// Retry delays for an item whose first probe came back incomplete (no reply yet, object not
/// exported yet, or no `Id` / icon). After the last one the item keeps its fallback look and is
/// left alone, so a broken item never makes the worker poll forever.
pub(crate) const SNI_RETRY_BACKOFF_MS: [u64; 4] = [250, 600, 1500, 3000];

/// Properties fetched one by one when `GetAll` itself is not supported by an item.
const SNI_PROBE_PROPS: [&str; 9] = [
    "Id",
    "Title",
    "ToolTip",
    "IconName",
    "IconPixmap",
    "IconThemePath",
    "Status",
    "Menu",
    "ItemIsMenu",
];

/// One `(width, height, ARGB32 network-byte-order bytes)` entry of an SNI `a(iiay)` array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawPixmap {
    pub w: i32,
    pub h: i32,
    pub argb: Vec<u8>,
}

/// The SNI `ToolTip` struct `(icon_name, icon_pixmap, title, description)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RawToolTip {
    pub icon_name: String,
    pub pixmaps: Vec<RawPixmap>,
    pub title: String,
    pub description: String,
}

/// The SNI properties one probe delivered; `None` means the item did not send that property.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SniProps {
    pub id: Option<String>,
    pub title: Option<String>,
    pub tooltip: Option<RawToolTip>,
    pub status: Option<String>,
    pub icon_name: Option<String>,
    pub icon_pixmap: Option<Vec<RawPixmap>>,
    pub icon_theme_path: Option<String>,
    pub menu: Option<String>,
    pub item_is_menu: Option<bool>,
}

impl SniProps {
    pub(crate) fn is_empty(&self) -> bool {
        *self == SniProps::default()
    }

    fn has(&self, prop: &str) -> bool {
        match prop {
            "Id" => self.id.is_some(),
            "Title" => self.title.is_some(),
            "ToolTip" => self.tooltip.is_some(),
            "IconName" => self.icon_name.is_some(),
            "IconPixmap" => self.icon_pixmap.is_some(),
            "IconThemePath" => self.icon_theme_path.is_some(),
            "Status" => self.status.is_some(),
            "Menu" => self.menu.is_some(),
            "ItemIsMenu" => self.item_is_menu.is_some(),
            _ => true,
        }
    }
}

/// Remove simple markup (`<b>`, `<br/>`, `<a href=..>`) and decode the common entities that tray
/// items put into their `ToolTip` text; plain text is returned unchanged.
pub(crate) fn strip_basic_html(s: &str) -> String {
    let looks_marked_up = s.contains('&')
        || s.char_indices().any(|(i, c)| {
            c == '<'
                && s[i + 1..]
                    .chars()
                    .next()
                    .is_some_and(|n| n.is_ascii_alphabetic() || n == '/' || n == '!')
                && s[i..].contains('>')
        });
    if !looks_marked_up {
        return s.to_string();
    }
    let mut text = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(lt) = rest.find('<') {
        text.push_str(&rest[..lt]);
        let after = &rest[lt + 1..];
        let is_tag = after
            .chars()
            .next()
            .is_some_and(|n| n.is_ascii_alphabetic() || n == '/' || n == '!');
        match (is_tag, after.find('>')) {
            (true, Some(gt)) => {
                let name: String = after[..gt]
                    .trim_start_matches('/')
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .collect::<String>()
                    .to_ascii_lowercase();
                if matches!(name.as_str(), "br" | "p" | "div" | "li" | "tr" | "hr") {
                    text.push(' ');
                }
                rest = &after[gt + 1..];
            }
            _ => {
                text.push('<');
                rest = after;
            }
        }
    }
    text.push_str(rest);

    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let decoded = after.find(';').filter(|&semi| semi <= 8).and_then(|semi| {
            let ent = &after[..semi];
            let ch = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ => {
                    if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                        u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                    } else if let Some(dec) = ent.strip_prefix('#') {
                        dec.parse::<u32>().ok().and_then(char::from_u32)
                    } else {
                        None
                    }
                }
            };
            ch.map(|c| (c, semi))
        });
        match decoded {
            Some((c, semi)) => {
                out.push(c);
                rest = &after[semi + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Choose the display tooltip text for an SNI tray item:
/// prefers non-empty `ToolTip` text (`title`, else `description`, used by rich tray
/// apps; simple markup stripped), falling back to `Title`, then `Id`.
pub(crate) fn resolve_sni_title(
    title_prop: Option<&str>,
    tooltip: Option<(&str, &str)>,
    id: &str,
) -> String {
    if let Some((tt, td)) = tooltip {
        let tt = strip_basic_html(tt);
        let td = strip_basic_html(td);
        let (tt, td) = (tt.trim(), td.trim());
        let combined = match (tt.is_empty(), td.is_empty()) {
            (false, true) => tt.to_string(),
            (true, false) => td.to_string(),
            (false, false) => {
                if td == tt || tt.contains(td) {
                    tt.to_string()
                } else if td.contains(tt) {
                    td.to_string()
                } else {
                    format!("{tt} — {td}")
                }
            }
            (true, true) => String::new(),
        };
        if !combined.is_empty() {
            return combined;
        }
    }
    if let Some(t) = title_prop.map(str::trim).filter(|s| !s.is_empty()) {
        return t.to_string();
    }
    id.to_string()
}

/// A D-Bus service name an item registers under (`org.kde.StatusNotifierItem-<pid>-<n>`, a
/// unique `:1.42` name): never something to show a user as the item's name.
pub(crate) fn is_raw_sni_service_name(s: &str) -> bool {
    let s = s.trim();
    s.starts_with(':')
        || s.starts_with("org.kde.StatusNotifierItem-")
        || s.starts_with("org.freedesktop.StatusNotifierItem-")
}

/// True while an item still shows a fallback: no real `Id`, a bus name as its title, or no icon.
pub(crate) fn sni_item_needs_retry(item: &SniItem) -> bool {
    let id = item.id.trim();
    let title = item.title.trim();
    id.is_empty()
        || id == item.bus
        || is_raw_sni_service_name(id)
        || title.is_empty()
        || title == item.bus
        || is_raw_sni_service_name(title)
        || (item.icon_name.trim().is_empty() && item.pixmap.is_none())
}

/// Split a watcher key `bus/path` (path defaults to `/StatusNotifierItem`).
pub(crate) fn split_sni_service(full: &str) -> (&str, &str) {
    match full.find('/') {
        Some(idx) => (&full[..idx], &full[idx..]),
        None => (full, "/StatusNotifierItem"),
    }
}

/// The look of an item before (or without) any answer from it: named after its bus.
pub(crate) fn fallback_sni_item(full: &str) -> SniItem {
    let (bus, path) = split_sni_service(full);
    SniItem {
        service: full.to_string(),
        bus: bus.to_string(),
        path: path.to_string(),
        id: bus.to_string(),
        title: bus.to_string(),
        status: "Active".into(),
        icon_name: String::new(),
        icon_theme_path: String::new(),
        pixmap: None,
        pid: 0,
        menu_path: None,
        item_is_menu: false,
    }
}

/// Pick the pixmap that best fits `target_px` from an `a(iiay)` array and convert it from
/// network-byte-order ARGB32 to straight RGBA.
pub(crate) fn decode_sni_pixmaps(pixmaps: &[RawPixmap], target_px: u32) -> Option<IconRgba> {
    let mut best: Option<&RawPixmap> = None;
    let mut best_rank = (true, u32::MAX);
    for pm in pixmaps {
        if pm.w <= 0 || pm.h <= 0 || pm.w > 512 || pm.h > 512 {
            continue;
        }
        if pm.argb.len() < (pm.w as usize) * (pm.h as usize) * 4 {
            continue;
        }
        let rank = pixmap_rank(pm.w as u32, pm.h as u32, target_px);
        if rank < best_rank {
            best_rank = rank;
            best = Some(pm);
        }
    }
    let pm = best?;
    let (w, h) = (pm.w as u32, pm.h as u32);
    let len = (w as usize) * (h as usize) * 4;
    let mut rgba = vec![0u8; len];
    for (dst, src) in rgba
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(pm.argb[..len].as_chunks::<4>().0.iter())
    {
        dst[0] = src[1];
        dst[1] = src[2];
        dst[2] = src[3];
        dst[3] = src[0];
    }
    Some(stored_pixmap(rgba, w, h, target_px))
}

/// Merge one probe into an item. Only the properties the item actually delivered are applied,
/// so a probe that timed out never wipes a good icon or name from an earlier one.
pub(crate) fn apply_sni_props(item: &mut SniItem, props: &SniProps, target_px: u32) {
    let title_was_fallback = {
        let t = item.title.trim();
        t.is_empty() || t == item.bus || t == item.id || is_raw_sni_service_name(t)
    };
    if let Some(id) = props.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        item.id = id.to_string();
    }
    let tip = props.tooltip.as_ref();
    if props.title.is_some() || tip.is_some() {
        item.title = resolve_sni_title(
            props.title.as_deref(),
            tip.map(|t| (t.title.as_str(), t.description.as_str())),
            &item.id,
        );
    } else if title_was_fallback {
        item.title = item.id.clone();
    }
    if let Some(st) = props.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        item.status = st.to_string();
    }
    if let Some(name) = &props.icon_name {
        item.icon_name = name.trim().to_string();
    }
    if let Some(tp) = &props.icon_theme_path {
        item.icon_theme_path = tp.trim().to_string();
    }
    if let Some(pms) = &props.icon_pixmap {
        item.pixmap = decode_sni_pixmaps(pms, target_px);
    }
    if let Some(menu) = &props.menu {
        item.menu_path = normalize_menu_path(Some(menu.clone()));
    }
    if let Some(is_menu) = props.item_is_menu {
        item.item_is_menu = is_menu;
    }
    // No IconName and no IconPixmap: the tooltip's own icon is the next best thing.
    if item.icon_name.is_empty() && item.pixmap.is_none() {
        if let Some(t) = tip {
            item.pixmap = decode_sni_pixmaps(&t.pixmaps, target_px);
            if item.pixmap.is_none() && !t.icon_name.trim().is_empty() {
                item.icon_name = t.icon_name.trim().to_string();
            }
        }
    }
}

/// Whether an item's change signal needs a property probe: `NewStatus` carries the new status
/// itself, so it only probes while the item still shows a fallback.
pub(crate) fn sni_signal_needs_probe(member: &str, item: &SniItem, signal_status: Option<&str>) -> bool {
    member != "NewStatus"
        || signal_status.map(str::trim).is_none_or(str::is_empty)
        || sni_item_needs_retry(item)
}

/// Apply a `NewIcon` / `NewAttentionIcon` / `NewOverlayIcon` / `NewTitle` / `NewToolTip` /
/// `NewStatus` refresh. The probe is a full `GetAll`, so an item that still has its bus name as
/// `Id` also picks up its real `Id`, `Menu` and `IconThemePath` here.
pub(crate) fn apply_sni_signal(
    item: &mut SniItem,
    props: Option<&SniProps>,
    signal_status: Option<&str>,
    target_px: u32,
) {
    if let Some(p) = props {
        apply_sni_props(item, p, target_px);
    }
    if let Some(st) = signal_status.map(str::trim).filter(|s| !s.is_empty()) {
        item.status = st.to_string();
    }
}

/// Bounded backoff for items whose probe came back incomplete; see [`SNI_RETRY_BACKOFF_MS`].
#[derive(Debug, Default)]
pub(crate) struct SniRetryQueue {
    pending: HashMap<String, (usize, Instant)>,
}

impl SniRetryQueue {
    /// After the first probe of a newly registered item: queue a retry only if it is incomplete.
    pub(crate) fn on_first_probe(&mut self, key: &str, needs_retry: bool, now: Instant) {
        self.pending.remove(key);
        if needs_retry {
            let due = now + Duration::from_millis(SNI_RETRY_BACKOFF_MS[0]);
            self.pending.insert(key.to_string(), (0, due));
        }
    }

    /// Keys whose retry is due; they stay queued until [`Self::on_retry_probe`].
    pub(crate) fn due(&self, now: Instant) -> Vec<String> {
        let mut keys: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, (_, due))| *due <= now)
            .map(|(k, _)| k.clone())
            .collect();
        keys.sort();
        keys
    }

    /// After a retry probe: stop when the item is complete or the attempts are used up,
    /// else wait for the next, longer delay. Returns whether the key is still queued.
    pub(crate) fn on_retry_probe(&mut self, key: &str, needs_retry: bool, now: Instant) -> bool {
        let Some(slot) = self.pending.get_mut(key) else {
            return false;
        };
        slot.0 += 1;
        if !needs_retry || slot.0 >= SNI_RETRY_BACKOFF_MS.len() {
            self.pending.remove(key);
            return false;
        }
        slot.1 = now + Duration::from_millis(SNI_RETRY_BACKOFF_MS[slot.0]);
        true
    }

    /// The item became complete through a signal, or went away.
    pub(crate) fn forget(&mut self, key: &str) {
        self.pending.remove(key);
    }

    pub(crate) fn len(&self) -> usize {
        self.pending.len()
    }

    /// Milliseconds until the earliest queued retry deadline (`Some(0)` if already due).
    pub(crate) fn next_due_ms(&self, now: Instant) -> Option<i32> {
        self.pending
            .values()
            .map(|(_, due)| {
                if *due <= now {
                    0
                } else {
                    due.saturating_duration_since(now)
                        .as_millis()
                        .clamp(1, i32::MAX as u128) as i32
                }
            })
            .min()
    }
}

/// A reply message, unreferenced on drop.
struct DbusReply<'a> {
    d: &'a LibDbus,
    msg: *mut c_void,
}

impl Drop for DbusReply<'_> {
    fn drop(&mut self) {
        unsafe { (self.d.msg_unref)(self.msg) };
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CallError {
    /// No answer in time: the peer is busy (or blocked), so more calls now would only wait too.
    Timeout,
    /// The peer (or the bus) answered with this error name.
    Failed(String),
}

/// `org.freedesktop.DBus.Properties.<member>(args...)` with a bounded wait.
unsafe fn dbus_properties_call<'a>(
    d: &'a LibDbus,
    conn: *mut c_void,
    bus: &str,
    path: &str,
    member: &str,
    args: &[&str],
    timeout_ms: c_int,
) -> Result<DbusReply<'a>, CallError> {
    let fail = || CallError::Failed(String::new());
    let c_bus = CString::new(bus).map_err(|_| fail())?;
    let c_path = CString::new(path).map_err(|_| fail())?;
    let c_props = CString::new("org.freedesktop.DBus.Properties").map_err(|_| fail())?;
    let c_member = CString::new(member).map_err(|_| fail())?;
    let c_args: Vec<CString> = args
        .iter()
        .map(|a| CString::new(*a))
        .collect::<Result<_, _>>()
        .map_err(|_| fail())?;
    let msg = (d.msg_new_method_call)(
        c_bus.as_ptr(),
        c_path.as_ptr(),
        c_props.as_ptr(),
        c_member.as_ptr(),
    );
    if msg.is_null() {
        return Err(fail());
    }
    let mut it: DBusMessageIter = std::mem::zeroed();
    (d.iter_init_append)(msg, &mut it);
    for a in &c_args {
        let p = a.as_ptr();
        (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &p as *const _ as *const c_void);
    }
    let mut err: DBusError = std::mem::zeroed();
    (d.error_init)(&mut err);
    let reply = (d.conn_send_with_reply_block)(conn, msg, timeout_ms, &mut err);
    (d.msg_unref)(msg);
    if (d.error_is_set)(&err) != 0 || reply.is_null() {
        let name = if err.name.is_null() {
            String::new()
        } else {
            CStr::from_ptr(err.name).to_string_lossy().into_owned()
        };
        (d.error_free)(&mut err);
        if !reply.is_null() {
            (d.msg_unref)(reply);
        }
        return Err(match name.as_str() {
            "" | "org.freedesktop.DBus.Error.NoReply"
            | "org.freedesktop.DBus.Error.Timeout"
            | "org.freedesktop.DBus.Error.TimedOut" => CallError::Timeout,
            _ => CallError::Failed(name),
        });
    }
    Ok(DbusReply { d, msg: reply })
}

/// Read an `a(iiay)` array the iterator points at.
unsafe fn iter_read_pixmaps(d: &LibDbus, it: &mut DBusMessageIter) -> Vec<RawPixmap> {
    let mut out = Vec::new();
    if (d.iter_get_arg_type)(it) != DBUS_TYPE_ARRAY {
        return out;
    }
    let mut ait: DBusMessageIter = std::mem::zeroed();
    (d.iter_recurse)(it, &mut ait);
    while (d.iter_get_arg_type)(&mut ait) == DBUS_TYPE_STRUCT && out.len() < 32 {
        let mut sit: DBusMessageIter = std::mem::zeroed();
        (d.iter_recurse)(&mut ait, &mut sit);
        let mut w: i32 = 0;
        let mut h: i32 = 0;
        if (d.iter_get_arg_type)(&mut sit) == DBUS_TYPE_INT32 {
            (d.iter_get_basic)(&mut sit, &mut w as *mut _ as *mut c_void);
            (d.iter_next)(&mut sit);
        }
        if (d.iter_get_arg_type)(&mut sit) == DBUS_TYPE_INT32 {
            (d.iter_get_basic)(&mut sit, &mut h as *mut _ as *mut c_void);
            (d.iter_next)(&mut sit);
        }
        if (1..=512).contains(&w)
            && (1..=512).contains(&h)
            && (d.iter_get_arg_type)(&mut sit) == DBUS_TYPE_ARRAY
        {
            let mut bit: DBusMessageIter = std::mem::zeroed();
            (d.iter_recurse)(&mut sit, &mut bit);
            if (d.iter_get_arg_type)(&mut bit) == DBUS_TYPE_BYTE {
                let mut ptr: *const u8 = std::ptr::null();
                let mut n: c_int = 0;
                (d.iter_get_fixed_array)(&mut bit, &mut ptr as *mut _ as *mut c_void, &mut n);
                let expected = (w as usize) * (h as usize) * 4;
                if !ptr.is_null() && n >= 0 && n as usize >= expected {
                    out.push(RawPixmap {
                        w,
                        h,
                        argb: std::slice::from_raw_parts(ptr, expected).to_vec(),
                    });
                }
            }
        }
        if (d.iter_next)(&mut ait) == 0 {
            break;
        }
    }
    out
}

/// Read the `(sa(iiay)ss)` tooltip struct the iterator points at.
unsafe fn iter_read_tooltip(d: &LibDbus, it: &mut DBusMessageIter) -> Option<RawToolTip> {
    if (d.iter_get_arg_type)(it) != DBUS_TYPE_STRUCT {
        return None;
    }
    let mut sit: DBusMessageIter = std::mem::zeroed();
    (d.iter_recurse)(it, &mut sit);
    let mut tip = RawToolTip {
        icon_name: iter_read_string(d, &mut sit).unwrap_or_default(),
        ..RawToolTip::default()
    };
    if (d.iter_next)(&mut sit) == 0 {
        return Some(tip);
    }
    tip.pixmaps = iter_read_pixmaps(d, &mut sit);
    if (d.iter_next)(&mut sit) == 0 {
        return Some(tip);
    }
    tip.title = iter_read_string(d, &mut sit).unwrap_or_default();
    if (d.iter_next)(&mut sit) != 0 {
        tip.description = iter_read_string(d, &mut sit).unwrap_or_default();
    }
    Some(tip)
}

/// Store one property value (the iterator points inside its variant) into `props`.
unsafe fn read_sni_prop_value(
    d: &LibDbus,
    name: &str,
    vit: &mut DBusMessageIter,
    props: &mut SniProps,
) {
    match name {
        "Id" => props.id = iter_read_string(d, vit),
        "Title" => props.title = iter_read_string(d, vit),
        "Status" => props.status = iter_read_string(d, vit),
        "IconName" => props.icon_name = iter_read_string(d, vit),
        "IconThemePath" => props.icon_theme_path = iter_read_string(d, vit),
        "Menu" => props.menu = iter_read_string(d, vit),
        "ItemIsMenu" => {
            if (d.iter_get_arg_type)(vit) == DBUS_TYPE_BOOLEAN {
                let mut v: u32 = 0;
                (d.iter_get_basic)(vit, &mut v as *mut _ as *mut c_void);
                props.item_is_menu = Some(v != 0);
            }
        }
        "IconPixmap" => {
            if (d.iter_get_arg_type)(vit) == DBUS_TYPE_ARRAY {
                props.icon_pixmap = Some(iter_read_pixmaps(d, vit));
            }
        }
        "ToolTip" => props.tooltip = iter_read_tooltip(d, vit),
        _ => {}
    }
}

/// Parse a `GetAll` reply `a{sv}`.
unsafe fn parse_getall_reply(d: &LibDbus, reply: &DbusReply<'_>) -> SniProps {
    let mut props = SniProps::default();
    let mut rit: DBusMessageIter = std::mem::zeroed();
    if (d.iter_init)(reply.msg, &mut rit) == 0 || (d.iter_get_arg_type)(&mut rit) != DBUS_TYPE_ARRAY
    {
        return props;
    }
    let mut ait: DBusMessageIter = std::mem::zeroed();
    (d.iter_recurse)(&mut rit, &mut ait);
    while (d.iter_get_arg_type)(&mut ait) == DBUS_TYPE_DICT_ENTRY {
        let mut eit: DBusMessageIter = std::mem::zeroed();
        (d.iter_recurse)(&mut ait, &mut eit);
        if let Some(key) = iter_read_string(d, &mut eit) {
            if (d.iter_next)(&mut eit) != 0 && (d.iter_get_arg_type)(&mut eit) == DBUS_TYPE_VARIANT
            {
                let mut vit: DBusMessageIter = std::mem::zeroed();
                (d.iter_recurse)(&mut eit, &mut vit);
                read_sni_prop_value(d, &key, &mut vit, &mut props);
            }
        }
        if (d.iter_next)(&mut ait) == 0 {
            break;
        }
    }
    props
}

/// Read every SNI property of an item: one `GetAll` round-trip, falling back to one `Get` per
/// property only when the item does not implement `GetAll`. A timeout ends the probe at once (a
/// busy item would only time out again); the retry queue asks again later.
unsafe fn probe_sni_props(d: &LibDbus, conn: *mut c_void, bus: &str, path: &str) -> SniProps {
    match dbus_properties_call(d, conn, bus, path, "GetAll", &[SNI_IFACE], SNI_GETALL_TIMEOUT_MS) {
        Ok(reply) => parse_getall_reply(d, &reply),
        Err(CallError::Timeout) => SniProps::default(),
        Err(CallError::Failed(name))
            if matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.NameHasNoOwner"
                    | "org.freedesktop.DBus.Error.UnknownObject"
                    | "org.freedesktop.DBus.Error.UnknownInterface"
                    | "org.freedesktop.DBus.Error.Disconnected"
            ) =>
        {
            // Not exported yet (or gone): per-property calls would fail the same way.
            SniProps::default()
        }
        Err(CallError::Failed(_)) => {
            let mut props = SniProps::default();
            for prop in SNI_PROBE_PROPS {
                if props.has(prop) {
                    continue;
                }
                match dbus_properties_call(
                    d,
                    conn,
                    bus,
                    path,
                    "Get",
                    &[SNI_IFACE, prop],
                    SNI_GET_TIMEOUT_MS,
                ) {
                    Ok(reply) => {
                        let mut rit: DBusMessageIter = std::mem::zeroed();
                        if (d.iter_init)(reply.msg, &mut rit) != 0
                            && (d.iter_get_arg_type)(&mut rit) == DBUS_TYPE_VARIANT
                        {
                            let mut vit: DBusMessageIter = std::mem::zeroed();
                            (d.iter_recurse)(&mut rit, &mut vit);
                            read_sni_prop_value(d, prop, &mut vit, &mut props);
                        }
                    }
                    Err(CallError::Timeout) => break,
                    Err(CallError::Failed(_)) => {}
                }
            }
            props
        }
    }
}

unsafe fn dbus_get_prop_u32(
    d: &LibDbus,
    conn: *mut c_void,
    bus: &str,
    path: &str,
    iface: &str,
    prop: &str,
) -> Option<u32> {
    let c_bus = CString::new(bus).ok()?;
    let c_path = CString::new(path).ok()?;
    let c_props = CString::new("org.freedesktop.DBus.Properties").ok()?;
    let c_get = CString::new("Get").ok()?;
    let msg = (d.msg_new_method_call)(
        c_bus.as_ptr(),
        c_path.as_ptr(),
        c_props.as_ptr(),
        c_get.as_ptr(),
    );
    if msg.is_null() {
        return None;
    }
    let mut it: DBusMessageIter = std::mem::zeroed();
    (d.iter_init_append)(msg, &mut it);
    let c_iface = CString::new(iface).ok()?;
    let c_prop = CString::new(prop).ok()?;
    let p_iface = c_iface.as_ptr();
    let p_prop = c_prop.as_ptr();
    (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &p_iface as *const _ as *const c_void);
    (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &p_prop as *const _ as *const c_void);

    let mut err: DBusError = std::mem::zeroed();
    (d.error_init)(&mut err);
    let reply = (d.conn_send_with_reply_block)(conn, msg, 250, &mut err);
    (d.msg_unref)(msg);
    if (d.error_is_set)(&err) != 0 || reply.is_null() {
        (d.error_free)(&mut err);
        if !reply.is_null() {
            (d.msg_unref)(reply);
        }
        return None;
    }
    let mut rit: DBusMessageIter = std::mem::zeroed();
    let mut out = None;
    if (d.iter_init)(reply, &mut rit) != 0 && (d.iter_get_arg_type)(&mut rit) == DBUS_TYPE_VARIANT {
        let mut vit: DBusMessageIter = std::mem::zeroed();
        (d.iter_recurse)(&mut rit, &mut vit);
        let t = (d.iter_get_arg_type)(&mut vit);
        if t == DBUS_TYPE_UINT32 {
            let mut v: u32 = 0;
            (d.iter_get_basic)(&mut vit, &mut v as *mut _ as *mut c_void);
            out = Some(v);
        } else if t == DBUS_TYPE_INT32 {
            let mut v: i32 = 0;
            (d.iter_get_basic)(&mut vit, &mut v as *mut _ as *mut c_void);
            out = Some(v.max(0) as u32);
        }
    }
    (d.msg_unref)(reply);
    out
}

/// Sort key for the pixmap sizes an item offers: sizes that cover `target_px` first, then closest.
fn pixmap_rank(w: u32, h: u32, target_px: u32) -> (bool, u32) {
    (w < target_px || h < target_px, w.abs_diff(target_px))
}

/// Shrink oversized pixmaps once, but keep undersized ones at their native size so the painter
/// can still tell they are low-res and prefer a sharp themed icon over upscaling.
fn stored_pixmap(rgba: Vec<u8>, w: u32, h: u32, target_px: u32) -> IconRgba {
    if w < target_px || h < target_px {
        IconRgba { w, h, rgba }
    } else {
        scale_rgba(&rgba, w, h, target_px)
    }
}

unsafe fn dbus_get_name_owner(d: &LibDbus, conn: *mut c_void, bus: &str) -> String {
    if bus.starts_with(':') || bus.is_empty() {
        return bus.to_string();
    }
    let Ok(c_dest) = CString::new("org.freedesktop.DBus") else {
        return bus.to_string();
    };
    let Ok(c_path) = CString::new("/org/freedesktop/DBus") else {
        return bus.to_string();
    };
    let Ok(c_meth) = CString::new("GetNameOwner") else {
        return bus.to_string();
    };
    let Ok(c_bus) = CString::new(bus) else {
        return bus.to_string();
    };
    let msg = (d.msg_new_method_call)(
        c_dest.as_ptr(),
        c_path.as_ptr(),
        c_dest.as_ptr(),
        c_meth.as_ptr(),
    );
    if msg.is_null() {
        return bus.to_string();
    }
    let mut it: DBusMessageIter = std::mem::zeroed();
    (d.iter_init_append)(msg, &mut it);
    let p_bus = c_bus.as_ptr();
    (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &p_bus as *const _ as *const c_void);
    let mut err: DBusError = std::mem::zeroed();
    (d.error_init)(&mut err);
    let reply = (d.conn_send_with_reply_block)(conn, msg, 250, &mut err);
    (d.msg_unref)(msg);
    if (d.error_is_set)(&err) != 0 || reply.is_null() {
        (d.error_free)(&mut err);
        if !reply.is_null() {
            (d.msg_unref)(reply);
        }
        return bus.to_string();
    }
    let mut rit: DBusMessageIter = std::mem::zeroed();
    let owner = if (d.iter_init)(reply, &mut rit) != 0 {
        iter_read_string(d, &mut rit).unwrap_or_else(|| bus.to_string())
    } else {
        bus.to_string()
    };
    (d.msg_unref)(reply);
    owner
}

unsafe fn dbus_get_connection_pid(d: &LibDbus, conn: *mut c_void, bus: &str) -> u32 {
    let Ok(c_dest) = CString::new("org.freedesktop.DBus") else { return 0 };
    let Ok(c_path) = CString::new("/org/freedesktop/DBus") else { return 0 };
    let Ok(c_meth) = CString::new("GetConnectionUnixProcessID") else { return 0 };
    let Ok(c_bus) = CString::new(bus) else { return 0 };
    let msg = (d.msg_new_method_call)(c_dest.as_ptr(), c_path.as_ptr(), c_dest.as_ptr(), c_meth.as_ptr());
    if msg.is_null() {
        return 0;
    }
    let mut it: DBusMessageIter = std::mem::zeroed();
    (d.iter_init_append)(msg, &mut it);
    let p_bus = c_bus.as_ptr();
    (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &p_bus as *const _ as *const c_void);
    let mut err: DBusError = std::mem::zeroed();
    (d.error_init)(&mut err);
    let reply = (d.conn_send_with_reply_block)(conn, msg, 250, &mut err);
    (d.msg_unref)(msg);
    if (d.error_is_set)(&err) != 0 || reply.is_null() {
        (d.error_free)(&mut err);
        if !reply.is_null() {
            (d.msg_unref)(reply);
        }
        return 0;
    }
    let mut rit: DBusMessageIter = std::mem::zeroed();
    let mut pid = 0u32;
    if (d.iter_init)(reply, &mut rit) != 0 && (d.iter_get_arg_type)(&mut rit) == DBUS_TYPE_UINT32 {
        (d.iter_get_basic)(&mut rit, &mut pid as *mut _ as *mut c_void);
    }
    (d.msg_unref)(reply);
    pid
}

pub fn normalize_menu_path(raw: Option<String>) -> Option<String> {
    let s = raw?.trim().to_string();
    if s.is_empty()
        || s == "/"
        || !s.starts_with('/')
        || s.eq_ignore_ascii_case("/NO_DBUSMENU")
    {
        return None;
    }
    Some(s)
}

/// Strip single GTK/Qt mnemonic underscores while preserving escaped `\_\_` -> `_`.
pub fn strip_mnemonic(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_' {
            if chars.peek() == Some(&'_') {
                chars.next();
                out.push('_');
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RawMenuProp {
    Bool(bool),
    Int(i32),
    Str(String),
}

#[derive(Debug, Clone)]
pub(crate) struct RawDbusMenuNode {
    pub id: i32,
    pub props: HashMap<String, RawMenuProp>,
    pub children: Vec<RawDbusMenuNode>,
}

fn cleanup_separators(items: Vec<DbusMenuItem>) -> Vec<DbusMenuItem> {
    let mut out: Vec<DbusMenuItem> = Vec::with_capacity(items.len());
    for item in items {
        if item.is_separator && (out.is_empty() || out.last().is_some_and(|prev| prev.is_separator)) {
            continue;
        }
        out.push(item);
    }
    while out.last().is_some_and(|last| last.is_separator) {
        out.pop();
    }
    out
}

pub(crate) fn parse_dbusmenu_layout(root: &RawDbusMenuNode) -> Vec<DbusMenuItem> {
    parse_dbusmenu_children(&root.children)
}

fn parse_dbusmenu_children(nodes: &[RawDbusMenuNode]) -> Vec<DbusMenuItem> {
    let mut out = Vec::with_capacity(nodes.len());
    for node in nodes {
        if matches!(node.props.get("visible"), Some(RawMenuProp::Bool(false))) {
            continue;
        }
        let is_separator =
            matches!(node.props.get("type"), Some(RawMenuProp::Str(t)) if t == "separator");
        if is_separator {
            out.push(DbusMenuItem {
                id: node.id,
                label: String::new(),
                enabled: false,
                is_separator: true,
                checked: None,
                children: Vec::new(),
            });
            continue;
        }
        let label = match node.props.get("label") {
            Some(RawMenuProp::Str(s)) => strip_mnemonic(s),
            _ => String::new(),
        };
        let enabled = !matches!(node.props.get("enabled"), Some(RawMenuProp::Bool(false)));
        let checked = match node.props.get("toggle-type") {
            Some(RawMenuProp::Str(t)) if t == "checkmark" || t == "radio" => {
                let state = match node.props.get("toggle-state") {
                    Some(RawMenuProp::Int(v)) => *v == 1,
                    _ => false,
                };
                Some(state)
            }
            _ => None,
        };
        let children = parse_dbusmenu_children(&node.children);
        if label.trim().is_empty() && children.is_empty() {
            continue;
        }
        out.push(DbusMenuItem {
            id: node.id,
            label,
            enabled,
            is_separator: false,
            checked,
            children,
        });
    }
    cleanup_separators(out)
}

unsafe fn iter_read_menu_prop(d: &LibDbus, vit: &mut DBusMessageIter) -> Option<RawMenuProp> {
    match (d.iter_get_arg_type)(vit) {
        DBUS_TYPE_BOOLEAN => {
            let mut v: u32 = 0;
            (d.iter_get_basic)(vit, &mut v as *mut _ as *mut c_void);
            Some(RawMenuProp::Bool(v != 0))
        }
        DBUS_TYPE_INT32 => {
            let mut v: i32 = 0;
            (d.iter_get_basic)(vit, &mut v as *mut _ as *mut c_void);
            Some(RawMenuProp::Int(v))
        }
        DBUS_TYPE_UINT32 => {
            let mut v: u32 = 0;
            (d.iter_get_basic)(vit, &mut v as *mut _ as *mut c_void);
            Some(RawMenuProp::Int(v as i32))
        }
        DBUS_TYPE_STRING | DBUS_TYPE_OBJECT_PATH => iter_read_string(d, vit).map(RawMenuProp::Str),
        _ => None,
    }
}

unsafe fn read_raw_dbusmenu_node(
    d: &LibDbus,
    it: &mut DBusMessageIter,
    depth: usize,
) -> Option<RawDbusMenuNode> {
    if depth > 8 || (d.iter_get_arg_type)(it) != DBUS_TYPE_STRUCT {
        return None;
    }
    let mut sit: DBusMessageIter = std::mem::zeroed();
    (d.iter_recurse)(it, &mut sit);

    if (d.iter_get_arg_type)(&mut sit) != DBUS_TYPE_INT32 {
        return None;
    }
    let mut id: i32 = 0;
    (d.iter_get_basic)(&mut sit, &mut id as *mut _ as *mut c_void);

    let mut props = HashMap::new();
    let mut children = Vec::new();

    if (d.iter_next)(&mut sit) != 0 && (d.iter_get_arg_type)(&mut sit) == DBUS_TYPE_ARRAY {
        let mut pit: DBusMessageIter = std::mem::zeroed();
        (d.iter_recurse)(&mut sit, &mut pit);
        while (d.iter_get_arg_type)(&mut pit) == DBUS_TYPE_DICT_ENTRY {
            let mut dit: DBusMessageIter = std::mem::zeroed();
            (d.iter_recurse)(&mut pit, &mut dit);
            if let Some(key) = iter_read_string(d, &mut dit) {
                if (d.iter_next)(&mut dit) != 0
                    && (d.iter_get_arg_type)(&mut dit) == DBUS_TYPE_VARIANT
                {
                    let mut vit: DBusMessageIter = std::mem::zeroed();
                    (d.iter_recurse)(&mut dit, &mut vit);
                    if let Some(val) = iter_read_menu_prop(d, &mut vit) {
                        props.insert(key, val);
                    }
                }
            }
            if (d.iter_next)(&mut pit) == 0 {
                break;
            }
        }
    }

    if (d.iter_next)(&mut sit) != 0 && (d.iter_get_arg_type)(&mut sit) == DBUS_TYPE_ARRAY {
        let mut cit: DBusMessageIter = std::mem::zeroed();
        (d.iter_recurse)(&mut sit, &mut cit);
        loop {
            let ct = (d.iter_get_arg_type)(&mut cit);
            if ct == DBUS_TYPE_INVALID {
                break;
            }
            if ct == DBUS_TYPE_VARIANT {
                let mut vit: DBusMessageIter = std::mem::zeroed();
                (d.iter_recurse)(&mut cit, &mut vit);
                if let Some(child) = read_raw_dbusmenu_node(d, &mut vit, depth + 1) {
                    children.push(child);
                }
            } else if ct == DBUS_TYPE_STRUCT {
                if let Some(child) = read_raw_dbusmenu_node(d, &mut cit, depth + 1) {
                    children.push(child);
                }
            }
            if (d.iter_next)(&mut cit) == 0 {
                break;
            }
        }
    }

    Some(RawDbusMenuNode {
        id,
        props,
        children,
    })
}

unsafe fn dbus_about_to_show(
    d: &LibDbus,
    conn: *mut c_void,
    bus: &str,
    menu_path: &str,
    id: i32,
) {
    let (Ok(cb), Ok(cp), Ok(ci), Ok(cm)) = (
        CString::new(bus),
        CString::new(menu_path),
        CString::new("com.canonical.dbusmenu"),
        CString::new("AboutToShow"),
    ) else {
        return;
    };
    let msg = (d.msg_new_method_call)(cb.as_ptr(), cp.as_ptr(), ci.as_ptr(), cm.as_ptr());
    if msg.is_null() {
        return;
    }
    let mut it: DBusMessageIter = std::mem::zeroed();
    (d.iter_init_append)(msg, &mut it);
    (d.iter_append_basic)(&mut it, DBUS_TYPE_INT32, &id as *const _ as *const c_void);

    let mut err: DBusError = std::mem::zeroed();
    (d.error_init)(&mut err);
    let reply = (d.conn_send_with_reply_block)(conn, msg, 150, &mut err);
    (d.msg_unref)(msg);
    (d.error_free)(&mut err);
    if !reply.is_null() {
        (d.msg_unref)(reply);
    }
}

unsafe fn dbus_get_layout_raw(
    d: &LibDbus,
    conn: *mut c_void,
    bus: &str,
    menu_path: &str,
    parent_id: i32,
    recursion_depth: i32,
) -> Result<RawDbusMenuNode, String> {
    let cb = CString::new(bus).map_err(|_| "invalid bus name".to_string())?;
    let cp = CString::new(menu_path).map_err(|_| "invalid menu path".to_string())?;
    let ci = CString::new("com.canonical.dbusmenu").unwrap();
    let cm = CString::new("GetLayout").unwrap();
    let msg = (d.msg_new_method_call)(cb.as_ptr(), cp.as_ptr(), ci.as_ptr(), cm.as_ptr());
    if msg.is_null() {
        return Err("dbus_message_new_method_call failed".into());
    }
    let mut it: DBusMessageIter = std::mem::zeroed();
    (d.iter_init_append)(msg, &mut it);
    (d.iter_append_basic)(
        &mut it,
        DBUS_TYPE_INT32,
        &parent_id as *const _ as *const c_void,
    );
    (d.iter_append_basic)(
        &mut it,
        DBUS_TYPE_INT32,
        &recursion_depth as *const _ as *const c_void,
    );
    let c_s = CString::new("s").unwrap();
    let mut ait: DBusMessageIter = std::mem::zeroed();
    (d.iter_open_container)(&mut it, DBUS_TYPE_ARRAY, c_s.as_ptr(), &mut ait);
    (d.iter_close_container)(&mut it, &mut ait);

    let mut err: DBusError = std::mem::zeroed();
    (d.error_init)(&mut err);
    let reply = (d.conn_send_with_reply_block)(conn, msg, 350, &mut err);
    (d.msg_unref)(msg);
    if (d.error_is_set)(&err) != 0 || reply.is_null() {
        let emsg = if !err.message.is_null() {
            CStr::from_ptr(err.message).to_string_lossy().into_owned()
        } else if !err.name.is_null() {
            CStr::from_ptr(err.name).to_string_lossy().into_owned()
        } else {
            "GetLayout failed".into()
        };
        (d.error_free)(&mut err);
        if !reply.is_null() {
            (d.msg_unref)(reply);
        }
        return Err(emsg);
    }

    let mut rit: DBusMessageIter = std::mem::zeroed();
    let parsed = if (d.iter_init)(reply, &mut rit) != 0
        && (d.iter_get_arg_type)(&mut rit) == DBUS_TYPE_UINT32
        && (d.iter_next)(&mut rit) != 0
    {
        read_raw_dbusmenu_node(d, &mut rit, 0)
    } else {
        None
    };
    (d.msg_unref)(reply);
    parsed.ok_or_else(|| "unexpected GetLayout reply structure".into())
}

unsafe fn dbus_fetch_menu_on_conn(
    d: &LibDbus,
    conn: *mut c_void,
    bus: &str,
    menu_path: &str,
) -> Result<Vec<DbusMenuItem>, String> {
    dbus_about_to_show(d, conn, bus, menu_path, 0);
    let mut root = dbus_get_layout_raw(d, conn, bus, menu_path, 0, 2)?;
    // Hydrate lazily-populated submenus (some GTK/AppIndicator/Electron apps leave children empty
    // until AboutToShow(child_id) is called).
    let mut hydrated = 0usize;
    for child in &mut root.children {
        if hydrated >= 6 {
            break;
        }
        let visible = !matches!(child.props.get("visible"), Some(RawMenuProp::Bool(false)));
        let wants_sub = matches!(
            child.props.get("children-display"),
            Some(RawMenuProp::Str(s)) if s == "submenu"
        );
        if visible && wants_sub && child.children.is_empty() {
            hydrated += 1;
            dbus_about_to_show(d, conn, bus, menu_path, child.id);
            if let Ok(sub_root) = dbus_get_layout_raw(d, conn, bus, menu_path, child.id, 1) {
                child.children = sub_root.children;
            }
        }
    }
    Ok(parse_dbusmenu_layout(&root))
}

/// Fetch and parse a `com.canonical.dbusmenu` layout over the session D-Bus with short bounded
/// timeouts (never hangs the UI thread).
pub fn fetch_dbus_menu(bus: &str, menu_path: &str) -> Result<Vec<DbusMenuItem>, String> {
    unsafe {
        let d = LibDbus::load().ok_or_else(|| "libdbus-1.so.3 unavailable".to_string())?;
        let mut err: DBusError = std::mem::zeroed();
        (d.error_init)(&mut err);
        let conn = (d.bus_get_private)(DBUS_BUS_SESSION, &mut err);
        if conn.is_null() || (d.error_is_set)(&err) != 0 {
            (d.error_free)(&mut err);
            if !conn.is_null() {
                (d.conn_close)(conn);
                (d.conn_unref)(conn);
            }
            return Err("session bus connection failed".into());
        }
        (d.conn_set_exit)(conn, 0);
        let res = dbus_fetch_menu_on_conn(&d, conn, bus, menu_path);
        (d.conn_close)(conn);
        (d.conn_unref)(conn);
        res
    }
}

unsafe fn dbus_activate_menu_item_on_conn(
    d: &LibDbus,
    conn: *mut c_void,
    bus: &str,
    menu_path: &str,
    id: i32,
) {
    let (Ok(cb), Ok(cp), Ok(ci), Ok(cm), Ok(cev), Ok(cs), Ok(cempty)) = (
        CString::new(bus),
        CString::new(menu_path),
        CString::new("com.canonical.dbusmenu"),
        CString::new("Event"),
        CString::new("clicked"),
        CString::new("s"),
        CString::new(""),
    ) else {
        return;
    };
    let m = (d.msg_new_method_call)(cb.as_ptr(), cp.as_ptr(), ci.as_ptr(), cm.as_ptr());
    if m.is_null() {
        return;
    }
    let mut it: DBusMessageIter = std::mem::zeroed();
    (d.iter_init_append)(m, &mut it);
    let p_ev = cev.as_ptr();
    let p_empty = cempty.as_ptr();
    let ts: u32 = 0;
    (d.iter_append_basic)(&mut it, DBUS_TYPE_INT32, &id as *const _ as *const c_void);
    (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &p_ev as *const _ as *const c_void);
    let mut vit: DBusMessageIter = std::mem::zeroed();
    (d.iter_open_container)(&mut it, DBUS_TYPE_VARIANT, cs.as_ptr(), &mut vit);
    (d.iter_append_basic)(
        &mut vit,
        DBUS_TYPE_STRING,
        &p_empty as *const _ as *const c_void,
    );
    (d.iter_close_container)(&mut it, &mut vit);
    (d.iter_append_basic)(&mut it, DBUS_TYPE_UINT32, &ts as *const _ as *const c_void);
    (d.conn_send)(conn, m, std::ptr::null_mut());
    (d.msg_unref)(m);
}

/// Synchronously call `org.kde.StatusNotifierItem.Activate(x, y)` with a short 250 ms timeout so
/// callers can detect `UnknownMethod` / unsupported errors (common on Ayatana/AppIndicator icons)
/// and fall back to opening the `dbusmenu` popup.
pub fn try_sni_activate(bus: &str, path: &str, x: i32, y: i32) -> ActivateResult {
    unsafe {
        let Some(d) = LibDbus::load() else {
            return ActivateResult::TimedOut;
        };
        let mut err: DBusError = std::mem::zeroed();
        (d.error_init)(&mut err);
        let conn = (d.bus_get_private)(DBUS_BUS_SESSION, &mut err);
        if conn.is_null() || (d.error_is_set)(&err) != 0 {
            (d.error_free)(&mut err);
            if !conn.is_null() {
                (d.conn_close)(conn);
                (d.conn_unref)(conn);
            }
            return ActivateResult::TimedOut;
        }
        (d.conn_set_exit)(conn, 0);

        let res = match (
            CString::new(bus),
            CString::new(path),
            CString::new("org.kde.StatusNotifierItem"),
            CString::new("Activate"),
        ) {
            (Ok(cb), Ok(cp), Ok(ci), Ok(cm)) => {
                let m = (d.msg_new_method_call)(cb.as_ptr(), cp.as_ptr(), ci.as_ptr(), cm.as_ptr());
                if m.is_null() {
                    ActivateResult::TimedOut
                } else {
                    let mut it: DBusMessageIter = std::mem::zeroed();
                    (d.iter_init_append)(m, &mut it);
                    (d.iter_append_basic)(&mut it, DBUS_TYPE_INT32, &x as *const _ as *const c_void);
                    (d.iter_append_basic)(&mut it, DBUS_TYPE_INT32, &y as *const _ as *const c_void);
                    let mut rerr: DBusError = std::mem::zeroed();
                    (d.error_init)(&mut rerr);
                    let reply = (d.conn_send_with_reply_block)(conn, m, 250, &mut rerr);
                    (d.msg_unref)(m);
                    if (d.error_is_set)(&rerr) != 0 {
                        let name = if !rerr.name.is_null() {
                            CStr::from_ptr(rerr.name).to_string_lossy().into_owned()
                        } else {
                            String::new()
                        };
                        (d.error_free)(&mut rerr);
                        if !reply.is_null() {
                            (d.msg_unref)(reply);
                        }
                        if name == "org.freedesktop.DBus.Error.NoReply"
                            || name == "org.freedesktop.DBus.Error.Timeout"
                        {
                            ActivateResult::TimedOut
                        } else {
                            ActivateResult::Unsupported(name)
                        }
                    } else if reply.is_null() {
                        ActivateResult::TimedOut
                    } else {
                        (d.msg_unref)(reply);
                        ActivateResult::Ok
                    }
                }
            }
            _ => ActivateResult::TimedOut,
        };

        (d.conn_close)(conn);
        (d.conn_unref)(conn);
        res
    }
}

/// Probe a newly registered item. Whatever it does not answer yet keeps the fallback look (bus
/// name, no icon); the retry queue and its change signals fill that in later.
unsafe fn fetch_sni_item(d: &LibDbus, conn: *mut c_void, full: &str, target_px: u32) -> SniItem {
    let mut item = fallback_sni_item(full);
    let props = probe_sni_props(d, conn, &item.bus, &item.path);
    apply_sni_props(&mut item, &props, target_px);
    item.pid = dbus_get_connection_pid(d, conn, &item.bus);
    item
}

unsafe fn run_dbus_worker(
    shared: Arc<Mutex<SharedState>>,
    stop: Arc<AtomicBool>,
    wake_tx: c_int,
    cmd_wake_rx: c_int,
    target_icon_px: u32,
    address: Option<String>,
) {
    let Some(d) = LibDbus::load() else { return };
    let mut err: DBusError = std::mem::zeroed();
    (d.error_init)(&mut err);
    let conn = match address.as_deref().map(CString::new) {
        None => (d.bus_get_private)(DBUS_BUS_SESSION, &mut err),
        Some(Err(_)) => return,
        Some(Ok(c_addr)) => {
            let c = (d.conn_open_private)(c_addr.as_ptr(), &mut err);
            if !c.is_null() && (d.error_is_set)(&err) == 0 && (d.bus_register)(c, &mut err) == 0 {
                (d.conn_close)(c);
                (d.conn_unref)(c);
                std::ptr::null_mut()
            } else {
                c
            }
        }
    };
    if conn.is_null() || (d.error_is_set)(&err) != 0 {
        (d.error_free)(&mut err);
        if !conn.is_null() {
            (d.conn_close)(conn);
            (d.conn_unref)(conn);
        }
        return;
    }
    (d.conn_set_exit)(conn, 0);

    let c_watcher = CString::new("org.kde.StatusNotifierWatcher").unwrap();
    let c_wpath = CString::new("/StatusNotifierWatcher").unwrap();
    let c_props = CString::new("org.freedesktop.DBus.Properties").unwrap();
    let c_reg_item = CString::new("RegisterStatusNotifierItem").unwrap();
    let c_reg_host = CString::new("RegisterStatusNotifierHost").unwrap();
    let c_get = CString::new("Get").unwrap();
    let c_dbus_iface = CString::new("org.freedesktop.DBus").unwrap();
    let c_noc = CString::new("NameOwnerChanged").unwrap();
    let c_sig_reg = CString::new("StatusNotifierItemRegistered").unwrap();
    let c_sig_unreg = CString::new("StatusNotifierItemUnregistered").unwrap();
    let c_ac_bus = CString::new("io.github.nfuaos.ActionCenter1").unwrap();
    let c_ac_path = CString::new("/io/github/nfuaos/ActionCenter1").unwrap();
    let c_props_changed = CString::new("PropertiesChanged").unwrap();
    let c_sni_iface = CString::new("org.kde.StatusNotifierItem").unwrap();
    let c_sig_new_icon = CString::new("NewIcon").unwrap();
    let c_sig_new_attn = CString::new("NewAttentionIcon").unwrap();
    let c_sig_new_overlay = CString::new("NewOverlayIcon").unwrap();
    let c_sig_new_title = CString::new("NewTitle").unwrap();
    let c_sig_new_tip = CString::new("NewToolTip").unwrap();
    let c_sig_new_status = CString::new("NewStatus").unwrap();

    let req_rc = (d.bus_request_name)(conn, c_watcher.as_ptr(), DBUS_NAME_FLAG_DO_NOT_QUEUE, &mut err);
    (d.error_free)(&mut err);
    let own_watcher = req_rc == DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER
        || req_rc == DBUS_REQUEST_NAME_REPLY_ALREADY_OWNER;

    let add_match = |rule: &str| {
        if let Ok(cr) = CString::new(rule) {
            let mut e: DBusError = std::mem::zeroed();
            (d.error_init)(&mut e);
            (d.bus_add_match)(conn, cr.as_ptr(), &mut e);
            (d.error_free)(&mut e);
        }
    };
    add_match("type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged'");
    add_match("type='signal',interface='org.kde.StatusNotifierWatcher'");
    add_match("type='signal',interface='org.kde.StatusNotifierItem'");
    add_match(
        "type='signal',interface='org.freedesktop.DBus.Properties',path='/io/github/nfuaos/ActionCenter1'",
    );

    let mut items_map: HashMap<String, SniItem> = HashMap::new();
    let mut owner_by_key: HashMap<String, String> = HashMap::new();
    let mut item_order: Vec<String> = Vec::new();
    let mut retry = SniRetryQueue::default();
    let mut probes: u64 = 0;
    let mut published_stats = (0u64, 0usize);
    let mut unread = dbus_get_prop_u32(
        &d,
        conn,
        "io.github.nfuaos.ActionCenter1",
        "/io/github/nfuaos/ActionCenter1",
        "io.github.nfuaos.ActionCenter1",
        "Unseen",
    )
    .unwrap_or(0);

    if own_watcher {
        // Emit StatusNotifierHostRegistered
        let c_host_reg = CString::new("StatusNotifierHostRegistered").unwrap();
        let sig = (d.msg_new_signal)(c_wpath.as_ptr(), c_watcher.as_ptr(), c_host_reg.as_ptr());
        if !sig.is_null() {
            (d.conn_send)(conn, sig, std::ptr::null_mut());
            (d.msg_unref)(sig);
        }
    } else {
        // Register as host and query existing items from external watcher
        let uname = (d.bus_get_unique_name)(conn);
        if !uname.is_null() {
            let msg = (d.msg_new_method_call)(
                c_watcher.as_ptr(),
                c_wpath.as_ptr(),
                c_watcher.as_ptr(),
                c_reg_host.as_ptr(),
            );
            if !msg.is_null() {
                let mut it: DBusMessageIter = std::mem::zeroed();
                (d.iter_init_append)(msg, &mut it);
                (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &uname as *const _ as *const c_void);
                (d.conn_send)(conn, msg, std::ptr::null_mut());
                (d.msg_unref)(msg);
            }
        }
        let qmsg = (d.msg_new_method_call)(
            c_watcher.as_ptr(),
            c_wpath.as_ptr(),
            c_props.as_ptr(),
            c_get.as_ptr(),
        );
        if !qmsg.is_null() {
            let mut it: DBusMessageIter = std::mem::zeroed();
            (d.iter_init_append)(qmsg, &mut it);
            let p_w = c_watcher.as_ptr();
            let c_p = CString::new("RegisteredStatusNotifierItems").unwrap();
            let p_p = c_p.as_ptr();
            (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &p_w as *const _ as *const c_void);
            (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &p_p as *const _ as *const c_void);
            let mut e: DBusError = std::mem::zeroed();
            (d.error_init)(&mut e);
            let rep = (d.conn_send_with_reply_block)(conn, qmsg, 400, &mut e);
            (d.msg_unref)(qmsg);
            if (d.error_is_set)(&e) == 0 && !rep.is_null() {
                let mut rit: DBusMessageIter = std::mem::zeroed();
                if (d.iter_init)(rep, &mut rit) != 0
                    && (d.iter_get_arg_type)(&mut rit) == DBUS_TYPE_VARIANT
                {
                    let mut vit: DBusMessageIter = std::mem::zeroed();
                    (d.iter_recurse)(&mut rit, &mut vit);
                    if (d.iter_get_arg_type)(&mut vit) == DBUS_TYPE_ARRAY {
                        let mut ait: DBusMessageIter = std::mem::zeroed();
                        (d.iter_recurse)(&mut vit, &mut ait);
                        while let Some(s) = iter_read_string(&d, &mut ait) {
                            let full = if s.contains('/') {
                                s
                            } else {
                                format!("{s}/StatusNotifierItem")
                            };
                            if let std::collections::hash_map::Entry::Vacant(e) = items_map.entry(full) {
                                let item = fetch_sni_item(&d, conn, e.key(), target_icon_px);
                                probes += 1;
                                retry.on_first_probe(e.key(), sni_item_needs_retry(&item), Instant::now());
                                let owner = dbus_get_name_owner(&d, conn, &item.bus);
                                owner_by_key.insert(e.key().clone(), owner);
                                item_order.push(e.key().clone());
                                e.insert(item);
                            }
                            (d.iter_next)(&mut ait);
                        }
                    }
                }
                (d.msg_unref)(rep);
            } else {
                (d.error_free)(&mut e);
                if !rep.is_null() {
                    (d.msg_unref)(rep);
                }
            }
        }
    }

    let publish = |items_map: &HashMap<String, SniItem>,
                   order: &[String],
                   unread: u32,
                   own: bool| {
        if let Ok(mut g) = shared.lock() {
            g.items = order
                .iter()
                .filter_map(|k| items_map.get(k).cloned())
                .collect();
            g.unread_count = unread;
            g.own_watcher = own;
        }
        notify_pipe(wake_tx);
    };

    publish(&items_map, &item_order, unread, own_watcher);
    (d.conn_flush)(conn);

    let mut dbus_fd: c_int = -1;
    let has_dbus_fd = d
        .conn_get_unix_fd
        .is_some_and(|f| f(conn, &mut dbus_fd) != 0 && dbus_fd >= 0);

    while !stop.load(Ordering::SeqCst) {
        drain_pipe(cmd_wake_rx);
        // Dispatch queued commands from main thread
        let pending_cmds: Vec<SniCommand> = if let Ok(mut g) = shared.lock() {
            std::mem::take(&mut g.commands)
        } else {
            Vec::new()
        };
        for cmd in pending_cmds {
            match cmd {
                SniCommand::Activate { ref bus, ref path, x, y }
                | SniCommand::SecondaryActivate { ref bus, ref path, x, y }
                | SniCommand::ContextMenu { ref bus, ref path, x, y } => {
                    let meth = match cmd {
                        SniCommand::Activate { .. } => "Activate",
                        SniCommand::SecondaryActivate { .. } => "SecondaryActivate",
                        _ => "ContextMenu",
                    };
                    if let (Ok(cb), Ok(cp), Ok(ci), Ok(cm)) = (
                        CString::new(bus.as_str()),
                        CString::new(path.as_str()),
                        CString::new("org.kde.StatusNotifierItem"),
                        CString::new(meth),
                    ) {
                        let m = (d.msg_new_method_call)(cb.as_ptr(), cp.as_ptr(), ci.as_ptr(), cm.as_ptr());
                        if !m.is_null() {
                            let mut it: DBusMessageIter = std::mem::zeroed();
                            (d.iter_init_append)(m, &mut it);
                            (d.iter_append_basic)(&mut it, DBUS_TYPE_INT32, &x as *const _ as *const c_void);
                            (d.iter_append_basic)(&mut it, DBUS_TYPE_INT32, &y as *const _ as *const c_void);
                            (d.conn_send)(conn, m, std::ptr::null_mut());
                            (d.msg_unref)(m);
                        }
                    }
                }
                SniCommand::DbusMenuClick {
                    bus,
                    menu_path,
                    id,
                } => {
                    dbus_activate_menu_item_on_conn(&d, conn, &bus, &menu_path, id);
                }
                SniCommand::Scroll {
                    bus,
                    path,
                    delta,
                    vertical,
                } => {
                    let orient = if vertical { "vertical" } else { "horizontal" };
                    if let (Ok(cb), Ok(cp), Ok(ci), Ok(cm), Ok(co)) = (
                        CString::new(bus),
                        CString::new(path),
                        CString::new("org.kde.StatusNotifierItem"),
                        CString::new("Scroll"),
                        CString::new(orient),
                    ) {
                        let m = (d.msg_new_method_call)(cb.as_ptr(), cp.as_ptr(), ci.as_ptr(), cm.as_ptr());
                        if !m.is_null() {
                            let mut it: DBusMessageIter = std::mem::zeroed();
                            (d.iter_init_append)(m, &mut it);
                            let po = co.as_ptr();
                            (d.iter_append_basic)(&mut it, DBUS_TYPE_INT32, &delta as *const _ as *const c_void);
                            (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &po as *const _ as *const c_void);
                            (d.conn_send)(conn, m, std::ptr::null_mut());
                            (d.msg_unref)(m);
                        }
                    }
                }
                SniCommand::ToggleActionCenter => {
                    let c_tog = CString::new("Toggle").unwrap();
                    let m = (d.msg_new_method_call)(
                        c_ac_bus.as_ptr(),
                        c_ac_path.as_ptr(),
                        c_ac_bus.as_ptr(),
                        c_tog.as_ptr(),
                    );
                    let mut ok = false;
                    if !m.is_null() {
                        let mut e: DBusError = std::mem::zeroed();
                        (d.error_init)(&mut e);
                        let rep = (d.conn_send_with_reply_block)(conn, m, 300, &mut e);
                        (d.msg_unref)(m);
                        if (d.error_is_set)(&e) == 0 && !rep.is_null() {
                            ok = true;
                        }
                        (d.error_free)(&mut e);
                        if !rep.is_null() {
                            (d.msg_unref)(rep);
                        }
                    }
                    if !ok {
                        let mut cmd = std::process::Command::new("nfua-actioncenter");
                        cmd.stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null());
                        let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
                    }
                }
            }
            (d.conn_flush)(conn);
        }

        if (d.conn_read_write)(conn, 0) == 0 {
            break;
        }
        let mut changed = false;
        loop {
            let msg = (d.conn_pop_message)(conn);
            if msg.is_null() {
                break;
            }
            let mtype = (d.msg_get_type)(msg);
            if mtype == DBUS_MESSAGE_TYPE_METHOD_CALL {
                if (d.msg_is_method_call)(msg, c_watcher.as_ptr(), c_reg_item.as_ptr()) != 0 {
                    let mut it: DBusMessageIter = std::mem::zeroed();
                    let sender_ptr = (d.msg_get_sender)(msg);
                    let sender = if sender_ptr.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(sender_ptr).to_string_lossy().into_owned()
                    };
                    let svc = if (d.iter_init)(msg, &mut it) != 0 {
                        iter_read_string(&d, &mut it)
                    } else {
                        None
                    };
                    // Answer before probing: many items block on this reply and serve no
                    // property call until it arrives, so probing first made every call time out
                    // and left the item with its bus name and no icon.
                    let rep = (d.msg_new_method_return)(msg);
                    if !rep.is_null() {
                        (d.conn_send)(conn, rep, std::ptr::null_mut());
                        (d.msg_unref)(rep);
                    }
                    (d.conn_flush)(conn);
                    if let Some(svc) = svc {
                        let full = if svc.starts_with('/') {
                            format!("{sender}{svc}")
                        } else if svc.starts_with(':') || svc.contains('.') {
                            format!("{svc}/StatusNotifierItem")
                        } else {
                            format!("{sender}/StatusNotifierItem")
                        };
                        if !items_map.contains_key(&full) && items_map.len() < 64 {
                            // Emit StatusNotifierItemRegistered signal
                            if let Ok(cf) = CString::new(full.as_str()) {
                                let sig = (d.msg_new_signal)(
                                    c_wpath.as_ptr(),
                                    c_watcher.as_ptr(),
                                    c_sig_reg.as_ptr(),
                                );
                                if !sig.is_null() {
                                    let mut sit: DBusMessageIter = std::mem::zeroed();
                                    (d.iter_init_append)(sig, &mut sit);
                                    let pf = cf.as_ptr();
                                    (d.iter_append_basic)(
                                        &mut sit,
                                        DBUS_TYPE_STRING,
                                        &pf as *const _ as *const c_void,
                                    );
                                    (d.conn_send)(conn, sig, std::ptr::null_mut());
                                    (d.msg_unref)(sig);
                                }
                            }
                            let item = fetch_sni_item(&d, conn, &full, target_icon_px);
                            probes += 1;
                            retry.on_first_probe(&full, sni_item_needs_retry(&item), Instant::now());
                            let owner = if !sender.is_empty() && item.bus != sender {
                                sender.clone()
                            } else {
                                dbus_get_name_owner(&d, conn, &item.bus)
                            };
                            owner_by_key.insert(full.clone(), owner);
                            item_order.push(full.clone());
                            items_map.insert(full, item);
                            changed = true;
                        }
                    }
                } else if (d.msg_is_method_call)(msg, c_watcher.as_ptr(), c_reg_host.as_ptr()) != 0
                {
                    let rep = (d.msg_new_method_return)(msg);
                    if !rep.is_null() {
                        (d.conn_send)(conn, rep, std::ptr::null_mut());
                        (d.msg_unref)(rep);
                    }
                } else if (d.msg_is_method_call)(msg, c_props.as_ptr(), c_get.as_ptr()) != 0 {
                    let mut it: DBusMessageIter = std::mem::zeroed();
                    let mut prop_name = String::new();
                    if (d.iter_init)(msg, &mut it) != 0 {
                        let _iface = iter_read_string(&d, &mut it);
                        if (d.iter_next)(&mut it) != 0 {
                            prop_name = iter_read_string(&d, &mut it).unwrap_or_default();
                        }
                    }
                    let rep = (d.msg_new_method_return)(msg);
                    if !rep.is_null() {
                        let mut rit: DBusMessageIter = std::mem::zeroed();
                        (d.iter_init_append)(rep, &mut rit);
                        let mut vit: DBusMessageIter = std::mem::zeroed();
                        if prop_name == "RegisteredStatusNotifierItems" {
                            let c_sig = CString::new("as").unwrap();
                            let c_s = CString::new("s").unwrap();
                            (d.iter_open_container)(&mut rit, DBUS_TYPE_VARIANT, c_sig.as_ptr(), &mut vit);
                            let mut ait: DBusMessageIter = std::mem::zeroed();
                            (d.iter_open_container)(&mut vit, DBUS_TYPE_ARRAY, c_s.as_ptr(), &mut ait);
                            for k in &item_order {
                                if let Ok(ck) = CString::new(k.as_str()) {
                                    let pk = ck.as_ptr();
                                    (d.iter_append_basic)(&mut ait, DBUS_TYPE_STRING, &pk as *const _ as *const c_void);
                                }
                            }
                            (d.iter_close_container)(&mut vit, &mut ait);
                            (d.iter_close_container)(&mut rit, &mut vit);
                        } else if prop_name == "IsStatusNotifierHostRegistered" {
                            let c_b = CString::new("b").unwrap();
                            (d.iter_open_container)(&mut rit, DBUS_TYPE_VARIANT, c_b.as_ptr(), &mut vit);
                            let yes: u32 = 1;
                            (d.iter_append_basic)(&mut vit, DBUS_TYPE_BOOLEAN, &yes as *const _ as *const c_void);
                            (d.iter_close_container)(&mut rit, &mut vit);
                        } else {
                            let c_i = CString::new("i").unwrap();
                            (d.iter_open_container)(&mut rit, DBUS_TYPE_VARIANT, c_i.as_ptr(), &mut vit);
                            let ver: i32 = 0;
                            (d.iter_append_basic)(&mut vit, DBUS_TYPE_INT32, &ver as *const _ as *const c_void);
                            (d.iter_close_container)(&mut rit, &mut vit);
                        }
                        (d.conn_send)(conn, rep, std::ptr::null_mut());
                        (d.msg_unref)(rep);
                    }
                }
            } else if mtype == DBUS_MESSAGE_TYPE_SIGNAL {
                if (d.msg_is_signal)(msg, c_dbus_iface.as_ptr(), c_noc.as_ptr()) != 0 {
                    let mut it: DBusMessageIter = std::mem::zeroed();
                    if (d.iter_init)(msg, &mut it) != 0 {
                        let name = iter_read_string(&d, &mut it).unwrap_or_default();
                        (d.iter_next)(&mut it);
                        let _old = iter_read_string(&d, &mut it).unwrap_or_default();
                        (d.iter_next)(&mut it);
                        let new_owner = iter_read_string(&d, &mut it).unwrap_or_default();
                        if new_owner.is_empty() && !name.is_empty() {
                            let before = item_order.len();
                            let gone: Vec<String> = item_order
                                .iter()
                                .filter(|k| {
                                    items_map.get(*k).map(|i| i.bus == name).unwrap_or(false)
                                        || owner_by_key.get(*k).map(|o| o == &name).unwrap_or(false)
                                })
                                .cloned()
                                .collect();
                            for k in gone {
                                items_map.remove(&k);
                                owner_by_key.remove(&k);
                                retry.forget(&k);
                                item_order.retain(|x| x != &k);
                                if own_watcher {
                                    if let Ok(ck) = CString::new(k) {
                                        let sig = (d.msg_new_signal)(
                                            c_wpath.as_ptr(),
                                            c_watcher.as_ptr(),
                                            c_sig_unreg.as_ptr(),
                                        );
                                        if !sig.is_null() {
                                            let mut sit: DBusMessageIter = std::mem::zeroed();
                                            (d.iter_init_append)(sig, &mut sit);
                                            let pk = ck.as_ptr();
                                            (d.iter_append_basic)(
                                                &mut sit,
                                                DBUS_TYPE_STRING,
                                                &pk as *const _ as *const c_void,
                                            );
                                            (d.conn_send)(conn, sig, std::ptr::null_mut());
                                            (d.msg_unref)(sig);
                                        }
                                    }
                                }
                            }
                            if item_order.len() != before {
                                changed = true;
                            }
                        }
                    }
                } else if !own_watcher
                    && (d.msg_is_signal)(msg, c_watcher.as_ptr(), c_sig_reg.as_ptr()) != 0
                {
                    let mut it: DBusMessageIter = std::mem::zeroed();
                    if (d.iter_init)(msg, &mut it) != 0 {
                        if let Some(s) = iter_read_string(&d, &mut it) {
                            let full = if s.contains('/') {
                                s
                            } else {
                                format!("{s}/StatusNotifierItem")
                            };
                            if let std::collections::hash_map::Entry::Vacant(e) = items_map.entry(full) {
                                let item = fetch_sni_item(&d, conn, e.key(), target_icon_px);
                                probes += 1;
                                retry.on_first_probe(e.key(), sni_item_needs_retry(&item), Instant::now());
                                let owner = dbus_get_name_owner(&d, conn, &item.bus);
                                owner_by_key.insert(e.key().clone(), owner);
                                item_order.push(e.key().clone());
                                e.insert(item);
                                changed = true;
                            }
                        }
                    }
                } else if !own_watcher
                    && (d.msg_is_signal)(msg, c_watcher.as_ptr(), c_sig_unreg.as_ptr()) != 0
                {
                    let mut it: DBusMessageIter = std::mem::zeroed();
                    if (d.iter_init)(msg, &mut it) != 0 {
                        if let Some(s) = iter_read_string(&d, &mut it) {
                            let full = if s.contains('/') {
                                s
                            } else {
                                format!("{s}/StatusNotifierItem")
                            };
                            if items_map.remove(&full).is_some() {
                                owner_by_key.remove(&full);
                                retry.forget(&full);
                                item_order.retain(|x| x != &full);
                                changed = true;
                            }
                        }
                    }
                } else if (d.msg_is_signal)(msg, c_sni_iface.as_ptr(), c_sig_new_icon.as_ptr()) != 0
                    || (d.msg_is_signal)(msg, c_sni_iface.as_ptr(), c_sig_new_attn.as_ptr()) != 0
                    || (d.msg_is_signal)(msg, c_sni_iface.as_ptr(), c_sig_new_overlay.as_ptr()) != 0
                    || (d.msg_is_signal)(msg, c_sni_iface.as_ptr(), c_sig_new_title.as_ptr()) != 0
                    || (d.msg_is_signal)(msg, c_sni_iface.as_ptr(), c_sig_new_tip.as_ptr()) != 0
                    || (d.msg_is_signal)(msg, c_sni_iface.as_ptr(), c_sig_new_status.as_ptr()) != 0
                {
                    let sender_ptr = (d.msg_get_sender)(msg);
                    let path_ptr = (d.msg_get_path)(msg);
                    let member_ptr = (d.msg_get_member)(msg);
                    let sender = if sender_ptr.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(sender_ptr).to_string_lossy().into_owned()
                    };
                    let sig_path = if path_ptr.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(path_ptr).to_string_lossy().into_owned()
                    };
                    let member = if member_ptr.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(member_ptr).to_string_lossy().into_owned()
                    };
                    if !sender.is_empty() {
                        let matched: Vec<String> = item_order
                            .iter()
                            .filter(|k| {
                                items_map.get(*k).is_some_and(|it| {
                                    let bus_match = it.bus == sender
                                        || owner_by_key
                                            .get(*k)
                                            .is_some_and(|o| o == &sender);
                                    let path_match =
                                        sig_path.is_empty() || it.path == sig_path;
                                    bus_match && path_match
                                })
                            })
                            .cloned()
                            .collect();
                        for key in matched {
                            let Some(it) = items_map.get_mut(&key) else { continue };
                            let before = it.clone();
                            let signal_status = if member == "NewStatus" {
                                let mut sit: DBusMessageIter = std::mem::zeroed();
                                if (d.iter_init)(msg, &mut sit) != 0 {
                                    iter_read_string(&d, &mut sit)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            let props = if sni_signal_needs_probe(&member, it, signal_status.as_deref()) {
                                let (bus, path) = (it.bus.clone(), it.path.clone());
                                probes += 1;
                                Some(probe_sni_props(&d, conn, &bus, &path))
                            } else {
                                None
                            };
                            apply_sni_signal(it, props.as_ref(), signal_status.as_deref(), target_icon_px);
                            if it.pid == 0 {
                                it.pid = dbus_get_connection_pid(&d, conn, &it.bus);
                            }
                            if !sni_item_needs_retry(it) {
                                retry.forget(&key);
                            }
                            if *it != before {
                                changed = true;
                            }
                        }
                    }
                } else if (d.msg_is_signal)(msg, c_props.as_ptr(), c_props_changed.as_ptr()) != 0 {
                    if let Some(u) = dbus_get_prop_u32(
                        &d,
                        conn,
                        "io.github.nfuaos.ActionCenter1",
                        "/io/github/nfuaos/ActionCenter1",
                        "io.github.nfuaos.ActionCenter1",
                        "Unseen",
                    ) {
                        if u != unread {
                            unread = u;
                            changed = true;
                        }
                    }
                }
            }
            (d.msg_unref)(msg);
        }
        // Bounded retries for items whose earlier probe came back incomplete.
        let now = Instant::now();
        for key in retry.due(now) {
            let Some(it) = items_map.get_mut(&key) else {
                retry.forget(&key);
                continue;
            };
            let before = it.clone();
            let (bus, path) = (it.bus.clone(), it.path.clone());
            let props = probe_sni_props(&d, conn, &bus, &path);
            probes += 1;
            if !props.is_empty() {
                apply_sni_props(it, &props, target_icon_px);
            }
            if it.pid == 0 {
                it.pid = dbus_get_connection_pid(&d, conn, &bus);
            }
            if *it != before {
                changed = true;
            }
            retry.on_retry_probe(&key, sni_item_needs_retry(it), Instant::now());
        }
        if changed {
            publish(&items_map, &item_order, unread, own_watcher);
        }
        (d.conn_flush)(conn);
        if published_stats != (probes, retry.len()) {
            published_stats = (probes, retry.len());
            if let Ok(mut g) = shared.lock() {
                g.probe_count = probes;
                g.retry_pending = retry.len();
            }
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let has_cmds = shared.lock().map(|g| !g.commands.is_empty()).unwrap_or(false);
        let has_buffered = d
            .conn_get_dispatch_status
            .is_some_and(|f| f(conn) == DBUS_DISPATCH_DATA_REMAINS);
        if has_cmds || has_buffered {
            continue;
        }
        let timeout_ms = retry.next_due_ms(Instant::now()).unwrap_or(-1);
        if timeout_ms == 0 {
            continue;
        }
        if has_dbus_fd && cmd_wake_rx >= 0 {
            let mut pfds = [
                libc::pollfd {
                    fd: dbus_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: cmd_wake_rx,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let rc = libc::poll(pfds.as_mut_ptr(), 2, timeout_ms);
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            } else if (pfds[0].revents & libc::POLLNVAL) != 0 {
                break;
            }
        } else {
            let fallback = if timeout_ms < 0 {
                1000
            } else {
                timeout_ms.min(1000)
            };
            if (d.conn_read_write)(conn, fallback) == 0 {
                break;
            }
        }
    }

    (d.conn_close)(conn);
    (d.conn_unref)(conn);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(
        id: i32,
        props: &[(&str, RawMenuProp)],
        children: Vec<RawDbusMenuNode>,
    ) -> RawDbusMenuNode {
        RawDbusMenuNode {
            id,
            props: props
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
            children,
        }
    }

    #[test]
    fn test_strip_mnemonic() {
        assert_eq!(strip_mnemonic("_Exit Steam"), "Exit Steam");
        assert_eq!(strip_mnemonic("Save__As"), "Save_As");
        assert_eq!(strip_mnemonic("__File"), "_File");
        assert_eq!(strip_mnemonic("_File"), "File");
        assert_eq!(strip_mnemonic("No_Mnemonic__Here"), "NoMnemonic_Here");
        assert_eq!(strip_mnemonic("__"), "_");
        assert_eq!(strip_mnemonic("____"), "__");
        assert_eq!(strip_mnemonic("Plain Label"), "Plain Label");
        assert_eq!(strip_mnemonic("Trailing_"), "Trailing");
        assert_eq!(strip_mnemonic("Overwatch®"), "Overwatch®");
        assert_eq!(strip_mnemonic(""), "");
    }

    #[test]
    fn test_normalize_menu_path() {
        assert_eq!(normalize_menu_path(None), None);
        assert_eq!(normalize_menu_path(Some("".into())), None);
        assert_eq!(normalize_menu_path(Some("   ".into())), None);
        assert_eq!(normalize_menu_path(Some("/".into())), None);
        assert_eq!(normalize_menu_path(Some("/NO_DBUSMENU".into())), None);
        assert_eq!(normalize_menu_path(Some("/no_dbusmenu".into())), None);
        assert_eq!(normalize_menu_path(Some("relative/path".into())), None);
        assert_eq!(
            normalize_menu_path(Some("/org/ayatana/NotificationItem/steam/Menu".into())),
            Some("/org/ayatana/NotificationItem/steam/Menu".into())
        );
        assert_eq!(
            normalize_menu_path(Some("/com/canonical/dbusmenu".into())),
            Some("/com/canonical/dbusmenu".into())
        );
    }

    #[test]
    fn test_parse_dbusmenu_layout_full() {
        let sep = |id: i32| node(id, &[("type", RawMenuProp::Str("separator".into()))], vec![]);
        let root = node(
            0,
            &[("children-display", RawMenuProp::Str("submenu".into()))],
            vec![
                // Leading separator -> must be trimmed
                sep(1),
                // Hidden item -> must be filtered
                node(
                    2,
                    &[
                        ("label", RawMenuProp::Str("Hidden Item".into())),
                        ("visible", RawMenuProp::Bool(false)),
                    ],
                    vec![],
                ),
                // Another separator right after hidden item -> still leading, must be trimmed
                sep(3),
                // Normal item with mnemonic
                node(
                    10,
                    &[("label", RawMenuProp::Str("_Dota 2".into()))],
                    vec![],
                ),
                // Disabled status item (like a subscription "Ultra plan" label)
                node(
                    11,
                    &[
                        ("label", RawMenuProp::Str("Ultra__plan".into())),
                        ("enabled", RawMenuProp::Bool(false)),
                    ],
                    vec![],
                ),
                // Consecutive separators (with a hidden item in between) -> collapse to ONE
                sep(12),
                node(
                    13,
                    &[
                        ("label", RawMenuProp::Str("Also Hidden".into())),
                        ("visible", RawMenuProp::Bool(false)),
                    ],
                    vec![],
                ),
                sep(14),
                // Checkmark toggle checked=true
                node(
                    20,
                    &[
                        ("label", RawMenuProp::Str("Start _minimized".into())),
                        ("toggle-type", RawMenuProp::Str("checkmark".into())),
                        ("toggle-state", RawMenuProp::Int(1)),
                    ],
                    vec![],
                ),
                // Radio toggle checked=false
                node(
                    21,
                    &[
                        ("label", RawMenuProp::Str("Compact Mode".into())),
                        ("toggle-type", RawMenuProp::Str("radio".into())),
                        ("toggle-state", RawMenuProp::Int(0)),
                    ],
                    vec![],
                ),
                // Submenu with its own leading/trailing/consecutive separators & hidden child
                node(
                    30,
                    &[
                        ("label", RawMenuProp::Str("_Status".into())),
                        ("children-display", RawMenuProp::Str("submenu".into())),
                    ],
                    vec![
                        sep(31),
                        node(
                            32,
                            &[
                                ("label", RawMenuProp::Str("_Online".into())),
                                ("toggle-type", RawMenuProp::Str("radio".into())),
                                ("toggle-state", RawMenuProp::Int(1)),
                            ],
                            vec![],
                        ),
                        sep(33),
                        sep(34),
                        node(
                            35,
                            &[
                                ("label", RawMenuProp::Str("Invisible".into())),
                                ("visible", RawMenuProp::Bool(false)),
                            ],
                            vec![],
                        ),
                        node(36, &[("label", RawMenuProp::Str("_Away".into()))], vec![]),
                        sep(37),
                    ],
                ),
                // Empty placeholder -> skipped
                node(40, &[("label", RawMenuProp::Str("   ".into()))], vec![]),
                // Final real item
                node(
                    50,
                    &[("label", RawMenuProp::Str("_Exit Steam".into()))],
                    vec![],
                ),
                // Trailing separators -> must be trimmed
                sep(98),
                sep(99),
            ],
        );

        let parsed = parse_dbusmenu_layout(&root);
        assert_eq!(parsed.len(), 7);

        assert_eq!(parsed[0].id, 10);
        assert_eq!(parsed[0].label, "Dota 2");
        assert!(parsed[0].enabled);
        assert!(!parsed[0].is_separator);
        assert_eq!(parsed[0].checked, None);

        assert_eq!(parsed[1].id, 11);
        assert_eq!(parsed[1].label, "Ultra_plan");
        assert!(!parsed[1].enabled);

        assert!(parsed[2].is_separator);

        assert_eq!(parsed[3].id, 20);
        assert_eq!(parsed[3].label, "Start minimized");
        assert_eq!(parsed[3].checked, Some(true));

        assert_eq!(parsed[4].id, 21);
        assert_eq!(parsed[4].label, "Compact Mode");
        assert_eq!(parsed[4].checked, Some(false));

        assert_eq!(parsed[5].id, 30);
        assert_eq!(parsed[5].label, "Status");
        assert_eq!(parsed[5].children.len(), 3);
        assert_eq!(parsed[5].children[0].label, "Online");
        assert_eq!(parsed[5].children[0].checked, Some(true));
        assert!(parsed[5].children[1].is_separator);
        assert_eq!(parsed[5].children[2].label, "Away");

        assert_eq!(parsed[6].id, 50);
        assert_eq!(parsed[6].label, "Exit Steam");
        assert!(parsed[6].enabled);
    }

    #[test]
    fn test_parse_dbusmenu_all_separators_or_hidden_yields_empty() {
        let root = node(
            0,
            &[],
            vec![
                node(1, &[("type", RawMenuProp::Str("separator".into()))], vec![]),
                node(
                    2,
                    &[
                        ("label", RawMenuProp::Str("Secret".into())),
                        ("visible", RawMenuProp::Bool(false)),
                    ],
                    vec![],
                ),
                node(3, &[("type", RawMenuProp::Str("separator".into()))], vec![]),
            ],
        );
        assert!(parse_dbusmenu_layout(&root).is_empty());
    }

    #[test]
    fn test_pixmap_choice_and_native_low_res_storage() {
        let pick = |sizes: &[u32], target: u32| {
            sizes.iter().copied().min_by_key(|&z| pixmap_rank(z, z, target)).unwrap()
        };
        assert_eq!(pick(&[16, 32], 20), 32, "never upscale when a larger size is offered");
        assert_eq!(pick(&[22, 64], 32), 64);
        assert_eq!(pick(&[16, 32], 32), 32);
        assert_eq!(pick(&[16, 22], 32), 22, "largest when all are too small");

        let small = stored_pixmap(vec![9; 22 * 22 * 4], 22, 22, 32);
        assert_eq!((small.w, small.h, small.rgba.len()), (22, 22, 22 * 22 * 4));
        let large = stored_pixmap(vec![9; 64 * 64 * 4], 64, 64, 32);
        assert_eq!((large.w, large.h), (32, 32));
    }

    #[test]
    fn test_resolve_sni_title_prefers_tooltip_and_falls_back() {
        assert_eq!(
            resolve_sni_title(
                Some(""),
                Some(("App — weekly limit 18% used · resets in 5d 20h", "")),
                "app_status_icon_1",
            ),
            "App — weekly limit 18% used · resets in 5d 20h"
        );
        assert_eq!(
            resolve_sni_title(Some("App"), Some(("App", "Connected")), "app_id"),
            "App — Connected"
        );
        assert_eq!(
            resolve_sni_title(Some("App"), Some(("App", "App")), "app_id"),
            "App"
        );
        assert_eq!(
            resolve_sni_title(Some("Plain Title"), Some(("", "")), "app_id"),
            "Plain Title"
        );
        assert_eq!(
            resolve_sni_title(Some(""), None, "app_status_icon_1"),
            "app_status_icon_1"
        );
    }

    // ---- SNI property probe / retry / signal refresh ----

    const LAUNCHER_BUS: &str = "org.kde.StatusNotifierItem-4242-1";

    /// A 32x32 ARGB32 (network byte order) pixmap: opaque, red = pixel index, green 0x40, blue 0x80.
    fn argb_32() -> RawPixmap {
        let mut argb = Vec::with_capacity(32 * 32 * 4);
        for i in 0..32 * 32 {
            argb.extend_from_slice(&[0xFF, (i % 256) as u8, 0x40, 0x80]);
        }
        RawPixmap { w: 32, h: 32, argb }
    }

    /// The exact payload of the live report (generic launcher).
    fn launcher_props() -> SniProps {
        SniProps {
            id: Some("main-tray".into()),
            title: Some(String::new()),
            tooltip: Some(RawToolTip {
                icon_name: String::new(),
                pixmaps: vec![argb_32()],
                title: String::new(),
                description: "Game Launcher".into(),
            }),
            status: Some("Active".into()),
            icon_name: Some(String::new()),
            icon_pixmap: Some(vec![argb_32()]),
            icon_theme_path: Some(String::new()),
            menu: Some("/MenuBar".into()),
            item_is_menu: None,
        }
    }

    fn launcher_key() -> String {
        format!("{LAUNCHER_BUS}/StatusNotifierItem")
    }

    fn assert_launcher_complete(item: &SniItem) {
        assert_eq!(item.id, "main-tray");
        assert_eq!(item.title, "Game Launcher");
        assert_eq!(item.status, "Active");
        assert_eq!(item.menu_path.as_deref(), Some("/MenuBar"));
        assert_eq!(item.icon_name, "");
        let pm = item.pixmap.as_ref().expect("32x32 pixmap decoded");
        assert_eq!((pm.w, pm.h, pm.rgba.len()), (32, 32, 4096));
        // ARGB network order -> straight RGBA.
        assert_eq!(&pm.rgba[..4], &[0, 0x40, 0x80, 0xFF]);
        assert_eq!(&pm.rgba[4 * 7..4 * 8], &[7, 0x40, 0x80, 0xFF]);
        assert!(!sni_item_needs_retry(item));
    }

    #[test]
    fn test_launcher_payload_resolves_description_title_and_pixmap() {
        let mut item = fallback_sni_item(&launcher_key());
        assert_eq!(item.bus, LAUNCHER_BUS);
        assert_eq!(item.path, "/StatusNotifierItem");
        assert_eq!(item.title, LAUNCHER_BUS);
        assert!(sni_item_needs_retry(&item), "fallback look must be retried");

        apply_sni_props(&mut item, &launcher_props(), 32);
        assert_launcher_complete(&item);
        assert_ne!(item.title, "main-tray");
        assert!(!is_raw_sni_service_name(&item.title));

        assert_eq!(
            resolve_sni_title(Some(""), Some(("", "Game Launcher")), "main-tray"),
            "Game Launcher"
        );
        assert_eq!(
            resolve_sni_title(Some(""), Some(("", "<b>Game</b> Launcher<br/>")), LAUNCHER_BUS),
            "Game Launcher"
        );
    }

    #[test]
    fn test_tooltip_pixmap_and_icon_are_fallbacks_for_missing_icon() {
        let mut props = launcher_props();
        props.icon_pixmap = Some(Vec::new());
        let mut item = fallback_sni_item(&launcher_key());
        apply_sni_props(&mut item, &props, 32);
        assert_launcher_complete(&item);

        // No pixmap anywhere: the tooltip's icon name is used.
        let mut props = launcher_props();
        props.icon_pixmap = Some(Vec::new());
        props.tooltip.as_mut().unwrap().pixmaps.clear();
        props.tooltip.as_mut().unwrap().icon_name = "sample-launcher".into();
        let mut item = fallback_sni_item(&launcher_key());
        apply_sni_props(&mut item, &props, 32);
        assert_eq!(item.icon_name, "sample-launcher");
        assert!(item.pixmap.is_none());

        // A real IconName wins over the tooltip icon.
        let mut props = launcher_props();
        props.icon_name = Some("sample-status".into());
        props.icon_pixmap = Some(Vec::new());
        let mut item = fallback_sni_item(&launcher_key());
        apply_sni_props(&mut item, &props, 32);
        assert_eq!(item.icon_name, "sample-status");
        assert!(item.pixmap.is_none());
    }

    #[test]
    fn test_decode_sni_pixmaps_rejects_bad_entries_and_picks_best_size() {
        let short = RawPixmap { w: 32, h: 32, argb: vec![0; 100] };
        let zero = RawPixmap { w: 0, h: 32, argb: vec![] };
        let huge = RawPixmap { w: 4096, h: 4096, argb: vec![] };
        assert!(decode_sni_pixmaps(&[short.clone(), zero, huge], 32).is_none());
        let small = RawPixmap { w: 16, h: 16, argb: vec![0xFF; 16 * 16 * 4] };
        let ic = decode_sni_pixmaps(&[small.clone(), short, argb_32()], 32).unwrap();
        assert_eq!((ic.w, ic.h), (32, 32));
        let ic = decode_sni_pixmaps(&[small], 32).unwrap();
        assert_eq!((ic.w, ic.h), (16, 16), "low-res kept native");
    }

    #[test]
    fn test_strip_basic_html() {
        assert_eq!(strip_basic_html("Game Launcher"), "Game Launcher");
        assert_eq!(strip_basic_html("<b>Game Launcher</b>"), "Game Launcher");
        assert_eq!(strip_basic_html("Line one<br/>Line two"), "Line one Line two");
        assert_eq!(strip_basic_html("<a href=\"x\">Sync</a> &amp; Share"), "Sync & Share");
        assert_eq!(strip_basic_html("5 &lt; 6 &gt; 4"), "5 < 6 > 4");
        assert_eq!(strip_basic_html("&#x41;&#66;&nbsp;C"), "AB C");
        assert_eq!(strip_basic_html("a < b"), "a < b");
        assert_eq!(strip_basic_html("R&D lab"), "R&D lab");
        assert_eq!(strip_basic_html("<i>unclosed"), "unclosed");
        assert_eq!(strip_basic_html("x <y"), "x <y");
    }

    #[test]
    fn test_partial_probe_never_regresses_a_good_item() {
        let mut item = fallback_sni_item(&launcher_key());
        apply_sni_props(&mut item, &launcher_props(), 32);
        // A probe that timed out delivers nothing: the item keeps everything.
        apply_sni_props(&mut item, &SniProps::default(), 32);
        assert_launcher_complete(&item);

        // Only an Id arrives: the bus-name title becomes the Id, never stays the bus name.
        let mut item = fallback_sni_item(&launcher_key());
        let props = SniProps { id: Some("main-tray".into()), ..SniProps::default() };
        apply_sni_props(&mut item, &props, 32);
        assert_eq!((item.id.as_str(), item.title.as_str()), ("main-tray", "main-tray"));
        assert!(sni_item_needs_retry(&item), "still no icon");
    }

    #[test]
    fn test_needs_retry_detects_every_fallback() {
        let mut item = fallback_sni_item(&launcher_key());
        apply_sni_props(&mut item, &launcher_props(), 32);
        assert!(!sni_item_needs_retry(&item));
        let mut x = item.clone();
        x.id = x.bus.clone();
        assert!(sni_item_needs_retry(&x));
        let mut x = item.clone();
        x.id.clear();
        assert!(sni_item_needs_retry(&x));
        let mut x = item.clone();
        x.title = "org.kde.StatusNotifierItem-77-1".into();
        assert!(sni_item_needs_retry(&x));
        let mut x = item.clone();
        x.pixmap = None;
        assert!(sni_item_needs_retry(&x));
        x.icon_name = "sample-icon".into();
        assert!(!sni_item_needs_retry(&x));
    }

    #[test]
    fn test_retry_queue_backoff_schedule_and_success_stop() {
        let t0 = Instant::now();
        let ms = |n: u64| Duration::from_millis(n);
        let key = launcher_key();
        let mut q = SniRetryQueue::default();

        // Complete on the first probe: nothing queued.
        q.on_first_probe(&key, false, t0);
        assert_eq!(q.len(), 0);

        q.on_first_probe(&key, true, t0);
        assert!(q.due(t0 + ms(249)).is_empty());
        assert_eq!(q.due(t0 + ms(250)), vec![key.clone()]);
        // Still incomplete -> next wait is 600 ms.
        let t1 = t0 + ms(250);
        assert!(q.on_retry_probe(&key, true, t1));
        assert!(q.due(t1 + ms(599)).is_empty());
        assert_eq!(q.due(t1 + ms(600)).len(), 1);
        // Success on the second retry: dequeued, never due again.
        assert!(!q.on_retry_probe(&key, false, t1 + ms(600)));
        assert_eq!(q.len(), 0);
        assert!(q.due(t1 + Duration::from_secs(3600)).is_empty());
        // A stray retry report for a key that is no longer queued is ignored.
        assert!(!q.on_retry_probe(&key, true, t1));

        // forget() (item gone / completed by a signal) drops it too.
        q.on_first_probe(&key, true, t0);
        q.forget(&key);
        assert_eq!(q.len(), 0);
    }

    /// Drive the retry queue with a virtual clock against an item whose object only answers from
    /// `ready_after_ms` on (`None`: never). Returns (probe times in ms, final item).
    fn simulate_probing(ready_after_ms: Option<u64>) -> (Vec<u64>, SniItem) {
        let t0 = Instant::now();
        let key = launcher_key();
        let probe = |at: u64| -> SniProps {
            match ready_after_ms {
                Some(r) if at >= r => launcher_props(),
                _ => SniProps::default(),
            }
        };
        let mut probes = vec![0u64];
        let mut item = fallback_sni_item(&key);
        apply_sni_props(&mut item, &probe(0), 32);
        let mut q = SniRetryQueue::default();
        q.on_first_probe(&key, sni_item_needs_retry(&item), t0);
        // 20 virtual seconds in 10 ms steps, like the worker's poll loop.
        for step in 1..=2000u64 {
            let at = step * 10;
            let now = t0 + Duration::from_millis(at);
            for k in q.due(now) {
                probes.push(at);
                let props = probe(at);
                if !props.is_empty() {
                    apply_sni_props(&mut item, &props, 32);
                }
                q.on_retry_probe(&k, sni_item_needs_retry(&item), now);
            }
        }
        assert_eq!(q.len(), 0, "retry queue must always drain");
        (probes, item)
    }

    #[test]
    fn test_delayed_item_succeeds_on_retry_and_stops() {
        let (probes, item) = simulate_probing(Some(700));
        assert_eq!(probes, vec![0, 250, 850], "probe, 250 ms, +600 ms then stop");
        assert_launcher_complete(&item);

        let (probes, item) = simulate_probing(Some(0));
        assert_eq!(probes, vec![0], "complete first probe: no retry at all");
        assert_launcher_complete(&item);
    }

    #[test]
    fn test_permanently_broken_item_stops_after_max_attempts() {
        let (probes, item) = simulate_probing(None);
        assert_eq!(probes.len(), 1 + SNI_RETRY_BACKOFF_MS.len());
        assert_eq!(probes, vec![0, 250, 850, 2350, 5350]);
        // Keeps its fallback look; nothing polls it any more.
        assert_eq!(item.id, LAUNCHER_BUS);
        assert_eq!(item.title, LAUNCHER_BUS);
    }

    #[test]
    fn test_signal_refresh_updates_fallback_id_menu_and_theme_path() {
        // The first probe raced the item's export: only an icon came through.
        let mut item = fallback_sni_item(&launcher_key());
        item.pixmap = decode_sni_pixmaps(&[argb_32()], 32);
        assert_eq!(item.id, item.bus);
        let mut props = launcher_props();
        props.icon_theme_path = Some("/opt/sample/icons".into());

        for member in ["NewIcon", "NewToolTip", "NewTitle"] {
            let mut it = item.clone();
            assert!(sni_signal_needs_probe(member, &it, None));
            apply_sni_signal(&mut it, Some(&props), None, 32);
            assert_eq!(it.id, "main-tray", "{member} must replace a bus-name Id");
            assert_eq!(it.title, "Game Launcher");
            assert_eq!(it.menu_path.as_deref(), Some("/MenuBar"));
            assert_eq!(it.icon_theme_path, "/opt/sample/icons");
            assert!(!sni_item_needs_retry(&it));
        }

        // NewStatus on a fallback item probes too, and the signal's own status wins.
        let mut it = item.clone();
        assert!(sni_signal_needs_probe("NewStatus", &it, Some("NeedsAttention")));
        apply_sni_signal(&mut it, Some(&props), Some("NeedsAttention"), 32);
        assert_eq!((it.id.as_str(), it.status.as_str()), ("main-tray", "NeedsAttention"));

        // NewStatus on a complete item needs no probe; the signal argument is enough.
        assert!(!sni_signal_needs_probe("NewStatus", &it, Some("Passive")));
        assert!(sni_signal_needs_probe("NewStatus", &it, None));
        apply_sni_signal(&mut it, None, Some("Passive"), 32);
        assert_eq!(it.status, "Passive");
        assert_eq!(it.id, "main-tray");
    }

    // ---- Real D-Bus: private bus daemon + a fake item that exports its object late ----

    struct PrivateBus {
        child: std::process::Child,
        dir: std::path::PathBuf,
        address: String,
    }

    impl PrivateBus {
        fn start(tag: &str) -> Option<Self> {
            let exe = ["/usr/bin/dbus-daemon", "/bin/dbus-daemon"]
                .into_iter()
                .find(|p| std::path::Path::new(p).exists())?;
            let dir = std::env::temp_dir().join(format!(
                "nfua-sni-test-{}-{tag}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("rt")).ok()?;
            let sock = dir.join("bus");
            let conf = dir.join("bus.conf");
            std::fs::write(
                &conf,
                format!(
                    r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                    sock.display()
                ),
            )
            .ok()?;
            let child = std::process::Command::new(exe)
                .arg(format!("--config-file={}", conf.display()))
                .arg("--nofork")
                .arg("--nopidfile")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("XDG_RUNTIME_DIR", dir.join("rt"))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()?;
            let bus = PrivateBus {
                child,
                address: format!("unix:path={}", sock.display()),
                dir,
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            while !sock.exists() {
                if Instant::now() > deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Some(bus)
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            // Our own child, by pid.
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    struct FakeLauncherItem {
        id_reads: Arc<std::sync::atomic::AtomicUsize>,
    }

    type PixmapArg = Vec<(i32, i32, Vec<u8>)>;

    fn pixmap_arg() -> PixmapArg {
        let pm = argb_32();
        vec![(pm.w, pm.h, pm.argb)]
    }

    #[zbus::interface(name = "org.kde.StatusNotifierItem")]
    impl FakeLauncherItem {
        #[zbus(property)]
        fn id(&self) -> String {
            self.id_reads.fetch_add(1, Ordering::SeqCst);
            "main-tray".into()
        }
        #[zbus(property)]
        fn title(&self) -> String {
            String::new()
        }
        #[zbus(property)]
        fn tool_tip(&self) -> (String, PixmapArg, String, String) {
            (String::new(), pixmap_arg(), String::new(), "Game Launcher".into())
        }
        #[zbus(property)]
        fn icon_name(&self) -> String {
            String::new()
        }
        #[zbus(property)]
        fn icon_pixmap(&self) -> PixmapArg {
            pixmap_arg()
        }
        #[zbus(property)]
        fn icon_theme_path(&self) -> String {
            String::new()
        }
        #[zbus(property)]
        fn status(&self) -> String {
            "Active".into()
        }
        #[zbus(property)]
        fn menu(&self) -> zbus::zvariant::OwnedObjectPath {
            zbus::zvariant::OwnedObjectPath::try_from("/MenuBar").unwrap()
        }
    }

    fn wait_for<T>(secs: u64, mut f: impl FnMut() -> Option<T>) -> Option<T> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(v) = f() {
                return Some(v);
            }
            if Instant::now() > deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn find_item(w: &SniWatcher, bus: &str) -> Option<SniItem> {
        w.snapshot().0.into_iter().find(|i| i.bus == bus)
    }

    /// Start a private bus + watcher and register `name` (object not exported yet).
    fn register_unexported(tag: &str, n: u32) -> Option<(PrivateBus, SniWatcher, zbus::blocking::Connection, String)> {
        let Some(bus) = PrivateBus::start(tag) else {
            eprintln!("skipping: no dbus-daemon for a private test bus");
            return None;
        };
        let watcher = SniWatcher::start_on_address(&bus.address, 32);
        wait_for(5, || watcher.snapshot().2.then_some(())).expect("watcher owns the name");
        let name = format!("org.kde.StatusNotifierItem-{}-{n}", std::process::id());
        let conn = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .name(name.as_str())
            .unwrap()
            .build()
            .unwrap();
        conn.call_method(
            Some("org.kde.StatusNotifierWatcher"),
            "/StatusNotifierWatcher",
            Some("org.kde.StatusNotifierWatcher"),
            "RegisterStatusNotifierItem",
            &(name.as_str(),),
        )
        .expect("register answered");
        Some((bus, watcher, conn, name))
    }

    #[test]
    fn test_real_bus_item_exported_late_is_completed_by_bounded_retry() {
        let Some((_bus, watcher, conn, name)) = register_unexported("late", 1) else {
            return;
        };
        let registered = Instant::now();
        // The first probe ran before the object existed: fallback look, retry queued.
        let first = wait_for(3, || find_item(&watcher, &name)).expect("item listed");
        assert_eq!(first.id, name);
        assert_eq!(first.title, name);
        assert!(first.pixmap.is_none());

        // The object appears ~700 ms after registering (between the 1st and 2nd retry).
        thread::sleep(Duration::from_millis(700).saturating_sub(registered.elapsed()));
        let id_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        conn.object_server()
            .at("/StatusNotifierItem", FakeLauncherItem { id_reads: Arc::clone(&id_reads) })
            .unwrap();

        let item = wait_for(8, || find_item(&watcher, &name).filter(|i| i.id == "main-tray"))
            .expect("retry picked up the real properties");
        assert_launcher_complete(&item);
        assert!(item.pid > 0);
        wait_for(3, || (watcher.probe_stats().1 == 0).then_some(())).expect("retry queue empty");

        // Retrying stopped: no further probes reach the item.
        let (probes, _) = watcher.probe_stats();
        let reads = id_reads.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(watcher.probe_stats(), (probes, 0));
        assert_eq!(id_reads.load(Ordering::SeqCst), reads);
    }

    #[test]
    fn test_real_bus_item_never_exported_stops_after_max_retries() {
        let Some((_bus, watcher, _conn, name)) = register_unexported("never", 2) else {
            return;
        };
        let max = 1 + SNI_RETRY_BACKOFF_MS.len() as u64;
        wait_for(12, || (watcher.probe_stats() == (max, 0)).then_some(()))
            .unwrap_or_else(|| panic!("expected {max} probes then stop, got {:?}", watcher.probe_stats()));
        thread::sleep(Duration::from_millis(1000));
        assert_eq!(watcher.probe_stats(), (max, 0), "no polling after the last retry");
        let item = find_item(&watcher, &name).expect("item still listed");
        assert_eq!((item.id.as_str(), item.title.as_str()), (name.as_str(), name.as_str()));
    }

    #[test]
    fn test_sni_retry_next_due_ms_and_drop_wakes_immediately() {
        let mut q = SniRetryQueue::default();
        let t0 = Instant::now();
        assert_eq!(q.next_due_ms(t0), None);
        q.on_first_probe("a", true, t0);
        assert_eq!(q.next_due_ms(t0), Some(250));
        assert_eq!(q.next_due_ms(t0 + Duration::from_millis(250)), Some(0));

        // Real bus idle watcher must wake and join quickly via cmd_wake pipe on Drop.
        let Some(bus) = PrivateBus::start("drop-wake") else {
            return;
        };
        let watcher = SniWatcher::start_on_address(&bus.address, 24);
        wait_for(5, || watcher.snapshot().2.then_some(())).expect("watcher owns name");
        let start = Instant::now();
        drop(watcher);
        assert!(start.elapsed() < Duration::from_millis(400), "Drop must wake poll() without sleeping");
    }
}
