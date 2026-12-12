//! X11 frontend runners for `nfua-lockscreen-rs`:
//! - `--saver`: xsecurelock saver module (multi-monitor primary election, UI socket server,
//!   XI2 raw pointer + XKB zero-idle-wakeup loop, watched power/switch-user actions).
//! - `--preview`: interactive normal window (zero grab, zero PAM, HiDPI Xcursors via
//!   `CursorManager`, `WheelCoalescer`, F1 `dialogs::show_about_dialog` with strict 90° logo).
//! - `--demo <STATE>`: 19 reproducible demo states + lossless PNG `--shot` (refuses `:0`).

use crate::dm_switch;
use crate::layout_switch::{self, KeyKind, PendingSwitch, ReleaseSwitch};
use crate::settings::{self, LockConfig};
use crate::strings;
use crate::view::{FixedClock, LockState, LockView, UiStateJson, WRONG_TEXT};
use crate::x11_util::{self, MinuteTimerFd, SignalPipe, XkbMonitor};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN, XK_SPACE,
};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::theme;
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use std::collections::HashMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BackPixmap, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gravity, Window,
    WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_F1: u32 = 0xffbe;
const SECONDARY_TAKEOVER_SECS: f64 = 3.0;
const STALE_KILL_SECS: f64 = 2.0;

#[derive(Default)]
struct WorkerUpdates {
    power_failed: Option<String>,
    note: Option<(String, Instant)>,
    /// Answer of the background "Other user" probe.
    dm_switch: Option<bool>,
}

struct WakePipe {
    r: OwnedFd,
    w: OwnedFd,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let mut fds = [-1i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            r: unsafe { OwnedFd::from_raw_fd(fds[0]) },
            w: unsafe { OwnedFd::from_raw_fd(fds[1]) },
        })
    }

    fn read_fd(&self) -> RawFd {
        self.r.as_raw_fd()
    }

    fn write_fd(&self) -> RawFd {
        self.w.as_raw_fd()
    }

    fn drain(&self) {
        let mut b = [0u8; 64];
        while unsafe { libc::read(self.r.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) } > 0 {}
    }
}

fn wake_fd(fd: RawFd) {
    let b = [1u8];
    unsafe {
        let _ = libc::write(fd, b.as_ptr().cast(), 1);
    }
}

// ---------------------------------------------------------------------------
// Power & Switch User background watchers (1:1 with `lockui.py:Actions`)
// ---------------------------------------------------------------------------

const SYSTEMCTL_BIN: &str = "/usr/bin/systemctl";
const DM_TOOL_BIN: &str = "/usr/bin/dm-tool";

fn resolve_system_tool(abs_path: &'static str, bare_name: &'static str, test_env_key: &'static str) -> String {
    if !settings::is_packaged_path(None) {
        if let Ok(over) = env::var(test_env_key) {
            if !over.is_empty() {
                return over;
            }
        }
        if settings::in_hidden_test()
            || env::var_os("NFUA_LOCK_TEST_POWER_WAIT").is_some()
            || env::var_os("NFUA_LOCK_TEST_ACTIVE_VT").is_some()
        {
            return bare_name.to_string();
        }
    }
    abs_path.to_string()
}

fn spawn_power_action(
    what: &str,
    view: &mut LockView,
    updates: Arc<Mutex<WorkerUpdates>>,
    wake: RawFd,
) {
    let (arg, action_tr): (&str, &str) = match what {
        "Sleep" => ("suspend", i18n::tr("Sleep")),
        "Shut down" => ("poweroff", i18n::tr("Shut down")),
        "Restart" => ("reboot", i18n::tr("Restart")),
        _ => return,
    };
    let cmd_s = resolve_system_tool(SYSTEMCTL_BIN, "systemctl", "NFUA_LOCK_TEST_SYSTEMCTL");
    if what != "Sleep" {
        view.state = LockState::Bye;
        view.bye_text = if what == "Shut down" {
            i18n::tr("Shutting down").to_string()
        } else {
            i18n::tr("Restarting").to_string()
        };
    }
    eprintln!("lockui: power: {cmd_s} {arg}");
    settings::mark_was_locked();

    let wait_s = env::var("NFUA_LOCK_TEST_POWER_WAIT")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|&v| v > 0.0)
        .unwrap_or(90.0);
    let is_sleep = what == "Sleep";
    let head = strings::tr(strings::power_failed_head(what));
    let action_s = action_tr.to_string();
    let own_words = strings::has_power_texts(i18n::current_locale());
    let no_answer = strings::tr("The system did not answer.");
    let still_running = strings::tr("The PC is still running.");
    let arg_s = arg.to_string();

    thread::spawn(move || {
        let child = Command::new(&cmd_s)
            .arg(&arg_s)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                eprintln!("lockui: power: cannot run {cmd_s}: {e}");
                if let Ok(mut u) = updates.lock() {
                    u.power_failed = Some(if own_words {
                        format!("{head} {e}")
                    } else {
                        format!("{action_s}: {}: {e}", i18n::tr("Failed"))
                    });
                }
                wake_fd(wake);
                return;
            }
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break None,
            }
        };
        let Some(st) = status else {
            eprintln!("lockui: power: {cmd_s} {arg_s} gave no answer in 30 s");
            if let Ok(mut u) = updates.lock() {
                u.power_failed = Some(if own_words {
                    format!("{head} {no_answer}")
                } else {
                    format!("{action_s}: {}", i18n::tr("Failed"))
                });
            }
            wake_fd(wake);
            return;
        };
        let mut combined = String::new();
        if let Some(mut so) = child.stdout.take() {
            let _ = so.read_to_string(&mut combined);
        }
        if let Some(mut se) = child.stderr.take() {
            let _ = se.read_to_string(&mut combined);
        }
        if !st.success() {
            let first: String = combined
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .chars()
                .take(200)
                .collect();
            let suffix = if first.is_empty() {
                String::new()
            } else {
                format!(" {first}")
            };
            eprintln!("lockui: power: {cmd_s} {arg_s} failed ({st:?}): {first}");
            if let Ok(mut u) = updates.lock() {
                u.power_failed = Some(if own_words {
                    format!("{head}{suffix}")
                } else {
                    format!("{action_s}: {}{suffix}", i18n::tr("Failed"))
                });
            }
            wake_fd(wake);
            return;
        }
        eprintln!("lockui: power: {cmd_s} {arg_s} accepted");
        if is_sleep {
            return;
        }
        thread::sleep(Duration::from_secs_f64(wait_s));
        eprintln!("lockui: power: still running {wait_s:.0} s after {cmd_s} {arg_s}");
        if let Ok(mut u) = updates.lock() {
            u.power_failed = Some(if own_words {
                format!("{head} {still_running}")
            } else {
                format!("{action_s}: {}", i18n::tr("Failed"))
            });
        }
        wake_fd(wake);
    });
}

/// The `dm-tool` the lock UI and `--switch-user` would run (test override outside packaged
/// installs).
pub(crate) fn dm_tool_path() -> String {
    resolve_system_tool(DM_TOOL_BIN, "dm-tool", "NFUA_LOCK_TEST_DM_TOOL")
}

/// Show a short note on the lock screen (the session stays locked whatever happens).
fn post_note(updates: &Arc<Mutex<WorkerUpdates>>, wake: RawFd, text: &str) {
    if let Ok(mut u) = updates.lock() {
        u.note = Some((text.to_string(), Instant::now() + Duration::from_secs(8)));
    }
    wake_fd(wake);
}

fn spawn_switch_user(updates: Arc<Mutex<WorkerUpdates>>, wake: RawFd) {
    eprintln!("lockui: Other user clicked");
    let vt = env::var("XDG_VTNR").unwrap_or_default();
    let dm_tool = dm_tool_path();
    thread::spawn(move || {
        eprintln!(
            "lockui: switch-to-greeter via {dm_tool} (session VT {})",
            if vt.is_empty() { "?" } else { &vt }
        );
        // Bounded: a missing, failing or hung helper ends here with the screen still locked.
        match dm_switch::run_switch_to_greeter(&dm_tool, dm_switch::SWITCH_TIMEOUT) {
            dm_switch::SwitchResult::Switched => {}
            dm_switch::SwitchResult::Failed(why) => {
                eprintln!("lockui: switch-to-greeter failed: {why}");
                post_note(&updates, wake, i18n::tr("Couldn't open the sign-in screen"));
                return;
            }
        }
        if vt.is_empty() {
            return;
        }
        let own_vt = format!("tty{vt}");
        for _ in 0..10 {
            thread::sleep(Duration::from_millis(500));
            let cur = x11_util::active_vt();
            if !cur.is_empty() && cur != own_vt {
                eprintln!("lockui: switched to the login screen ({cur})");
                return;
            }
        }
        eprintln!("lockui: the login screen did NOT come up: still on {own_vt}");
        post_note(&updates, wake, i18n::tr("Couldn't open the sign-in screen"));
    });
}

// ---------------------------------------------------------------------------
// Saver Mode (`--saver`): primary election, auth socket, XI2 + XKB zero-poll loop
// ---------------------------------------------------------------------------

struct PrimaryElection {
    sock_path: PathBuf,
    lock_path: PathBuf,
    state_path: PathBuf,
    lock_file: Option<File>,
    listener: Option<UnixListener>,
    bound_id: Option<(u64, u64)>,
    xsl_pid: Option<u32>,
    preferred: bool,
    started: Instant,
    primary_seen: Instant,
    stale_killed: HashMap<u32, Instant>,
    last_primary_state: Option<String>,
}

impl PrimaryElection {
    fn new(sock_path: PathBuf, preferred: bool, xsl_pid: Option<u32>) -> Self {
        let lock_path = PathBuf::from(format!("{}.lock", sock_path.to_string_lossy()));
        let now = Instant::now();
        Self {
            sock_path,
            lock_path,
            state_path: settings::ui_state_path(),
            lock_file: None,
            listener: None,
            bound_id: None,
            xsl_pid,
            preferred,
            started: now,
            primary_seen: now,
            stale_killed: HashMap::new(),
            last_primary_state: None,
        }
    }

    fn is_primary(&self) -> bool {
        self.lock_file.is_some()
    }

    fn take_lock(&mut self) -> bool {
        let Ok(file) = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.lock_path)
        else {
            return false;
        };
        let Ok(md) = file.metadata() else {
            return false;
        };
        if !md.is_file() || md.uid() != unsafe { libc::getuid() } {
            return false;
        }
        let fd = file.as_raw_fd();
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return false;
        }
        let pid_bytes = format!("{}\n", std::process::id());
        unsafe {
            libc::ftruncate(fd, 0);
            libc::pwrite(fd, pid_bytes.as_ptr().cast(), pid_bytes.len(), 0);
        }
        self.lock_file = Some(file);
        true
    }

    fn lock_free(&self) -> bool {
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.lock_path)
        else {
            return !self.lock_path.exists();
        };
        let fd = file.as_raw_fd();
        let rc = unsafe { libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) };
        if rc == 0 {
            unsafe {
                libc::flock(fd, libc::LOCK_UN);
            }
            true
        } else {
            false
        }
    }

    fn try_serve(&mut self) -> bool {
        if !self.take_lock() {
            return false;
        }
        let _ = fs::remove_file(&self.sock_path);
        let old_umask = unsafe { libc::umask(0o077) };
        let bind_res = UnixListener::bind(&self.sock_path);
        unsafe { libc::umask(old_umask) };
        let Ok(listener) = bind_res else {
            self.lock_file = None;
            return false;
        };
        let _ = fs::set_permissions(&self.sock_path, fs::Permissions::from_mode(0o600));
        let _ = listener.set_nonblocking(true);
        let bound_id = fs::metadata(&self.sock_path)
            .ok()
            .map(|m| (m.dev(), m.ino()));
        self.listener = Some(listener);
        self.bound_id = bound_id;
        true
    }

    fn end_stale_holder(&mut self) {
        let Some(xsl) = self.xsl_pid else {
            return;
        };
        let Ok(txt) = fs::read_to_string(&self.lock_path) else {
            return;
        };
        let Ok(pid) = txt.trim().parse::<u32>() else {
            return;
        };
        if pid <= 1
            || pid == std::process::id()
            || x11_util::proc_ancestors(pid).contains(&xsl)
            || !x11_util::is_own_saver_pid(pid)
        {
            return;
        }
        let now = Instant::now();
        let first = *self.stale_killed.entry(pid).or_insert(now);
        let is_kill = now.duration_since(first).as_secs_f64() >= STALE_KILL_SECS;
        if now == first || is_kill {
            let sig = if is_kill { libc::SIGKILL } else { libc::SIGTERM };
            eprintln!(
                "lockui: lock held by stale saver {pid} of earlier xsecurelock: {}",
                if is_kill { "SIGKILL" } else { "SIGTERM" }
            );
            unsafe {
                libc::kill(pid as libc::pid_t, sig);
            }
        }
    }

    fn cleanup(&mut self) {
        if self.lock_file.is_some() {
            if let (Some(want), Ok(md)) = (self.bound_id, fs::metadata(&self.sock_path)) {
                if (md.dev(), md.ino()) == want {
                    let _ = fs::remove_file(&self.sock_path);
                }
            }
            let _ = fs::remove_file(&self.state_path);
        }
        let pid_file = PathBuf::from(format!("{}.pid", self.sock_path.to_string_lossy()));
        if let Ok(txt) = fs::read_to_string(&pid_file) {
            if txt.trim() == std::process::id().to_string() {
                let _ = fs::remove_file(&pid_file);
            }
        }
        self.listener = None;
        self.lock_file = None;
    }
}

impl Drop for PrimaryElection {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn verify_stream_uid(stream: &UnixStream) -> bool {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    rc == 0 && cred.uid == unsafe { libc::getuid() }
}

fn pidfd_open_raw(pid: u32) -> Option<OwnedFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) as RawFd };
    if fd >= 0 {
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    } else {
        None
    }
}

pub fn run_saver() -> i32 {
    let _ = i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    let wid_raw = env::var("XSCREENSAVER_WINDOW").unwrap_or_default();
    let wid: Window = if let Some(hex) = wid_raw.strip_prefix("0x").or_else(|| wid_raw.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).unwrap_or(0)
    } else {
        wid_raw.trim().parse::<u32>().unwrap_or(0)
    };
    if wid == 0 {
        eprintln!("lockui --saver: no XSCREENSAVER_WINDOW");
        return 2;
    }

    let sig_pipe = match SignalPipe::install(false, false) {
        Ok(p) => p,
        Err(_) => return 1,
    };
    let wake_pipe = match WakePipe::new() {
        Ok(p) => p,
        Err(_) => return 1,
    };

    #[cfg(test)]
    if !settings::test_fence::hidden_display(None) {
        return 1;
    }
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("lockui --saver: cannot open X11 display: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let scale = detect_scale_strict(Some(&conn), screen_num);

    let win_rect = match x11_util::window_root_geometry(&conn, root, wid) {
        Some(r) => r,
        None => {
            eprintln!("lockui --saver: XSCREENSAVER_WINDOW {wid} not found");
            return 1;
        }
    };
    let gw = win_rect.width.max(1) as u32;
    let gh = win_rect.height.max(1) as u32;

    let child_win = match conn.generate_id() {
        Ok(id) => id,
        Err(_) => return 1,
    };
    let gc = match conn.generate_id() {
        Ok(id) => id,
        Err(_) => return 1,
    };
    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .event_mask(EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY);
    if conn
        .create_window(
            depth,
            child_win,
            wid,
            0,
            0,
            gw as u16,
            gh as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &aux,
        )
        .is_err()
    {
        return 1;
    }
    let _ = conn.create_gc(gc, child_win, &CreateGCAux::new().graphics_exposures(0));
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    cursors.set(&conn, child_win, CursorKind::Blank);

    let cfg_path = settings::config_path();
    let theme_path = theme::theme_file();
    let desktop_cfg_path = settings::desktop_config_path();
    let locale_path = i18n::locale_file();
    let mut cfg_sig = settings::file_signature(&cfg_path);
    let mut theme_sig = settings::file_signature(&theme_path);
    let mut desktop_sig = settings::file_signature(&desktop_cfg_path);
    let mut locale_sig = settings::file_signature(&locale_path);
    let mut view = LockView::new(settings::load_config_from(&cfg_path), true);
    let updates = Arc::new(Mutex::new(WorkerUpdates::default()));
    // Asked once per lock, off the paint path: the lock maps at once with "Other user" hidden
    // and the tile appears when a display manager that can switch has answered.
    view.dm_switch_available = false;
    {
        let updates = Arc::clone(&updates);
        let wake = wake_pipe.write_fd();
        dm_switch::spawn_probe(dm_tool_path(), move |available| {
            if let Ok(mut u) = updates.lock() {
                u.dm_switch = Some(available);
            }
            wake_fd(wake);
        });
    }
    let xkb = XkbMonitor::open(None);
    let (layout_codes, xkb_options) = settings::query_xkb_names(None);
    let evdev_map = settings::load_evdev_short_map(Path::new(settings::EVDEV_XML));
    // Ctrl+Shift / Alt+Shift on release, as in the session (`~/.config/nfua/session/keyboard.json`).
    let mut layout_sw = xkb
        .as_ref()
        .and_then(|_| {
            let file = layout_switch::load(&layout_switch::keyboard_file());
            layout_switch::switch_pair(file.as_ref(), layout_codes.len(), &xkb_options)
        })
        .map(ReleaseSwitch::new);
    let mut mod_codes: HashMap<u32, KeyKind> = if layout_sw.is_some() {
        layout_switch::read_modifier_codes(&conn)
    } else {
        HashMap::new()
    };
    let mut pending_switch: Option<PendingSwitch> = None;
    if let Some(ref xm) = xkb {
        let (g, caps) = xm.state();
        let code = layout_codes
            .get(g)
            .or_else(|| layout_codes.first())
            .map(String::as_str)
            .unwrap_or("us");
        view.layout = settings::layout_label(code, Some(&evdev_map));
        view.caps = caps;
    }
    view.sleep_ok = x11_util::can_suspend();
    view.net_up = x11_util::network_up();

    let preferred = x11_util::is_on_primary_monitor(&conn, screen_num, win_rect);
    let xsl_pid = x11_util::xsecurelock_ancestor(std::process::id());
    let sock_path = settings::ui_socket_path(None);
    let mon_idx = env::var("XSCREENSAVER_SAVER_INDEX").unwrap_or_default();
    let mut election = PrimaryElection::new(sock_path.clone(), preferred, xsl_pid);
    if !(preferred && election.try_serve()) {
        view.secondary = true;
    }

    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("lockui --saver: TextEngine unavailable");
            return 1;
        }
    };
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, gw, gh);
    view.render(&mut surf, &mut text, scale);
    let _ = conn.map_window(child_win);
    let _ = surf.present(&conn, child_win, gc, depth);
    let _ = conn.flush();

    let xi2_ok = x11_util::enable_xi2_raw(&conn, root, layout_sw.is_some());
    let minute_fd = MinuteTimerFd::new();
    let pidfd = xsl_pid.and_then(pidfd_open_raw);
    let mut cfg_watcher = FileWatcher::new(&[
        cfg_path.clone(),
        settings::ui_state_path(),
        theme_path.clone(),
        desktop_cfg_path.clone(),
        locale_path.clone(),
    ])
    .ok();

    eprintln!(
        "lockui: saver ready {}x{} at {},{} socket {} role {} (monitor index {}{})",
        gw,
        gh,
        win_rect.x,
        win_rect.y,
        sock_path.display(),
        if view.secondary { "secondary" } else { "primary" },
        if mon_idx.is_empty() { "-" } else { &mon_idx },
        if preferred { ", primary monitor" } else { "" }
    );

    let mut auth_client: Option<UnixStream> = None;
    let mut auth_buf: Vec<u8> = Vec::with_capacity(256);
    let mut pam_lines: Vec<String> = Vec::new();
    let mut before_lines: Vec<String> = Vec::new();
    let mut last_buttons: u16 = 0;
    let mut last_dump: Option<UiStateJson> = None;
    let mut last_dump_t = Instant::now() - Duration::from_secs(1);
    let mut last_role_check = Instant::now();
    let mut dirty = false;

    let dump_state = |view: &LockView,
                      election: &PrimaryElection,
                      sw_i: i32,
                      sh_i: i32,
                      connected: bool,
                      last_dump: &mut Option<UiStateJson>,
                      last_dump_t: &mut Instant| {
        if !election.is_primary() {
            return;
        }
        let st = view.ui_state_json(
            win_rect.x,
            win_rect.y,
            sw_i,
            sh_i,
            connected,
            &mon_idx,
        );
        if last_dump.as_ref() != Some(&st) {
            if let Ok(json_str) = serde_json::to_string(&st) {
                let tmp = election.state_path.with_extension("tmp");
                if fs::write(&tmp, json_str).is_ok() {
                    let _ = fs::rename(&tmp, &election.state_path);
                }
            }
            *last_dump = Some(st);
            *last_dump_t = Instant::now();
        }
    };

    dump_state(
        &view,
        &election,
        surf.width() as i32,
        surf.height() as i32,
        false,
        &mut last_dump,
        &mut last_dump_t,
    );

    let send_auth = |cli: &mut Option<UnixStream>, line: &str| {
        if let Some(ref mut s) = cli {
            let _ = s.write_all(format!("{line}\n").as_bytes());
        }
    };

    while !sig_pipe.terminated() {
        // Check xsecurelock parent liveness
        if let Some(xsl) = xsl_pid {
            if !x11_util::proc_ancestors(std::process::id()).contains(&xsl) {
                eprintln!(
                    "lockui: saver at {},{}: its xsecurelock (pid {xsl}) is gone, leaving",
                    win_rect.x, win_rect.y
                );
                break;
            }
        }

        // Compute poll timeout (0 wakeups when idle!)
        let mut timeout_ms: i32 = -1;
        let clamp_to = |cur: &mut i32, ms: i32| {
            let m = ms.max(1);
            if *cur < 0 || m < *cur {
                *cur = m;
            }
        };
        if view.is_animating() || (!xi2_ok && view.slide > 0.0) {
            clamp_to(&mut timeout_ms, 8);
        }
        if view.secondary {
            let busy = !election.stale_killed.is_empty()
                || election.started.elapsed().as_secs_f64() < SECONDARY_TAKEOVER_SECS + 2.0;
            clamp_to(&mut timeout_ms, if busy { 100 } else { 1000 });
        }
        let now = Instant::now();
        if let Some(p) = pending_switch {
            clamp_to(&mut timeout_ms, p.due.saturating_duration_since(now).as_millis() as i32 + 1);
        }
        if !view.info.is_empty() {
            if let Some(u) = view.info_until {
                clamp_to(
                    &mut timeout_ms,
                    u.saturating_duration_since(now).as_millis() as i32 + 5,
                );
            }
        }
        if !view.note.is_empty() {
            if let Some(u) = view.note_until {
                clamp_to(
                    &mut timeout_ms,
                    u.saturating_duration_since(now).as_millis() as i32 + 5,
                );
            }
        }

        let xfd = conn.stream().as_raw_fd();
        let mut pfds = vec![
            libc::pollfd { fd: sig_pipe.raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake_pipe.read_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: xfd, events: libc::POLLIN, revents: 0 },
        ];
        let xkb_idx = xkb.as_ref().map(|xm| {
            let i = pfds.len();
            pfds.push(libc::pollfd { fd: xm.raw_fd(), events: libc::POLLIN, revents: 0 });
            i
        });
        let srv_idx = election.listener.as_ref().map(|l| {
            let i = pfds.len();
            pfds.push(libc::pollfd { fd: l.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            i
        });
        let cli_idx = auth_client.as_ref().map(|c| {
            let i = pfds.len();
            pfds.push(libc::pollfd { fd: c.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            i
        });
        let min_idx = minute_fd.as_ref().map(|m| {
            let i = pfds.len();
            pfds.push(libc::pollfd { fd: m.raw_fd(), events: libc::POLLIN, revents: 0 });
            i
        });
        let ino_idx = cfg_watcher.as_ref().map(|w| {
            let i = pfds.len();
            pfds.push(libc::pollfd { fd: w.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            i
        });
        let pid_idx = pidfd.as_ref().map(|p| {
            let i = pfds.len();
            pfds.push(libc::pollfd { fd: p.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            i
        });

        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break;
        }

        if pfds[0].revents & libc::POLLIN != 0 {
            sig_pipe.drain();
            if sig_pipe.terminated() {
                break;
            }
        }
        // X server gone: the hang-up would wake poll() at once forever (busy spin).
        if x_fd_hung_up(pfds[2].revents) {
            eprintln!(
                "lockui: saver at {},{}: X connection closed, leaving",
                win_rect.x, win_rect.y
            );
            break;
        }
        if pfds[1].revents & libc::POLLIN != 0 {
            wake_pipe.drain();
            if let Ok(mut u) = updates.lock() {
                if let Some(msg) = u.power_failed.take() {
                    if view.state == LockState::Bye {
                        view.state = LockState::SignIn;
                    }
                    view.info = msg;
                    view.info_until = Some(Instant::now() + Duration::from_secs(15));
                    view.enter_signin();
                    dirty = true;
                }
                if let Some((msg, until)) = u.note.take() {
                    view.note = msg;
                    view.note_until = Some(until);
                    if view.slide <= 0.0 {
                        view.enter_signin();
                    }
                    dirty = true;
                }
                if let Some(available) = u.dm_switch.take() {
                    if !available {
                        eprintln!(
                            "lockui: no display manager owns {}: Other user hidden",
                            dm_switch::DM_BUS_NAME
                        );
                    }
                    if available != view.dm_switch_available {
                        view.dm_switch_available = available;
                        dirty = true;
                    }
                }
            }
        }
        if let Some(i) = pid_idx {
            if pfds[i].revents & libc::POLLIN != 0 {
                break; // xsecurelock exited
            }
        }
        if let Some(i) = min_idx {
            if pfds[i].revents & libc::POLLIN != 0 {
                if let Some(ref m) = minute_fd {
                    m.drain_and_rearm();
                }
                view.net_up = x11_util::network_up();
                view.refresh_slideshow_if_needed();
                dirty = true;
            }
        }
        if let Some(i) = ino_idx {
            if pfds[i].revents & libc::POLLIN != 0 {
                if let Some(ref mut w) = cfg_watcher {
                    let _ = w.drain_changes();
                }
                let sig = settings::file_signature(&cfg_path);
                if sig != cfg_sig {
                    cfg_sig = sig;
                    view.set_explicit_background(settings::user_config_sets_background(&cfg_path));
                    view.set_cfg(settings::load_config_from(&cfg_path));
                    dirty = true;
                }
                let tsig = settings::file_signature(&theme_path);
                let dsig = settings::file_signature(&desktop_cfg_path);
                if tsig != theme_sig || dsig != desktop_sig {
                    theme_sig = tsig;
                    desktop_sig = dsig;
                    if view.refresh_theme_if_needed() {
                        dirty = true;
                    }
                }
                let lsig = settings::file_signature(&locale_path);
                if lsig != locale_sig {
                    locale_sig = lsig;
                    let _ = i18n::reload_active_locale();
                    dirty = true;
                }
            }
        }
        if let Some(i) = xkb_idx {
            if pfds[i].revents & libc::POLLIN != 0 {
                if let Some(ref xm) = xkb {
                    xm.drain();
                    if !view.secondary {
                        let (g, caps) = xm.state();
                        let code = layout_codes
                            .get(g)
                            .or_else(|| layout_codes.first())
                            .map(String::as_str)
                            .unwrap_or("us");
                        let lbl = settings::layout_label(code, Some(&evdev_map));
                        if lbl != view.layout || caps != view.caps {
                            view.layout = lbl;
                            view.caps = caps;
                            dirty = true;
                        }
                    }
                }
            }
        }

        // Accept auth_nfua client
        if let Some(i) = srv_idx {
            if pfds[i].revents & libc::POLLIN != 0 {
                if let Some(ref listener) = election.listener {
                    while let Ok((stream, _)) = listener.accept() {
                        if verify_stream_uid(&stream) {
                            let _ = stream.set_nonblocking(true);
                            auth_client = Some(stream);
                            auth_buf.clear();
                            dirty = true;
                        }
                    }
                }
            }
        }

        // Read auth_nfua lines
        if let Some(i) = cli_idx {
            if pfds[i].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let mut closed = false;
                let mut tmp = [0u8; 4096];
                if let Some(ref mut stream) = auth_client {
                    loop {
                        match stream.read(&mut tmp) {
                            Ok(0) => {
                                closed = true;
                                break;
                            }
                            Ok(n) => auth_buf.extend_from_slice(&tmp[..n]),
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(_) => {
                                closed = true;
                                break;
                            }
                        }
                    }
                }
                while let Some(pos) = auth_buf.iter().position(|&b| b == b'\n') {
                    let line = String::from_utf8_lossy(&auth_buf[..pos]).into_owned();
                    auth_buf.drain(..=pos);
                    let (word, arg) = match line.split_once(' ') {
                        Some((w, a)) => (w, a),
                        None => (line.as_str(), ""),
                    };
                    match word {
                        "hello" => {
                            let _ = i18n::reload_active_locale();
                            pam_lines.clear();
                            before_lines.clear();
                            view.wrong_text.clear();
                            if view.info_until.is_none() {
                                view.info.clear();
                            }
                            view.state = LockState::SignIn;
                            view.dots = 0;
                            view.power_menu = false;
                            view.a11y_menu = false;
                            view.enter_signin();
                            if let Some(ref xm) = xkb {
                                let (g, caps) = xm.state();
                                let code = layout_codes
                                    .get(g)
                                    .or_else(|| layout_codes.first())
                                    .map(String::as_str)
                                    .unwrap_or("us");
                                view.layout = settings::layout_label(code, Some(&evdev_map));
                                view.caps = caps;
                            }
                            dirty = true;
                        }
                        "dots" => {
                            view.dots = arg.trim().parse::<usize>().unwrap_or(0);
                            if matches!(view.state, LockState::Lock | LockState::SignIn) {
                                view.state = LockState::SignIn;
                            }
                            dirty = true;
                        }
                        "busy" => {
                            before_lines = std::mem::take(&mut pam_lines);
                            if view.info_until.is_none() {
                                view.info.clear();
                            }
                            view.state = LockState::Busy;
                            dirty = true;
                        }
                        "info" | "error" => {
                            let clean: String = arg
                                .chars()
                                .filter(|c| !c.is_control())
                                .collect::<String>()
                                .trim()
                                .chars()
                                .take(200)
                                .collect();
                            if !clean.is_empty() {
                                pam_lines.push(clean);
                                if pam_lines.len() > 4 {
                                    pam_lines.remove(0);
                                }
                                view.info = pam_lines.join("\n");
                                view.info_until = None;
                                dirty = true;
                            }
                        }
                        "wrong" => {
                            view.state = LockState::Wrong;
                            view.dots = 0;
                            if !pam_lines.is_empty() {
                                view.wrong_text = pam_lines.join("\n");
                            } else if !before_lines.is_empty() {
                                let mut all = vec![i18n::tr(WRONG_TEXT).to_string()];
                                all.extend(before_lines.iter().cloned());
                                view.wrong_text = all.join("\n");
                            } else {
                                view.wrong_text.clear();
                            }
                            dirty = true;
                        }
                        "again" => {
                            pam_lines.clear();
                            before_lines.clear();
                            view.wrong_text.clear();
                            if view.info_until.is_none() {
                                view.info.clear();
                            }
                            view.state = LockState::SignIn;
                            view.dots = 0;
                            dirty = true;
                        }
                        "unlocked" => {
                            pam_lines.clear();
                            before_lines.clear();
                            view.wrong_text.clear();
                            view.state = LockState::Welcome;
                            dirty = true;
                        }
                        "cancel" => {
                            pam_lines.clear();
                            before_lines.clear();
                            view.wrong_text.clear();
                            if view.info_until.is_none() {
                                view.info.clear();
                            }
                            view.enter_lock();
                            dirty = true;
                        }
                        "layoutnext" => {
                            if let Some(ref xm) = xkb {
                                if layout_codes.len() >= 2 {
                                    let (g, _) = xm.state();
                                    xm.lock_group((g + 1) % layout_codes.len());
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if closed {
                    auth_client = None;
                    pam_lines.clear();
                    before_lines.clear();
                    view.wrong_text.clear();
                    if view.info_until.is_none() {
                        view.info.clear();
                    }
                    if !matches!(view.state, LockState::Welcome | LockState::Bye) {
                        view.enter_lock();
                    }
                    dirty = true;
                }
            }
        }

        // Drain X11 + XI2 raw pointer events
        let mut ptr_event = !xi2_ok && view.slide > 0.0;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(_) => dirty = true,
                Event::ConfigureNotify(cfg_ev) => {
                    if cfg_ev.window == child_win {
                        let nw = u32::from(cfg_ev.width).max(1);
                        let nh = u32::from(cfg_ev.height).max(1);
                        if nw != surf.width() || nh != surf.height() {
                            surf.ensure_size(&conn, nw, nh);
                            dirty = true;
                        }
                    }
                }
                Event::XinputRawMotion(_) | Event::XinputRawButtonRelease(_) => {
                    ptr_event = true;
                }
                Event::XinputRawButtonPress(_) => {
                    ptr_event = true;
                    if let Some(ref mut m) = layout_sw {
                        m.button();
                    }
                }
                // Only the primary saver switches; modifier keys type nothing into the password box.
                Event::XinputRawKeyPress(e) if !view.secondary => {
                    if let Some(ref mut m) = layout_sw {
                        let kind = mod_codes.get(&e.detail).copied().unwrap_or(KeyKind::Other);
                        m.press(e.detail, kind);
                    }
                }
                Event::XinputRawKeyRelease(e) if !view.secondary => {
                    let fired = layout_sw.as_mut().is_some_and(|m| m.release(e.detail));
                    if let (true, Some(xm)) = (fired, xkb.as_ref()) {
                        // A quick second tap: settle the first one now.
                        if let Some(p) = pending_switch.take() {
                            if let Some(g) = p.decide(xm.state().0, layout_codes.len()) {
                                xm.lock_group(g);
                            }
                        }
                        pending_switch = Some(PendingSwitch::new(xm.state().0, Instant::now()));
                    }
                }
                Event::MappingNotify(_) => {
                    if let Some(ref mut m) = layout_sw {
                        m.reset();
                        mod_codes = layout_switch::read_modifier_codes(&conn);
                    }
                }
                _ => {}
            }
        }
        if view.secondary {
            if let Some(ref mut m) = layout_sw {
                m.reset();
            }
            pending_switch = None;
        }
        if let Some(p) = pending_switch.filter(|p| p.is_due(Instant::now())) {
            pending_switch = None;
            if let Some(ref xm) = xkb {
                // Left alone when the session daemon switched already (the group moved meanwhile).
                if let Some(g) = p.decide(xm.state().0, layout_codes.len()) {
                    xm.lock_group(g);
                    let code = layout_codes
                        .get(g)
                        .or_else(|| layout_codes.first())
                        .map(String::as_str)
                        .unwrap_or("us");
                    view.layout = settings::layout_label(code, Some(&evdev_map));
                    dirty = true;
                }
            }
        }

        if ptr_event && view.slide > 0.0 {
            if let Ok(Ok(qp)) = conn.query_pointer(root).map(|c| c.reply()) {
                let lx = f32::from(qp.root_x) - win_rect.x as f32;
                let ly = f32::from(qp.root_y) - win_rect.y as f32;
                let inside = lx >= 0.0
                    && ly >= 0.0
                    && lx < surf.width() as f32
                    && ly < surf.height() as f32;
                let next_pos = if inside || !view.secondary {
                    Some((lx, ly))
                } else {
                    None
                };
                if view.cursor_pos != next_pos {
                    view.cursor_pos = next_pos;
                    dirty = true;
                }
                if !view.secondary {
                    let h = view.hit(lx, ly);
                    if h != view.hover {
                        view.hover = h.clone();
                        dirty = true;
                    }
                    let b1 = u16::from(qp.mask) & (1 << 8);
                    if b1 != 0 && last_buttons == 0 {
                        view.pressed = h;
                        dirty = true;
                    } else if b1 == 0 && last_buttons != 0 {
                        if view.pressed.is_some() && view.pressed == h {
                            if let Some(ref target) = h {
                                if target != "power" && !target.starts_with("menu") {
                                    view.power_menu = false;
                                }
                                if target != "a11y" && !target.starts_with("a11y:") {
                                    view.a11y_menu = false;
                                }
                                match target.as_str() {
                                    "arrow" if view.state == LockState::SignIn && view.dots > 0 => {
                                        send_auth(&mut auth_client, "submit");
                                    }
                                    "ok" if view.state == LockState::Wrong => {
                                        send_auth(&mut auth_client, "ok");
                                    }
                                    "layout" => {
                                        if let Some(ref xm) = xkb {
                                            if layout_codes.len() >= 2 {
                                                let (g, _) = xm.state();
                                                xm.lock_group((g + 1) % layout_codes.len());
                                            }
                                        }
                                    }
                                    "power" => view.power_menu = !view.power_menu,
                                    "a11y" => view.a11y_menu = !view.a11y_menu,
                                    "a11y:contrast" => {
                                        view.high_contrast = !view.high_contrast;
                                        view.a11y_menu = false;
                                    }
                                    "a11y:large_text" => {
                                        view.large_text = !view.large_text;
                                        view.a11y_menu = false;
                                    }
                                    "a11y:osk" => {
                                        view.osk_visible = !view.osk_visible;
                                        view.a11y_menu = false;
                                    }
                                    "user:other" => {
                                        spawn_switch_user(Arc::clone(&updates), wake_pipe.write_fd());
                                    }
                                    t if t.starts_with("menu:") => {
                                        view.power_menu = false;
                                        spawn_power_action(
                                            &t[5..],
                                            &mut view,
                                            Arc::clone(&updates),
                                            wake_pipe.write_fd(),
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        } else if h.is_none() {
                            view.power_menu = false;
                            view.a11y_menu = false;
                        }
                        view.pressed = None;
                        dirty = true;
                    }
                    last_buttons = b1;
                }
            }
        }

        // Secondary monitor election & following primary's state
        if view.secondary && last_role_check.elapsed() >= Duration::from_millis(90) {
            last_role_check = Instant::now();
            if !election.lock_free() {
                election.primary_seen = Instant::now();
                election.end_stale_holder();
            } else {
                let ref_t = election.primary_seen.max(election.started);
                if (election.preferred
                    || ref_t.elapsed().as_secs_f64() >= SECONDARY_TAKEOVER_SECS)
                    && election.try_serve()
                {
                    eprintln!(
                        "lockui: saver at {},{}: no primary left, this one serves the sign-in now",
                        win_rect.x, win_rect.y
                    );
                    view.secondary = false;
                    dirty = true;
                }
            }
            if view.secondary {
                if let Ok(txt) = fs::read_to_string(&election.state_path) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        if let Some(st) = v.get("state").and_then(|s| s.as_str()) {
                            if election.last_primary_state.as_deref() != Some(st) {
                                election.last_primary_state = Some(st.to_string());
                                view.slide_to(if st == "lock" { 0.0 } else { 1.0 });
                                dirty = true;
                            }
                        }
                    }
                }
            }
        }

        // Timed info / note expiry
        let now = Instant::now();
        if !view.info.is_empty() && view.info_until.map(|u| now >= u).unwrap_or(false) {
            view.info.clear();
            view.info_until = None;
            dirty = true;
        }
        if !view.note.is_empty() && view.note_until.map(|u| now >= u).unwrap_or(false) {
            view.note.clear();
            view.note_until = None;
            dirty = true;
        }

        if view.tick_animation() {
            dirty = true;
        }

        if dirty {
            view.render(&mut surf, &mut text, scale);
            let _ = surf.present(&conn, child_win, gc, depth);
            let _ = conn.flush();
            dirty = false;
            if last_dump_t.elapsed() >= Duration::from_millis(50) || last_dump.is_none() {
                dump_state(
                    &view,
                    &election,
                    surf.width() as i32,
                    surf.height() as i32,
                    auth_client.is_some(),
                    &mut last_dump,
                    &mut last_dump_t,
                );
            }
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    election.cleanup();
    0
}

// ---------------------------------------------------------------------------
// Preview Mode (`--preview`): zero-grab interactive window with CursorManager & About dialog
// ---------------------------------------------------------------------------

/// True for keysyms that type a character: Latin-1, the legacy 8-bit sets
/// (Cyrillic `0x6a1..=0x6ff` for the Ukrainian layout, Greek, …) and Unicode keysyms.
/// Function / modifier / keypad keysyms (`0xfexx`, `0xffxx`) are not printable.
pub fn keysym_is_printable(ks: u32) -> bool {
    match ks {
        0x20..=0x7e | 0xa0..=0xff => true,
        0x100..=0x20ff => true,
        0x0100_0000..=0x0110_ffff => {
            let cp = ks - 0x0100_0000;
            cp >= 0x20 && !(0x7f..=0x9f).contains(&cp)
        }
        _ => false,
    }
}

/// Ctrl+A / Ctrl+U clear the password box on the Latin AND the Ukrainian layout
/// (the physical A key gives Cyrillic_ef, the U key Cyrillic_ghe).
pub fn keysym_is_clear_chord(ks: u32) -> bool {
    matches!(ks, 0x61 | 0x41 | 0x75 | 0x55 | 0x6c6 | 0x6e6 | 0x6c7 | 0x6e7)
}

/// True when poll() reports the X socket as closed or broken (`POLLHUP` / `POLLERR` /
/// `POLLNVAL`). Those bits are always reported, so ignoring them makes a poll loop spin.
pub fn x_fd_hung_up(revents: libc::c_short) -> bool {
    revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

/// Preview poll timeout: 8 ms frames while animating; otherwise sleep until an event
/// (`-1`) when the config file is watched with inotify, else a 1 s stat poll.
pub fn preview_poll_timeout_ms(animating: bool, have_watcher: bool) -> i32 {
    if animating {
        8
    } else if have_watcher {
        -1
    } else {
        1000
    }
}

pub fn run_preview() -> i32 {
    let _ = i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    let sig_pipe = match SignalPipe::install(false, false) {
        Ok(p) => p,
        Err(_) => return 1,
    };
    #[cfg(test)]
    if !settings::test_fence::hidden_display(None) {
        return 1;
    }
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-lockscreen --preview: X11 error: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let sw = u32::from(screen.width_in_pixels).max(800);
    let sh = u32::from(screen.height_in_pixels).max(450);

    let store = WindowGeomStore::for_app(settings::FILES).ok();
    let def_w = (sw / 2).max(640);
    let def_h = (sh / 2).max(360);
    let def_x = ((sw.saturating_sub(def_w)) / 2) as i32;
    let def_y = ((sh.saturating_sub(def_h)) / 2) as i32;
    let geom = store
        .as_ref()
        .and_then(|s| s.load("preview", scale))
        .unwrap_or_else(|| SavedGeom::new(def_x, def_y, def_w, def_h, false, scale));
    let (wx, wy, ww, wh) =
        window_geom::clamp_client_to_workarea(&conn, screen_num, geom.x, geom.y, geom.w, geom.h, 480, 270);

    let win = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        480,
        270,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("nfua-lockscreen --preview: window error: {e}");
            return 1;
        }
    };
    window_geom::set_window_title(&conn, win.window, i18n::tr("Lock screen preview"));
    window_geom::set_wm_class(&conn, win.window, "nfua-lockscreen", "nfua-lockscreen");

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut wheel = WheelCoalescer::new();
    let pkeys = PhysicalKeys::from_connection(&conn);
    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => return 1,
    };

    let cfg_path = settings::config_path();
    let theme_path = theme::theme_file();
    let desktop_cfg_path = settings::desktop_config_path();
    let locale_path = i18n::locale_file();
    let mut cfg_sig = settings::file_signature(&cfg_path);
    let mut theme_sig = settings::file_signature(&theme_path);
    let mut desktop_sig = settings::file_signature(&desktop_cfg_path);
    let mut locale_sig = settings::file_signature(&locale_path);
    let mut view = LockView::new(settings::load_config_from(&cfg_path), false);
    let layout_codes = settings::query_xkb_layouts(None);
    let evdev_map = settings::load_evdev_short_map(Path::new(settings::EVDEV_XML));
    let mut layout_idx = 0usize;
    view.layout = settings::layout_label(
        layout_codes.first().map(String::as_str).unwrap_or("us"),
        Some(&evdev_map),
    );
    // Track the real keyboard group and Caps Lock like the saver does, so the
    // layout indicator and the "Caps Lock is on" hint are truthful in the preview.
    let xkb = XkbMonitor::open(None);
    let xkb_label = |g: usize| {
        let code = layout_codes
            .get(g)
            .or_else(|| layout_codes.first())
            .map(String::as_str)
            .unwrap_or("us");
        settings::layout_label(code, Some(&evdev_map))
    };
    if let Some(ref xm) = xkb {
        let (g, caps) = xm.state();
        layout_idx = g;
        view.layout = xkb_label(g);
        view.caps = caps;
    }
    let minute_fd = MinuteTimerFd::new();
    view.sleep_ok = x11_util::can_suspend();
    view.net_up = x11_util::network_up();

    let preview_accept = env::var("NFUA_LOCK_PREVIEW_ACCEPT").ok().as_deref() == Some("1");
    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, cur_w, cur_h);

    let eff_scale_for = |cw: u32, ch: u32| -> f32 {
        let ratio = (cw as f32 / sw as f32).min(ch as f32 / sh as f32);
        (scale * ratio).max(0.5)
    };

    view.render(&mut surf, &mut text, eff_scale_for(cur_w, cur_h));
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    // inotify on the config file: zero idle wakeups. Without inotify fall back to a
    // 1 s stat poll (the old behaviour).
    let mut cfg_watcher = FileWatcher::new(&[
        cfg_path.clone(),
        theme_path.clone(),
        desktop_cfg_path.clone(),
        locale_path.clone(),
    ])
    .ok();
    let mut last_cfg_poll = Instant::now();
    let mut running = true;
    let mut dirty = false;

    while running && !sig_pipe.terminated() {
        let timeout_ms: i32 = preview_poll_timeout_ms(view.is_animating(), cfg_watcher.is_some());
        let mut pfds = vec![
            libc::pollfd { fd: sig_pipe.raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        let ino_idx = cfg_watcher.as_ref().map(|w| {
            pfds.push(libc::pollfd { fd: w.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            pfds.len() - 1
        });
        let xkb_idx = xkb.as_ref().map(|xm| {
            pfds.push(libc::pollfd { fd: xm.raw_fd(), events: libc::POLLIN, revents: 0 });
            pfds.len() - 1
        });
        let min_idx = minute_fd.as_ref().map(|m| {
            pfds.push(libc::pollfd { fd: m.raw_fd(), events: libc::POLLIN, revents: 0 });
            pfds.len() - 1
        });
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break;
        }
        if pfds[0].revents & libc::POLLIN != 0 {
            sig_pipe.drain();
            if sig_pipe.terminated() {
                break;
            }
        }
        // X server gone: poll() would report the hang-up at once on every turn and
        // the loop would spin a core. Leave instead.
        if x_fd_hung_up(pfds[1].revents) {
            eprintln!("nfua-lockscreen --preview: X connection closed, leaving");
            break;
        }
        let mut cfg_changed = false;
        if let Some(i) = ino_idx {
            if pfds[i].revents & libc::POLLIN != 0 {
                if let Some(ref mut w) = cfg_watcher {
                    let _ = w.drain_changes();
                }
                cfg_changed = true;
            }
        }
        if let (Some(i), Some(xm)) = (xkb_idx, xkb.as_ref()) {
            if pfds[i].revents & libc::POLLIN != 0 {
                xm.drain();
                let (g, caps) = xm.state();
                let lbl = xkb_label(g);
                if lbl != view.layout || caps != view.caps {
                    layout_idx = g;
                    view.layout = lbl;
                    view.caps = caps;
                    dirty = true;
                }
            }
        }
        if let (Some(i), Some(m)) = (min_idx, minute_fd.as_ref()) {
            if pfds[i].revents & libc::POLLIN != 0 {
                // The clock must advance even while the preview sits idle.
                m.drain_and_rearm();
                view.net_up = x11_util::network_up();
                view.refresh_slideshow_if_needed();
                dirty = true;
            }
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(_) => dirty = true,
                Event::ConfigureNotify(ce) => {
                    if ce.window == win.window {
                        let nw = u32::from(ce.width).max(1);
                        let nh = u32::from(ce.height).max(1);
                        if nw != cur_w || nh != cur_h {
                            cur_w = nw;
                            cur_h = nh;
                            surf.ensure_size(&conn, cur_w, cur_h);
                            dirty = true;
                        }
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        running = false;
                    }
                }
                // Window destroyed from outside (e.g. a WM kill): quit instead of
                // lingering as an invisible process.
                Event::DestroyNotify(dn) if dn.window == win.window => {
                    running = false;
                }
                Event::LeaveNotify(_) => {
                    if view.hover.take().is_some() {
                        dirty = true;
                    }
                    cursors.set(&conn, win.window, CursorKind::Arrow);
                }
                Event::MotionNotify(mn) => {
                    if view.slide > 0.0 {
                        let px = f32::from(mn.event_x);
                        let py = f32::from(mn.event_y);
                        let h = view.hit(px, py);
                        if h != view.hover {
                            view.hover = h;
                            dirty = true;
                        }
                        let kind = if view.state == LockState::Busy {
                            CursorKind::Wait
                        } else {
                            match view.hit_for_cursor(px, py).as_deref() {
                                Some("field") => CursorKind::Text,
                                Some(_) => CursorKind::Pointer,
                                None => CursorKind::Arrow,
                            }
                        };
                        cursors.set(&conn, win.window, kind);
                    } else {
                        cursors.set(&conn, win.window, CursorKind::Arrow);
                    }
                }
                Event::ButtonPress(bp) => {
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if wheel.accept(dir, bp.time) && view.state == LockState::Lock {
                            view.enter_signin();
                            dirty = true;
                        }
                        continue;
                    }
                    if bp.detail == 1 {
                        if view.state == LockState::Lock {
                            view.enter_signin();
                            dirty = true;
                        } else {
                            view.pressed = view.hit(f32::from(bp.event_x), f32::from(bp.event_y));
                            dirty = true;
                        }
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    let h = view.hit(f32::from(br.event_x), f32::from(br.event_y));
                    if view.pressed.is_some() && view.pressed == h {
                        if let Some(ref target) = h {
                            if target != "power" && !target.starts_with("menu") {
                                view.power_menu = false;
                            }
                            if target != "a11y" && !target.starts_with("a11y:") {
                                view.a11y_menu = false;
                            }
                            match target.as_str() {
                                "arrow" if view.state == LockState::SignIn && view.dots > 0 => {
                                    view.state = if preview_accept {
                                        LockState::Welcome
                                    } else {
                                        LockState::Wrong
                                    };
                                    view.dots = 0;
                                }
                                "ok" if view.state == LockState::Wrong => {
                                    view.state = LockState::SignIn;
                                }
                                "layout" => {
                                    layout_idx = (layout_idx + 1) % layout_codes.len().max(1);
                                    match xkb.as_ref() {
                                        // Switch the real group (as the saver does); the
                                        // XKB event then refreshes the indicator.
                                        Some(xm) if layout_codes.len() >= 2 => {
                                            xm.lock_group(layout_idx);
                                        }
                                        _ => view.layout = xkb_label(layout_idx),
                                    }
                                }
                                "power" => view.power_menu = !view.power_menu,
                                "a11y" => view.a11y_menu = !view.a11y_menu,
                                "a11y:contrast" => {
                                    view.high_contrast = !view.high_contrast;
                                    view.a11y_menu = false;
                                }
                                "a11y:large_text" => {
                                    view.large_text = !view.large_text;
                                    view.a11y_menu = false;
                                }
                                "a11y:osk" => {
                                    view.osk_visible = !view.osk_visible;
                                    view.a11y_menu = false;
                                }
                                t if t.starts_with("osk:") => {
                                    let key = &t[4..];
                                    if view.state == LockState::SignIn {
                                        match key {
                                            "⌫" => view.dots = view.dots.saturating_sub(1),
                                            "↵" if view.dots > 0 => {
                                                view.state = if preview_accept {
                                                    LockState::Welcome
                                                } else {
                                                    LockState::Wrong
                                                };
                                                view.dots = 0;
                                            }
                                            _ => view.dots = view.dots.saturating_add(1),
                                        }
                                    }
                                }
                                t if t.starts_with("menu:") => {
                                    view.power_menu = false;
                                }
                                _ => {}
                            }
                        }
                    } else if h.is_none() {
                        view.power_menu = false;
                        view.a11y_menu = false;
                    }
                    view.pressed = None;
                    dirty = true;
                }
                Event::KeyPress(kp) => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let ctrl = (u16::from(kp.state) & 0x04) != 0;
                    if ks == XK_F1 {
                        let mut repaint = || {
                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                        };
                        dialogs::show_about_dialog(
                            &conn,
                            screen_num,
                            win.window,
                            &mut text,
                            scale,
                            false,
                            &AboutInfo {
                                app_name: i18n::tr("NFUA Lock Screen"),
                                version: settings::VERSION,
                                summary: i18n::tr("Fail-closed X11 lock screen frontend with smooth curtain, acrylic sign-in, and accessibility controls."),
                                bullets: &[
                                    i18n::tr("Fail-closed xsecurelock + authproto_pam integration"),
                                    i18n::tr("200% HiDPI crisp rendering with zero idle wakeups"),
                                    i18n::tr("Keyboard layout indicator, Power & Accessibility menus"),
                                ],
                                shortcuts: &[
                                    (i18n::tr("Any key / Space"), i18n::tr("Lift lock curtain")),
                                    ("Enter", i18n::tr("Submit password / Dismiss error")),
                                    ("Esc", i18n::tr("Return to lock curtain")),
                                    ("Ctrl+U", i18n::tr("Clear password box")),
                                    ("F1", i18n::tr("About Lock Screen")),
                                ],
                                footer: "NFUA OS",
                            },
                            &mut repaint,
                        );
                        dirty = true;
                        continue;
                    }
                    match view.state {
                        LockState::Lock => {
                            view.enter_signin();
                            if keysym_is_printable(ks) && ks != XK_SPACE && !ctrl {
                                view.dots = 1;
                            }
                            dirty = true;
                        }
                        LockState::Wrong => {
                            if matches!(ks, XK_RETURN | XK_KP_ENTER | XK_ESCAPE | XK_SPACE) {
                                view.state = LockState::SignIn;
                                dirty = true;
                            }
                        }
                        LockState::Welcome => {
                            if ks == XK_ESCAPE {
                                view.enter_lock();
                                dirty = true;
                            }
                        }
                        _ => {
                            if ks == XK_ESCAPE {
                                // Cancel wipes the typed password, like the auth module does.
                                view.dots = 0;
                                view.enter_lock();
                            } else if matches!(ks, XK_RETURN | XK_KP_ENTER) {
                                if view.dots > 0 {
                                    view.state = if preview_accept {
                                        LockState::Welcome
                                    } else {
                                        LockState::Wrong
                                    };
                                    view.dots = 0;
                                }
                            } else if ks == XK_BACKSPACE {
                                if ctrl {
                                    view.dots = 0;
                                } else {
                                    view.dots = view.dots.saturating_sub(1);
                                }
                            } else if ctrl && keysym_is_clear_chord(ks) {
                                view.dots = 0;
                            } else if keysym_is_printable(ks) && !ctrl {
                                view.dots = view.dots.saturating_add(1);
                            }
                            dirty = true;
                        }
                    }
                }
                _ => {}
            }
        }

        if cfg_changed
            || (cfg_watcher.is_none() && last_cfg_poll.elapsed() >= Duration::from_secs(1))
        {
            last_cfg_poll = Instant::now();
            let sig = settings::file_signature(&cfg_path);
            if sig != cfg_sig {
                cfg_sig = sig;
                view.set_explicit_background(settings::user_config_sets_background(&cfg_path));
                view.set_cfg(settings::load_config_from(&cfg_path));
                dirty = true;
            }
            let tsig = settings::file_signature(&theme_path);
            let dsig = settings::file_signature(&desktop_cfg_path);
            if tsig != theme_sig || dsig != desktop_sig {
                theme_sig = tsig;
                desktop_sig = dsig;
                if view.refresh_theme_if_needed() {
                    dirty = true;
                }
            }
            let lsig = settings::file_signature(&locale_path);
            if lsig != locale_sig {
                locale_sig = lsig;
                let _ = i18n::reload_active_locale();
                window_geom::set_window_title(&conn, win.window, i18n::tr("Lock screen preview"));
                dirty = true;
            }
        }

        if view.tick_animation() {
            dirty = true;
        }
        if dirty && running {
            view.render(&mut surf, &mut text, eff_scale_for(cur_w, cur_h));
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
            dirty = false;
        }
    }

    if let Some(ref s) = store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window)
        {
            let _ = s.save("preview", SavedGeom::new(ox, oy, ow, oh, false, scale));
        }
    }
    cursors.release(&conn);
    surf.release(&conn);
    0
}

// ---------------------------------------------------------------------------
// Demo Mode (`--demo <STATE> [--time ...] [--user ...] [--shot FILE] [--hard-pixel]`)
// ---------------------------------------------------------------------------

pub const DEMO_STATES: &[&str] = &[
    "lock",
    "lock-12h",
    "slide",
    "signin",
    "typing",
    "busy",
    "caps",
    "layout-ua",
    "wrong",
    "power",
    "power-sleep",
    "other-user",
    "plain-signin",
    "minimal",
    "welcome",
    "locked-out",
    "power-failed",
    "secondary",
    "a11y",
];

pub struct DemoOpts {
    pub state: String,
    pub time_str: String,
    pub user_override: Option<String>,
    pub shot_path: Option<PathBuf>,
    pub hard_pixel: bool,
    pub scale_override: Option<f32>,
    pub size_override: Option<(u32, u32)>,
}

pub fn apply_demo_preset(view: &mut LockView, cfg: &mut LockConfig, state_name: &str) -> Option<&'static str> {
    let mut cursor_target: Option<&'static str> = None;
    match state_name {
        "lock" => {
            view.state = LockState::Lock;
            view.slide = 0.0;
        }
        "lock-12h" => {
            cfg.clock_24h = false;
            view.state = LockState::Lock;
            view.slide = 0.0;
        }
        "slide" => {
            view.state = LockState::SignIn;
            view.slide = 0.42;
        }
        "signin" => {
            view.state = LockState::SignIn;
            view.slide = 1.0;
        }
        "typing" => {
            view.state = LockState::SignIn;
            view.slide = 1.0;
            view.dots = 9;
            view.hover = Some("arrow".to_string());
            cursor_target = Some("arrow");
        }
        "busy" => {
            view.state = LockState::Busy;
            view.slide = 1.0;
            view.dots = 9;
        }
        "caps" => {
            view.state = LockState::SignIn;
            view.slide = 1.0;
            view.dots = 3;
            view.caps = true;
        }
        "layout-ua" => {
            view.state = LockState::SignIn;
            view.slide = 1.0;
            view.dots = 5;
            view.layout = "УКР".to_string();
        }
        "wrong" => {
            view.state = LockState::Wrong;
            view.slide = 1.0;
            view.hover = Some("ok".to_string());
            cursor_target = Some("ok");
        }
        "power" => {
            view.state = LockState::SignIn;
            view.slide = 1.0;
            view.power_menu = true;
            view.hover = Some("menu:Shut down".to_string());
            cursor_target = Some("menu:Shut down");
        }
        "power-sleep" => {
            view.state = LockState::SignIn;
            view.slide = 1.0;
            view.power_menu = true;
            view.sleep_ok = true;
            view.hover = Some("menu:Sleep".to_string());
            cursor_target = Some("menu:Sleep");
        }
        "other-user" => {
            view.state = LockState::SignIn;
            view.slide = 1.0;
            view.hover = Some("user:other".to_string());
            cursor_target = Some("user:other");
        }
        "plain-signin" => {
            cfg.signin_picture = false;
            view.state = LockState::SignIn;
            view.slide = 1.0;
        }
        "minimal" => {
            cfg.show_power = false;
            cfg.show_network = false;
            cfg.show_switch_user = false;
            view.state = LockState::SignIn;
            view.slide = 1.0;
        }
        "welcome" => {
            view.state = LockState::Welcome;
            view.slide = 1.0;
        }
        "locked-out" => {
            view.state = LockState::Wrong;
            view.slide = 1.0;
            view.wrong_text =
                i18n::tr("The account is locked due to 3 failed logins.\n(10 minutes left to unlock)")
                    .to_string();
        }
        "power-failed" => {
            view.state = LockState::SignIn;
            view.slide = 1.0;
            view.info = i18n::tr("Couldn't shut down. Call to PowerOff failed: Interactive authentication required.")
                .to_string();
        }
        "secondary" => {
            view.state = LockState::Lock;
            view.slide = 0.0;
            view.secondary = true;
        }
        "a11y" => {
            view.state = LockState::SignIn;
            view.slide = 1.0;
            view.a11y_menu = true;
            view.hover = Some("a11y:contrast".to_string());
            cursor_target = Some("a11y:contrast");
        }
        _ => {}
    }
    view.set_cfg(cfg.clone());
    cursor_target
}

pub fn run_demo(opts: DemoOpts) -> i32 {
    let _ = i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    if !DEMO_STATES.contains(&opts.state.as_str()) {
        eprintln!(
            "nfua-lockscreen --demo: unknown state {:?} (known: {})",
            opts.state,
            DEMO_STATES.join(", ")
        );
        return 2;
    }
    let disp = env::var("DISPLAY").unwrap_or_default();
    let disp_base = disp.split('.').next().unwrap_or("");
    if disp_base == ":0" || disp_base.is_empty() {
        eprintln!("nfua-lockscreen --demo: refusing to draw demo pictures on the real screen ({disp:?})");
        return 1;
    }

    #[cfg(test)]
    if !settings::test_fence::hidden_display(None) {
        return 1;
    }
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-lockscreen --demo: cannot connect to X11 ({disp}): {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let scale = opts
        .scale_override
        .unwrap_or_else(|| detect_scale_strict(Some(&conn), screen_num));
    let (w, h) = opts.size_override.unwrap_or((
        u32::from(screen.width_in_pixels).max(640),
        u32::from(screen.height_in_pixels).max(360),
    ));

    let mut cfg = settings::load_config();
    if opts.hard_pixel {
        cfg.smooth_text = false;
    }
    let mut view = LockView::new(cfg.clone(), true);
    if let Some(u) = opts.user_override {
        view.user_name = u;
    }
    view.fixed_clock = FixedClock::parse(&opts.time_str);
    let cursor_target = apply_demo_preset(&mut view, &mut cfg, &opts.state);

    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("nfua-lockscreen --demo: TextEngine unavailable");
            return 1;
        }
    };
    let (win, gc) = match shm_surface::create_popup_window(
        &conn,
        screen_num,
        0,
        0,
        w as u16,
        h as u16,
        EventMask::EXPOSURE,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("nfua-lockscreen --demo: {e}");
            return 1;
        }
    };

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, w, h);
    view.render(&mut surf, &mut text, scale);
    if let Some(target) = cursor_target {
        if let Some(r) = view.rects.get(target).copied() {
            view.cursor_pos = Some((r.cx() + 6.0 * scale, r.cy() + 4.0 * scale));
            view.render(&mut surf, &mut text, scale);
        }
    }

    let _ = conn.map_window(win);
    let _ = surf.present(&conn, win, gc, screen.root_depth);
    let _ = conn.flush();

    let rc = if let Some(ref sp) = opts.shot_path {
        if let Some(parent) = sp.parent() {
            let _ = fs::create_dir_all(parent);
        }
        match surf.save_png(sp) {
            Ok(()) => {
                println!("shot {}", sp.display());
                0
            }
            Err(e) => {
                eprintln!("nfua-lockscreen --demo: failed to save PNG: {e}");
                1
            }
        }
    } else {
        0
    };

    surf.release(&conn);
    rc
}
