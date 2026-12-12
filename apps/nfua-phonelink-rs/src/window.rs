//! Native X11 zero-flicker MIT-SHM Main Window & Reply Box for NFUA Phone Link.
//!
//! Uses all shared `nfua-common-rs` toolkit modules:
//! - `window_geom` (drift-free outer geometry persistence + zero-flash placement)
//! - `xcursor` (HiDPI desktop-themed Xcursors)
//! - `wheel` (45ms burst coalescer)
//! - `clipboard` (native X11 CLIPBOARD & PRIMARY)
//! - `xdnd` (full XDND v5 drag-and-drop file sending)
//! - `dialogs` (native HiDPI Unpair confirmation & F1 About with strict 90° NFUA 3×3 logo)
//! - `context_menu` (zero-flicker right-click menus with uncomposited expose repaints)

use std::env;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT,
    XK_RETURN, XK_RIGHT, XK_TAB, XK_UP,
};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xdnd::{XdndEvent, XdndTarget};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::client::DaemonClient;
use crate::keytext::TextKeymap;
use crate::model::{
    self, StatusSnapshot, APP, COMMAND, DISPLAY_NAME, MAX_NAME_CHARS, MAX_REPLY_CHARS, VERSION,
};
use crate::palette::Palette;
use crate::ui::{
    self, FocusField, HitMap, MainUiState, Page, ReplyUiState, ScrollTarget, TextFieldState,
    WidgetId,
};

static UI_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_ui_sig(_: libc::c_int) {
    UI_STOP.store(true, Ordering::SeqCst);
}

fn install_ui_signals() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_ui_sig as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

/// Caret blink half-period.
const CARET_BLINK: Duration = Duration::from_millis(530);
/// Daemon status poll while it runs, and the slower retry while it is offline (the offline
/// path also tries D-Bus, which opens a fresh session connection on every attempt).
const STATUS_POLL: Duration = Duration::from_millis(350);
const STATUS_POLL_OFFLINE: Duration = Duration::from_millis(1500);
/// Theme / font smoothing re-check.
const THEME_CHECK: Duration = Duration::from_millis(800);
/// Longest single `poll()` sleep; every real wakeup source is an fd or one of the timers above.
const MAX_IDLE_WAIT: Duration = Duration::from_millis(1000);

/// `poll()` timeout until the nearest timer is due, instead of a fixed short tick.
/// `None` entries are timers that are not armed. Right after a paint the loop must not
/// sleep: replies read while painting can leave X events queued inside the connection,
/// where `poll()` on the socket fd cannot see them.
fn idle_wait_ms(just_painted: bool, due_in: &[Option<Duration>]) -> libc::c_int {
    if just_painted {
        return 0;
    }
    let wait = due_in
        .iter()
        .flatten()
        .copied()
        .fold(MAX_IDLE_WAIT, Duration::min);
    // Round up so we wake when the timer is due, not 1 ms early followed by a 0 ms spin.
    let ms = wait.as_micros().div_ceil(1000);
    ms.min(MAX_IDLE_WAIT.as_millis()) as libc::c_int
}

pub struct MainLaunchOpts {
    pub standalone: bool,
    pub initial_page: Option<Page>,
    pub initial_device: Option<String>,
    pub shot_path: Option<PathBuf>,
    pub start_on_open: bool,
}

pub struct ReplyLaunchOpts {
    pub device: String,
    pub reply_id: String,
    pub app: String,
    pub title: String,
    pub text: String,
    pub initial_draft: String,
    pub shot_path: Option<PathBuf>,
}

/// Set `_NET_WM_ICON` with a crisp 32x32 strict 90-degree NFUA 3x3 emblem.
fn set_net_wm_icon(conn: &RustConnection, win: Window) {
    let Ok(atom) = conn
        .intern_atom(false, b"_NET_WM_ICON")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .ok_or(())
    else {
        return;
    };
    let sz: u32 = 32;
    let mut data: Vec<u32> = Vec::with_capacity(2 + (sz * sz) as usize);
    data.push(sz);
    data.push(sz);
    let unit = 2i32;
    let sq = unit * 4;
    let gap = unit;
    let total = sq * 3 + gap * 2;
    let off = (sz as i32 - total) / 2;
    for y in 0..sz as i32 {
        for x in 0..sz as i32 {
            let mut argb = 0u32;
            let lx = x - off;
            let ly = y - off;
            if lx >= 0 && ly >= 0 && lx < total && ly < total {
                let col = lx / (sq + gap);
                let row = ly / (sq + gap);
                let cx = lx % (sq + gap);
                let cy = ly % (sq + gap);
                if col < 3 && row < 3 && cx < sq && cy < sq {
                    argb = if row == 1 && col == 1 {
                        0xff_ff_d7_00
                    } else {
                        0xff_38_bd_f8
                    };
                }
            }
            data.push(argb);
        }
    }
    let _ = conn.change_property32(PropMode::REPLACE, win, atom, AtomEnum::CARDINAL, &data);
}

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;

fn show_about(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    repaint_parent: &mut dyn FnMut(),
) {
    let info = AboutInfo {
        app_name: i18n::tr(DISPLAY_NAME),
        version: VERSION,
        summary: i18n::tr("Native NFUA OS companion for paired phones: notifications, file transfers, shared clipboard, and Find My Phone."),
        bullets: &[
            i18n::tr("200% HiDPI crisp Arial rendering & zero-flicker MIT-SHM"),
            i18n::tr("Native zbus D-Bus & local LAN pairing with verification key"),
            i18n::tr("XDND v5 drag-and-drop file sending & shared clipboard"),
            i18n::tr("Strict automation safety gate & read-only inspection mode"),
        ],
        shortcuts: &[
            ("F1", i18n::tr("About Phone Link")),
            ("F5 / Alt+L", i18n::tr("Look for phones")),
            ("Alt+H", i18n::tr("How to connect")),
            ("Alt+S", i18n::tr("Settings")),
            (i18n::tr("Up / Down"), i18n::tr("Select device")),
            ("Ctrl+C / V / X / A", i18n::tr("Edit text fields")),
        ],
        footer: "NFUA OS",
    };
    dialogs::show_about_dialog(conn, screen_num, parent, text, scale, light, &info, repaint_parent);
}

fn open_file_picker(folder_mode: bool) -> Vec<String> {
    let title_arg = if folder_mode {
        format!("--title={}", i18n::tr("Received files go to:"))
    } else {
        format!("--title={}", i18n::tr("Send files..."))
    };
    let args: Vec<&str> = if folder_mode {
        vec!["--file-selection", "--directory", &title_arg]
    } else {
        vec!["--file-selection", "--multiple", "--separator=\n", &title_arg]
    };
    if let Ok(out) = Command::new("zenity").args(&args).output() {
        if out.status.success() {
            let txt = String::from_utf8_lossy(&out.stdout);
            return txt
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
        }
    }
    Vec::new()
}

fn launch_firewall_helper() -> Result<(), String> {
    for bin in ["nfua-firewall", "nfua-firewall-rs"] {
        let mut cmd = Command::new(bin);
        cmd.args([
                "--page",
                "apps",
                "--allow-port",
                "any/1714-1764",
                "--name",
                DISPLAY_NAME,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // `spawn_reaped` waits for the child on a helper thread: a bare `spawn()` left a
        // zombie behind for as long as this window stayed open.
        if nfua_common_rs::paths::spawn_reaped(&mut cmd).is_ok() {
            return Ok(());
        }
    }
    Err(i18n::tr("The firewall program was not found.").into())
}

/// Command line + environment for the quick-reply window. The message itself (app, sender,
/// text) travels in the child's environment, never on its command line: any local user can
/// read every process's command line (`ps`, `/proc/PID/cmdline`), while the environment is
/// readable only by the owner.
pub fn reply_launch_parts(
    note: &crate::model::NotificationItem,
    reply_id: &str,
) -> (Vec<String>, Vec<(&'static str, String)>) {
    let args = vec![
        "--reply".to_string(),
        note.device_id.clone(),
        "--reply-id".to_string(),
        reply_id.to_string(),
    ];
    let envs = vec![
        (crate::model::REPLY_ENV_APP, note.app.clone()),
        (crate::model::REPLY_ENV_TITLE, note.title.clone()),
        (crate::model::REPLY_ENV_TEXT, note.text.clone()),
    ];
    (args, envs)
}

pub fn run_main_window(opts: MainLaunchOpts) -> i32 {
    shm_surface::configure_glibc_allocator();
    i18n::reload_active_locale();
    install_ui_signals();
    UI_STOP.store(false, Ordering::SeqCst);

    let ui_sock = model::ui_socket_path();
    let mut _lock: Option<InstanceLock> = None;
    let mut ui_server: Option<LineServer> = None;

    if !opts.standalone {
        match InstanceLock::acquire_at(&ui_sock.with_extension("lock"), Duration::ZERO) {
            Ok(Some(l)) => {
                _lock = Some(l);
                if let Ok(Some(srv)) = LineServer::bind(&ui_sock) {
                    ui_server = Some(srv);
                }
            }
            Ok(None) => {
                let pg = opts.initial_page.map(Page::as_str).unwrap_or("");
                let dv = opts.initial_device.as_deref().unwrap_or("");
                let msg = format!("SHOW\t{pg}\t{dv}");
                if let ipc::AskResult::Reply(_) = ipc::ask(&ui_sock, &msg, Duration::from_secs(4)) {
                    return 0;
                }
                return 1;
            }
            Err(_) => {}
        }
    }

    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("{COMMAND}: cannot connect to X11 display");
        return 1;
    };
    let screen = &conn.setup().roots[screen_num];
    let depth = screen.root_depth;
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);

    let Some(mut text_engine) = TextEngine::new(None) else {
        eprintln!("{COMMAND}: failed to initialize FreeType text engine");
        return 1;
    };
    let mut icon_loader = IconLoader::new();
    let mut pal = Palette::load_now();

    let geom_store = WindowGeomStore::for_app(APP).ok();
    let def_w = ui::px(900.0, scale) as u32;
    let def_h = ui::px(600.0, scale) as u32;
    let min_w = ui::px(680.0, scale) as u32;
    let min_h = ui::px(440.0, scale) as u32;
    let default_x = ((screen.width_in_pixels as i32 - def_w as i32) / 2).max(0);
    let default_y = ((screen.height_in_pixels as i32 - def_h as i32) / 2).max(0);

    let saved = geom_store
        .as_ref()
        .and_then(|s| s.load("main", scale))
        .unwrap_or_else(|| SavedGeom::new(default_x, default_y, def_w, def_h, false, scale));
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
        &conn,
        screen_num,
        saved.x,
        saved.y,
        saved.w,
        saved.h,
        min_w,
        min_h,
    );

    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::FOCUS_CHANGE;

    let Ok(win) = window_geom::create_zero_flicker_window(
        &conn, screen_num, wx, wy, ww, wh, min_w, min_h, None, ev_mask,
    ) else {
        eprintln!("{COMMAND}: failed to create X11 window");
        return 1;
    };

    window_geom::set_window_title(&conn, win.window, i18n::tr(DISPLAY_NAME));
    window_geom::set_wm_class(&conn, win.window, COMMAND, COMMAND);
    set_net_wm_icon(&conn, win.window);

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = ClipboardManager::new(&conn).ok();
    let mut xdnd = XdndTarget::new(&conn).ok();
    if let Some(ref xd) = xdnd {
        let _ = xd.advertise(&conn, win.window);
    }
    let mut phys_keys = PhysicalKeys::from_connection(&conn);
    let mut text_keys = TextKeymap::from_connection(&conn);
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);

    // Connect to daemon & fetch initial state
    let client = DaemonClient::new();
    let mut status = client.fetch_status().unwrap_or_else(|| StatusSnapshot {
        running: false,
        ..Default::default()
    });
    if !status.running
        && opts.start_on_open
        && model::safety_gate().is_none()
        && env::var("NFUA_PHONELINK_NO_AUTOSTART").as_deref() != Ok("1")
        && client.start_local_daemon().is_ok()
    {
        let dl = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dl {
            if let Some(st) = client.fetch_status() {
                status = st;
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    let mut selected_device: Option<String> = opts.initial_device.clone();
    let mut page = if !status.running {
        Page::Offline
    } else if selected_device.is_some() {
        Page::Device
    } else {
        opts.initial_page.unwrap_or(Page::Help)
    };
    if page == Page::Device {
        if let Some(ref sid) = selected_device {
            if status.device(sid).is_none() {
                selected_device = None;
                page = Page::Help;
            }
        }
    }

    let mut hover: Option<WidgetId> = None;
    let mut pressed: Option<WidgetId> = None;
    let mut focus = FocusField::None;
    let mut addr_field = TextFieldState::new(45);
    let mut name_field = TextFieldState::new(MAX_NAME_CHARS);
    name_field.set_text(status.pc_name.clone());
    let mut error_msg: Option<(String, Instant)> = None;
    let mut device_scroll = 0i32;
    let mut notif_scroll = 0i32;
    let mut sb_hover: Option<ScrollTarget> = None;
    let mut sb_drag: Option<(ScrollTarget, i32)> = None;
    let mut xdnd_hover = false;
    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut caret_visible = true;
    let mut last_caret_flip = Instant::now();
    let mut last_poll = Instant::now();
    let mut last_theme_check = Instant::now();
    let mut painted;
    let mut dirty;

    // Helper closure for painting & presenting cleanly
    let do_paint = |surf: &mut ShmSurface,
                    text_engine: &mut TextEngine,
                    icon_loader: &mut IconLoader,
                    pal: &Palette,
                    status: &StatusSnapshot,
                    page: Page,
                    selected_device: Option<&str>,
                    hover: Option<&WidgetId>,
                    pressed: Option<&WidgetId>,
                    focus: FocusField,
                    addr_field: &TextFieldState,
                    name_field: &TextFieldState,
                    error_msg: Option<&str>,
                    device_scroll: i32,
                    notif_scroll: i32,
                    sb_hover: Option<ScrollTarget>,
                    sb_drag: Option<ScrollTarget>,
                    xdnd_hover: bool,
                    caret_visible: bool,
                    cur_w: u32,
                    cur_h: u32| -> HitMap {
        surf.ensure_size(&conn, cur_w, cur_h);
        let ro_reason = model::safety_gate();
        let st = MainUiState {
            status,
            page,
            selected_device,
            hover,
            pressed,
            focus,
            addr_field,
            name_field,
            read_only_reason: ro_reason.as_deref(),
            error_text: error_msg,
            device_scroll,
            notif_scroll,
            sb_hover,
            sb_drag,
            xdnd_hover,
            caret_visible,
        };
        let hm = ui::render_main(surf, text_engine, icon_loader, pal, scale, &st);
        let _ = surf.present(&conn, win.window, win.gc, depth);
        hm
    };

    // Paint initial frame BEFORE map_window (zero flash!)
    let mut hits = do_paint(
        &mut surf,
        &mut text_engine,
        &mut icon_loader,
        &pal,
        &status,
        page,
        selected_device.as_deref(),
        hover.as_ref(),
        pressed.as_ref(),
        focus,
        &addr_field,
        &name_field,
        error_msg.as_ref().map(|(s, _)| s.as_str()),
        device_scroll,
        notif_scroll,
        sb_hover,
        sb_drag.map(|(t, _)| t),
        xdnd_hover,
        caret_visible,
        cur_w,
        cur_h,
    );
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, depth);
    let _ = conn.flush();
    painted = true;
    dirty = false;

    if let Some(ref sp) = opts.shot_path {
        let _ = surf.save_png(sp);
        cursors.release(&conn);
        surf.release(&conn);
        return 0;
    }

    let xfd = conn.stream().as_raw_fd();
    let ufd = ui_server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);
    let mut locale_watcher = FileWatcher::new(&[i18n::locale_file()]).ok();
    let lfd = locale_watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);

    let set_err = |err_slot: &mut Option<(String, Instant)>, msg: String| {
        let disp = i18n::tr_dyn(&msg).into_owned();
        *err_slot = Some((disp, Instant::now() + Duration::from_secs(8)));
    };

    let refresh_from_daemon =
        |status: &mut StatusSnapshot,
         page: &mut Page,
         selected_device: &mut Option<String>,
         name_field: &mut TextFieldState,
         focus: FocusField| {
            let was_running = status.running;
            match client.fetch_status() {
                Some(new_st) => {
                    let prev_devices = status.devices.clone();
                    *status = new_st;
                    if !was_running && *page == Page::Offline {
                        *page = Page::Help;
                    }
                    if focus != FocusField::NameInput && !status.pc_name.is_empty() {
                        name_field.set_text(status.pc_name.clone());
                    }
                    // Auto-open device page when an incoming pair request arrives on Help page!
                    if *page == Page::Help {
                        for d in &status.devices {
                            if d.state == "requested-by-peer"
                                && !prev_devices
                                    .iter()
                                    .any(|p| p.id == d.id && p.state == "requested-by-peer")
                            {
                                *selected_device = Some(d.id.clone());
                                *page = Page::Device;
                                break;
                            }
                        }
                    }
                    if *page == Page::Device {
                        if let Some(ref sid) = selected_device {
                            if status.device(sid).is_none() {
                                *selected_device = None;
                                *page = Page::Help;
                            }
                        }
                    }
                }
                None => {
                    if was_running {
                        status.running = false;
                        status.devices.clear();
                        status.transfers.clear();
                        status.notifications.clear();
                        *selected_device = None;
                        *page = Page::Offline;
                    }
                }
            }
        };

    while !UI_STOP.load(Ordering::SeqCst) {
        if let Some(ref mut lw) = locale_watcher {
            if !lw.drain_changes().is_empty() {
                i18n::reload_active_locale();
                window_geom::set_window_title(&conn, win.window, i18n::tr(DISPLAY_NAME));
                dirty = true;
            }
        }
        // Expire transient error text
        if let Some((_, dl)) = &error_msg {
            if Instant::now() >= *dl {
                error_msg = None;
                dirty = true;
            }
        }

        // Caret blink when text input focused
        if focus != FocusField::None && last_caret_flip.elapsed() >= CARET_BLINK {
            caret_visible = !caret_visible;
            last_caret_flip = Instant::now();
            dirty = true;
        }

        // Periodic daemon poll (~350 ms; slower while the daemon is offline)
        let status_period = if status.running { STATUS_POLL } else { STATUS_POLL_OFFLINE };
        if last_poll.elapsed() >= status_period {
            let before_running = status.running;
            let before_devs = status.devices.clone();
            let before_tr = status.transfers.clone();
            let before_notes = status.notifications.clone();
            let before_opts = status.settings.clone();
            let before_name = status.pc_name.clone();
            refresh_from_daemon(
                &mut status,
                &mut page,
                &mut selected_device,
                &mut name_field,
                focus,
            );
            if status.running != before_running
                || status.devices != before_devs
                || status.transfers != before_tr
                || status.notifications != before_notes
                || status.settings != before_opts
                || status.pc_name != before_name
            {
                dirty = true;
            }
            last_poll = Instant::now();
        }

        // Periodic theme/font smoothing reload (~800ms)
        if last_theme_check.elapsed() >= THEME_CHECK {
            let new_pal = Palette::load_now();
            if new_pal != pal {
                pal = new_pal;
                dirty = true;
            }
            text_engine.reload_smoothing();
            last_theme_check = Instant::now();
        }

        // Poll UI command socket
        let mut quit_req = false;
        let mut shot_req: Option<PathBuf> = None;
        if let Some(ref mut srv) = ui_server {
            let _ = srv.poll_once(|line, _peer| {
                let t = line.trim();
                if t == "PING" {
                    return Some("PONG".into());
                }
                if t == "QUIT" {
                    quit_req = true;
                    return Some("OK".into());
                }
                if t == "STATE" {
                    return Some(
                        json!({
                            "page": page.as_str(),
                            "selected": selected_device,
                            "running": status.running,
                            "painted": painted,
                            "devices": status.devices.len(),
                            "transfers": status.transfers.len(),
                            "notifications": status.notifications.len(),
                            "read_only": model::safety_gate().is_some(),
                            "pc_name": status.pc_name,
                            "settings": status.settings.to_json_value(),
                            "error": error_msg.as_ref().map(|(s, _)| s.as_str()).unwrap_or(""),
                        })
                        .to_string(),
                    );
                }
                if let Some(rest) = t.strip_prefix("SHOW") {
                    let parts: Vec<&str> = rest.split('\t').collect();
                    let pg = parts.get(1).copied().unwrap_or("");
                    let dv = parts.get(2).copied().unwrap_or("");
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    if !dv.is_empty() {
                        selected_device = Some(dv.to_string());
                        page = Page::Device;
                    } else if let Some(p) = Page::from_str_opt(pg) {
                        page = p;
                    }
                    dirty = true;
                    return Some("OK".into());
                }
                if let Some(pg) = t.strip_prefix("PAGE ") {
                    if let Some(p) = Page::from_str_opt(pg) {
                        if status.running || p == Page::Offline {
                            page = p;
                            dirty = true;
                        }
                        return Some("OK".into());
                    }
                    return Some("ERR bad page".into());
                }
                if let Some(dv) = t.strip_prefix("DEVICE ") {
                    let id = dv.trim();
                    selected_device = Some(id.to_string());
                    page = Page::Device;
                    dirty = true;
                    return Some("OK".into());
                }
                if let Some(sp) = t.strip_prefix("SHOT ") {
                    shot_req = Some(PathBuf::from(sp.trim()));
                    dirty = true;
                    return Some("OK".into());
                }
                if t == "REFRESH" {
                    refresh_from_daemon(
                        &mut status,
                        &mut page,
                        &mut selected_device,
                        &mut name_field,
                        focus,
                    );
                    dirty = true;
                    return Some("OK".into());
                }
                Some("ERR unknown".into())
            });
        }
        if quit_req {
            break;
        }

        // Drain all queued X11 events (coalescing MotionNotify!)
        let mut last_motion: Option<(i32, i32)> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.count == 0 {
                        let _ = surf.present(&conn, win.window, win.gc, depth);
                    }
                }
                Event::ConfigureNotify(e) => {
                    let nw = (e.width as u32).max(1);
                    let nh = (e.height as u32).max(1);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        dirty = true;
                    }
                }
                Event::ClientMessage(ev) => {
                    if ev.type_ == win.wm_protocols
                        && ev.data.as_data32()[0] == win.wm_delete_window
                    {
                        UI_STOP.store(true, Ordering::SeqCst);
                        break;
                    }
                    if let Some(ref mut xd) = xdnd {
                        match xd.handle_client_message(&conn, win.window, &ev) {
                            XdndEvent::Hover { .. } => {
                                if !xdnd_hover {
                                    xdnd_hover = true;
                                    dirty = true;
                                }
                            }
                            XdndEvent::Leave => {
                                if xdnd_hover {
                                    xdnd_hover = false;
                                    dirty = true;
                                }
                            }
                            XdndEvent::DropRequested | XdndEvent::None => {}
                        }
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref c) = clip {
                        c.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(ev) => {
                    if let Some(ref mut c) = clip {
                        c.handle_selection_clear(&ev);
                    }
                }
                Event::SelectionNotify(ev) => {
                    if let Some(ref mut xd) = xdnd {
                        if let Some(paths) = xd.handle_selection_notify(&conn, win.window, &ev) {
                            xdnd_hover = false;
                            dirty = true;
                            if model::safety_gate().is_none() {
                                let target_dev = selected_device.clone().or_else(|| {
                                    status
                                        .devices
                                        .iter()
                                        .find(|d| d.paired && d.reachable)
                                        .map(|d| d.id.clone())
                                });
                                if let Some(dev_id) = target_dev {
                                    let str_paths: Vec<String> = paths
                                        .iter()
                                        .filter_map(|p| p.to_str().map(ToString::to_string))
                                        .collect();
                                    if !str_paths.is_empty() {
                                        if let Err(e) = client.send_files(&dev_id, &str_paths) {
                                            set_err(&mut error_msg, e);
                                        } else {
                                            refresh_from_daemon(
                                                &mut status,
                                                &mut page,
                                                &mut selected_device,
                                                &mut name_field,
                                                focus,
                                            );
                                        }
                                    }
                                } else {
                                    set_err(
                                        &mut error_msg,
                                        i18n::tr("No connected paired phone to receive dropped files.")
                                            .into(),
                                    );
                                }
                            }
                        }
                    }
                }
                Event::MotionNotify(e) => {
                    last_motion = Some((e.event_x as i32, e.event_y as i32));
                }
                Event::LeaveNotify(_) => {
                    if sb_drag.is_none() && (hover.is_some() || sb_hover.is_some()) {
                        hover = None;
                        sb_hover = None;
                        cursors.set(&conn, win.window, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    let mx = bp.event_x as i32;
                    let my = bp.event_y as i32;
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if bp.detail <= 5 {
                            let step = ui::px(32.0, scale);
                            if hits.notif_list_rect.is_some_and(|r| r.contains(mx, my)) {
                                if let Some(sb) = hits.notif_sb {
                                    let ns = (notif_scroll - dir * step).clamp(0, sb.max_scroll);
                                    if ns != notif_scroll {
                                        notif_scroll = ns;
                                        dirty = true;
                                    }
                                }
                            } else if let Some(sb) = hits.device_sb {
                                let ns = (device_scroll - dir * step).clamp(0, sb.max_scroll);
                                if ns != device_scroll {
                                    device_scroll = ns;
                                    dirty = true;
                                }
                            }
                        }
                        continue;
                    }

                    // Right-click context menu!
                    if bp.detail == 3 {
                        if let Some(hit) = hits.hit(mx, my).cloned() {
                            let (ax, ay) = (bp.root_x as i32, bp.root_y as i32);
                            let ro = model::safety_gate().is_some();
                            match hit.id {
                                WidgetId::DeviceRow(ref dev_id) => {
                                    if let Some(dev) = status.device(dev_id).cloned() {
                                        let mut items = Vec::new();
                                        if dev.paired {
                                            items.push(
                                                MenuItem::action("ring", i18n::tr("Ring phone"))
                                                    .with_enabled(!ro && dev.reachable && dev.can_ring()),
                                            );
                                            items.push(
                                                MenuItem::action("clip", i18n::tr("Send clipboard"))
                                                    .with_enabled(!ro && dev.reachable && dev.can_share()),
                                            );
                                            items.push(MenuItem::Separator);
                                            items.push(
                                                MenuItem::action("unpair", i18n::tr("Unpair this phone"))
                                                    .with_enabled(!ro),
                                            );
                                        } else {
                                            items.push(
                                                MenuItem::action("pair", i18n::tr("Pair"))
                                                    .with_enabled(!ro && dev.reachable),
                                            );
                                        }
                                        items.push(MenuItem::Separator);
                                        items.push(MenuItem::action("copy_id", i18n::tr("Copy device ID")));

                                        let mut repaint_cb = || {
                                            let _ = surf.present(&conn, win.window, win.gc, depth);
                                        };
                                        if let Some(act) =
                                            context_menu::show_context_menu_with_expose(
                                                &conn,
                                                screen_num,
                                                &mut text_engine,
                                                &mut icon_loader,
                                                &items,
                                                ax,
                                                ay,
                                                scale,
                                                None,
                                                Some(pal.light),
                                                Some(&mut repaint_cb),
                                            )
                                        {
                                            match act.as_str() {
                                                "ring" => {
                                                    if let Err(e) = client.ring(&dev.id) {
                                                        set_err(&mut error_msg, e);
                                                    }
                                                }
                                                "clip" => {
                                                    let txt = clip
                                                        .as_mut()
                                                        .and_then(|c| {
                                                            c.read_text(
                                                                &conn,
                                                                win.window,
                                                                false,
                                                                Duration::from_millis(200),
                                                            )
                                                        })
                                                        .unwrap_or_default();
                                                    if let Err(e) = client.send_clipboard(&dev.id, &txt) {
                                                        set_err(&mut error_msg, e);
                                                    }
                                                }
                                                "pair" => {
                                                    selected_device = Some(dev.id.clone());
                                                    page = Page::Device;
                                                    let res = if dev.state == "requested-by-peer" {
                                                        client.accept_pair(&dev.id).map(|_| String::new())
                                                    } else {
                                                        client.pair(&dev.id)
                                                    };
                                                    if let Err(e) = res {
                                                        set_err(&mut error_msg, e);
                                                    }
                                                }
                                                "unpair" => {
                                                    if let Err(e) = client.unpair(&dev.id) {
                                                        set_err(&mut error_msg, e);
                                                    }
                                                }
                                                "copy_id" => {
                                                    if let Some(ref mut c) = clip {
                                                        c.set_text(&conn, win.window, dev.id.clone());
                                                    }
                                                }
                                                _ => {}
                                            }
                                            refresh_from_daemon(
                                                &mut status,
                                                &mut page,
                                                &mut selected_device,
                                                &mut name_field,
                                                focus,
                                            );
                                            dirty = true;
                                        }
                                    }
                                }
                                WidgetId::AddrInput | WidgetId::NameInput => {
                                    let is_addr = hit.id == WidgetId::AddrInput;
                                    focus = if is_addr {
                                        FocusField::AddrInput
                                    } else {
                                        FocusField::NameInput
                                    };
                                    let field_empty = if is_addr {
                                        addr_field.text.is_empty()
                                    } else {
                                        name_field.text.is_empty()
                                    };
                                    let items = vec![
                                        MenuItem::action("cut", i18n::tr("Cut")).with_shortcut("Ctrl+X").with_enabled(!ro && !field_empty),
                                        MenuItem::action("copy", i18n::tr("Copy")).with_shortcut("Ctrl+C").with_enabled(!field_empty),
                                        MenuItem::action("paste", i18n::tr("Paste")).with_shortcut("Ctrl+V").with_enabled(!ro),
                                        MenuItem::Separator,
                                        MenuItem::action("select_all", i18n::tr("Select All")).with_shortcut("Ctrl+A").with_enabled(!field_empty),
                                    ];
                                    let mut repaint_cb = || {
                                        let _ = surf.present(&conn, win.window, win.gc, depth);
                                    };
                                    if let Some(act) =
                                        context_menu::show_context_menu_with_expose(
                                            &conn,
                                            screen_num,
                                            &mut text_engine,
                                            &mut icon_loader,
                                            &items,
                                            ax,
                                            ay,
                                            scale,
                                            None,
                                            Some(pal.light),
                                            Some(&mut repaint_cb),
                                        )
                                    {
                                        let fld = if is_addr { &mut addr_field } else { &mut name_field };
                                        match act.as_str() {
                                            "cut" => {
                                                if let Some(ref mut c) = clip {
                                                    c.set_text(&conn, win.window, fld.text.clone());
                                                }
                                                fld.text.clear();
                                                fld.cursor = 0;
                                            }
                                            "copy" => {
                                                if let Some(ref mut c) = clip {
                                                    c.set_text(&conn, win.window, fld.text.clone());
                                                }
                                            }
                                            "paste" => {
                                                if let Some(txt) = clip.as_mut().and_then(|c| {
                                                    c.read_text(&conn, win.window, false, Duration::from_millis(200))
                                                }) {
                                                    fld.insert_str(txt.trim());
                                                }
                                            }
                                            "select_all" => {
                                                fld.selected_all = true;
                                            }
                                            _ => {}
                                        }
                                        dirty = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }

                    if bp.detail != 1 {
                        continue;
                    }
                    // Interactive scrollbars (device sidebar + notifications feed)
                    if let Some(sb) = hits.device_sb {
                        if let Some((grab, jumped)) = sb.on_press(mx, my) {
                            sb_drag = Some((ScrollTarget::Devices, grab));
                            sb_hover = Some(ScrollTarget::Devices);
                            if let Some(ns) = jumped {
                                device_scroll = ns;
                            }
                            dirty = true;
                            continue;
                        }
                    }
                    if let Some(sb) = hits.notif_sb {
                        if let Some((grab, jumped)) = sb.on_press(mx, my) {
                            sb_drag = Some((ScrollTarget::Notifs, grab));
                            sb_hover = Some(ScrollTarget::Notifs);
                            if let Some(ns) = jumped {
                                notif_scroll = ns;
                            }
                            dirty = true;
                            continue;
                        }
                    }
                    if let Some(hit) = hits.hit(mx, my).cloned() {
                        if hit.id == WidgetId::AddrInput && hit.enabled {
                            focus = FocusField::AddrInput;
                            caret_visible = true;
                            last_caret_flip = Instant::now();
                            dirty = true;
                        } else if hit.id == WidgetId::NameInput && hit.enabled {
                            focus = FocusField::NameInput;
                            caret_visible = true;
                            last_caret_flip = Instant::now();
                            dirty = true;
                        } else {
                            focus = FocusField::None;
                            if hit.enabled {
                                pressed = Some(hit.id.clone());
                            }
                            dirty = true;
                        }
                    } else if focus != FocusField::None {
                        focus = FocusField::None;
                        dirty = true;
                    }
                }
                Event::ButtonRelease(br) => {
                    if br.detail != 1 {
                        continue;
                    }
                    if sb_drag.take().is_some() {
                        dirty = true;
                        continue;
                    }
                    let mx = br.event_x as i32;
                    let my = br.event_y as i32;
                    let was_pressed = pressed.take();
                    dirty = true;
                    let Some(pid) = was_pressed else {
                        continue;
                    };
                    let Some(hit) = hits.hit(mx, my).cloned() else {
                        continue;
                    };
                    if hit.id != pid || !hit.enabled {
                        continue;
                    }
                    let ro = model::safety_gate().is_some();

                    match hit.id {
                        WidgetId::DeviceRow(id) => {
                            selected_device = Some(id);
                            page = Page::Device;
                        }
                        WidgetId::LookForPhones => {
                            if !ro {
                                if let Err(e) = client.refresh() {
                                    set_err(&mut error_msg, e);
                                }
                                refresh_from_daemon(
                                    &mut status,
                                    &mut page,
                                    &mut selected_device,
                                    &mut name_field,
                                    focus,
                                );
                            }
                        }
                        WidgetId::HowToConnect => {
                            if status.running {
                                page = Page::Help;
                            }
                        }
                        WidgetId::SettingsLink => {
                            if status.running {
                                page = Page::Settings;
                                name_field.set_text(status.pc_name.clone());
                            }
                        }
                        WidgetId::AddrConnect => {
                            if !ro {
                                let addr = addr_field.text.trim().to_string();
                                if !addr.is_empty() {
                                    if let Err(e) = client.add_address(&addr) {
                                        set_err(&mut error_msg, e);
                                    } else {
                                        addr_field.text.clear();
                                        addr_field.cursor = 0;
                                    }
                                }
                            }
                        }
                        WidgetId::FirewallHelp | WidgetId::FirewallSettings => {
                            if !ro {
                                if let Err(e) = launch_firewall_helper() {
                                    set_err(&mut error_msg, e);
                                }
                            }
                        }
                        WidgetId::PairKeyBadge => {
                            if let Some(key) = selected_device
                                .as_deref()
                                .and_then(|id| status.device(id))
                                .and_then(|d| d.key.clone())
                            {
                                if let Some(ref mut c) = clip {
                                    c.set_text(&conn, win.window, key);
                                }
                            }
                        }
                        WidgetId::PairBtn => {
                            if !ro {
                                if let Some(dev) = selected_device
                                    .as_deref()
                                    .and_then(|id| status.device(id))
                                    .cloned()
                                {
                                    let res = if dev.state == "requested-by-peer" {
                                        client.accept_pair(&dev.id).map(|_| String::new())
                                    } else {
                                        client.pair(&dev.id)
                                    };
                                    if let Err(e) = res {
                                        set_err(&mut error_msg, e);
                                    }
                                    refresh_from_daemon(
                                        &mut status,
                                        &mut page,
                                        &mut selected_device,
                                        &mut name_field,
                                        focus,
                                    );
                                }
                            }
                        }
                        WidgetId::RefuseBtn | WidgetId::CancelPairBtn => {
                            if !ro {
                                if let Some(ref id) = selected_device {
                                    if let Err(e) = client.refuse_pair(id) {
                                        set_err(&mut error_msg, e);
                                    }
                                    refresh_from_daemon(
                                        &mut status,
                                        &mut page,
                                        &mut selected_device,
                                        &mut name_field,
                                        focus,
                                    );
                                }
                            }
                        }
                        WidgetId::SendFilesBtn => {
                            if !ro {
                                if let Some(ref id) = selected_device {
                                    let chosen = open_file_picker(false);
                                    if !chosen.is_empty() {
                                        if let Err(e) = client.send_files(id, &chosen) {
                                            set_err(&mut error_msg, e);
                                        } else {
                                            refresh_from_daemon(
                                                &mut status,
                                                &mut page,
                                                &mut selected_device,
                                                &mut name_field,
                                                focus,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        WidgetId::SendClipboardBtn => {
                            if !ro {
                                if let Some(ref id) = selected_device {
                                    // Never send password-manager secret clipboard entries!
                                    let secret_atom = conn
                                        .intern_atom(false, model::SECRET_CLIPBOARD_TARGET.as_bytes())
                                        .ok()
                                        .and_then(|c| c.reply().ok())
                                        .map(|r| r.atom);
                                    let is_secret = secret_atom
                                        .and_then(|atom| {
                                            clip.as_mut().and_then(|c| {
                                                c.read_target(
                                                    &conn,
                                                    win.window,
                                                    false,
                                                    atom,
                                                    Duration::from_millis(80),
                                                )
                                            })
                                        })
                                        .is_some_and(|b| b == b"secret");
                                    if is_secret {
                                        set_err(
                                            &mut error_msg,
                                            i18n::tr("the clipboard holds a secret").into(),
                                        );
                                    } else {
                                        let txt = clip
                                            .as_mut()
                                            .and_then(|c| {
                                                c.read_text(
                                                    &conn,
                                                    win.window,
                                                    false,
                                                    Duration::from_millis(200),
                                                )
                                            })
                                            .unwrap_or_default();
                                        if let Err(e) = client.send_clipboard(id, &txt) {
                                            set_err(&mut error_msg, e);
                                        } else {
                                            refresh_from_daemon(
                                                &mut status,
                                                &mut page,
                                                &mut selected_device,
                                                &mut name_field,
                                                focus,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        WidgetId::RingBtn => {
                            if !ro {
                                if let Some(ref id) = selected_device {
                                    if let Err(e) = client.ring(id) {
                                        set_err(&mut error_msg, e);
                                    }
                                }
                            }
                        }
                        WidgetId::UnpairLink => {
                            if !ro {
                                if let Some(dev) = selected_device
                                    .as_deref()
                                    .and_then(|id| status.device(id))
                                    .cloned()
                                {
                                    let (heading, body) = if i18n::current_locale() == "en" {
                                        (
                                            format!("Unpair {}?", dev.name),
                                            format!(
                                                "Unpair {}? It can no longer reach this PC until you pair it again.",
                                                dev.name
                                            ),
                                        )
                                    } else {
                                        (
                                            format!("{} — {}?", i18n::tr("Unpair this phone"), dev.name),
                                            format!("{} ({})", i18n::tr("Unpair this phone"), dev.name),
                                        )
                                    };
                                    let mut repaint_cb = || {
                                        let _ = surf.present(&conn, win.window, win.gc, depth);
                                    };
                                    let confirmed = dialogs::show_confirm_dialog(
                                        &conn,
                                        screen_num,
                                        win.window,
                                        &mut text_engine,
                                        scale,
                                        pal.light,
                                        &ConfirmOpts {
                                            title: i18n::tr(DISPLAY_NAME),
                                            heading: &heading,
                                            body: &body,
                                            confirm_label: i18n::tr("Yes"),
                                            cancel_label: i18n::tr("No"),
                                            danger: true,
                                        },
                                        &mut repaint_cb,
                                    );
                                    if confirmed {
                                        if let Err(e) = client.unpair(&dev.id) {
                                            set_err(&mut error_msg, e);
                                        }
                                        refresh_from_daemon(
                                            &mut status,
                                            &mut page,
                                            &mut selected_device,
                                            &mut name_field,
                                            focus,
                                        );
                                    }
                                }
                            }
                        }
                        WidgetId::RenameBtn => {
                            if !ro {
                                let nm = name_field.text.trim().to_string();
                                if !nm.is_empty() {
                                    if let Err(e) = client.set_name(&nm) {
                                        set_err(&mut error_msg, e);
                                    } else {
                                        refresh_from_daemon(
                                            &mut status,
                                            &mut page,
                                            &mut selected_device,
                                            &mut name_field,
                                            focus,
                                        );
                                    }
                                }
                            }
                        }
                        WidgetId::OptionCheck(key) => {
                            if !ro {
                                let cur = status.settings.get_bool(&key).unwrap_or(true);
                                let next = !cur;
                                if let Err(e) = client.set_option(&key, Value::Bool(next)) {
                                    set_err(&mut error_msg, e);
                                } else {
                                    let _ = status.settings.set_value(&key, &Value::Bool(next));
                                }
                            }
                        }
                        WidgetId::FolderBtn => {
                            if !ro {
                                let picked = open_file_picker(true);
                                if let Some(dir) = picked.first() {
                                    if let Err(e) =
                                        client.set_option("downloads", Value::String(dir.clone()))
                                    {
                                        set_err(&mut error_msg, e);
                                    } else {
                                        status.settings.downloads = dir.clone();
                                    }
                                }
                            }
                        }
                        WidgetId::StartDaemonBtn => {
                            if !ro {
                                if let Err(e) = client.start_local_daemon() {
                                    set_err(&mut error_msg, e);
                                } else {
                                    let dl = Instant::now() + Duration::from_secs(3);
                                    while Instant::now() < dl {
                                        if let Some(st) = client.fetch_status() {
                                            status = st;
                                            page = Page::Help;
                                            name_field.set_text(status.pc_name.clone());
                                            break;
                                        }
                                        std::thread::sleep(Duration::from_millis(35));
                                    }
                                }
                            }
                        }
                        WidgetId::NotifDismiss(nid) => {
                            if !ro {
                                let _ = client.dismiss_notification(&nid);
                                refresh_from_daemon(
                                    &mut status,
                                    &mut page,
                                    &mut selected_device,
                                    &mut name_field,
                                    focus,
                                );
                            }
                        }
                        WidgetId::NotifReply(nid) if !ro => {
                            if let Some(note) =
                                status.notifications.iter().find(|n| n.id == nid).cloned()
                            {
                                if let Some(rid) = note.reply_id.clone() {
                                    let mut cmd =
                                        nfua_common_rs::paths::self_command("nfua-phonelink");
                                    let (args, envs) = reply_launch_parts(&note, &rid);
                                    cmd.args(args).envs(envs);
                                    let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Event::MappingNotify(_) => {
                    phys_keys = PhysicalKeys::from_connection(&conn);
                    text_keys = TextKeymap::from_connection(&conn);
                }
                Event::KeyPress(kp) => {
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let alt = kp.state.contains(KeyButMask::MOD1);
                    let base_sym = phys_keys.group0_keysym(kp.detail);
                    let ro = model::safety_gate().is_some();

                    if base_sym == XK_F1 {
                        let mut repaint_cb = || {
                            let _ = surf.present(&conn, win.window, win.gc, depth);
                        };
                        show_about(
                            &conn,
                            screen_num,
                            win.window,
                            &mut text_engine,
                            scale,
                            pal.light,
                            &mut repaint_cb,
                        );
                        dirty = true;
                        continue;
                    }
                    if base_sym == XK_F5 || (alt && (base_sym == b'l' as u32 || base_sym == b'L' as u32)) {
                        if !ro {
                            let _ = client.refresh();
                            refresh_from_daemon(
                                &mut status,
                                &mut page,
                                &mut selected_device,
                                &mut name_field,
                                focus,
                            );
                            dirty = true;
                        }
                        continue;
                    }
                    if alt && (base_sym == b'h' as u32 || base_sym == b'H' as u32) {
                        if status.running {
                            page = Page::Help;
                            focus = FocusField::None;
                            dirty = true;
                        }
                        continue;
                    }
                    if alt && (base_sym == b's' as u32 || base_sym == b'S' as u32) {
                        if status.running {
                            page = Page::Settings;
                            name_field.set_text(status.pc_name.clone());
                            focus = FocusField::None;
                            dirty = true;
                        }
                        continue;
                    }

                    // Active text input handling
                    if focus == FocusField::AddrInput || focus == FocusField::NameInput {
                        let is_addr = focus == FocusField::AddrInput;
                        if base_sym == XK_ESCAPE {
                            focus = FocusField::None;
                            dirty = true;
                            continue;
                        }
                        if base_sym == XK_RETURN || base_sym == XK_KP_ENTER {
                            if !ro {
                                if is_addr {
                                    let a = addr_field.text.trim().to_string();
                                    if !a.is_empty() {
                                        if let Err(e) = client.add_address(&a) {
                                            set_err(&mut error_msg, e);
                                        } else {
                                            addr_field.text.clear();
                                            addr_field.cursor = 0;
                                        }
                                    }
                                } else {
                                    let nm = name_field.text.trim().to_string();
                                    if !nm.is_empty() {
                                        if let Err(e) = client.set_name(&nm) {
                                            set_err(&mut error_msg, e);
                                        } else {
                                            refresh_from_daemon(
                                                &mut status,
                                                &mut page,
                                                &mut selected_device,
                                                &mut name_field,
                                                FocusField::None,
                                            );
                                        }
                                    }
                                }
                            }
                            dirty = true;
                            continue;
                        }

                        let fld = if is_addr { &mut addr_field } else { &mut name_field };
                        if ctrl {
                            match base_sym {
                                k if k == b'a' as u32 || k == b'A' as u32 => {
                                    fld.selected_all = true;
                                }
                                k if k == b'c' as u32 || k == b'C' as u32 => {
                                    if let Some(ref mut c) = clip {
                                        c.set_text(&conn, win.window, fld.text.clone());
                                    }
                                }
                                k if k == b'x' as u32 || k == b'X' as u32 => {
                                    if !ro {
                                        if let Some(ref mut c) = clip {
                                            c.set_text(&conn, win.window, fld.text.clone());
                                        }
                                        fld.text.clear();
                                        fld.cursor = 0;
                                    }
                                }
                                k if (k == b'v' as u32 || k == b'V' as u32) && !ro => {
                                    if let Some(txt) = clip.as_mut().and_then(|c| {
                                        c.read_text(
                                            &conn,
                                            win.window,
                                            false,
                                            Duration::from_millis(200),
                                        )
                                    }) {
                                        fld.insert_str(txt.trim());
                                    }
                                }
                                _ => {}
                            }
                            dirty = true;
                            continue;
                        }
                        if !ro {
                            match base_sym {
                                XK_BACKSPACE => fld.backspace(),
                                XK_DELETE => fld.delete_fwd(),
                                XK_LEFT => fld.move_left(),
                                XK_RIGHT => fld.move_right(),
                                XK_HOME => fld.home(),
                                XK_END => fld.end(),
                                _ => {
                                    if let Some(ch) = text_keys.char_for(Some(&conn), kp.detail, kp.state) {
                                        let mut s = String::new();
                                        s.push(ch);
                                        fld.insert_str(&s);
                                    }
                                }
                            }
                            caret_visible = true;
                            last_caret_flip = Instant::now();
                            dirty = true;
                        }
                        continue;
                    }

                    // Device list keyboard navigation
                    if (base_sym == XK_UP || base_sym == XK_DOWN) && status.running {
                        let devs = status.sorted_devices();
                        if !devs.is_empty() {
                            let cur_idx = selected_device
                                .as_deref()
                                .and_then(|id| devs.iter().position(|d| d.id == id));
                            let next_idx = match (cur_idx, base_sym == XK_DOWN) {
                                (None, _) => 0,
                                (Some(i), true) => (i + 1).min(devs.len() - 1),
                                (Some(i), false) => i.saturating_sub(1),
                            };
                            selected_device = Some(devs[next_idx].id.clone());
                            page = Page::Device;
                            dirty = true;
                        }
                    } else if base_sym == XK_TAB && status.running {
                        page = match page {
                            Page::Help => Page::Settings,
                            Page::Settings => Page::Help,
                            Page::Device => Page::Settings,
                            Page::Offline => Page::Offline,
                        };
                        dirty = true;
                    }
                }
                _ => {}
            }
        }

        // Apply coalesced pointer motion once per frame (zero hover flicker!)
        if let Some((mx, my)) = last_motion {
            if let Some((target, grab)) = sb_drag {
                let sb_opt = match target {
                    ScrollTarget::Devices => hits.device_sb,
                    ScrollTarget::Notifs => hits.notif_sb,
                };
                if let Some(sb) = sb_opt {
                    let ns = sb.drag_scroll(my, grab);
                    let cur = match target {
                        ScrollTarget::Devices => &mut device_scroll,
                        ScrollTarget::Notifs => &mut notif_scroll,
                    };
                    if *cur != ns {
                        *cur = ns;
                        dirty = true;
                    }
                }
            } else {
                let new_sb_hover = if hits.device_sb.is_some_and(|sb| sb.hit_track(mx, my)) {
                    Some(ScrollTarget::Devices)
                } else if hits.notif_sb.is_some_and(|sb| sb.hit_track(mx, my)) {
                    Some(ScrollTarget::Notifs)
                } else {
                    None
                };
                let new_hit = if new_sb_hover.is_some() {
                    None
                } else {
                    hits.hit(mx, my).cloned()
                };
                let new_hover = new_hit.as_ref().map(|h| h.id.clone());
                let new_cursor = match new_hit {
                    Some(ref h) if h.enabled && h.is_input => CursorKind::Text,
                    Some(ref h) if h.enabled && h.is_link => CursorKind::Pointer,
                    _ => CursorKind::Arrow,
                };
                cursors.set(&conn, win.window, new_cursor);
                if new_hover != hover || new_sb_hover != sb_hover {
                    hover = new_hover;
                    sb_hover = new_sb_hover;
                    dirty = true;
                }
            }
        }

        let just_painted = dirty;
        if dirty {
            hits = do_paint(
                &mut surf,
                &mut text_engine,
                &mut icon_loader,
                &pal,
                &status,
                page,
                selected_device.as_deref(),
                hover.as_ref(),
                pressed.as_ref(),
                focus,
                &addr_field,
                &name_field,
                error_msg.as_ref().map(|(s, _)| s.as_str()),
                device_scroll,
                notif_scroll,
                sb_hover,
                sb_drag.map(|(t, _)| t),
                xdnd_hover,
                caret_visible,
                cur_w,
                cur_h,
            );
            painted = true;
            dirty = false;
            if let Some(sp) = shot_req.take() {
                let _ = surf.save_png(&sp);
            }
        }

        if UI_STOP.load(Ordering::SeqCst) {
            break;
        }

        let mut pfds = [
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: ufd,
                events: if ufd >= 0 { libc::POLLIN } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: lfd,
                events: if lfd >= 0 { libc::POLLIN } else { 0 },
                revents: 0,
            },
        ];
        let nfds = if lfd >= 0 {
            3
        } else if ufd >= 0 {
            2
        } else {
            1
        };
        let status_period = if status.running { STATUS_POLL } else { STATUS_POLL_OFFLINE };
        let timeout = idle_wait_ms(
            just_painted,
            &[
                Some(status_period.saturating_sub(last_poll.elapsed())),
                Some(THEME_CHECK.saturating_sub(last_theme_check.elapsed())),
                (focus != FocusField::None).then(|| CARET_BLINK.saturating_sub(last_caret_flip.elapsed())),
                error_msg
                    .as_ref()
                    .map(|(_, dl)| dl.saturating_duration_since(Instant::now())),
            ],
        );
        let _ = conn.flush();
        unsafe {
            libc::poll(pfds.as_mut_ptr(), nfds, timeout);
        }
    }

    // Save exact outer geometry (zero drift at 200% HiDPI!)
    if let Some(ref store) = geom_store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window)
        {
            let maxd = window_geom::is_maximized(&conn, win.window);
            let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, maxd, scale));
        }
    }
    cursors.release(&conn);
    surf.release(&conn);
    0
}

// ---------------------------------------------------------------------------
// Standalone Reply Box Window (`--reply`, 420x300 logical -> 840x600 @ 200%)
// ---------------------------------------------------------------------------

pub fn run_reply_window(opts: ReplyLaunchOpts) -> i32 {
    shm_surface::configure_glibc_allocator();
    i18n::reload_active_locale();
    install_ui_signals();
    UI_STOP.store(false, Ordering::SeqCst);

    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("{COMMAND}: cannot connect to X11 display");
        return 1;
    };
    let screen = &conn.setup().roots[screen_num];
    let depth = screen.root_depth;
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);

    let Some(mut text_engine) = TextEngine::new(None) else {
        return 1;
    };
    let mut icon_loader = IconLoader::new();
    let pal = Palette::load_now();

    let geom_store = WindowGeomStore::for_app(APP).ok();
    let def_w = ui::px(420.0, scale) as u32;
    let def_h = ui::px(300.0, scale) as u32;
    let min_w = ui::px(320.0, scale) as u32;
    let min_h = ui::px(220.0, scale) as u32;
    let dx = ((screen.width_in_pixels as i32 - def_w as i32) / 2).max(0);
    let dy = ((screen.height_in_pixels as i32 - def_h as i32) / 2).max(0);
    let saved = geom_store
        .as_ref()
        .and_then(|s| s.load("reply", scale))
        .unwrap_or_else(|| SavedGeom::new(dx, dy, def_w, def_h, false, scale));
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
        &conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h,
    );

    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let Ok(win) = window_geom::create_zero_flicker_window(
        &conn, screen_num, wx, wy, ww, wh, min_w, min_h, None, ev_mask,
    ) else {
        return 1;
    };
    let reply_title = || format!("{} — {}", i18n::tr("Reply"), i18n::tr(DISPLAY_NAME));
    let title = reply_title();
    window_geom::set_window_title(&conn, win.window, &title);
    window_geom::set_wm_class(&conn, win.window, "nfua-phonelink-reply", COMMAND);
    set_net_wm_icon(&conn, win.window);

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = ClipboardManager::new(&conn).ok();
    let mut phys_keys = PhysicalKeys::from_connection(&conn);
    let mut text_keys = TextKeymap::from_connection(&conn);
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);

    let client = DaemonClient::new();
    let mut field = TextFieldState::new(MAX_REPLY_CHARS);
    if !opts.initial_draft.is_empty() {
        field.set_text(opts.initial_draft.clone());
    }
    let mut note: Option<String> = model::safety_gate();
    let mut hover: Option<WidgetId> = None;
    let mut pressed: Option<WidgetId> = None;
    let mut sent = false;
    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut caret_visible = true;
    let mut last_caret = Instant::now();
    let mut dirty;

    let send_allowed = |f: &TextFieldState| -> bool {
        !f.text.trim().is_empty()
            && f.text.chars().count() <= MAX_REPLY_CHARS
            && model::safety_gate().is_none()
    };

    let paint_reply = |surf: &mut ShmSurface,
                       text_engine: &mut TextEngine,
                       icon_loader: &mut IconLoader,
                       field: &TextFieldState,
                       note: Option<&str>,
                       hover: Option<&WidgetId>,
                       pressed: Option<&WidgetId>,
                       caret_visible: bool,
                       cur_w: u32,
                       cur_h: u32| -> HitMap {
        surf.ensure_size(&conn, cur_w, cur_h);
        let st = ReplyUiState {
            app: &opts.app,
            title: &opts.title,
            msg_text: &opts.text,
            field,
            note,
            send_enabled: send_allowed(field),
            hover,
            pressed,
            caret_visible,
        };
        let hm = ui::render_reply(surf, text_engine, icon_loader, &pal, scale, &st);
        let _ = surf.present(&conn, win.window, win.gc, depth);
        hm
    };

    let mut hits = paint_reply(
        &mut surf,
        &mut text_engine,
        &mut icon_loader,
        &field,
        note.as_deref(),
        hover.as_ref(),
        pressed.as_ref(),
        caret_visible,
        cur_w,
        cur_h,
    );
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, depth);
    let _ = conn.flush();
    dirty = false;

    if let Some(ref sp) = opts.shot_path {
        let _ = surf.save_png(sp);
        cursors.release(&conn);
        surf.release(&conn);
        return 0;
    }

    let xfd = conn.stream().as_raw_fd();
    let mut locale_watcher = FileWatcher::new(&[i18n::locale_file()]).ok();
    let lfd = locale_watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    while !UI_STOP.load(Ordering::SeqCst) {
        if let Some(ref mut lw) = locale_watcher {
            if !lw.drain_changes().is_empty() {
                i18n::reload_active_locale();
                let t = reply_title();
                window_geom::set_window_title(&conn, win.window, &t);
                dirty = true;
            }
        }
        if last_caret.elapsed() >= CARET_BLINK {
            caret_visible = !caret_visible;
            last_caret = Instant::now();
            dirty = true;
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.count == 0 => {
                    let _ = surf.present(&conn, win.window, win.gc, depth);
                }
                Event::ConfigureNotify(e) => {
                    cur_w = (e.width as u32).max(1);
                    cur_h = (e.height as u32).max(1);
                    dirty = true;
                }
                Event::ClientMessage(ev) => {
                    if ev.type_ == win.wm_protocols
                        && ev.data.as_data32()[0] == win.wm_delete_window
                    {
                        UI_STOP.store(true, Ordering::SeqCst);
                        break;
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref c) = clip {
                        c.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(ev) => {
                    if let Some(ref mut c) = clip {
                        c.handle_selection_clear(&ev);
                    }
                }
                Event::MotionNotify(e) => {
                    let h = hits.hit(e.event_x as i32, e.event_y as i32).cloned();
                    let new_cur = match h {
                        Some(ref t) if t.is_input => CursorKind::Text,
                        _ => CursorKind::Arrow,
                    };
                    cursors.set(&conn, win.window, new_cur);
                    let nh = h.map(|t| t.id);
                    if nh != hover {
                        hover = nh;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.detail == 1 => {
                    if let Some(h) = hits.hit(bp.event_x as i32, bp.event_y as i32).cloned() {
                        if h.enabled {
                            pressed = Some(h.id);
                            dirty = true;
                        }
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    let was = pressed.take();
                    dirty = true;
                    if let (Some(pid), Some(h)) =
                        (was, hits.hit(br.event_x as i32, br.event_y as i32).cloned())
                    {
                        if h.id == pid && h.enabled {
                            match h.id {
                                WidgetId::ReplyCancelBtn => {
                                    UI_STOP.store(true, Ordering::SeqCst);
                                    break;
                                }
                                WidgetId::ReplySendBtn => {
                                    match client.reply(&opts.device, &opts.reply_id, &field.text) {
                                        Ok(()) => {
                                            sent = true;
                                            UI_STOP.store(true, Ordering::SeqCst);
                                            break;
                                        }
                                        Err(e) => {
                                            let prefix = if i18n::current_locale() == "en" {
                                                "Not sent"
                                            } else {
                                                i18n::tr("Failed")
                                            };
                                            note = Some(format!("{prefix}: {}", i18n::tr_dyn(&e)));
                                            dirty = true;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Event::MappingNotify(_) => {
                    phys_keys = PhysicalKeys::from_connection(&conn);
                    text_keys = TextKeymap::from_connection(&conn);
                }
                Event::KeyPress(kp) => {
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let base = phys_keys.group0_keysym(kp.detail);
                    if base == XK_ESCAPE {
                        UI_STOP.store(true, Ordering::SeqCst);
                        break;
                    }
                    if ctrl && (base == XK_RETURN || base == XK_KP_ENTER) {
                        if send_allowed(&field) {
                            match client.reply(&opts.device, &opts.reply_id, &field.text) {
                                Ok(()) => {
                                    sent = true;
                                    UI_STOP.store(true, Ordering::SeqCst);
                                    break;
                                }
                                Err(e) => {
                                    let prefix = if i18n::current_locale() == "en" {
                                        "Not sent"
                                    } else {
                                        i18n::tr("Failed")
                                    };
                                    note = Some(format!("{prefix}: {}", i18n::tr_dyn(&e)));
                                    dirty = true;
                                }
                            }
                        }
                        continue;
                    }
                    if ctrl {
                        match base {
                            k if k == b'v' as u32 || k == b'V' as u32 => {
                                if let Some(txt) = clip.as_mut().and_then(|c| {
                                    c.read_text(&conn, win.window, false, Duration::from_millis(200))
                                }) {
                                    field.insert_str(&txt);
                                }
                            }
                            k if k == b'c' as u32 || k == b'C' as u32 => {
                                if let Some(ref mut c) = clip {
                                    c.set_text(&conn, win.window, field.text.clone());
                                }
                            }
                            k if k == b'a' as u32 || k == b'A' as u32 => {
                                field.selected_all = true;
                            }
                            _ => {}
                        }
                        dirty = true;
                        continue;
                    }
                    match base {
                        XK_BACKSPACE => field.backspace(),
                        XK_DELETE => field.delete_fwd(),
                        XK_LEFT => field.move_left(),
                        XK_RIGHT => field.move_right(),
                        XK_RETURN | XK_KP_ENTER => field.insert_str("\n"),
                        _ => {
                            if let Some(ch) = text_keys.char_for(Some(&conn), kp.detail, kp.state) {
                                let mut s = String::new();
                                s.push(ch);
                                field.insert_str(&s);
                            }
                        }
                    }
                    caret_visible = true;
                    last_caret = Instant::now();
                    dirty = true;
                }
                _ => {}
            }
        }
        if UI_STOP.load(Ordering::SeqCst) {
            break;
        }
        let just_painted = dirty;
        if dirty {
            hits = paint_reply(
                &mut surf,
                &mut text_engine,
                &mut icon_loader,
                &field,
                note.as_deref(),
                hover.as_ref(),
                pressed.as_ref(),
                caret_visible,
                cur_w,
                cur_h,
            );
            dirty = false;
        }
        if UI_STOP.load(Ordering::SeqCst) {
            break;
        }
        let mut pfds = [
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: lfd,
                events: if lfd >= 0 { libc::POLLIN } else { 0 },
                revents: 0,
            },
        ];
        let nfds = if lfd >= 0 { 2 } else { 1 };
        let timeout = idle_wait_ms(just_painted, &[Some(CARET_BLINK.saturating_sub(last_caret.elapsed()))]);
        let _ = conn.flush();
        unsafe {
            libc::poll(pfds.as_mut_ptr(), nfds, timeout);
        }
    }

    if let Some(ref store) = geom_store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window)
        {
            let _ = store.save("reply", SavedGeom::new(ox, oy, ow, oh, false, scale));
        }
    }
    cursors.release(&conn);
    surf.release(&conn);
    if sent {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_wait_follows_the_nearest_timer() {
        // Right after a paint: never sleep (events may sit in the connection's queue).
        assert_eq!(idle_wait_ms(true, &[Some(Duration::from_millis(500))]), 0);
        // Nothing armed: the long idle cap, not a short busy tick.
        assert_eq!(idle_wait_ms(false, &[None, None]), 1000);
        assert_eq!(idle_wait_ms(false, &[]), 1000);
        // Nearest armed timer wins; values above the cap are capped.
        assert_eq!(
            idle_wait_ms(
                false,
                &[Some(Duration::from_millis(350)), None, Some(Duration::from_millis(120))]
            ),
            120
        );
        assert_eq!(idle_wait_ms(false, &[Some(Duration::from_secs(8))]), 1000);
        // Overdue timers poll without blocking; sub-millisecond waits round up, not to 0.
        assert_eq!(idle_wait_ms(false, &[Some(Duration::ZERO)]), 0);
        assert_eq!(idle_wait_ms(false, &[Some(Duration::from_micros(300))]), 1);
    }

    /// Regression: the reply window got the message on its command line, readable by every
    /// local user through `ps` / `/proc/PID/cmdline`.
    #[test]
    fn reply_launch_keeps_message_off_the_command_line() {
        let note = crate::model::NotificationItem {
            id: "n-1".into(),
            device_id: "pixel-001".into(),
            app: "Chat".into(),
            title: "Олена".into(),
            text: "Секретний код 1234".into(),
            reply_id: Some("r-1".into()),
            timestamp: 0,
        };
        let (args, envs) = reply_launch_parts(&note, "r-1");
        assert_eq!(args, ["--reply", "pixel-001", "--reply-id", "r-1"]);
        let joined = args.join(" ");
        assert!(!joined.contains("Секретний") && !joined.contains("Олена"));
        assert!(envs.contains(&(crate::model::REPLY_ENV_TEXT, "Секретний код 1234".to_string())));
        assert!(envs.contains(&(crate::model::REPLY_ENV_TITLE, "Олена".to_string())));
        assert!(envs.contains(&(crate::model::REPLY_ENV_APP, "Chat".to_string())));
    }
}
