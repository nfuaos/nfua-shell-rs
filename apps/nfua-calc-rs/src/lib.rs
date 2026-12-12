//! `nfua-calc-rs`: 1:1 native Rust Calculator for NFUA OS.
//!
//! Full parity with `nfua-calc`: Standard, Scientific, Programmer (narrow/wide/bits + 64-bit
//! toggle pad), Unit Converter (12 categories), Currency Converter (NBU rates), docked & overlay
//! History/Memory panel, Compact Keep-on-Top mode, exact rational + 64-digit transcendental math,
//! zero-flicker 160 Hz uncomposited X11 rendering, exact window geometry save/restore, X11
//! CLIPBOARD Copy/Paste, single-instance Unix socket + `--standalone`, and `--eval`/`--expr`/`--value`.

mod bigmath;
mod engine;
mod icons;
mod settings;
mod ui;
mod x11_util;

use std::env;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing};
use nfua_common_rs::x11::{workarea, Rect};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, BackPixmap, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux,
    EventMask, Gravity, PropMode, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::bigmath::{fmt_number, BigRat, MAX_DIGITS};
use crate::engine::{evaluate, parse_nbu_json, parse_pasted, save_rates_cache, RatesRecord, CATEGORIES};
use crate::settings::{
    all_effective_settings, build_key_table, config_file, get_effective_from_map, match_choice,
    rates_cache_file, resolve_is_dark, theme_status_fields, validate_setting, wants_hook,
    CalcSettings, MODES,
};
use crate::ui::{px, render, AppState, CalcScrollTarget, HitAction, HitRect, PopupKind};
use crate::x11_util::{
    activate_window, claim_clipboard, clipboard_has_owner, decode_key, fit_to_workarea,
    handle_selection_request, is_window_maximized, outer_frame_origin, read_clipboard, set_initial_net_wm_state,
    set_net_wm_state, set_window_icon, set_window_title, set_wm_class, set_wm_normal_hints,
    X11Atoms, XK_BACKSPACE, XK_DELETE, XK_DOWN, XK_ESCAPE, XK_F1, XK_F12, XK_F2, XK_F3, XK_F4,
    XK_F5, XK_F6, XK_F7, XK_F8, XK_F9, XK_KP_ENTER, XK_RETURN, XK_UP,
};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

struct LaunchOpts {
    mode: Option<String>,
    value_arg: Option<(String, String)>, // (fraction_str, expr)
    standalone: bool,
    theme_override: Option<bool>, // Some(dark)
    shot: Option<PathBuf>,
    test_sock: Option<PathBuf>,
}

fn calc_socket_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_CALC_SERVER") {
        let t = p.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    ipc::socket_path("nfua-calc", false)
}

fn print_help() {
    println!(
        "Calculator (single instance).\n\n\
         \x20   nfua-calc                     open the calculator, or raise the running one\n\
         \x20   nfua-calc --mode NAME         open in a mode: standard, scientific, programmer, currency,\n\
         \x20                                 or a converter category (length, volume, weight, temperature, ...)\n\
         \x20   nfua-calc --quit              close the running calculator\n\
         \x20   nfua-calc --status            JSON: running, pid, every setting (read only)\n\
         \x20   nfua-calc --get KEY           one setting as JSON\n\
         \x20   nfua-calc --set KEY VALUE     change a setting (KEY=VALUE too)\n\
         \x20   nfua-calc --keys [--json]     list all setting keys\n\
         \x20   nfua-calc --eval \"EXPR\"       JSON {{\"ok\": true, \"value\": ..., \"exact\": ...}} (no window)\n\
         \x20   nfua-calc --expr \"EXPR\"       open/raise in Standard showing EXPR = result\n\
         \x20   nfua-calc --value N           open/raise in Standard with the number N\n\
         \x20   nfua-calc --standalone        run independent instance without socket handover"
    );
}

fn run_offline_or_online_hooks(args: &[String], sock: &Path, cfg: &Path, standalone: bool) -> i32 {
    // --keys
    if args.iter().any(|a| a == "--keys") {
        let keys = build_key_table();
        if args.iter().any(|a| a == "--json") {
            println!("{}", serde_json::to_string(&keys.keys_json()).unwrap_or_default());
        } else {
            print!("{}", keys.markdown_table());
        }
        return 0;
    }

    // --status
    if args.iter().any(|a| a == "--status") {
        if !standalone {
            if let AskResult::Reply(rep) = ipc::ask(sock, "STATUS", Duration::from_secs(3)) {
                if !rep.is_empty() {
                    println!("{rep}");
                    return 0;
                }
            }
        }
        let raw = config::read(cfg);
        let mut obj = serde_json::Map::new();
        obj.insert("running".into(), json!(false));
        obj.insert("pid".into(), Value::Null);
        for (k, v) in theme_status_fields() {
            obj.insert(k, v);
        }
        obj.insert("settings".into(), Value::Object(all_effective_settings(&raw)));
        println!("{}", serde_json::to_string(&Value::Object(obj)).unwrap_or_default());
        return 0;
    }

    // --get KEY
    if let Some(pos) = args.iter().position(|a| a == "--get") {
        let Some(key) = args.get(pos + 1) else {
            eprintln!("nfua-calc: --get needs a key");
            return 2;
        };
        if !standalone {
            if let AskResult::Reply(rep) = ipc::ask(sock, &format!("GET\t{key}"), Duration::from_secs(3)) {
                if let Some(ok) = rep.strip_prefix("OK\t") {
                    println!("{ok}");
                    return 0;
                } else if let Some(err) = rep.strip_prefix("ERR ") {
                    eprintln!("nfua-calc: {err}");
                    return 1;
                }
            }
        }
        let raw = config::read(cfg);
        match get_effective_from_map(&raw, key) {
            Some(v) => {
                println!("{}", serde_json::to_string(&v).unwrap_or_default());
                return 0;
            }
            None => {
                eprintln!("nfua-calc: unknown key: {key}");
                return 1;
            }
        }
    }

    // --set KEY VALUE (or KEY=VALUE)
    if let Some(pos) = args.iter().position(|a| a == "--set") {
        let Some(arg1) = args.get(pos + 1) else {
            eprintln!("nfua-calc: --set needs KEY VALUE");
            return 2;
        };
        let (key, raw_str) = if let Some((k, v)) = arg1.split_once('=') {
            (k.to_string(), v.to_string())
        } else if let Some(v) = args.get(pos + 2) {
            (arg1.clone(), v.clone())
        } else {
            eprintln!("nfua-calc: --set needs KEY VALUE");
            return 2;
        };
        let parsed_raw = serde_json::from_str::<Value>(&raw_str).unwrap_or_else(|_| json!(raw_str));
        let validated = match validate_setting(&key, &parsed_raw) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("nfua-calc: {key}: {e}");
                return 1;
            }
        };
        if !standalone {
            let line = format!("SET\t{key}\t{}", serde_json::to_string(&validated).unwrap_or_default());
            if let AskResult::Reply(rep) = ipc::ask(sock, &line, Duration::from_secs(3)) {
                if let Some(ok) = rep.strip_prefix("OK\t") {
                    println!("{ok}");
                    return 0;
                } else if rep == "OK" {
                    println!("{}", serde_json::to_string(&validated).unwrap_or_default());
                    return 0;
                } else if let Some(err) = rep.strip_prefix("ERR ") {
                    eprintln!("nfua-calc: {err}");
                    return 1;
                }
            }
        }
        CalcSettings::save_key(cfg, &key, validated.clone());
        println!("{}", serde_json::to_string(&validated).unwrap_or_default());
        return 0;
    }

    1
}

fn resolve_mode_arg(mode: &str) -> Option<(String, Option<String>)> {
    let m = mode.trim().to_ascii_lowercase();
    if matches!(m.as_str(), "standard" | "scientific" | "programmer" | "currency") {
        return Some((m, None));
    }
    for cat in CATEGORIES {
        let cl = cat.to_ascii_lowercase();
        let first = cl.split_whitespace().next().unwrap_or("");
        if cl == m || first == m {
            return Some(("converter".into(), Some(cat.to_string())));
        }
    }
    None
}

fn rates_url() -> String {
    env::var("NFUA_CALC_RATES_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://bank.gov.ua/NBUStatService/v1/statdirectory/exchange?json".to_string())
}

fn spawn_rates_fetch(tx: mpsc::Sender<Result<RatesRecord, String>>, wake: Option<UnixStream>, url: String) {
    std::thread::spawn(move || {
        let res = if let Some(path) = url.strip_prefix("file://") {
            std::fs::read_to_string(path)
                .map_err(|e| e.to_string())
                .and_then(|body| parse_nbu_json(&body).ok_or_else(|| "invalid json".into()))
        } else if !(url.starts_with("https://") || url.starts_with("http://")) {
            // Never hand curl an argument that could read as an option ("-o …").
            Err("unsupported rates URL".into())
        } else {
            std::process::Command::new("curl")
                .args(["-fsSL", "--proto", "=http,https", "--max-time", "10", "-A", "nfua-calc", &url])
                .output()
                .map_err(|e| e.to_string())
                .and_then(|out| {
                    if !out.status.success() {
                        return Err("fetch failed".into());
                    }
                    let body = String::from_utf8_lossy(&out.stdout);
                    parse_nbu_json(&body).ok_or_else(|| "invalid json".into())
                })
        };
        let _ = tx.send(res);
        // Wake the GUI loop, which sleeps in poll(2) without a timeout while idle.
        if let Some(mut w) = wake {
            let _ = w.write_all(&[1]);
        }
    });
}

/// poll(2) timeout for the GUI loop: -1 (sleep until input) when idle, else the time left
/// until the key-flash deadline, or 300 ms / 50 ms fallbacks when inotify or the rates wake
/// socket are unavailable or an IPC client is mid-request (`short_poll`).
fn idle_poll_timeout(flash_until: Option<Instant>, no_inotify: bool, short_poll: bool, now: Instant) -> i32 {
    let mut t: i32 = -1;
    let mut take = |ms: i32| {
        t = if t < 0 { ms } else { t.min(ms) };
    };
    if let Some(until) = flash_until {
        let left = until.saturating_duration_since(now).as_millis().min(10_000) as i32;
        // Round up by 1 ms so the deadline has surely passed when poll returns.
        take(left + 1);
    }
    if no_inotify {
        take(300);
    }
    if short_poll {
        take(50);
    }
    t
}

fn run_gui(opts: LaunchOpts) -> i32 {
    let mut locale_sig = i18n::reload_active_locale();
    let t0 = Instant::now();
    shm_surface::configure_glibc_allocator();
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_sig as *const () as usize as libc::sighandler_t);
    }

    let sock_path = calc_socket_path();
    let cfg_path = config_file();

    // Single-instance handover (unless --standalone or --shot)
    let _lock: Option<InstanceLock> = if !opts.standalone && opts.shot.is_none() {
        let req = match (&opts.mode, &opts.value_arg) {
            (Some(m), Some((v, e))) => format!("SHOW\t{m}\t{v}\t{e}"),
            (Some(m), None) => format!("SHOW\t{m}"),
            (None, Some((v, e))) => format!("SHOW\tstandard\t{v}\t{e}"),
            (None, None) => "SHOW\t".to_string(),
        };
        match ipc::ask(&sock_path, &req, Duration::from_secs(3)) {
            AskResult::Reply(rep) if !rep.is_empty() => return 0,
            AskResult::Reply(_) | AskResult::NoReply => {
                eprintln!("nfua-calc: the running calculator does not answer");
                return 1;
            }
            AskResult::NoServer => {}
        }
        match InstanceLock::acquire_app("nfua-calc") {
            Ok(Some(lk)) => Some(lk),
            Ok(None) => {
                return if ipc::hand_over(&sock_path, &req, Duration::from_secs(8), Duration::from_secs(3)).is_some() {
                    0
                } else {
                    1
                };
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-calc-rs: X11 connect failed: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;
    let mut cfg_state = CalcSettings::load_from(&cfg_path);
    // Per-monitor scale: the scale of the monitor the window opens on (its saved spot, else the
    // pointer's monitor), from the WM's table; without one, the session scale as before.
    let saved_centre = cfg_state.geometry.map(|[x, y, w, h]| (x + w / 2, y + h / 2));
    let mut scale = env::var("NFUA_CALC_SCALE")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| (1.0..=4.0).contains(v))
        .unwrap_or_else(|| WindowScale::guess(&conn, screen_num, saved_centre));
    let pkeys = PhysicalKeys::from_connection(&conn);
    let atoms = match X11Atoms::intern(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("nfua-calc-rs: X11 atoms failed: {e}");
            return 1;
        }
    };

    let dark = opts
        .theme_override
        .unwrap_or_else(|| resolve_is_dark(&cfg_state.theme));
    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("nfua-calc-rs: TextEngine init failed");
            return 1;
        }
    };
    text.set_mode(match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });

    let mut st = AppState::from_settings(&cfg_state, dark);
    if let Some(ref m) = opts.mode {
        if let Some((mode_name, cat)) = resolve_mode_arg(m) {
            st.mode = mode_name;
            if let Some(c) = cat {
                st.conv.set_category(&c);
            }
        }
    }
    if let Some((ref frac_s, ref expr_s)) = opts.value_arg {
        if let Some(v) = BigRat::parse_str(frac_s) {
            st.mode = "standard".into();
            st.std_calc
                .set_value(v, (!expr_s.is_empty()).then(|| expr_s.clone()));
        }
    }

    // Initial geometry from settings (or spacious Code C defaults)
    let (min_wl, min_hl) = st.min_size_logical();
    let min_w = px(min_wl as f32, scale);
    let min_h = px(min_hl as f32, scale);
    let default_w = px(384.0, scale);
    let default_h = match st.mode.as_str() {
        "programmer" => px(660.0, scale),
        "scientific" => px(640.0, scale),
        _ => px(580.0, scale),
    };
    let full_screen = Rect { x: 0, y: 0, width: scr_w, height: scr_h };
    let wa = workarea(&conn, root, full_screen);
    let has_pos = cfg_state.geometry.is_some();
    // The saved place as it is, the saved size at the scale the window opens at.
    let wanted = cfg_state.geometry_at(scale).unwrap_or([
        wa.x + (wa.width - default_w) / 2,
        wa.y + (wa.height - default_h) / 2,
        default_w,
        default_h,
    ]);
    let [init_x, init_y, mut win_w, mut win_h] = fit_to_workarea(wanted, wa, min_w, min_h, scale);
    // A minimum larger than the fitted size would make the window manager grow it again.
    let (min_w, min_h) = (min_w.min(win_w), min_h.min(win_h));
    let mut normal_rect: [i32; 4] = [init_x, init_y, win_w, win_h];
    // The scale `normal_rect`'s size was measured at: it stays the old one while the window is
    // maximized or compact on a monitor of another scale.
    let mut normal_scale = scale;
    let mut compact_saved_rect: Option<([i32; 4], f32)> = None;

    let win = match conn.generate_id() {
        Ok(id) => id,
        Err(e) => {
            eprintln!("nfua-calc-rs: generate_id(win) failed: {e}");
            return 1;
        }
    };
    let gc = match conn.generate_id() {
        Ok(id) => id,
        Err(e) => {
            eprintln!("nfua-calc-rs: generate_id(gc) failed: {e}");
            return 1;
        }
    };
    // Gate 3: Zero-flicker uncomposited X11 — BackPixmap::NONE + NorthWestGravity + graphics_exposures(0)
    // Gate 5: HiDPI themed cursor — inherit root desktop cursor (NONE, zero create_glyph_cursor!)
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
                | EventMask::LEAVE_WINDOW
                | EventMask::PROPERTY_CHANGE,
        );
    let _ = conn.create_window(
        depth,
        win,
        root,
        init_x as i16,
        init_y as i16,
        win_w as u16,
        win_h as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &aux,
    );
    let _ = conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0));
    // Before the first map: the WM then knows the window follows the scale of its monitor.
    let mut win_scale = WindowScale::attach(&conn, root, win, scale);
    set_window_title(&conn, win, &atoms, i18n::tr("Calculator"));
    set_wm_class(&conn, win, "nfua-calc", "nfua-calc");
    set_window_icon(&conn, win, &atoms);
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.wm_protocols,
        AtomEnum::ATOM,
        &[atoms.wm_delete_window],
    );
    // Gate 4: Set WM_NORMAL_HINTS + configure_window + paint initial frame BEFORE map_window!
    set_wm_normal_hints(
        &conn,
        win,
        if has_pos { Some((init_x, init_y)) } else { None },
        min_w,
        min_h,
    );
    set_initial_net_wm_state(&conn, win, &atoms, cfg_state.maximized);
    let _ = conn.configure_window(
        win,
        &ConfigureWindowAux::new()
            .x(init_x)
            .y(init_y)
            .width(win_w as u32)
            .height(win_h as u32),
    );

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, win_w as u32, win_h as u32);
    let mut hits: Vec<HitRect> = render(&mut surf, &mut text, &mut st, scale);

    let _ = conn.map_window(win);
    let _ = surf.present(&conn, win, gc, depth);
    let _ = conn.flush();
    let open_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;

    if let Some(ref sp) = opts.shot {
        let _ = surf.save_png(sp);
        println!(
            "{}",
            json!({
                "open_ms": open_ms,
                "mode": st.mode,
                "width": win_w,
                "height": win_h,
                "shot": sp,
            })
        );
        surf.release(&conn);
        return 0;
    }

    // IPC single-instance server (when not standalone)
    let mut ipc_server = if !opts.standalone {
        LineServer::bind(&sock_path).ok().flatten()
    } else {
        None
    };

    // Optional test control socket (`--test-sock`)
    let test_listener = opts.test_sock.as_ref().and_then(|p| {
        let _ = std::fs::remove_file(p);
        let l = UnixListener::bind(p).ok()?;
        let _ = l.set_nonblocking(true);
        Some(l)
    });

    let mut own_clip = String::new();
    let (rates_tx, rates_rx) = mpsc::channel::<Result<RatesRecord, String>>();

    let theme_path = theme::theme_file();
    let fonts_path = theme::fonts_file();
    let locale_path = i18n::locale_file();
    let mut theme_sig = config::signature(&theme_path);
    let mut fonts_sig = config::signature(&fonts_path);
    let mut last_sig_check = Instant::now();
    // inotify on theme.json / fonts.json / locale.json: zero idle wakeups. Without inotify fall back to a
    // 300 ms signature poll.
    let mut file_watcher = FileWatcher::new(&[theme_path.clone(), fonts_path.clone(), locale_path]).ok();
    let mut sig_dirty = false;
    // The rates thread writes one byte to `rates_wake_tx` after sending its result.
    let (rates_wake_rx, rates_wake_tx) = match UnixStream::pair() {
        Ok((a, b)) => {
            let _ = a.set_nonblocking(true);
            (Some(a), Some(b))
        }
        Err(_) => (None, None),
    };
    let mut rates_pending = 0usize;
    // An event x11rb had already buffered, found by the last check before sleeping.
    let mut stashed_ev: Option<Event> = None;
    let mut x_lost = false;

    let apply_mode_resize = |st: &mut AppState,
                             cfg_state: &mut CalcSettings,
                             old_mode: &str,
                             win_w: &mut i32,
                             win_h: &mut i32,
                             conn: &RustConnection,
                             scale: f32| {
        let maxed = is_window_maximized(conn, win, &atoms);
        if !st.compact && !maxed && old_mode != st.mode {
            cfg_state.remember_size(old_mode, (*win_w, *win_h), scale);
        }
        let (mwl, mhl) = st.min_size_logical();
        let mw = px(mwl as f32, scale);
        let mh = px(mhl as f32, scale);
        let mut target_w = *win_w;
        let mut target_h = *win_h;
        if let Some((sw, sh)) = cfg_state.size_at(&st.mode, scale) {
            if !st.compact && !maxed && old_mode != st.mode {
                target_w = sw;
                target_h = sh;
            }
        }
        target_w = target_w.max(mw);
        target_h = target_h.max(mh);
        if maxed || (target_w == *win_w && target_h == *win_h) {
            set_wm_normal_hints(conn, win, None, mw, mh);
            return;
        }
        let (ox, oy) = outer_frame_origin(conn, win, root, &atoms);
        let wa = workarea(conn, root, full_screen);
        let [fx, fy, fw, fh] = fit_to_workarea([ox, oy, target_w, target_h], wa, mw, mh, scale);
        set_wm_normal_hints(conn, win, None, mw.min(fw), mh.min(fh));
        *win_w = fw;
        *win_h = fh;
        let mut aux = ConfigureWindowAux::new().width(fw as u32).height(fh as u32);
        // Move only when the new size would otherwise reach under the taskbar.
        if (fx, fy) != (ox, oy) {
            aux = aux.x(fx).y(fy);
        }
        let _ = conn.configure_window(win, &aux);
        let _ = conn.flush();
    };

    let mut running = true;
    let xfd = conn.stream().as_raw_fd();
    let mut paint_ms_samples: Vec<f64> = Vec::with_capacity(256);

    while running && !STOP.load(Ordering::SeqCst) {
        let mut need_redraw = false;
        let mut did_work = false;

        // 1. Check flash timeout
        if let Some((_, until)) = &st.flash_key {
            if Instant::now() >= *until {
                st.flash_key = None;
                need_redraw = true;
            }
        }

        // 2. Check background currency rates job
        if let Some(mut w) = rates_wake_rx.as_ref() {
            let mut buf = [0u8; 64];
            while matches!(std::io::Read::read(&mut w, &mut buf), Ok(n) if n > 0) {}
        }
        while let Ok(res) = rates_rx.try_recv() {
            rates_pending = rates_pending.saturating_sub(1);
            match res {
                Ok(rec) => {
                    let _ = save_rates_cache(&rates_cache_file(), &rec);
                    st.cur.set_rates(Some(rec));
                    st.cur.status.clear();
                }
                Err(_) => {
                    st.cur.status = "failed".into();
                }
            }
            need_redraw = true;
        }

        // 3. Watch live theme.json / fonts.json (inotify, or every 300 ms without it)
        let sig_due = if file_watcher.is_some() {
            std::mem::take(&mut sig_dirty)
        } else {
            last_sig_check.elapsed() >= Duration::from_millis(300)
        };
        if sig_due {
            last_sig_check = Instant::now();
            let ns = config::signature(&theme_path);
            if ns != theme_sig {
                theme_sig = ns;
                let snap = theme::current_theme();
                if snap.accent != st.accent {
                    st.accent = snap.accent;
                    need_redraw = true;
                }
                if opts.theme_override.is_none() && st.theme_pref == "auto" {
                    let new_dark = resolve_is_dark("auto");
                    if new_dark != st.dark {
                        st.dark = new_dark;
                        need_redraw = true;
                    }
                }
            }
            let fs = config::signature(&fonts_path);
            if fs != fonts_sig {
                fonts_sig = fs;
                text.set_mode(match theme::font_smoothing() {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                });
                need_redraw = true;
            }
            let nl = i18n::reload_active_locale();
            if nl != locale_sig {
                locale_sig = nl;
                set_window_title(&conn, win, &atoms, i18n::tr("Calculator"));
                need_redraw = true;
            }
        }

        // 4. Handle single-instance IPC socket commands
        if let Some(ref mut srv) = ipc_server {
            let mut should_quit = false;
            // A handled request may have sent X11 queries whose replies left events buffered
            // inside x11rb, so treat it as work (re-check the event queue before sleeping).
            did_work |= srv.poll_once(|line, _pid| {
                let mut parts = line.splitn(3, '\t');
                let cmd = parts.next().unwrap_or("");
                let reply = match cmd {
                    "PING" => "PONG".to_string(),
                    "QUIT" => {
                        should_quit = true;
                        "OK".to_string()
                    }
                    "STATUS" => {
                        st.sync_to_settings(&mut cfg_state);
                        cfg_state.maximized = is_window_maximized(&conn, win, &atoms);
                        cfg_state.set_geometry(normal_rect, normal_scale);
                        let mut obj = serde_json::Map::new();
                        obj.insert("running".into(), json!(true));
                        obj.insert("pid".into(), json!(std::process::id()));
                        obj.insert("visible".into(), json!(true));
                        obj.insert("mode".into(), json!(st.mode));
                        for (k, v) in theme_status_fields() {
                            obj.insert(k, v);
                        }
                        obj.insert(
                            "settings".into(),
                            Value::Object(all_effective_settings(&cfg_state.to_map())),
                        );
                        serde_json::to_string(&Value::Object(obj)).unwrap_or_default()
                    }
                    "GET" => {
                        let key = parts.next().unwrap_or("");
                        st.sync_to_settings(&mut cfg_state);
                        cfg_state.set_geometry(normal_rect, normal_scale);
                        match get_effective_from_map(&cfg_state.to_map(), key) {
                            Some(v) => format!("OK\t{}", serde_json::to_string(&v).unwrap_or_default()),
                            None => format!("ERR unknown key: {key}"),
                        }
                    }
                    "SET" => {
                        let key = parts.next().unwrap_or("");
                        let val_s = parts.next().unwrap_or("");
                        let raw_v = serde_json::from_str::<Value>(val_s).unwrap_or_else(|_| json!(val_s));
                        match validate_setting(key, &raw_v) {
                            Ok(v) => {
                                let old_mode = st.mode.clone();
                                match key {
                                    "mode" => {
                                        if let Some(s) = v.as_str() {
                                            st.mode = s.to_string();
                                            apply_mode_resize(&mut st, &mut cfg_state, &old_mode, &mut win_w, &mut win_h, &conn, scale);
                                        }
                                    }
                                    "theme" => {
                                        if let Some(s) = v.as_str() {
                                            st.theme_pref = s.to_string();
                                            cfg_state.theme = s.to_string();
                                            st.dark = resolve_is_dark(s);
                                        }
                                    }
                                    "category" => {
                                        if let Some(s) = v.as_str() {
                                            st.conv.set_category(s);
                                        }
                                    }
                                    "programmer.word" => {
                                        if let Some(s) = v.as_str() { st.prog_calc.set_word(s); }
                                    }
                                    "programmer.base" => {
                                        if let Some(s) = v.as_str() { st.prog_calc.set_base(s); }
                                    }
                                    "programmer.shift" => {
                                        if let Some(s) = v.as_str() {
                                            st.prog_calc.shift_mode = s.to_string();
                                            st.prog_calc.carry = 0;
                                        }
                                    }
                                    "programmer.layout" => {
                                        if let Some(s) = v.as_str() {
                                            st.prog_layout_pref = s.to_string();
                                            if s != "auto" {
                                                st.prog_cur_layout = s.to_string();
                                            }
                                            apply_mode_resize(&mut st, &mut cfg_state, &old_mode, &mut win_w, &mut win_h, &conn, scale);
                                        }
                                    }
                                    "scientific.angle" => {
                                        if let Some(s) = v.as_str() { st.sci_calc.angle = s.to_string(); }
                                    }
                                    "currency.from" => {
                                        if let Some(s) = v.as_str() { st.cur.src = s.to_string(); }
                                    }
                                    "currency.to" => {
                                        if let Some(s) = v.as_str() { st.cur.dst = s.to_string(); }
                                    }
                                    "dock_tab" => {
                                        if let Some(s) = v.as_str() { st.dock_tab = s.to_string(); }
                                    }
                                    "maximized" => {
                                        if let Some(b) = v.as_bool() {
                                            set_net_wm_state(&conn, root, win, &atoms, b, atoms.net_wm_state_max_h, atoms.net_wm_state_max_v);
                                        }
                                    }
                                    "geometry" => {
                                        if let Ok([gx, gy, gw, gh]) = settings::parse_geometry_val(&v) {
                                            win_w = gw;
                                            win_h = gh;
                                            normal_rect = [gx, gy, gw, gh];
                                            normal_scale = scale;
                                            let _ = conn.configure_window(
                                                win,
                                                &ConfigureWindowAux::new().x(gx).y(gy).width(gw as u32).height(gh as u32),
                                            );
                                        }
                                    }
                                    _ => {}
                                }
                                CalcSettings::save_key(&cfg_path, key, v.clone());
                                need_redraw = true;
                                format!("OK\t{}", serde_json::to_string(&v).unwrap_or_default())
                            }
                            Err(e) => format!("ERR {e}"),
                        }
                    }
                    "STATE" => {
                        let (mwl, mhl) = st.min_size_logical();
                        json!({
                            "mode": st.mode,
                            "docked": st.is_docked(win_w, scale),
                            "layout": st.prog_cur_layout,
                            "layout_pref": st.prog_layout_pref,
                            "compact": st.compact,
                            "min": [px(mwl as f32, scale), px(mhl as f32, scale)],
                            "size": [win_w, win_h],
                            "maximized": is_window_maximized(&conn, win, &atoms),
                            "normal": normal_rect,
                            "display": st.current_display(),
                            "expression": st.current_expression(),
                        })
                        .to_string()
                    }
                    "SHOW" => {
                        let mode_arg = parts.next().unwrap_or("");
                        let rest = parts.next().unwrap_or("");
                        let old_mode = st.mode.clone();
                        if !mode_arg.is_empty() {
                            if let Some((mn, cat)) = resolve_mode_arg(mode_arg) {
                                st.mode = mn;
                                if let Some(c) = cat {
                                    st.conv.set_category(&c);
                                }
                                apply_mode_resize(&mut st, &mut cfg_state, &old_mode, &mut win_w, &mut win_h, &conn, scale);
                            }
                        }
                        if !rest.is_empty() {
                            let (num_s, expr_s) = rest.split_once('\t').unwrap_or((rest, ""));
                            if let Some(v) = BigRat::parse_str(num_s) {
                                st.mode = "standard".into();
                                st.std_calc.set_value(v, (!expr_s.is_empty()).then(|| expr_s.to_string()));
                            }
                        }
                        activate_window(&conn, root, win, &atoms);
                        need_redraw = true;
                        "OK".to_string()
                    }
                    _ => "ERR unknown command".to_string(),
                };
                Some(reply)
            });
            if should_quit {
                running = false;
            }
        }

        // 5. Handle `--test-sock` commands (for automated X11 tests & A/B benchmark)
        if let Some(ref listener) = test_listener {
            while let Ok((mut stream, _)) = listener.accept() {
                did_work = true;
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let Ok(cloned) = stream.try_clone() else {
                    continue;
                };
                let mut reader = BufReader::new(cloned);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() {
                    let cmd_line = line.trim();
                    let (cmd, arg) = cmd_line.split_once(' ').unwrap_or((cmd_line, ""));
                    let resp = match cmd {
                        "PING" => "PONG".to_string(),
                        "QUIT" => {
                            running = false;
                            "OK".to_string()
                        }
                        "THEME" => {
                            let low = arg.trim().to_ascii_lowercase();
                            if matches!(low.as_str(), "auto" | "light" | "dark") {
                                st.theme_pref = low.clone();
                                cfg_state.theme = low.clone();
                                st.dark = resolve_is_dark(&low);
                            } else {
                                st.dark = low != "light";
                            }
                            need_redraw = true;
                            "OK".to_string()
                        }
                        "PERF_RESET" => {
                            paint_ms_samples.clear();
                            "OK".to_string()
                        }
                        "PERF" => {
                            let mut s = paint_ms_samples.clone();
                            s.sort_by(|a, b| a.total_cmp(b));
                            let pct = |p: f64| -> f64 {
                                if s.is_empty() {
                                    return 0.0;
                                }
                                let idx = (((s.len() - 1) as f64) * p).round() as usize;
                                (s[idx.min(s.len() - 1)] * 1000.0).round() / 1000.0
                            };
                            json!({
                                "frames": s.len(),
                                "p50_ms": pct(0.50),
                                "p95_ms": pct(0.95),
                                "p99_ms": pct(0.99),
                                "max_ms": pct(1.00),
                            })
                            .to_string()
                        }
                        "MODE" => {
                            let old_mode = st.mode.clone();
                            if let Some((mn, cat)) = resolve_mode_arg(arg) {
                                st.mode = mn;
                                if let Some(c) = cat {
                                    st.conv.set_category(&c);
                                }
                                st.overlay_panel = None;
                                st.nav_open = false;
                                st.popup = PopupKind::None;
                                apply_mode_resize(&mut st, &mut cfg_state, &old_mode, &mut win_w, &mut win_h, &conn, scale);
                                need_redraw = true;
                                "OK".to_string()
                            } else {
                                "ERR unknown mode".to_string()
                            }
                        }
                        "RESIZE" => {
                            let mut nums = arg.split_whitespace().filter_map(|s| s.parse::<i32>().ok());
                            if let (Some(nw), Some(nh)) = (nums.next(), nums.next()) {
                                win_w = nw.max(200);
                                win_h = nh.max(200);
                                normal_rect[2] = win_w;
                                normal_rect[3] = win_h;
                                normal_scale = scale;
                                let _ = conn.configure_window(
                                    win,
                                    &ConfigureWindowAux::new().width(win_w as u32).height(win_h as u32),
                                );
                                let _ = conn.flush();
                                surf.ensure_size(&conn, win_w as u32, win_h as u32);
                                need_redraw = true;
                                "OK".to_string()
                            } else {
                                "ERR bad size".to_string()
                            }
                        }
                        "KEY" => {
                            st.act_key(arg.trim(), win_w, scale);
                            need_redraw = true;
                            "OK".to_string()
                        }
                        "SHOT" => {
                            if need_redraw {
                                surf.ensure_size(&conn, win_w as u32, win_h as u32);
                                hits = render(&mut surf, &mut text, &mut st, scale);
                                let _ = surf.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                                need_redraw = false;
                            }
                            match surf.save_png(Path::new(arg.trim())) {
                                Ok(()) => "OK".to_string(),
                                Err(e) => format!("ERR {e}"),
                            }
                        }
                        "STATE" => {
                            let (ox, oy) = outer_frame_origin(&conn, win, root, &atoms);
                            let mut btn_map = serde_json::Map::new();
                            for hr in &hits {
                                if let Some(ref kid) = hr.key_id {
                                    btn_map.insert(
                                        kid.clone(),
                                        json!([hr.x + hr.w / 2, hr.y + hr.h / 2]),
                                    );
                                }
                            }
                            json!({
                                "mode": st.mode,
                                "dark": st.dark,
                                "theme_pref": st.theme_pref,
                                "nav_open": st.nav_open,
                                "display": st.current_display(),
                                "expression": st.current_expression(),
                                "history_len": st.history_len(),
                                "memory_len": st.memory_len(),
                                "docked": st.is_docked(win_w, scale),
                                "compact": st.compact,
                                "win_id": win,
                                "geometry": [ox, oy, win_w, win_h],
                                "normal": normal_rect,
                                "word": st.prog_calc.word,
                                "base": st.prog_calc.base,
                                "angle": st.sci_calc.angle,
                                "buttons": btn_map,
                            })
                            .to_string()
                        }
                        _ => "ERR unknown".to_string(),
                    };
                    let _ = writeln!(stream, "{resp}");
                    let _ = stream.flush();
                }
            }
        }

        // 6. Drain X11 events (coalescing MotionNotify for zero flicker!)
        let mut last_motion: Option<(i32, i32)> = None;
        loop {
            let ev = match stashed_ev.take() {
                Some(ev) => ev,
                None => match conn.poll_for_event() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(e) => {
                        // X server gone: quit instead of spinning on a dead socket.
                        eprintln!("nfua-calc-rs: X11 connection lost: {e}");
                        x_lost = true;
                        running = false;
                        break;
                    }
                },
            };
            did_work = true;
            // Moved to a monitor of another scale: lay out again at the new scale. The WM sends the
            // matching size right behind it (ConfigureNotify below), so one paint covers both.
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                // Only the scale changes here: saved sizes keep the scale they were measured at
                // (converted when used), screen positions are never scaled.
                scale = ch.new;
                let (mwl, mhl) = st.min_size_logical();
                set_wm_normal_hints(&conn, win, None, px(mwl as f32, scale), px(mhl as f32, scale));
                need_redraw = true;
            }
            match ev {
                Event::Expose(_) => need_redraw = true,
                Event::ConfigureNotify(cn) => {
                    let nw = (cn.width as i32).max(1);
                    let nh = (cn.height as i32).max(1);
                    if nw != win_w || nh != win_h {
                        win_w = nw;
                        win_h = nh;
                        surf.ensure_size(&conn, win_w as u32, win_h as u32);
                        need_redraw = true;
                    }
                    if !st.compact && !is_window_maximized(&conn, win, &atoms) {
                        let (ox, oy) = outer_frame_origin(&conn, win, root, &atoms);
                        normal_rect = [ox, oy, win_w, win_h];
                        normal_scale = scale;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == atoms.wm_protocols
                        && cm.data.as_data32()[0] == atoms.wm_delete_window
                    {
                        running = false;
                    }
                }
                Event::SelectionRequest(req) => {
                    handle_selection_request(&conn, &atoms, &req, &own_clip);
                }
                Event::MotionNotify(mn) => {
                    last_motion = Some((mn.event_x as i32, mn.event_y as i32));
                }
                Event::LeaveNotify(_) => {
                    if st.sb_drag.is_none() {
                        last_motion = Some((-100, -100));
                    }
                }
                Event::ButtonPress(bp) => {
                    let (px_x, px_y) = (bp.event_x as i32, bp.event_y as i32);
                    st.mouse_pos = (px_x, px_y);
                    // Smooth unthrottled mouse wheel scroll (clamped to exact max_scroll)
                    if bp.detail == 4 || bp.detail == 5 {
                        let delta = if bp.detail == 4 {
                            -px(28.0, scale)
                        } else {
                            px(28.0, scale)
                        };
                        if st.nav_open {
                            if let Some(sb) = st.sb_nav {
                                let ns = (st.nav_scroll + delta).clamp(0, sb.max_scroll);
                                if ns != st.nav_scroll {
                                    st.nav_scroll = ns;
                                    need_redraw = true;
                                }
                            }
                        } else if matches!(st.popup, PopupKind::ConvUnits(_) | PopupKind::CurPicker(_)) {
                            if let Some(sb) = st.sb_popup {
                                let ns = (st.popup_scroll + delta).clamp(0, sb.max_scroll);
                                if ns != st.popup_scroll {
                                    st.popup_scroll = ns;
                                    need_redraw = true;
                                }
                            }
                        } else if st.overlay_panel.is_some() || st.is_docked(win_w, scale) {
                            if let Some(sb) = st.sb_side {
                                let ns = (st.side_scroll + delta).clamp(0, sb.max_scroll);
                                if ns != st.side_scroll {
                                    st.side_scroll = ns;
                                    need_redraw = true;
                                }
                            }
                        }
                        continue;
                    }
                    // Right-click on display -> Copy / Paste / About context menu
                    if bp.detail == 3 {
                        let (dx, dy, dw, dh) = st.last_display_rect;
                        if px_x >= dx && px_x < dx + dw && px_y >= dy && px_y < dy + dh {
                            st.clip_has_content = clipboard_has_owner(&conn, win, &atoms, &own_clip);
                            st.popup = PopupKind::ContextMenu(px_x, px_y);
                            need_redraw = true;
                        }
                        continue;
                    }
                    if bp.detail == 1 {
                        // Interactive scrollbars (respect overlay z-order: Nav > Popup > Side)
                        let active_sb = if st.about_open {
                            None
                        } else if st.nav_open {
                            st.sb_nav.map(|sb| (CalcScrollTarget::Nav, sb))
                        } else if st.popup != PopupKind::None {
                            st.sb_popup.map(|sb| (CalcScrollTarget::Popup, sb))
                        } else {
                            st.sb_side.map(|sb| (CalcScrollTarget::Side, sb))
                        };
                        if let Some((target, sb)) = active_sb {
                            if let Some((grab, jumped)) = sb.on_press(px_x, px_y) {
                                st.sb_drag = Some((target, grab));
                                if let Some(ns) = jumped {
                                    match target {
                                        CalcScrollTarget::Side => st.side_scroll = ns,
                                        CalcScrollTarget::Nav => st.nav_scroll = ns,
                                        CalcScrollTarget::Popup => st.popup_scroll = ns,
                                    }
                                }
                                need_redraw = true;
                                continue;
                            }
                        }
                        // Topmost hit (reverse order so overlays/popups win!)
                        for hr in hits.iter().rev() {
                            if hr.contains(px_x, px_y) {
                                if hr.enabled {
                                    st.pressed_key = hr.key_id.clone();
                                    need_redraw = true;
                                }
                                break;
                            }
                        }
                    }
                }
                Event::ButtonRelease(br) => {
                    if br.detail != 1 {
                        continue;
                    }
                    let (px_x, px_y) = (br.event_x as i32, br.event_y as i32);
                    st.mouse_pos = (px_x, px_y);
                    st.pressed_key = None;
                    if st.sb_drag.take().is_some() {
                        need_redraw = true;
                        continue;
                    }
                    let mut chosen: Option<HitAction> = None;
                    for hr in hits.iter().rev() {
                        if hr.contains(px_x, px_y) {
                            if hr.enabled {
                                chosen = Some(hr.action.clone());
                            }
                            break;
                        }
                    }
                    if let Some(act) = chosen {
                        let old_mode = st.mode.clone();
                        match act {
                            HitAction::MenuOpen => {
                                st.overlay_panel = None;
                                st.popup = PopupKind::None;
                                st.nav_open = true;
                                st.nav_scroll = 0;
                            }
                            HitAction::MenuClose => st.nav_open = false,
                            HitAction::ToggleCompact => {
                                toggle_compact(
                                    &mut st,
                                    &conn,
                                    root,
                                    win,
                                    &atoms,
                                    scale,
                                    &mut win_w,
                                    &mut win_h,
                                    &mut normal_rect,
                                    &mut normal_scale,
                                    &mut compact_saved_rect,
                                );
                            }
                            HitAction::ToggleTheme => {
                                let next_dark = !st.dark;
                                st.dark = next_dark;
                                st.theme_pref = if next_dark { "dark".into() } else { "light".into() };
                                cfg_state.theme = st.theme_pref.clone();
                                CalcSettings::save_key(&cfg_path, "theme", json!(st.theme_pref));
                            }
                            HitAction::SetTheme(pref) => {
                                st.theme_pref = pref.clone();
                                cfg_state.theme = pref.clone();
                                st.dark = resolve_is_dark(&pref);
                                CalcSettings::save_key(&cfg_path, "theme", json!(pref));
                            }
                            HitAction::ToggleOverlayHistory => {
                                if st.overlay_panel.as_deref() == Some("history") {
                                    st.overlay_panel = None;
                                } else {
                                    st.overlay_panel = Some("history".into());
                                    st.side_scroll = 0;
                                }
                            }
                            HitAction::OpenProgLayouts => {
                                st.popup = if st.popup == PopupKind::ProgLayouts {
                                    PopupKind::None
                                } else {
                                    PopupKind::ProgLayouts
                                };
                            }
                            HitAction::Key(k) => {
                                let is_cur_upd = st.mode == "currency" && k == "update";
                                st.act_key(&k, win_w, scale);
                                if is_cur_upd {
                                    rates_pending += 1;
                                    spawn_rates_fetch(
                                        rates_tx.clone(),
                                        rates_wake_tx.as_ref().and_then(|w| w.try_clone().ok()),
                                        rates_url(),
                                    );
                                }
                            }
                            HitAction::SelectBase(b) => st.prog_calc.set_base(&b),
                            HitAction::ToggleBit(bit) => st.prog_calc.toggle_bit(bit),
                            HitAction::SetShift(sm) => {
                                st.prog_calc.shift_mode = sm;
                                st.prog_calc.carry = 0;
                                if st.popup == PopupKind::ProgBitshift {
                                    st.popup = PopupKind::None;
                                }
                            }
                            HitAction::SetProgLayout(pref) => {
                                st.prog_layout_pref = pref.clone();
                                if pref != "auto" {
                                    st.prog_cur_layout = pref;
                                }
                                st.popup = PopupKind::None;
                                apply_mode_resize(&mut st, &mut cfg_state, &old_mode, &mut win_w, &mut win_h, &conn, scale);
                            }
                            HitAction::OpenUnitPicker(which) => {
                                st.popup = PopupKind::ConvUnits(which);
                                st.popup_scroll = 0;
                            }
                            HitAction::PickUnit(which, unit) => {
                                if which == 0 {
                                    st.conv.set_units(Some(unit), None);
                                } else {
                                    st.conv.set_units(None, Some(unit));
                                }
                                st.popup = PopupKind::None;
                            }
                            HitAction::OpenCurPicker(which) => {
                                st.popup = PopupKind::CurPicker(which);
                                st.cur_search.clear();
                                st.popup_scroll = 0;
                            }
                            HitAction::PickCur(which, code) => {
                                if which == 0 {
                                    st.cur.src = code;
                                } else {
                                    st.cur.dst = code;
                                }
                                st.popup = PopupKind::None;
                            }
                            HitAction::SwapValues => {
                                if st.mode == "converter" {
                                    st.conv.swap();
                                } else if st.mode == "currency" {
                                    st.cur.swap();
                                }
                            }
                            HitAction::SetDockTab(t) => {
                                st.dock_tab = t;
                                st.side_scroll = 0;
                            }
                            HitAction::HistoryPick(i) => {
                                match st.mode.as_str() {
                                    "standard" => {
                                        if let Some(it) = st.std_calc.history.items.get(i).cloned() {
                                            st.std_calc.set_value(it.value, Some(it.expr));
                                        }
                                    }
                                    "scientific" => {
                                        if let Some(it) = st.sci_calc.history.items.get(i).cloned() {
                                            st.sci_calc.set_value(it.value, Some(it.expr));
                                        }
                                    }
                                    _ => {}
                                }
                                st.overlay_panel = None;
                            }
                            HitAction::MemRecall(i) => {
                                match st.mode.as_str() {
                                    "standard" => st.std_calc.mem_recall(i),
                                    "scientific" => st.sci_calc.mem_recall(i),
                                    "programmer" => st.prog_calc.mem_recall(i),
                                    _ => {}
                                }
                                st.overlay_panel = None;
                            }
                            HitAction::MemMini(i, op) => match st.mode.as_str() {
                                "standard" => match op.as_str() {
                                    "mc" => st.std_calc.memory.clear(Some(i)),
                                    "mplus" => st.std_calc.mem_add(1, i),
                                    "mminus" => st.std_calc.mem_add(-1, i),
                                    _ => {}
                                },
                                "scientific" => match op.as_str() {
                                    "mc" => st.sci_calc.memory.clear(Some(i)),
                                    "mplus" => st.sci_calc.mem_add(1, i),
                                    "mminus" => st.sci_calc.mem_add(-1, i),
                                    _ => {}
                                },
                                "programmer" => match op.as_str() {
                                    "mc" => st.prog_calc.memory.clear(Some(i)),
                                    "mplus" => st.prog_calc.mem_add(1, i),
                                    "mminus" => st.prog_calc.mem_add(-1, i),
                                    _ => {}
                                },
                                _ => {}
                            },
                            HitAction::ClearSidePanel => {
                                let tab = st
                                    .overlay_panel
                                    .clone()
                                    .unwrap_or_else(|| st.dock_tab.clone());
                                if tab == "history" && st.has_history() {
                                    match st.mode.as_str() {
                                        "standard" => st.std_calc.history.clear(),
                                        "scientific" => st.sci_calc.history.clear(),
                                        _ => {}
                                    }
                                } else {
                                    match st.mode.as_str() {
                                        "standard" => st.std_calc.memory.clear(None),
                                        "scientific" => st.sci_calc.memory.clear(None),
                                        "programmer" => st.prog_calc.memory.clear(None),
                                        _ => {}
                                    }
                                }
                                st.overlay_panel = None;
                            }
                            HitAction::NavMode(m) => {
                                if st.compact && m != "standard" {
                                    toggle_compact(
                                        &mut st,
                                        &conn,
                                        root,
                                        win,
                                        &atoms,
                                        scale,
                                        &mut win_w,
                                        &mut win_h,
                                        &mut normal_rect,
                                        &mut normal_scale,
                                        &mut compact_saved_rect,
                                    );
                                }
                                st.mode = m;
                                st.nav_open = false;
                                st.overlay_panel = None;
                                apply_mode_resize(&mut st, &mut cfg_state, &old_mode, &mut win_w, &mut win_h, &conn, scale);
                            }
                            HitAction::NavConv(cat) => {
                                if st.compact {
                                    toggle_compact(
                                        &mut st,
                                        &conn,
                                        root,
                                        win,
                                        &atoms,
                                        scale,
                                        &mut win_w,
                                        &mut win_h,
                                        &mut normal_rect,
                                        &mut normal_scale,
                                        &mut compact_saved_rect,
                                    );
                                }
                                st.conv.set_category(&cat);
                                st.mode = "converter".into();
                                st.nav_open = false;
                                st.overlay_panel = None;
                                apply_mode_resize(&mut st, &mut cfg_state, &old_mode, &mut win_w, &mut win_h, &conn, scale);
                            }
                            HitAction::NavAbout => {
                                st.nav_open = false;
                                st.about_open = true;
                            }
                            HitAction::CtxCopy => {
                                own_clip = st.copy_text();
                                claim_clipboard(&conn, win, &atoms);
                                st.popup = PopupKind::None;
                            }
                            HitAction::CtxPaste => {
                                if let Some(txt) = read_clipboard(&conn, win, &atoms, &own_clip) {
                                    st.paste_text(&txt);
                                }
                                st.popup = PopupKind::None;
                            }
                            HitAction::CtxAbout => {
                                st.popup = PopupKind::None;
                                st.about_open = true;
                            }
                            HitAction::CloseOverlay => {
                                st.overlay_panel = None;
                                st.popup = PopupKind::None;
                            }
                            HitAction::CloseAbout => st.about_open = false,
                            HitAction::PopupBody => {}
                        }
                    }
                    need_redraw = true;
                }
                Event::KeyPress(kp) => {
                    let key = decode_key(&conn, &pkeys, kp.detail, kp.state);
                    // Currency picker search typing
                    if let PopupKind::CurPicker(which) = st.popup {
                        if key.keysym == XK_ESCAPE {
                            st.popup = PopupKind::None;
                            need_redraw = true;
                            continue;
                        }
                        if key.keysym == XK_BACKSPACE {
                            st.cur_search.pop();
                            need_redraw = true;
                            continue;
                        }
                        if key.keysym == XK_RETURN || key.keysym == XK_KP_ENTER {
                            let q = st.cur_search.trim().to_ascii_lowercase();
                            if let Some(first) = st.cur.codes().into_iter().find(|c| {
                                q.is_empty()
                                    || crate::engine::currency_name(c).to_ascii_lowercase().contains(&q)
                                    || c.to_ascii_lowercase() == q
                            }) {
                                if which == 0 { st.cur.src = first; } else { st.cur.dst = first; }
                                st.popup = PopupKind::None;
                                need_redraw = true;
                            }
                            continue;
                        }
                        if let Some(&ch) = key.chars.first() {
                            if !key.ctrl && !key.alt && (ch.is_alphanumeric() || ch == ' ' || ch == '-') {
                                st.cur_search.push(ch);
                                need_redraw = true;
                                continue;
                            }
                        }
                    }

                    if key.keysym == XK_F1 {
                        st.about_open = !st.about_open;
                        st.nav_open = false;
                        st.popup = PopupKind::None;
                        need_redraw = true;
                        continue;
                    }
                    if key.keysym == XK_ESCAPE {
                        if st.about_open {
                            st.about_open = false;
                            need_redraw = true;
                            continue;
                        }
                        if st.nav_open || st.overlay_panel.is_some() || st.popup != PopupKind::None {
                            st.nav_open = false;
                            st.overlay_panel = None;
                            st.popup = PopupKind::None;
                            need_redraw = true;
                            continue;
                        }
                    }
                    if st.about_open || st.nav_open {
                        continue;
                    }
                    // Global shortcuts (Alt+1/2/3/4, Alt+Up/Down, Ctrl+C/V/H/Shift+D)
                    if key.alt && !key.ctrl {
                        let old_mode = st.mode.clone();
                        match key.digit_key {
                            Some('1') => {
                                st.mode = "standard".into();
                                apply_mode_resize(&mut st, &mut cfg_state, &old_mode, &mut win_w, &mut win_h, &conn, scale);
                                need_redraw = true;
                                continue;
                            }
                            Some('2') => {
                                st.mode = "scientific".into();
                                apply_mode_resize(&mut st, &mut cfg_state, &old_mode, &mut win_w, &mut win_h, &conn, scale);
                                need_redraw = true;
                                continue;
                            }
                            Some('3') | Some('4') => {
                                st.mode = "programmer".into();
                                apply_mode_resize(&mut st, &mut cfg_state, &old_mode, &mut win_w, &mut win_h, &conn, scale);
                                need_redraw = true;
                                continue;
                            }
                            _ => {}
                        }
                        if key.keysym == XK_UP && st.mode == "standard" && !st.compact {
                            toggle_compact(&mut st, &conn, root, win, &atoms, scale, &mut win_w, &mut win_h, &mut normal_rect, &mut normal_scale, &mut compact_saved_rect);
                            need_redraw = true;
                            continue;
                        }
                        if key.keysym == XK_DOWN && st.compact {
                            toggle_compact(&mut st, &conn, root, win, &atoms, scale, &mut win_w, &mut win_h, &mut normal_rect, &mut normal_scale, &mut compact_saved_rect);
                            need_redraw = true;
                            continue;
                        }
                    }
                    if key.ctrl && !key.alt {
                        match key.letter {
                            Some('c') => {
                                own_clip = st.copy_text();
                                claim_clipboard(&conn, win, &atoms);
                                continue;
                            }
                            Some('v') => {
                                if let Some(txt) = read_clipboard(&conn, win, &atoms, &own_clip) {
                                    if st.paste_text(&txt) {
                                        need_redraw = true;
                                    }
                                }
                                continue;
                            }
                            Some('h') if st.has_history() => {
                                if st.is_docked(win_w, scale) {
                                    st.dock_tab = "history".into();
                                } else if st.overlay_panel.as_deref() == Some("history") {
                                    st.overlay_panel = None;
                                } else {
                                    st.overlay_panel = Some("history".into());
                                }
                                need_redraw = true;
                                continue;
                            }
                            Some('d') if key.shift && st.has_history() => {
                                match st.mode.as_str() {
                                    "standard" => st.std_calc.history.clear(),
                                    "scientific" => st.sci_calc.history.clear(),
                                    _ => {}
                                }
                                need_redraw = true;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    // Mode-specific key actions
                    if let Some(act) = map_page_key(&st.mode, &key) {
                        st.trigger_flash(&act);
                        st.act_key(&act, win_w, scale);
                        need_redraw = true;
                    }
                }
                _ => {}
            }
        }

        if let Some(pos) = last_motion {
            if let Some((target, grab)) = st.sb_drag {
                let sb_opt = match target {
                    CalcScrollTarget::Side => st.sb_side,
                    CalcScrollTarget::Nav => st.sb_nav,
                    CalcScrollTarget::Popup => st.sb_popup,
                };
                if let Some(sb) = sb_opt {
                    let ns = sb.drag_scroll(pos.1, grab);
                    let cur = match target {
                        CalcScrollTarget::Side => &mut st.side_scroll,
                        CalcScrollTarget::Nav => &mut st.nav_scroll,
                        CalcScrollTarget::Popup => &mut st.popup_scroll,
                    };
                    if *cur != ns {
                        *cur = ns;
                        need_redraw = true;
                    }
                }
            }
            if pos != st.mouse_pos {
                st.mouse_pos = pos;
                need_redraw = true;
            }
        }

        if need_redraw && running {
            did_work = true;
            let pt0 = Instant::now();
            surf.ensure_size(&conn, win_w as u32, win_h as u32);
            hits = render(&mut surf, &mut text, &mut st, scale);
            let _ = surf.present(&conn, win, gc, depth);
            let _ = conn.flush();
            let ms = pt0.elapsed().as_secs_f64() * 1000.0;
            if paint_ms_samples.len() < 4096 {
                paint_ms_samples.push(ms);
            }
        }

        // Re-check x11rb's internal event buffer immediately whenever we processed events
        // or sent synchronous X11 queries (.reply()), so buffered events never wait 50ms!
        if did_work && running {
            continue;
        }
        // QUIT from the IPC / test socket: leave now, poll(2) below may never return.
        if !running {
            break;
        }

        // Sleep in poll(2) until X11 / IPC / test socket / inotify / rates wake-up has input.
        // Idle = no timeout at all (0 wakeups); only a pending key flash, a missing inotify or
        // a rates fetch without a wake socket set a deadline. Signals interrupt poll(2) (EINTR).
        // Never sleep on events x11rb already read into its own buffer (e.g. during a reply).
        match conn.poll_for_event() {
            Ok(Some(ev)) => {
                stashed_ev = Some(ev);
                continue;
            }
            Ok(None) => {}
            Err(_) => {
                x_lost = true;
                break;
            }
        }
        let ipc_clients = ipc_server.as_ref().is_some_and(|srv| !srv.client_fds().is_empty());
        let timeout_ms = idle_poll_timeout(
            st.flash_key.as_ref().map(|(_, until)| *until),
            file_watcher.is_none(),
            (rates_pending > 0 && rates_wake_rx.is_none()) || ipc_clients,
            Instant::now(),
        );
        let mut fds = vec![libc::pollfd { fd: xfd, events: libc::POLLIN, revents: 0 }];
        let watch_idx = file_watcher.as_ref().map(|w| {
            fds.push(libc::pollfd { fd: w.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            fds.len() - 1
        });
        if let Some(ref w) = rates_wake_rx {
            fds.push(libc::pollfd { fd: w.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        if let Some(ref srv) = ipc_server {
            fds.push(libc::pollfd { fd: srv.listener_fd(), events: libc::POLLIN, revents: 0 });
            for cfd in srv.client_fds() {
                fds.push(libc::pollfd { fd: cfd, events: libc::POLLIN, revents: 0 });
            }
        }
        if let Some(ref tl) = test_listener {
            fds.push(libc::pollfd { fd: tl.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        // SAFETY: `fds` is a valid, live array of `fds.len()` pollfd entries.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc > 0 {
            if let (Some(i), Some(w)) = (watch_idx, file_watcher.as_mut()) {
                if fds[i].revents != 0 && !w.drain_changes().is_empty() {
                    sig_dirty = true;
                }
            }
        }
    }

    // Gate 4: Save exact outer geometry & state on exit! (Without X every query would answer
    // 0 / false, so only the non-geometry settings are saved then.)
    if x_lost {
        st.sync_to_settings(&mut cfg_state);
        cfg_state.save_to(&cfg_path);
        if let Some(ref p) = opts.test_sock {
            let _ = std::fs::remove_file(p);
        }
        return 1;
    }
    if !st.compact && !is_window_maximized(&conn, win, &atoms) {
        let (ox, oy) = outer_frame_origin(&conn, win, root, &atoms);
        normal_rect = [ox, oy, win_w, win_h];
        normal_scale = scale;
    }
    st.sync_to_settings(&mut cfg_state);
    cfg_state.maximized = is_window_maximized(&conn, win, &atoms) && !st.compact;
    // Saved with the scale its size was measured at, which is not the current one when the
    // window was maximized or compact on a monitor of another scale.
    cfg_state.set_geometry(normal_rect, normal_scale);
    if !st.compact && !cfg_state.maximized {
        cfg_state.remember_size(&st.mode, (win_w, win_h), scale);
    }
    cfg_state.save_to(&cfg_path);

    if let Some(ref p) = opts.test_sock {
        let _ = std::fs::remove_file(p);
    }
    surf.release(&conn);
    0
}

#[allow(clippy::too_many_arguments)]
fn toggle_compact(
    st: &mut AppState,
    conn: &RustConnection,
    root: u32,
    win: u32,
    atoms: &X11Atoms,
    scale: f32,
    win_w: &mut i32,
    win_h: &mut i32,
    normal_rect: &mut [i32; 4],
    normal_scale: &mut f32,
    compact_saved: &mut Option<([i32; 4], f32)>,
) {
    if !st.compact && st.mode != "standard" {
        return;
    }
    st.compact = !st.compact;
    st.overlay_panel = None;
    st.nav_open = false;
    st.popup = PopupKind::None;
    let (mwl, mhl) = st.min_size_logical();
    let mw = px(mwl as f32, scale);
    let mh = px(mhl as f32, scale);
    if st.compact {
        let (ox, oy) = outer_frame_origin(conn, win, root, atoms);
        *compact_saved = Some(([ox, oy, *win_w, *win_h], scale));
        *normal_rect = [ox, oy, *win_w, *win_h];
        *normal_scale = scale;
        *win_w = px(322.0, scale);
        *win_h = px(394.0, scale);
        set_wm_normal_hints(conn, win, None, mw, mh);
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new().width(*win_w as u32).height(*win_h as u32),
        );
        set_net_wm_state(conn, root, win, atoms, true, atoms.net_wm_state_above, 0);
    } else {
        set_net_wm_state(conn, root, win, atoms, false, atoms.net_wm_state_above, 0);
        // The size from before compact mode, at the scale the window has now.
        let back = compact_saved.map(|([x, y, w, h], at)| {
            let (w, h) = settings::ScaledSize::new(w, h, Some(at)).at(scale);
            [x, y, w, h]
        });
        let (back_w, back_h) = back.map_or((mw, mh), |[_, _, rw, rh]| (rw, rh));
        set_wm_normal_hints(conn, win, None, mw.min(back_w), mh.min(back_h));
        if let Some([rx, ry, rw, rh]) = back {
            *win_w = rw;
            *win_h = rh;
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new().x(rx).y(ry).width(rw as u32).height(rh as u32),
            );
        }
    }
    let _ = conn.flush();
}

fn map_page_key(mode: &str, k: &x11_util::CalcKey) -> Option<String> {
    match mode {
        "standard" => {
            if k.ctrl && !k.alt {
                return match k.letter {
                    Some('m') => Some("ms".into()),
                    Some('r') => Some("mr".into()),
                    Some('p') => Some("mplus".into()),
                    Some('q') => Some("mminus".into()),
                    Some('l') => Some("mc".into()),
                    _ => None,
                };
            }
            if k.alt {
                return None;
            }
            match k.keysym {
                XK_RETURN | XK_KP_ENTER => return Some("eq".into()),
                XK_BACKSPACE => return Some("bs".into()),
                XK_DELETE => return Some("ce".into()),
                XK_ESCAPE => return Some("clr".into()),
                XK_F9 => return Some("neg".into()),
                _ => {}
            }
            for &ch in &k.chars {
                if ch.is_ascii_digit() {
                    return Some(ch.to_string());
                }
                let a = match ch {
                    '.' | ',' => Some("point"),
                    '+' => Some("add"),
                    '-' => Some("sub"),
                    '*' => Some("mul"),
                    '/' => Some("div"),
                    '=' => Some("eq"),
                    '%' => Some("pct"),
                    '@' => Some("sqrt"),
                    'q' | 'Q' => Some("sqr"),
                    'r' | 'R' => Some("recip"),
                    _ => None,
                };
                if let Some(s) = a {
                    return Some(s.into());
                }
            }
            None
        }
        "scientific" => {
            if k.ctrl && !k.alt {
                if !k.shift {
                    match k.letter {
                        Some('m') => return Some("ms".into()),
                        Some('r') => return Some("mr".into()),
                        Some('p') => return Some("mplus".into()),
                        Some('q') => return Some("mminus".into()),
                        Some('l') => return Some("mc".into()),
                        _ => {}
                    }
                }
                let trig = match k.letter {
                    Some('s') => Some("sin"),
                    Some('o') => Some("cos"),
                    Some('t') => Some("tan"),
                    _ => None,
                };
                if let Some(t) = trig {
                    return Some(format!("{}{t}h", if k.shift { "a" } else { "" }));
                }
                return match k.letter {
                    Some('y') => Some("root".into()),
                    Some('g') => Some("exp10".into()),
                    Some('b') => Some("cbrt".into()),
                    _ => None,
                };
            }
            if k.alt {
                return None;
            }
            match k.keysym {
                XK_RETURN | XK_KP_ENTER => return Some("eq".into()),
                XK_BACKSPACE => return Some("bs".into()),
                XK_DELETE => return Some("ce".into()),
                XK_ESCAPE => return Some("clear".into()),
                XK_F9 => return Some("neg".into()),
                XK_F3 => return Some("DEG".into()),
                XK_F4 => return Some("RAD".into()),
                XK_F5 => return Some("GRAD".into()),
                _ => {}
            }
            if k.shift {
                match k.letter {
                    Some('s') => return Some("asin".into()),
                    Some('o') => return Some("acos".into()),
                    Some('t') => return Some("atan".into()),
                    Some('n') => return Some("powe".into()),
                    _ => {}
                }
            }
            for &ch in &k.chars {
                if ch.is_ascii_digit() {
                    return Some(ch.to_string());
                }
                let a = match ch {
                    '.' | ',' => Some("point"),
                    '+' => Some("add"),
                    '-' => Some("sub"),
                    '*' => Some("mul"),
                    '/' => Some("div"),
                    '=' => Some("eq"),
                    '%' => Some("mod"),
                    '@' => Some("sqrt"),
                    '#' => Some("cube"),
                    'q' => Some("sqr"),
                    'r' => Some("recip"),
                    'y' | '^' => Some("pow"),
                    '!' => Some("fact"),
                    'p' => Some("pi"),
                    'e' => Some("e"),
                    'x' => Some("exp"),
                    'l' => Some("log"),
                    'n' => Some("ln"),
                    's' => Some("sin"),
                    'o' => Some("cos"),
                    't' => Some("tan"),
                    '(' => Some("lpar"),
                    ')' => Some("rpar"),
                    '|' => Some("abs"),
                    'v' => Some("fe"),
                    _ => None,
                };
                if let Some(s) = a {
                    return Some(s.into());
                }
            }
            None
        }
        "programmer" => {
            if k.ctrl && !k.alt {
                return (k.letter == Some('m')).then(|| "ms".into());
            }
            if k.alt {
                return None;
            }
            match k.keysym {
                XK_F2 => return Some("w:DWORD".into()),
                XK_F3 => return Some("w:WORD".into()),
                XK_F4 => return Some("w:BYTE".into()),
                XK_F12 => return Some("w:QWORD".into()),
                XK_F5 => return Some("b:HEX".into()),
                XK_F6 => return Some("b:DEC".into()),
                XK_F7 => return Some("b:OCT".into()),
                XK_F8 => return Some("b:BIN".into()),
                XK_F9 => return Some("neg".into()),
                XK_RETURN | XK_KP_ENTER => return Some("eq".into()),
                XK_BACKSPACE => return Some("bs".into()),
                XK_DELETE => return Some("ce".into()),
                XK_ESCAPE => return Some("clear".into()),
                _ => {}
            }
            for &ch in &k.chars {
                if ch.is_ascii_digit() {
                    return Some(ch.to_string());
                }
                let up = ch.to_ascii_uppercase();
                if matches!(up, 'A' | 'B' | 'C' | 'D' | 'E' | 'F') {
                    return Some(up.to_string());
                }
                let a = match ch {
                    '+' => Some("add"),
                    '-' => Some("sub"),
                    '*' => Some("mul"),
                    '/' => Some("div"),
                    '%' => Some("mod"),
                    '=' => Some("eq"),
                    '(' => Some("lpar"),
                    ')' => Some("rpar"),
                    '&' => Some("AND"),
                    '|' => Some("OR"),
                    '^' => Some("XOR"),
                    '~' => Some("NOT"),
                    '<' => Some("lsh"),
                    '>' => Some("rsh"),
                    _ => None,
                };
                if let Some(s) = a {
                    return Some(s.into());
                }
            }
            None
        }
        "converter" => {
            if k.ctrl || k.alt {
                return None;
            }
            match k.keysym {
                XK_BACKSPACE => return Some("bs".into()),
                XK_DELETE | XK_ESCAPE => return Some("ce".into()),
                XK_F9 => return Some("neg".into()),
                _ => {}
            }
            for &ch in &k.chars {
                if ch.is_ascii_digit() {
                    return Some(ch.to_string());
                }
                if ch == '.' || ch == ',' {
                    return Some("point".into());
                }
            }
            None
        }
        "currency" => {
            if k.ctrl || k.alt {
                return None;
            }
            match k.keysym {
                XK_BACKSPACE => return Some("bs".into()),
                XK_DELETE | XK_ESCAPE => return Some("ce".into()),
                _ => {}
            }
            for &ch in &k.chars {
                if ch.is_ascii_digit() {
                    return Some(ch.to_string());
                }
                if ch == '.' || ch == ',' {
                    return Some("point".into());
                }
            }
            None
        }
        _ => None,
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-calc-rs 0.1.0");
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }

    // Headless --eval / --expr / --value (matches `run.py`)
    if matches!(
        args.first().map(|s| s.as_str()),
        Some("--eval" | "--expr" | "--value")
    ) {
        let flag = args[0].as_str();
        let mut angle = "DEG".to_string();
        let mut trimmed_len = args.len();
        if args.len() == 4 && args[2] == "--angle" {
            let au = args[3].to_ascii_uppercase();
            if matches!(au.as_str(), "DEG" | "RAD" | "GRAD") {
                angle = au;
                trimmed_len = 2;
            }
        }
        if trimmed_len != 2 {
            eprintln!("nfua-calc: {flag} needs one argument");
            std::process::exit(2);
        }
        let res = if flag == "--value" {
            parse_pasted(&args[1]).ok_or_else(|| "not a number".to_string())
        } else {
            evaluate(&args[1], &angle)
        };
        let v = match res {
            Ok(v) => v,
            Err(e) => {
                if flag == "--eval" {
                    println!("{{\"ok\": false}}");
                } else {
                    eprintln!("nfua-calc: {e}");
                }
                std::process::exit(1);
            }
        };
        if flag == "--eval" {
            let f = v.to_f64();
            let fv: Value = if f.is_finite() {
                json!(f)
            } else if f.is_nan() {
                json!("nan")
            } else if f.is_sign_positive() {
                json!("inf")
            } else {
                json!("-inf")
            };
            println!(
                "{}",
                json!({
                    "ok": true,
                    "value": fv,
                    "exact": fmt_number(&v, MAX_DIGITS, false),
                })
            );
            return;
        }
        let expr = if flag == "--expr" {
            let norm = args[1].split_whitespace().collect::<Vec<_>>().join(" ");
            format!("{} =", norm.trim_end_matches(['=', ' ']))
        } else {
            String::new()
        };
        let opts = LaunchOpts {
            mode: Some("standard".into()),
            value_arg: Some((v.to_fraction_str(), expr)),
            standalone: false,
            theme_override: None,
            shot: None,
            test_sock: None,
        };
        std::process::exit(run_gui(opts));
    }

    let standalone = args.iter().any(|a| a == "--standalone");
    let sock = calc_socket_path();
    let cfg = config_file();

    if wants_hook(&args) {
        std::process::exit(run_offline_or_online_hooks(&args, &sock, &cfg, standalone));
    }

    if args.iter().any(|a| a == "--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return;
    }

    // Parse launch options
    let mut mode: Option<String> = None;
    let mut theme_override: Option<bool> = None;
    let mut shot: Option<PathBuf> = None;
    let mut test_sock: Option<PathBuf> = env::var("NFUA_CALC_TEST_SOCK").ok().map(PathBuf::from);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                if i + 1 >= args.len() {
                    eprintln!("nfua-calc: --mode needs a name");
                    std::process::exit(2);
                }
                mode = Some(args[i + 1].clone());
                i += 1;
            }
            "--scientific" => mode = Some("scientific".into()),
            "--programmer" => mode = Some("programmer".into()),
            "--theme" if i + 1 < args.len() => {
                theme_override = Some(!args[i + 1].eq_ignore_ascii_case("light"));
                i += 1;
            }
            "--shot" if i + 1 < args.len() => {
                shot = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--test-sock" if i + 1 < args.len() => {
                test_sock = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }

    let _ = match_choice;
    let _ = MODES;
    let _ = FontRole::UiRegular;

    let opts = LaunchOpts {
        mode,
        value_arg: None,
        standalone,
        theme_override,
        shot,
        test_sock,
    };
    std::process::exit(run_gui(opts));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bigmath::{fmt_sci_number, sci_unary, BigRat};
    use crate::engine::{ConverterState, CurrencyState, ProgrammerCalc, ScientificCalc, StandardCalc};
    use crate::settings::ScaledSize;

    #[test]
    fn test_standard_exact_decimal_and_chaining() {
        let mut c = StandardCalc::new();
        // 0.1 + 0.2 = 0.3 (exact rational, zero float noise!)
        c.digit('0'); c.point(); c.digit('1');
        c.operator("+");
        c.digit('0'); c.point(); c.digit('2');
        c.equals();
        assert_eq!(c.display(), "0.3");
        assert_eq!(c.expression(), "0.1 + 0.2 =");

        // Repeat equals: 0.3 + 0.2 = 0.5
        c.equals();
        assert_eq!(c.display(), "0.5");

        // 1 / 3 * 3 = 1 (exact!)
        c.clear();
        c.digit('1'); c.operator("/"); c.digit('3'); c.operator("*"); c.digit('3'); c.equals();
        assert_eq!(c.display(), "1");

        // sqrt(2)^2 - 2 = 0 (residue cancellation!)
        c.clear();
        c.digit('2'); c.apply_unary("sqrt"); c.apply_unary("sqr");
        c.operator("-"); c.digit('2'); c.equals();
        assert_eq!(c.display(), "0");

        // Percentage: 200 + 15% = 230
        c.clear();
        c.digit('2'); c.digit('0'); c.digit('0');
        c.operator("+");
        c.digit('1'); c.digit('5'); c.percent();
        assert_eq!(c.display(), "30");
        c.equals();
        assert_eq!(c.display(), "230");
    }

    #[test]
    fn test_standard_memory_and_errors() {
        let mut c = StandardCalc::new();
        c.digit('1'); c.digit('2'); c.mem_store();
        c.digit('8'); c.mem_add(1, 0);
        c.clear();
        c.mem_recall(0);
        assert_eq!(c.display(), "20");

        // Division by zero & 0/0 undefined
        c.clear();
        c.digit('5'); c.operator("/"); c.digit('0'); c.equals();
        assert_eq!(c.display(), "Cannot divide by zero");

        c.clear();
        c.digit('0'); c.operator("/"); c.digit('0'); c.equals();
        assert_eq!(c.display(), "Result is undefined");
    }

    #[test]
    fn test_scientific_precedence_and_transcendentals() {
        let mut c = ScientificCalc::new();
        // 2 + 3 * 4 = 14 (precedence!)
        c.digit('2'); c.operator("+"); c.digit('3'); c.operator("*"); c.digit('4'); c.equals();
        assert_eq!(c.display(), "14");

        // (2 + 3) * 4 = 20
        c.clear();
        c.open_paren(); c.digit('2'); c.operator("+"); c.digit('3'); c.close_paren();
        c.operator("*"); c.digit('4'); c.equals();
        assert_eq!(c.display(), "20");

        // Exact textbook trig in DEG
        assert_eq!(fmt_sci_number(&sci_unary("sin", &BigRat::from_i64(30), "DEG").unwrap(), false), "0.5");
        assert_eq!(fmt_sci_number(&sci_unary("cos", &BigRat::from_i64(90), "DEG").unwrap(), false), "0");
        assert_eq!(fmt_sci_number(&sci_unary("tan", &BigRat::from_i64(45), "DEG").unwrap(), false), "1");
        assert!(sci_unary("tan", &BigRat::from_i64(90), "DEG").is_err());
        let half = BigRat::parse_decimal("0.5").unwrap();
        assert_eq!(fmt_sci_number(&sci_unary("asin", &half, "DEG").unwrap(), false), "30");

        // log10, ln, factorial, root
        assert_eq!(fmt_sci_number(&sci_unary("log", &BigRat::from_i64(1000), "DEG").unwrap(), false), "3");
        assert_eq!(fmt_sci_number(&sci_unary("fact", &BigRat::from_i64(5), "DEG").unwrap(), false), "120");
        assert_eq!(fmt_sci_number(&sci_unary("cbrt", &BigRat::from_i64(8), "DEG").unwrap(), false), "2");
        assert_eq!(fmt_sci_number(&sci_unary("cbrt", &BigRat::from_i64(-27), "DEG").unwrap(), false), "-3");
    }

    #[test]
    fn test_programmer_bases_words_and_bits() {
        let mut p = ProgrammerCalc::new();
        p.set_word("BYTE");
        p.set_base("HEX");
        p.digit('F'); p.digit('F');
        assert_eq!(p.in_base("HEX"), "FF");
        assert_eq!(p.in_base("DEC"), "-1");
        assert_eq!(p.in_base("BIN"), "1111 1111");

        // Bit toggle clears bit 0 -> FE (-2)
        p.toggle_bit(0);
        assert_eq!(p.in_base("HEX"), "FE");
        assert_eq!(p.in_base("DEC"), "-2");

        // Precedence: 1 OR 2 AND 0 = 1
        p.clear();
        p.set_base("DEC");
        p.digit('1'); p.operator("OR"); p.digit('2'); p.operator("AND"); p.digit('0'); p.equals();
        assert_eq!(p.display(), "1");

        // Paste hex prefix
        assert_eq!(p.parse("0x1A"), Some(26));
    }

    #[test]
    fn test_converter_and_currency() {
        let mut cv = ConverterState::new("Length");
        cv.digit('1');
        assert_eq!(cv.output_text(), "2.54");
        cv.swap();
        assert_eq!(cv.src(), "Centimeters");
        assert_eq!(cv.dst(), "Inches");
        assert_eq!(cv.output_text(), "1");

        cv.set_category("Temperature");
        cv.digit('3'); cv.digit('2');
        assert_eq!(cv.output_text(), "0");

        // Currency NBU JSON parse & cross rate
        let sample = r#"[{"cc":"USD","rate":40.0,"exchangedate":"02.12.2026"},{"cc":"EUR","rate":44.0,"exchangedate":"02.12.2026"}]"#;
        let rec = parse_nbu_json(sample).unwrap();
        let mut cur = CurrencyState::new();
        cur.set_rates(Some(rec));
        cur.src = "USD".into();
        cur.dst = "UAH".into();
        cur.digit('1'); cur.digit('0');
        assert_eq!(cur.output_text(), "400.00");
        assert_eq!(cur.rate_line(), "1 USD = 40 UAH");
    }

    #[test]
    fn test_eval_expressions() {
        assert_eq!(fmt_number(&evaluate("2 + 3 * 4", "DEG").unwrap(), MAX_DIGITS, false), "14");
        assert_eq!(fmt_number(&evaluate("15% of 80", "DEG").unwrap(), MAX_DIGITS, false), "12");
        assert_eq!(fmt_number(&evaluate("0.1 + 0.2", "DEG").unwrap(), MAX_DIGITS, false), "0.3");
        assert_eq!(fmt_number(&evaluate("sin(30) + cos(60)", "DEG").unwrap(), MAX_DIGITS, false), "1");
        assert_eq!(fmt_number(&evaluate("5! / 10", "DEG").unwrap(), MAX_DIGITS, false), "12");
        assert_eq!(fmt_number(&evaluate("|-42|", "DEG").unwrap(), MAX_DIGITS, false), "42");
        assert!(evaluate("1 / 0", "DEG").is_err());
    }

    const LAPTOP_WA: Rect = Rect { x: 0, y: 0, width: 1366, height: 728 };

    #[test]
    fn window_saved_on_4k_is_fitted_above_the_laptop_taskbar() {
        // Saved by an older version (no scale next to it): clamped only.
        let [x, y, w, h] = fit_to_workarea([1500, 600, 768, 1160], LAPTOP_WA, 320, 500, 1.0);
        assert!(x >= 0 && x + w <= 1366);
        assert!(y >= 0 && y + h + 36 <= 728, "bottom row under the taskbar: y={y} h={h}");
        // A window that already fits is not touched.
        let ok = [200, 60, 384, 580];
        assert_eq!(fit_to_workarea(ok, LAPTOP_WA, 320, 500, 1.0), ok);
        // Even a minimum taller than the screen gives way.
        let [_, y, _, h] = fit_to_workarea([0, 0, 425, 775], LAPTOP_WA, 425, 775, 1.25);
        assert!(y + h + 45 <= 728);
        // Taskbar at the top.
        let top = Rect { x: 0, y: 40, width: 1366, height: 728 };
        assert_eq!(fit_to_workarea([0, 0, 384, 580], top, 320, 500, 1.0)[1], 40);
    }

    #[test]
    fn saved_geometry_follows_the_ui_scale() {
        let mut s = CalcSettings {
            geometry: Some([1000, 400, 768, 1160]),
            geometry_scale: Some(2.0),
            ..CalcSettings::default()
        };
        s.sizes.insert("scientific".into(), ScaledSize::new(800, 1280, Some(2.0)));
        // Sizes follow the scale; the place is a screen position and stays where it is.
        assert_eq!(s.geometry_at(1.0), Some([1000, 400, 384, 580]));
        assert_eq!(s.size_at("scientific", 1.0), Some((400, 640)));
        assert_eq!(s.geometry_at(2.0), Some([1000, 400, 768, 1160]));
        assert_eq!(s.to_map()["geometry_scale"], json!(2.0));
        // Files without a scale: as they are.
        let old = CalcSettings { geometry: Some([1, 2, 768, 768]), ..CalcSettings::default() };
        assert_eq!(old.geometry_at(1.0), Some([1, 2, 768, 768]));
    }

    /// Maximized on a 200 % monitor, moved to a 100 % one, closed: the restore rectangle is still
    /// the 200 % one and is saved with 2.0, never labelled with the new scale (which doubled it).
    #[test]
    fn maximized_rescale_saves_the_restore_size_with_its_own_scale() {
        let dir = std::env::temp_dir().join(format!("nfua-calc-maxscale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("settings.json");
        let mut s = CalcSettings::default();
        // Normal at 200 %: 768x1160 at (900, 300). Then maximized and moved to the 100 % monitor:
        // the session's normal rect is untouched (it is only updated while normal), its scale too.
        let (normal_rect, normal_scale) = ([900, 300, 768, 1160], 2.0f32);
        s.set_geometry(normal_rect, normal_scale);
        s.maximized = true;
        s.save_to(&path);
        let back = CalcSettings::load_from(&path);
        assert_eq!(back.geometry, Some([900, 300, 768, 1160]));
        assert_eq!(back.geometry_scale, Some(2.0));
        // Opened next on the 100 % monitor: half the size, same place; on 200 %: as it was.
        assert_eq!(back.geometry_at(1.0), Some([900, 300, 384, 580]));
        assert_eq!(back.geometry_at(2.0), Some([900, 300, 768, 1160]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The event loop: a scale change touches no saved geometry and no normal rect; the rect is
    /// taken (with the scale of then) only while the window is normal; what is saved at exit is
    /// that rect with that scale.
    #[test]
    fn the_loop_saves_the_normal_rect_with_the_scale_it_was_measured_at() {
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let change = code.split("if let Some(ch) = win_scale.on_event(&conn, &ev) {").nth(1).unwrap();
        let change = &change[..change.find("match ev {").unwrap()];
        assert!(!change.contains("normal_rect") && !change.contains("normal_scale") && !change.contains("cfg_state"), "{change}");
        assert_eq!(code.matches("normal_rect = [ox, oy, win_w, win_h];").count(), 2);
        assert_eq!(code.matches("normal_rect = [ox, oy, win_w, win_h];\n                        normal_scale = scale;").count(), 1);
        assert_eq!(code.matches("normal_rect = [ox, oy, win_w, win_h];\n        normal_scale = scale;").count(), 1);
        assert!(code.contains("cfg_state.set_geometry(normal_rect, normal_scale);"));
        assert!(!code.contains("cfg_state.geometry = Some(normal_rect)"));
    }

    /// 125 / 150 / 175 % round trips: what is saved never drifts by a pixel.
    #[test]
    fn saved_sizes_never_drift_across_scale_round_trips() {
        for (a, b) in [(2.0f32, 1.25f32), (1.75, 1.0), (1.5, 2.0), (1.25, 1.75)] {
            for w in [383, 384, 401, 501, 801, 1161] {
                let mut s = CalcSettings::default();
                s.remember_size("standard", (w, w + 1), a);
                s.set_geometry([10, 20, w, w + 1], a);
                for _ in 0..20 {
                    // The window shows the converted size on the other monitor and comes back;
                    // each time the app remembers what it shows.
                    let there = s.size_at("standard", b).unwrap();
                    s.remember_size("standard", there, b);
                    let g = s.geometry_at(b).unwrap();
                    s.set_geometry(g, b);
                    let here = s.size_at("standard", a).unwrap();
                    s.remember_size("standard", here, a);
                    let g = s.geometry_at(a).unwrap();
                    s.set_geometry(g, a);
                }
                assert_eq!(s.size_at("standard", a), Some((w, w + 1)), "{a} <-> {b}, {w}");
                assert_eq!(s.geometry_at(a), Some([10, 20, w, w + 1]));
            }
        }
        // A real resize is taken as the new size.
        let mut s = CalcSettings::default();
        s.remember_size("standard", (801, 600), 2.0);
        s.remember_size("standard", (450, 300), 1.0);
        assert_eq!(s.size_at("standard", 2.0), Some((900, 600)));
    }

    #[test]
    fn sizes_of_other_scales_survive_a_save() {
        let dir = std::env::temp_dir().join(format!("nfua-calc-sizescale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("settings.json");
        let mut s = CalcSettings::default();
        s.set_geometry([0, 0, 768, 1160], 2.0);
        s.remember_size("standard", (768, 1160), 2.0);
        s.remember_size("scientific", (640, 900), 1.25);
        s.save_to(&path);
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["sizes"]["standard"], json!([768, 1160]), "the file's own scale: no third value");
        assert_eq!(raw["sizes"]["scientific"], json!([640, 900, 1.25]));
        let back = CalcSettings::load_from(&path);
        assert_eq!(back.sizes["scientific"], ScaledSize::new(640, 900, Some(1.25)));
        assert_eq!(back.sizes["standard"], ScaledSize::new(768, 1160, Some(2.0)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mode_tabs_stay_put_when_the_mode_changes() {
        let mut text = TextEngine::new(None).expect("TextEngine");
        for scale in [1.0f32, 1.5, 2.0] {
            for logical_w in [340, 384, 440, 479, 480, 520, 599, 600, 660, 768, 1000, 1400] {
                let w = px(logical_w as f32, scale);
                let mut surf = ShmSurface::new_offscreen(w as u32, px(700.0, scale) as u32);
                let mut st = AppState::from_settings(&CalcSettings::default(), true);
                let mut seen: Option<Vec<(i32, i32)>> = None;
                for layout in ["auto", "wide"] {
                    for mode in ["standard", "scientific", "programmer"] {
                        st.mode = mode.into();
                        st.prog_layout_pref = layout.into();
                        let hits = render(&mut surf, &mut text, &mut st, scale);
                        let tabs: Vec<(i32, i32)> = hits
                            .iter()
                            .filter(|h| h.key_id.as_deref().is_some_and(|k| k.starts_with("mode_")))
                            .map(|h| (h.x, h.w))
                            .collect();
                        assert_eq!(tabs.len(), 3, "w={logical_w} scale={scale} {mode}");
                        let first = seen.get_or_insert_with(|| tabs.clone());
                        assert_eq!(*first, tabs, "w={logical_w} scale={scale} {mode} {layout}");
                    }
                }
            }
        }
    }

    #[test]
    fn test_settings_validation_and_roundtrip() {
        assert_eq!(validate_setting("programmer.word", &json!("dword")).unwrap(), json!("DWORD"));
        assert_eq!(validate_setting("category", &json!("temperature")).unwrap(), json!("Temperature"));
        assert_eq!(validate_setting("currency.from", &json!("eur")).unwrap(), json!("EUR"));
        assert_eq!(validate_setting("theme", &json!("light")).unwrap(), json!("light"));
        assert_eq!(validate_setting("theme", &json!("DARK")).unwrap(), json!("dark"));
        assert_eq!(validate_setting("theme", &json!("Auto")).unwrap(), json!("auto"));
        assert!(validate_setting("theme", &json!("sepia")).is_err());
        assert!(validate_setting("theme", &json!(123)).is_err());
        assert_eq!(
            validate_setting("geometry", &json!("100,200,680,1120")).unwrap(),
            json!([100, 200, 680, 1120])
        );
        assert!(validate_setting("geometry", &json!([0, 0, -5, 100])).is_err());
        assert!(validate_setting("mode", &json!("bogus")).is_err());

        let kt = build_key_table();
        let kj = kt.keys_json();
        assert!(kj.as_object().is_some_and(|m| m.contains_key("theme")) || kt.markdown_table().contains("theme"));

        // Persistence roundtrip in isolated temp dir
        let dir = std::env::temp_dir().join(format!("nfua-rust-lab-calc-t1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let mut st = CalcSettings::default();
        assert_eq!(st.theme, "auto");
        st.theme = "light".into();
        st.mode = "scientific".into();
        st.save_to(&path);

        let loaded = CalcSettings::load_from(&path);
        assert_eq!(loaded.theme, "light");
        assert_eq!(loaded.mode, "scientific");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_edge_case_torture_suite() {
        // Division by zero & 0/0
        assert!(evaluate("1 / 0", "DEG").is_err());
        assert!(evaluate("0 / 0", "DEG").is_err());

        // Domain errors: sqrt(-1), ln(0), ln(-5), tan(90), asin(2)
        assert!(evaluate("sqrt(-1)", "DEG").is_err());
        assert!(evaluate("ln(0)", "DEG").is_err());
        assert!(evaluate("ln(-5)", "DEG").is_err());
        assert!(evaluate("log(0)", "DEG").is_err());
        assert!(evaluate("log(-5)", "DEG").is_err());
        assert!(evaluate("tan(90)", "DEG").is_err());
        assert!(evaluate("asin(2)", "DEG").is_err());
        assert!(evaluate("acos(-2)", "DEG").is_err());
        assert!(evaluate("acosh(0.5)", "DEG").is_err());
        assert!(evaluate("atanh(1)", "DEG").is_err());
        assert!(evaluate("0 ^ -1", "DEG").is_err());

        // Huge exponents & factorials must fail fast (Overflow), never hang/OOM/panic
        let t_huge = Instant::now();
        assert!(evaluate("999999 ^ 999999", "DEG").is_err());
        assert!(evaluate("999999 ^ 5000", "DEG").is_err());
        assert!(evaluate("(10 ^ 5000) ^ 9999", "DEG").is_err());
        assert!(evaluate("2 ^ 100000", "DEG").is_err());
        assert!(evaluate("100000!", "DEG").is_err());
        assert!(evaluate("3250!", "DEG").is_err());
        assert!(evaluate("(-5)!", "DEG").is_err());
        assert!(t_huge.elapsed() < Duration::from_secs(1), "huge overflow checks must be fast");

        // Negative non-integer gamma via Euler reflection works cleanly
        assert!(bigmath::sci_gamma(&BigRat::parse_decimal("-40.5").unwrap()).is_ok());

        // Rational close to 1 with large integer power: (1.0001)^9999 ≈ 2.7178741394...
        let near_e = evaluate("1.0001 ^ 9999", "DEG").unwrap();
        let near_e_f = near_e.to_f64();
        assert!((near_e_f - 2.7178741394).abs() < 1e-6, "got {near_e_f}");

        // Exact decimal & rational identities
        assert_eq!(fmt_number(&evaluate("0.1 + 0.2", "DEG").unwrap(), MAX_DIGITS, false), "0.3");
        assert_eq!(fmt_number(&evaluate("1 / 3 * 3", "DEG").unwrap(), MAX_DIGITS, false), "1");

        // ((1+2)*(3+4)) nested 64 levels deep in evaluate()
        let nested_64 = format!("{}((1+2)*(3+4)){}", "(".repeat(64), ")".repeat(64));
        assert_eq!(fmt_number(&evaluate(&nested_64, "DEG").unwrap(), MAX_DIGITS, false), "21");

        // ((1+2)*(3+4)) nested 64 levels deep in ScientificCalc engine
        let mut sc = ScientificCalc::new();
        for _ in 0..64 {
            sc.open_paren();
        }
        sc.open_paren(); sc.digit('1'); sc.operator("+"); sc.digit('2'); sc.close_paren();
        sc.operator("*");
        sc.open_paren(); sc.digit('3'); sc.operator("+"); sc.digit('4'); sc.close_paren();
        for _ in 0..64 {
            sc.close_paren();
        }
        sc.equals();
        assert_eq!(sc.display(), "21");

        // 200 levels deep in evaluate() must cleanly reject without stack overflow
        let nested_200 = format!("{}1{}", "(".repeat(200), ")".repeat(200));
        assert!(evaluate(&nested_200, "DEG").is_err());

        // Extreme i64::MIN exponent parsing must not overflow-panic
        assert!(BigRat::parse_decimal("1e-9223372036854775808").is_none());
        assert!(BigRat::parse_decimal("1e9223372036854775807").is_none());
        assert!(BigRat::parse_decimal(&"9".repeat(12000)).is_none());

        // ScientificCalc malformed/tricky exponent key sequence
        sc.clear();
        sc.digit('5'); sc.exp_key(); sc.negate(); sc.backspace(); sc.digit('2'); sc.equals();
        assert!(sc.error.is_none());
    }

    #[test]
    fn test_programmer_64bit_overflows_and_memory() {
        let mut p = ProgrammerCalc::new();
        p.set_word("QWORD");
        p.set_base("HEX");
        // QWORD max (0x7FFF_FFFF_FFFF_FFFF) + 1 wraps to i64::MIN (-9223372036854775808)
        p.set_value(i64::MAX as i128, None);
        assert_eq!(p.in_base("DEC"), "9,223,372,036,854,775,807");

        // Bit-exact 64-bit QWORD memory store & recall (no 53-bit f64 rounding loss!)
        p.mem_store();
        p.clear();
        p.mem_recall(0);
        assert_eq!(p.value, i64::MAX as i128);
        assert_eq!(p.in_base("HEX"), "7FFF FFFF FFFF FFFF");

        p.operator("+");
        p.digit('1');
        p.equals();
        assert_eq!(p.value, i64::MIN as i128);
        assert_eq!(p.in_base("HEX"), "8000 0000 0000 0000");

        // i64::MIN / -1 wraps without panic, MOD -1 == 0
        p.operator("/");
        p.set_value(-1, None);
        p.equals();
        assert_eq!(p.value, i64::MIN as i128);

        p.set_value(i64::MIN as i128, None);
        p.operator("MOD");
        p.set_value(-1, None);
        p.equals();
        assert_eq!(p.value, 0);

        // Division by zero in Programmer mode
        p.set_value(42, None);
        p.operator("/");
        p.set_value(0, None);
        p.equals();
        assert_eq!(p.display(), "Cannot divide by zero");

        // DWORD, WORD, BYTE max + 1 wraparound
        for (word, max_v, min_v) in [
            ("DWORD", i32::MAX as i128, i32::MIN as i128),
            ("WORD", i16::MAX as i128, i16::MIN as i128),
            ("BYTE", i8::MAX as i128, i8::MIN as i128),
        ] {
            p.clear();
            p.set_word(word);
            p.set_value(max_v, None);
            p.operator("+");
            p.set_value(1, None);
            p.equals();
            assert_eq!(p.value, min_v, "{word} wraparound failed");
        }

        // Shifts with huge count >= word bits and all shift modes
        for sm in ["arithmetic", "logical", "rotate", "rotate_carry"] {
            p.clear();
            p.set_word("QWORD");
            p.shift_mode = sm.into();
            p.set_value(-42, None);
            if sm.starts_with("rotate") {
                p.rotate(true);
                p.rotate(false);
            } else {
                p.operator("RSH");
                p.set_value(1000, None);
                p.equals();
                assert!(p.error.is_none());
            }
        }
    }

    #[test]
    fn test_corrupt_settings_and_garbage_paste() {
        let dir = std::env::temp_dir().join(format!("nfua-rust-lab-calc-t2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");

        // 1. Truncated JSON
        std::fs::write(&path, b"{\"mode\": \"sci").unwrap();
        let s1 = CalcSettings::load_from(&path);
        assert_eq!(s1.mode, "standard");
        assert_eq!(s1.theme, "auto");

        // 2. Wrong types for every key
        std::fs::write(
            &path,
            br#"{"mode": 123, "theme": [1,2], "geometry": "bad", "maximized": "yes_no", "sizes": "oops"}"#,
        )
        .unwrap();
        let mut s2 = CalcSettings::load_from(&path);
        assert_eq!(s2.mode, "standard");
        assert_eq!(s2.theme, "auto");
        assert!(s2.geometry.is_none());
        assert!(!s2.maximized);

        // 3. Binary garbage -> recovers & overwrites cleanly on save
        std::fs::write(&path, [0xffu8, 0xfe, 0x00, 0x01, 0x7b]).unwrap();
        s2 = CalcSettings::load_from(&path);
        assert_eq!(s2.mode, "standard");
        s2.theme = "light".into();
        s2.save_to(&path);
        let recovered = CalcSettings::load_from(&path);
        assert_eq!(recovered.theme, "light");

        // 4. Empty & garbage clipboard paste across all 5 modes
        let mut app = AppState::from_settings(&recovered, false);
        let huge = "9".repeat(5000);
        let junk = ["", "   ", "hello world", "NaN", "Infinity", "-inf", "\0\x01\x02", &huge];
        for mode in MODES {
            app.mode = mode.into();
            for s in &junk {
                assert!(!app.paste_text(s), "mode {mode} accepted garbage {s:?}");
            }
        }

        // 5. Zero/tiny window dimensions layout safety
        for w in [0, 1, 10, 50, 320, 640, 1920] {
            let _ = app.is_docked(w, 2.0);
            let _ = app.dock_width(w, 2.0);
            app.update_prog_layout_for_width(w, 2.0);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_stress_10000_plus_math_ops_benchmark() {
        let t0 = Instant::now();
        let mut ops: usize = 0;

        // 1. StandardCalc: 4,000 ops (exact decimal, arithmetic, unary, memory)
        let mut std_c = StandardCalc::new();
        for i in 1..=1000i64 {
            std_c.set_value(BigRat::from_i64(i), None);
            std_c.operator("+");
            std_c.set_value(BigRat::parse_decimal("0.25").unwrap(), None);
            std_c.equals(); // op 1
            std_c.apply_unary("sqr"); // op 2
            std_c.operator("/");
            std_c.set_value(BigRat::from_i64(i + 1), None);
            std_c.equals(); // op 3
            std_c.mem_add(1, 0); // op 4
            assert!(std_c.error.is_none());
            ops += 4;
        }

        // 2. ScientificCalc: 2,000 ops (trig, log, pow, fact, precedence)
        for i in 1..=400i64 {
            let x = BigRat::from_i64((i % 89) + 1);
            let _ = sci_unary("sin", &x, "DEG").unwrap();
            let _ = sci_unary("cos", &x, "DEG").unwrap();
            let _ = sci_unary("log", &BigRat::from_i64(i * 10), "DEG").unwrap();
            let _ = sci_unary("fact", &BigRat::from_i64(i % 25), "DEG").unwrap();
            let _ = bigmath::sci_power(&BigRat::from_i64((i % 12) + 2), &BigRat::from_i64((i % 8) + 1)).unwrap();
            ops += 5;
        }

        // 3. ProgrammerCalc: 4,000 ops (64-bit bitwise, shifts, arithmetic, base formatting)
        let mut prog = ProgrammerCalc::new();
        for i in 1..=1000i128 {
            prog.set_value(i * 0x0101_0101_0101_i128, None);
            prog.operator("XOR");
            prog.set_value(0x55AA_55AA_55AA_55AA_i128, None);
            prog.equals(); // op 1
            prog.operator("LSH");
            prog.set_value(i % 17, None);
            prog.equals(); // op 2
            prog.toggle_bit((i % 64) as u32); // op 3
            let _ = prog.in_base("HEX");
            let _ = prog.in_base("BIN"); // op 4
            assert!(prog.error.is_none());
            ops += 4;
        }

        // 4. Converter: 2,400 ops across ALL 12 categories
        let mut cv = ConverterState::new("Length");
        for _ in 0..200 {
            for cat in CATEGORIES {
                cv.set_category(cat);
                cv.set_value(&BigRat::from_i64(100));
                let out = cv.output_text();
                assert!(!out.is_empty());
                cv.swap();
                ops += 1;
            }
        }

        let elapsed = t0.elapsed().as_secs_f64();
        let ops_per_sec = (ops as f64) / elapsed.max(1e-6);
        assert!(ops >= 12_000);
        eprintln!(
            "[calc-stress] {ops} mixed math ops completed in {:.2} ms ({:.0} ops/sec) — 0 panics",
            elapsed * 1000.0,
            ops_per_sec
        );
    }

    // --- 2026-12-03 manual QA regressions -----------------------------------------

    #[test]
    fn rad_trig_is_exact_at_multiples_of_half_pi() {
        use crate::bigmath::{pi_frac, sci_trig};
        let pi = pi_frac();
        let half = pi.div(&BigRat::from_i64(2)).unwrap();
        let zero = BigRat::zero();
        // sin(pi) used to show -6.2e-46 (pi is stored with 44 digits)
        assert_eq!(sci_trig("sin", &pi, "RAD").unwrap(), zero);
        assert_eq!(sci_trig("tan", &pi, "RAD").unwrap(), zero);
        assert_eq!(sci_trig("cos", &pi, "RAD").unwrap(), BigRat::from_i64(-1));
        assert_eq!(sci_trig("cos", &half, "RAD").unwrap(), zero);
        assert_eq!(sci_trig("sin", &half.neg(), "RAD").unwrap(), BigRat::from_i64(-1));
        assert_eq!(sci_trig("sin", &pi.mul(&BigRat::from_i64(100)), "RAD").unwrap(), zero);
        // tan(pi/2) / cot(pi) are undefined like tan(90 deg), not 3.2e45
        assert!(sci_trig("tan", &half, "RAD").is_err());
        assert!(sci_trig("cot", &pi, "RAD").is_err());
        // genuine tiny / near-pi inputs keep their real value
        let tiny = BigRat::parse_decimal("1e-40").unwrap();
        assert_eq!(sci_trig("sin", &tiny, "RAD").unwrap(), tiny);
        let near = BigRat::parse_decimal("3.14159265358979").unwrap();
        let s = sci_trig("sin", &near, "RAD").unwrap();
        assert!(!s.is_zero() && !s.neg, "sin(3.14159265358979) must stay ~3.2e-15");
        // the scientific keypad path shows a clean 0
        let mut c = ScientificCalc::new();
        c.angle = "RAD".into();
        c.constant("pi");
        c.apply("sin");
        assert_eq!(c.display(), "0");
    }

    #[test]
    fn dropdown_pill_label_never_runs_into_the_chevron() {
        use crate::ui::drop_label_width;
        let mut text = TextEngine::new(None).expect("TextEngine");
        for scale in [1.0f32, 1.5, 2.0] {
            for lab in ["Trigonometry", "Function", "Bitwise", "Bit shift"] {
                let bold = text.measure_width(lab, 13.0, scale, FontRole::UiBold);
                assert!(drop_label_width(&mut text, lab, scale) >= bold, "{lab} @ {scale}");
            }
            // Opening the flyout (bold label) must not change the pill size.
            let w = px(384.0, scale);
            let mut surf = ShmSurface::new_offscreen(w as u32, px(650.0, scale) as u32);
            for (mode, id, pk) in [
                ("scientific", "trig", PopupKind::SciTrig),
                ("scientific", "func", PopupKind::SciFunc),
                ("programmer", "bitwise", PopupKind::ProgBitwise),
                ("programmer", "bitshift", PopupKind::ProgBitshift),
            ] {
                let mut st = AppState::from_settings(&CalcSettings::default(), true);
                st.mode = mode.into();
                let rect = |hits: &[HitRect]| {
                    hits.iter()
                        .find(|h| h.key_id.as_deref() == Some(id))
                        .map(|h| (h.x, h.w))
                        .expect("pill hit rect")
                };
                let closed = rect(&render(&mut surf, &mut text, &mut st, scale));
                st.popup = pk;
                let open = rect(&render(&mut surf, &mut text, &mut st, scale));
                assert_eq!(closed, open, "{id} @ {scale}");
            }
        }
    }

    #[test]
    fn currency_status_wraps_instead_of_cutting_words() {
        use crate::engine::{CURRENCY_ERR_NONE, CURRENCY_ERR_UPDATE};
        use crate::ui::currency_info_lines;
        let mut text = TextEngine::new(None).expect("TextEngine");
        for scale in [1.0f32, 2.0] {
            for logical_w in [150, 190, 230, 300, 420] {
                let max_w = px(logical_w as f32, scale);
                // No rates yet: the whole hint must be readable over the 3 card lines.
                let lines = currency_info_lines(&mut text, "", CURRENCY_ERR_NONE, "", max_w, scale, 3);
                assert!(!lines.is_empty() && lines.len() <= 3);
                for ln in &lines {
                    let w = text.measure_width(&ln.text, ln.size, scale, ln.role);
                    assert!(w <= max_w, "{:?} is {w} > {max_w} @ {logical_w}x{scale}", ln.text);
                }
                if logical_w >= 190 {
                    let joined: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
                    assert_eq!(joined.join(" "), CURRENCY_ERR_NONE, "@ {logical_w}x{scale}");
                }
                // Rate + date + failure text: capped at 3 lines, overflow ends with an ellipsis.
                let lines = currency_info_lines(
                    &mut text, "1 UAH = 0.0241 USD", "Updated 03.12.2026", CURRENCY_ERR_UPDATE,
                    max_w, scale, 3,
                );
                assert!(lines.len() <= 3);
                for ln in &lines {
                    assert!(text.measure_width(&ln.text, ln.size, scale, ln.role) <= max_w);
                }
                let last = &lines.last().unwrap().text;
                if lines.len() == 3 && last != CURRENCY_ERR_UPDATE {
                    assert!(last.ends_with('\u{2026}'), "{last:?}");
                }
            }
        }
    }

    #[test]
    fn idle_poll_timeout_sleeps_forever_when_idle() {
        let now = Instant::now();
        // Idle with inotify + wake socket: no timeout at all (0 wakeups per second).
        assert_eq!(idle_poll_timeout(None, false, false, now), -1);
        // Key flash pending: wake right after its deadline, never earlier, never 0.
        let t = idle_poll_timeout(Some(now + Duration::from_millis(110)), false, false, now);
        assert_eq!(t, 111);
        assert_eq!(idle_poll_timeout(Some(now), false, false, now), 1);
        assert_eq!(idle_poll_timeout(Some(now - Duration::from_secs(5)), false, false, now), 1);
        // Absurd deadlines stay bounded.
        assert_eq!(idle_poll_timeout(Some(now + Duration::from_secs(3600)), false, false, now), 10_001);
        // Fallbacks: no inotify -> 300 ms, short poll -> 50 ms, the earliest deadline wins.
        assert_eq!(idle_poll_timeout(None, true, false, now), 300);
        assert_eq!(idle_poll_timeout(None, true, true, now), 50);
        assert_eq!(idle_poll_timeout(Some(now + Duration::from_millis(20)), true, true, now), 21);
    }

    #[test]
    fn oversized_saved_window_sizes_are_dropped() {
        let dir = std::env::temp_dir().join(format!("nfua-rust-lab-calc-sizes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            br#"{"sizes": {"standard": [99999999999, 600], "scientific": [-5, 600],
                 "programmer": [700, 900], "currency": [1, 2, 3, 4], "converter": [500, 500, 99],
                 "bogus": [500, 500]}}"#,
        )
        .unwrap();
        let s = CalcSettings::load_from(&path);
        assert!(!s.sizes.contains_key("standard"), "i64 that wraps in `as i32` must be rejected");
        assert!(!s.sizes.contains_key("scientific"));
        assert!(!s.sizes.contains_key("currency"), "four values");
        assert!(!s.sizes.contains_key("converter"), "a scale outside 0.5..=8");
        assert!(!s.sizes.contains_key("bogus"));
        assert_eq!(s.sizes.get("programmer").map(|v| (v.w, v.h)), Some((700, 900)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rates_fetch_wakes_the_loop_and_reports_bad_files() {
        let dir = std::env::temp_dir().join(format!("nfua-rust-lab-calc-rates-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("rates.json");
        std::fs::write(&bad, b"{\"truncated\": [").unwrap();
        let (tx, rx) = mpsc::channel();
        let (mut wake_rx, wake_tx) = UnixStream::pair().unwrap();
        // A local file URL: no network is touched.
        spawn_rates_fetch(tx, Some(wake_tx), format!("file://{}", bad.display()));
        wake_rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut b = [0u8; 1];
        assert_eq!(std::io::Read::read(&mut wake_rx, &mut b).unwrap(), 1, "thread must wake the loop");
        assert!(rx.try_recv().unwrap().is_err(), "corrupt rates file must be an error, not a panic");

        // An option-looking URL is refused before curl ever runs.
        let (tx, rx) = mpsc::channel();
        let (mut wake_rx, wake_tx) = UnixStream::pair().unwrap();
        spawn_rates_fetch(tx, Some(wake_tx), "-o/tmp/x".into());
        wake_rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(std::io::Read::read(&mut wake_rx, &mut b).unwrap(), 1);
        assert_eq!(rx.try_recv().unwrap().unwrap_err(), "unsupported rates URL");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_themes_warm_cream_pastels_and_toggle_maintain_wcag_and_no_specular() {
        use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};
        use nfua_common_rs::theme::contrast_ratio_rgb;
        use nfua_common_rs::themes_gallery::{all_themes, find_theme};

        for preset in all_themes() {
            let full = preset.modern_colors_map();
            let mut legacy = full.clone();
            legacy.remove("key_num");
            legacy.remove("key_op");

            for (kind, ov) in [("full", &full), ("legacy", &legacy)] {
                let mut tok = ModernTokens::for_palette(
                    preset.modern_palette_id(),
                    !preset.dark_mode,
                    preset.accent_hex,
                );
                tok.apply_overrides(ov);
                let pal = crate::ui::Palette::from_tokens(tok);

                assert!(
                    contrast_ratio_rgb(pal.tok.text, pal.tok.key_num) >= 4.5,
                    "{} {kind} text/key_num",
                    preset.id
                );
                assert!(
                    contrast_ratio_rgb(pal.tok.text, pal.tok.key_op) >= 4.5,
                    "{} {kind} text/key_op",
                    preset.id
                );
                assert!(
                    contrast_ratio_rgb(pal.tok.text, pal.num_hover) >= 4.5,
                    "{} {kind} text/num_hover",
                    preset.id
                );
                assert!(
                    contrast_ratio_rgb(pal.tok.text, pal.num_press) >= 4.5,
                    "{} {kind} text/num_press",
                    preset.id
                );
                assert!(
                    contrast_ratio_rgb(pal.tok.text, pal.op_hover) >= 4.5,
                    "{} {kind} text/op_hover",
                    preset.id
                );
                assert!(
                    contrast_ratio_rgb(pal.accent_light, pal.tok.accent_soft) >= 4.5,
                    "{} {kind} accent_light/accent_soft",
                    preset.id
                );
                assert!(
                    contrast_ratio_rgb(pal.accent_light, pal.tok.card) >= 4.5,
                    "{} {kind} accent_light/card",
                    preset.id
                );
                assert!(
                    contrast_ratio_rgb(pal.tok.accent_ink, pal.eq_hover) >= 3.5,
                    "{} {kind} accent_ink/eq_hover",
                    preset.id
                );
            }
        }

        // Toggle dark while Warm Cream modern_colors is active -> no light-on-dark button smear
        let warm = find_theme("warm-cream").unwrap();
        let warm_map = warm.modern_colors_map();
        let mut dark_tok =
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, warm.accent_hex);
        dark_tok.apply_overrides(&warm_map);
        let dark_pal = crate::ui::Palette::from_tokens(dark_tok);
        assert!(!dark_pal.tok.is_light);
        assert!(contrast_ratio_rgb(dark_pal.tok.text, dark_pal.tok.key_num) >= 12.0);
        assert!(contrast_ratio_rgb(dark_pal.tok.text, dark_pal.tok.key_op) >= 12.0);

        // Render Standard calculator at 200% scale under dark palette & verify key "7" has no specular shelf
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let scale = 2.0f32;
        let w = px(360.0, scale) as u32;
        let h = px(560.0, scale) as u32;
        let mut surf = ShmSurface::new_offscreen(w, h);
        let mut st = AppState::from_settings(&CalcSettings::default(), true);
        let hits = render(&mut surf, &mut text, &mut st, scale);
        let key7 = hits
            .iter()
            .find(|hr| hr.key_id.as_deref() == Some("7"))
            .expect("key 7 hit");
        // 3 px inside top of key 7 should match key_num (not a brighter horizontal specular bar)
        let bw = 2;
        let px_at = |x: i32, y: i32| -> (u8, u8, u8) {
            let i = ((y as usize) * (surf.width() as usize) + x as usize) * 4;
            let b = surf.pixels();
            (b[i + 2], b[i + 1], b[i])
        };
        let center_top_y = key7.y + bw + 1;
        let sample_top = px_at(key7.x + key7.w / 2, center_top_y);
        let sample_below = px_at(key7.x + key7.w / 2, center_top_y + 4);
        assert_eq!(sample_top, sample_below, "dark digit button has no top grey specular shelf");
    }

    fn test_locale_guard(lang: &str) -> std::sync::MutexGuard<'static, ()> {
        static LOCALE_MTX: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCALE_MTX.lock().unwrap_or_else(|e| e.into_inner());
        let _ = nfua_common_rs::i18n::set_active_locale(lang);
        guard
    }

    #[test]
    fn test_i18n_uk_calc_homonyms_and_labels() {
        let _lg = test_locale_guard("uk");
        assert_eq!(crate::ui::category_label("Volume"), "Об'єм");
        assert_eq!(crate::ui::category_label("Power"), "Потужність");
        assert_eq!(crate::ui::category_label("Length"), "Довжина");
        assert_eq!(i18n::tr("Calculator"), "Калькулятор");
        assert_eq!(i18n::tr("Currency"), "Валюта");
        assert_eq!(i18n::tr(crate::engine::currency_name("USD")), "Сполучені Штати — долар");
        let _ = i18n::set_active_locale("en");
    }
}
