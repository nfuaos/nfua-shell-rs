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

use crate::glyphs::{scale_rgba, IconRgba};

const DBUS_BUS_SESSION: c_int = 0;
const DBUS_NAME_FLAG_DO_NOT_QUEUE: c_uint = 0x4;
const DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER: c_int = 1;
const DBUS_REQUEST_NAME_REPLY_ALREADY_OWNER: c_int = 4;

const DBUS_MESSAGE_TYPE_METHOD_CALL: c_int = 1;
const DBUS_MESSAGE_TYPE_SIGNAL: c_int = 4;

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
type FnConnSetExit = unsafe extern "C" fn(*mut c_void, c_int);
type FnConnClose = unsafe extern "C" fn(*mut c_void);
type FnConnUnref = unsafe extern "C" fn(*mut c_void);
type FnConnReadWrite = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnConnPopMessage = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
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
    conn_set_exit: FnConnSetExit,
    conn_close: FnConnClose,
    conn_unref: FnConnUnref,
    conn_read_write: FnConnReadWrite,
    conn_pop_message: FnConnPopMessage,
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
            ($name:literal) => {{
                let c = CString::new($name).ok()?;
                let p = libc::dlsym(lib, c.as_ptr());
                if p.is_null() {
                    libc::dlclose(lib);
                    return None;
                }
                std::mem::transmute(p)
            }};
        }
        Some(Self {
            lib,
            error_init: sym!("dbus_error_init"),
            error_free: sym!("dbus_error_free"),
            error_is_set: sym!("dbus_error_is_set"),
            bus_get_private: sym!("dbus_bus_get_private"),
            conn_set_exit: sym!("dbus_connection_set_exit_on_disconnect"),
            conn_close: sym!("dbus_connection_close"),
            conn_unref: sym!("dbus_connection_unref"),
            conn_read_write: sym!("dbus_connection_read_write"),
            conn_pop_message: sym!("dbus_connection_pop_message"),
            conn_send: sym!("dbus_connection_send"),
            conn_flush: sym!("dbus_connection_flush"),
            conn_send_with_reply_block: sym!("dbus_connection_send_with_reply_and_block"),
            bus_request_name: sym!("dbus_bus_request_name"),
            bus_add_match: sym!("dbus_bus_add_match"),
            bus_get_unique_name: sym!("dbus_bus_get_unique_name"),
            msg_get_type: sym!("dbus_message_get_type"),
            msg_is_method_call: sym!("dbus_message_is_method_call"),
            msg_is_signal: sym!("dbus_message_is_signal"),
            msg_get_sender: sym!("dbus_message_get_sender"),
            msg_get_path: sym!("dbus_message_get_path"),
            msg_get_member: sym!("dbus_message_get_member"),
            msg_new_method_call: sym!("dbus_message_new_method_call"),
            msg_new_method_return: sym!("dbus_message_new_method_return"),
            msg_new_signal: sym!("dbus_message_new_signal"),
            msg_unref: sym!("dbus_message_unref"),
            iter_init: sym!("dbus_message_iter_init"),
            iter_init_append: sym!("dbus_message_iter_init_append"),
            iter_get_arg_type: sym!("dbus_message_iter_get_arg_type"),
            iter_get_basic: sym!("dbus_message_iter_get_basic"),
            iter_next: sym!("dbus_message_iter_next"),
            iter_recurse: sym!("dbus_message_iter_recurse"),
            iter_get_fixed_array: sym!("dbus_message_iter_get_fixed_array"),
            iter_append_basic: sym!("dbus_message_iter_append_basic"),
            iter_open_container: sym!("dbus_message_iter_open_container"),
            iter_close_container: sym!("dbus_message_iter_close_container"),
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

#[derive(Clone)]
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
}

pub struct SniWatcher {
    shared: Arc<Mutex<SharedState>>,
    stop: Arc<AtomicBool>,
    wake_rx: c_int,
    wake_tx: c_int,
    handle: Option<JoinHandle<()>>,
}

impl SniWatcher {
    pub fn start(target_icon_px: u32) -> Self {
        let mut fds = [0 as c_int; 2];
        let (rx, tx) = unsafe {
            if libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) == 0 {
                (fds[0], fds[1])
            } else {
                (-1, -1)
            }
        };

        let shared = Arc::new(Mutex::new(SharedState::default()));
        let stop = Arc::new(AtomicBool::new(false));

        let has_bus = std::env::var("DBUS_SESSION_BUS_ADDRESS")
            .map(|s| !s.is_empty())
            .unwrap_or(false);

        let handle = if has_bus {
            let sh = Arc::clone(&shared);
            let st = Arc::clone(&stop);
            Some(thread::spawn(move || unsafe {
                run_dbus_worker(sh, st, tx, target_icon_px);
            }))
        } else {
            None
        };

        Self {
            shared,
            stop,
            wake_rx: rx,
            wake_tx: tx,
            handle,
        }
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

unsafe fn dbus_get_prop_bool(
    d: &LibDbus,
    conn: *mut c_void,
    bus: &str,
    path: &str,
    iface: &str,
    prop: &str,
) -> Option<bool> {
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
        if (d.iter_get_arg_type)(&mut vit) == DBUS_TYPE_BOOLEAN {
            let mut v: u32 = 0;
            (d.iter_get_basic)(&mut vit, &mut v as *mut _ as *mut c_void);
            out = Some(v != 0);
        }
    }
    (d.msg_unref)(reply);
    out
}

unsafe fn dbus_get_prop_string(
    d: &LibDbus,
    conn: *mut c_void,
    bus: &str,
    path: &str,
    iface: &str,
    prop: &str,
) -> Option<String> {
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
    let reply = (d.conn_send_with_reply_block)(conn, msg, 300, &mut err);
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
        out = iter_read_string(d, &mut vit);
    }
    (d.msg_unref)(reply);
    out
}

/// Read the SNI `ToolTip` struct `(icon_name, icon_pixmap, title, description)` and return `(title, description)`.
unsafe fn dbus_get_prop_tooltip(
    d: &LibDbus,
    conn: *mut c_void,
    bus: &str,
    path: &str,
    iface: &str,
) -> Option<(String, String)> {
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
    let c_prop = CString::new("ToolTip").ok()?;
    let p_iface = c_iface.as_ptr();
    let p_prop = c_prop.as_ptr();
    (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &p_iface as *const _ as *const c_void);
    (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &p_prop as *const _ as *const c_void);

    let mut err: DBusError = std::mem::zeroed();
    (d.error_init)(&mut err);
    let reply = (d.conn_send_with_reply_block)(conn, msg, 300, &mut err);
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
        if (d.iter_get_arg_type)(&mut vit) == DBUS_TYPE_STRUCT {
            let mut sit: DBusMessageIter = std::mem::zeroed();
            (d.iter_recurse)(&mut vit, &mut sit);
            // Field 0: icon_name (s), Field 1: icon_pixmap (a(iiay)), Field 2: title (s), Field 3: description (s)
            if (d.iter_next)(&mut sit) != 0 && (d.iter_next)(&mut sit) != 0 {
                let tip_title = iter_read_string(d, &mut sit).unwrap_or_default();
                let tip_desc = if (d.iter_next)(&mut sit) != 0 {
                    iter_read_string(d, &mut sit).unwrap_or_default()
                } else {
                    String::new()
                };
                out = Some((tip_title, tip_desc));
            }
        }
    }
    (d.msg_unref)(reply);
    out
}

/// Choose the display tooltip text for an SNI tray item:
/// prefers non-empty `ToolTip` (`title` / `description`, used by Electron & rich tray apps),
/// falling back to `Title`, then `Id`.
pub(crate) fn resolve_sni_title(
    title_prop: Option<&str>,
    tooltip: Option<(&str, &str)>,
    id: &str,
) -> String {
    if let Some((tt, td)) = tooltip {
        let tt = tt.trim();
        let td = td.trim();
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

unsafe fn dbus_get_prop_pixmap(
    d: &LibDbus,
    conn: *mut c_void,
    bus: &str,
    path: &str,
    target_px: u32,
) -> Option<IconRgba> {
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
    let c_iface = CString::new("org.kde.StatusNotifierItem").ok()?;
    let c_prop = CString::new("IconPixmap").ok()?;
    let p_iface = c_iface.as_ptr();
    let p_prop = c_prop.as_ptr();
    (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &p_iface as *const _ as *const c_void);
    (d.iter_append_basic)(&mut it, DBUS_TYPE_STRING, &p_prop as *const _ as *const c_void);

    let mut err: DBusError = std::mem::zeroed();
    (d.error_init)(&mut err);
    let reply = (d.conn_send_with_reply_block)(conn, msg, 300, &mut err);
    (d.msg_unref)(msg);
    if (d.error_is_set)(&err) != 0 || reply.is_null() {
        (d.error_free)(&mut err);
        if !reply.is_null() {
            (d.msg_unref)(reply);
        }
        return None;
    }

    let mut best: Option<(u32, u32, Vec<u8>)> = None;
    let mut best_rank = (true, u32::MAX);

    let mut rit: DBusMessageIter = std::mem::zeroed();
    if (d.iter_init)(reply, &mut rit) != 0 && (d.iter_get_arg_type)(&mut rit) == DBUS_TYPE_VARIANT {
        let mut vit: DBusMessageIter = std::mem::zeroed();
        (d.iter_recurse)(&mut rit, &mut vit);
        if (d.iter_get_arg_type)(&mut vit) == DBUS_TYPE_ARRAY {
            let mut ait: DBusMessageIter = std::mem::zeroed();
            (d.iter_recurse)(&mut vit, &mut ait);
            while (d.iter_get_arg_type)(&mut ait) == DBUS_TYPE_STRUCT {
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
                if w > 0
                    && h > 0
                    && w <= 512
                    && h <= 512
                    && (d.iter_get_arg_type)(&mut sit) == DBUS_TYPE_ARRAY
                {
                    let mut bit: DBusMessageIter = std::mem::zeroed();
                    (d.iter_recurse)(&mut sit, &mut bit);
                    if (d.iter_get_arg_type)(&mut bit) == DBUS_TYPE_BYTE {
                        let mut ptr: *const u8 = std::ptr::null();
                        let mut n: c_int = 0;
                        (d.iter_get_fixed_array)(
                            &mut bit,
                            &mut ptr as *mut _ as *mut c_void,
                            &mut n,
                        );
                        let expected = (w as usize) * (h as usize) * 4;
                        if !ptr.is_null() && n as usize >= expected {
                            let slice = std::slice::from_raw_parts(ptr, expected);
                            let rank = pixmap_rank(w as u32, h as u32, target_px);
                            if rank < best_rank {
                                best_rank = rank;
                                // Network-order ARGB -> straight RGBA
                                let mut rgba = vec![0u8; expected];
                                for i in (0..expected).step_by(4) {
                                    rgba[i] = slice[i + 1];
                                    rgba[i + 1] = slice[i + 2];
                                    rgba[i + 2] = slice[i + 3];
                                    rgba[i + 3] = slice[i];
                                }
                                best = Some((w as u32, h as u32, rgba));
                            }
                        }
                    }
                }
                (d.iter_next)(&mut ait);
            }
        }
    }
    (d.msg_unref)(reply);
    best.map(|(w, h, rgba)| stored_pixmap(rgba, w, h, target_px))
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
        if item.is_separator {
            if out.is_empty() || out.last().is_some_and(|prev| prev.is_separator) {
                continue;
            }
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

unsafe fn fetch_sni_item(d: &LibDbus, conn: *mut c_void, full: &str, target_px: u32) -> SniItem {
    let (bus, rest) = match full.find('/') {
        Some(idx) => (&full[..idx], &full[idx..]),
        None => (full, "/StatusNotifierItem"),
    };
    let sni = "org.kde.StatusNotifierItem";
    let id = dbus_get_prop_string(d, conn, bus, rest, sni, "Id")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| bus.to_string());
    let title_prop = dbus_get_prop_string(d, conn, bus, rest, sni, "Title");
    let tooltip_prop = dbus_get_prop_tooltip(d, conn, bus, rest, sni);
    let title = resolve_sni_title(
        title_prop.as_deref(),
        tooltip_prop.as_ref().map(|(a, b)| (a.as_str(), b.as_str())),
        &id,
    );
    let status = dbus_get_prop_string(d, conn, bus, rest, sni, "Status")
        .unwrap_or_else(|| "Active".into());
    let icon_name = dbus_get_prop_string(d, conn, bus, rest, sni, "IconName").unwrap_or_default();
    let icon_theme_path =
        dbus_get_prop_string(d, conn, bus, rest, sni, "IconThemePath").unwrap_or_default();
    let pixmap = dbus_get_prop_pixmap(d, conn, bus, rest, target_px);
    let pid = dbus_get_connection_pid(d, conn, bus);
    let menu_path = normalize_menu_path(dbus_get_prop_string(d, conn, bus, rest, sni, "Menu"));
    let item_is_menu = dbus_get_prop_bool(d, conn, bus, rest, sni, "ItemIsMenu").unwrap_or(false);
    SniItem {
        service: full.to_string(),
        bus: bus.to_string(),
        path: rest.to_string(),
        id,
        title,
        status,
        icon_name,
        icon_theme_path,
        pixmap,
        pid,
        menu_path,
        item_is_menu,
    }
}

unsafe fn run_dbus_worker(
    shared: Arc<Mutex<SharedState>>,
    stop: Arc<AtomicBool>,
    wake_tx: c_int,
    target_icon_px: u32,
) {
    let Some(d) = LibDbus::load() else { return };
    let mut err: DBusError = std::mem::zeroed();
    (d.error_init)(&mut err);
    let conn = (d.bus_get_private)(DBUS_BUS_SESSION, &mut err);
    if conn.is_null() || (d.error_is_set)(&err) != 0 {
        (d.error_free)(&mut err);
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
    let c_ac_bus = CString::new("net.local.ActionCenter").unwrap();
    let c_ac_path = CString::new("/ActionCenter").unwrap();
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
    add_match("type='signal',interface='org.freedesktop.DBus.Properties',path='/ActionCenter'");

    let mut items_map: HashMap<String, SniItem> = HashMap::new();
    let mut owner_by_key: HashMap<String, String> = HashMap::new();
    let mut item_order: Vec<String> = Vec::new();
    let mut unread = dbus_get_prop_u32(
        &d,
        conn,
        "net.local.ActionCenter",
        "/ActionCenter",
        "net.local.ActionCenter",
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
                            if !items_map.contains_key(&full) {
                                let item = fetch_sni_item(&d, conn, &full, target_icon_px);
                                let owner = dbus_get_name_owner(&d, conn, &item.bus);
                                owner_by_key.insert(full.clone(), owner);
                                item_order.push(full.clone());
                                items_map.insert(full, item);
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

    while !stop.load(Ordering::SeqCst) {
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
                    if !m.is_null() {
                        (d.conn_send)(conn, m, std::ptr::null_mut());
                        (d.msg_unref)(m);
                    }
                }
            }
            (d.conn_flush)(conn);
        }

        if (d.conn_read_write)(conn, 60) == 0 {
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
                    if (d.iter_init)(msg, &mut it) != 0 {
                        if let Some(svc) = iter_read_string(&d, &mut it) {
                            let full = if svc.starts_with('/') {
                                format!("{sender}{svc}")
                            } else if svc.starts_with(':') || svc.contains('.') {
                                format!("{svc}/StatusNotifierItem")
                            } else {
                                format!("{sender}/StatusNotifierItem")
                            };
                            if !items_map.contains_key(&full) && items_map.len() < 64 {
                                let item = fetch_sni_item(&d, conn, &full, target_icon_px);
                                let owner = if !sender.is_empty() && item.bus != sender {
                                    sender.clone()
                                } else {
                                    dbus_get_name_owner(&d, conn, &item.bus)
                                };
                                owner_by_key.insert(full.clone(), owner);
                                item_order.push(full.clone());
                                items_map.insert(full.clone(), item);
                                changed = true;
                                // Emit StatusNotifierItemRegistered signal
                                if let Ok(cf) = CString::new(full) {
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
                            }
                        }
                    }
                    let rep = (d.msg_new_method_return)(msg);
                    if !rep.is_null() {
                        (d.conn_send)(conn, rep, std::ptr::null_mut());
                        (d.msg_unref)(rep);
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
                            if !items_map.contains_key(&full) {
                                let item = fetch_sni_item(&d, conn, &full, target_icon_px);
                                let owner = dbus_get_name_owner(&d, conn, &item.bus);
                                owner_by_key.insert(full.clone(), owner);
                                item_order.push(full.clone());
                                items_map.insert(full, item);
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
                        let sni_iface = "org.kde.StatusNotifierItem";
                        for key in matched {
                            if let Some(it) = items_map.get_mut(&key) {
                                let bus = it.bus.clone();
                                let path = it.path.clone();
                                match member.as_str() {
                                    "NewIcon" | "NewAttentionIcon" | "NewOverlayIcon" => {
                                        if let Some(name) = dbus_get_prop_string(
                                            &d, conn, &bus, &path, sni_iface, "IconName",
                                        ) {
                                            it.icon_name = name;
                                        }
                                        if let Some(tp) = dbus_get_prop_string(
                                            &d, conn, &bus, &path, sni_iface, "IconThemePath",
                                        ) {
                                            it.icon_theme_path = tp;
                                        }
                                        it.pixmap = dbus_get_prop_pixmap(
                                            &d, conn, &bus, &path, target_icon_px,
                                        );
                                        changed = true;
                                    }
                                    "NewTitle" | "NewToolTip" => {
                                        let title_prop = dbus_get_prop_string(
                                            &d, conn, &bus, &path, sni_iface, "Title",
                                        );
                                        let tooltip_prop = dbus_get_prop_tooltip(
                                            &d, conn, &bus, &path, sni_iface,
                                        );
                                        let resolved = resolve_sni_title(
                                            title_prop.as_deref(),
                                            tooltip_prop.as_ref().map(|(a, b)| (a.as_str(), b.as_str())),
                                            &it.id,
                                        );
                                        if !resolved.is_empty() {
                                            it.title = resolved;
                                        }
                                        changed = true;
                                    }
                                    "NewStatus" => {
                                        let mut sit: DBusMessageIter = std::mem::zeroed();
                                        let next_st = if (d.iter_init)(msg, &mut sit) != 0 {
                                            iter_read_string(&d, &mut sit)
                                        } else {
                                            None
                                        }
                                        .or_else(|| {
                                            dbus_get_prop_string(
                                                &d, conn, &bus, &path, sni_iface, "Status",
                                            )
                                        });
                                        if let Some(st) = next_st {
                                            if !st.is_empty() {
                                                it.status = st;
                                                changed = true;
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                } else if (d.msg_is_signal)(msg, c_props.as_ptr(), c_props_changed.as_ptr()) != 0 {
                    if let Some(u) = dbus_get_prop_u32(
                        &d,
                        conn,
                        "net.local.ActionCenter",
                        "/ActionCenter",
                        "net.local.ActionCenter",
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
        if changed {
            publish(&items_map, &item_order, unread, own_watcher);
            (d.conn_flush)(conn);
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
                // Disabled status item (like Claude's "Ultra plan")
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
}
