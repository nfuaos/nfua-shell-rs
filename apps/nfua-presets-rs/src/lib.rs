//! `nfua-presets-rs`: 1:1 native Rust Performance Presets — Split Arc Blades radial wheel +
//! "Start button & wheel" Configurator (Wheel & Start button tabs) + full CLI & engine parity.
//!
//! - Exact `nfua-presets` Split Arc Blades wheel (`R_IN=42`, `R_BLADE_IN=49`, `R_BLADE_OUT=136`,
//!   `R_RIM=143`, `R_OUT=150`, `POP_OUT=7`, `MARGIN=18`, `side=336` logical px) with 1-bit XShape,
//!   screen-under grab, and RAII `WheelGrabGuard` (keyboard + pointer).
//! - Exact 1:1 "Start button & wheel" Configurator (`1140×740` logical px, Dark + Light, MIT-SHM
//!   zero-flicker, drift-free `WindowGeomStore`, `CursorManager`, `WheelCoalescer`,
//!   `ClipboardManager`, `show_context_menu_with_expose`, F1 About via `dialogs::show_about_dialog`).
//! - Full CLI & config/state parity (`--list --json`, `--apply`, `--restore`, `--configure`,
//!   `--standalone`, `--wheel`, `--daemon`, `--sync-fps`, `--game-env`, `--acquire-session`,
//!   `--release-session`, `--recover`, `--status`, `--get`, `--set`, `--keys`, `--quit`) with
//!   strict `CLAUDE*` / automation dry-run safety gate.

mod configurator;
mod model;
mod typing;
mod wheel_render;

use std::env;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use configurator::{ConfigAction, ConfigTab, Configurator};
use model::{Ctx, Preset, APP, COLOUR_KEYS, VERSION};
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    self, create_popup_window, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE,
    XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing};
use nfua_common_rs::window_geom;
use serde_json::{json, Map, Value};
use wheel_render::{
    index_for_angle, render_wheel_into_surface, HoverTarget, WheelRenderOpts, OUTER_BOUND, R_IN,
    SIDE_LOGICAL,
};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, SK, SO};
use x11rb::protocol::xproto::{
    self, Allow, ConfigureWindowAux, ConnectionExt, EventMask, GrabMode, GrabStatus, ImageFormat,
    StackMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const CANCEL_AFTER_MS: u64 = 20_000;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_signals() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_signal as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_signal as *const () as usize as libc::sighandler_t,
        );
    }
}

fn socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_PRESETS_SERVER") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    ipc::socket_path(APP, false)
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "osd",
        KeySpec::bool(
            true,
            "show a short confirmation on screen after a preset is applied",
        ),
    );
    t.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "light", "dark"],
            "look of the editor: follow the apps setting, or light / dark",
        ),
    );
    t.insert(
        "auto_fps_sync",
        KeySpec::bool(
            false,
            "automatically sync Proton/DXVK/VKD3D/MangoHud FPS cap to display refresh rate (fps_cap=auto)",
        ),
    );
    let defs = model::default_presets();
    for &(key, pid) in COLOUR_KEYS {
        let def_hex = defs
            .iter()
            .find(|p| p.id == pid)
            .map(|p| p.colour.as_str())
            .unwrap_or("#38bdf8");
        t.insert(
            key,
            KeySpec::text(
                "",
                16,
                true,
                &format!("colour of {pid} on the wheel and Start logo glow; empty = {def_hex}"),
            ),
        );
    }
    t
}

fn read_theme_setting() -> String {
    config::read(&model::config_path())
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("follow")
        .to_string()
}

// ---------------------------------------------------------------------------
// RAII Grab Guard (Keyboard + Pointer — compile-time impossible to leak!)
// ---------------------------------------------------------------------------

struct WheelGrabGuard<'a> {
    conn: &'a RustConnection,
    kbd: bool,
    ptr: bool,
}

impl<'a> WheelGrabGuard<'a> {
    fn try_acquire(conn: &'a RustConnection, win: Window) -> Self {
        let mut g = Self {
            conn,
            kbd: false,
            ptr: false,
        };
        g.retry(win);
        g
    }

    fn retry(&mut self, win: Window) {
        if !self.kbd {
            if let Ok(ck) = self.conn.grab_keyboard(
                true,
                win,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            ) {
                if let Ok(rep) = ck.reply() {
                    self.kbd = rep.status == GrabStatus::SUCCESS;
                }
            }
        }
        if !self.ptr {
            let mask = EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION;
            if let Ok(ck) = self.conn.grab_pointer(
                true,
                win,
                mask,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            ) {
                if let Ok(rep) = ck.reply() {
                    self.ptr = rep.status == GrabStatus::SUCCESS;
                }
            }
        }
        let _ = self.conn.flush();
    }

    fn both_held(&self) -> bool {
        self.kbd && self.ptr
    }
}

impl Drop for WheelGrabGuard<'_> {
    fn drop(&mut self) {
        if self.kbd {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        }
        if self.ptr {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        }
        let _ = self
            .conn
            .allow_events(Allow::ASYNC_BOTH, x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
    }
}

fn apply_circular_xshape(conn: &RustConnection, win: Window, side: u16) {
    let Ok(pm) = conn.generate_id() else {
        return;
    };
    let Ok(gc) = conn.generate_id() else {
        return;
    };
    if conn.create_pixmap(1, pm, win, side, side).is_err() {
        return;
    }
    if conn
        .create_gc(gc, pm, &xproto::CreateGCAux::new().foreground(0))
        .is_err()
    {
        let _ = conn.free_pixmap(pm);
        return;
    }
    let _ = conn.poly_fill_rectangle(
        pm,
        gc,
        &[xproto::Rectangle {
            x: 0,
            y: 0,
            width: side,
            height: side,
        }],
    );
    let _ = conn.change_gc(gc, &xproto::ChangeGCAux::new().foreground(1));
    let _ = conn.poly_fill_arc(
        pm,
        gc,
        &[xproto::Arc {
            x: 0,
            y: 0,
            width: side,
            height: side,
            angle1: 0,
            angle2: 360 * 64,
        }],
    );
    let _ = shape::mask(conn, SO::SET, SK::BOUNDING, win, 0, 0, pm);
    let _ = conn.free_gc(gc);
    let _ = conn.free_pixmap(pm);
}

// ---------------------------------------------------------------------------
// Unified App / Daemon Event Loop (Wheel + Configurator)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitialMode {
    Daemon,
    Wheel,
    Editor(ConfigTab),
    StandaloneEditor(ConfigTab),
}

fn resolve_self_binary() -> PathBuf {
    let home_bin = paths::home_dir().join(".local/bin").join(APP);
    if home_bin.is_file() {
        return home_bin;
    }
    for dir in ["/usr/local/bin", "/usr/bin"] {
        let p = Path::new(dir).join(APP);
        if p.is_file() {
            return p;
        }
    }
    env::current_exe().unwrap_or_else(|_| PathBuf::from(APP))
}

fn spawn_apply_process(preset_id: &str, test_mode: bool) {
    if model::in_automation() || test_mode {
        return;
    }
    use std::os::unix::process::CommandExt;
    let bin = resolve_self_binary();
    let mut cmd = Command::new(&bin);
    if bin
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.starts_with("nfua-shell-bin"))
    {
        cmd.arg0(APP);
    }
    cmd.args(["--apply", preset_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(mut child) = cmd.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

fn run_app(initial: InitialMode) -> i32 {
    shm_surface::configure_glibc_allocator();
    install_signals();

    let is_standalone = matches!(initial, InitialMode::StandaloneEditor(_));
    let keep = matches!(initial, InitialMode::Daemon | InitialMode::Wheel);
    let sock = socket_path();

    let _lock = if is_standalone {
        None
    } else {
        match InstanceLock::acquire_app(APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                let word = match initial {
                    InitialMode::Wheel => "WHEEL".to_string(),
                    InitialMode::Editor(t) => format!("EDIT {}", t.as_str()),
                    InitialMode::Daemon => "PING".to_string(),
                    InitialMode::StandaloneEditor(_) => unreachable!(),
                };
                return match ipc::ask(&sock, &word, Duration::from_secs(5)) {
                    AskResult::Reply(_) => 0,
                    _ => 1,
                };
            }
            Err(e) => {
                eprintln!("{APP}: lock error: {e}");
                return 1;
            }
        }
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: X11 connect failed: {e}");
            return 75;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;

    let scale = detect_scale_strict(Some(&conn), screen_num);
    let side = (SIDE_LOGICAL * scale).round() as u32;
    let phys_keys = PhysicalKeys::from_connection(&conn);
    // Core key events then carry the active layout group (bits 13-14) for typed text.
    typing::enable_xkb_group_reporting(&conn);
    let keys = key_table();

    let (wheel_win, wheel_gc) = match create_popup_window(
        &conn,
        screen_num,
        0,
        0,
        side as u16,
        side as u16,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::POINTER_MOTION,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{APP}: create wheel window failed: {e}");
            return 1;
        }
    };
    apply_circular_xshape(&conn, wheel_win, side as u16);

    let mut server = if is_standalone {
        if env::var("NFUA_PRESETS_SERVER").is_ok_and(|s| !s.is_empty()) {
            LineServer::bind(&sock).ok().flatten()
        } else {
            None
        }
    } else {
        match LineServer::bind(&sock) {
            Ok(Some(s)) => Some(s),
            Ok(None) => return 0,
            Err(e) => {
                eprintln!("{APP}: bind socket failed: {e}");
                return 1;
            }
        }
    };

    let mut watcher = FileWatcher::new(&[
        paths::shell_file("theme.json"),
        paths::shell_file("fonts.json"),
        model::config_path(),
    ])
    .ok();

    let mut text_mode = match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    };
    let mut text_engine = TextEngine::new(None);
    if let Some(ref mut eng) = text_engine {
        eng.set_mode(text_mode);
    }
    let mut icon_loader = IconLoader::new();

    let mut wheel_surface = ShmSurface::new(&conn);
    let mut under_buf: Option<Vec<u8>> = None;
    let mut wheel_ctx = Ctx::new();
    let mut wheel_presets: Vec<Preset> = model::wheel_order(&model::load_presets().0);
    let mut active_id: Option<String> = model::read_state()
        .get("active")
        .and_then(Value::as_str)
        .map(String::from);
    let mut wheel_hover = HoverTarget::None;
    let mut wheel_shown = false;
    let mut wheel_shown_at: Option<Instant> = None;
    let mut wheel_paints: u64 = 0;
    let mut last_event: Option<(String, String)> = None;
    let mut grab_guard: Option<WheelGrabGuard<'_>> = None;
    let mut win_x: i32 = 0;
    let mut win_y: i32 = 0;

    let mut editor: Option<Configurator> = None;
    let started_at = Instant::now();

    let test_mode = env::var("NFUA_PRESETS_TEST").as_deref() == Ok("1")
        || env::var("NFUA_COMMON_RESTART_TEST")
            .map(|v| !v.is_empty())
            .unwrap_or(false);

    let open_or_raise_editor = |ed: &mut Option<Configurator>,
                                tab: ConfigTab,
                                conn: &RustConnection,
                                text: &mut Option<TextEngine>,
                                icons: &mut IconLoader| {
        if let Some(ref mut cfg) = ed {
            cfg.show_tab(tab);
            cfg.paint(conn, text, icons);
            window_geom::raise_and_activate(conn, root, cfg.win.window);
        } else {
            let th = read_theme_setting();
            match Configurator::open(conn, screen_num, text, icons, scale, tab, &th) {
                Ok(cfg) => {
                    window_geom::raise_and_activate(conn, root, cfg.win.window);
                    *ed = Some(cfg);
                }
                Err(e) => eprintln!("{APP}: configurator open failed: {e}"),
            }
        }
    };

    let render_popup_wheel = |surf: &mut ShmSurface,
                              text: &mut Option<TextEngine>,
                              icons: &mut IconLoader,
                              presets: &[Preset],
                              active: Option<&str>,
                              hover: HoverTarget,
                              under: Option<&[u8]>,
                              ctx: &mut Ctx| {
        let hz = ctx.refresh();
        let vrr = ctx.vrr_active();
        let opts = WheelRenderOpts {
            presets,
            active,
            hover,
            selected_id: None,
            under_bgra: under,
            bg_rgb: (24, 24, 28),
            light_preview: false,
            hz,
            vrr,
            target_side_px: side,
        };
        render_wheel_into_surface(surf, 0, 0, text, icons, &opts);
    };

    let show_wheel_fn = |surf: &mut ShmSurface,
                         text: &mut Option<TextEngine>,
                         icons: &mut IconLoader,
                         presets: &mut Vec<Preset>,
                         active_id: &mut Option<String>,
                         hover: &mut HoverTarget,
                         under_buf: &mut Option<Vec<u8>>,
                         win_x: &mut i32,
                         win_y: &mut i32,
                         shown: &mut bool,
                         shown_at: &mut Option<Instant>,
                         paints: &mut u64,
                         ctx: &mut Ctx| {
        *presets = model::wheel_order(&model::load_presets().0);
        *active_id = model::read_state()
            .get("active")
            .and_then(Value::as_str)
            .map(String::from);
        *hover = HoverTarget::None;
        let (px, py) = conn
            .query_pointer(root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (r.root_x as i32, r.root_y as i32))
            .unwrap_or((scr_w / 2, scr_h / 2));
        let half = (side as i32) / 2;
        *win_x = (px - half).clamp(0, (scr_w - side as i32).max(0));
        *win_y = (py - half).clamp(0, (scr_h - side as i32).max(0));

        *under_buf = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                root,
                *win_x as i16,
                *win_y as i16,
                side as u16,
                side as u16,
                !0,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.data)
            .filter(|d| d.len() == (side as usize) * (side as usize) * 4);

        surf.ensure_size(&conn, side, side);
        render_popup_wheel(
            surf,
            text,
            icons,
            presets,
            active_id.as_deref(),
            *hover,
            under_buf.as_deref(),
            ctx,
        );
        let _ = conn.configure_window(
            wheel_win,
            &ConfigureWindowAux::new()
                .x(*win_x)
                .y(*win_y)
                .width(side)
                .height(side)
                .stack_mode(StackMode::ABOVE),
        );
        if !*shown {
            let _ = conn.map_window(wheel_win);
            *shown = true;
        }
        let _ = surf.present(&conn, wheel_win, wheel_gc, depth);
        let _ = conn.flush();
        *paints += 1;
        *shown_at = Some(Instant::now());
    };

    let hide_wheel = |why: &str,
                      conn: &RustConnection,
                      surf: &mut ShmSurface,
                      under_buf: &mut Option<Vec<u8>>,
                      grab_guard: &mut Option<WheelGrabGuard<'_>>,
                      shown: &mut bool,
                      shown_at: &mut Option<Instant>,
                      last_event: &mut Option<(String, String)>| {
        grab_guard.take();
        if *shown {
            let _ = conn.unmap_window(wheel_win);
            let _ = conn.flush();
            *shown = false;
        }
        *shown_at = None;
        *under_buf = None;
        surf.release(conn);
        shm_surface::trim_heap();
        if !why.is_empty() {
            *last_event = Some(("cancelled".into(), why.into()));
        }
    };

    // Handle initial launch mode
    match initial {
        InitialMode::Wheel => {
            show_wheel_fn(
                &mut wheel_surface,
                &mut text_engine,
                &mut icon_loader,
                &mut wheel_presets,
                &mut active_id,
                &mut wheel_hover,
                &mut under_buf,
                &mut win_x,
                &mut win_y,
                &mut wheel_shown,
                &mut wheel_shown_at,
                &mut wheel_paints,
                &mut wheel_ctx,
            );
            grab_guard = Some(WheelGrabGuard::try_acquire(&conn, wheel_win));
        }
        InitialMode::Editor(t) | InitialMode::StandaloneEditor(t) => {
            open_or_raise_editor(&mut editor, t, &conn, &mut text_engine, &mut icon_loader);
        }
        InitialMode::Daemon => {}
    }

    let xfd = conn.stream().as_raw_fd();
    let sfd = server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);
    let ifd = watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);

    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        let mut need_wheel_repaint = false;
        let mut close_editor = false;
        let mut open_editor_tab: Option<ConfigTab> = None;

        let mut x_lost = false;
        loop {
            // A dead X connection keeps the fd readable forever; leave instead of spinning.
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    x_lost = true;
                    break;
                }
            };
            // Route Configurator window events first when target matches editor window
            let ed_win = editor.as_ref().map(|e| e.win.window);
            match &ev {
                Event::Expose(e) if Some(e.window) == ed_win => {
                    if e.count == 0 {
                        if let Some(ref mut ed) = editor {
                            ed.needs_repaint = true;
                        }
                    }
                    continue;
                }
                Event::ConfigureNotify(e) if Some(e.window) == ed_win => {
                    if let Some(ref mut ed) = editor {
                        ed.handle_configure(&conn, e.width as u32, e.height as u32);
                    }
                    continue;
                }
                Event::ClientMessage(e) if Some(e.window) == ed_win => {
                    if let Some(ref mut ed) = editor {
                        if matches!(
                            ed.handle_client_message(
                                &conn,
                                screen_num,
                                e,
                                &mut text_engine,
                                &mut icon_loader
                            ),
                            ConfigAction::Closed
                        ) {
                            close_editor = true;
                        }
                    }
                    continue;
                }
                Event::SelectionRequest(req) if Some(req.owner) == ed_win => {
                    if let Some(ref mut ed) = editor {
                        ed.handle_selection_request(&conn, req);
                    }
                    continue;
                }
                Event::SelectionClear(sc) if Some(sc.owner) == ed_win => {
                    if let Some(ref mut ed) = editor {
                        ed.handle_selection_clear(sc);
                    }
                    continue;
                }
                Event::MotionNotify(e) if Some(e.event) == ed_win && !wheel_shown => {
                    if let Some(ref mut ed) = editor {
                        ed.handle_motion(&conn, e);
                    }
                    continue;
                }
                Event::LeaveNotify(e) if Some(e.event) == ed_win && !wheel_shown => {
                    if let Some(ref mut ed) = editor {
                        ed.handle_leave(&conn);
                    }
                    continue;
                }
                Event::ButtonRelease(e) if Some(e.event) == ed_win && !wheel_shown => {
                    if let Some(ref mut ed) = editor {
                        ed.handle_button_release(e);
                    }
                    continue;
                }
                Event::ButtonPress(e) if Some(e.event) == ed_win && !wheel_shown => {
                    if let Some(ref mut ed) = editor {
                        match ed.handle_button_press(
                            &conn,
                            screen_num,
                            e,
                            &mut text_engine,
                            &mut icon_loader,
                        ) {
                            ConfigAction::Closed => close_editor = true,
                            ConfigAction::ApplyPreset(pr) => {
                                spawn_apply_process(&pr.id, test_mode);
                            }
                            ConfigAction::None => {}
                        }
                    }
                    continue;
                }
                Event::KeyPress(e) if Some(e.event) == ed_win && !wheel_shown => {
                    if let Some(ref mut ed) = editor {
                        match ed.handle_key_press(
                            &conn,
                            screen_num,
                            e,
                            &phys_keys,
                            &mut text_engine,
                            &mut icon_loader,
                        ) {
                            ConfigAction::Closed => close_editor = true,
                            ConfigAction::ApplyPreset(pr) => {
                                spawn_apply_process(&pr.id, test_mode);
                            }
                            ConfigAction::None => {}
                        }
                    }
                    continue;
                }
                _ => {}
            }

            if !wheel_shown {
                continue;
            }
            match ev {
                Event::Expose(e) if e.window == wheel_win && e.count == 0 => {
                    need_wheel_repaint = true;
                }
                Event::MotionNotify(e) => {
                    let cx = (side as f32) * 0.5;
                    let dx = (e.root_x as i32 - win_x) as f32 - cx;
                    let dy = (e.root_y as i32 - win_y) as f32 - cx;
                    let dist = (dx * dx + dy * dy).sqrt();
                    let new_h = if dist <= R_IN * scale {
                        HoverTarget::Centre
                    } else if dist <= (OUTER_BOUND + 150.0) * scale && !wheel_presets.is_empty() {
                        let ang = (-dy).atan2(dx).to_degrees().rem_euclid(360.0);
                        HoverTarget::Slice(index_for_angle(wheel_presets.len(), ang))
                    } else {
                        HoverTarget::None
                    };
                    if new_h != wheel_hover {
                        wheel_hover = new_h;
                        need_wheel_repaint = true;
                    }
                    wheel_shown_at = Some(Instant::now());
                }
                Event::ButtonPress(e) => {
                    if e.detail == 3 {
                        hide_wheel(
                            "right button",
                            &conn,
                            &mut wheel_surface,
                            &mut under_buf,
                            &mut grab_guard,
                            &mut wheel_shown,
                            &mut wheel_shown_at,
                            &mut last_event,
                        );
                        open_editor_tab = Some(ConfigTab::Wheel);
                    } else if e.detail == 1 || e.detail == 2 {
                        let cx = (side as f32) * 0.5;
                        let dx = (e.root_x as i32 - win_x) as f32 - cx;
                        let dy = (e.root_y as i32 - win_y) as f32 - cx;
                        let dist = (dx * dx + dy * dy).sqrt();
                        if dist <= R_IN * scale || dist > (OUTER_BOUND + 150.0) * scale {
                            hide_wheel(
                                if dist <= R_IN * scale { "centre" } else { "outside" },
                                &conn,
                                &mut wheel_surface,
                                &mut under_buf,
                                &mut grab_guard,
                                &mut wheel_shown,
                                &mut wheel_shown_at,
                                &mut last_event,
                            );
                        } else if !wheel_presets.is_empty() {
                            let ang = (-dy).atan2(dx).to_degrees().rem_euclid(360.0);
                            let idx = index_for_angle(wheel_presets.len(), ang);
                            if let Some(pr) = wheel_presets.get(idx).cloned() {
                                hide_wheel(
                                    "",
                                    &conn,
                                    &mut wheel_surface,
                                    &mut under_buf,
                                    &mut grab_guard,
                                    &mut wheel_shown,
                                    &mut wheel_shown_at,
                                    &mut last_event,
                                );
                                active_id = if pr.restore { None } else { Some(pr.id.clone()) };
                                last_event = Some(("chosen".into(), pr.id.clone()));
                                spawn_apply_process(&pr.id, test_mode);
                            }
                        }
                    }
                }
                Event::KeyPress(e) => {
                    let kc = e.detail;
                    if phys_keys.is_keycode(kc, XK_ESCAPE) {
                        hide_wheel(
                            "escape",
                            &conn,
                            &mut wheel_surface,
                            &mut under_buf,
                            &mut grab_guard,
                            &mut wheel_shown,
                            &mut wheel_shown_at,
                            &mut last_event,
                        );
                    } else if phys_keys.is_keycode(kc, XK_RIGHT)
                        || phys_keys.is_keycode(kc, XK_DOWN)
                        || phys_keys.is_keycode(kc, XK_TAB)
                    {
                        if !wheel_presets.is_empty() {
                            let next = match wheel_hover {
                                HoverTarget::Slice(i) => (i + 1) % wheel_presets.len(),
                                _ => 0,
                            };
                            wheel_hover = HoverTarget::Slice(next);
                            need_wheel_repaint = true;
                        }
                    } else if phys_keys.is_keycode(kc, XK_LEFT) || phys_keys.is_keycode(kc, XK_UP)
                    {
                        if !wheel_presets.is_empty() {
                            let next = match wheel_hover {
                                HoverTarget::Slice(i) => {
                                    (i + wheel_presets.len() - 1) % wheel_presets.len()
                                }
                                _ => wheel_presets.len() - 1,
                            };
                            wheel_hover = HoverTarget::Slice(next);
                            need_wheel_repaint = true;
                        }
                    } else if phys_keys.is_keycode(kc, XK_RETURN)
                        || phys_keys.is_keycode(kc, XK_SPACE)
                    {
                        if let HoverTarget::Slice(idx) = wheel_hover {
                            if let Some(pr) = wheel_presets.get(idx).cloned() {
                                hide_wheel(
                                    "",
                                    &conn,
                                    &mut wheel_surface,
                                    &mut under_buf,
                                    &mut grab_guard,
                                    &mut wheel_shown,
                                    &mut wheel_shown_at,
                                    &mut last_event,
                                );
                                active_id = if pr.restore { None } else { Some(pr.id.clone()) };
                                last_event = Some(("chosen".into(), pr.id.clone()));
                                spawn_apply_process(&pr.id, test_mode);
                            }
                        } else {
                            hide_wheel(
                                "centre",
                                &conn,
                                &mut wheel_surface,
                                &mut under_buf,
                                &mut grab_guard,
                                &mut wheel_shown,
                                &mut wheel_shown_at,
                                &mut last_event,
                            );
                        }
                    } else {
                        for d in 0..6u32 {
                            if phys_keys.is_keycode(kc, 0x0031 + d) {
                                if let Some(pr) = wheel_presets.get(d as usize).cloned() {
                                    hide_wheel(
                                        "",
                                        &conn,
                                        &mut wheel_surface,
                                        &mut under_buf,
                                        &mut grab_guard,
                                        &mut wheel_shown,
                                        &mut wheel_shown_at,
                                        &mut last_event,
                                    );
                                    active_id =
                                        if pr.restore { None } else { Some(pr.id.clone()) };
                                    last_event = Some(("chosen".into(), pr.id.clone()));
                                    spawn_apply_process(&pr.id, test_mode);
                                }
                                break;
                            }
                        }
                    }
                    wheel_shown_at = Some(Instant::now());
                }
                _ => {}
            }
        }
        if x_lost {
            eprintln!("{APP}: X connection lost, exiting");
            break;
        }

        if let Some(tab) = open_editor_tab {
            open_or_raise_editor(&mut editor, tab, &conn, &mut text_engine, &mut icon_loader);
        }

        if close_editor {
            if let Some(ed) = editor.take() {
                ed.destroy(&conn);
                shm_surface::trim_heap();
            }
            if !keep {
                break;
            }
        }

        if wheel_shown {
            if let Some(t) = wheel_shown_at {
                if t.elapsed() >= Duration::from_millis(CANCEL_AFTER_MS) {
                    hide_wheel(
                        "timeout",
                        &conn,
                        &mut wheel_surface,
                        &mut under_buf,
                        &mut grab_guard,
                        &mut wheel_shown,
                        &mut wheel_shown_at,
                        &mut last_event,
                    );
                }
            }
            if let Some(ref mut g) = grab_guard {
                if !g.both_held() {
                    g.retry(wheel_win);
                }
            }
        }

        // Socket commands
        let mut quit_after = false;
        let mut theme_reloaded: Option<String> = None;
        if let Some(ref mut srv) = server {
            let _ = srv.poll_once(|line, _peer| {
                let trimmed = line.trim();
                let ed_visible = editor.is_some();
                let ed_status = editor
                    .as_ref()
                    .map(|e| e.status_json())
                    .unwrap_or(Value::Null);
                if let Some(r) = cli::serve_hook(
                    trimmed,
                    &keys,
                    || keys.effective(&config::read(&model::config_path())),
                    |k, v| {
                        let mut obj = Map::new();
                        obj.insert(k.to_string(), v.clone());
                        config::merge_write(&model::config_path(), &obj, &[], true)
                            .map(|_| ())
                            .map_err(|e| e.to_string())?;
                        if k == "theme" {
                            theme_reloaded = Some(v.as_str().unwrap_or("follow").to_string());
                        }
                        Ok(())
                    },
                    || {
                        let mut st = Map::new();
                        st.insert("visible".into(), json!(ed_visible));
                        st.insert(
                            "wheel".into(),
                            json!({
                                "visible": wheel_shown,
                                "presets": wheel_presets.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
                                "paints": wheel_paints,
                                "grab_keyboard": grab_guard.as_ref().is_some_and(|g| g.kbd),
                                "grab_mouse": grab_guard.as_ref().is_some_and(|g| g.ptr),
                                "last": last_event.as_ref().map(|(a, b)| json!([a, b])),
                            }),
                        );
                        st.insert("editor".into(), ed_status.clone());
                        st.insert("keep".into(), json!(keep));
                        st.insert("active".into(), json!(active_id));
                        let disk_st = model::read_state();
                        st.insert(
                            "snapshot".into(),
                            json!(disk_st.get("snapshot").is_some_and(|v| !v.is_null())),
                        );
                        st.insert("scale".into(), json!(scale));
                        st.insert(
                            "uptime_s".into(),
                            json!((started_at.elapsed().as_secs_f64() * 10.0).round() / 10.0),
                        );
                        st
                    },
                ) {
                    return Some(r);
                }

                let mut parts = trimmed.splitn(2, ' ');
                let verb = parts.next().unwrap_or("");
                let rest = parts.next().unwrap_or("").trim();
                match verb {
                    "PING" => Some("OK".into()),
                    "WHEEL" => {
                        show_wheel_fn(
                            &mut wheel_surface,
                            &mut text_engine,
                            &mut icon_loader,
                            &mut wheel_presets,
                            &mut active_id,
                            &mut wheel_hover,
                            &mut under_buf,
                            &mut win_x,
                            &mut win_y,
                            &mut wheel_shown,
                            &mut wheel_shown_at,
                            &mut wheel_paints,
                            &mut wheel_ctx,
                        );
                        grab_guard = Some(WheelGrabGuard::try_acquire(&conn, wheel_win));
                        Some("OK".into())
                    }
                    "EDIT" => {
                        let tab = ConfigTab::from_str_opt(rest);
                        open_or_raise_editor(
                            &mut editor,
                            tab,
                            &conn,
                            &mut text_engine,
                            &mut icon_loader,
                        );
                        Some("OK".into())
                    }
                    "CLOSE-EDITOR" => {
                        if let Some(mut ed) = editor.take() {
                            ed.quiet_close = true;
                            ed.destroy(&conn);
                            shm_surface::trim_heap();
                        }
                        if !keep {
                            quit_after = true;
                        }
                        Some("OK".into())
                    }
                    "CANCEL" => {
                        hide_wheel(
                            "asked",
                            &conn,
                            &mut wheel_surface,
                            &mut under_buf,
                            &mut grab_guard,
                            &mut wheel_shown,
                            &mut wheel_shown_at,
                            &mut last_event,
                        );
                        Some("OK".into())
                    }
                    "QUIT" => {
                        hide_wheel(
                            "quit",
                            &conn,
                            &mut wheel_surface,
                            &mut under_buf,
                            &mut grab_guard,
                            &mut wheel_shown,
                            &mut wheel_shown_at,
                            &mut last_event,
                        );
                        if let Some(mut ed) = editor.take() {
                            ed.quiet_close = true;
                            ed.destroy(&conn);
                        }
                        quit_after = true;
                        Some("OK".into())
                    }
                    "SHOT" if test_mode && !rest.is_empty() => {
                        let out = if wheel_shown && wheel_surface.is_allocated() {
                            wheel_surface.save_png(Path::new(rest))
                        } else if let Some(ref ed) = editor {
                            ed.surface.save_png(Path::new(rest))
                        } else {
                            Err("nothing visible to capture".into())
                        };
                        match out {
                            Ok(()) => Some("OK".into()),
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    }
                    _ => Some("ERR unknown command".into()),
                }
            });
        }

        if quit_after {
            break;
        }
        if let Some(th) = theme_reloaded {
            if let Some(ref mut ed) = editor {
                ed.update_theme(&th);
            }
        }

        // Theme / font / config hot-reload
        if let Some(ref mut w) = watcher {
            if !w.drain_changes().is_empty() {
                let new_mode = match theme::font_smoothing() {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                };
                if new_mode != text_mode {
                    text_mode = new_mode;
                    if let Some(ref mut eng) = text_engine {
                        eng.set_mode(new_mode);
                    }
                }
                if let Some(ref mut ed) = editor {
                    ed.update_theme(&read_theme_setting());
                }
                if wheel_shown {
                    need_wheel_repaint = true;
                }
            }
        }

        if let Some(ref mut ed) = editor {
            ed.tick_animation();
            if ed.needs_repaint {
                ed.paint(&conn, &mut text_engine, &mut icon_loader);
            }
        }

        if need_wheel_repaint && wheel_shown {
            render_popup_wheel(
                &mut wheel_surface,
                &mut text_engine,
                &mut icon_loader,
                &wheel_presets,
                active_id.as_deref(),
                wheel_hover,
                under_buf.as_deref(),
                &mut wheel_ctx,
            );
            let _ = wheel_surface.present(&conn, wheel_win, wheel_gc, depth);
            let _ = conn.flush();
            wheel_paints += 1;
        }

        // Zero idle wakeups when hidden & not animating (include connected IPC client fds!).
        let anim_active = editor.as_ref().is_some_and(Configurator::is_animated);
        let timeout_ms = if wheel_shown || anim_active { 40 } else { -1 };
        let mut pfds = Vec::with_capacity(8);
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        if sfd >= 0 {
            pfds.push(libc::pollfd {
                fd: sfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if ifd >= 0 {
            pfds.push(libc::pollfd {
                fd: ifd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = server {
            for cfd in srv.client_fds() {
                pfds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
    }

    hide_wheel(
        "quit",
        &conn,
        &mut wheel_surface,
        &mut under_buf,
        &mut grab_guard,
        &mut wheel_shown,
        &mut wheel_shown_at,
        &mut last_event,
    );
    if let Some(ed) = editor.take() {
        ed.destroy(&conn);
    }
    let _ = conn.destroy_window(wheel_win);
    let _ = conn.free_gc(wheel_gc);
    let _ = conn.flush();
    0
}

// ---------------------------------------------------------------------------
// CLI Entrypoint (100% 1:1 with nfua-presets/run.py)
// ---------------------------------------------------------------------------

fn fail(msg: &str, rc: i32) -> i32 {
    eprintln!("{APP}: {msg}");
    rc
}

fn cmd_list(as_json: bool) -> i32 {
    let (items, err) = model::load_presets();
    let mut ctx = Ctx::new();
    let state = model::read_state();
    let active = state.get("active").and_then(Value::as_str).map(String::from);
    let snap = state.get("snapshot").and_then(Value::as_object).map(|sn| {
        let mut fkeys: Vec<&str> = sn
            .get("files")
            .and_then(Value::as_object)
            .map(|m| m.keys().map(String::as_str).collect())
            .unwrap_or_default();
        fkeys.sort_unstable();
        json!({
            "taken_at": sn.get("taken_at"),
            "files": fkeys,
            "commands": sn.get("commands").cloned().unwrap_or_else(|| json!({})),
        })
    });
    let mut now_map = Map::new();
    for k in ["gamemode", "power_plan", "gpu_watts", "compositor"] {
        now_map.insert(k.into(), model::lever_now(k, &ctx));
    }
    let hz = ctx.refresh();
    let vrr = ctx.vrr_active();
    let mut presets_out = Vec::with_capacity(items.len());
    for (i, p) in items.iter().enumerate() {
        let pl = model::plan_preset(p, &mut ctx, &state);
        let mut obj = p.to_json();
        if let Some(m) = obj.as_object_mut() {
            m.insert("number".into(), json!(i + 1));
            m.insert(
                "summary".into(),
                json!(model::short_summary(p, hz, vrr)),
            );
            m.insert("plan".into(), pl["steps"].clone());
            m.insert("refused".into(), pl.get("refused").cloned().unwrap_or(Value::Null));
        }
        presets_out.push(obj);
    }
    let out = json!({
        "presets": presets_out,
        "active": active,
        "error": err,
        "may_apply": !model::in_automation_env(&ctx.env),
        "snapshot": snap,
        "now": now_map,
    });
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&out).unwrap_or_default()
        );
        return 0;
    }
    if let Some(arr) = out["presets"].as_array() {
        for p in arr {
            let pid = p["id"].as_str().unwrap_or("");
            let mark = if active.as_deref() == Some(pid) { "*" } else { " " };
            let num = p["number"].as_u64().unwrap_or(0);
            let name = p["name"].as_str().unwrap_or("");
            let rest_note = if p["restore"].as_bool() == Some(true) {
                "  (puts back the saved settings)"
            } else {
                ""
            };
            println!("{mark} {num}  {name}{rest_note}");
            if let Some(steps) = p["plan"].as_array() {
                for s in steps {
                    let title = s["title"].as_str().unwrap_or("");
                    let txt = s["text"].as_str().unwrap_or("");
                    println!("      {title}: {txt}");
                }
            }
        }
    }
    if let Some(e) = err {
        println!("settings file: {e} (the defaults are shown)");
    }
    0
}

fn cmd_apply(name: &str, plan_only: bool, quiet: bool, force: bool) -> i32 {
    let (items, _err) = model::load_presets();
    let Some(p) = model::find_preset(&items, name).cloned() else {
        let names: Vec<&str> = items.iter().map(|x| x.name.as_str()).collect();
        return fail(
            &format!("no preset {name:?} (one of: {})", names.join(", ")),
            2,
        );
    };
    let mut ctx = Ctx::new();
    let state = model::read_state();
    if plan_only {
        let pl = model::plan_preset(&p, &mut ctx, &state);
        println!("{}", serde_json::to_string_pretty(&pl).unwrap_or_default());
        return 0;
    }
    if let Some(why) = model::gate(Some(&ctx.env)) {
        return fail(why, 1);
    }
    let mut res = model::apply_preset(&p, &mut ctx, &items, force);
    let osd_enabled = config::read(&model::config_path())
        .get("osd")
        .and_then(Value::as_bool)
        != Some(false);
    let shown = if !quiet && osd_enabled {
        let line = if res["ok"].as_bool() == Some(true) {
            "Applied".to_string()
        } else {
            res["refused"]
                .as_str()
                .unwrap_or("Applied with warnings")
                .to_string()
        };
        model::show_feedback(&ctx, &p.name, &line)
    } else {
        "none"
    };
    if let Some(obj) = res.as_object_mut() {
        obj.insert("shown".into(), json!(shown));
    }
    println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
    if res["ok"].as_bool() == Some(true) {
        0
    } else {
        1
    }
}

fn cmd_restart(sock: &Path) -> i32 {
    if let Some(why) = model::gate(None) {
        return fail(why, 1);
    }
    // Ask running resident daemon to quit cleanly.
    let _ = ipc::ask(sock, "QUIT", Duration::from_secs(2));
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        if matches!(
            ipc::ask(sock, "PING", Duration::from_millis(200)),
            AskResult::NoServer
        ) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let exe = resolve_self_binary().to_string_lossy().to_string();
    let st = Command::new("systemd-run")
        .args([
            "--user",
            "--collect",
            "--unit=nfua-presets-wheel",
            "--description=Performance presets (wheel)",
            "--property=Restart=on-failure",
            "--",
            &exe,
            "--daemon",
        ])
        .stdin(Stdio::null())
        .status();
    match st {
        Ok(s) if s.success() => {
            let dl2 = Instant::now() + Duration::from_secs(5);
            while Instant::now() < dl2 {
                if matches!(
                    ipc::ask(sock, "PING", Duration::from_millis(250)),
                    AskResult::Reply(_)
                ) {
                    println!("restarted nfua-presets-wheel");
                    return 0;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            println!("started nfua-presets-wheel");
            0
        }
        Ok(s) => fail(&format!("systemd-run exited with {s}"), 1),
        Err(e) => fail(&format!("failed to restart wheel daemon: {e}"), 1),
    }
}

fn cmd_logo_patterns(as_json: bool) -> i32 {
    let (data, _err) = model::load_logo_patterns();
    let mut all = Vec::with_capacity(data.builtins.len() + data.patterns.len());
    for p in data.builtins.iter().chain(data.patterns.iter()) {
        let mut obj = p.to_json();
        if let Some(m) = obj.as_object_mut() {
            m.insert("id".into(), json!(p.id));
            m.insert("builtin".into(), json!(p.builtin));
        }
        all.push(obj);
    }
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&all).unwrap_or_default()
        );
    } else {
        for p in data.builtins.iter().chain(data.patterns.iter()) {
            let tag = if p.builtin { "[builtin]" } else { "[custom] " };
            println!("{tag} {:<24} {}", p.id, p.name);
        }
    }
    0
}

fn cmd_logo_check(path_str: &str) -> i32 {
    let txt = match std::fs::read_to_string(path_str) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{path_str}: {e}");
            return 1;
        }
    };
    let val: Value = match serde_json::from_str(&txt) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{path_str}: invalid JSON: {e}");
            return 1;
        }
    };
    match model::validate_logo_patterns_value(&val) {
        Ok((pats, rules)) => {
            println!("ok: {pats} patterns, {rules} rules");
            0
        }
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            1
        }
    }
}

fn cmd_logo_render(args: &[String]) -> i32 {
    if args.is_empty() || args[0].starts_with("--") {
        return fail(
            "usage: nfua-presets --logo-render PATTERN.json --size N --scale S --look dark|light --out FILE.png [--button --style classic|modern --bar-size small|normal|large] [--phase 0..1]",
            2,
        );
    }
    let opt = |flag: &str| -> Option<&str> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
    };
    let pat = match model::load_single_logo_pattern(&args[0]) {
        Ok(p) => p,
        Err(e) => return fail(&e, 1),
    };
    let button = args.iter().any(|a| a == "--button");
    let size: u32 = match opt("--size") {
        Some(s) => match s.parse() {
            Ok(n) => n,
            Err(_) => return fail("--size must be a whole number", 2),
        },
        None => 0,
    };
    let scale: f32 = match opt("--scale").unwrap_or("1").parse() {
        Ok(v) if (1.0..=4.0).contains(&v) => v,
        _ => return fail("--scale must be between 1 and 4", 2),
    };
    let phase: f32 = match opt("--phase").unwrap_or("0").parse() {
        Ok(v) if (0.0..=1.0).contains(&v) => v,
        _ => return fail("--phase must be between 0 and 1", 2),
    };
    let look = opt("--look").unwrap_or("dark");
    let style = opt("--style").unwrap_or("classic");
    let bar_size = opt("--bar-size").unwrap_or("normal");
    let Some(out_path) = opt("--out") else {
        return fail("--logo-render requires --out FILE.png", 2);
    };
    if !matches!(look, "dark" | "light")
        || !matches!(style, "classic" | "modern")
        || !matches!(bar_size, "small" | "normal" | "large")
        || (size != 0 && !(8..=64).contains(&size))
        || (size == 0 && !button)
    {
        return fail("invalid --logo-render options", 2);
    }
    let light_bar = look == "light";
    let (rgba, w, h) = wheel_render::render_logo_rgba(
        &pat,
        size,
        scale,
        light_bar,
        button,
        style,
        bar_size,
        phase,
        "outline",
        (0x00, 0x78, 0xd7),
    );
    if let Some(parent) = Path::new(out_path).parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let file = match std::fs::File::create(out_path) {
        Ok(f) => f,
        Err(e) => return fail(&format!("cannot create {out_path}: {e}"), 1),
    };
    let mut enc = png::Encoder::new(io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = match enc.write_header() {
        Ok(wr) => wr,
        Err(e) => return fail(&format!("png header error: {e}"), 1),
    };
    if let Err(e) = writer.write_image_data(&rgba) {
        return fail(&format!("png write error: {e}"), 1);
    }
    println!("{w}x{h}");
    0
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let sock = socket_path();

    if args.is_empty() {
        match ipc::ask(&sock, "EDIT", Duration::from_secs(3)) {
            AskResult::Reply(_) => std::process::exit(0),
            AskResult::NoReply => std::process::exit(fail("the running copy does not answer", 1)),
            AskResult::NoServer => {
                std::process::exit(run_app(InitialMode::Editor(ConfigTab::Wheel)));
            }
        }
    }

    let a0 = args[0].as_str();
    match a0 {
        "--version" | "-V" => {
            println!("{VERSION}");
            std::process::exit(0);
        }
        "-h" | "--help" => {
            println!(
                "Performance Presets (NFUA OS): Split Arc Blades radial wheel & Start button configurator.\n\
                 usage: nfua-presets [--configure [wheel|start] | --standalone [wheel|start] | --wheel | --daemon | --restart |\n\
                        --list [--json] | --apply NAME [--plan] [--quiet] [--force] | --restore [--plan] [--quiet] |\n\
                        --sync-fps [HZ] [--plan] [--force] | --game-env [--json] |\n\
                        --logo-patterns [--json] | --logo-check FILE | --logo-render PATTERN.json --size N --scale S --look dark|light --out FILE.png |\n\
                        --acquire-session ID PID [PRESET] | --release-session ID | --recover |\n\
                        --status | --get KEY | --set KEY=VALUE | --keys [--json] | --quit | --version]"
            );
            std::process::exit(0);
        }
        _ => {}
    }

    if a0 == "--set" {
        if let Some(why) = model::gate(None) {
            std::process::exit(fail(why, 1));
        }
    }

    let keys = key_table();
    if matches!(a0, "--status" | "--get" | "--set" | "--keys") {
        let mut out = io::stdout();
        let mut err = io::stderr();
        let rc = cli::run_hooks(
            &args,
            APP,
            &keys,
            Some(&sock),
            &model::config_path(),
            true,
            || {
                let mut m = Map::new();
                let st = model::read_state();
                m.insert("visible".into(), json!(false));
                m.insert("wheel".into(), json!(false));
                m.insert("active".into(), st.get("active").cloned().unwrap_or(Value::Null));
                m.insert(
                    "snapshot".into(),
                    json!(st.get("snapshot").is_some_and(|v| !v.is_null())),
                );
                m
            },
            || ipc::lock_pid(APP),
            &mut out,
            &mut err,
        )
        .unwrap_or(2);
        std::process::exit(rc);
    }

    let rc = match a0 {
        "--daemon" => {
            if matches!(
                ipc::ask(&sock, "PING", Duration::from_millis(500)),
                AskResult::Reply(_)
            ) {
                0
            } else {
                run_app(InitialMode::Daemon)
            }
        }
        "--wheel" => match ipc::ask(&sock, "WHEEL", Duration::from_secs(3)) {
            AskResult::Reply(_) => 0,
            AskResult::NoReply => fail("the running copy does not answer", 1),
            AskResult::NoServer => run_app(InitialMode::Wheel),
        },
        "--configure" => {
            let tab_s = args.get(1).map(String::as_str).unwrap_or("wheel");
            if tab_s != "wheel" && tab_s != "start" {
                fail("--configure wheel or --configure start", 2)
            } else {
                let tab = ConfigTab::from_str_opt(tab_s);
                match ipc::ask(&sock, &format!("EDIT {tab_s}"), Duration::from_secs(3)) {
                    AskResult::Reply(_) => 0,
                    AskResult::NoReply => fail("the running copy does not answer", 1),
                    AskResult::NoServer => run_app(InitialMode::Editor(tab)),
                }
            }
        }
        "--standalone" => {
            let tab_s = args.get(1).map(String::as_str).unwrap_or("wheel");
            run_app(InitialMode::StandaloneEditor(ConfigTab::from_str_opt(tab_s)))
        }
        "--quit" => match ipc::ask(&sock, "QUIT", Duration::from_secs(3)) {
            AskResult::Reply(_) => 0,
            _ => 1,
        },
        "--list" => cmd_list(args.iter().skip(1).any(|a| a == "--json")),
        "--apply" => {
            let rest: Vec<&str> = args
                .iter()
                .skip(1)
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect();
            if rest.len() != 1 {
                fail("--apply needs one preset name", 2)
            } else {
                cmd_apply(
                    rest[0],
                    args.iter().any(|a| a == "--plan"),
                    args.iter().any(|a| a == "--quiet"),
                    args.iter().any(|a| a == "--force"),
                )
            }
        }
        "--restore" => {
            let (items, _) = model::load_presets();
            if let Some(p) = items.iter().find(|x| x.restore) {
                cmd_apply(
                    &p.id,
                    args.iter().any(|a| a == "--plan"),
                    args.iter().any(|a| a == "--quiet"),
                    args.iter().any(|a| a == "--force"),
                )
            } else {
                fail("no preset puts back the saved settings", 1)
            }
        }
        "--restart" => cmd_restart(&sock),
        "--logo-patterns" => cmd_logo_patterns(args.iter().skip(1).any(|a| a == "--json")),
        "--logo-check" => match args.get(1) {
            Some(p) => cmd_logo_check(p),
            None => fail("usage: nfua-presets --logo-check FILE", 2),
        },
        "--logo-render" => cmd_logo_render(&args[1..]),
        "--sync-fps" => {
            let plan_only = args.iter().any(|a| a == "--plan");
            let force = args.iter().any(|a| a == "--force");
            let rest: Vec<&str> = args
                .iter()
                .skip(1)
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect();
            if rest.len() > 1 {
                fail("--sync-fps takes at most one refresh rate in Hz", 2)
            } else {
                let mut ctx = Ctx::new();
                let res = model::sync_fps_to_hz(rest.first().copied(), &mut ctx, plan_only, force);
                println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
                if res["ok"].as_bool() == Some(true) { 0 } else { 1 }
            }
        }
        "--game-env" => {
            let mut ctx = Ctx::new();
            let st = model::read_state();
            let map = model::game_env(&mut ctx, &st);
            if args.iter().any(|a| a == "--json") {
                println!("{}", serde_json::to_string_pretty(&map).unwrap_or_default());
            } else {
                for (k, v) in map {
                    println!("{k}={v}");
                }
            }
            0
        }
        "--acquire-session" => {
            let rest: Vec<&str> = args
                .iter()
                .skip(1)
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect();
            if rest.len() != 2 && rest.len() != 3 {
                fail("--acquire-session needs SESSION_ID PID [PRESET]", 2)
            } else if let Some(why) = model::gate(None) {
                fail(why, 1)
            } else if let Ok(pid) = rest[1].parse::<i64>() {
                let proc_root = env::var("NFUA_PRESETS_PROC").unwrap_or_else(|_| "/proc".into());
                match model::acquire_session(rest[0], pid, rest.get(2).copied(), &proc_root) {
                    Ok(sessions) => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({"ok": true, "active_sessions": sessions}))
                                .unwrap_or_default()
                        );
                        0
                    }
                    Err(e) => fail(&e, 1),
                }
            } else {
                fail("--acquire-session PID must be an integer", 2)
            }
        }
        "--release-session" => {
            let rest: Vec<&str> = args
                .iter()
                .skip(1)
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect();
            if rest.len() != 1 {
                fail("--release-session needs SESSION_ID", 2)
            } else if let Some(why) = model::gate(None) {
                fail(why, 1)
            } else {
                let proc_root = env::var("NFUA_PRESETS_PROC").unwrap_or_else(|_| "/proc".into());
                match model::release_session(rest[0], &proc_root) {
                    Ok(sessions) => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": true, "remaining": sessions.len(), "active_sessions": sessions
                            }))
                            .unwrap_or_default()
                        );
                        0
                    }
                    Err(e) => fail(&e, 1),
                }
            }
        }
        "--recover" => {
            let mut ctx = Ctx::new();
            let (items, _) = model::load_presets();
            let res = model::recover(&mut ctx, &items);
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
            if res["ok"].as_bool() == Some(true) { 0 } else { 1 }
        }
        other => fail(&format!("unknown option {other} (see --help)"), 2),
    };
    std::process::exit(rc);
}
