//! `nfua-network-agent-rs`: 1:1 NFUA OS Wi-Fi / Network Tray Flyout & NetworkManager Secret Agent.
//!
//! Combines:
//! - Bottom-right Network / Wi-Fi / VPN tray flyout (`--toggle` / `--show` / `--standalone`),
//!   1:1 with `nfua-taskbar/net.py` + `nfua-network/nfua_network/ui/wifiui.py`.
//! - Resident `org.freedesktop.NetworkManager.SecretAgent` D-Bus daemon (`GetSecrets`,
//!   `CancelGetSecrets`, `SaveSecrets`, `DeleteSecrets` at `/org/freedesktop/NetworkManager/SecretAgent`),
//!   1:1 with `nfua-network/nfua_network/agent.py` + `ui/agentui.py`.
//! - `< 5 MB` hidden idle RSS (lazy FreeType init + immediate SHM detach & `malloc_trim(0)` on hide),
//!   `< 10 ms` popup paint, zero-flicker MIT-SHM, RAII X11 grabs, zeroized passphrases.

mod flyout;
mod icons;
mod nm_dbus;
mod secret_modal;
mod state;

use std::env;
use std::fs;
use std::io::BufWriter;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, create_popup_window, detect_scale_strict, PhysicalKeys, ShmSurface,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;
use nfua_common_rs::x11::{KeyboardGrabGuard, PointerGrabGuard};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, EventMask, KeyButMask, StackMode,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::flyout::{FlyoutView, RightClickTarget};
use crate::nm_dbus::{execute_action, is_fenced, read_live_nm_state, spawn_agent_thread, NetAction, SecretQueue, AGENT_IDENTIFIER};
use crate::secret_modal::{ModalOutcome, SecretModalView};
use crate::state::{NetState, SecretReply, SecretReq};

const APP: &str = "nfua-network-agent";

static STOP: AtomicBool = AtomicBool::new(false);
static WAKE_W_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    let fd = WAKE_W_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = [1u8];
        unsafe {
            libc::write(fd, b.as_ptr() as *const libc::c_void, 1);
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
    if let Ok(s) = env::var("NFUA_NET_AGENT_SERVER") {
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

fn config_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("network-agent")
        .join("config.json")
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "remember_secrets",
        KeySpec::bool(true, "Store agent-owned secrets in keyring"),
    );
    t.insert(
        "timeout_sec",
        KeySpec::int(90, 15, 300, "Passphrase dialog timeout"),
    );
    t.insert(
        "autoconnect_default",
        KeySpec::bool(true, "Default Connect automatically state for new Wi-Fi networks"),
    );
    t
}

fn save_surface_png(surf: &ShmSurface, path: &Path) -> Result<(), String> {
    let w = surf.width();
    let h = surf.height();
    if w == 0 || h == 0 {
        return Err("empty surface".into());
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let src = surf.pixels();
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    for (s, d) in src.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
    }
    writer.write_image_data(&rgba).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveView {
    Hidden,
    Flyout,
    SecretModal,
}

impl ActiveView {
    fn as_str(self) -> &'static str {
        match self {
            Self::Hidden => "hidden",
            Self::Flyout => "flyout",
            Self::SecretModal => "secret",
        }
    }
}

struct RuntimeOpts {
    standalone: bool,
    dry_run: bool,
    test_mode: bool,
    theme_override: Option<bool>,
    shot_path: Option<PathBuf>,
    select_row: Option<String>,
    ask_password: Option<String>,
    mock_secret: Option<(String, bool)>,
    mock_vpn: Option<(String, String, bool)>,
    long_list: bool,
    auto_exit_ms: Option<u64>,
}

fn ensure_text_engine(eng: &mut Option<TextEngine>) {
    let mode = match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    };
    if eng.is_none() {
        *eng = TextEngine::new(None);
    }
    if let Some(ref mut te) = eng {
        te.set_mode(mode);
    }
}

fn workarea_rect(conn: &RustConnection, screen_num: usize, scale: f32) -> (i32, i32, i32, i32) {
    let screen = &conn.setup().roots[screen_num];
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;
    // Clamp a full-screen probe to read `_NET_WORKAREA` cleanly via `window_geom`
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
        conn,
        screen_num,
        0,
        0,
        scr_w as u32,
        scr_h as u32,
        100,
        100,
    );
    let mut h = wh as i32;
    // On bare Xvfb without a taskbar strut, reserve 46 logical px bottom margin like the real desktop
    if wy == 0 && h == scr_h {
        let bar_h = (46.0 * scale).round() as i32;
        h = (scr_h - bar_h).max(200);
    }
    (wx, wy, ww as i32, h)
}

fn run_loop(opts: RuntimeOpts) -> i32 {
    shm_surface::configure_glibc_allocator();
    install_signals();

    let fenced = is_fenced(opts.test_mode, opts.dry_run);
    let sock = socket_path();

    let _lock = if !opts.standalone {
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

    let mut server = if !opts.standalone {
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
    let depth = screen.root_depth;
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mut pkeys: Option<PhysicalKeys> = None;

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
            eprintln!("{APP}: popup window failed: {e}");
            return 1;
        }
    };
    let _ = conn.flush();

    let mut pipe_fds = [-1i32; 2];
    unsafe {
        libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let wake_r = pipe_fds[0];
    let wake_w = pipe_fds[1];
    WAKE_W_FD.store(wake_w, Ordering::Relaxed);

    let queue = Arc::new(Mutex::new(SecretQueue {
        wake_fd: wake_w,
        ..Default::default()
    }));
    let dbus_ready = Arc::new(AtomicBool::new(false));
    if !opts.standalone {
        spawn_agent_thread(Arc::clone(&queue), Arc::clone(&dbus_ready), &STOP, fenced);
    }

    let keys = key_table();
    let mut surface = ShmSurface::new(&conn);
    let mut text_engine: Option<TextEngine> = None;
    // Lazily initialized on first show so hidden startup RSS stays strictly < 5 MB!
    let mut cursors: Option<CursorManager> = None;
    let mut kb_grab: Option<KeyboardGrabGuard<'_, RustConnection>> = None;
    let mut ptr_grab: Option<PointerGrabGuard<'_, RustConnection>> = None;

    let mut net_state = if fenced {
        if opts.long_list {
            NetState::mock_long_fixture()
        } else {
            NetState::mock_fixture()
        }
    } else {
        NetState::default()
    };

    let mut flyout = FlyoutView::new();
    let mut modal: Option<SecretModalView> = None;
    let mut active_view = ActiveView::Hidden;
    let mut win_x = 0i32;
    let mut win_y = 0i32;
    let mut win_w = 1u32;
    let mut win_h = 1u32;
    let mut open_ms = 0.0_f64;
    let mut requests_handled = 0u64;
    let mut theme_override = opts.theme_override;

    // Trim allocator immediately so hidden startup RSS stays strictly < 5 MB
    shm_surface::trim_heap();

    let hide_all = |conn: &RustConnection,
                    surface: &mut ShmSurface,
                    kb_grab: &mut Option<KeyboardGrabGuard<'_, RustConnection>>,
                    ptr_grab: &mut Option<PointerGrabGuard<'_, RustConnection>>,
                    cursors: &mut Option<CursorManager>,
                    flyout: &mut FlyoutView,
                    modal: &mut Option<SecretModalView>,
                    active_view: &mut ActiveView,
                    cancel_modal_reason: Option<SecretReply>,
                    queue: &Arc<Mutex<SecretQueue>>| {
        kb_grab.take();
        ptr_grab.take();
        if let Some(ref mut cm) = cursors {
            cm.set(conn, win, CursorKind::Arrow);
        }
        if *active_view != ActiveView::Hidden {
            let _ = conn.unmap_window(win);
            let _ = conn.flush();
            *active_view = ActiveView::Hidden;
        }
        flyout.clear_secrets();
        if let Some(mut m) = modal.take() {
            m.clear_secrets();
            if let Some(rep) = cancel_modal_reason {
                if let Ok(mut g) = queue.lock() {
                    g.respond(&m.req.conn_path, &m.req.setting_name, rep);
                }
            }
        }
        surface.release(conn);
        shm_surface::trim_heap();
    };

    // Helper closure to render & map the active flyout
    let present_flyout = |surface: &mut ShmSurface,
                          text_engine: &mut Option<TextEngine>,
                          flyout: &mut FlyoutView,
                          net_state: &NetState,
                          active_view: &mut ActiveView,
                          win_x: &mut i32,
                          win_y: &mut i32,
                          win_w: &mut u32,
                          win_h: &mut u32,
                          open_ms: &mut f64,
                          theme_override: Option<bool>,
                          standalone: bool|
     -> (
        Option<KeyboardGrabGuard<'_, RustConnection>>,
        Option<PointerGrabGuard<'_, RustConnection>>,
    ) {
        if !standalone && lockwatch::is_session_locked() {
            return (None, None);
        }
        let t0 = Instant::now();
        ensure_text_engine(text_engine);
        let (wx, wy, ww, wh) = workarea_rect(&conn, screen_num, scale);
        let max_h = (wh - (8.0 * scale).round() as i32).max(200);
        let Some(ref mut te) = text_engine else {
            return (None, None);
        };
        let (mw, mh) = flyout.measure(net_state, te, scale, max_h);
        surface.ensure_size(&conn, mw, mh);
        flyout.render(surface, te, net_state, scale, theme_override);

        let target_x = (wx + ww - mw as i32).max(wx);
        let target_y = (wy + wh - mh as i32).max(wy);
        let (cx, cy, cw, ch) = window_geom::clamp_to_workarea(
            &conn,
            screen_num,
            target_x,
            target_y,
            mw,
            mh,
            mw,
            mh,
        );
        *win_x = cx;
        *win_y = cy;
        *win_w = cw;
        *win_h = ch;
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(cx)
                .y(cy)
                .width(cw)
                .height(ch)
                .stack_mode(StackMode::ABOVE),
        );
        if *active_view != ActiveView::Flyout {
            window_geom::set_wm_class(&conn, win, APP, "NfuaNetworkAgent");
            window_geom::set_window_title(&conn, win, "Network");
            let _ = conn.map_window(win);
            *active_view = ActiveView::Flyout;
        }
        let _ = surface.present(&conn, win, gc, depth);
        let _ = conn.flush();
        *open_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

        if standalone {
            (None, None)
        } else {
            let kg = KeyboardGrabGuard::acquire(&conn, win, true).ok().flatten();
            let pg = PointerGrabGuard::acquire(
                &conn,
                win,
                true,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
            )
            .ok()
            .flatten();
            (kg, pg)
        }
    };

    // Helper closure to render & map the active SecretModal
    let present_modal = |surface: &mut ShmSurface,
                         text_engine: &mut Option<TextEngine>,
                         modal: &mut SecretModalView,
                         active_view: &mut ActiveView,
                         win_x: &mut i32,
                         win_y: &mut i32,
                         win_w: &mut u32,
                         win_h: &mut u32,
                         open_ms: &mut f64,
                         theme_override: Option<bool>,
                         standalone: bool|
     -> Option<KeyboardGrabGuard<'_, RustConnection>> {
        if !standalone && lockwatch::is_session_locked() {
            return None;
        }
        let t0 = Instant::now();
        ensure_text_engine(text_engine);
        let Some(ref mut te) = text_engine else {
            return None;
        };
        let (mw, mh) = modal.measure(te, scale);
        surface.ensure_size(&conn, mw, mh);
        modal.render(surface, te, scale, theme_override);

        let scr_w = conn.setup().roots[screen_num].width_in_pixels as i32;
        let scr_h = conn.setup().roots[screen_num].height_in_pixels as i32;
        let mx = ((scr_w - mw as i32) / 2).max(0);
        let my = ((scr_h - mh as i32) / 2).max(0);
        let (cx, cy, cw, ch) =
            window_geom::clamp_to_workarea(&conn, screen_num, mx, my, mw, mh, mw, mh);
        *win_x = cx;
        *win_y = cy;
        *win_w = cw;
        *win_h = ch;
        window_geom::set_window_title(&conn, win, modal.req.kind.window_title());
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(cx)
                .y(cy)
                .width(cw)
                .height(ch)
                .stack_mode(StackMode::ABOVE),
        );
        if *active_view != ActiveView::SecretModal {
            let _ = conn.map_window(win);
            *active_view = ActiveView::SecretModal;
        }
        let _ = surface.present(&conn, win, gc, depth);
        let _ = conn.flush();
        *open_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

        if standalone {
            None
        } else {
            KeyboardGrabGuard::acquire(&conn, win, true).ok().flatten()
        }
    };

    // Standalone immediate presentation (for A/B benchmarks & screenshot capture!)
    let start_instant = Instant::now();
    if opts.standalone {
        if let Some((ref name, ref user, retry)) = opts.mock_vpn {
            let mut mv = SecretModalView::new(SecretReq::mock_vpn(name, user, retry));
            let _ = present_modal(
                &mut surface, &mut text_engine, &mut mv, &mut active_view,
                &mut win_x, &mut win_y, &mut win_w, &mut win_h, &mut open_ms,
                theme_override, true,
            );
            modal = Some(mv);
        } else if let Some((ref ssid, retry)) = opts.mock_secret {
            let mut mv = SecretModalView::new(SecretReq::mock_wifi(ssid, retry));
            let _ = present_modal(
                &mut surface, &mut text_engine, &mut mv, &mut active_view,
                &mut win_x, &mut win_y, &mut win_w, &mut win_h, &mut open_ms,
                theme_override, true,
            );
            modal = Some(mv);
        } else {
            if !fenced {
                net_state = read_live_nm_state();
            }
            flyout.reset_on_open();
            if let Some(ref sel) = opts.select_row {
                flyout.selected = Some(sel.clone());
            }
            if let Some(ref ask) = opts.ask_password {
                flyout.selected = Some(format!("wifi:{ask}"));
                flyout.ask_password = Some(ask.clone());
            }
            let _ = present_flyout(
                &mut surface, &mut text_engine, &mut flyout, &net_state,
                &mut active_view, &mut win_x, &mut win_y, &mut win_w, &mut win_h,
                &mut open_ms, theme_override, true,
            );
        }

        if let Some(ref shot) = opts.shot_path {
            if let Err(e) = save_surface_png(&surface, shot) {
                eprintln!("{APP}: shot failed: {e}");
                return 1;
            }
            println!(
                "{}",
                json!({
                    "mode": active_view.as_str(),
                    "open_ms": open_ms,
                    "width": win_w,
                    "height": win_h,
                    "x": win_x,
                    "y": win_y,
                    "shot": shot.display().to_string(),
                })
            );
            if opts.auto_exit_ms.is_none() {
                if let Some(ref mut cm) = cursors {
                    cm.release(&conn);
                }
                hide_all(
                    &conn, &mut surface, &mut kb_grab, &mut ptr_grab,
                    &mut cursors, &mut flyout, &mut modal, &mut active_view, None, &queue,
                );
                return 0;
            }
        }
    }

    let xfd = conn.stream().as_raw_fd();
    let sfd = server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);

    while !STOP.load(Ordering::SeqCst) {
        if let Some(ms) = opts.auto_exit_ms {
            if start_instant.elapsed() >= Duration::from_millis(ms) {
                break;
            }
        }

        let mut need_repaint = false;
        let mut need_relayout = false;

        if wake_r >= 0 {
            let mut b = [0u8; 32];
            unsafe {
                while libc::read(wake_r, b.as_mut_ptr() as *mut libc::c_void, b.len()) > 0 {}
            }
        }

        // Process SecretAgent queue (cancellations & new incoming GetSecrets requests)
        if let Ok(mut g) = queue.lock() {
            let cancelled: Vec<(String, String)> = g.cancelled.drain(..).collect();
            for (cp, sn) in cancelled {
                let matches_active = modal
                    .as_ref()
                    .is_some_and(|m| m.req.conn_path == cp && m.req.setting_name == sn);
                if matches_active {
                    drop(g);
                    hide_all(
                        &conn, &mut surface, &mut kb_grab, &mut ptr_grab,
                        &mut cursors, &mut flyout, &mut modal, &mut active_view, None, &queue,
                    );
                    g = queue.lock().unwrap();
                }
                g.pending.retain(|r| !(r.conn_path == cp && r.setting_name == sn));
            }
            if modal.is_none() {
                if let Some(next_req) = g.pending.pop_front() {
                    requests_handled += 1;
                    drop(g);
                    let mut mv = SecretModalView::new(next_req);
                    kb_grab.take();
                    ptr_grab.take();
                    kb_grab = present_modal(
                        &mut surface, &mut text_engine, &mut mv, &mut active_view,
                        &mut win_x, &mut win_y, &mut win_w, &mut win_h, &mut open_ms,
                        theme_override, opts.standalone,
                    );
                    modal = Some(mv);
                }
            }
        }

        // Handle X11 events
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(_) if active_view != ActiveView::Hidden => {
                    need_repaint = true;
                }
                Event::MotionNotify(m) if active_view != ActiveView::Hidden => {
                    let px = m.event_x as i32;
                    let py = m.event_y as i32;
                    let inside = px >= 0 && py >= 0 && px < win_w as i32 && py < win_h as i32;
                    match active_view {
                        ActiveView::Flyout => {
                            if flyout.dragging_scrollbar.is_some() {
                                cursors
                                    .get_or_insert_with(|| CursorManager::new(&conn, screen_num, scale))
                                    .set(&conn, win, CursorKind::Pointer);
                                if flyout.on_scrollbar_drag(py) {
                                    need_repaint = true;
                                }
                            } else {
                                let new_h = if inside { Some((px, py)) } else { None };
                                if flyout.hover_xy != new_h {
                                    flyout.hover_xy = new_h;
                                    let ck = if inside {
                                        flyout.cursor_at(px, py)
                                    } else {
                                        CursorKind::Arrow
                                    };
                                    cursors
                                        .get_or_insert_with(|| CursorManager::new(&conn, screen_num, scale))
                                        .set(&conn, win, ck);
                                    need_repaint = true;
                                }
                            }
                        }
                        ActiveView::SecretModal => {
                            if let Some(ref mut mv) = modal {
                                let new_h = if inside { Some((px, py)) } else { None };
                                if mv.hover_xy != new_h {
                                    mv.hover_xy = new_h;
                                    let ck = if inside {
                                        mv.cursor_at(px, py)
                                    } else {
                                        CursorKind::Arrow
                                    };
                                    cursors
                                        .get_or_insert_with(|| {
                                            CursorManager::new(&conn, screen_num, scale)
                                        })
                                        .set(&conn, win, ck);
                                    need_repaint = true;
                                }
                            }
                        }
                        ActiveView::Hidden => {}
                    }
                }
                Event::LeaveNotify(_) if active_view != ActiveView::Hidden => {
                    flyout.hover_xy = None;
                    if let Some(ref mut mv) = modal {
                        mv.hover_xy = None;
                    }
                    if let Some(ref mut cm) = cursors {
                        cm.set(&conn, win, CursorKind::Arrow);
                    }
                    need_repaint = true;
                }
                Event::ButtonRelease(br) if active_view == ActiveView::Flyout && br.detail == 1 => {
                    if flyout.on_scrollbar_release() {
                        need_repaint = true;
                    }
                }
                Event::ButtonPress(bp) if active_view == ActiveView::Flyout => {
                    let px = bp.event_x as i32;
                    let py = bp.event_y as i32;
                    let inside = px >= 0 && py >= 0 && px < win_w as i32 && py < win_h as i32;
                    if !inside {
                        hide_all(
                            &conn, &mut surface, &mut kb_grab, &mut ptr_grab,
                            &mut cursors, &mut flyout, &mut modal, &mut active_view, None, &queue,
                        );
                        continue;
                    }
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if flyout.scroll_step(-dir, scale) {
                            need_repaint = true;
                        }
                        continue;
                    }
                    if bp.detail == 1 {
                        if flyout.on_scrollbar_press(px, py) {
                            need_repaint = true;
                            continue;
                        }
                        let (changed, action, close) = flyout.handle_click(&mut net_state, px, py);
                        if let Some(act) = action {
                            execute_action(&mut net_state, act, fenced);
                            if !fenced {
                                net_state = read_live_nm_state();
                            }
                            need_relayout = true;
                        }
                        if close {
                            hide_all(
                                &conn, &mut surface, &mut kb_grab, &mut ptr_grab,
                                &mut cursors, &mut flyout, &mut modal, &mut active_view, None,
                                &queue,
                            );
                        } else if changed {
                            need_relayout = true;
                        }
                    } else if bp.detail == 3 {
                        if let Some(rc) = flyout.right_click_at(&net_state, px, py) {
                            let items: Vec<MenuItem> = match &rc {
                                RightClickTarget::WifiRow {
                                    known: true,
                                    autoconnect,
                                    ..
                                } => vec![
                                    MenuItem::action("autoconnect", "Connect automatically")
                                        .with_mark(if *autoconnect {
                                            MenuMark::Check
                                        } else {
                                            MenuMark::None
                                        }),
                                    MenuItem::Separator,
                                    MenuItem::action("forget", "Forget"),
                                ],
                                RightClickTarget::Tile { .. } => {
                                    vec![MenuItem::action("settings", "Go to Settings")]
                                }
                                _ => Vec::new(),
                            };
                            if !items.is_empty() {
                                // Release flyout grabs cleanly before opening native context menu
                                kb_grab.take();
                                ptr_grab.take();
                                ensure_text_engine(&mut text_engine);
                                let mut icons = IconLoader::new();
                                let picked = if let Some(ref mut te) = text_engine {
                                    let mut on_exp = || {
                                        let _ = surface.present(&conn, win, gc, depth);
                                    };
                                    context_menu::show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        te,
                                        &mut icons,
                                        &items,
                                        win_x + px,
                                        win_y + py,
                                        scale,
                                        Some(Duration::from_secs(15)),
                                        theme_override,
                                        Some(&mut on_exp),
                                    )
                                } else {
                                    None
                                };
                                drop(icons);
                                if let Some(cmd) = picked {
                                    match (rc, cmd.as_str()) {
                                        (RightClickTarget::WifiRow { ssid, .. }, "forget") => {
                                            execute_action(
                                                &mut net_state,
                                                NetAction::WifiForget { ssid },
                                                fenced,
                                            );
                                            need_relayout = true;
                                        }
                                        (
                                            RightClickTarget::WifiRow {
                                                ssid, autoconnect, ..
                                            },
                                            "autoconnect",
                                        ) => {
                                            execute_action(
                                                &mut net_state,
                                                NetAction::WifiSetAutoconnect {
                                                    ssid,
                                                    enabled: !autoconnect,
                                                },
                                                fenced,
                                            );
                                            need_relayout = true;
                                        }
                                        (RightClickTarget::Tile { page }, "settings") => {
                                            execute_action(
                                                &mut net_state,
                                                NetAction::OpenSettings { page },
                                                fenced,
                                            );
                                            hide_all(
                                                &conn, &mut surface, &mut kb_grab,
                                                &mut ptr_grab, &mut cursors, &mut flyout,
                                                &mut modal, &mut active_view, None, &queue,
                                            );
                                            continue;
                                        }
                                        _ => {}
                                    }
                                }
                                if active_view == ActiveView::Flyout && !opts.standalone {
                                    kb_grab =
                                        KeyboardGrabGuard::acquire(&conn, win, true).ok().flatten();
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
                                need_repaint = true;
                            }
                        }
                    }
                }
                Event::ButtonPress(bp) if active_view == ActiveView::SecretModal => {
                    if bp.detail == 1 {
                        let px = bp.event_x as i32;
                        let py = bp.event_y as i32;
                        if let Some(ref mut mv) = modal {
                            match mv.handle_click(px, py) {
                                ModalOutcome::Repaint => need_relayout = true,
                                ModalOutcome::Submit => {
                                    let reply = mv.take_submit_reply();
                                    let cp = mv.req.conn_path.clone();
                                    let sn = mv.req.setting_name.clone();
                                    if let Ok(mut g) = queue.lock() {
                                        g.respond(&cp, &sn, reply);
                                    }
                                    hide_all(
                                        &conn, &mut surface, &mut kb_grab,
                                        &mut ptr_grab, &mut cursors, &mut flyout, &mut modal,
                                        &mut active_view, None, &queue,
                                    );
                                }
                                ModalOutcome::Cancel => {
                                    hide_all(
                                        &conn, &mut surface, &mut kb_grab,
                                        &mut ptr_grab, &mut cursors, &mut flyout, &mut modal,
                                        &mut active_view, Some(SecretReply::UserCanceled), &queue,
                                    );
                                }
                                ModalOutcome::None => {}
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if active_view != ActiveView::Hidden => {
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let pk = pkeys.get_or_insert_with(|| PhysicalKeys::from_connection(&conn));
                    let ks = pk.shifted_keysym(kp.detail, shift);
                    match active_view {
                        ActiveView::Flyout => {
                            let (changed, action, close) =
                                flyout.handle_key(&mut net_state, ks, ctrl);
                            if let Some(act) = action {
                                execute_action(&mut net_state, act, fenced);
                                if !fenced {
                                    net_state = read_live_nm_state();
                                }
                                need_relayout = true;
                            }
                            if close {
                                hide_all(
                                    &conn, &mut surface, &mut kb_grab,
                                    &mut ptr_grab, &mut cursors, &mut flyout, &mut modal,
                                    &mut active_view, None, &queue,
                                );
                            } else if changed {
                                need_relayout = true;
                            }
                        }
                        ActiveView::SecretModal => {
                            if let Some(ref mut mv) = modal {
                                match mv.handle_key(ks, ctrl) {
                                    ModalOutcome::Repaint => need_relayout = true,
                                    ModalOutcome::Submit => {
                                        let reply = mv.take_submit_reply();
                                        let cp = mv.req.conn_path.clone();
                                        let sn = mv.req.setting_name.clone();
                                        if let Ok(mut g) = queue.lock() {
                                            g.respond(&cp, &sn, reply);
                                        }
                                        hide_all(
                                            &conn, &mut surface, &mut kb_grab,
                                            &mut ptr_grab, &mut cursors, &mut flyout, &mut modal,
                                            &mut active_view, None, &queue,
                                        );
                                    }
                                    ModalOutcome::Cancel => {
                                        hide_all(
                                            &conn, &mut surface, &mut kb_grab,
                                            &mut ptr_grab, &mut cursors, &mut flyout, &mut modal,
                                            &mut active_view, Some(SecretReply::UserCanceled),
                                            &queue,
                                        );
                                    }
                                    ModalOutcome::None => {}
                                }
                            }
                        }
                        ActiveView::Hidden => {}
                    }
                }
                _ => {}
            }
        }

        // Handle Unix socket IPC commands
        let mut quit_now = false;
        if let Some(ref mut srv) = server {
            let _ = srv.poll_once(|line, _peer| {
                let trimmed = line.trim();
                if let Some(r) = cli::serve_hook(
                    trimmed,
                    &keys,
                    || keys.effective(&config::read(&config_path())),
                    |k, v| {
                        let mut obj = Map::new();
                        obj.insert(k.to_string(), v);
                        config::merge_write(&config_path(), &obj, &[], true)
                            .map(|_| ())
                            .map_err(|e| e.to_string())
                    },
                    || {
                        let (registered, answered, pending_cnt) = queue
                            .lock()
                            .map(|g| (g.registered, g.answered_count, g.pending.len()))
                            .unwrap_or((false, 0, 0));
                        let mut st = Map::new();
                        st.insert("running".into(), json!(true));
                        st.insert("pid".into(), json!(std::process::id()));
                        st.insert("visible".into(), json!(active_view != ActiveView::Hidden));
                        st.insert("mode".into(), json!(active_view.as_str()));
                        st.insert(
                            "dbus_ready".into(),
                            json!(dbus_ready.load(Ordering::Relaxed)),
                        );
                        st.insert("registered".into(), json!(registered));
                        st.insert("identifier".into(), json!(AGENT_IDENTIFIER));
                        st.insert("requests_handled".into(), json!(requests_handled));
                        st.insert("answered".into(), json!(answered));
                        st.insert("pending_count".into(), json!(pending_cnt));
                        st.insert("open_ms".into(), json!(open_ms));
                        st.insert("scale".into(), json!(scale));
                        st.insert("rect".into(), json!({"x": win_x, "y": win_y, "w": win_w, "h": win_h}));
                        st.insert(
                            "shm_bytes".into(),
                            json!(surface.width() * surface.height() * 4),
                        );
                        st.insert("network".into(), net_state.to_status_json());
                        if active_view == ActiveView::Flyout {
                            st.insert("flyout".into(), flyout.state_json(win_x, win_y));
                        }
                        if active_view == ActiveView::SecretModal {
                            if let Some(ref mv) = modal {
                                st.insert("modal".into(), mv.state_json(win_x, win_y));
                            }
                        }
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
                    "SHOW" => {
                        if !fenced {
                            net_state = read_live_nm_state();
                        }
                        if active_view == ActiveView::SecretModal {
                            hide_all(
                                &conn, &mut surface, &mut kb_grab, &mut ptr_grab,
                                &mut cursors, &mut flyout, &mut modal, &mut active_view,
                                Some(SecretReply::UserCanceled), &queue,
                            );
                        }
                        flyout.reset_on_open();
                        kb_grab.take();
                        ptr_grab.take();
                        let (kg, pg) = present_flyout(
                            &mut surface, &mut text_engine, &mut flyout, &net_state,
                            &mut active_view, &mut win_x, &mut win_y, &mut win_w, &mut win_h,
                            &mut open_ms, theme_override, false,
                        );
                        kb_grab = kg;
                        ptr_grab = pg;
                        Some("OK".into())
                    }
                    "TOGGLE" => {
                        if active_view == ActiveView::Flyout {
                            hide_all(
                                &conn, &mut surface, &mut kb_grab, &mut ptr_grab,
                                &mut cursors, &mut flyout, &mut modal, &mut active_view, None,
                                &queue,
                            );
                        } else {
                            if !fenced {
                                net_state = read_live_nm_state();
                            }
                            flyout.reset_on_open();
                            kb_grab.take();
                            ptr_grab.take();
                            let (kg, pg) = present_flyout(
                                &mut surface, &mut text_engine, &mut flyout, &net_state,
                                &mut active_view, &mut win_x, &mut win_y, &mut win_w, &mut win_h,
                                &mut open_ms, theme_override, false,
                            );
                            kb_grab = kg;
                            ptr_grab = pg;
                        }
                        Some("OK".into())
                    }
                    "HIDE" => {
                        hide_all(
                            &conn, &mut surface, &mut kb_grab, &mut ptr_grab,
                            &mut cursors, &mut flyout, &mut modal, &mut active_view,
                            Some(SecretReply::UserCanceled), &queue,
                        );
                        Some("OK".into())
                    }
                    "THEME" if opts.test_mode => {
                        theme_override = match rest {
                            "light" => Some(true),
                            "dark" => Some(false),
                            _ => None,
                        };
                        if active_view != ActiveView::Hidden {
                            need_relayout = true;
                        }
                        Some("OK".into())
                    }
                    "MOCK_LONG" if opts.test_mode => {
                        net_state = NetState::mock_long_fixture();
                        if active_view == ActiveView::Flyout {
                            need_relayout = true;
                        }
                        Some("OK".into())
                    }
                    "MOCK_SINGLE_ACTIVE" if opts.test_mode => {
                        net_state = NetState::mock_fixture();
                        net_state.devices.retain(|d| d.iface == "enp5s0");
                        net_state.wifi_hw = false;
                        net_state.aps.clear();
                        net_state.vpns.clear();
                        if active_view == ActiveView::Flyout {
                            need_relayout = true;
                        }
                        Some("OK".into())
                    }
                    "SELECT" if opts.test_mode && !rest.is_empty() => {
                        flyout.selected = Some(rest.to_string());
                        flyout.confirm = None;
                        flyout.ask_password = None;
                        if active_view == ActiveView::Flyout {
                            need_relayout = true;
                        }
                        Some("OK".into())
                    }
                    "ASK_PASSWORD" if opts.test_mode && !rest.is_empty() => {
                        flyout.selected = Some(format!("wifi:{rest}"));
                        flyout.ask_password = Some(rest.to_string());
                        if active_view == ActiveView::Flyout {
                            need_relayout = true;
                        }
                        Some("OK".into())
                    }
                    "MOCK_SECRET" if opts.test_mode => {
                        let ssid = if rest.is_empty() { "HomeNet" } else { rest };
                        requests_handled += 1;
                        let mut mv = SecretModalView::new(SecretReq::mock_wifi(ssid, false));
                        kb_grab.take();
                        ptr_grab.take();
                        kb_grab = present_modal(
                            &mut surface, &mut text_engine, &mut mv, &mut active_view,
                            &mut win_x, &mut win_y, &mut win_w, &mut win_h, &mut open_ms,
                            theme_override, false,
                        );
                        modal = Some(mv);
                        Some("OK".into())
                    }
                    "MOCK_SECRET_RETRY" if opts.test_mode => {
                        let ssid = if rest.is_empty() { "HomeNet" } else { rest };
                        requests_handled += 1;
                        let mut mv = SecretModalView::new(SecretReq::mock_wifi(ssid, true));
                        kb_grab.take();
                        ptr_grab.take();
                        kb_grab = present_modal(
                            &mut surface, &mut text_engine, &mut mv, &mut active_view,
                            &mut win_x, &mut win_y, &mut win_w, &mut win_h, &mut open_ms,
                            theme_override, false,
                        );
                        modal = Some(mv);
                        Some("OK".into())
                    }
                    "MOCK_VPN_SECRET" if opts.test_mode => {
                        let (name, user) = rest.split_once('|').unwrap_or(("Office VPN", "jdoe"));
                        requests_handled += 1;
                        let mut mv = SecretModalView::new(SecretReq::mock_vpn(name, user, false));
                        kb_grab.take();
                        ptr_grab.take();
                        kb_grab = present_modal(
                            &mut surface, &mut text_engine, &mut mv, &mut active_view,
                            &mut win_x, &mut win_y, &mut win_w, &mut win_h, &mut open_ms,
                            theme_override, false,
                        );
                        modal = Some(mv);
                        Some("OK".into())
                    }
                    "SHOT" if opts.test_mode && !rest.is_empty() => {
                        match save_surface_png(&surface, Path::new(rest)) {
                            Ok(()) => Some("OK".into()),
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    }
                    "QUIT" => {
                        hide_all(
                            &conn, &mut surface, &mut kb_grab, &mut ptr_grab,
                            &mut cursors, &mut flyout, &mut modal, &mut active_view,
                            Some(SecretReply::AgentCanceled), &queue,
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

        if need_relayout {
            match active_view {
                ActiveView::Flyout => {
                    let keep_grabs = kb_grab.is_some() && ptr_grab.is_some();
                    if !keep_grabs && !opts.standalone {
                        let (kg, pg) = present_flyout(
                            &mut surface, &mut text_engine, &mut flyout, &net_state,
                            &mut active_view, &mut win_x, &mut win_y, &mut win_w, &mut win_h,
                            &mut open_ms, theme_override, false,
                        );
                        if kb_grab.is_none() {
                            kb_grab = kg;
                        }
                        if ptr_grab.is_none() {
                            ptr_grab = pg;
                        }
                    } else {
                        let _ = present_flyout(
                            &mut surface, &mut text_engine, &mut flyout, &net_state,
                            &mut active_view, &mut win_x, &mut win_y, &mut win_w, &mut win_h,
                            &mut open_ms, theme_override, true,
                        );
                    }
                }
                ActiveView::SecretModal => {
                    if let Some(ref mut mv) = modal {
                        let keep_kb = kb_grab.is_some();
                        if !keep_kb && !opts.standalone {
                            kb_grab = present_modal(
                                &mut surface, &mut text_engine, mv, &mut active_view,
                                &mut win_x, &mut win_y, &mut win_w, &mut win_h, &mut open_ms,
                                theme_override, false,
                            );
                        } else {
                            let _ = present_modal(
                                &mut surface, &mut text_engine, mv, &mut active_view,
                                &mut win_x, &mut win_y, &mut win_w, &mut win_h, &mut open_ms,
                                theme_override, true,
                            );
                        }
                    }
                }
                ActiveView::Hidden => {}
            }
        } else if need_repaint {
            ensure_text_engine(&mut text_engine);
            if let Some(ref mut te) = text_engine {
                match active_view {
                    ActiveView::Flyout => {
                        flyout.render(&mut surface, te, &net_state, scale, theme_override);
                        let _ = surface.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                    }
                    ActiveView::SecretModal => {
                        if let Some(ref mut mv) = modal {
                            mv.render(&mut surface, te, scale, theme_override);
                            let _ = surface.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        }
                    }
                    ActiveView::Hidden => {}
                }
            }
        }

        // Retry any unacquired keyboard / pointer grabs each tick while visible
        if !opts.standalone {
            match active_view {
                ActiveView::Flyout => {
                    if kb_grab.is_none() {
                        kb_grab = KeyboardGrabGuard::acquire(&conn, win, true).ok().flatten();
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
                ActiveView::SecretModal => {
                    if kb_grab.is_none() {
                        kb_grab = KeyboardGrabGuard::acquire(&conn, win, true).ok().flatten();
                    }
                }
                ActiveView::Hidden => {}
            }
        }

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
        if wake_r >= 0 {
            pfds.push(libc::pollfd {
                fd: wake_r,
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
        let need_grab_retry = !opts.standalone
            && match active_view {
                ActiveView::Flyout => kb_grab.is_none() || ptr_grab.is_none(),
                ActiveView::SecretModal => kb_grab.is_none(),
                ActiveView::Hidden => false,
            };
        let timeout_ms = if opts.auto_exit_ms.is_some() || need_grab_retry {
            25
        } else {
            -1
        };
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
    }

    WAKE_W_FD.store(-1, Ordering::Relaxed);

    if let Some(ref mut cm) = cursors {
        cm.release(&conn);
    }
    hide_all(
        &conn, &mut surface, &mut kb_grab, &mut ptr_grab, &mut cursors,
        &mut flyout, &mut modal, &mut active_view, Some(SecretReply::AgentCanceled), &queue,
    );
    if wake_r >= 0 {
        unsafe {
            libc::close(wake_r);
            libc::close(wake_w);
        }
    }
    0
}

fn parse_standalone_opts(args: &[String]) -> RuntimeOpts {
    let mut opts = RuntimeOpts {
        standalone: true,
        dry_run: args.iter().any(|a| a == "--dry-run"),
        test_mode: env::var("NFUA_NET_AGENT_TEST").as_deref() == Ok("1")
            || args.iter().any(|a| a == "--dry-run"),
        theme_override: None,
        shot_path: None,
        select_row: None,
        ask_password: None,
        mock_secret: None,
        mock_vpn: None,
        long_list: args.iter().any(|a| a == "--long-list"),
        auto_exit_ms: None,
    };
    let retry = args.iter().any(|a| a == "--retry");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--theme" if i + 1 < args.len() => {
                opts.theme_override = match args[i + 1].as_str() {
                    "light" => Some(true),
                    "dark" => Some(false),
                    _ => None,
                };
                i += 2;
            }
            "--shot" if i + 1 < args.len() => {
                opts.shot_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--select" if i + 1 < args.len() => {
                opts.select_row = Some(args[i + 1].clone());
                i += 2;
            }
            "--ask-password" if i + 1 < args.len() => {
                opts.ask_password = Some(args[i + 1].clone());
                i += 2;
            }
            "--mock-secret" if i + 1 < args.len() => {
                opts.mock_secret = Some((args[i + 1].clone(), retry));
                i += 2;
            }
            "--vpn-secret" if i + 2 < args.len() => {
                opts.mock_vpn = Some((args[i + 1].clone(), args[i + 2].clone(), retry));
                i += 3;
            }
            "--auto-exit-ms" if i + 1 < args.len() => {
                opts.auto_exit_ms = args[i + 1].parse::<u64>().ok();
                i += 2;
            }
            _ => i += 1,
        }
    }
    opts
}

fn send_ipc_or_exit(sock: &Path, cmd: &str) -> ! {
    match ipc::ask(sock, cmd, Duration::from_secs(3)) {
        AskResult::Reply(r) => {
            if cmd == "STATUS" {
                println!("{r}");
            }
            std::process::exit(0);
        }
        _ => std::process::exit(1),
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let sock = socket_path();
    let keys = key_table();

    if args.iter().any(|a| a == "--standalone") {
        let opts = parse_standalone_opts(&args);
        std::process::exit(run_loop(opts));
    }

    if args
        .iter()
        .any(|a| a == "--daemon" || a == "--resident" || a == "--agent")
        || args.is_empty()
    {
        let opts = RuntimeOpts {
            standalone: false,
            dry_run: args.iter().any(|a| a == "--dry-run"),
            test_mode: env::var("NFUA_NET_AGENT_TEST").as_deref() == Ok("1"),
            theme_override: None,
            shot_path: None,
            select_row: None,
            ask_password: None,
            mock_secret: None,
            mock_vpn: None,
            long_list: false,
            auto_exit_ms: None,
        };
        std::process::exit(run_loop(opts));
    }

    if args.iter().any(|a| a == "--agent-status") {
        send_ipc_or_exit(&sock, "STATUS");
    }
    if args.iter().any(|a| a == "--toggle") {
        send_ipc_or_exit(&sock, "TOGGLE");
    }
    if args.iter().any(|a| a == "--show") {
        send_ipc_or_exit(&sock, "SHOW");
    }
    if args.iter().any(|a| a == "--hide") {
        send_ipc_or_exit(&sock, "HIDE");
    }
    if args.iter().any(|a| a == "--quit" || a == "--agent-stop") {
        send_ipc_or_exit(&sock, "QUIT");
    }
    if let Some(rc) = cli::try_offline_hooks(&args, &sock, &config_path(), &keys) {
        std::process::exit(rc);
    }

    eprintln!(
        "Usage: {APP} [--daemon|--resident|--agent] [--toggle|--show|--hide|--status|--get KEY|--set KEY=VAL|--keys|--quit|--standalone]"
    );
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_network_agent_key_table() {
        let kt = key_table();
        let eff = kt.effective(&Map::new());
        assert_eq!(
            eff.get("remember_secrets").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(eff.get("timeout_sec").and_then(|v| v.as_i64()), Some(90));
        assert_eq!(
            eff.get("autoconnect_default").and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn test_flyout_click_and_keyboard_flow() {
        let mut st = NetState::mock_fixture();
        let mut fv = FlyoutView::new();
        // Expand Neighbour (secured unknown Wi-Fi)
        fv.selected = Some("wifi:Neighbour".into());
        fv.ask_password = Some("Neighbour".into());
        for ch in "MySecretKey123".chars() {
            let (changed, act, close) = fv.handle_key(&mut st, ch as u32, false);
            assert!(changed);
            assert!(act.is_none());
            assert!(!close);
        }
        assert_eq!(fv.password.char_len(), 14);
        // Press Enter -> returns WifiConnectNew and wipes password buffer!
        let (changed, act, close) = fv.handle_key(&mut st, 0xff0d, false);
        assert!(changed);
        assert!(!close);
        assert!(fv.password.is_empty());
        assert!(matches!(act, Some(NetAction::WifiConnectNew { ref ssid, .. }) if ssid == "Neighbour"));
        if let Some(a) = act {
            execute_action(&mut st, a, true);
        }
        assert!(st.known.contains("Neighbour"));
        assert!(st.aps.iter().any(|a| a.ssid == "Neighbour" && a.active));
    }

    #[test]
    fn test_secret_modal_typing_submit_and_zeroize() {
        let mut mv = SecretModalView::new(SecretReq::mock_wifi("HomeNet", true));
        assert!(mv.remember);
        // Empty submit shows inline error
        assert_eq!(mv.handle_key(0xff0d, false), ModalOutcome::Repaint);
        assert!(!mv.error_msg.is_empty());
        for ch in "Pass12345".chars() {
            assert_eq!(mv.handle_key(ch as u32, false), ModalOutcome::Repaint);
        }
        assert_eq!(mv.handle_key(0xff0d, false), ModalOutcome::Submit);
        let reply = mv.take_submit_reply();
        assert!(mv.fields[0].secret.is_empty());
        match reply {
            SecretReply::Values { values, remember } => {
                assert!(remember);
                assert_eq!(values.get("psk").map(|s| s.as_str()), Some("Pass12345"));
            }
            _ => panic!("expected Values"),
        }
    }
}
