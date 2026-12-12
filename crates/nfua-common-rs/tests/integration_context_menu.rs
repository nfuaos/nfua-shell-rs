use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::text::{TextEngine, TextMode};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, GrabMode, GrabStatus,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

struct ProcGuard(Option<Child>);
impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            stop_child(&mut c);
        }
    }
}

/// Stop our own child by its PID: SIGTERM first so an Xvfb removes its own lock file and
/// socket; SIGKILL only if it hangs, and then remove the lock (and socket) that still names its
/// PID. A SIGKILLed server cannot clean up, and stale locks use up the hidden display range of
/// every later test run.
fn stop_child(c: &mut Child) {
    let pid = c.id();
    // SAFETY: plain kill(2) on the PID of our own child, which is not reaped yet.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if c.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = c.kill();
    let _ = c.wait();
    let Ok(rd) = std::fs::read_dir("/tmp") else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(n) = name.to_str().and_then(|s| s.strip_prefix(".X")?.strip_suffix("-lock")) else { continue };
        if std::fs::read_to_string(e.path()).ok().and_then(|t| t.trim().parse::<u32>().ok()) == Some(pid) {
            let _ = std::fs::remove_file(e.path());
            let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{n}"));
        }
    }
}

fn free_display() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(170);
    for _ in 0..30 {
        let d = NEXT.fetch_add(1, Ordering::Relaxed);
        if d < 199
            && !PathBuf::from(format!("/tmp/.X{d}-lock")).exists()
            && !PathBuf::from(format!("/tmp/.X11-unix/X{d}")).exists()
        {
            return d;
        }
    }
    panic!("no free Xvfb display");
}

#[test]
fn test_context_menu_raii_ungrab_and_png_render_on_xvfb() {
    let disp_n = free_display();
    let disp = format!(":{disp_n}");
    let _xvfb = ProcGuard(Some(
        Command::new("Xvfb")
            .args([&disp, "-screen", "0", "1920x1080x24", "-dpi", "192", "-nolisten", "tcp"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb"),
    ));
    let xsock = PathBuf::from(format!("/tmp/.X11-unix/X{disp_n}"));
    let t0 = Instant::now();
    while !xsock.exists() && t0.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(xsock.exists());

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("X11 connect");
    let mut text = TextEngine::new(None).expect("TextEngine");
    text.set_mode(TextMode::Smooth);
    let mut icons = IconLoader::new();

    let items = vec![
        MenuItem::submenu(
            "View",
            vec![
                MenuItem::action("view_large", "Large icons").with_mark(MenuMark::Radio),
                MenuItem::action("view_details", "Details"),
            ],
        ),
        MenuItem::action("refresh", "Refresh").with_shortcut("F5"),
        MenuItem::Separator,
        MenuItem::action("terminal", "Open Terminal Here").with_icon("utilities-terminal"),
        MenuItem::action("delete", "Delete").with_danger(),
    ];

    let shot = std::env::temp_dir().join(format!("nfua-rust-lab-ctx-{}.png", std::process::id()));
    context_menu::save_menu_png(&conn, &mut text, &mut icons, &items, Some(1), 2.0, &shot).unwrap();
    assert!(shot.is_file() && std::fs::metadata(&shot).unwrap().len() > 1500);
    let _ = std::fs::remove_file(&shot);

    // Show live modal menu briefly, let it dismiss cleanly, then prove ZERO leaked grabs!
    let res = context_menu::show_context_menu(
        &conn,
        screen_num,
        &mut text,
        &mut icons,
        &items,
        200,
        200,
        2.0,
        Some(Duration::from_millis(80)),
    );
    assert_eq!(res, None);

    // Independent X11 client must immediately succeed grabbing keyboard & pointer!
    let (conn2, scr2) = RustConnection::connect(Some(&disp)).expect("X11 client2");
    let root2 = conn2.setup().roots[scr2].root;
    let kg = conn2
        .grab_keyboard(true, root2, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(kg.status, GrabStatus::SUCCESS, "keyboard grab leaked!");
    let _ = conn2.ungrab_keyboard(x11rb::CURRENT_TIME);

    let pg = conn2
        .grab_pointer(
            true,
            root2,
            EventMask::BUTTON_PRESS,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(pg.status, GrabStatus::SUCCESS, "pointer grab leaked!");
    let _ = conn2.ungrab_pointer(x11rb::CURRENT_TIME);
}

#[test]
fn test_context_menu_pointer_grab_failure_closes_immediately() {
    let disp_n = free_display();
    let disp = format!(":{disp_n}");
    let _xvfb = ProcGuard(Some(
        Command::new("Xvfb")
            .args([&disp, "-screen", "0", "1280x720x24", "-dpi", "96", "-nolisten", "tcp"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb"),
    ));
    let xsock = PathBuf::from(format!("/tmp/.X11-unix/X{disp_n}"));
    let t0 = Instant::now();
    while !xsock.exists() && t0.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(xsock.exists());

    // Hold pointer grab from another client so popup pointer grab fails.
    let (blocker, bscr) = RustConnection::connect(Some(&disp)).expect("blocker X11");
    let broot = blocker.setup().roots[bscr].root;
    let pg = blocker
        .grab_pointer(
            false,
            broot,
            EventMask::BUTTON_PRESS,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(pg.status, GrabStatus::SUCCESS);
    let _ = blocker.flush();

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("X11 connect");
    let mut text = TextEngine::new(None).expect("TextEngine");
    let mut icons = IconLoader::new();
    let items = vec![MenuItem::action("refresh", "Refresh")];

    let started = Instant::now();
    // Pass max_wait = None: if failed pointer grab remained open it would block forever.
    let res = context_menu::show_context_menu(
        &conn,
        screen_num,
        &mut text,
        &mut icons,
        &items,
        100,
        100,
        1.0,
        None,
    );
    assert_eq!(res, None);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "pointer grab failure should abort quickly instead of hanging"
    );

    // Keyboard grab must also not be leaked when pointer grab failed.
    let kg = blocker
        .grab_keyboard(false, broot, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(kg.status, GrabStatus::SUCCESS, "keyboard grab leaked after pointer grab failure!");
    let _ = blocker.ungrab_keyboard(x11rb::CURRENT_TIME);
    let _ = blocker.ungrab_pointer(x11rb::CURRENT_TIME);
}

#[test]
fn test_context_menu_replays_unrelated_client_message() {
    let disp_n = free_display();
    let disp = format!(":{disp_n}");
    let _xvfb = ProcGuard(Some(
        Command::new("Xvfb")
            .args([&disp, "-screen", "0", "1280x720x24", "-dpi", "96", "-nolisten", "tcp"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb"),
    ));
    let xsock = PathBuf::from(format!("/tmp/.X11-unix/X{disp_n}"));
    let t0 = Instant::now();
    while !xsock.exists() && t0.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(xsock.exists());

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("X11 connect");
    let screen = &conn.setup().roots[screen_num];
    let host_win = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        host_win,
        screen.root,
        0,
        0,
        200,
        200,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
    )
    .unwrap();
    let msg_atom = conn
        .intern_atom(false, b"NFUA_TEST_DEFERRED_MSG")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let payload = [0x11223344u32, 0x55667788, 3, 4, 5];
    let cm = ClientMessageEvent::new(32, host_win, msg_atom, payload);
    conn.send_event(false, host_win, EventMask::NO_EVENT, cm).unwrap();
    conn.sync().unwrap();

    let mut text = TextEngine::new(None).expect("TextEngine");
    let mut icons = IconLoader::new();
    let items = vec![MenuItem::action("ok", "OK")];
    let res = context_menu::show_context_menu(
        &conn,
        screen_num,
        &mut text,
        &mut icons,
        &items,
        120,
        120,
        1.0,
        Some(Duration::from_millis(80)),
    );
    assert_eq!(res, None);

    conn.sync().unwrap();
    let mut saw_msg = false;
    while let Ok(Some(ev)) = conn.poll_for_event() {
        if let x11rb::protocol::Event::ClientMessage(ev) = ev {
            if ev.window == host_win && ev.type_ == msg_atom && ev.data.as_data32() == payload {
                saw_msg = true;
            }
        }
    }
    assert!(saw_msg, "unrelated ClientMessage must be replayed after menu closes, not dropped");
    let _ = conn.destroy_window(host_win);
}
