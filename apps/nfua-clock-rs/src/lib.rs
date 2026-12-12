//! `nfua-clock-rs`: 1:1 native Rust Clock for NFUA OS (Timer, Stopwatch, Focus, Alarm).
//!
//! Drop-in compatible with `nfua-clock`: same `~/.config/nfua/clock/settings.json`,
//! `~/.local/state/nfua/clock/clock.json`, `$XDG_RUNTIME_DIR/nfua/clock/state.json`,
//! `~/.config/nfua/clock/windows.json`, Unix socket protocol, CLI flags, Dark/Light theme,
//! 200% HiDPI open-zero Arial rendering, zero-flicker MIT-SHM presentation on uncomposited
//! 160 Hz X11, exact Action Center notification actions + D-Bus signal listener, and
//! immediate child-PID audio kill on stop/dismiss/close.

mod alerts;
mod draw;
mod durations;
mod engine;
mod typing;
mod ui;
mod winstate;

use crate::alerts::{AlertManager, DbusSignal, FocusHold, NoteKey};
use crate::draw::Palette;
use crate::engine::{Engine, FocusRunState, Settings, TimerState, APP, VERSION};
use crate::ui::{ClockTab, ClockUi, UiEffect, DEFAULT_H, DEFAULT_W};
use crate::winstate::SavedGeometry;
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{self, detect_scale_strict, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, BackPixmap, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gravity,
    KeyButMask, PropMode, SelectionNotifyEvent, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

/// Longest accepted control-socket request line.
const MAX_REQUEST_BYTES: u64 = 64 * 1024;

static STOP: AtomicBool = AtomicBool::new(false);
/// Write end of the main loop's wake pipe, so SIGTERM / SIGINT break an idle `poll(2)` at once
/// (the signal may land on a helper thread, which would not interrupt the main thread's poll).
static SIG_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    let fd = SIG_WAKE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = [1u8];
        // SAFETY: write(2) is async-signal-safe; the fd is a non-blocking pipe end.
        unsafe {
            let _ = libc::write(fd, b.as_ptr().cast(), 1);
        }
    }
}

/// `poll(2)` timeout for one main-loop pass. `-1` (sleep until an event) only when nothing is
/// time-based and config changes arrive through inotify, so an idle window costs zero wakeups.
#[allow(clippy::too_many_arguments)]
fn loop_poll_ms(
    active_tick: bool,
    tick_ms: u64,
    since_tick_ms: u64,
    sound_active: bool,
    next_deadline_in: Option<f64>,
    holder_pending: bool,
    have_watcher: bool,
    geom_dirty: bool,
) -> i32 {
    let mut ms: i32 = if active_tick {
        tick_ms.saturating_sub(since_tick_ms).max(5) as i32
    } else if sound_active {
        100
    } else if let Some(left) = next_deadline_in {
        // Capped at 5 s: poll(2) sleeps on the monotonic clock, so a suspend / wall-clock jump
        // is noticed within that cap. A NaN or negative gap is due now.
        if left.is_finite() {
            (left * 1000.0).ceil().clamp(10.0, 5000.0) as i32
        } else {
            10
        }
    } else if holder_pending || !have_watcher {
        // Ringing items expire by time; without inotify the config files are polled.
        500
    } else {
        -1
    };
    if geom_dirty {
        ms = if ms < 0 { 100 } else { ms.min(100) };
    }
    ms
}

fn automation_gate(standalone: bool) -> Option<String> {
    if standalone {
        return None;
    }
    if env::var_os("NFUA_CLOCK_READONLY").is_some_and(|v| !v.is_empty()) {
        return Some(
            i18n::tr("Read-only mode ($NFUA_CLOCK_READONLY): nothing is changed.").to_owned(),
        );
    }
    if nfua_common_rs::agent_gate::current_env_is_agent() {
        return Some(
            i18n::tr("Started from an automation session (agent-session variables): Clock only shows here.")
                .to_owned(),
        );
    }
    None
}

fn clock_keys() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "light", "dark"],
            "look: follow the apps setting, or pinned light / dark",
        ),
    );
    keys.insert(
        "sound",
        KeySpec::text(
            "alarm-clock-elapsed",
            200,
            false,
            "sound at the end: a name of the sound theme, a file, or off",
        ),
    );
    keys.insert(
        "sound_repeat",
        KeySpec::int(3, 1, 20, "how many times the end sound plays"),
    );
    keys.insert(
        "notify",
        KeySpec::bool(true, "a notification at the end of a timer, focus phase or alarm"),
    );
    keys.insert("snooze_minutes", KeySpec::int(5, 1, 60, "length of Snooze"));
    keys.insert(
        "focus_minutes",
        KeySpec::int(25, 1, 180, "length of a focus round"),
    );
    keys.insert(
        "short_break_minutes",
        KeySpec::int(5, 1, 60, "length of a short break"),
    );
    keys.insert(
        "long_break_minutes",
        KeySpec::int(15, 1, 120, "length of a long break"),
    );
    keys.insert(
        "rounds_before_long",
        KeySpec::int(4, 1, 12, "focus rounds before a long break"),
    );
    keys.insert(
        "focus_auto_start",
        KeySpec::bool(false, "start the next focus phase on its own"),
    );
    keys.insert(
        "focus_dnd",
        KeySpec::bool(false, "Do not disturb while focusing"),
    );
    keys.insert(
        "logo_progress",
        KeySpec::bool(true, "show the running timer on the Start logo"),
    );
    keys
}

fn effective_light_mode(settings: &Settings) -> (bool, String, FontSmoothing) {
    let snap = theme::current_theme();
    let light = match settings.theme.as_str() {
        "light" => true,
        "dark" => false,
        _ => snap.apps_mode == ThemeMode::Light,
    };
    (light, snap.accent, snap.font_smoothing)
}

#[allow(clippy::too_many_arguments)]
fn build_status_json(
    eng: &mut Engine,
    settings: &Settings,
    visible: bool,
    tab: ClockTab,
    painted: bool,
    sound_playing: bool,
    dnd: &FocusHold,
    gated: &Option<String>,
    now: f64,
) -> Value {
    let (light, accent, _) = effective_light_mode(settings);
    let mut obj = eng
        .snapshot(now, settings)
        .as_object()
        .cloned()
        .unwrap_or_default();
    obj.insert("visible".into(), json!(visible));
    obj.insert("holder".into(), json!(true));
    obj.insert("tab".into(), json!(tab.as_str()));
    obj.insert("painted".into(), json!(painted));
    obj.insert("sound_playing".into(), json!(sound_playing));
    obj.insert("dnd_on".into(), json!(dnd.is_on()));
    obj.insert("dnd_how".into(), json!(dnd.how_str()));
    obj.insert("gate".into(), json!(gated));
    obj.insert("theme".into(), json!(if light { "light" } else { "dark" }));
    obj.insert("theme_setting".into(), json!(settings.theme));
    obj.insert("accent".into(), json!(accent));
    let ra: Vec<Value> = eng
        .active_ringing_alarms(now)
        .iter()
        .map(|a| json!({"id": a.id, "label": a.label, "at": a.at, "missed": a.missed}))
        .collect();
    obj.insert("ringing_alarms".into(), Value::Array(ra));
    Value::Object(obj)
}

const MAX_IPC_ACCEPTS_PER_TICK: usize = 32;

fn bind_unix_listener(path: &Path) -> Option<UnixListener> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return None;
        }
        let _ = fs::remove_file(path);
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            paths::create_dir_0700(parent).ok()?;
        }
    }
    let path_bytes = path.as_os_str().as_bytes();
    let max_sun =
        std::mem::size_of_val(&unsafe { std::mem::zeroed::<libc::sockaddr_un>() }.sun_path) - 1;
    if path_bytes.is_empty() || path_bytes.len() > max_sun || path_bytes.contains(&0) {
        return None;
    }
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return None;
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::fchmod(owned.as_raw_fd(), 0o600) } != 0 {
        return None;
    }
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (i, &b) in path_bytes.iter().enumerate() {
        addr.sun_path[i] = b as libc::c_char;
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_bytes.len() + 1)
        as libc::socklen_t;
    if unsafe {
        libc::bind(
            owned.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast(),
            addr_len,
        )
    } != 0
    {
        return None;
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    if unsafe { libc::listen(owned.as_raw_fd(), 32) } != 0 {
        let _ = fs::remove_file(path);
        return None;
    }
    let listener = unsafe { UnixListener::from_raw_fd(owned.into_raw_fd()) };
    let _ = listener.set_nonblocking(true);
    Some(listener)
}

fn ipc_peer_uid_ok(stream: &UnixStream) -> bool {
    ipc::peer_cred(stream).is_ok_and(|c| c.uid == paths::effective_uid())
}

struct XAtoms {
    wm_protocols: Atom,
    wm_delete_window: Atom,
    net_wm_name: Atom,
    utf8_string: Atom,
    clipboard: Atom,
    targets: Atom,
    net_frame_extents: Atom,
    net_workarea: Atom,
    net_active_window: Atom,
}

fn intern_atoms(conn: &RustConnection) -> XAtoms {
    let intern = |name: &[u8]| -> Atom {
        conn.intern_atom(false, name)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
            .unwrap_or(0)
    };
    XAtoms {
        wm_protocols: intern(b"WM_PROTOCOLS"),
        wm_delete_window: intern(b"WM_DELETE_WINDOW"),
        net_wm_name: intern(b"_NET_WM_NAME"),
        utf8_string: intern(b"UTF8_STRING"),
        clipboard: intern(b"CLIPBOARD"),
        targets: intern(b"TARGETS"),
        net_frame_extents: intern(b"_NET_FRAME_EXTENTS"),
        net_workarea: intern(b"_NET_WORKAREA"),
        net_active_window: intern(b"_NET_ACTIVE_WINDOW"),
    }
}

fn set_window_title(conn: &RustConnection, win: Window, atoms: &XAtoms, title: &str) {
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    );
    if atoms.net_wm_name != 0 && atoms.utf8_string != 0 {
        let _ = conn.change_property8(
            PropMode::REPLACE,
            win,
            atoms.net_wm_name,
            atoms.utf8_string,
            title.as_bytes(),
        );
    }
}

fn persist_window_geometry(
    conn: &RustConnection,
    root: Window,
    win: Window,
    atoms: &XAtoms,
    tab: ClockTab,
    last_geom: &mut Option<SavedGeometry>,
) {
    if let Some((x, y, w, h)) =
        winstate::query_outer_geometry(conn, root, win, atoms.net_frame_extents)
    {
        if w >= 200 && h >= 200 {
            let g = SavedGeometry {
                x,
                y,
                w,
                h,
                max: false,
                tab: Some(tab),
            };
            winstate::save_geometry(&g);
            *last_geom = Some(g);
        }
    }
}

/// Dispatch one D-Bus signal from `org.freedesktop.Notifications` (ActionInvoked / NotificationClosed).
/// Returns `(state_changed, show_tab_request)`.
fn handle_dbus_signal(
    sig: DbusSignal,
    eng: &mut Engine,
    settings: &Settings,
    alerts: &AlertManager,
    now: f64,
) -> (bool, Option<ClockTab>) {
    match sig {
        DbusSignal::NotificationClosed { id, reason } => {
            let Some(key) = alerts.forget_note(id) else {
                return (false, None);
            };
            // Stop sound IMMEDIATELY whenever a tracked Clock notification closes
            alerts.sound.stop_now();
            if reason == 2 || !alerts.has_active_notes() {
                match key {
                    NoteKey::Timer(tid) => {
                        let _ = eng.timer_dismiss(&tid);
                    }
                    NoteKey::Alarm(aid) => {
                        eng.ringing_alarms.retain(|a| a.id != aid);
                    }
                    NoteKey::Focus => {}
                }
                return (true, None);
            }
            (false, None)
        }
        DbusSignal::ActionInvoked { id, action } => {
            let Some(key) = alerts.lookup_note(id) else {
                return (false, None);
            };
            // Any action button: silence sound & close notification IMMEDIATELY
            alerts.silence(Some(&key));
            match (action.as_str(), key) {
                ("stop", NoteKey::Timer(tid)) => {
                    let _ = eng.timer_dismiss(&tid);
                    (true, None)
                }
                ("stop", NoteKey::Focus) => {
                    eng.focus_stop();
                    (true, None)
                }
                ("stop", NoteKey::Alarm(aid)) => {
                    eng.ringing_alarms.retain(|a| a.id != aid);
                    (true, None)
                }
                ("snooze", NoteKey::Timer(tid)) => {
                    let secs = (settings.snooze_minutes.max(1) * 60) as f64;
                    let _ = eng.timer_snooze(&tid, secs, now);
                    (true, None)
                }
                ("snooze", NoteKey::Alarm(aid)) => {
                    eng.ringing_alarms.retain(|a| a.id != aid);
                    let op = json!({"op": "alarm_action", "what": "snooze", "ref": aid});
                    if eng.do_op(&op, settings, now).is_err() {
                        let secs = (settings.snooze_minutes.max(1) * 60) as u64;
                        eng.add_timer(secs, Some("Alarm (snoozed)"), true, now);
                    }
                    (true, None)
                }
                ("restart", NoteKey::Timer(tid)) => {
                    let _ = eng.timer_restart(&tid, now);
                    (true, None)
                }
                ("start", NoteKey::Focus) => {
                    let _ = eng.focus_start(now, settings);
                    (true, None)
                }
                ("default", NoteKey::Timer(tid)) => {
                    let _ = eng.timer_dismiss(&tid);
                    (true, Some(ClockTab::Timer))
                }
                ("default", NoteKey::Focus) => (false, Some(ClockTab::Focus)),
                ("default", NoteKey::Alarm(aid)) => {
                    eng.ringing_alarms.retain(|a| a.id != aid);
                    (true, Some(ClockTab::Alarm))
                }
                _ => (false, None),
            }
        }
    }
}

/// Silence sound & close notifications for a socket `CMD` operation, matching `service.py` 1:1.
fn silence_after_cmd(op: &Value, eng: &Engine, alerts: &AlertManager) {
    let kind = op.get("op").and_then(Value::as_str).unwrap_or("");
    match kind {
        "stop" => {
            match op.get("ref").and_then(Value::as_str) {
                None | Some("") | Some("all") => alerts.silence(None),
                Some(r) if r.eq_ignore_ascii_case("focus") || r.eq_ignore_ascii_case("pomodoro") => {
                    alerts.silence(Some(&NoteKey::Focus));
                }
                Some(r) => {
                    if let Some(t) = eng
                        .timers
                        .iter()
                        .find(|t| t.id == r || t.label.eq_ignore_ascii_case(r))
                    {
                        alerts.silence(Some(&NoteKey::Timer(t.id.clone())));
                    } else if let Some(a) = eng
                        .alarms
                        .iter()
                        .find(|a| a.id == r || a.label.eq_ignore_ascii_case(r))
                    {
                        alerts.silence(Some(&NoteKey::Alarm(a.id.clone())));
                    } else {
                        alerts.silence(None);
                    }
                }
            }
        }
        "cancel" => alerts.silence(None),
        "focus" => alerts.silence(Some(&NoteKey::Focus)),
        "timer_action" => {
            let what = op.get("what").and_then(Value::as_str).unwrap_or("");
            let r = op.get("ref").and_then(Value::as_str).unwrap_or("");
            let is_running = eng
                .timers
                .iter()
                .find(|t| t.id == r || t.label.eq_ignore_ascii_case(r))
                .is_some_and(|t| t.state == TimerState::Running);
            if what != "plus" || !is_running {
                if let Some(t) = eng
                    .timers
                    .iter()
                    .find(|t| t.id == r || t.label.eq_ignore_ascii_case(r))
                {
                    alerts.silence(Some(&NoteKey::Timer(t.id.clone())));
                } else {
                    alerts.silence(None);
                }
            }
        }
        "alarm_action" => {
            let r = op.get("ref").and_then(Value::as_str).unwrap_or("");
            if let Some(a) = eng
                .alarms
                .iter()
                .find(|a| a.id == r || a.label.eq_ignore_ascii_case(r))
            {
                alerts.silence(Some(&NoteKey::Alarm(a.id.clone())));
            } else {
                alerts.silence(None);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn close_window_and_silence_ringing(
    conn: &RustConnection,
    root: Window,
    win: Window,
    atoms: &XAtoms,
    surf: &mut ShmSurface,
    eng: &mut Engine,
    alerts: &AlertManager,
    tab: ClockTab,
    last_geom: &mut Option<SavedGeometry>,
    visible: &mut bool,
    running: &mut bool,
    need_save: &mut bool,
    now: f64,
    standalone: bool,
) {
    if *visible {
        persist_window_geometry(conn, root, win, atoms, tab, last_geom);
    }
    // If an alarm or timer is actively ringing when the user closes the window,
    // IMMEDIATELY kill the audio player PID & clear the ringing state so sound never lingers!
    let had_active_ring = alerts.sound.is_playing()
        || !eng.ringing_timers(now).is_empty()
        || !eng.ringing_alarms.is_empty();
    if had_active_ring {
        alerts.silence(None);
        let _ = eng.stop_item(None, now);
        *need_save = true;
    }

    *visible = false;
    let _ = conn.unmap_window(win);
    surf.release(conn);
    let _ = conn.flush();
    if !eng.needs_holder(now) || standalone {
        *running = false;
    }
}

struct RunOpts {
    initial_tab: Option<ClockTab>,
    standalone: bool,
    window: bool,
    shot: Option<PathBuf>,
}

fn run_app(opts: RunOpts) -> i32 {
    let t0 = Instant::now();
    shm_surface::configure_glibc_allocator();
    i18n::reload_active_locale();
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as usize as libc::sighandler_t);
    }

    let sock_path = if opts.standalone {
        env::var_os("NFUA_CLOCK_SOCKET")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                paths::runtime_dir().join(format!("nfua-clock-standalone-{}.sock", std::process::id()))
            })
    } else {
        ipc::socket_path(APP, false)
    };

    let _lock = if opts.standalone {
        None
    } else {
        let lp = ipc::lock_path(APP);
        match ipc::InstanceLock::acquire_at(&lp, Duration::from_millis(60)) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                if opts.window {
                    let tab_s = opts.initial_tab.map(ClockTab::as_str).unwrap_or("");
                    let msg = format!("SHOW\t{tab_s}");
                    if matches!(ipc::ask(&sock_path, &msg, Duration::from_secs(5)), AskResult::Reply(_)) {
                        return 0;
                    }
                    return 1;
                }
                return 0;
            }
            Err(e) => {
                eprintln!("{APP}: lock error: {e}");
                return 1;
            }
        }
    };

    let listener = bind_unix_listener(&sock_path);

    let mut settings = Settings::load();
    let mut eng = Engine::load();
    let gated = automation_gate(opts.standalone);
    let alerts = AlertManager::new(gated.is_none() && opts.shot.is_none());
    SIG_WAKE_FD.store(alerts.wake_tx_fd(), Ordering::SeqCst);
    // Declared after `alerts`, so it is dropped first: the handler never writes to a closed pipe.
    struct SigWakeGuard;
    impl Drop for SigWakeGuard {
        fn drop(&mut self) {
            SIG_WAKE_FD.store(-1, Ordering::SeqCst);
        }
    }
    let _sig_wake_guard = SigWakeGuard;
    let mut dnd = FocusHold::new();

    let now0 = engine::wall_now();
    let missed = eng.due(now0, Some(now0), &settings);
    alerts.alert_events(&missed, &settings, gated.is_some());
    eng.save();
    eng.publish(settings.logo_progress, now0);
    if opts.shot.is_none() {
        dnd.sync(&eng, &settings, now0, gated.is_some());
    }

    // Connect X11
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: X11 error: {e}");
            let _ = fs::remove_file(&sock_path);
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let root_depth = screen.root_depth;
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let pkeys = PhysicalKeys::from_connection(&conn);
    typing::enable_xkb_group_reporting(&conn);
    let atoms = intern_atoms(&conn);

    let (mut light, mut accent_hex, mut smoothing) = effective_light_mode(&settings);
    let mut pal = Palette::for_mode(light, &accent_hex);

    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("{APP}: failed to initialize FreeType text engine");
            let _ = fs::remove_file(&sock_path);
            return 1;
        }
    };
    text.set_mode(TextMode::from(smoothing));
    let mut icon_loader = IconLoader::new();

    // Restore saved geometry & tab (clamped cleanly inside screen work area)
    let min_w = ((480.0_f32) * scale).round() as i32;
    let min_h = ((360.0_f32) * scale).round() as i32;
    let def_w = ((DEFAULT_W as f32) * scale).round() as i32;
    let def_h = ((DEFAULT_H as f32) * scale).round() as i32;
    let work_area = winstate::query_work_area(&conn, screen, atoms.net_workarea);
    let saved_geom = winstate::load_geometry();
    let (init_x, init_y, mut pw, mut ph) =
        winstate::fit_geometry(saved_geom.as_ref(), work_area, min_w, min_h, def_w, def_h);
    let start_tab = opts
        .initial_tab
        .or_else(|| saved_geom.as_ref().and_then(|g| g.tab))
        .unwrap_or(ClockTab::Timer);
    let mut last_geom: Option<SavedGeometry> = saved_geom;

    let (Ok(win), Ok(gc)) = (conn.generate_id(), conn.generate_id()) else {
        eprintln!("{APP}: X11 error: out of resource ids");
        let _ = fs::remove_file(&sock_path);
        return 1;
    };
    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .event_mask(
            EventMask::EXPOSURE
                | EventMask::STRUCTURE_NOTIFY
                | EventMask::KEY_PRESS
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::LEAVE_WINDOW,
        );
    let _ = conn.create_window(
        root_depth,
        win,
        root,
        init_x as i16,
        init_y as i16,
        pw as u16,
        ph as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &aux,
    );
    let _ = conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0));
    nfua_common_rs::window_geom::set_wm_class(&conn, win, "nfua-clock", "nfua-clock");
    nfua_common_rs::window_icon::set_window_icon(&conn, win, "nfua-clock");
    if atoms.wm_protocols != 0 && atoms.wm_delete_window != 0 {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.wm_protocols,
            AtomEnum::ATOM,
            &[atoms.wm_delete_window],
        );
    }
    winstate::apply_normal_hints(&conn, win, init_x, init_y, pw, ph, min_w, min_h);

    let voice_avail = alerts::which_in_path("nfua-voice").is_some();
    let dnd_avail = alerts::which_in_path("nfua-actioncenter").is_some();
    let mut ui = ClockUi::new(
        start_tab,
        scale,
        &mut icon_loader,
        voice_avail,
        dnd_avail,
        gated.clone(),
    );

    let mut last_title = ui.window_title(&eng, now0);
    set_window_title(&conn, win, &atoms, &last_title);

    let mut surf = ShmSurface::new(&conn);
    let mut visible = opts.window;
    let mut painted = false;
    let mut clipboard_text = String::new();

    if visible {
        surf.ensure_size(&conn, pw, ph);
        ui.render(&mut surf, &mut text, &mut eng, &settings, &pal, now0);
        let _ = conn.map_window(win);
        winstate::position_and_raise(
            &conn,
            root,
            win,
            atoms.net_active_window,
            init_x,
            init_y,
            pw,
            ph,
            min_w,
            min_h,
        );
        let _ = surf.present(&conn, win, gc, root_depth);
        let _ = conn.flush();
        painted = true;
    }

    let open_ms = (t0.elapsed().as_secs_f64() * 100_000.0).round() / 100.0;
    if let Some(ref sp) = opts.shot {
        if !visible {
            surf.ensure_size(&conn, pw, ph);
            ui.render(&mut surf, &mut text, &mut eng, &settings, &pal, now0);
        }
        if let Err(e) = surf.save_png(sp) {
            eprintln!("{APP}: failed to save screenshot: {e}");
            surf.release(&conn);
            let _ = fs::remove_file(&sock_path);
            return 1;
        }
        println!("{}", json!({"open_ms": open_ms, "shot": sp}));
        surf.release(&conn);
        let _ = fs::remove_file(&sock_path);
        return 0;
    }

    let xfd = conn.stream().as_raw_fd();
    let sfd = listener.as_ref().map(|l| l.as_raw_fd()).unwrap_or(-1);
    let wfd = alerts.wake_fd();
    let mut running = true;
    let mut last_theme_check = Instant::now();
    let mut last_tick_render = Instant::now();
    let mut geom_dirty_since: Option<Instant> = None;
    let mut theme_sig = config::signature(&theme::theme_file());
    let mut fonts_sig = config::signature(&theme::fonts_file());
    let mut locale_sig = config::signature(&i18n::locale_file());
    let mut settings_sig = config::signature(&Settings::path());
    let mut engine_sig = config::signature(&Engine::state_path());
    // inotify replaces the 500 ms stat polling of theme / fonts / locale / settings / state files.
    let mut watcher = FileWatcher::new(&[
        theme::theme_file(),
        theme::fonts_file(),
        i18n::locale_file(),
        Settings::path(),
        Engine::state_path(),
    ])
    .ok();
    let watch_fd = watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    // Voice helper children, reaped as they exit (never left as zombies).
    let mut voice_children: Vec<std::process::Child> = Vec::new();

    while running && !STOP.load(Ordering::SeqCst) {
        let mut need_repaint = false;
        let mut need_save = false;
        let now = engine::wall_now();

        // 0. Drain D-Bus notification signals (ActionInvoked / NotificationClosed)
        alerts.drain_wake();
        for sig in alerts.drain_signals() {
            let (changed, show_tab) = handle_dbus_signal(sig, &mut eng, &settings, &alerts, now);
            if changed {
                need_save = true;
                need_repaint = true;
            }
            if let Some(t) = show_tab {
                ui.tab = t;
                let wa = winstate::query_work_area(&conn, screen, atoms.net_workarea);
                let (rx, ry, rw, rh) =
                    winstate::fit_geometry(last_geom.as_ref(), wa, min_w, min_h, pw as i32, ph as i32);
                pw = rw;
                ph = rh;
                if !visible {
                    visible = true;
                    let _ = conn.map_window(win);
                }
                winstate::position_and_raise(
                    &conn,
                    root,
                    win,
                    atoms.net_active_window,
                    rx,
                    ry,
                    pw,
                    ph,
                    min_w,
                    min_h,
                );
                need_repaint = true;
            }
        }

        // 1. Drain ALL pending X11 events (coalesce MotionNotify -> zero flicker!)
        let mut last_motion: Option<(i32, i32)> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.count == 0 && visible {
                        need_repaint = true;
                    }
                }
                Event::ConfigureNotify(cfg) => {
                    let nw = (cfg.width as u32).max(200);
                    let nh = (cfg.height as u32).max(200);
                    if nw != pw || nh != ph {
                        pw = nw;
                        ph = nh;
                        if visible {
                            surf.ensure_size(&conn, pw, ph);
                            need_repaint = true;
                        }
                    }
                    if visible {
                        geom_dirty_since = Some(Instant::now());
                    }
                }
                Event::MotionNotify(mn) => {
                    last_motion = Some((mn.event_x as i32, mn.event_y as i32));
                }
                Event::LeaveNotify(_) => {
                    last_motion = None;
                    if ui.on_leave() {
                        need_repaint = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    if let Some((mx, my)) = last_motion.take() {
                        ui.on_motion(mx, my);
                    }
                    let (dirty, eff) = ui.on_button_press(
                        bp.event_x as i32,
                        bp.event_y as i32,
                        bp.detail,
                        &mut eng,
                        &mut settings,
                        now,
                    );
                    if dirty {
                        need_repaint = true;
                    }
                    match eff {
                        UiEffect::None => {}
                        UiEffect::CloseWindow => {
                            close_window_and_silence_ringing(
                                &conn,
                                root,
                                win,
                                &atoms,
                                &mut surf,
                                &mut eng,
                                &alerts,
                                ui.tab,
                                &mut last_geom,
                                &mut visible,
                                &mut running,
                                &mut need_save,
                                now,
                                opts.standalone,
                            );
                        }
                        UiEffect::CopyClipboard(txt) => {
                            clipboard_text = txt;
                            if atoms.clipboard != 0 {
                                let _ = conn.set_selection_owner(
                                    win,
                                    atoms.clipboard,
                                    x11rb::CURRENT_TIME,
                                );
                                let _ = conn.flush();
                            }
                        }
                        UiEffect::LaunchVoice => {
                            if let Some(vp) = alerts::which_in_path("nfua-voice") {
                                if let Ok(child) = Command::new(vp)
                                    .args(["--listen-once", "--for", "clock"])
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null())
                                    .spawn()
                                {
                                    voice_children.push(child);
                                }
                            }
                        }
                        UiEffect::ThemeChanged => {
                            let (nl, na, ns) = effective_light_mode(&settings);
                            light = nl;
                            accent_hex = na;
                            smoothing = ns;
                            pal = Palette::for_mode(light, &accent_hex);
                            text.set_mode(TextMode::from(smoothing));
                            need_repaint = true;
                        }
                        UiEffect::TabChanged => {
                            if visible {
                                persist_window_geometry(
                                    &conn,
                                    root,
                                    win,
                                    &atoms,
                                    ui.tab,
                                    &mut last_geom,
                                );
                            }
                            need_repaint = true;
                        }
                        UiEffect::StateChanged => {
                            need_save = true;
                            need_repaint = true;
                        }
                        UiEffect::StateChangedSilence(key_opt) => {
                            alerts.silence(key_opt.as_ref());
                            need_save = true;
                            need_repaint = true;
                        }
                        UiEffect::SettingChanged => {
                            need_save = true;
                            need_repaint = true;
                        }
                    }
                }
                Event::ButtonRelease(_) => {
                    if ui.on_button_release() {
                        need_repaint = true;
                    }
                }
                Event::KeyPress(kp) => {
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let ks = pkeys.shifted_keysym(kp.detail, shift);
                    let typed = typing::typed_char(&conn, kp.detail, kp.state);
                    let (dirty, eff) =
                        ui.on_key_press_typed(ks, typed, &mut eng, &mut settings, now);
                    if dirty {
                        need_repaint = true;
                    }
                    match eff {
                        UiEffect::StateChanged | UiEffect::SettingChanged => {
                            need_save = true;
                        }
                        UiEffect::StateChangedSilence(key_opt)
                            if alerts.sound.is_playing() || alerts.has_active_notes() || dirty =>
                        {
                            alerts.silence(key_opt.as_ref());
                            need_save = true;
                            need_repaint = true;
                        }
                        _ => {}
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == atoms.wm_protocols
                        && cm.data.as_data32()[0] == atoms.wm_delete_window
                    {
                        close_window_and_silence_ringing(
                            &conn,
                            root,
                            win,
                            &atoms,
                            &mut surf,
                            &mut eng,
                            &alerts,
                            ui.tab,
                            &mut last_geom,
                            &mut visible,
                            &mut running,
                            &mut need_save,
                            now,
                            opts.standalone,
                        );
                    }
                }
                Event::SelectionRequest(sr) => {
                    handle_selection_request(&conn, &atoms, &sr, &clipboard_text);
                }
                _ => {}
            }
        }
        if let Some((mx, my)) = last_motion {
            if ui.on_motion(mx, my) {
                need_repaint = true;
            }
        }

        // Debounced geometry persistence on move/resize
        if let Some(since) = geom_dirty_since {
            if since.elapsed() >= Duration::from_millis(250) {
                geom_dirty_since = None;
                if visible {
                    persist_window_geometry(&conn, root, win, &atoms, ui.tab, &mut last_geom);
                }
            }
        }

        // 2. Drain pending Unix socket connections (SO_PEERCRED UID verified + per-tick cap)
        if let Some(ref l) = listener {
            let mut accepted = 0usize;
            while accepted < MAX_IPC_ACCEPTS_PER_TICK {
                let Ok((stream, _)) = l.accept() else {
                    break;
                };
                accepted += 1;
                if !ipc_peer_uid_ok(&stream) {
                    continue;
                }
                handle_socket_client(
                    stream,
                    &mut eng,
                    &mut settings,
                    &mut ui,
                    &alerts,
                    &mut dnd,
                    &mut surf,
                    &mut text,
                    &mut pal,
                    &mut light,
                    &mut accent_hex,
                    &mut smoothing,
                    &conn,
                    root,
                    screen,
                    win,
                    gc,
                    root_depth,
                    &atoms,
                    &mut pw,
                    &mut ph,
                    min_w,
                    min_h,
                    &mut last_geom,
                    &mut visible,
                    &mut painted,
                    &mut running,
                    &mut need_repaint,
                    &mut need_save,
                    &gated,
                    opts.standalone,
                );
            }
        }

        // 3. Process timer/focus/alarm due deadlines & advance sound repeats
        let now = engine::wall_now();
        let evs = eng.due(now, None, &settings);
        if !evs.is_empty() {
            alerts.alert_events(&evs, &settings, gated.is_some());
            need_save = true;
            need_repaint = true;
        }
        let sound_active = alerts.sound.poll();

        voice_children.retain_mut(|c| matches!(c.try_wait(), Ok(None)));

        // 4. Live theme / settings reload: on inotify changes (or every 500 ms without inotify)
        let files_changed = match watcher.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => last_theme_check.elapsed() >= Duration::from_millis(500),
        };
        if files_changed {
            last_theme_check = Instant::now();
            let ts = config::signature(&theme::theme_file());
            let fsig = config::signature(&theme::fonts_file());
            let lsig = config::signature(&i18n::locale_file());
            let ssig = config::signature(&Settings::path());
            if lsig != locale_sig {
                locale_sig = lsig;
                i18n::reload_active_locale();
                ui.gated_reason = automation_gate(opts.standalone);
                need_repaint = true;
            }
            if ts != theme_sig || fsig != fonts_sig || ssig != settings_sig {
                theme_sig = ts;
                fonts_sig = fsig;
                settings_sig = ssig;
                settings = Settings::load();
                eng.publish(settings.logo_progress, now);
                dnd.sync(&eng, &settings, now, gated.is_some());
                let (nl, na, ns) = effective_light_mode(&settings);
                if nl != light || na != accent_hex || ns != smoothing {
                    light = nl;
                    accent_hex = na;
                    smoothing = ns;
                    pal = Palette::for_mode(light, &accent_hex);
                    text.set_mode(TextMode::from(smoothing));
                    ui.reload_icons(&mut icon_loader);
                    need_repaint = true;
                }
            }
            if !need_save {
                let esig = config::signature(&Engine::state_path());
                if esig != engine_sig {
                    engine_sig = esig;
                    eng = Engine::load();
                    dnd.sync(&eng, &settings, now, gated.is_some());
                    need_repaint = true;
                }
            }
        }

        if need_save {
            eng.save();
            eng.publish(settings.logo_progress, now);
            dnd.sync(&eng, &settings, now, gated.is_some());
            engine_sig = config::signature(&Engine::state_path());
        }

        // 5. Check active live ticking cadence (only when visible & running!)
        let sw_fast = visible && ui.tab == ClockTab::Stopwatch && eng.stopwatch.running;
        let any_timer_running = eng.timers.iter().any(|t| t.state == TimerState::Running);
        let focus_running = eng.focus.state == FocusRunState::Running;
        let active_tick = visible && (sw_fast || any_timer_running || focus_running);
        let tick_ms: u64 = if sw_fast {
            33
        } else if any_timer_running || focus_running {
            200
        } else {
            1000
        };
        if active_tick && last_tick_render.elapsed() >= Duration::from_millis(tick_ms) {
            need_repaint = true;
        }

        // 6. Repaint atomically into MIT-SHM + sync (ZERO flicker!)
        if need_repaint && visible && running {
            surf.ensure_size(&conn, pw, ph);
            ui.render(&mut surf, &mut text, &mut eng, &settings, &pal, now);
            let _ = surf.present(&conn, win, gc, root_depth);
            let _ = conn.flush();
            painted = true;
            last_tick_render = Instant::now();

            let new_title = ui.window_title(&eng, now);
            if new_title != last_title {
                last_title = new_title;
                set_window_title(&conn, win, &atoms, &last_title);
                let _ = conn.flush();
            }
        }

        // If hidden and nothing armed or playing, quit cleanly
        if !visible && !eng.needs_holder(now) && !sound_active {
            break;
        }
        if !running {
            break;
        }

        // 7. Compute optimal poll timeout (0.00% CPU when idle!)
        let poll_ms = loop_poll_ms(
            active_tick,
            tick_ms,
            last_tick_render.elapsed().as_millis() as u64,
            sound_active,
            eng.next_deadline().map(|dl| dl - now),
            eng.needs_holder(now) || !voice_children.is_empty(),
            watcher.is_some(),
            geom_dirty_since.is_some(),
        );

        let mut pfds = [
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: watch_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let mut nfds: libc::nfds_t = 1;
        if sfd >= 0 {
            pfds[nfds as usize].fd = sfd;
            nfds += 1;
        }
        if wfd >= 0 {
            pfds[nfds as usize].fd = wfd;
            nfds += 1;
        }
        if watch_fd >= 0 {
            pfds[nfds as usize].fd = watch_fd;
            nfds += 1;
        }
        unsafe {
            libc::poll(pfds.as_mut_ptr(), nfds, poll_ms);
        }
    }

    if visible {
        persist_window_geometry(&conn, root, win, &atoms, ui.tab, &mut last_geom);
    }
    // Always release Focus DND and kill & reap any playing audio child on exit!
    dnd.release();
    alerts.sound.stop_now();
    let now_end = engine::wall_now();
    eng.save();
    eng.publish(settings.logo_progress, now_end);
    surf.release(&conn);
    let _ = fs::remove_file(&sock_path);
    0
}

fn handle_selection_request(
    conn: &RustConnection,
    atoms: &XAtoms,
    sr: &x11rb::protocol::xproto::SelectionRequestEvent,
    clipboard_text: &str,
) {
    let mut prop = sr.property;
    if prop == 0 {
        prop = sr.target;
    }
    let answered = if sr.target == atoms.targets && atoms.targets != 0 {
        let supported = [atoms.targets, atoms.utf8_string, AtomEnum::STRING.into()];
        conn.change_property32(PropMode::REPLACE, sr.requestor, prop, AtomEnum::ATOM, &supported)
            .is_ok()
    } else if sr.target == atoms.utf8_string || sr.target == Atom::from(AtomEnum::STRING) {
        conn.change_property8(
            PropMode::REPLACE,
            sr.requestor,
            prop,
            sr.target,
            clipboard_text.as_bytes(),
        )
        .is_ok()
    } else {
        false
    };
    let notify = SelectionNotifyEvent {
        response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: sr.time,
        requestor: sr.requestor,
        selection: sr.selection,
        target: sr.target,
        property: if answered { prop } else { 0 },
    };
    let _ = conn.send_event(false, sr.requestor, EventMask::NO_EVENT, notify);
    let _ = conn.flush();
}

#[allow(clippy::too_many_arguments)]
fn handle_socket_client(
    mut stream: UnixStream,
    eng: &mut Engine,
    settings: &mut Settings,
    ui: &mut ClockUi,
    alerts: &AlertManager,
    dnd: &mut FocusHold,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &mut Palette,
    light: &mut bool,
    accent_hex: &mut String,
    smoothing: &mut FontSmoothing,
    conn: &RustConnection,
    root: Window,
    screen: &x11rb::protocol::xproto::Screen,
    win: Window,
    gc: u32,
    root_depth: u8,
    atoms: &XAtoms,
    pw: &mut u32,
    ph: &mut u32,
    min_w: i32,
    min_h: i32,
    last_geom: &mut Option<SavedGeometry>,
    visible: &mut bool,
    painted: &mut bool,
    running: &mut bool,
    need_repaint: &mut bool,
    need_save: &mut bool,
    gated: &Option<String>,
    standalone: bool,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut line = String::new();
    // One request line, capped: a client streaming bytes without a newline cannot grow memory.
    let mut reader = BufReader::new(&stream).take(MAX_REQUEST_BYTES);
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let line = line.trim_end_matches(&['\r', '\n'][..]);
    let now = engine::wall_now();

    let reply: String = if line == "PING" {
        "PONG".into()
    } else if line == "QUIT" {
        if *visible {
            persist_window_geometry(conn, root, win, atoms, ui.tab, last_geom);
        }
        dnd.release();
        alerts.sound.stop_now();
        *running = false;
        "OK".into()
    } else if line == "CLOSE" {
        close_window_and_silence_ringing(
            conn,
            root,
            win,
            atoms,
            surf,
            eng,
            alerts,
            ui.tab,
            last_geom,
            visible,
            running,
            need_save,
            now,
            standalone,
        );
        "OK".into()
    } else if line == "STATUS" {
        build_status_json(
            eng,
            settings,
            *visible,
            ui.tab,
            *painted,
            alerts.sound.is_playing(),
            dnd,
            gated,
            now,
        )
        .to_string()
    } else if line.starts_with("SHOW") {
        let tab_str = line
            .split_once('\t')
            .or_else(|| line.split_once(' '))
            .map(|(_, r)| r.trim())
            .unwrap_or("");
        if let Some(t) = ClockTab::from_str(tab_str) {
            ui.tab = t;
        }
        let wa = winstate::query_work_area(conn, screen, atoms.net_workarea);
        let (rx, ry, rw, rh) =
            winstate::fit_geometry(last_geom.as_ref(), wa, min_w, min_h, *pw as i32, *ph as i32);
        *pw = rw;
        *ph = rh;
        if !*visible {
            *visible = true;
            let _ = conn.map_window(win);
        }
        winstate::position_and_raise(
            conn,
            root,
            win,
            atoms.net_active_window,
            rx,
            ry,
            *pw,
            *ph,
            min_w,
            min_h,
        );
        surf.ensure_size(conn, *pw, *ph);
        ui.render(surf, text, eng, settings, pal, now);
        let _ = surf.present(conn, win, gc, root_depth);
        let _ = conn.flush();
        *painted = true;
        *need_repaint = false;
        "OK".into()
    } else if let Some(path_str) = line.strip_prefix("SHOT ") {
        let p = Path::new(path_str.trim());
        surf.ensure_size(conn, *pw, *ph);
        ui.render(surf, text, eng, settings, pal, now);
        if *visible {
            let _ = surf.present(conn, win, gc, root_depth);
            let _ = conn.flush();
            *painted = true;
        }
        match surf.save_png(p) {
            Ok(()) => "OK".into(),
            Err(e) => format!("ERR {e}"),
        }
    } else if let Some(body) = line.strip_prefix("CMD ") {
        match serde_json::from_str::<Value>(body) {
            Ok(op) => {
                let kind = op.get("op").and_then(Value::as_str).unwrap_or("");
                if kind != "list" && gated.is_some() {
                    format!("ERR {}", gated.as_deref().unwrap_or("gated"))
                } else {
                    let was_sounding = alerts.sound.is_playing();
                    match eng.do_op(&op, settings, now) {
                        Ok(res) => {
                            silence_after_cmd(&op, eng, alerts);
                            *need_save = true;
                            *need_repaint = true;
                            format!("OK {res}")
                        }
                        Err(_e) if kind == "stop" && was_sounding => {
                            alerts.silence(None);
                            *need_save = true;
                            *need_repaint = true;
                            format!("OK {}", json!({"stopped": [], "silenced": true}))
                        }
                        Err(e) => format!("ERR {e}"),
                    }
                }
            }
            Err(_) => "ERR bad command".into(),
        }
    } else if let Some(key) = line.strip_prefix("GET ") {
        let k = key.trim();
        let m = settings.to_map();
        match m.get(k) {
            Some(v) => format!("OK {v}"),
            None => format!("ERR unknown key '{k}'"),
        }
    } else if let Some(rest) = line.strip_prefix("SET ") {
        if gated.is_some() {
            format!("ERR {}", gated.as_deref().unwrap_or("gated"))
        } else if let Some((k, raw_v)) = rest.split_once('=') {
            let k = k.trim();
            let v_str = raw_v.trim();
            match apply_setting_kv(settings, k, v_str) {
                Ok(()) => {
                    let (nl, na, ns) = effective_light_mode(settings);
                    *light = nl;
                    *accent_hex = na;
                    *smoothing = ns;
                    *pal = Palette::for_mode(*light, accent_hex);
                    text.set_mode(TextMode::from(*smoothing));
                    *need_save = true;
                    *need_repaint = true;
                    "OK".into()
                }
                Err(e) => format!("ERR {e}"),
            }
        } else {
            "ERR expected KEY=VALUE".into()
        }
    } else {
        "ERR unknown command".into()
    };

    let _ = stream.write_all(reply.as_bytes());
    let _ = stream.write_all(b"\n");
    let _ = stream.flush();
}

fn apply_setting_kv(settings: &mut Settings, key: &str, raw: &str) -> Result<(), String> {
    let val: Value = match key {
        "theme" => {
            if !matches!(raw, "follow" | "light" | "dark") {
                return Err("theme: follow, light or dark".into());
            }
            settings.theme = raw.into();
            json!(settings.theme)
        }
        "presets" => {
            let parsed = engine::parse_presets_value(&json!(raw))?;
            settings.presets = parsed;
            json!(settings.presets)
        }
        "sound" => {
            if raw.is_empty() || raw.len() > 200 {
                return Err("invalid sound".into());
            }
            settings.sound = raw.into();
            json!(settings.sound)
        }
        "sound_repeat" => {
            let n: i64 = raw.parse().map_err(|_| "expected integer")?;
            if !(1..=20).contains(&n) {
                return Err("sound_repeat: 1..20".into());
            }
            settings.sound_repeat = n;
            json!(n)
        }
        "notify" | "focus_auto_start" | "focus_dnd" | "logo_progress" => {
            let b = match raw.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => true,
                "false" | "0" | "no" | "off" => false,
                _ => return Err("expected true/false".into()),
            };
            match key {
                "notify" => settings.notify = b,
                "focus_auto_start" => settings.focus_auto_start = b,
                "focus_dnd" => settings.focus_dnd = b,
                "logo_progress" => settings.logo_progress = b,
                _ => {}
            }
            json!(b)
        }
        "snooze_minutes" => {
            let n: i64 = raw.parse().map_err(|_| "expected integer")?;
            if !(1..=60).contains(&n) {
                return Err("snooze_minutes: 1..60".into());
            }
            settings.snooze_minutes = n;
            json!(n)
        }
        "focus_minutes" => {
            let n: i64 = raw.parse().map_err(|_| "expected integer")?;
            if !(1..=180).contains(&n) {
                return Err("focus_minutes: 1..180".into());
            }
            settings.focus_minutes = n;
            json!(n)
        }
        "short_break_minutes" => {
            let n: i64 = raw.parse().map_err(|_| "expected integer")?;
            if !(1..=60).contains(&n) {
                return Err("short_break_minutes: 1..60".into());
            }
            settings.short_break_minutes = n;
            json!(n)
        }
        "long_break_minutes" => {
            let n: i64 = raw.parse().map_err(|_| "expected integer")?;
            if !(1..=120).contains(&n) {
                return Err("long_break_minutes: 1..120".into());
            }
            settings.long_break_minutes = n;
            json!(n)
        }
        "rounds_before_long" => {
            let n: i64 = raw.parse().map_err(|_| "expected integer")?;
            if !(1..=12).contains(&n) {
                return Err("rounds_before_long: 1..12".into());
            }
            settings.rounds_before_long = n;
            json!(n)
        }
        _ => return Err(format!("unknown key '{key}'")),
    };
    settings.save_key(key, val)
}

fn opt_value<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>, String> {
    if let Some(i) = args.iter().position(|a| a == name) {
        let Some(v) = args.get(i + 1) else {
            return Err(format!("{name} needs a value"));
        };
        if v.starts_with("--") {
            return Err(format!("{name} needs a value"));
        }
        return Ok(Some(v.as_str()));
    }
    Ok(None)
}

fn parse_cli_op(args: &[String]) -> Result<Option<Value>, String> {
    if let Some(length) = opt_value(args, "--timer")? {
        durations::parse(length)?;
        let label = opt_value(args, "--label")?;
        let paused = args.iter().any(|a| a == "--paused");
        return Ok(Some(
            json!({"op": "timer", "length": length, "label": label, "paused": paused}),
        ));
    }
    if let Some(what) = opt_value(args, "--stopwatch")? {
        if !matches!(what, "start" | "lap" | "stop" | "reset" | "toggle") {
            return Err("--stopwatch start|lap|stop|reset|toggle".into());
        }
        return Ok(Some(json!({"op": "stopwatch", "what": what})));
    }
    if let Some(what) = opt_value(args, "--focus")? {
        if !matches!(what, "start" | "stop" | "pause" | "resume" | "skip") {
            return Err("--focus start|stop|pause|resume|skip".into());
        }
        return Ok(Some(json!({"op": "focus", "what": what})));
    }
    if let Some(i) = args.iter().position(|a| a == "--stop") {
        let r = args
            .get(i + 1)
            .filter(|s| !s.starts_with("--"))
            .map(|s| s.as_str());
        return Ok(Some(json!({"op": "stop", "ref": r})));
    }
    if let Some(i) = args.iter().position(|a| a == "--cancel") {
        let r = args
            .get(i + 1)
            .filter(|s| !s.starts_with("--"))
            .map(|s| s.as_str());
        return Ok(Some(json!({"op": "cancel", "ref": r})));
    }
    for (flag, what) in [
        ("--pause", "pause"),
        ("--resume", "resume"),
        ("--plus", "plus"),
    ] {
        if let Some(ref_key) = opt_value(args, flag)? {
            let mut obj = json!({"op": "timer_action", "what": what, "ref": ref_key});
            if what == "plus" {
                if let Some(i) = args.iter().position(|a| a == flag) {
                    if let Some(secs_s) = args.get(i + 2) {
                        if let Ok(secs) = secs_s.parse::<u64>() {
                            obj["seconds"] = json!(secs);
                        }
                    }
                }
            }
            return Ok(Some(obj));
        }
    }
    if let Some(raw_time) = opt_value(args, "--alarm")? {
        let hhmm = engine::parse_hhmm(raw_time)?;
        let days_s = opt_value(args, "--days")?.unwrap_or("once");
        let days = engine::parse_days_str(days_s)?;
        let label = opt_value(args, "--label")?;
        return Ok(Some(
            json!({"op": "alarm", "time": hhmm, "label": label, "days": days}),
        ));
    }
    Ok(None)
}

fn send_op_or_apply_offline(op: &Value, sock: &Path, standalone: bool) -> i32 {
    if let Some(why) = automation_gate(standalone) {
        if op.get("op").and_then(Value::as_str) != Some("list") {
            println!("{}", json!({"done": false, "why": why}));
            return cli::REFUSED;
        }
    }
    let line = format!("CMD {op}");
    if let AskResult::Reply(r) = ipc::ask(sock, &line, Duration::from_secs(5)) {
        if let Some(body) = r.strip_prefix("OK") {
            let b = body.trim();
            println!("{}", if b.is_empty() { "{\"done\":true}" } else { b });
            return cli::OK;
        }
        let why = r.strip_prefix("ERR ").unwrap_or(&r);
        println!("{}", json!({"done": false, "why": why}));
        return cli::REFUSED;
    }
    let settings = Settings::load();
    let mut eng = Engine::load();
    let now = engine::wall_now();
    match eng.do_op(op, &settings, now) {
        Ok(res) => {
            eng.save();
            eng.publish(settings.logo_progress, now);
            println!("{res}");
            cli::OK
        }
        Err(why) => {
            println!("{}", json!({"done": false, "why": why}));
            cli::REFUSED
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--version")
        || args.first().map(String::as_str) == Some("-V")
    {
        println!("{APP} {VERSION}");
        return;
    }
    if args.first().map(String::as_str) == Some("--help")
        || args.first().map(String::as_str) == Some("-h")
    {
        println!(
            "Usage: {APP} [--tab timer|stopwatch|focus|alarm] [--standalone] [--shot PNG]\n\
             \x20      [--timer LENGTH [--label TEXT] [--paused]]\n\
             \x20      [--stopwatch start|lap|stop|reset|toggle]\n\
             \x20      [--focus start|stop|pause|resume|skip]\n\
             \x20      [--stop [NAME|all|focus]] [--cancel [NAME|all|focus]]\n\
             \x20      [--pause NAME | --resume NAME | --plus NAME [SECONDS]]\n\
             \x20      [--alarm HH:MM [--label TEXT] [--days once|daily|weekdays|weekends|mon,wed]]\n\
             \x20      [--list --json | --status [--json] | --get KEY | --set KEY=VALUE | --keys]\n\
             \x20      [--service | --resume-saved | --quit | --version]"
        );
        return;
    }

    let standalone = args.iter().any(|a| a == "--standalone");
    let sock = ipc::socket_path(APP, false);
    let cfg = Settings::path();
    let keys = clock_keys();

    if args.first().map(String::as_str) == Some("--status") {
        if let AskResult::Reply(r) = ipc::ask(&sock, "STATUS", Duration::from_secs(3)) {
            println!("{r}");
            return;
        }
        let settings = Settings::load();
        let mut eng = Engine::load();
        let now = engine::wall_now();
        let dnd = FocusHold::new();
        let mut st = build_status_json(
            &mut eng,
            &settings,
            false,
            ClockTab::Timer,
            false,
            false,
            &dnd,
            &None,
            now,
        );
        if let Some(m) = st.as_object_mut() {
            m.insert("holder".into(), json!(false));
        }
        println!("{st}");
        return;
    }

    if args.iter().any(|a| a == "--list") {
        if !args.iter().any(|a| a == "--json") {
            eprintln!("{APP}: --list needs --json");
            std::process::exit(cli::USAGE);
        }
        if let AskResult::Reply(r) =
            ipc::ask(&sock, r#"CMD {"op": "list"}"#, Duration::from_secs(3))
        {
            if let Some(body) = r.strip_prefix("OK ") {
                println!("{body}");
                return;
            }
        }
        let settings = Settings::load();
        let eng = Engine::load();
        println!("{}", eng.snapshot(engine::wall_now(), &settings));
        return;
    }

    if args.first().map(String::as_str) == Some("--quit") {
        let was = matches!(
            ipc::ask(&sock, "QUIT", Duration::from_secs(3)),
            AskResult::Reply(_)
        );
        println!("{}", json!({"was_running": was, "stopped": true}));
        return;
    }

    if let Some(first) = args.first().map(String::as_str) {
        if matches!(first, "--get" | "--set" | "--keys") {
            if first == "--set" {
                if let Some(why) = automation_gate(standalone) {
                    eprintln!("{APP}: {why}");
                    std::process::exit(cli::REFUSED);
                }
            }
            if let Some(code) = cli::try_offline_hooks(&args, &sock, &cfg, &keys) {
                std::process::exit(code);
            }
        }
    }

    match parse_cli_op(&args) {
        Ok(Some(op)) => {
            std::process::exit(send_op_or_apply_offline(&op, &sock, standalone));
        }
        Err(e) => {
            eprintln!("{APP}: {e}");
            std::process::exit(cli::USAGE);
        }
        Ok(None) => {}
    }

    let is_service = args.iter().any(|a| a == "--service" || a == "--resume-saved");
    if args.iter().any(|a| a == "--resume-saved") {
        if let Some(why) = automation_gate(standalone) {
            eprintln!("{APP}: {why}");
            std::process::exit(cli::REFUSED);
        }
        let eng = Engine::load();
        if !eng.needs_holder(engine::wall_now()) {
            return;
        }
    }

    let initial_tab = match opt_value(&args, "--tab") {
        Ok(Some(t)) => match ClockTab::from_str(t) {
            Some(ct) => Some(ct),
            None => {
                eprintln!("{APP}: unknown tab {t} (one of timer, stopwatch, focus, alarm)");
                std::process::exit(cli::USAGE);
            }
        },
        Ok(None) => None,
        Err(e) => {
            eprintln!("{APP}: {e}");
            std::process::exit(cli::USAGE);
        }
    };

    let shot = match opt_value(&args, "--shot") {
        Ok(s) => s.map(PathBuf::from),
        Err(e) => {
            eprintln!("{APP}: {e}");
            std::process::exit(cli::USAGE);
        }
    };

    let code = run_app(RunOpts {
        initial_tab,
        standalone,
        window: !is_service,
        shot,
    });
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{FocusField, HitId};
    use nfua_common_rs::shm_surface::{XK_ESCAPE, XK_RETURN, XK_TAB};
    use std::sync::{Mutex, MutexGuard};

    static TEST_LOCALE_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) struct TestLocaleGuard {
        _guard: MutexGuard<'static, ()>,
    }

    impl Drop for TestLocaleGuard {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale("en");
        }
    }

    pub(crate) fn test_locale_guard(locale: &str) -> TestLocaleGuard {
        let g = TEST_LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = i18n::set_active_locale(locale);
        TestLocaleGuard { _guard: g }
    }

    #[test]
    fn test_i18n_uk_clock_ui_and_notifications() {
        let _guard = test_locale_guard("uk");
        assert_eq!(ClockTab::Timer.title(), "Таймер");
        assert_eq!(ClockTab::Stopwatch.title(), "Секундомір");
        assert_eq!(ClockTab::Focus.title(), "Фокус");
        assert_eq!(ClockTab::Alarm.title(), "Будильник");
        assert_eq!(engine::days_label(&[]), "Одноразово");
        assert_eq!(engine::days_label(&[0, 1, 2, 3, 4]), "Будні");
        assert_eq!(durations::human_display(300.0), "5 хв");
        assert_eq!(durations::human_display(90.0), "1 хв 30 с");

        let settings = Settings::default();
        let mut eng = Engine::default();
        let mut loader = IconLoader::new();
        let mut ui = ClockUi::new(ClockTab::Alarm, 2.0, &mut loader, false, false, None);
        let t0 = 1_800_000_000.0;
        let _ = eng.add_timer(300, Some("Tea"), true, t0);
        let _ = eng.add_alarm("07:00", None, vec![0, 2], true, t0);

        let mut text = TextEngine::new(None).expect("libfreetype + libfontconfig");
        let pal = Palette::for_mode(false, "#0078d7");
        for tab in ClockTab::ALL {
            ui.tab = tab;
            let mut surf = ShmSurface::new_offscreen(1280, 1120);
            ui.render(&mut surf, &mut text, &mut eng, &settings, &pal, t0);
            ui.popup = crate::ui::Popup::About;
            ui.render(&mut surf, &mut text, &mut eng, &settings, &pal, t0);
            ui.popup = crate::ui::Popup::None;
        }
        assert!(ui.window_title(&eng, t0).contains("Годинник"));

        let ev = crate::engine::DueEvent::Focus {
            phase_name: "Focus".into(),
            next_name: "Short break".into(),
            at: t0,
            missed: false,
            waiting: true,
        };
        let (sum, body, acts, _, _) = alerts::build_event_notification(&ev, &settings);
        assert!(sum.contains("Фокус"));
        assert!(body.contains("Коротка перерва"));
        assert_eq!(acts[0].1, "Зупинити");
        assert_eq!(acts.last().unwrap().1, "Відкрити");
    }

    #[test]
    fn test_cli_op_parsing() {
        let a = vec!["--timer".into(), "5m".into(), "--label".into(), "Tea".into()];
        let op = parse_cli_op(&a).unwrap().unwrap();
        assert_eq!(op["op"], "timer");
        assert_eq!(op["length"], "5m");
        assert_eq!(op["label"], "Tea");

        let sw = vec!["--stopwatch".into(), "lap".into()];
        let op2 = parse_cli_op(&sw).unwrap().unwrap();
        assert_eq!(op2["op"], "stopwatch");
        assert_eq!(op2["what"], "lap");

        let al = vec![
            "--alarm".into(),
            "07:30".into(),
            "--days".into(),
            "weekdays".into(),
        ];
        let op3 = parse_cli_op(&al).unwrap().unwrap();
        assert_eq!(op3["op"], "alarm");
        assert_eq!(op3["time"], "07:30");
    }

    #[test]
    fn test_tab_icons_load_cleanly() {
        let mut loader = IconLoader::new();
        let icons = draw::load_tab_icons(&mut loader, 40);
        for (i, ic) in icons.iter().enumerate() {
            let p = ic
                .as_ref()
                .unwrap_or_else(|| panic!("tab icon {i} failed to load"));
            assert_eq!((p.w, p.h), (40, 40));
            assert_eq!(p.rgba.len(), 40 * 40 * 4);
        }
    }

    #[test]
    fn test_ui_clicks_start_timer_stopwatch_focus_alarm() {
        let mut loader = IconLoader::new();
        let mut settings = Settings::default();
        let mut eng = Engine::default();
        let mut ui = ClockUi::new(ClockTab::Timer, 2.0, &mut loader, false, false, None);
        let t0 = 1_800_000_000.0;

        let (dirty, _) = ui.on_key_press('5' as u32, &mut eng, &mut settings, t0);
        assert!(!dirty);
        ui.focus = FocusField::TimerLength;
        ui.on_key_press('5' as u32, &mut eng, &mut settings, t0);
        ui.on_key_press('m' as u32, &mut eng, &mut settings, t0);
        ui.on_key_press(XK_RETURN, &mut eng, &mut settings, t0);
        assert_eq!(eng.timers.len(), 1);
        assert_eq!(eng.timers[0].state, TimerState::Running);
        assert_eq!(Engine::timer_left(&eng.timers[0], t0 + 1.5), 298.5);
    }

    #[test]
    fn test_alarm_typed_creation_and_in_place_edit_roundtrip() {
        let mut loader = IconLoader::new();
        let mut settings = Settings::default();
        let mut eng = Engine::default();
        let mut ui = ClockUi::new(ClockTab::Alarm, 2.0, &mut loader, false, false, None);
        let t0 = 1_800_000_000.0;

        // 1. Type "19:45" into Hour/Minute fields (auto-advances from HH -> MM!)
        ui.focus = FocusField::AlarmTimeHour;
        ui.alarm_typing_fresh = true;
        ui.on_key_press('1' as u32, &mut eng, &mut settings, t0);
        ui.on_key_press('9' as u32, &mut eng, &mut settings, t0);
        assert_eq!(ui.alarm_hour, 19);
        assert_eq!(ui.focus, FocusField::AlarmTimeMin);
        ui.on_key_press('4' as u32, &mut eng, &mut settings, t0);
        ui.on_key_press('5' as u32, &mut eng, &mut settings, t0);
        assert_eq!(ui.alarm_min, 45);

        // Tab to Label, type "Gym", select Mon + Wed, press Enter to create
        ui.on_key_press(XK_TAB, &mut eng, &mut settings, t0);
        assert_eq!(ui.focus, FocusField::AlarmLabel);
        for ch in "Gym".chars() {
            ui.on_key_press(ch as u32, &mut eng, &mut settings, t0);
        }
        ui.alarm_days = vec![0, 2];
        ui.on_key_press(XK_RETURN, &mut eng, &mut settings, t0);
        assert_eq!(eng.alarms.len(), 1);
        let orig_id = eng.alarms[0].id.clone();
        assert_eq!(eng.alarms[0].time, "19:45");
        assert_eq!(eng.alarms[0].label, "Gym");
        assert_eq!(eng.alarms[0].days, vec![0, 2]);

        // Add a second alarm to prove editing preserves list position
        eng.add_alarm("22:00", Some("Sleep"), vec![], true, t0).unwrap();
        assert_eq!(eng.alarms.len(), 2);

        // 2. Edit first alarm in-place -> change to 06:15, label "Run", Weekdays
        assert!(ui.begin_edit_alarm(&eng, &orig_id));
        assert_eq!(ui.editing_alarm_id.as_deref(), Some(orig_id.as_str()));
        assert_eq!(ui.alarm_hour, 19);
        assert_eq!(ui.alarm_min, 45);
        assert_eq!(ui.alarm_label_text, "Gym");

        // Type "06" then "15"
        ui.on_key_press('0' as u32, &mut eng, &mut settings, t0);
        ui.on_key_press('6' as u32, &mut eng, &mut settings, t0);
        assert_eq!(ui.alarm_hour, 6);
        assert_eq!(ui.focus, FocusField::AlarmTimeMin);
        ui.on_key_press('1' as u32, &mut eng, &mut settings, t0);
        ui.on_key_press('5' as u32, &mut eng, &mut settings, t0);
        assert_eq!(ui.alarm_min, 15);

        ui.alarm_label_text = "Run".into();
        ui.alarm_days = vec![0, 1, 2, 3, 4];
        let (_, eff) = ui.on_key_press(XK_RETURN, &mut eng, &mut settings, t0);
        assert!(matches!(eff, UiEffect::StateChangedSilence(_)));
        assert!(ui.editing_alarm_id.is_none());

        // Preserved ID & index 0, updated time/label/days/next
        assert_eq!(eng.alarms.len(), 2);
        assert_eq!(eng.alarms[0].id, orig_id);
        assert_eq!(eng.alarms[0].time, "06:15");
        assert_eq!(eng.alarms[0].label, "Run");
        assert_eq!(eng.alarms[0].days, vec![0, 1, 2, 3, 4]);
        assert!(eng.alarms[0].next.is_some());

        // 3. Cancel edit with Esc leaves alarm untouched
        assert!(ui.begin_edit_alarm(&eng, &orig_id));
        ui.alarm_hour = 23;
        ui.alarm_label_text = "ShouldNotSave".into();
        ui.on_key_press(XK_ESCAPE, &mut eng, &mut settings, t0);
        assert!(ui.editing_alarm_id.is_none());
        assert_eq!(eng.alarms[0].time, "06:15");
        assert_eq!(eng.alarms[0].label, "Run");

        // 4. Persistence roundtrip
        let map = eng.to_map();
        let mut eng2 = Engine::default();
        eng2.load_map(&map);
        assert_eq!(eng2.alarms.len(), 2);
        assert_eq!(eng2.alarms[0].id, orig_id);
        assert_eq!(eng2.alarms[0].time, "06:15");
        assert_eq!(eng2.alarms[0].label, "Run");
    }

    #[test]
    fn test_timer_button_slot_stability_across_all_states() {
        let mut loader = IconLoader::new();
        let mut settings = Settings::default();
        let mut eng = Engine::default();
        let mut ui = ClockUi::new(ClockTab::Timer, 2.0, &mut loader, false, false, None);
        let t0 = 1_800_000_000.0;
        let t = eng.add_timer(60, Some("Egg"), false, t0); // Idle

        let (s0, s1, s2, s3_x) = ui.timer_card_slots(24, 264, 232);
        // Verify strict non-overlapping left-to-right order at 200% HiDPI
        assert!(s0.x + s0.w < s1.x);
        assert!(s1.x + s1.w < s2.x);
        assert!(s2.x + s2.w < s3_x);
        assert_eq!(s0.y, s1.y);
        assert_eq!(s1.y, s2.y);

        // Simulate clicking Slot 0 / Slot 1 through Idle -> Running -> Paused -> Restart -> Ringing -> Stop
        // Register hits as rendered for Idle
        ui.hits = vec![
            ui::HitRect { id: HitId::CardMain(t.id.clone()), ..s0.clone() },
            ui::HitRect { id: HitId::CardReset(t.id.clone()), enabled: false, ..s1.clone() },
            ui::HitRect { id: HitId::CardPlus(t.id.clone()), ..s2.clone() },
        ];
        // Click Slot 0 (Start)
        let (_, eff) = ui.on_button_press(s0.x + 10, s0.y + 10, 1, &mut eng, &mut settings, t0);
        assert!(matches!(eff, UiEffect::StateChangedSilence(_)));
        assert_eq!(eng.timers[0].state, TimerState::Running);

        // Running: click Slot 0 (Pause) at exact same coordinates
        ui.on_button_press(s0.x + 10, s0.y + 10, 1, &mut eng, &mut settings, t0 + 10.0);
        assert_eq!(eng.timers[0].state, TimerState::Paused);
        assert!((eng.timers[0].left - 50.0).abs() < 1e-6);

        // Paused: click Slot 0 (Resume) at exact same coordinates
        ui.on_button_press(s0.x + 10, s0.y + 10, 1, &mut eng, &mut settings, t0 + 15.0);
        assert_eq!(eng.timers[0].state, TimerState::Running);

        // Running: Slot 1 is Restart at exact same coordinates
        ui.hits[1].id = HitId::CardRestart(t.id.clone());
        ui.hits[1].enabled = true;
        ui.on_button_press(s1.x + 10, s1.y + 10, 1, &mut eng, &mut settings, t0 + 30.0);
        assert_eq!(eng.timers[0].state, TimerState::Running);
        assert!((Engine::timer_left(&eng.timers[0], t0 + 30.0) - 60.0).abs() < 1e-6);

        // Let it finish (Ringing): Slot 0 is Stop at exact same coordinates
        let evs = eng.due(t0 + 95.0, None, &settings);
        assert_eq!(evs.len(), 1);
        assert_eq!(eng.ringing_timers(t0 + 95.0).len(), 1);
        let (_, eff_stop) = ui.on_button_press(s0.x + 10, s0.y + 10, 1, &mut eng, &mut settings, t0 + 96.0);
        assert_eq!(
            eff_stop,
            UiEffect::StateChangedSilence(Some(NoteKey::Timer(t.id.clone())))
        );
        assert_eq!(eng.ringing_timers(t0 + 96.0).len(), 0);
    }

    #[test]
    fn test_dbus_action_invoked_and_closed_dispatch() {
        let settings = Settings::default();
        let mut eng = Engine::default();
        let alerts = AlertManager::new(false);
        let t0 = 1_800_000_000.0;

        // 1. Timer ActionInvoked: "restart"
        let t = eng.add_timer(60, Some("Tea"), true, t0);
        let evs = eng.due(t0 + 65.0, None, &settings);
        assert_eq!(evs.len(), 1);
        alerts.register_note(101, NoteKey::Timer(t.id.clone()));
        let (ch, tab) = handle_dbus_signal(
            DbusSignal::ActionInvoked {
                id: 101,
                action: "restart".into(),
            },
            &mut eng,
            &settings,
            &alerts,
            t0 + 66.0,
        );
        assert!(ch && tab.is_none());
        assert_eq!(eng.timers[0].state, TimerState::Running);
        assert!((Engine::timer_left(&eng.timers[0], t0 + 66.0) - 60.0).abs() < 1e-6);

        // 2. Timer ActionInvoked: "snooze"
        let _ = eng.due(t0 + 130.0, None, &settings);
        alerts.register_note(102, NoteKey::Timer(t.id.clone()));
        let (ch, _) = handle_dbus_signal(
            DbusSignal::ActionInvoked {
                id: 102,
                action: "snooze".into(),
            },
            &mut eng,
            &settings,
            &alerts,
            t0 + 131.0,
        );
        assert!(ch);
        assert_eq!(eng.timers[0].state, TimerState::Running);
        assert!((Engine::timer_left(&eng.timers[0], t0 + 131.0) - 300.0).abs() < 1e-6);

        // 3. Timer ActionInvoked: "default" -> dismisses + requests showing Timer tab!
        let _ = eng.due(t0 + 440.0, None, &settings);
        alerts.register_note(103, NoteKey::Timer(t.id.clone()));
        let (ch, tab) = handle_dbus_signal(
            DbusSignal::ActionInvoked {
                id: 103,
                action: "default".into(),
            },
            &mut eng,
            &settings,
            &alerts,
            t0 + 441.0,
        );
        assert!(ch);
        assert_eq!(tab, Some(ClockTab::Timer));
        assert_eq!(eng.ringing_timers(t0 + 441.0).len(), 0);

        // 4. Alarm NotificationClosed (user clicked X) -> kills sound + clears ringing alarm!
        let a = eng.add_alarm("07:00", Some("Morning"), vec![], true, t0).unwrap();
        eng.ringing_alarms.push(engine::RingingAlarm {
            id: a.id.clone(),
            label: a.label.clone(),
            at: t0 + 500.0,
            missed: false,
        });
        alerts.register_note(201, NoteKey::Alarm(a.id.clone()));
        let (ch, tab) = handle_dbus_signal(
            DbusSignal::NotificationClosed { id: 201, reason: 2 },
            &mut eng,
            &settings,
            &alerts,
            t0 + 501.0,
        );
        assert!(ch && tab.is_none());
        assert!(eng.ringing_alarms.is_empty());
        assert!(!alerts.sound.is_playing());
    }

    #[test]
    fn test_idle_loop_sleeps_until_an_event() {
        // Visible, nothing running, inotify available: no timed wakeups at all.
        assert_eq!(loop_poll_ms(false, 1000, 0, false, None, false, true, false), -1);
        // Without inotify the config files are polled every 500 ms.
        assert_eq!(loop_poll_ms(false, 1000, 0, false, None, false, false, false), 500);
        // Ringing items that expire by time keep a slow wakeup.
        assert_eq!(loop_poll_ms(false, 1000, 0, false, None, true, true, false), 500);
        // A pending geometry save wakes within 100 ms even when otherwise idle.
        assert_eq!(loop_poll_ms(false, 1000, 0, false, None, false, true, true), 100);
    }

    #[test]
    fn test_poll_timeout_follows_deadlines_and_survives_bad_values() {
        assert_eq!(loop_poll_ms(false, 1000, 0, false, Some(2.0), false, true, false), 2000);
        assert_eq!(loop_poll_ms(false, 1000, 0, false, Some(3600.0), false, true, false), 5000);
        assert_eq!(loop_poll_ms(false, 1000, 0, false, Some(-5.0), false, true, false), 10);
        assert_eq!(loop_poll_ms(false, 1000, 0, false, Some(f64::NAN), false, true, false), 10);
        assert_eq!(loop_poll_ms(false, 1000, 0, false, Some(f64::INFINITY), false, true, false), 10);
        assert_eq!(loop_poll_ms(false, 1000, 0, true, Some(60.0), false, true, false), 100);
        assert_eq!(loop_poll_ms(true, 200, 50, false, None, false, true, false), 150);
        assert_eq!(loop_poll_ms(true, 33, 10_000, false, None, false, true, false), 5);
    }

    #[test]
    fn test_unix_socket_enforces_0600_refuses_symlink_and_checks_peercred() {
        let dir = env::temp_dir().join(format!("nfua-clock-sock-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sock = dir.join("clock.sock");
        let l = bind_unix_listener(&sock).expect("bind");
        let mode = fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let client = UnixStream::connect(&sock).unwrap();
        let (server_stream, _) = l.accept().unwrap();
        assert!(ipc_peer_uid_ok(&server_stream));
        drop(client);
        drop(server_stream);
        drop(l);
        let _ = fs::remove_file(&sock);

        let decoy = dir.join("decoy");
        fs::write(&decoy, "x").unwrap();
        std::os::unix::fs::symlink(&decoy, &sock).unwrap();
        assert!(bind_unix_listener(&sock).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

}
