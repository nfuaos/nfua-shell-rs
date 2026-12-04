//! `nfua-sessiond`: session supervisor, XSETTINGS manager and global hotkey daemon.
//!
//! One thread, one `poll(2)` loop over the X11 connection, the IPC socket, `inotify` and a
//! signal pipe. It sleeps until something happens.

pub mod accessx;
pub mod config;
pub mod hotkeys;
pub mod inputprefs;
pub mod keyrepeat;
pub mod keysyms;
pub mod mimelock;
pub mod rawkeys;
pub mod supervisor;
pub mod xsettings;

use std::env;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, LineServer};
use nfua_common_rs::{cli, config as store, lockwatch, paths};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ChangeWindowAttributesAux, ConnectionExt, EventMask, Mapping};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use config::{SessionConfig, APP};
use hotkeys::{Binding, HotkeyEngine};
use inputprefs::InputPrefs;
use mimelock::MimeLock;
use supervisor::Supervisor;
use xsettings::{Sources, XSettingsServer};

type AnyError = Box<dyn std::error::Error>;

pub(crate) fn log(msg: &str) {
    eprintln!("{APP}: {msg}");
}

const HELP: &str = "\
nfua-sessiond: session supervisor, XSETTINGS server and global hotkeys

  --start [--replace]          run the session (window manager, shell, autostart)
  --xsettings-only [--replace] only publish XSETTINGS and RESOURCE_MANAGER
  --status                     state as JSON
  --logout                     end the session
  --reboot | --poweroff        end the session, then restart or turn off the PC
  --reload                     read settings and hotkeys again
  --reload-xsettings | --reload-hotkeys
  --import-shortcuts FILE      add the hotkeys of an old shortcut file (XML)
  --get KEY | --set KEY VALUE | --keys [--json]
  --version | --help";

// ------------------------------------------------------------------------------ signals

static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(sig: libc::c_int) {
    // SAFETY: only async-signal-safe calls; errno is put back for the interrupted code.
    unsafe {
        let errno = *libc::__errno_location();
        let byte = sig as u8;
        libc::write(SIGNAL_FD.load(Ordering::Relaxed), (&raw const byte).cast(), 1);
        *libc::__errno_location() = errno;
    }
}

/// Turn SIGCHLD and the ending signals into bytes on a pipe; returns its read end.
fn install_signals() -> io::Result<RawFd> {
    let mut fds = [0; 2];
    // SAFETY: valid array for pipe2; the handler only touches the write end.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) != 0 {
            return Err(io::Error::last_os_error());
        }
        SIGNAL_FD.store(fds[1], Ordering::Relaxed);
        for sig in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            act.sa_flags = libc::SA_RESTART | if sig == libc::SIGCHLD { libc::SA_NOCLDSTOP } else { 0 };
            if libc::sigaction(sig, &act, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(fds[0])
}

fn drain_signals(fd: RawFd) -> Vec<i32> {
    let mut buf = [0u8; 64];
    let mut out = Vec::new();
    loop {
        // SAFETY: reads into a valid buffer from our own non-blocking pipe.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            return out;
        }
        out.extend(buf[..n as usize].iter().map(|&b| i32::from(b)));
    }
}

// ------------------------------------------------------------------------------ file watch

/// [`FileWatcher`] that starts over when one of its folders was replaced and then reports every
/// file, so a swapped configuration folder is always read again as a whole.
struct Watch {
    files: Vec<PathBuf>,
    inner: FileWatcher,
    folders: Vec<Option<u64>>,
}

impl Watch {
    fn new(files: Vec<PathBuf>) -> io::Result<Self> {
        let inner = FileWatcher::new(&files)?;
        let folders = Self::inodes(&files);
        Ok(Self { files, inner, folders })
    }

    fn inodes(files: &[PathBuf]) -> Vec<Option<u64>> {
        files
            .iter()
            .map(|f| f.parent().and_then(|d| d.metadata().ok()).map(|m| m.ino()))
            .collect()
    }

    fn changes(&mut self) -> Vec<PathBuf> {
        let hits = self.inner.drain_changes();
        let now = Self::inodes(&self.files);
        if now != self.folders {
            match Self::new(self.files.clone()) {
                Ok(fresh) => *self = fresh,
                // Out of watches: the new folders count as seen anyway, or every later wake-up
                // (each raw key press, too) would read all files again.
                Err(_) => self.folders = now,
            }
            return self.files.clone();
        }
        hits
    }
}

// ------------------------------------------------------------------------------ the daemon

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    Logout,
    Reboot,
    Poweroff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Session,
    XSettingsOnly,
}

struct Daemon {
    mode: Mode,
    cfg: SessionConfig,
    raw_cfg: Map<String, Value>,
    conn: RustConnection,
    root: u32,
    xs: Option<XSettingsServer>,
    keys: Option<HotkeyEngine>,
    sup: Supervisor,
    hotkey_error: Option<String>,
    /// The input settings in force.
    input: InputPrefs,
    watching_devices: bool,
    mime_lock: MimeLock,
    wm_check: u32,
    /// Root PropertyNotify is selected so `_NET_SUPPORTING_WM_CHECK` wakes the loop at once.
    watching_root: bool,
    /// `dbus-update-activation-environment`, running beside the window manager's start.
    activation: ActivationSync,
    ending: Option<Ending>,
    x_gone: bool,
}

impl Daemon {
    fn load_config(&mut self) {
        match store::read_checked(&config::config_file()) {
            Ok(raw) => {
                self.cfg = SessionConfig::from_map(&raw);
                self.raw_cfg = raw;
            }
            Err(why) => log(&format!("kept the old settings: {why}")),
        }
    }

    /// Bring the keyboard repeat in line with the settings. Keyboards that come later start with their
    /// own values, so this also runs when the keyboard mapping changes.
    fn apply_key_repeat(&self) {
        if self.mode == Mode::Session {
            if let Err(e) = self.cfg.key_repeat().apply() {
                log(&format!("key repeat: {e}"));
            }
        }
    }

    /// Bring mouse, touchpad and accessibility keys in line with the settings when those changed. What
    /// the user switches elsewhere (five times Shift) stays until then.
    fn apply_input(&mut self) {
        let want = InputPrefs::from_config(&self.cfg);
        if self.mode != Mode::Session || want == self.input {
            return;
        }
        if want.keys != self.input.keys {
            if let Err(e) = want.apply_keys() {
                log(&format!("accessibility keys: {e}"));
            }
        }
        self.input = want;
        self.apply_pointers();
        if want.has_pointer() && !self.watching_devices {
            match inputprefs::watch_devices(&self.conn, self.root) {
                Ok(()) => self.watching_devices = true,
                Err(e) => log(&format!("watching for new devices: {e}")),
            }
        }
    }

    fn apply_pointers(&self) {
        if let Err(e) = self.input.apply_pointers() {
            log(&format!("mouse settings: {e}"));
        }
    }

    /// Put locked default applications back when the pause after a change is over.
    fn tick_mime_lock(&mut self, now: Instant) {
        match self.mime_lock.tick(now) {
            Ok(None) => {}
            Ok(Some(done)) => {
                log(&format!("default applications restored: {}", done.types.join(", ")));
                if done.notify && !self.sup.stopping() {
                    self.tell_restored(done.types.len());
                }
            }
            Err(e) => log(&format!("default applications: {e}")),
        }
    }

    fn tell_restored(&mut self, n: usize) {
        if paths::in_automation() && !paths::in_test() {
            return;
        }
        let body = format!(
            "Another program changed {n} file type{}. Your choice was put back. \
             To allow such changes, turn off Lock Default Apps in Settings.",
            if n == 1 { "" } else { "s" }
        );
        let argv = ["notify-send", "-a", "Settings", "Default apps restored", &body].map(String::from);
        if let Err(e) = self.sup.run_app(&argv) {
            log(&format!("notify-send: {e}"));
        }
    }

    fn reload_xsettings(&mut self) -> Result<bool, String> {
        match &mut self.xs {
            Some(xs) => xs.reload(&self.conn, &self.cfg).map_err(|e| e.to_string()),
            None => Ok(false),
        }
    }

    fn reload_hotkeys(&mut self) -> Result<usize, String> {
        let Some(engine) = &mut self.keys else { return Ok(0) };
        let list = if self.cfg.flag("hotkeys") {
            match hotkeys::load_hotkeys(&config::hotkeys_file()) {
                Ok(list) => list.unwrap_or_else(hotkeys::default_hotkeys),
                Err(why) => {
                    // The working hotkeys stay while the file is broken.
                    self.hotkey_error = Some(why.clone());
                    return Err(why);
                }
            }
        } else {
            Vec::new()
        };
        self.hotkey_error = None;
        engine
            .set_hotkeys(&self.conn, &list)
            .map_err(|e| e.to_string())?;
        Ok(engine.bindings().len())
    }

    fn reload_all(&mut self) -> Result<(), String> {
        self.load_config();
        self.apply_key_repeat();
        self.apply_input();
        let a = self.reload_xsettings();
        let b = self.reload_hotkeys();
        a.map(|_| ())?;
        b.map(|_| ())
    }

    fn end(&mut self, how: Ending) -> &'static str {
        if self.ending.is_some() {
            return "OK already ending";
        }
        self.ending = Some(how);
        self.sup.begin_stop(Instant::now());
        "OK ending the session"
    }

    /// Handle all X events, including those queued while requests were answered. Returns
    /// `false` when the XSETTINGS role was lost.
    fn drain_x(&mut self) -> bool {
        let mut keep = true;
        loop {
            // Flushing may read events, so it comes before the look at the queue.
            if self.conn.flush().is_err() {
                self.x_gone = true;
                return keep;
            }
            let mut handled = false;
            let mut remap = false;
            let mut plugged = false;
            loop {
                let ev = match self.conn.poll_for_event() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => {
                        let Some(hit) = self.keys.as_mut().and_then(HotkeyEngine::next_raw) else { break };
                        let job = hit.map(Binding::job);
                        self.run_hotkey(job);
                        continue;
                    }
                    Err(_) => {
                        self.x_gone = true;
                        return keep;
                    }
                };
                handled = true;
                if self.xs.as_ref().is_some_and(|x| x.lost_to(&ev)) {
                    keep = false;
                    continue;
                }
                match ev {
                    Event::KeyPress(k) => {
                        let job = self.keys.as_mut().and_then(|e| e.on_press(&k)).map(Binding::job);
                        self.run_hotkey(job);
                    }
                    Event::XinputRawKeyPress(k) => {
                        if let Some(e) = &mut self.keys {
                            e.on_raw(&self.conn, k.detail, k.time);
                        }
                    }
                    Event::KeyRelease(k) => {
                        if let Some(e) = &mut self.keys {
                            e.on_release(&k);
                        }
                    }
                    Event::XinputHierarchy(h) => plugged |= inputprefs::device_added(&h),
                    Event::MappingNotify(m) => remap |= m.request != Mapping::POINTER,
                    _ => {}
                }
            }
            if remap {
                self.apply_key_repeat();
            }
            if plugged {
                self.apply_pointers();
            }
            if let (true, Some(e)) = (remap, &mut self.keys) {
                if let Err(err) = e.regrab(&self.conn) {
                    log(&format!("grabbing the hotkeys again: {err}"));
                }
            }
            if !handled {
                return keep;
            }
        }
    }

    /// Run a hotkey's command (`accel`, `argv`), the same way for ordinary and raw presses.
    fn run_hotkey(&mut self, job: Option<(String, Vec<String>)>) {
        let Some((accel, argv)) = job else { return };
        if self.sup.stopping() {
            return;
        }
        if !hotkeys::allowed_while_locked(&argv) && lockwatch::is_session_locked() {
            log(&format!("{accel}: not run, the session is locked"));
            return;
        }
        if let Err(e) = self.sup.run_app(&argv) {
            log(&format!("{accel}: {e}"));
        }
    }

    fn files_changed(&mut self, changed: &[PathBuf]) {
        let (mime, changed): (Vec<_>, Vec<_>) =
            changed.iter().cloned().partition(|p| [mimelock::lock_file(), mimelock::mimeapps_file()].contains(p));
        if !mime.is_empty() {
            self.mime_lock.touched(Instant::now());
        }
        if changed.is_empty() {
            return;
        }
        let cfg = changed.contains(&config::config_file());
        let keys = changed.contains(&config::hotkeys_file());
        let was = self.cfg.flag("hotkeys");
        if cfg {
            self.load_config();
            self.apply_key_repeat();
            self.apply_input();
        }
        if cfg || changed.len() > usize::from(keys) {
            if let Err(e) = self.reload_xsettings() {
                log(&e);
            }
        }
        if keys || self.cfg.flag("hotkeys") != was {
            if let Err(e) = self.reload_hotkeys() {
                log(&e);
            }
        }
    }

    /// Wake on root property changes while the window manager is awaited, and stop afterwards.
    fn watch_root(&mut self, on: bool) {
        if self.x_gone || self.watching_root == on {
            return;
        }
        let mask = if on { EventMask::PROPERTY_CHANGE } else { EventMask::NO_EVENT };
        let aux = ChangeWindowAttributesAux::new().event_mask(mask);
        if self.conn.change_window_attributes(self.root, &aux).is_ok() {
            self.watching_root = on;
        }
    }

    fn wm_ready(&self) -> bool {
        self.conn
            .get_property(false, self.root, self.wm_check, AtomEnum::WINDOW, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.value_len > 0)
    }

    fn state(&self) -> Map<String, Value> {
        let xs = self.xs.as_ref().map(|x| {
            let values: Map<String, Value> = x
                .settings()
                .iter()
                .map(|s| {
                    let v = match &s.value {
                        xsettings::SettingValue::Int(i) => json!(i),
                        xsettings::SettingValue::Str(t) => json!(t),
                        xsettings::SettingValue::Color(c) => json!(c),
                    };
                    (s.name.clone(), v)
                })
                .collect();
            json!({"window": x.window(), "serial": x.serial(), "values": values})
        });
        let mut m = Map::new();
        m.insert(
            "mode".into(),
            json!(if self.mode == Mode::Session { "session" } else { "xsettings-only" }),
        );
        m.insert("display".into(), json!(env::var("DISPLAY").unwrap_or_default()));
        m.insert("xsettings".into(), xs.unwrap_or(Value::Null));
        m.insert(
            "hotkeys".into(),
            self.keys.as_ref().map_or(Value::Null, HotkeyEngine::status),
        );
        m.insert("hotkeys_error".into(), json!(self.hotkey_error));
        m.insert("session".into(), self.sup.status());
        m
    }

    /// Answer one IPC line from the process `peer` (0 when unknown).
    fn command(&mut self, line: &str, peer: u32) -> Option<String> {
        let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
        let verb = verb.trim_start_matches("--").to_ascii_uppercase();
        // The command line refuses this as well, but a raw socket client would get past it.
        if matches!(verb.as_str(), "LOGOUT" | "QUIT" | "REBOOT" | "POWEROFF")
            && !paths::in_test()
            && peer_in_automation(peer)
        {
            log(&format!("{verb} from pid {peer} refused: automation session"));
            return Some("ERR refused: an automation session may not end the session".into());
        }
        let done = |r: Result<String, String>| match r {
            Ok(t) => format!("OK {t}"),
            Err(e) => format!("ERR {e}"),
        };
        let session = self.mode == Mode::Session;
        Some(match verb.as_str() {
            "LOGOUT" | "QUIT" => self.end(Ending::Logout).into(),
            "REBOOT" if session => self.end(Ending::Reboot).into(),
            "POWEROFF" if session => self.end(Ending::Poweroff).into(),
            "REBOOT" | "POWEROFF" => "ERR this instance does not run the session".into(),
            "RELOAD" => done(self.reload_all().map(|()| "reloaded".into())),
            "RELOAD-XSETTINGS" => {
                self.load_config();
                done(self.reload_xsettings().map(|c| if c { "changed" } else { "unchanged" }.into()))
            }
            "RELOAD-HOTKEYS" => done(self.reload_hotkeys().map(|n| format!("{n} hotkeys"))),
            "IMPORT-SHORTCUTS" => {
                let r = hotkeys::import_into(Path::new(rest.trim()), &config::hotkeys_file());
                if r.is_ok() {
                    if let Err(e) = self.reload_hotkeys() {
                        log(&e);
                    }
                }
                done(r.map(|v| v.to_string()))
            }
            "STATUS" | "GET" | "SET" | "SETMANY" | "DO" => {
                let hook = if rest.is_empty() { verb } else { format!("{verb} {rest}") };
                let mut changes = Map::new();
                let state = self.state();
                let raw = self.raw_cfg.clone();
                let reply = cli::serve_hook(
                    &hook,
                    &config::key_table(),
                    || raw.clone(),
                    |k, v| {
                        let one = Map::from_iter([(k.to_string(), v.clone())]);
                        store::merge_write(&config::config_file(), &one, &[], false)?;
                        changes.insert(k.to_string(), v);
                        Ok(())
                    },
                    || state.clone(),
                );
                if !changes.is_empty() {
                    self.files_changed(&[config::config_file()]);
                }
                reply?
            }
            _ => return None,
        })
    }

    /// Run until the session ends.
    fn run(&mut self, mut server: Option<LineServer>, signals: RawFd) -> Result<(), AnyError> {
        let mut files = Sources::watched_files();
        files.push(config::config_file());
        if self.keys.is_some() {
            files.push(config::hotkeys_file());
        }
        if self.mode == Mode::Session {
            files.extend([mimelock::lock_file(), mimelock::mimeapps_file()]);
            self.mime_lock.start(Instant::now());
        }
        let mut watch = Watch::new(files)?;
        loop {
            for sig in drain_signals(signals) {
                if sig != libc::SIGCHLD {
                    self.end(Ending::Logout);
                }
            }
            let now = Instant::now();
            for (pid, exit) in supervisor::reap_children() {
                self.sup.on_exit(pid, exit, now);
            }
            if let Some(s) = &mut server {
                s.poll_once(|line, peer| self.command(line, peer));
            }
            let changed = watch.changes();
            self.files_changed(&changed);
            self.tick_mime_lock(now);

            self.sup.set_env_pending(self.activation.pending(now));
            let waiting = self.sup.waiting_for_wm();
            self.watch_root(waiting);
            let wm_ready = waiting && !self.x_gone && self.wm_ready();
            self.sup.tick(now, wm_ready);
            if waiting && !self.sup.waiting_for_wm() {
                self.watch_root(false);
            }

            // Last, because everything above may have queued events.
            if !self.x_gone && !self.drain_x() {
                log("another XSETTINGS manager took over");
                if self.mode == Mode::XSettingsOnly {
                    // The socket goes first: the new manager binds it once our window is gone.
                    server = None;
                    self.end(Ending::Logout);
                }
                if let Some(xs) = self.xs.take() {
                    xs.release(&self.conn);
                }
            }
            if self.x_gone && self.ending.is_none() {
                log("the display is gone");
                self.end(Ending::Logout);
            }
            if self.ending.is_some() && self.sup.all_gone() {
                return Ok(());
            }
            self.wait(&server, &watch, signals);
        }
    }

    fn wait(&self, server: &Option<LineServer>, watch: &Watch, signals: RawFd) {
        let mut fds = vec![signals, watch.inner.as_raw_fd()];
        if !self.x_gone {
            fds.push(self.conn.stream().as_raw_fd());
        }
        if let Some(s) = server {
            fds.push(s.listener_fd());
            fds.extend(s.client_fds());
        }
        let mut pfds: Vec<libc::pollfd> = fds
            .into_iter()
            .map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
            .collect();
        let now = Instant::now();
        let due = [self.sup.next_deadline(now), self.mime_lock.deadline(), self.activation.deadline()]
            .into_iter()
            .flatten()
            .min();
        let timeout = due.map_or(-1, |at| {
            let left = at.saturating_duration_since(now);
            // Rounded up, or the last millisecond would be spent spinning.
            left.as_micros().div_ceil(1000).min(3_600_000) as libc::c_int
        });
        // SAFETY: a valid array of pollfd; EINTR simply ends the wait.
        unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
    }
}

// ------------------------------------------------------------------------------ IPC peers

/// Environment variables that mark an automation session. `nfua_common_rs::paths` keeps the same
/// list privately and only for its own process.
fn env_is_automation(blob: &[u8]) -> bool {
    const PREFIXES: &[&[u8]] = &[b"CLAUDE", b"ANTIGRAVITY_", b"AGY_"];
    blob.split(|&b| b == 0).any(|pair| {
        let Some(eq) = pair.iter().position(|&b| b == b'=') else { return false };
        let (key, value) = (&pair[..eq], &pair[eq + 1..]);
        !value.is_empty()
            && (PREFIXES.iter().any(|p| key.starts_with(p)) || (key == b"NFUA_AUTOMATION" && value != b"0"))
    })
}

/// Parent pid from a `/proc/<pid>/stat` line (the name in brackets may hold anything).
fn parent_from_stat(stat: &str) -> Option<u32> {
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// Whether the IPC peer `pid` or one of its ancestors runs in an automation session. The walk ends at
/// this daemon (programs it started), at the service manager or at pid 1.
fn peer_in_automation(pid: u32) -> bool {
    peer_in_automation_in(Path::new("/proc"), pid, std::process::id())
}

fn peer_in_automation_in(proc_root: &Path, mut pid: u32, me: u32) -> bool {
    for _ in 0..64 {
        if pid <= 1 || pid == me {
            return false;
        }
        let dir = proc_root.join(pid.to_string());
        if std::fs::read_to_string(dir.join("comm")).is_ok_and(|c| c.trim() == "systemd") {
            return false;
        }
        if std::fs::read(dir.join("environ")).is_ok_and(|env| env_is_automation(&env)) {
            return true;
        }
        match std::fs::read_to_string(dir.join("stat")).ok().as_deref().and_then(parent_from_stat) {
            Some(parent) => pid = parent,
            None => return false,
        }
    }
    false
}

// ------------------------------------------------------------------------------ start-up

/// Automation may only touch private displays (number 100 and up) and never the power state.
fn display_refusal() -> Option<String> {
    let private = ipc::display_id(None).parse::<u32>().is_ok_and(|n| n >= 100);
    (paths::in_automation() && !private)
        .then(|| "refused: an automation session may only use a private display".to_string())
}

fn apply_environment(cfg: &SessionConfig) -> Vec<String> {
    let dir = paths::xdg_base(paths::XdgKind::Config).join("environment.d");
    for (k, v) in supervisor::read_environment_d(&dir, &|n| env::var(n).ok()) {
        env::set_var(k, v);
    }
    let current = env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    if current.is_empty() {
        env::set_var("XDG_CURRENT_DESKTOP", cfg.text("desktop_name"));
    }
    if env::var_os("XDG_SESSION_TYPE").is_none() {
        env::set_var("XDG_SESSION_TYPE", "x11");
    }
    env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Longest wait for `dbus-update-activation-environment` before the shell goes on without it.
const ACTIVATION_WAIT: Duration = Duration::from_secs(3);

/// `dbus-update-activation-environment`, run beside the window manager instead of before it.
///
/// It used to block the start of the session for up to three seconds before the window manager
/// was even spawned; now only the shell services (which may start D-Bus services on demand and
/// need the display in that environment) wait for it.
#[derive(Default)]
struct ActivationSync {
    child: Option<Child>,
    deadline: Option<Instant>,
}

impl ActivationSync {
    /// Tell D-Bus and the user's service manager about this display, so services they start on
    /// demand find it. Never done by tests or automation: the bus could be the real one.
    fn start() -> Self {
        if paths::in_test() || paths::in_automation() || env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
            return Self::default();
        }
        let names = ["DISPLAY", "XAUTHORITY", "XDG_CURRENT_DESKTOP", "XDG_SESSION_TYPE", "XDG_SESSION_ID", "PATH"]
            .into_iter()
            .filter(|n| env::var_os(n).is_some());
        let mut cmd = Command::new("dbus-update-activation-environment");
        cmd.arg("--systemd").args(names);
        Self::spawn(cmd, Instant::now() + ACTIVATION_WAIT)
    }

    fn spawn(mut cmd: Command, deadline: Instant) -> Self {
        let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).spawn().ok();
        Self { deadline: child.as_ref().map(|_| deadline), child }
    }

    /// Still running (never blocks). Past the deadline the helper is killed.
    ///
    /// The main loop's `waitpid(-1)` may reap it first; `try_wait` then fails with ECHILD,
    /// which also means it is over.
    fn pending(&mut self, now: Instant) -> bool {
        let Some(child) = &mut self.child else { return false };
        let running = matches!(child.try_wait(), Ok(None));
        if running && self.deadline.is_some_and(|d| now < d) {
            return true;
        }
        if running {
            log("dbus-update-activation-environment took too long; going on without it");
            let _ = child.kill();
            let _ = child.wait();
        }
        self.child = None;
        self.deadline = None;
        false
    }

    /// When the loop must look again at the latest.
    fn deadline(&self) -> Option<Instant> {
        self.child.as_ref().and(self.deadline)
    }
}

/// Restart or turn off the PC. A test or automation session only leaves a note.
fn power(verb: &str) -> i32 {
    if paths::in_test() || paths::in_automation() {
        let note = paths::runtime_dir().join("nfua-sessiond.power");
        let _ = std::fs::write(note, format!("{verb}\n"));
        return 0;
    }
    match Command::new("systemctl").arg(verb).stdin(Stdio::null()).status() {
        Ok(s) if s.success() => 0,
        Ok(s) => {
            log(&format!("systemctl {verb}: {s}"));
            1
        }
        Err(e) => {
            log(&format!("systemctl {verb}: {e}"));
            1
        }
    }
}

/// The socket of a manager that is just leaving may linger for a moment.
fn bind_socket(wait: Duration) -> io::Result<Option<LineServer>> {
    let end = Instant::now() + wait;
    loop {
        match LineServer::bind(&config::socket_path())? {
            None if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            other => return Ok(other),
        }
    }
}

fn run_daemon(mode: Mode, replace: bool) -> Result<i32, AnyError> {
    if let Some(why) = display_refusal() {
        return Err(why.into());
    }
    let raw_cfg = store::read_checked(&config::config_file()).unwrap_or_else(|why| {
        log(&format!("using default settings: {why}"));
        Map::new()
    });
    let cfg = SessionConfig::from_map(&raw_cfg);

    let mut server = None;
    if mode == Mode::Session {
        server = bind_socket(Duration::ZERO)?;
        if server.is_none() {
            return Err("already running".into());
        }
    }
    let signals = install_signals()?;
    let (desktops, activation) = if mode == Mode::Session {
        let list = apply_environment(&cfg);
        (list, ActivationSync::start())
    } else {
        (Vec::new(), ActivationSync::default())
    };

    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let wm_check = conn
        .intern_atom(false, b"_NET_SUPPORTING_WM_CHECK")?
        .reply()?
        .atom;
    let xs = if mode == Mode::XSettingsOnly || cfg.flag("xsettings") {
        match XSettingsServer::acquire(&conn, screen, replace, &cfg) {
            Ok(x) => Some(x),
            Err(e) if mode == Mode::Session => {
                log(&format!("no XSETTINGS: {e}"));
                None
            }
            Err(e) => return Err(e.to_string().into()),
        }
    } else {
        None
    };
    if mode == Mode::XSettingsOnly {
        server = bind_socket(Duration::from_millis(500))?;
        if server.is_none() {
            log("another instance answers on the socket; this one only serves XSETTINGS");
        }
    }

    let sup = Supervisor::new(&cfg);
    let mut daemon = Daemon {
        mode,
        cfg,
        raw_cfg,
        conn,
        root,
        xs,
        keys: (mode == Mode::Session).then(|| HotkeyEngine::new(root)),
        sup,
        hotkey_error: None,
        input: InputPrefs::default(),
        watching_devices: false,
        mime_lock: MimeLock::default(),
        wm_check,
        watching_root: false,
        activation,
        ending: None,
        x_gone: false,
    };
    if mode == Mode::Session {
        let (xml, target) = (config::legacy_shortcuts_xml(), config::hotkeys_file());
        if daemon.cfg.flag("import_legacy_hotkeys") && !target.exists() && xml.exists() {
            match hotkeys::import_into(&xml, &target) {
                Ok(r) => log(&format!("old shortcuts imported: {r}")),
                Err(e) => log(&format!("old shortcuts not imported: {e}")),
            }
        }
        if let Err(e) = daemon.reload_hotkeys() {
            log(&e);
        }
        // Before the explicit switches of apply_input, which may turn some of these on again.
        log(&accessx::sign_in(&daemon.cfg));
        daemon.apply_key_repeat();
        daemon.apply_input();
        daemon.sup.start(&daemon.cfg, &desktops, Instant::now());
    }
    daemon.run(server, signals)?;
    Ok(match daemon.ending {
        Some(Ending::Reboot) => power("reboot"),
        Some(Ending::Poweroff) => power("poweroff"),
        _ => 0,
    })
}

// ------------------------------------------------------------------------------ command line

/// Send one line to the running daemon and print the answer.
fn tell(line: &str) -> i32 {
    match ipc::ask(&config::socket_path(), line, Duration::from_secs(5)) {
        AskResult::Reply(r) if r.starts_with("OK") => {
            println!("{}", r[2..].trim());
            0
        }
        AskResult::Reply(r) => {
            log(r.trim_start_matches("ERR "));
            1
        }
        AskResult::NoServer => {
            log("not running");
            1
        }
        AskResult::NoReply => {
            log("no answer");
            1
        }
    }
}

fn import_shortcuts(file: &str) -> i32 {
    // Works without a running daemon; a running one notices the new file by itself.
    match hotkeys::import_into(Path::new(file), &config::hotkeys_file()) {
        Ok(report) => {
            println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
            0
        }
        Err(e) => {
            log(&e);
            1
        }
    }
}

fn real_main(args: &[String]) -> i32 {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if words.contains(&"--help") || words.contains(&"-h") {
        println!("{HELP}");
        return 0;
    }
    if let Some(code) = cli::run_hooks(
        args,
        APP,
        &config::key_table(),
        Some(&config::socket_path()),
        &config::config_file(),
        true,
        Map::new,
        || None,
        &mut io::stdout(),
        &mut io::stderr(),
    ) {
        return code;
    }
    let run = |mode, replace| match run_daemon(mode, replace) {
        Ok(code) => code,
        Err(e) => {
            log(&e.to_string());
            1
        }
    };
    match words.as_slice() {
        ["--start"] => run(Mode::Session, false),
        ["--start", "--replace"] | ["--replace", "--start"] => run(Mode::Session, true),
        ["--xsettings-only"] => run(Mode::XSettingsOnly, false),
        ["--xsettings-only", "--replace"] | ["--replace", "--xsettings-only"] => {
            run(Mode::XSettingsOnly, true)
        }
        [verb @ ("--logout" | "--reboot" | "--poweroff")] => {
            if paths::in_automation() && !paths::in_test() {
                log("refused: an automation session may not end the session");
                return 1;
            }
            tell(&verb[2..].to_ascii_uppercase())
        }
        [verb @ ("--reload" | "--reload-xsettings" | "--reload-hotkeys")] => {
            tell(&verb[2..].to_ascii_uppercase())
        }
        ["--import-shortcuts", file] => import_shortcuts(file),
        _ => {
            eprintln!("{HELP}");
            2
        }
    }
}

/// Entry point shared by the standalone binary and the multi-call binary.
pub fn __nfua_applet_main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    ExitCode::from(real_main(&args) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_sync_never_blocks_and_ends_by_itself_or_at_its_deadline() {
        let now = Instant::now();
        assert!(!ActivationSync::default().pending(now), "nothing started: nothing to wait for");
        assert_eq!(ActivationSync::default().deadline(), None);

        // A quick helper: pending only until it has finished.
        let mut quick = ActivationSync::spawn(Command::new("true"), now + Duration::from_secs(30));
        let end = Instant::now() + Duration::from_secs(10);
        while quick.pending(Instant::now()) {
            assert!(Instant::now() < end, "`true` never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(quick.deadline(), None);

        // A hung helper: polling returns at once, and the deadline ends the wait.
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let at = Instant::now() + Duration::from_millis(200);
        let mut hung = ActivationSync::spawn(cmd, at);
        let t = Instant::now();
        assert!(hung.pending(Instant::now()));
        assert!(t.elapsed() < Duration::from_millis(100), "pending() blocked");
        assert_eq!(hung.deadline(), Some(at));
        assert!(!hung.pending(at), "killed at the deadline");
        assert!(!hung.pending(at));

        // A missing helper never holds the session.
        let mut gone = ActivationSync::spawn(Command::new("/nonexistent/nfua-helper"), at);
        assert!(!gone.pending(now));
    }

    #[test]
    fn watch_survives_replaced_folders_without_spinning() {
        let base = env::temp_dir().join(format!("nfua-session-watch-{}", std::process::id()));
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let mut w = Watch::new(vec![a.join("x.json"), b.join("y.json")]).unwrap();
        std::fs::rename(&a, base.join("old")).unwrap();
        assert!(w.changes().contains(&a.join("x.json")));
        let mut pfd = libc::pollfd { fd: w.inner.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 50) }, 0, "events are left over");
        std::fs::write(a.join("x.json"), "{}").unwrap();
        assert_eq!(w.changes(), [a.join("x.json")]);
        std::fs::write(b.join("other.json"), "{}").unwrap();
        assert!(w.changes().is_empty());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn automation_peers_are_found_up_the_parent_chain() {
        assert!(env_is_automation(b"A=1\0CLAUDECODE=1\0"));
        assert!(env_is_automation(b"NFUA_AUTOMATION=yes"));
        for no in [&b""[..], b"CLAUDE_X=\0", b"NFUA_AUTOMATION=0", b"PATH=/CLAUDE\0junk\0=CLAUDE", b"\xff\xfe"] {
            assert!(!env_is_automation(no), "{no:?}");
        }
        assert_eq!(parent_from_stat("42 (a) b) S 7 42 42 0"), Some(7));
        assert_eq!(parent_from_stat("42 (truncated"), None);
        assert_eq!(parent_from_stat(""), None);

        let base = env::temp_dir().join(format!("nfua-session-proc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let proc = |pid: u32, comm: &str, ppid: u32, env: &[u8]| {
            let d = base.join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(d.join("stat"), format!("{pid} ({comm}) S {ppid} 1 1 0")).unwrap();
            std::fs::write(d.join("environ"), env).unwrap();
        };
        proc(10, "agent", 5, b"CLAUDECODE=1\0");
        proc(11, "sh", 10, b"PATH=/bin\0");
        proc(12, "nfua-sessiond", 11, b"PATH=/bin\0");
        proc(20, "nfua-sessiond", 1, b"PATH=/bin\0");
        proc(21, "nfua-startmenu", 20, b"PATH=/bin\0");
        proc(30, "systemd", 10, b"PATH=/bin\0");
        proc(31, "app", 30, b"PATH=/bin\0");
        proc(40, "loop", 40, b"PATH=/bin\0");
        proc(50, "orphan", 999, b"");
        assert!(peer_in_automation_in(&base, 12, 20), "a grandparent is an agent");
        assert!(!peer_in_automation_in(&base, 21, 20), "started by this daemon");
        assert!(!peer_in_automation_in(&base, 31, 20), "the walk ends at the service manager");
        assert!(!peer_in_automation_in(&base, 40, 20), "a loop ends");
        assert!(!peer_in_automation_in(&base, 50, 20), "a vanished parent ends the walk");
        assert!(!peer_in_automation_in(&base, 0, 20), "unknown peer");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
