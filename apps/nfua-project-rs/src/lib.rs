//! `nfua-project-rs`: Drop-in Rust `Super+P` Display Projection Switcher Flyout daemon.
//!
//! 1:1 visual & behavioral parity with `nfua-settings/projectflyout.py` at 100%–200% HiDPI:
//! - Instant `< 10 ms` show from cached topology + async background refresh
//! - `< 5 MB` hidden resident RSS (lazy `TextEngine`, drops MIT-SHM + `malloc_trim(0)` on hide)
//! - Compile-time leak-proof RAII `KeyboardGrabGuard` + `PointerGrabGuard` (click-outside dismiss)
//! - Desktop-themed HiDPI Xcursors via `nfua_common_rs::xcursor::CursorManager`
//! - Real `xrandr --verbose` topology query + safe mockable apply (`NFUA_PROJECT_XRANDR`)
//! - Full CLI/IPC contract (`--show`, `--toggle`, `--status`, `--get`, `--set`, `--keys`, `--quit`, `--standalone`)

mod guard_modal;
mod keymap;
mod render;
mod topology;

use std::env;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, create_popup_window, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE,
    XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode, ThemeSnapshot};
use nfua_common_rs::x11::{self, KeyboardGrabGuard, PointerGrabGuard, Rect};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, EventMask, InputFocus, KeyButMask, StackMode,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::CURRENT_TIME;

use crate::guard_modal::{run_keep_or_revert_modal, GuardDecision};
use crate::keymap::{digit_choice, grid_step, GridDir, LayoutKeys};
use crate::render::{render_flyout, HitRegions, HoverTarget, RenderState, PANEL_W};
use crate::topology::{
    apply_choice, apply_rate, badge_line, build_snapshot, choice_title, detect_backend,
    monitor_badges, query_outputs, ApplyOutcome, OutputInfo, TopologySnapshot, CHOICES,
};

const APP: &str = "nfua-settings-project";
const XK_KP_ENTER: u32 = 0xff8d;
const XK_ISO_LEFT_TAB: u32 = 0xfe20;
const XK_LOWER_P: u32 = 0x0070;

static STOP: AtomicBool = AtomicBool::new(false);
/// Write end of the wake pipe, so a signal that lands between the `STOP` check and `poll(2)`
/// still wakes the loop at once (self-pipe trick; `write(2)` is async-signal-safe).
static SIG_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    let fd = SIG_WAKE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = [1u8; 1];
        unsafe {
            let _ = libc::write(fd, b.as_ptr().cast(), 1);
        }
    }
}

fn install_signals() {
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
    if let Ok(s) = env::var("NFUA_SETTINGS_PROJECT_SERVER") {
        if !s.is_empty() {
            return if s.starts_with('/') {
                PathBuf::from(s)
            } else {
                paths::runtime_dir().join(format!("{s}.sock"))
            };
        }
    }
    ipc::socket_path(APP, false)
}

fn state_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("settings")
        .join("project.json")
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "auto_show",
        KeySpec::bool(true, "Show flyout automatically when a monitor connects"),
    );
    t.insert(
        "choice",
        KeySpec::word(
            "pc",
            &["pc", "duplicate", "extend", "second"],
            "Active projection choice",
        ),
    );
    t.insert(
        "main",
        KeySpec::Text {
            default: String::new(),
            max_len: 64,
            allow_empty: true,
            help: "Remembered primary PC display output name".into(),
        },
    );
    t
}

/// Non-blocking pipe pair used to wake `libc::poll` immediately when background jobs finish.
struct WakePipe {
    read_fd: libc::c_int,
    write_fd: libc::c_int,
}

impl WakePipe {
    fn new() -> Option<Self> {
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return None;
        }
        Some(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        let _ = SIG_WAKE_FD.compare_exchange(self.write_fd, -1, Ordering::SeqCst, Ordering::SeqCst);
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

struct WakeHandle(libc::c_int);
impl WakeHandle {
    fn notify(&self) {
        let b = [1u8; 1];
        unsafe {
            let _ = libc::write(self.0, b.as_ptr().cast(), 1);
        }
    }
}

/// Determine the right-edge full-height rectangle on the monitor containing the pointer.
fn compute_panel_rect(conn: &RustConnection, screen_num: usize, scale: f32) -> (i32, i32, u32, u32) {
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let scr_w = i32::from(screen.width_in_pixels);
    let scr_h = i32::from(screen.height_in_pixels);
    let fallback = Rect {
        x: 0,
        y: 0,
        width: scr_w,
        height: scr_h,
    };

    // Find monitor containing pointer via RandR CRTCs
    let (ptr_x, ptr_y) = conn
        .query_pointer(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (i32::from(r.root_x), i32::from(r.root_y)))
        .unwrap_or((0, 0));

    let mut mon = fallback;
    if let Ok(res) = randr::get_screen_resources_current(conn, root)
        .ok()
        .and_then(|c| c.reply().ok())
        .ok_or(())
    {
        for &crtc_id in &res.crtcs {
            if let Ok(c) = randr::get_crtc_info(conn, crtc_id, res.config_timestamp)
                .ok()
                .and_then(|ck| ck.reply().ok())
                .ok_or(())
            {
                if c.width > 0 && c.height > 0 {
                    let rx = i32::from(c.x);
                    let ry = i32::from(c.y);
                    let rw = i32::from(c.width);
                    let rh = i32::from(c.height);
                    if ptr_x >= rx && ptr_x < rx + rw && ptr_y >= ry && ptr_y < ry + rh {
                        mon = Rect {
                            x: rx,
                            y: ry,
                            width: rw,
                            height: rh,
                        };
                        break;
                    }
                }
            }
        }
    }

    // Intersect with _NET_WORKAREA if available and overlapping (keeps taskbar uncovered)
    let wa = x11::workarea(conn, root, mon);
    let avail_x0 = mon.x.max(wa.x);
    let avail_y0 = mon.y.max(wa.y);
    let avail_x1 = (mon.x + mon.width).min(wa.x + wa.width);
    let avail_y1 = (mon.y + mon.height).min(wa.y + wa.height);
    let avail = if avail_x1 > avail_x0 + 100 && avail_y1 > avail_y0 + 100 {
        Rect {
            x: avail_x0,
            y: avail_y0,
            width: avail_x1 - avail_x0,
            height: avail_y1 - avail_y0,
        }
    } else {
        mon
    };

    let panel_w = ((PANEL_W as f32) * scale).round().max(1.0) as i32;
    let pw = panel_w.min(avail.width).max(1);
    let ph = avail.height.max(1);
    let px = avail.x + avail.width - pw;
    let py = avail.y;
    (px, py, pw as u32, ph as u32)
}

fn guard_timeout_secs(test_mode: bool, dry_run: bool) -> Option<u64> {
    if let Ok(raw) = env::var("NFUA_PROJECT_GUARD_SECONDS") {
        if let Ok(secs) = raw.trim().parse::<u64>() {
            return if secs == 0 { None } else { Some(secs) };
        }
    }
    if test_mode || dry_run {
        None
    } else {
        Some(15)
    }
}

fn spawn_display_settings(test_mode: bool, dry_run: bool) {
    if test_mode || dry_run {
        return;
    }
    let child = Command::new("nfua-settings")
        .args(["--page", "display"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    // Reap it off-thread: a resident daemon must never collect zombies.
    if let Ok(mut c) = child {
        let _ = thread::Builder::new()
            .name("project-reap".into())
            .spawn(move || {
                let _ = c.wait();
            });
    }
}

/// `poll(2)` timeout for the main loop: block forever when idle, wake for the hotplug settle
/// deadline, poll every 30 ms while a grab is pending and every second while an IPC client
/// is still sending (so a silent client is dropped by `LineServer`'s idle timeout).
fn loop_timeout_ms(hotplug_left: Option<Duration>, need_grab_retry: bool, clients_pending: bool) -> libc::c_int {
    let mut t: Option<u128> = hotplug_left.map(|d| d.as_millis().clamp(1, 500));
    if need_grab_retry {
        t = Some(t.map_or(30, |v| v.min(30)));
    }
    if clients_pending {
        t = Some(t.map_or(1000, |v| v.min(1000)));
    }
    t.map_or(-1, |v| v as libc::c_int)
}

struct LaunchOpts {
    resident: bool,
    theme: Option<ThemeMode>,
    dry_run: bool,
    shot: Option<PathBuf>,
    test_sock: Option<PathBuf>,
}

enum BgMsg {
    Topology(Result<Vec<OutputInfo>, String>),
}

fn apply_topology_update(
    outs: Vec<OutputInfo>,
    snap: &mut TopologySnapshot,
    selected: &mut usize,
    state: &mut Map<String, Value>,
    sync_selection: bool,
) {
    let (new_snap, patch) = build_snapshot(outs, state);
    if let Some(p) = patch {
        for (k, v) in &p {
            state.insert(k.clone(), v.clone());
        }
        let _ = config::merge_write(&state_path(), &p, &[], true);
    }
    if sync_selection {
        if let Some(ref ch) = new_snap.choice {
            if let Some(idx) = CHOICES.iter().position(|c| c == ch) {
                *selected = idx;
            }
        }
    }
    *snap = new_snap;
}

fn run_app(opts: LaunchOpts) -> i32 {
    shm_surface::configure_glibc_allocator();
    let _ = i18n::reload_active_locale();
    install_signals();

    if opts.dry_run {
        env::set_var("NFUA_PROJECT_DRYRUN", "1");
    }

    let test_mode = env::var("NFUA_PROJECT_TEST").as_deref() == Ok("1")
        || opts.test_sock.is_some()
        || opts.shot.is_some();
    let dry_run = opts.dry_run || env::var("NFUA_PROJECT_DRYRUN").as_deref() == Ok("1");

    let sock = opts.test_sock.clone().unwrap_or_else(socket_path);
    let _lock = if opts.resident || opts.test_sock.is_some() {
        match InstanceLock::acquire_at(&sock.with_extension("lock"), Duration::ZERO) {
            Ok(Some(l)) => Some(l),
            Ok(None) => return 0,
            Err(e) => {
                eprintln!("{APP}: lock failed: {e}");
                return 1;
            }
        }
    } else {
        None
    };

    let mut server = if opts.resident || opts.test_sock.is_some() {
        match LineServer::bind(&sock) {
            Ok(Some(s)) => Some(s),
            Ok(None) => return 0,
            Err(e) => {
                eprintln!("{APP}: bind failed: {e}");
                return 1;
            }
        }
    } else {
        None
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: X11 connect failed: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mut pkeys = PhysicalKeys::from_connection(&conn);
    let mut lkeys = LayoutKeys::from_connection(&conn);

    // Subscribe to RandR output hotplug events on root (zero-process hotplug monitoring!)
    let _ = randr::select_input(
        &conn,
        root,
        randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::OUTPUT_CHANGE,
    );

    let (win, gc) = match create_popup_window(
        &conn,
        screen_num,
        0,
        0,
        1,
        1,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("{APP}: popup create failed: {e}");
            return 1;
        }
    };
    let _ = conn.flush();

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let keys = key_table();
    let mut state = config::read(&state_path());
    let mut snap = TopologySnapshot::default();
    let mut selected: usize = 0;
    let mut hovered = HoverTarget::None;
    let mut pressed_target = HoverTarget::None;
    let mut hits = HitRegions::default();
    let mut message = String::new();
    let mut message_is_err = false;
    let mut last_result = String::new();
    let mut open_ms: f64 = 0.0;
    let mut theme_override: Option<ThemeMode> = opts.theme;

    // Lazy TextEngine + lazy ShmSurface so hidden idle RSS stays < 5 MB!
    let mut text_engine: Option<TextEngine> = None;
    let mut surface = ShmSurface::new(&conn);
    let mut visible = false;
    let mut kb_grab: Option<KeyboardGrabGuard<'_, RustConnection>> = None;
    let mut ptr_grab: Option<PointerGrabGuard<'_, RustConnection>> = None;
    let mut panel_w_cur: i32 = 1;
    let mut panel_h_cur: i32 = 1;
    let mut panel_xy_cur: (i32, i32) = (0, 0);

    let wake = WakePipe::new();
    if let Some(ref w) = wake {
        SIG_WAKE_FD.store(w.write_fd, Ordering::SeqCst);
    }
    let (bg_tx, bg_rx): (Sender<BgMsg>, Receiver<BgMsg>) = mpsc::channel();
    let mut refresh_in_flight = false;
    let mut known_outputs: Option<Vec<String>> = None;

    let spawn_bg_refresh = |probe: bool, in_flight: &mut bool| {
        if *in_flight {
            return;
        }
        *in_flight = true;
        let tx = bg_tx.clone();
        let wfd = wake.as_ref().map(|w| w.write_fd);
        let _ = thread::Builder::new()
            .name("project-xrandr".into())
            .spawn(move || {
                let res = query_outputs(probe, None);
                let _ = tx.send(BgMsg::Topology(res));
                if let Some(fd) = wfd {
                    WakeHandle(fd).notify();
                }
            });
    };

    // Watch theme/fonts + locale.json + settings/project.json for live changes
    let locale_file = i18n::locale_file();
    let watch_files = vec![
        theme::theme_file(),
        theme::fonts_file(),
        locale_file.clone(),
        state_path(),
    ];
    let mut watcher = FileWatcher::new(&watch_files).ok();

    let current_theme_eff = |ov: Option<ThemeMode>| -> ThemeSnapshot {
        let mut th = theme::current_theme();
        if let Some(m) = ov {
            th.apps_mode = m;
            th.shell_mode = m;
        }
        th
    };

    // Initial topology read:
    // - Standalone / --shot: read synchronously so the very first painted frame has real outputs!
    // - Resident: kick off background refresh while hidden so first SHOW is instant (< 3 ms)!
    if !opts.resident {
        match query_outputs(false, Some((&conn, root))) {
            Ok(outs) => {
                known_outputs = Some(outs.iter().map(|o| o.output.clone()).collect());
                apply_topology_update(outs, &mut snap, &mut selected, &mut state, true);
            }
            Err(e) => {
                message = format!("The displays could not be read: {e}");
                message_is_err = true;
            }
        }
    } else {
        spawn_bg_refresh(false, &mut refresh_in_flight);
    }

    let do_paint = |surface: &mut ShmSurface,
                    text_engine: &mut Option<TextEngine>,
                    snap: &TopologySnapshot,
                    selected: usize,
                    hovered: HoverTarget,
                    pressed: HoverTarget,
                    message: &str,
                    message_is_err: bool,
                    theme_ov: Option<ThemeMode>|
     -> HitRegions {
        let th = current_theme_eff(theme_ov);
        let mode = match th.font_smoothing {
            FontSmoothing::Off => TextMode::HardPixel,
            FontSmoothing::On => TextMode::Smooth,
        };
        if text_engine.is_none() {
            *text_engine = TextEngine::new(None);
        }
        if let Some(ref mut eng) = text_engine {
            eng.set_mode(mode);
            let rs = RenderState {
                snap,
                selected,
                hovered,
                pressed,
                busy: false,
                message,
                message_is_err,
                theme: &th,
                scale,
            };
            render_flyout(surface, eng, &rs)
        } else {
            HitRegions::default()
        }
    };

    let hide_flyout = |conn: &RustConnection,
                       surface: &mut ShmSurface,
                       kb_grab: &mut Option<KeyboardGrabGuard<'_, RustConnection>>,
                       ptr_grab: &mut Option<PointerGrabGuard<'_, RustConnection>>,
                       cursors: &mut CursorManager,
                       visible: &mut bool,
                       hovered: &mut HoverTarget,
                       pressed_target: &mut HoverTarget| {
        ptr_grab.take();
        kb_grab.take();
        cursors.set(conn, win, CursorKind::Arrow);
        *hovered = HoverTarget::None;
        *pressed_target = HoverTarget::None;
        if *visible {
            let _ = conn.unmap_window(win);
            let _ = conn.flush();
            *visible = false;
        }
        surface.release(conn);
        shm_surface::trim_heap();
    };

    let show_flyout = |surface: &mut ShmSurface,
                       text_engine: &mut Option<TextEngine>,
                       snap: &TopologySnapshot,
                       selected: &mut usize,
                       hovered: &mut HoverTarget,
                       pressed_target: &mut HoverTarget,
                       hits: &mut HitRegions,
                       message: &mut String,
                       message_is_err: &mut bool,
                       visible: &mut bool,
                       open_ms: &mut f64,
                       panel_w_cur: &mut i32,
                       panel_h_cur: &mut i32,
                       panel_xy_cur: &mut (i32, i32),
                       theme_ov: Option<ThemeMode>,
                       acquire_grabs: bool|
     -> (
        Option<KeyboardGrabGuard<'_, RustConnection>>,
        Option<PointerGrabGuard<'_, RustConnection>>,
    ) {
        if lockwatch::is_session_locked() {
            return (None, None);
        }
        let t0 = Instant::now();
        message.clear();
        *message_is_err = false;
        *hovered = HoverTarget::None;
        *pressed_target = HoverTarget::None;
        *selected = snap
            .choice
            .as_deref()
            .and_then(|c| CHOICES.iter().position(|x| *x == c))
            .unwrap_or(0);

        let (px, py, pw, ph) = compute_panel_rect(&conn, screen_num, scale);
        *panel_w_cur = pw as i32;
        *panel_h_cur = ph as i32;
        *panel_xy_cur = (px, py);

        surface.ensure_size(&conn, pw, ph);
        *hits = do_paint(
            surface,
            text_engine,
            snap,
            *selected,
            *hovered,
            *pressed_target,
            message,
            *message_is_err,
            theme_ov,
        );

        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(px)
                .y(py)
                .width(pw)
                .height(ph)
                .stack_mode(StackMode::ABOVE),
        );
        if !*visible {
            let _ = conn.map_window(win);
            *visible = true;
        }
        let _ = surface.present(&conn, win, gc, depth);
        if acquire_grabs {
            let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, CURRENT_TIME);
        }
        let _ = conn.flush();
        *open_ms = (t0.elapsed().as_secs_f64() * 100_000.0).round() / 100.0;

        if acquire_grabs {
            let kb = KeyboardGrabGuard::acquire(&conn, win, true).ok().flatten();
            let ptr = PointerGrabGuard::acquire(
                &conn,
                win,
                true,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
            )
            .ok()
            .flatten();
            (kb, ptr)
        } else {
            (None, None)
        }
    };

    // Standalone immediate show (and optional --shot capture & exit)
    if !opts.resident {
        let need_grabs = opts.shot.is_none();
        ptr_grab.take();
        kb_grab.take();
        let (kb, ptr) = show_flyout(
            &mut surface,
            &mut text_engine,
            &snap,
            &mut selected,
            &mut hovered,
            &mut pressed_target,
            &mut hits,
            &mut message,
            &mut message_is_err,
            &mut visible,
            &mut open_ms,
            &mut panel_w_cur,
            &mut panel_h_cur,
            &mut panel_xy_cur,
            theme_override,
            need_grabs,
        );
        kb_grab = kb;
        ptr_grab = ptr;
        if let Some(ref shot_path) = opts.shot {
            if let Err(e) = surface.save_png(shot_path) {
                eprintln!("{APP}: shot failed: {e}");
                hide_flyout(
                    &conn,
                    &mut surface,
                    &mut kb_grab,
                    &mut ptr_grab,
                    &mut cursors,
                    &mut visible,
                    &mut hovered,
                    &mut pressed_target,
                );
                cursors.release(&conn);
                return 1;
            }
            println!(
                "{}",
                json!({
                    "open_ms": open_ms,
                    "choice": snap.choice,
                    "displays": snap.outs.len(),
                    "rates": snap.rates,
                    "current_rate": snap.current_rate,
                    "monitors": badge_line(&monitor_badges(&snap.outs)),
                    "theme": current_theme_eff(theme_override).apps_mode.as_str(),
                })
            );
            hide_flyout(
                &conn,
                &mut surface,
                &mut kb_grab,
                &mut ptr_grab,
                &mut cursors,
                &mut visible,
                &mut hovered,
                &mut pressed_target,
            );
            cursors.release(&conn);
            return 0;
        }
    } else {
        shm_surface::trim_heap();
    }

    let xfd = conn.stream().as_raw_fd();
    let sfd = server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);
    let wfd = watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let bgfd = wake.as_ref().map(|w| w.read_fd).unwrap_or(-1);

    let mut hotplug_deadline: Option<Instant> = None;

    while !STOP.load(Ordering::SeqCst) {
        let mut need_repaint = false;
        let mut quit_now = false;
        let mut apply_choice_req: Option<usize> = None;
        let mut apply_rate_req: Option<i32> = None;
        let mut trigger_detect = false;
        let mut open_settings_req = false;
        let mut dismiss_req = false;

        // Retry transient AlreadyGrabbed (e.g. double-click launch or Super+P key release)
        if visible && opts.shot.is_none() {
            if kb_grab.is_none() {
                kb_grab = KeyboardGrabGuard::acquire(&conn, win, true).ok().flatten();
                if kb_grab.is_some() {
                    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, CURRENT_TIME);
                    let _ = conn.flush();
                }
            }
            if ptr_grab.is_none() {
                ptr_grab = PointerGrabGuard::acquire(
                    &conn,
                    win,
                    true,
                    EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::POINTER_MOTION,
                )
                .ok()
                .flatten();
            }
        }

        // 1. Drain X11 events (with MotionNotify coalescing -> zero 160 Hz flicker!)
        let mut latest_motion: Option<(i32, i32)> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(_) if visible => need_repaint = true,
                Event::MappingNotify(_) => {
                    // Live `setxkbmap` / layout-order change: refresh both key tables.
                    pkeys = PhysicalKeys::from_connection(&conn);
                    lkeys = LayoutKeys::from_connection(&conn);
                }
                Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                    if opts.resident {
                        // Settle 400 ms on hotplug bursts
                        hotplug_deadline = Some(Instant::now() + Duration::from_millis(400));
                    }
                }
                Event::LeaveNotify(_) if visible => {
                    latest_motion = Some((-1, -1));
                }
                Event::MotionNotify(e) if visible => {
                    latest_motion = Some((i32::from(e.event_x), i32::from(e.event_y)));
                }
                Event::KeyPress(e) if visible => {
                    let ks = pkeys.group0_keysym(e.detail);
                    let shift = e.state.contains(KeyButMask::SHIFT);
                    let super_mod = e.state.contains(KeyButMask::MOD4);
                    let one_display = snap.outs.len() < 2;

                    let arrow = match ks {
                        XK_LEFT => Some(GridDir::Left),
                        XK_RIGHT => Some(GridDir::Right),
                        XK_UP => Some(GridDir::Up),
                        XK_DOWN => Some(GridDir::Down),
                        _ => None,
                    };
                    if ks == XK_ESCAPE {
                        dismiss_req = true;
                    } else if let Some(idx) = digit_choice(ks).filter(|_| !super_mod) {
                        // 1-key pick: digits 1..4 (layout-independent group 0) apply at once.
                        if !one_display {
                            selected = idx;
                            apply_choice_req = Some(idx);
                        }
                    } else if let Some(dir) = arrow {
                        if !one_display {
                            selected = grid_step(selected, dir);
                            need_repaint = true;
                        }
                    } else if (ks == XK_TAB && !shift)
                        || (super_mod && lkeys.is_letter(e.detail, XK_LOWER_P))
                    {
                        if !one_display {
                            selected = (selected + 1) % CHOICES.len();
                            need_repaint = true;
                        }
                    } else if ks == XK_ISO_LEFT_TAB || (ks == XK_TAB && shift) {
                        if !one_display {
                            selected = (selected + CHOICES.len() - 1) % CHOICES.len();
                            need_repaint = true;
                        }
                    } else if ks == XK_RETURN || ks == XK_KP_ENTER || ks == XK_SPACE {
                        if one_display {
                            trigger_detect = true;
                        } else {
                            apply_choice_req = Some(selected);
                        }
                    }
                }
                Event::ButtonPress(e) if visible => {
                    let mx = i32::from(e.event_x);
                    let my = i32::from(e.event_y);
                    if mx < 0 || mx >= panel_w_cur || my < 0 || my >= panel_h_cur {
                        // Click outside dismisses flyout immediately!
                        dismiss_req = true;
                    } else if e.detail == 1 {
                        let tiles_enabled = snap.outs.len() >= 2;
                        pressed_target = hits.hit_test(mx, my, tiles_enabled, false);
                        hovered = pressed_target;
                        need_repaint = true;
                    }
                }
                Event::ButtonRelease(e) if visible && e.detail == 1 => {
                    let mx = i32::from(e.event_x);
                    let my = i32::from(e.event_y);
                    let tiles_enabled = snap.outs.len() >= 2;
                    let rel_target = if mx >= 0 && mx < panel_w_cur && my >= 0 && my < panel_h_cur {
                        hits.hit_test(mx, my, tiles_enabled, false)
                    } else {
                        HoverTarget::None
                    };
                    if rel_target != HoverTarget::None && rel_target == pressed_target {
                        match rel_target {
                            HoverTarget::Tile(idx) => {
                                selected = idx;
                                apply_choice_req = Some(idx);
                            }
                            HoverTarget::Rate(idx) => {
                                if let Some(&(hz, _)) = hits.rates.get(idx) {
                                    apply_rate_req = Some(hz);
                                }
                            }
                            HoverTarget::Detect => trigger_detect = true,
                            HoverTarget::DisplaySettings => open_settings_req = true,
                            HoverTarget::None => {}
                        }
                    }
                    if pressed_target != HoverTarget::None {
                        need_repaint = true;
                    }
                    pressed_target = HoverTarget::None;
                }
                _ => {}
            }
        }

        // Apply coalesced pointer hover update (repaint ONLY on target change!)
        if let Some((mx, my)) = latest_motion {
            let tiles_enabled = snap.outs.len() >= 2;
            let new_hover = if mx >= 0 && mx < panel_w_cur && my >= 0 && my < panel_h_cur {
                hits.hit_test(mx, my, tiles_enabled, false)
            } else {
                HoverTarget::None
            };
            if new_hover != hovered {
                hovered = new_hover;
                let cur = if hovered == HoverTarget::DisplaySettings {
                    CursorKind::Pointer
                } else {
                    CursorKind::Arrow
                };
                cursors.set(&conn, win, cur);
                need_repaint = true;
            }
        }

        // 2. Process completed background topology refreshes
        if let Some(ref w) = wake {
            w.drain();
        }
        while let Ok(msg) = bg_rx.try_recv() {
            refresh_in_flight = false;
            match msg {
                BgMsg::Topology(Ok(outs)) => {
                    let new_names: Vec<String> = outs.iter().map(|o| o.output.clone()).collect();
                    let had_new_display = known_outputs.as_ref().is_some_and(|prev| {
                        new_names.iter().any(|n| !prev.contains(n))
                    });
                    known_outputs = Some(new_names);
                    let was_empty = snap.outs.is_empty();
                    apply_topology_update(
                        outs,
                        &mut snap,
                        &mut selected,
                        &mut state,
                        was_empty || !visible,
                    );
                    if visible {
                        need_repaint = true;
                    } else if opts.resident && had_new_display && snap.outs.len() >= 2 {
                        let eff = keys.effective(&state);
                        let auto_show = eff
                            .get("auto_show")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        if auto_show {
                            ptr_grab.take();
                            kb_grab.take();
                            let (kb, ptr) = show_flyout(
                                &mut surface,
                                &mut text_engine,
                                &snap,
                                &mut selected,
                                &mut hovered,
                                &mut pressed_target,
                                &mut hits,
                                &mut message,
                                &mut message_is_err,
                                &mut visible,
                                &mut open_ms,
                                &mut panel_w_cur,
                                &mut panel_h_cur,
                                &mut panel_xy_cur,
                                theme_override,
                                true,
                            );
                            kb_grab = kb;
                            ptr_grab = ptr;
                        }
                    }
                }
                BgMsg::Topology(Err(e)) => {
                    if visible {
                        message = format!("The displays could not be read: {e}");
                        message_is_err = true;
                        need_repaint = true;
                    }
                }
            }
        }

        // Hotplug settle timer expired -> trigger background refresh
        if let Some(dl) = hotplug_deadline {
            if Instant::now() >= dl {
                if refresh_in_flight {
                    // A refresh started before this hotplug is still running: its result may
                    // predate the change, so query again once it lands.
                    hotplug_deadline = Some(Instant::now() + Duration::from_millis(200));
                } else {
                    hotplug_deadline = None;
                    spawn_bg_refresh(false, &mut refresh_in_flight);
                }
            }
        }

        // 3. Process actions from keyboard / mouse
        if dismiss_req {
            last_result = "closed".into();
            hide_flyout(
                &conn,
                &mut surface,
                &mut kb_grab,
                &mut ptr_grab,
                &mut cursors,
                &mut visible,
                &mut hovered,
                &mut pressed_target,
            );
            if !opts.resident && opts.test_sock.is_none() {
                break;
            }
        }

        if open_settings_req {
            last_result = "settings".into();
            hide_flyout(
                &conn,
                &mut surface,
                &mut kb_grab,
                &mut ptr_grab,
                &mut cursors,
                &mut visible,
                &mut hovered,
                &mut pressed_target,
            );
            spawn_display_settings(test_mode, dry_run);
            if !opts.resident && opts.test_sock.is_none() {
                break;
            }
        }

        if trigger_detect {
            message.clear();
            message_is_err = false;
            match query_outputs(true, Some((&conn, root))) {
                Ok(outs) => {
                    known_outputs = Some(outs.iter().map(|o| o.output.clone()).collect());
                    apply_topology_update(outs, &mut snap, &mut selected, &mut state, true);
                    last_result = "detected".into();
                }
                Err(e) => {
                    message = format!("The displays could not be read: {e}");
                    message_is_err = true;
                    last_result = format!("error: {e}");
                }
            }
            need_repaint = true;
        }

        if let Some(idx) = apply_choice_req {
            let choice = CHOICES[idx];
            match apply_choice(choice, &snap, &state) {
                Ok(ApplyOutcome::Same) => {
                    last_result = "same".into();
                    hide_flyout(
                        &conn,
                        &mut surface,
                        &mut kb_grab,
                        &mut ptr_grab,
                        &mut cursors,
                        &mut visible,
                        &mut hovered,
                        &mut pressed_target,
                    );
                    if !opts.resident && opts.test_sock.is_none() {
                        break;
                    }
                }
                Ok(ApplyOutcome::Applied { revert, .. }) => {
                    hide_flyout(
                        &conn,
                        &mut surface,
                        &mut kb_grab,
                        &mut ptr_grab,
                        &mut cursors,
                        &mut visible,
                        &mut hovered,
                        &mut pressed_target,
                    );
                    let kept = if let Some(secs) = guard_timeout_secs(test_mode, dry_run) {
                        let th = current_theme_eff(theme_override);
                        let summary = if i18n::current_locale() == "en" {
                            format!("Layout changed to {}", choice_title(choice))
                        } else {
                            format!("{}: {}", i18n::tr("Display"), choice_title(choice))
                        };
                        let (dec, rev_err) = run_keep_or_revert_modal(
                            &conn,
                            screen_num,
                            scale,
                            &pkeys,
                            &lkeys,
                            &mut text_engine,
                            &mut cursors,
                            &th,
                            &summary,
                            &revert,
                            secs,
                            &STOP,
                            server.as_mut(),
                        );
                        match dec {
                            GuardDecision::Kept => true,
                            GuardDecision::Reverted | GuardDecision::TimedOut => {
                                last_result = if let Some(err) = rev_err {
                                    format!("revert_error: {err}")
                                } else if dec == GuardDecision::TimedOut {
                                    "reverted_timeout".into()
                                } else {
                                    "reverted".into()
                                };
                                false
                            }
                        }
                    } else {
                        true
                    };
                    if kept {
                        let mut patch = Map::new();
                        patch.insert("choice".into(), json!(choice));
                        state.insert("choice".into(), json!(choice));
                        let _ = config::merge_write(&state_path(), &patch, &[], true);
                        snap.choice = Some(choice.to_string());
                        last_result = "kept".into();
                    }
                    spawn_bg_refresh(false, &mut refresh_in_flight);
                    if !opts.resident && opts.test_sock.is_none() {
                        break;
                    }
                }
                Err(e) => {
                    last_result = format!("error: {e}");
                    message = e;
                    message_is_err = true;
                    need_repaint = true;
                }
            }
        }

        if let Some(hz) = apply_rate_req {
            match apply_rate(hz, &snap) {
                Ok(ApplyOutcome::Same) => {
                    last_result = "same".into();
                    hide_flyout(
                        &conn,
                        &mut surface,
                        &mut kb_grab,
                        &mut ptr_grab,
                        &mut cursors,
                        &mut visible,
                        &mut hovered,
                        &mut pressed_target,
                    );
                    if !opts.resident && opts.test_sock.is_none() {
                        break;
                    }
                }
                Ok(ApplyOutcome::Applied { revert, .. }) => {
                    hide_flyout(
                        &conn,
                        &mut surface,
                        &mut kb_grab,
                        &mut ptr_grab,
                        &mut cursors,
                        &mut visible,
                        &mut hovered,
                        &mut pressed_target,
                    );
                    let kept = if let Some(secs) = guard_timeout_secs(test_mode, dry_run) {
                        let th = current_theme_eff(theme_override);
                        let summary = if i18n::current_locale() == "en" {
                            format!("Refresh rate changed to {hz} Hz")
                        } else {
                            format!("{}: {hz} Hz", i18n::tr("Refresh rate"))
                        };
                        let (dec, rev_err) = run_keep_or_revert_modal(
                            &conn,
                            screen_num,
                            scale,
                            &pkeys,
                            &lkeys,
                            &mut text_engine,
                            &mut cursors,
                            &th,
                            &summary,
                            &revert,
                            secs,
                            &STOP,
                            server.as_mut(),
                        );
                        match dec {
                            GuardDecision::Kept => true,
                            GuardDecision::Reverted | GuardDecision::TimedOut => {
                                last_result = if let Some(err) = rev_err {
                                    format!("revert_error: {err}")
                                } else if dec == GuardDecision::TimedOut {
                                    "reverted_timeout".into()
                                } else {
                                    "reverted".into()
                                };
                                false
                            }
                        }
                    } else {
                        true
                    };
                    if kept {
                        snap.current_rate = Some(hz);
                        last_result = "kept".into();
                    }
                    spawn_bg_refresh(false, &mut refresh_in_flight);
                    if !opts.resident && opts.test_sock.is_none() {
                        break;
                    }
                }
                Err(e) => {
                    last_result = format!("error: {e}");
                    message = e;
                    message_is_err = true;
                    need_repaint = true;
                }
            }
        }

        // 4. Poll IPC server commands
        let mut set_choice_ipc: Option<String> = None;
        let mut state_updates_ipc: Vec<(String, Value)> = Vec::new();
        if let Some(ref mut srv) = server {
            let _ = srv.poll_once(|line, _peer| {
                let trimmed = line.trim();
                if let Some(r) = cli::serve_hook(
                    trimmed,
                    &keys,
                    || keys.effective(&config::read(&state_path())),
                    |k, v| {
                        let mut obj = Map::new();
                        obj.insert(k.to_string(), v.clone());
                        let res = config::merge_write(&state_path(), &obj, &[], true)
                            .map(|_| ())
                            .map_err(|e| e.to_string());
                        if res.is_ok() {
                            state_updates_ipc.push((k.to_string(), v.clone()));
                        }
                        if k == "choice" {
                            if let Some(s) = v.as_str() {
                                set_choice_ipc = Some(s.to_string());
                            }
                        }
                        res
                    },
                    || {
                        let th = current_theme_eff(theme_override);
                        let eff = keys.effective(&state);
                        let mut st = Map::new();
                        st.insert("theme".into(), json!(th.apps_mode.as_str()));
                        st.insert("theme_which".into(), json!("apps"));
                        st.insert("visible".into(), json!(visible));
                        st.insert("choice".into(), json!(snap.choice));
                        st.insert("selected".into(), json!(CHOICES[selected]));
                        st.insert("displays".into(), json!(snap.outs.len()));
                        st.insert("outputs".into(), json!(snap.outs.len()));
                        st.insert("busy".into(), json!(false));
                        st.insert("resident".into(), json!(opts.resident));
                        st.insert(
                            "auto_show".into(),
                            json!(eff.get("auto_show").and_then(Value::as_bool).unwrap_or(true)),
                        );
                        st.insert("last".into(), json!(last_result));
                        st.insert("rates".into(), json!(snap.rates));
                        st.insert("current_rate".into(), json!(snap.current_rate));
                        st.insert("backend".into(), json!(detect_backend().as_str()));
                        st.insert("open_ms".into(), json!(open_ms));
                        st.insert("monitors".into(), json!(badge_line(&monitor_badges(&snap.outs))));
                        let root_rect = |r: &crate::render::HitRect| {
                            json!([panel_xy_cur.0 + r.x, panel_xy_cur.1 + r.y, r.w, r.h])
                        };
                        st.insert(
                            "tile_rects".into(),
                            json!(hits.tiles.iter().map(root_rect).collect::<Vec<_>>()),
                        );
                        st.insert(
                            "rate_rects".into(),
                            json!(hits.rates.iter().map(|(_, r)| root_rect(r)).collect::<Vec<_>>()),
                        );
                        st.insert("detect_rect".into(), json!(hits.detect.as_ref().map(root_rect)));
                        st.insert(
                            "shm_bytes".into(),
                            json!(surface.width() * surface.height() * 4),
                        );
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
                    "SHOW" | "PROJECT" => {
                        let _ = i18n::reload_active_locale();
                        if visible {
                            if snap.outs.len() >= 2 {
                                selected = (selected + 1) % CHOICES.len();
                                need_repaint = true;
                            }
                        } else {
                            ptr_grab.take();
                            kb_grab.take();
                            let (kb, ptr) = show_flyout(
                                &mut surface,
                                &mut text_engine,
                                &snap,
                                &mut selected,
                                &mut hovered,
                                &mut pressed_target,
                                &mut hits,
                                &mut message,
                                &mut message_is_err,
                                &mut visible,
                                &mut open_ms,
                                &mut panel_w_cur,
                                &mut panel_h_cur,
                                &mut panel_xy_cur,
                                theme_override,
                                true,
                            );
                            kb_grab = kb;
                            ptr_grab = ptr;
                            spawn_bg_refresh(false, &mut refresh_in_flight);
                        }
                        Some("OK".into())
                    }
                    "TOGGLE" => {
                        let _ = i18n::reload_active_locale();
                        if visible {
                            hide_flyout(
                                &conn,
                                &mut surface,
                                &mut kb_grab,
                                &mut ptr_grab,
                                &mut cursors,
                                &mut visible,
                                &mut hovered,
                                &mut pressed_target,
                            );
                        } else {
                            ptr_grab.take();
                            kb_grab.take();
                            let (kb, ptr) = show_flyout(
                                &mut surface,
                                &mut text_engine,
                                &snap,
                                &mut selected,
                                &mut hovered,
                                &mut pressed_target,
                                &mut hits,
                                &mut message,
                                &mut message_is_err,
                                &mut visible,
                                &mut open_ms,
                                &mut panel_w_cur,
                                &mut panel_h_cur,
                                &mut panel_xy_cur,
                                theme_override,
                                true,
                            );
                            kb_grab = kb;
                            ptr_grab = ptr;
                            spawn_bg_refresh(false, &mut refresh_in_flight);
                        }
                        Some("OK".into())
                    }
                    "HIDE" => {
                        hide_flyout(
                            &conn,
                            &mut surface,
                            &mut kb_grab,
                            &mut ptr_grab,
                            &mut cursors,
                            &mut visible,
                            &mut hovered,
                            &mut pressed_target,
                        );
                        Some("OK".into())
                    }
                    "REFRESH" | "DETECT" => {
                        match query_outputs(verb == "DETECT", Some((&conn, root))) {
                            Ok(outs) => {
                                known_outputs =
                                    Some(outs.iter().map(|o| o.output.clone()).collect());
                                apply_topology_update(
                                    outs,
                                    &mut snap,
                                    &mut selected,
                                    &mut state,
                                    true,
                                );
                                if visible {
                                    need_repaint = true;
                                }
                                Some("OK".into())
                            }
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    }
                    "THEME" if test_mode => {
                        if let Some(m) = ThemeMode::from_str_opt(rest) {
                            theme_override = Some(m);
                            if visible {
                                need_repaint = true;
                            }
                            Some("OK".into())
                        } else {
                            Some("ERR invalid theme".into())
                        }
                    }
                    "SHOT" if test_mode && !rest.is_empty() => {
                        if visible && need_repaint {
                            hits = do_paint(
                                &mut surface,
                                &mut text_engine,
                                &snap,
                                selected,
                                hovered,
                                pressed_target,
                                &message,
                                message_is_err,
                                theme_override,
                            );
                            let _ = surface.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                            need_repaint = false;
                        }
                        match surface.save_png(Path::new(rest)) {
                            Ok(()) => Some("OK".into()),
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    }
                    "QUIT" => {
                        hide_flyout(
                            &conn,
                            &mut surface,
                            &mut kb_grab,
                            &mut ptr_grab,
                            &mut cursors,
                            &mut visible,
                            &mut hovered,
                            &mut pressed_target,
                        );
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
        for (k, v) in state_updates_ipc {
            state.insert(k, v);
        }
        if let Some(ch) = set_choice_ipc {
            if snap.outs.len() >= 2 {
                snap.choice = Some(ch.clone());
            }
            if let Some(i) = CHOICES.iter().position(|c| *c == ch) {
                selected = i;
            }
            if visible {
                need_repaint = true;
            }
        }

        // 5. Watch shell theme/fonts, locale.json & project.json live changes
        if let Some(ref mut w) = watcher {
            let changed = w.drain_changes();
            if !changed.is_empty() {
                if changed.contains(&locale_file) {
                    let _ = i18n::reload_active_locale();
                }
                state = config::read(&state_path());
                if visible {
                    need_repaint = true;
                }
            }
        }

        // 6. Atomic single-present MIT-SHM repaint
        if need_repaint && visible {
            hits = do_paint(
                &mut surface,
                &mut text_engine,
                &snap,
                selected,
                hovered,
                pressed_target,
                &message,
                message_is_err,
                theme_override,
            );
            let _ = surface.present(&conn, win, gc, depth);
            let _ = conn.flush();
        }

        // 7. Sleep with 0% CPU until X11 / IPC / inotify / bg-thread / hotplug timer fires
        let client_fds = server.as_ref().map(|s| s.client_fds()).unwrap_or_default();
        let mut pfds = vec![
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sfd,
                events: if sfd >= 0 { libc::POLLIN } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: wfd,
                events: if wfd >= 0 { libc::POLLIN } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: bgfd,
                events: if bgfd >= 0 { libc::POLLIN } else { 0 },
                revents: 0,
            },
        ];
        // Clients accepted earlier whose line has not arrived yet: without these fds the
        // loop would sleep forever and the sender would time out.
        pfds.extend(client_fds.iter().map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        }));
        let need_grab_retry =
            visible && opts.shot.is_none() && (kb_grab.is_none() || ptr_grab.is_none());
        let timeout_ms = loop_timeout_ms(
            hotplug_deadline.map(|dl| dl.saturating_duration_since(Instant::now())),
            need_grab_retry,
            !client_fds.is_empty(),
        );
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
    }

    hide_flyout(
        &conn,
        &mut surface,
        &mut kb_grab,
        &mut ptr_grab,
        &mut cursors,
        &mut visible,
        &mut hovered,
        &mut pressed_target,
    );
    cursors.release(&conn);
    0
}

fn print_help() {
    println!(
        "nfua-project-rs — Super+P Display Projection Switcher Flyout\n\n\
         Usage:\n\
         \x20 nfua-project-rs [--show]          Show flyout (or cycle next choice if open)\n\
         \x20 nfua-project-rs --toggle          Toggle flyout visibility\n\
         \x20 nfua-project-rs --hide            Hide flyout\n\
         \x20 nfua-project-rs --resident        Run resident background daemon\n\
         \x20 nfua-project-rs --standalone      Run one-shot interactive flyout\n\
         \x20 nfua-project-rs --shot FILE [--theme dark|light]  Render once to PNG and exit\n\
         \x20 nfua-project-rs --dry-run         Never change the real display layout\n\
         \x20 nfua-project-rs --status          Print JSON daemon status\n\
         \x20 nfua-project-rs --keys            List settable config keys\n\
         \x20 nfua-project-rs --get <key>       Read config key\n\
         \x20 nfua-project-rs --set <k> <v>     Write config key\n\
         \x20 nfua-project-rs --quit            Stop running daemon\n\n\
         Keys: 1-4 pick and apply, arrows move in the 2x2 grid, Enter / Space apply, Esc closes."
    );
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        std::process::exit(0);
    }

    let sock = socket_path();
    let keys = key_table();

    if let Some(rc) = cli::try_offline_hooks(&args, &sock, &state_path(), &keys) {
        std::process::exit(rc);
    }

    let mut resident = false;
    let mut standalone = false;
    let mut dry_run = false;
    let mut shot: Option<PathBuf> = None;
    let mut test_sock: Option<PathBuf> = None;
    let mut theme: Option<ThemeMode> = None;
    let mut ipc_cmd: Option<&'static str> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--daemon" | "--resident" => resident = true,
            "--in-unit" => {} // systemd unit compat flag
            "--standalone" => standalone = true,
            "--dry-run" => dry_run = true,
            "--shot" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    shot = Some(PathBuf::from(v));
                }
            }
            "--theme" => {
                i += 1;
                match args.get(i).and_then(|v| ThemeMode::from_str_opt(v)) {
                    Some(m) => theme = Some(m),
                    None => {
                        eprintln!("{APP}: --theme needs dark or light");
                        std::process::exit(2);
                    }
                }
            }
            "--test-sock" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    test_sock = Some(PathBuf::from(v));
                }
            }
            "--show" => ipc_cmd = Some("SHOW"),
            "--toggle" => ipc_cmd = Some("TOGGLE"),
            "--hide" => ipc_cmd = Some("HIDE"),
            "--quit" => ipc_cmd = Some("QUIT"),
            other => {
                eprintln!("{APP}: unknown option {other} (see --help)");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    if resident {
        std::process::exit(run_app(LaunchOpts {
            resident: true,
            theme,
            dry_run,
            shot,
            test_sock,
        }));
    }

    if standalone || shot.is_some() || test_sock.is_some() {
        std::process::exit(run_app(LaunchOpts {
            resident: false,
            theme,
            dry_run,
            shot,
            test_sock,
        }));
    }

    if let Some(cmd) = ipc_cmd {
        match ipc::ask(&sock, cmd, Duration::from_secs(2)) {
            ipc::AskResult::Reply(_) => std::process::exit(0),
            _ => std::process::exit(1),
        }
    }

    // No args: ask running daemon to SHOW; if none is running, open standalone one-shot flyout
    match ipc::ask(&sock, "SHOW", Duration::from_secs(2)) {
        ipc::AskResult::Reply(_) => std::process::exit(0),
        _ => std::process::exit(run_app(LaunchOpts {
            resident: false,
            theme,
            dry_run,
            shot: None,
            test_sock: None,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_project_choices_and_key_table() {
        let kt = key_table();
        assert_eq!(CHOICES.len(), 4);
        assert_eq!(CHOICES[0], "pc");
        assert_eq!(CHOICES[3], "second");
        let eff = kt.effective(&Map::new());
        assert_eq!(eff.get("choice").and_then(|v| v.as_str()), Some("pc"));
        assert_eq!(eff.get("auto_show").and_then(|v| v.as_bool()), Some(true));
    }

    #[test]
    fn idle_loop_blocks_forever_and_timers_stay_bounded() {
        assert_eq!(loop_timeout_ms(None, false, false), -1);
        assert_eq!(loop_timeout_ms(None, true, false), 30);
        assert_eq!(loop_timeout_ms(None, false, true), 1000);
        assert_eq!(loop_timeout_ms(Some(Duration::ZERO), false, false), 1);
        assert_eq!(loop_timeout_ms(Some(Duration::from_secs(9)), false, false), 500);
        assert_eq!(loop_timeout_ms(Some(Duration::from_secs(9)), true, true), 30);
        assert_eq!(loop_timeout_ms(Some(Duration::from_millis(120)), false, true), 120);
    }

    #[test]
    fn test_project_i18n_uk_and_en() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = i18n::active_locale();

        i18n::set_active_locale("en").unwrap();
        assert_eq!(choice_title("duplicate"), "Duplicate");
        assert_eq!(choice_title("extend"), "Extend");
        assert_eq!(choice_title("second"), "Second screen only");

        i18n::set_active_locale("uk").unwrap();
        assert_eq!(choice_title("duplicate"), "Дублювати");
        assert_eq!(choice_title("extend"), "Розширити");
        assert_eq!(choice_title("second"), "Лише другий екран");
        assert_eq!(i18n::tr("Project"), "Проєктування");
        assert_eq!(i18n::tr("Refresh rate"), "Частота оновлення");
        assert_eq!(i18n::tr("Display settings"), "Параметри дисплея");
        assert_eq!(i18n::tr("Keep changes"), "Зберегти зміни");
        assert_eq!(i18n::tr("Revert"), "Повернути");

        let _ = i18n::set_active_locale(&prev);
    }
}
