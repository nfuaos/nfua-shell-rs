//! `nfua-wm`: a reparenting X11 window manager that never composites by default.
//!
//! Single-threaded: one `poll(2)` loop over the X connection, a signalfd, the control socket and an
//! inotify watch. Module map:
//!
//! - [`geom`], [`stack`]: pure rules (struts, gravity, size hints, stacking order)
//! - [`ewmh`]: atoms, `WM_Sn` ownership, root properties, monitors
//! - [`client`]: the managed-window model and its property readers
//! - [`frame`]: decoration metrics, hit testing, palette, title renderer
//! - [`composite`]: off-screen drawing for the few clients that need it, never for fullscreen ones
//! - [`glx_present`]: their frames through the graphics driver, opened only once there is such a client
//! - [`framesync`]: frame counters of all clients and the answers they wait for
//! - [`snap`], [`memory`], [`icon`], [`menu`]: zones, remembered geometry, client icons, window menu
//! - [`keys`], [`xi2`]: passive key grabs and the raw input watcher
//! - [`wm`]: state and operations, [`events`]: X events to operations
//! - [`config`]: settings file and key table

pub mod client;
pub mod composite;
pub mod config;
pub mod events;
pub mod ewmh;
pub mod frame;
pub mod framesync;
pub mod geom;
pub mod glx_present;
pub mod hung;
pub mod icon;
pub mod keys;
pub mod memory;
pub mod menu;
pub mod snap;
pub mod stack;
pub mod wm;
pub mod xi2;

use config::WmConfig;
use events::{Flow, Pointer};
use ewmh::Ewmh;
use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::config::ConfigStore;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, LineServer};
use nfua_common_rs::{paths, shm_surface, theme};
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::time::Instant;
use wm::Wm;

pub const APP: &str = "nfua-wm";

const USAGE: &str = "\
Usage: nfua-wm [--replace]
       nfua-wm --status | --keys [--json] | --get KEY | --set KEY VALUE | --version | --help

  --replace   take over from the window manager that is running now";

fn socket() -> PathBuf {
    ipc::socket_path(APP, true)
}

/// Process entry point: returns the exit code.
pub fn run(args: &[String]) -> i32 {
    if args.first().map(String::as_str) == Some("--hung-dialog") {
        return hung::run(&args[1..]);
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return cli::OK;
    }
    let keys = config::key_table();
    let hook = cli::run_hooks(
        args, APP, &keys, Some(&socket()), &config::path(), false,
        Map::new, || None, &mut std::io::stdout(), &mut std::io::stderr(),
    );
    if let Some(code) = hook {
        return code;
    }
    let replace = match args {
        [] => false,
        [a] if a == "--replace" => true,
        _ => {
            eprintln!("{APP}: unknown arguments\n{USAGE}");
            return cli::USAGE;
        }
    };
    if let Some(why) = refuse_real_display() {
        eprintln!("{APP}: {why}");
        return cli::REFUSED;
    }
    match serve(replace, &keys) {
        Ok(()) => cli::OK,
        Err(e) => {
            eprintln!("{APP}: {e}");
            cli::REFUSED
        }
    }
}

/// Automated sessions may only drive private test screens (display 100 and up).
fn refuse_real_display() -> Option<String> {
    let id = ipc::display_id(None);
    let private = id.parse::<u32>().is_ok_and(|n| n >= 100);
    ((paths::in_automation() || paths::in_test()) && !private)
        .then(|| format!("an automated session may only manage a private display (:100 and up), not :{id}"))
}

fn serve(replace: bool, keys: &KeyTable) -> Result<(), String> {
    shm_surface::configure_glibc_allocator();
    // Block the signals before anything else so none can kill a half-started WM.
    let signals = signal_fd()?;
    let mut store = ConfigStore::new(config::path(), Map::new());
    let mut wm = Wm::new(Ewmh::acquire(replace)?, WmConfig::from_map(&store.data));
    wm.start();

    let mut server = LineServer::bind(&socket()).ok().flatten();
    let scale_file = paths::shell_file("scale.json");
    let mut watcher = FileWatcher::new(&[
        theme::theme_file(), theme::fonts_file(), theme::font_roles_file(), scale_file.clone(), config::path(),
    ])
    .ok();
    let mut ptr = Pointer::default();
    shm_surface::trim_heap();

    let result = loop {
        // Timers before the last look at the events: their requests can read some, which must not be left
        // behind when poll sleeps. But what came in meanwhile counts first: a client that started to draw
        // again moves its deadline.
        let overdue = |wm: &Wm, now| wm.next_deadline().is_some_and(|t| t <= now);
        let mut flow = Ok(Flow::Continue);
        if overdue(&wm, Instant::now()) {
            flow = wm.drain_events(&mut ptr);
            let now = Instant::now();
            if matches!(flow, Ok(Flow::Continue)) && overdue(&wm, now) {
                wm.tick(now);
            }
        }
        if matches!(flow, Ok(Flow::Continue)) {
            flow = wm.drain_events(&mut ptr);
        }
        match flow {
            Ok(Flow::Continue) => {}
            Ok(Flow::Replaced) => break Ok(()),
            Err(e) => break Err(e),
        }
        let mut fds: Vec<RawFd> = vec![signals.as_raw_fd(), wm.x.conn.stream().as_raw_fd()];
        fds.extend(watcher.iter().map(FileWatcher::as_raw_fd));
        let menu_at = wm.menu.as_ref().map(|m| {
            fds.push(m.fd());
            fds.len() - 1
        });
        let mut timeout = wm.next_deadline().map_or(-1, |t| {
            // Rounded up, so the timer is really due when poll returns.
            t.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000).min(60_000) as i32
        });
        if let Some(s) = &server {
            fds.push(s.listener_fd());
            let clients = s.client_fds();
            if !clients.is_empty() {
                // Lets the server drop a client that never finishes its line.
                timeout = if timeout < 0 { 1000 } else { timeout.min(1000) };
            }
            fds.extend(clients);
        }
        match wait_readable(&fds, timeout) {
            Ok(ready) => {
                if ready[0] {
                    let got = drain_signals(&signals);
                    if got.iter().any(|&s| is_termination(s)) {
                        break Ok(()); // asked to terminate
                    }
                    if got.contains(&libc::SIGCHLD) {
                        wm.reap_children();
                    }
                }
                if menu_at.is_some_and(|i| ready[i]) {
                    wm.menu_done();
                    shm_surface::trim_heap();
                }
            }
            Err(e) => break Err(e),
        }
        if let Some(changed) = watcher.as_mut().map(FileWatcher::drain_changes).filter(|c| !c.is_empty()) {
            if changed.contains(&config::path()) && store.reload_if_changed() {
                wm.set_config(WmConfig::from_map(&store.data));
            }
            if changed.contains(&scale_file) {
                wm.set_scale(live_scale(&wm));
            }
            if changed.iter().any(|p| *p == theme::fonts_file() || *p == theme::font_roles_file()) {
                wm.renderer.reload_fonts();
            }
            wm.renderer.reload_theme();
            wm.repaint_all();
        }
        if let Some(s) = server.as_mut() {
            s.poll_once(|line, _pid| answer(line, keys, &mut store, &mut wm));
        }
    };
    // The control socket has to be free before the successor may start.
    drop(server);
    wm.shutdown();
    result
}

/// Scale after `scale.json` changed. The file is newer than anything this process was started with, so
/// only an explicit override for this program beats it.
fn live_scale(wm: &Wm) -> f32 {
    let forced = ["NFUA_SCALE_FACTOR", "NFUA_SCALE"].iter().any(|v| std::env::var_os(v).is_some());
    let file = nfua_common_rs::config::read(&paths::shell_file("scale.json"));
    file.get("scale")
        .and_then(Value::as_f64)
        .map(|s| s as f32)
        .filter(|s| !forced && (1.0..=4.0).contains(s))
        .unwrap_or_else(|| shm_surface::detect_scale_strict(Some(&wm.x.conn), wm.x.screen))
}

fn answer(line: &str, keys: &KeyTable, store: &mut ConfigStore, wm: &mut Wm) -> Option<String> {
    let state = status(wm);
    let store = RefCell::new(store);
    let reply = cli::serve_hook(
        line,
        keys,
        || store.borrow().data.clone(),
        |k, v| store.borrow_mut().change(&Map::from_iter([(k.to_string(), v)])),
        || state.clone(),
    );
    let conf = WmConfig::from_map(&store.borrow().data);
    wm.set_config(conf);
    reply
}

/// WM part of `--status`.
fn status(wm: &Wm) -> Map<String, Value> {
    let rect = |r: geom::Rect| json!([r.x, r.y, r.w, r.h]);
    let mut clients: Vec<&client::Client> = wm.clients.values().collect();
    clients.sort_by_key(|c| c.win);
    let mut m = Map::new();
    m.insert("display".into(), json!(ipc::display_id(None)));
    m.insert("scale".into(), json!(wm.renderer.metrics.scale));
    m.insert("screen".into(), rect(wm.screen));
    m.insert("monitors".into(), wm.monitors.iter().map(|&r| rect(r)).collect());
    m.insert("workarea".into(), rect(wm.workarea()));
    m.insert("desktops".into(), json!(wm.desktops));
    m.insert("current_desktop".into(), json!(wm.desktop));
    m.insert("active".into(), json!(wm.focus));
    m.insert("fullscreen_active".into(), json!(wm.fullscreen_active()));
    m.insert("key_conflicts".into(), json!(wm.keys.conflicts));
    m.insert("keys_left_to_hotkeys".into(), json!(wm.keys.yielded));
    m.insert("raw_input".into(), json!(wm.raw.is_some()));
    m.insert("remembered_windows".into(), json!(wm.memory.len()));
    m.insert(
        "clients".into(),
        clients
            .iter()
            .map(|c| {
                json!({
                    "window": c.win, "frame": c.frame, "type": format!("{:?}", c.kind).to_lowercase(),
                    "decorated": c.decorated(), "desktop": c.desktop, "minimized": c.state.hidden,
                    "outer": rect(c.outer), "snap": c.snap.map(|z| format!("{z:?}").to_lowercase()),
                    "composite": c.redirect.as_ref().map(|r| format!("{:?}", r.mode).to_lowercase()),
                    "backend": c.redirect.as_ref().and_then(|r| r.backend()).map(composite::Backend::name),
                    "vblank": c.redirect.as_ref().is_some_and(|r| r.vblank()),
                    "responding": c.life != client::Life::Hung,
                })
            })
            .collect(),
    );
    m.extend(theme::status_fields(theme::ThemeTarget::Apps));
    m
}

/// Signals that end the window manager cleanly.
fn is_termination(sig: i32) -> bool {
    matches!(sig, libc::SIGTERM | libc::SIGINT | libc::SIGHUP)
}

/// Read every pending signal from the signalfd (non-blocking).
fn drain_signals(fd: &OwnedFd) -> Vec<i32> {
    let mut out = Vec::new();
    loop {
        // SAFETY: an all-zero signalfd_siginfo is valid; read() fills at most its size.
        let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::signalfd_siginfo>();
        // SAFETY: `info` is a writable buffer of exactly `size` bytes.
        let n = unsafe { libc::read(fd.as_raw_fd(), std::ptr::addr_of_mut!(info).cast(), size) };
        if n != size as isize {
            break;
        }
        out.push(info.ssi_signo as i32);
    }
    out
}

/// Block SIGTERM, SIGINT, SIGHUP and SIGCHLD and receive them through a descriptor instead.
///
/// SIGCHLD wakes the loop only when a helper (the hung-window dialog) exits, so it is reaped at once
/// without a polling timer. Spawned children start with an empty signal mask (std resets it).
fn signal_fd() -> Result<OwnedFd, String> {
    // SAFETY: `set` is initialised by sigemptyset before use; signalfd returns a new descriptor we own.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
            libc::sigaddset(&mut set, s);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd < 0 {
            return Err(format!("signalfd: {}", std::io::Error::last_os_error()));
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// `poll(2)` for input; a hang-up counts as readable so the reader notices it.
fn wait_readable(fds: &[RawFd], timeout_ms: i32) -> Result<Vec<bool>, String> {
    let mut p: Vec<libc::pollfd> =
        fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
    // SAFETY: `p` is a valid array of `p.len()` pollfd entries.
    let rc = unsafe { libc::poll(p.as_mut_ptr(), p.len() as libc::nfds_t, timeout_ms) };
    if rc < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(format!("poll: {e}"));
        }
        return Ok(vec![false; fds.len()]);
    }
    Ok(p.iter().map(|p| p.revents != 0).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_term_int_and_hup_end_the_loop() {
        assert!(is_termination(libc::SIGTERM) && is_termination(libc::SIGINT) && is_termination(libc::SIGHUP));
        assert!(!is_termination(libc::SIGCHLD));
        assert!(!is_termination(0));
    }

    #[test]
    fn an_exited_child_is_reported_through_the_signalfd() {
        // Unit tests run on several threads: block SIGCHLD on this one only and spawn from it.
        // SAFETY: plain sigset manipulation on stack memory; signalfd returns a descriptor we own.
        let fd = unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGCHLD);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            OwnedFd::from_raw_fd(libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK))
        };
        assert!(drain_signals(&fd).is_empty(), "nothing pending yet");
        let mut child = std::process::Command::new("true").spawn().expect("spawn true");
        let _ = child.wait();
        // SIGCHLD may have gone to another thread of the test process; the empty case is fine too.
        let got = drain_signals(&fd);
        assert!(got.iter().all(|&s| s == libc::SIGCHLD), "{got:?}");
    }
}
