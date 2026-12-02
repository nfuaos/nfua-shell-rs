use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::shm_surface::{
    create_popup_window, PhysicalKeys, XK_DELETE, XK_DOWN, XK_ESCAPE, XK_UP,
};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, GrabMode, GrabStatus};
use x11rb::protocol::xtest;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_BACKSPACE: u32 = 0xff08;

struct HiddenXvfb {
    display: String,
    xvfb: Child,
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    data: PathBuf,
    runtime: PathBuf,
    daemon: Option<Child>,
}

impl HiddenXvfb {
    fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "nfua-rust-lab-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = root.join("config");
        let data = root.join("data");
        let runtime = root.join("runtime");
        fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
        fs::create_dir_all(cfg.join("nfua/clipboard")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            cfg.join("nfua/shell/theme.json"),
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
        fs::write(
            cfg.join("nfua/clipboard/clipboard.json"),
            r#"{"position":"screen"}"#,
        )
        .unwrap();

        let mut picked = None;
        // Strictly assigned display slice :250..:254
        for n in 250u32..=254 {
            let lock = format!("/tmp/.X{n}-lock");
            let sock = format!("/tmp/.X11-unix/X{n}");
            if Path::new(&lock).exists() || Path::new(&sock).exists() {
                continue;
            }
            let disp = format!(":{n}");
            let mut child = Command::new("prlimit")
                .args([
                    "--core=1:1",
                    "Xvfb",
                    &disp,
                    "-noreset",
                    "-screen",
                    "0",
                    "3840x2160x24",
                    "-dpi",
                    "96",
                    "-nolisten",
                    "tcp",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn Xvfb");
            let dl = Instant::now() + Duration::from_secs(3);
            let mut ready = false;
            while Instant::now() < dl {
                if Path::new(&sock).exists() {
                    ready = true;
                    break;
                }
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if ready {
                picked = Some((disp, child));
                break;
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let (display, xvfb) = picked.expect("no free Xvfb display in :250..:254");
        Self {
            display,
            xvfb,
            root,
            home,
            cfg,
            data,
            runtime,
            daemon: None,
        }
    }

    fn sock(&self) -> PathBuf {
        self.runtime.join("clip-test.sock")
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-clipboard-rs"));
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &self.display)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("QT_SCALE_FACTOR", "2")
            .env("NFUA_CLIPBOARD_SERVER", self.sock())
            .env("NFUA_CLIPBOARD_TEST", "1")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c
    }

    fn spawn_daemon(&mut self) {
        let child = self
            .cmd()
            .arg("--daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-clipboard-rs");
        self.daemon = Some(child);
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if ipc::ask(&self.sock(), "PING", Duration::from_millis(300))
                == AskResult::Reply("OK".into())
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("daemon never answered PING");
    }

    fn stats(&self) -> Value {
        let AskResult::Reply(s) = ipc::ask(&self.sock(), "STATS", Duration::from_secs(2)) else {
            panic!("STATS failed");
        };
        serde_json::from_str(&s).expect("valid stats json")
    }
}

impl Drop for HiddenXvfb {
    fn drop(&mut self) {
        if let Some(mut d) = self.daemon.take() {
            let _ = ipc::ask(&self.sock(), "QUIT", Duration::from_secs(1));
            let dl = Instant::now() + Duration::from_secs(1);
            while Instant::now() < dl {
                if d.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            let _ = d.kill();
            let _ = d.wait();
        }
        let xpid = self.xvfb.id() as libc::pid_t;
        if xpid > 1 {
            unsafe {
                libc::kill(xpid, libc::SIGTERM);
            }
            let dl = Instant::now() + Duration::from_secs(1);
            while Instant::now() < dl {
                if self.xvfb.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        let _ = self.xvfb.kill();
        let _ = self.xvfb.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn send_key(conn: &RustConnection, root: u32, kc: u8) {
    let _ = xtest::fake_input(conn, x11rb::protocol::xproto::KEY_PRESS_EVENT, kc, 0, root, 0, 0, 0);
    let _ = xtest::fake_input(conn, x11rb::protocol::xproto::KEY_RELEASE_EVENT, kc, 0, root, 0, 0, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(35));
}

fn send_click(conn: &RustConnection, root: u32, button: u8, x: i16, y: i16) {
    let _ = xtest::fake_input(conn, x11rb::protocol::xproto::MOTION_NOTIFY_EVENT, 0, 0, root, x, y, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(20));
    let _ = xtest::fake_input(conn, x11rb::protocol::xproto::BUTTON_PRESS_EVENT, button, 0, root, x, y, 0);
    let _ = xtest::fake_input(conn, x11rb::protocol::xproto::BUTTON_RELEASE_EVENT, button, 0, root, x, y, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(45));
}

#[test]
fn test_clipboard_full_x11_xtest_interactive_and_xfixes() {
    let mut env = HiddenXvfb::start("clip-xtest");
    env.spawn_daemon();

    // 1. CLI --keys / --status / --get / --set round-trip
    let keys_out = env.cmd().args(["--keys", "--json"]).output().unwrap();
    assert!(keys_out.status.success());
    let keys_json: Value = serde_json::from_slice(&keys_out.stdout).unwrap();
    assert!(keys_json.get("history_size").is_some());
    assert!(keys_json.get("position").is_some());

    let set_out = env.cmd().args(["--set", "history_size=40"]).output().unwrap();
    assert!(set_out.status.success());
    let get_out = env.cmd().args(["--get", "history_size"]).output().unwrap();
    assert!(get_out.status.success());
    assert_eq!(String::from_utf8_lossy(&get_out.stdout).trim(), "40");

    // 2. Live X11 XFixes capture from another X11 client + survival on exit!
    {
        let disp_clone = env.display.clone();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_bg = done.clone();
        let owner_thread = std::thread::spawn(move || {
            let (src_conn, src_scr) = RustConnection::connect(Some(&disp_clone)).unwrap();
            let mut src_clip = ClipboardManager::new(&src_conn).unwrap();
            let (src_win, _) = create_popup_window(
                &src_conn,
                src_scr,
                -20,
                -20,
                1,
                1,
                EventMask::PROPERTY_CHANGE,
            )
            .unwrap();
            src_clip.set_text(&src_conn, src_win, "Captured via XFixes!".into());
            while !done_bg.load(std::sync::atomic::Ordering::Relaxed) {
                while let Ok(Some(ev)) = src_conn.poll_for_event() {
                    if let Event::SelectionRequest(req) = ev {
                        src_clip.handle_selection_request(&src_conn, &req);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = src_conn.destroy_window(src_win);
            let _ = src_conn.sync();
        });
        let dl = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl {
            if env.stats()["items"].as_u64().unwrap_or(0) >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(env.stats()["items"].as_u64(), Some(1));
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = owner_thread.join();
    }
    // Original owner exited -> wait briefly and verify daemon reclaimed CLIPBOARD!
    std::thread::sleep(Duration::from_millis(80));
    let (conn, scr) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[scr].root;
    let phys = PhysicalKeys::from_connection(&conn);
    {
        let reader_clip = ClipboardManager::new(&conn).unwrap();
        let (rwin, _) =
            create_popup_window(&conn, scr, -30, -30, 1, 1, EventMask::PROPERTY_CHANGE).unwrap();
        let survived = reader_clip.read_text(&conn, rwin, false, Duration::from_millis(500));
        assert_eq!(survived.as_deref(), Some("Captured via XFixes!"));
        let _ = conn.destroy_window(rwin);
    }

    // 3. Seed more items (including Cyrillic + enough items to exceed 520px and scroll)
    for txt in [
        "Cargo workspace release note",
        "Привіт Київ — Нотатки є і ї ґ",
        "Alpha item four for scrolling",
        "Beta item five for scrolling",
        "Gamma item six for scrolling",
        "Delta item seven for scrolling",
        "Epsilon item eight for scrolling",
        "Eta item nine for scrolling",
        "Theta item ten for scrolling",
        "Iota item eleven for scrolling",
        "Kappa item twelve for scrolling",
        "Lambda item thirteen for scrolling",
        "Zeta item fourteen for scrolling",
    ] {
        assert_eq!(
            ipc::ask(&env.sock(), &format!("ADD\t{txt}"), Duration::from_secs(2)),
            AskResult::Reply("OK".into())
        );
    }

    // 4. SHOW popup -> verify SHM, grabs, and dynamic geometry
    assert_eq!(
        ipc::ask(&env.sock(), "SHOW", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    let st = env.stats();
    assert_eq!(st["visible"], Value::Bool(true));
    assert_eq!(st["grabbed"], Value::Bool(true));
    assert!(st["shm_bytes"].as_u64().unwrap_or(0) > 0);
    assert!(st["max_scroll"].as_i64().unwrap_or(0) > 0);
    let geom = st["geometry"].as_array().unwrap();
    let wx = geom[0].as_i64().unwrap() as i16;
    let wy = geom[1].as_i64().unwrap() as i16;
    let ww = geom[2].as_i64().unwrap() as i16;

    // 5. Live XTest keyboard navigation: Down, Down, Up -> selected == 1
    let kc_down = phys.code_for_keysym(XK_DOWN).unwrap();
    let kc_up = phys.code_for_keysym(XK_UP).unwrap();
    let kc_del = phys.code_for_keysym(XK_DELETE).unwrap();
    let kc_bs = phys.code_for_keysym(XK_BACKSPACE).unwrap();
    let kc_esc = phys.code_for_keysym(XK_ESCAPE).unwrap();
    send_key(&conn, root, kc_down);
    send_key(&conn, root, kc_down);
    send_key(&conn, root, kc_up);
    assert_eq!(env.stats()["selected"].as_u64(), Some(1));

    // 6. Live XTest WheelCoalescer 3x burst -> only 1 notch (144 phys px at 200% scale)!
    let mid_x = wx + ww / 2;
    let mid_y = wy + 300;
    let _ = xtest::fake_input(&conn, x11rb::protocol::xproto::MOTION_NOTIFY_EVENT, 0, 0, root, mid_x, mid_y, 0);
    let _ = conn.sync();
    for _ in 0..3 {
        let _ = xtest::fake_input(&conn, x11rb::protocol::xproto::BUTTON_PRESS_EVENT, 5, 0, root, mid_x, mid_y, 0);
        let _ = xtest::fake_input(&conn, x11rb::protocol::xproto::BUTTON_RELEASE_EVENT, 5, 0, root, mid_x, mid_y, 0);
    }
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        env.stats()["scroll"].as_i64(),
        Some(144),
        "3x wheel burst must coalesce to exactly 1 notch (72 logical = 144 phys px)"
    );

    // 7. Live XTest typing search filter "zeta" + BackSpace
    for ch in ['z', 'e', 't', 'a'] {
        let kc = phys.code_for_keysym(ch as u32).unwrap();
        send_key(&conn, root, kc);
    }
    let st_f = env.stats();
    assert_eq!(st_f["filter"].as_str(), Some("zeta"));
    assert_eq!(st_f["cards"].as_array().unwrap().len(), 1);
    for _ in 0..4 {
        send_key(&conn, root, kc_bs);
    }
    assert_eq!(env.stats()["filter"].as_str(), Some(""));

    // 8. Live XTest Delete removes selected card
    let before_del = env.stats()["items"].as_u64().unwrap();
    send_key(&conn, root, kc_del);
    assert_eq!(env.stats()["items"].as_u64().unwrap(), before_del - 1);

    // 9. Pin item 0, click "Clear all" in header, then click "Restore" in header!
    assert_eq!(
        ipc::ask(&env.sock(), "PIN\t0", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    let clear_x = wx + ww - 80;
    let clear_y = wy + 46;
    send_click(&conn, root, 1, clear_x, clear_y);
    assert_eq!(env.stats()["items"].as_u64(), Some(1));
    assert_eq!(env.stats()["pinned"].as_u64(), Some(1));
    // Click "Restore" at same header link -> brings cleared items back!
    send_click(&conn, root, 1, clear_x, clear_y);
    assert!(env.stats()["items"].as_u64().unwrap() > 1);

    // 10. Live XTest Esc closes popup, drops SHM to 0 bytes, and releases RAII grabs!
    send_key(&conn, root, kc_esc);
    std::thread::sleep(Duration::from_millis(60));
    let st_h = env.stats();
    assert_eq!(st_h["visible"], Value::Bool(false));
    assert_eq!(st_h["shm_bytes"].as_u64(), Some(0));

    let kg = conn
        .grab_keyboard(false, root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(kg.status, GrabStatus::SUCCESS, "RAII keyboard grab must release on hide");
    let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);

    let pg = conn
        .grab_pointer(
            false,
            root,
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
    assert_eq!(pg.status, GrabStatus::SUCCESS, "RAII pointer grab must release on hide");
    let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);

    // 11. Standalone --shot isolation works while daemon is running!
    let shot_path = env.root.join("standalone_shot.png");
    let st_out = env
        .cmd()
        .args(["--standalone", "--shot", shot_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(st_out.status.success());
    let shot_meta: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(shot_meta["ok"], Value::Bool(true));
    assert!(shot_path.is_file());
    assert!(fs::metadata(&shot_path).unwrap().len() > 500);

    // Daemon still alive and untouched!
    assert_eq!(
        ipc::ask(&env.sock(), "PING", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}
