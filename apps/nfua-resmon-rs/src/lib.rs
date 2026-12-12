//! NFUA OS Resource Monitor (`nfua-resmon-rs`) — native X11 + MIT-SHM + FreeType
//! 1:1 drop-in rewrite of `nfua-resmon`.

mod actions;
mod details;
mod firewall;
mod format;
mod graph;
mod listing;
mod palette;
mod procfs;
mod sampler;
mod sockets;
mod table;
mod ui;
mod waitchain;

use std::collections::HashSet;
use std::env;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME,
    XK_RETURN, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::theme::{self, ThemeCache, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::CursorManager;
use nfua_common_rs::xkb;
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::graph::GraphSize;
use crate::sampler::{Sampler, Want};
use crate::table::TableState;
use crate::ui::{ResMonApp, ThemeSetting, APP_NAME, TAB_IDS, VERSION};

const XK_BACKSPACE: u32 = 0xff08;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_MENU: u32 = 0xff67;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const XK_F10: u32 = 0xffc7;

/// Longest handle search text (characters): keeps a held-down key from growing it forever.
const SEARCH_MAX_CHARS: usize = 256;
/// How often the shell theme / font files are checked for changes.
const THEME_CHECK: Duration = Duration::from_millis(500);

static GOT_TERM: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_term_sig(_sig: libc::c_int) {
    GOT_TERM.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_term_sig as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "graph_size",
        KeySpec::word(
            "medium",
            &["large", "medium", "small"],
            "size of the graphs (Views menu)",
        ),
    );
    t.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "light", "dark"],
            "look: follow the apps setting, or pinned light / dark (View > Theme)",
        ),
    );
    t.insert("refresh", KeySpec::Action { help: "read everything again now".into() });
    t
}

fn cfg_path() -> PathBuf {
    paths::config_dir(APP_NAME)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Config).join("nfua").join(APP_NAME))
        .join("settings.json")
}

fn state_path() -> PathBuf {
    paths::config_dir(APP_NAME)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Config).join("nfua").join(APP_NAME))
        .join("state.json")
}

fn stopped_state() -> Map<String, Value> {
    let mut st = Map::new();
    st.insert("visible".into(), json!(false));
    let setting = config::read(&cfg_path())
        .get("theme")
        .and_then(Value::as_str)
        .and_then(ThemeSetting::from_str_opt)
        .unwrap_or(ThemeSetting::Follow);
    let snap = theme::current_theme();
    let eff = match setting {
        ThemeSetting::Follow => snap.mode(ThemeTarget::Apps),
        ThemeSetting::Light => ThemeMode::Light,
        ThemeSetting::Dark => ThemeMode::Dark,
    };
    st.insert("theme".into(), json!(eff.as_str()));
    st.insert("theme_which".into(), json!("apps"));
    st.insert("theme_setting".into(), json!(setting.as_str()));
    st.insert("has_light".into(), json!(true));
    st
}

fn usage_text() -> &'static str {
    "Resource Monitor (NFUA OS): CPU, memory, disk and network use per process, live.\n\n\
     \tnfua-resmon [--tab overview|cpu|memory|disk|network] [--standalone]\n\
     \tnfua-resmon --list --json [--tab TAB[,TAB...]] [--interval S] [--filter PID,...]\n\
     \tnfua-resmon --plan end|end-tree|suspend|resume PID\n\
     \tnfua-resmon --end PID | --end-tree PID | --suspend PID | --resume PID [--yes]\n\
     \tnfua-resmon --status | --get KEY | --set KEY=VALUE | --keys [--json] | --do refresh\n\
     \tnfua-resmon --quit | --version | --help"
}

fn fail(msg: &str, code: i32) -> i32 {
    eprintln!("{APP_NAME}: {msg}");
    code
}

fn opt_value(args: &[String], name: &str) -> Result<Option<String>, i32> {
    if let Some(pos) = args.iter().position(|a| a == name) {
        if pos + 1 >= args.len() {
            return Err(fail(&format!("{name} needs a value"), cli::USAGE));
        }
        return Ok(Some(args[pos + 1].clone()));
    }
    Ok(None)
}

fn parse_tabs(text: &str) -> Result<Vec<String>, i32> {
    let tabs: Vec<String> = text
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let bad: Vec<&str> = tabs
        .iter()
        .map(String::as_str)
        .filter(|t| !TAB_IDS.contains(t))
        .collect();
    if !bad.is_empty() {
        return Err(fail(
            &format!(
                "unknown tab {} (one of {})",
                bad.join(", "),
                TAB_IDS.join(", ")
            ),
            cli::USAGE,
        ));
    }
    Ok(tabs)
}

fn parse_pid(text: &str) -> Result<u32, i32> {
    if let Ok(pid) = text.parse::<u32>() {
        if pid > 0 {
            return Ok(pid);
        }
    }
    Err(fail(&format!("not a process number: {text:?}"), cli::USAGE))
}

fn run_cli_action(action: &str, pid: u32, yes: bool) -> i32 {
    let root = procfs::proc_root();
    let (comm, _argv, warning) = match actions::check(pid, None, &root, Some(action)) {
        Ok(v) => v,
        Err(why) => {
            println!("{}", json!({"action": action, "pid": pid, "done": false, "why": why}));
            return cli::REFUSED;
        }
    };
    if let Some(warn) = warning {
        if !yes {
            println!(
                "{}",
                json!({
                    "action": action, "pid": pid, "done": false,
                    "warning": warn,
                    "why": "protected: run again with --yes to go ahead"
                })
            );
            return cli::REFUSED;
        }
    }
    let Some(ident) = actions::identity(pid, &root) else {
        println!(
            "{}",
            json!({"action": action, "pid": pid, "done": false, "why": format!("Process {pid} has already ended.")})
        );
        return cli::REFUSED;
    };
    let mut targets = vec![(pid, ident.start)];
    if action == "end-tree" {
        let mut s = Sampler::new(None, None);
        s.tick(Want { procs: true, ..Want::NONE });
        let kids = details::children(&s.procs, pid);
        let mut list: Vec<(u32, u64)> = kids
            .into_iter()
            .filter_map(|c| s.procs.get(&c).map(|p| (c, p.start)))
            .collect();
        list.push((pid, ident.start));
        targets = list;
    }

    let mut errors = Map::new();
    for &(tp, ts) in &targets {
        let res = match action {
            "end" | "end-tree" => actions::end(tp, Some(ts), &root),
            "suspend" => actions::suspend(tp, Some(ts), &root),
            "resume" => actions::resume(tp, Some(ts), &root),
            _ => Err("unknown action".into()),
        };
        match res {
            Ok(s) if !s.is_empty() => {
                errors.insert(tp.to_string(), json!(s));
            }
            Err(e) => {
                errors.insert(tp.to_string(), json!(e));
            }
            _ => {}
        }
    }
    if action == "end" || action == "end-tree" {
        let dl = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dl && targets.iter().any(|&(p, st)| actions::alive(p, st, &root)) {
            std::thread::sleep(Duration::from_millis(50));
        }
        for &(p, st) in &targets {
            if actions::alive(p, st, &root) {
                let _ = actions::kill(p, Some(st), &root);
            }
        }
    }
    let target_pids: Vec<u32> = targets.iter().map(|&(p, _)| p).collect();
    let done = errors.is_empty();
    println!(
        "{}",
        json!({
            "action": action,
            "pid": pid,
            "image": comm,
            "targets": target_pids,
            "done": done,
            "errors": Value::Object(errors),
        })
    );
    if done { cli::OK } else { cli::REFUSED }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    shm_surface::configure_glibc_allocator();
    // `args_os` + lossy: an argument that is not valid UTF-8 must give a clean usage error,
    // never the panic `env::args()` raises.
    let args: Vec<String> = env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let code = run(args);
    std::process::exit(code);
}

fn run(args: Vec<String>) -> i32 {
    let _ = i18n::reload_active_locale();
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{}", usage_text());
        return 0;
    }
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("{APP_NAME} {VERSION}");
        return 0;
    }

    let sock = ipc::socket_path(APP_NAME, false);
    let cfg = cfg_path();
    let keys = key_table();

    // Handle `--do refresh` explicitly before `cli::run_hooks`
    if args.first().map(String::as_str) == Some("--do") {
        let Some(act) = args.get(1).map(String::as_str) else {
            return fail("usage: nfua-resmon --do refresh", cli::USAGE);
        };
        if act != "refresh" {
            return fail(&format!("unknown action {act:?} (known: refresh)"), cli::REFUSED);
        }
        return match ipc::ask(&sock, "DO refresh", Duration::from_secs(5)) {
            AskResult::Reply(r) if r.starts_with("OK") => cli::OK,
            AskResult::Reply(r) => fail(r.trim_start_matches("ERR ").trim(), cli::REFUSED),
            AskResult::NoServer => fail("Resource Monitor is not running", cli::REFUSED),
            AskResult::NoReply => fail("the running app did not answer", cli::REFUSED),
        };
    }

    if let Some(first) = args.first() {
        if cli::HOOKS.contains(&first.as_str()) {
            let mut out = std::io::stdout();
            let mut err = std::io::stderr();
            if let Some(rc) = cli::run_hooks(
                &args,
                APP_NAME,
                &keys,
                Some(&sock),
                &cfg,
                true,
                stopped_state,
                || ipc::lock_pid(APP_NAME),
                &mut out,
                &mut err,
            ) {
                let _ = out.flush();
                let _ = err.flush();
                return rc;
            }
        }
    }

    if args.iter().any(|a| a == "--list") {
        if !args.iter().any(|a| a == "--json") {
            return fail("--list needs --json (the only output form)", cli::USAGE);
        }
        let tab_raw = match opt_value(&args, "--tab") {
            Ok(Some(v)) => v,
            Ok(None) => TAB_IDS.join(","),
            Err(rc) => return rc,
        };
        let tabs = match parse_tabs(&tab_raw) {
            Ok(t) => t,
            Err(rc) => return rc,
        };
        let interval = match opt_value(&args, "--interval") {
            Ok(Some(v)) => match v.parse::<f64>() {
                Ok(n) if n.is_finite() => n.clamp(0.2, 10.0),
                _ => return fail("--interval needs seconds", cli::USAGE),
            },
            Ok(None) => 1.0,
            Err(rc) => return rc,
        };
        let filter_pids = match opt_value(&args, "--filter") {
            Ok(Some(flt)) => {
                let mut set = HashSet::new();
                for part in flt.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    match parse_pid(part) {
                        Ok(p) => {
                            set.insert(p);
                        }
                        Err(rc) => return rc,
                    }
                }
                Some(set)
            }
            Ok(None) => None,
            Err(rc) => return rc,
        };
        let snap = listing::snapshot(&tabs, interval, filter_pids.as_ref());
        println!("{}", serde_json::to_string_pretty(&snap).unwrap_or_else(|_| "{}".into()));
        return 0;
    }

    if args.first().map(String::as_str) == Some("--plan") {
        if args.len() != 3 || !matches!(args[1].as_str(), "end" | "end-tree" | "suspend" | "resume") {
            return fail("--plan end|end-tree|suspend|resume PID", cli::USAGE);
        }
        let pid = match parse_pid(&args[2]) {
            Ok(p) => p,
            Err(rc) => return rc,
        };
        let procs_map = if args[1] == "end-tree" {
            let mut s = Sampler::new(None, None);
            s.tick(Want { procs: true, ..Want::NONE });
            Some(s.procs)
        } else {
            None
        };
        let obj = actions::plan(&args[1], pid, None, procs_map.as_ref());
        println!("{}", serde_json::to_string_pretty(&obj).unwrap_or_else(|_| "{}".into()));
        return 0;
    }

    if let Some(flag) = args.first().map(String::as_str) {
        let act = match flag {
            "--end" => Some("end"),
            "--end-tree" => Some("end-tree"),
            "--suspend" => Some("suspend"),
            "--resume" => Some("resume"),
            _ => None,
        };
        if let Some(action) = act {
            if args.len() < 2 || args[2..].iter().any(|a| a != "--yes") {
                return fail(&format!("{flag} PID [--yes]"), cli::USAGE);
            }
            let pid = match parse_pid(&args[1]) {
                Ok(p) => p,
                Err(rc) => return rc,
            };
            let yes = args.iter().any(|a| a == "--yes");
            return run_cli_action(action, pid, yes);
        }
    }

    if args.first().map(String::as_str) == Some("--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return 0;
    }

    let standalone = args.iter().any(|a| a == "--standalone");
    let tab_opt = match opt_value(&args, "--tab") {
        Ok(Some(t)) => match parse_tabs(&t) {
            Ok(list) => list.into_iter().next(),
            Err(rc) => return rc,
        },
        Ok(None) => None,
        Err(rc) => return rc,
    };
    for a in &args {
        if a.starts_with('-') && a != "--tab" && a != "--standalone" {
            return fail(&format!("unknown argument {a} (see --help)"), cli::USAGE);
        }
    }

    // Hand over to an already-running instance unless --standalone
    if !standalone {
        let show_cmd = format!("SHOW\t{}", tab_opt.as_deref().unwrap_or(""));
        match ipc::ask(&sock, &show_cmd, Duration::from_secs(5)) {
            AskResult::Reply(_) => return 0,
            AskResult::NoReply => {
                return fail("the open Resource Monitor does not answer", cli::REFUSED);
            }
            AskResult::NoServer => {}
        }
    }

    run_gui(tab_opt, standalone)
}

fn run_gui(initial_tab: Option<String>, standalone: bool) -> i32 {
    install_signal_handlers();

    let sock = ipc::socket_path(APP_NAME, false);
    let _lock = if standalone {
        None
    } else {
        match InstanceLock::acquire_app(APP_NAME) {
            Ok(Some(lk)) => Some(lk),
            Ok(None) => {
                let cmd = format!("SHOW\t{}", initial_tab.as_deref().unwrap_or(""));
                return if ipc::hand_over(&sock, &cmd, Duration::from_secs(8), Duration::from_secs(3)).is_some() {
                    0
                } else {
                    1
                };
            }
            Err(_) => None,
        }
    };

    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return fail("cannot connect to X11 display", 1);
    };
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let px = |v: i32| ((v as f32) * scale).round() as u32;

    let geom_store = WindowGeomStore::for_app(APP_NAME)
        .unwrap_or_else(|_| WindowGeomStore::from_path(cfg_path().with_file_name("windows.json")));
    let def_w = px(1080);
    let def_h = px(660);
    let saved = geom_store
        .load("main", scale)
        .unwrap_or_else(|| SavedGeom::new(px(120) as i32, px(80) as i32, def_w, def_h, false, scale));
    let min_w = px(640);
    let min_h = px(400);
    let (wx, wy, ww, wh) =
        window_geom::clamp_to_workarea(&conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h);

    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::FOCUS_CHANGE
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let Ok(win) = window_geom::create_zero_flicker_window(
        &conn, screen_num, wx, wy, ww, wh, min_w, min_h, None, ev_mask,
    ) else {
        return fail("failed to create X11 window", 1);
    };
    window_geom::set_wm_class(&conn, win.window, APP_NAME, APP_NAME);

    // Load settings & state
    let cfg_map = config::read(&cfg_path());
    let graph_size = cfg_map
        .get("graph_size")
        .and_then(Value::as_str)
        .and_then(GraphSize::from_str_opt)
        .unwrap_or(GraphSize::Medium);
    let theme_setting = cfg_map
        .get("theme")
        .and_then(Value::as_str)
        .and_then(ThemeSetting::from_str_opt)
        .unwrap_or(ThemeSetting::Follow);

    let mut theme_cache = ThemeCache::new();
    let snap = theme_cache.snapshot().clone();

    let mut app = ResMonApp::new(
        scale,
        ww,
        wh,
        graph_size,
        theme_setting,
        snap.apps_mode,
        snap.accent.clone(),
    );
    window_geom::set_window_title(&conn, win.window, &app.window_title());
    let mut last_locale_sig = file_sig(&i18n::locale_file());

    let st_map = config::read(&state_path());
    if let Some(secs) = st_map.get("sections").and_then(Value::as_object) {
        app.restore_sections(secs);
    }
    if let Some(saved_tab) = st_map.get("tab").and_then(Value::as_str) {
        app.set_tab_by_name(saved_tab);
    }
    if let Some(ref t) = initial_tab {
        app.set_tab_by_name(t);
    }

    // Initial two-sample bootstrap (first tick immediately, second quick tick after 180ms)
    app.refresh_now();

    let Some(mut text) = TextEngine::new(None) else {
        return fail("failed to initialize FreeType text engine", 1);
    };
    let mut icons = IconLoader::new();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(&conn);
    // Layout-aware text input for the handle search (Ukrainian group, AltGr, Caps Lock).
    let _ = xkb::enable_xkb_text_input(&conn);
    let level3_mask = xkb::level3_mask(&conn, &xkb::CoreKeymap::from_connection(&conn));
    let keys = key_table();

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    app.render(&mut surf, &mut text);
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    window_geom::raise_and_activate(&conn, win.root, win.window);
    shm_surface::trim_heap();

    let mut server = if standalone {
        None
    } else {
        LineServer::bind(&sock).ok().flatten()
    };

    let x11_fd = conn.stream().as_raw_fd();
    let mut next_tick = Instant::now() + Duration::from_millis(250);
    let mut first_fast_tick_done = false;
    let mut last_theme_check = Instant::now();
    let mut dirty = false;

    while !app.quit_requested && !GOT_TERM.load(Ordering::Relaxed) {
        // Drain all queued X11 events (coalescing MotionNotify so drag stays silky smooth!)
        let mut pending_motion: Option<(i32, i32)> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::MotionNotify(m) if m.event == win.window => {
                    pending_motion = Some((m.event_x as i32, m.event_y as i32));
                    continue;
                }
                _ => {
                    if let Some((mx, my)) = pending_motion.take() {
                        if app.on_motion(mx, my) {
                            dirty = true;
                        }
                        cursors.set(&conn, win.window, app.cursor_at(mx, my));
                    }
                }
            }
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    if e.count == 0 {
                        dirty = true;
                    }
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    let nw = (e.width as u32).max(1);
                    let nh = (e.height as u32).max(1);
                    if nw != app.width || nh != app.height {
                        app.width = nw;
                        app.height = nh;
                        // While unmapped the buffer stays released; MapNotify allocates it.
                        if !app.minimized {
                            surf.ensure_size(&conn, nw, nh);
                        }
                        dirty = true;
                    }
                }
                Event::FocusIn(e) if e.event == win.window => {
                    if !app.window_focused {
                        app.window_focused = true;
                        dirty = true;
                    }
                }
                Event::FocusOut(e) if e.event == win.window => {
                    if app.window_focused {
                        app.window_focused = false;
                        dirty = true;
                    }
                }
                Event::UnmapNotify(e) if e.window == win.window => {
                    app.minimized = true;
                    surf.release(&conn);
                    shm_surface::trim_heap();
                }
                Event::MapNotify(e) if e.window == win.window => {
                    app.minimized = false;
                    app.visible = true;
                    surf.ensure_size(&conn, app.width, app.height);
                    app.tick_on_redraw();
                    dirty = true;
                }
                Event::LeaveNotify(e) if e.event == win.window => {
                    if app.hover_pos != (-1, -1) && app.drag == ui::DragMode::None {
                        app.hover_pos = (-1, -1);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.type_ == win.wm_protocols
                        && cm.data.as_data32().first().copied() == Some(win.wm_delete_window)
                    {
                        app.quit_requested = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == win.window => {
                    let mx = bp.event_x as i32;
                    let my = bp.event_y as i32;
                    if WheelCoalescer::dir_from_button(bp.detail).is_some() {
                        let up = bp.detail == 4;
                        if app.on_wheel(mx, my, up) {
                            dirty = true;
                        }
                    } else if app.on_button_press(
                        &conn,
                        screen_num,
                        win.window,
                        &mut surf,
                        win.gc,
                        win.depth,
                        &mut text,
                        &mut icons,
                        theme_cache.snapshot().apps_mode,
                        bp.detail,
                        mx,
                        my,
                        bp.root_x as i32,
                        bp.root_y as i32,
                    ) {
                        dirty = true;
                        resync_pointer(&conn, win.window, &mut app, &mut cursors, (mx, my));
                    }
                }
                Event::ButtonRelease(br) if br.event == win.window => {
                    if br.detail == 1 && app.on_button_release() {
                        dirty = true;
                        cursors.set(&conn, win.window, app.cursor_at(br.event_x as i32, br.event_y as i32));
                    }
                }
                Event::KeyPress(kp) if kp.event == win.window => {
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let sym = pkeys.group0_keysym(kp.detail);

                    if sym == XK_F5 {
                        app.refresh_now();
                        dirty = true;
                    } else if sym == XK_F1 {
                        app.show_about(&conn, screen_num, win.window, &mut surf, win.gc, win.depth, &mut text);
                        let hp = app.hover_pos;
                        resync_pointer(&conn, win.window, &mut app, &mut cursors, hp);
                        dirty = true;
                    } else if sym == XK_MENU || (shift && sym == XK_F10) {
                        app.open_keyboard_context_menu(
                            &conn, screen_num, win.window, &mut surf, win.gc, win.depth, &mut text, &mut icons,
                        );
                        let hp = app.hover_pos;
                        resync_pointer(&conn, win.window, &mut app, &mut cursors, hp);
                        dirty = true;
                    } else if ctrl && sym == XK_TAB {
                        let next = if shift { (app.tab + 4) % 5 } else { (app.tab + 1) % 5 };
                        app.tab = next;
                        app.search_focused = false;
                        app.tick_on_redraw();
                        dirty = true;
                    } else if ctrl && (sym == b'q' as u32 || sym == b'Q' as u32) {
                        app.quit_requested = true;
                    } else if app.search_focused {
                        if sym == XK_ESCAPE {
                            app.search_focused = false;
                            dirty = true;
                        } else if sym == XK_RETURN {
                            app.run_handle_search();
                            dirty = true;
                        } else if sym == XK_BACKSPACE {
                            app.search_text.pop();
                            if app.search_text.is_empty() {
                                app.clear_handle_search();
                            }
                            dirty = true;
                        } else if !ctrl {
                            if let Some(ch) = decode_text_char(&conn, kp.detail, u16::from(kp.state), level3_mask) {
                                if push_search_char(&mut app.search_text, ch) {
                                    dirty = true;
                                }
                            }
                        }
                    } else {
                        let tab = app.tab;
                        let si = app.focused_sec[tab].min(app.sections[tab].len().saturating_sub(1));
                        match sym {
                            XK_UP => {
                                if let Some(t) = app.sections[tab][si].table.as_mut() {
                                    t.move_selection(-1, app.scale);
                                    dirty = true;
                                }
                            }
                            XK_DOWN => {
                                if let Some(t) = app.sections[tab][si].table.as_mut() {
                                    t.move_selection(1, app.scale);
                                    dirty = true;
                                }
                            }
                            XK_PAGE_UP => {
                                if let Some(t) = app.sections[tab][si].table.as_mut() {
                                    let page = (t.body_rect.h / TableState::row_height(app.scale)).max(1);
                                    t.move_selection(-page, app.scale);
                                    dirty = true;
                                }
                            }
                            XK_PAGE_DOWN => {
                                if let Some(t) = app.sections[tab][si].table.as_mut() {
                                    let page = (t.body_rect.h / TableState::row_height(app.scale)).max(1);
                                    t.move_selection(page, app.scale);
                                    dirty = true;
                                }
                            }
                            XK_HOME => {
                                if let Some(t) = app.sections[tab][si].table.as_mut() {
                                    t.select_index(0, app.scale);
                                    dirty = true;
                                }
                            }
                            XK_END => {
                                if let Some(t) = app.sections[tab][si].table.as_mut() {
                                    let last = t.rows.len().saturating_sub(1);
                                    t.select_index(last, app.scale);
                                    dirty = true;
                                }
                            }
                            XK_SPACE => {
                                let tick_key = app.sections[tab][si].table.as_ref().and_then(|t| {
                                    if !t.checkable {
                                        return None;
                                    }
                                    let r = t.selected_row()?;
                                    Some((r.pid?, r.start?))
                                });
                                if let Some(tk) = tick_key {
                                    if !app.ticked.remove(&tk) {
                                        app.ticked.insert(tk);
                                    }
                                    app.detail_for = None;
                                    app.refresh_tab_tables();
                                    dirty = true;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some((mx, my)) = pending_motion.take() {
            if app.on_motion(mx, my) {
                dirty = true;
            }
            cursors.set(&conn, win.window, app.cursor_at(mx, my));
        }

        // Handle IPC commands
        if let Some(ref mut srv) = server {
            let apps_mode = theme_cache.snapshot().apps_mode;
            let handled = srv.poll_once(|line, _pid| {
                let settings_snap = std::cell::RefCell::new(app.settings_map());
                let status_snap = app.status_map();
                let mut applied: Vec<(String, Value)> = Vec::new();
                if let Some(reply) = cli::serve_hook(
                    line,
                    &keys,
                    || settings_snap.borrow().clone(),
                    |k, val| {
                        match k {
                            "graph_size" => {
                                if val.as_str().and_then(GraphSize::from_str_opt).is_some() {
                                    settings_snap.borrow_mut().insert(k.to_string(), val.clone());
                                    applied.push((k.to_string(), val));
                                    return Ok(());
                                }
                                Err("invalid graph_size".into())
                            }
                            "theme" => {
                                if val.as_str().and_then(ThemeSetting::from_str_opt).is_some() {
                                    settings_snap.borrow_mut().insert(k.to_string(), val.clone());
                                    applied.push((k.to_string(), val));
                                    return Ok(());
                                }
                                Err("invalid theme".into())
                            }
                            _ => Err(format!("unknown key {k}")),
                        }
                    },
                    || status_snap.clone(),
                ) {
                    for (k, val) in applied {
                        if k == "graph_size" {
                            if let Some(sz) = val.as_str().and_then(GraphSize::from_str_opt) {
                                app.set_graph_size(sz);
                                save_settings(&app);
                                dirty = true;
                            }
                        } else if k == "theme" {
                            if let Some(ts) = val.as_str().and_then(ThemeSetting::from_str_opt) {
                                app.set_theme_setting(ts, apps_mode);
                                save_settings(&app);
                                dirty = true;
                            }
                        }
                    }
                    return Some(reply);
                }
                if line == "DO refresh" {
                    app.refresh_now();
                    dirty = true;
                    return Some("OK".into());
                }
                if let Some(rest) = line.strip_prefix("SHOW") {
                    let t = rest.strip_prefix('\t').unwrap_or("").trim();
                    if !t.is_empty() {
                        app.set_tab_by_name(t);
                    }
                    app.minimized = false;
                    app.visible = true;
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    dirty = true;
                    return Some("OK".into());
                }
                if line == "PING" {
                    return Some("PONG".into());
                }
                if line == "QUIT" {
                    app.quit_requested = true;
                    return Some("OK".into());
                }
                None
            });
            if handled {
                dirty = true;
            }
        }

        // Persist settings if changed via UI
        if app.config_dirty {
            save_settings(&app);
            app.config_dirty = false;
        }

        // Periodic 1s sampling timer + background results
        let now = Instant::now();
        if now >= next_tick {
            if !first_fast_tick_done {
                first_fast_tick_done = true;
                next_tick = now + Duration::from_secs(1);
                app.tick_timer();
                dirty = true;
            } else {
                next_tick = now + Duration::from_secs(1);
                app.tick_timer();
                if app.monitoring {
                    dirty = true;
                }
            }
        }
        if app.poll_background() {
            dirty = true;
        }

        // Check shell theme.json / fonts.json / locale.json every 500ms
        if now.duration_since(last_theme_check) >= THEME_CHECK {
            last_theme_check = now;
            if theme_cache.refresh() {
                let sn = theme_cache.snapshot().clone();
                app.update_theme(sn.apps_mode, &sn.accent);
                text.reload_smoothing();
                dirty = true;
            }
            let cur_locale_sig = file_sig(&i18n::locale_file());
            if cur_locale_sig != last_locale_sig {
                last_locale_sig = cur_locale_sig;
                let _ = i18n::reload_active_locale();
                app.on_locale_changed();
                window_geom::set_window_title(&conn, win.window, &app.window_title());
                dirty = true;
            }
        }

        // Nothing to draw into while unmapped (the buffer is released): skip the frame and
        // render once MapNotify brings the window back.
        if dirty && app.minimized {
            dirty = false;
        }
        if dirty {
            app.render(&mut surf, &mut text);
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            dirty = false;
        }

        if app.quit_requested || GOT_TERM.load(Ordering::Relaxed) {
            break;
        }

        // Sleep cleanly via poll(2) on X11 fd + IPC listener + IPC clients
        let timeout_ms = idle_timeout_ms(Instant::now(), next_tick, last_theme_check + THEME_CHECK);
        let mut fds = Vec::with_capacity(8);
        fds.push(libc::pollfd {
            fd: x11_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        if let Some(ref srv) = server {
            fds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                fds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        unsafe {
            libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms.max(1));
        }
    }

    // Save window geometry & section/tab state cleanly on exit
    if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window) {
        let maxd = window_geom::is_maximized(&conn, win.window);
        let _ = geom_store.save("main", SavedGeom::new(ox, oy, ow, oh, maxd, scale));
    }
    let mut st = config::read(&state_path());
    st.insert("tab".into(), json!(app.current_tab_name()));
    st.insert("sections".into(), Value::Object(app.save_sections_map()));
    let _ = config::atomic_write_json(&state_path(), &st);

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    0
}

/// After a click or a keyboard popup: re-read the pointer (a modal popup may have
/// held it while it moved) so hover highlights and the cursor shape match where the
/// mouse really is. `fallback` is used when the X server cannot be asked.
fn resync_pointer(
    conn: &RustConnection,
    win: u32,
    app: &mut ResMonApp,
    cursors: &mut CursorManager,
    fallback: (i32, i32),
) {
    let pos = match conn.query_pointer(win).ok().and_then(|c| c.reply().ok()) {
        Some(r) if r.same_screen => Some((r.win_x as i32, r.win_y as i32)),
        Some(_) => None,
        None => Some(fallback),
    };
    app.resync_hover(pos);
    let (cx, cy) = pos.unwrap_or((-1, -1));
    cursors.set(conn, win, app.cursor_at(cx, cy));
}

/// poll(2) timeout: sleep exactly until the next sampling tick or theme check, whichever
/// comes first (no fixed short cap, so an idle window wakes only when there is work).
/// Never 0 (no busy loop) and never above one second.
fn idle_timeout_ms(now: Instant, next_tick: Instant, next_theme: Instant) -> libc::c_int {
    let due = next_tick.min(next_theme);
    let ms = due.saturating_duration_since(now).as_millis().min(1000) as libc::c_int;
    ms.max(1)
}

/// Printable character for a KeyPress through the shared XKB rules. The key's row is read
/// fresh on each press (search typing only), so a live layout switch is never stale.
fn decode_text_char(conn: &RustConnection, kc: u8, state: u16, level3_mask: u16) -> Option<char> {
    if kc < conn.setup().min_keycode {
        return None;
    }
    let rep = conn.get_keyboard_mapping(kc, 1).ok()?.reply().ok()?;
    decode_key_row(kc, rep.keysyms_per_keycode as usize, rep.keysyms, state, level3_mask)
}

/// Pure part of [`decode_text_char`]: one keycode's keysym row → printable character.
fn decode_key_row(kc: u8, per: usize, row: Vec<u32>, state: u16, level3_mask: u16) -> Option<char> {
    let map = xkb::CoreKeymap::from_parts(kc, per, row);
    if map.is_empty() {
        return None;
    }
    xkb::keysym_to_char(map.lookup_with_level3(kc, state, level3_mask)).filter(|c| !c.is_control())
}

/// Append `ch` to the handle search text unless it is full; returns true when it changed.
fn push_search_char(text: &mut String, ch: char) -> bool {
    if ch.is_control() || text.chars().count() >= SEARCH_MAX_CHARS {
        return false;
    }
    text.push(ch);
    true
}

fn save_settings(app: &ResMonApp) {
    let mut m = Map::new();
    m.insert("graph_size".into(), json!(app.graph_size.as_str()));
    m.insert("theme".into(), json!(app.theme_setting.as_str()));
    let _ = config::merge_write(&cfg_path(), &m, &[], false);
}

fn file_sig(p: &std::path::Path) -> Option<(std::time::SystemTime, u64)> {
    let md = std::fs::metadata(p).ok()?;
    Some((md.modified().ok()?, md.len()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::{Mutex, MutexGuard};

    pub(crate) struct TestLocaleGuard {
        _lock: MutexGuard<'static, ()>,
        prev_code: String,
        prev_env: Option<OsString>,
    }

    impl Drop for TestLocaleGuard {
        fn drop(&mut self) {
            match &self.prev_env {
                Some(v) => env::set_var("NFUA_LOCALE_FILE", v),
                None => env::remove_var("NFUA_LOCALE_FILE"),
            }
            let _ = i18n::set_active_locale(&self.prev_code);
        }
    }

    pub(crate) fn test_locale_guard(code: &str) -> TestLocaleGuard {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_code = i18n::active_locale();
        let prev_env = env::var_os("NFUA_LOCALE_FILE");
        let _ = i18n::set_active_locale(code);
        TestLocaleGuard {
            _lock: lock,
            prev_code,
            prev_env,
        }
    }

    #[test]
    fn test_idle_timeout_waits_for_the_next_job_only() {
        let now = Instant::now();
        // Next job 900 ms away: one long sleep, not four 250 ms wakeups.
        assert_eq!(idle_timeout_ms(now, now + Duration::from_millis(900), now + Duration::from_secs(5)), 900);
        assert_eq!(idle_timeout_ms(now, now + Duration::from_secs(5), now + Duration::from_millis(420)), 420);
        // Overdue jobs never give 0 (busy loop) and far ones are capped at one second.
        assert_eq!(idle_timeout_ms(now + Duration::from_secs(2), now, now), 1);
        assert_eq!(idle_timeout_ms(now, now + Duration::from_secs(60), now + Duration::from_secs(60)), 1000);
    }

    #[test]
    fn test_search_text_decodes_ukrainian_altgr_and_caps() {
        const G1: u16 = 1 << 13; // second XKB group (Ukrainian)
        const SHIFT: u16 = 1;
        const LOCK: u16 = 2;
        const MOD5: u16 = 0x80;
        // Row of keycode 43 under `us,ua`: h H / р Р (legacy Cyrillic keysyms).
        let row = vec![0x68, 0x48, 0x6d2, 0x6f2];
        assert_eq!(decode_key_row(43, 4, row.clone(), 0, MOD5), Some('h'));
        assert_eq!(decode_key_row(43, 4, row.clone(), SHIFT, MOD5), Some('H'));
        assert_eq!(decode_key_row(43, 4, row.clone(), G1, MOD5), Some('р'));
        assert_eq!(decode_key_row(43, 4, row.clone(), G1 | LOCK, MOD5), Some('Р'));
        // Empty / control rows type nothing instead of garbage.
        assert_eq!(decode_key_row(43, 0, Vec::new(), 0, MOD5), None);
        assert_eq!(decode_key_row(43, 2, vec![0xff0d, 0], 0, MOD5), None);
    }

    #[test]
    fn test_search_text_is_capped_and_rejects_controls() {
        let mut s = String::new();
        assert!(push_search_char(&mut s, 'ї'));
        assert!(!push_search_char(&mut s, '\u{7f}'));
        assert!(!push_search_char(&mut s, '\n'));
        for _ in 0..1000 {
            push_search_char(&mut s, 'x');
        }
        assert_eq!(s.chars().count(), SEARCH_MAX_CHARS);
        assert!(s.starts_with('ї'));
    }
}
