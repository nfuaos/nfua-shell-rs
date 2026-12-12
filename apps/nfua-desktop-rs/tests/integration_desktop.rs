use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::shm_surface::{PhysicalKeys, XK_DELETE, XK_ESCAPE, XK_RETURN};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConnectionExt, CreateWindowAux, InputFocus, Window, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_F2: u32 = 0xffbf;
const XK_ALT_L: u32 = 0xffe9;
const XK_CONTROL_L: u32 = 0xffe3;
const XK_SHIFT_L: u32 = 0xffe1;

struct HiddenXvfb {
    display: String,
    xvfb: Child,
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    data: PathBuf,
    state: PathBuf,
    runtime: PathBuf,
    daemon: Option<Child>,
}

static XVFB_PICK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn pid_alive_in_lock(lock_path: &str) -> bool {
    let Ok(s) = fs::read_to_string(lock_path) else {
        return false;
    };
    let Ok(pid) = s.trim().parse::<libc::pid_t>() else {
        return true;
    };
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}

impl HiddenXvfb {
    fn start(tag: &str) -> Self {
        let _pick_guard = XVFB_PICK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!(
            "nfua-rust-lab-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = root.join("config");
        let data = root.join("data");
        let state = root.join("state");
        let runtime = root.join("runtime");
        fs::create_dir_all(home.join("Desktop")).unwrap();
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();

        let mut picked = None;
        for n in (315u32..=319).chain(610u32..=629) {
            let lock = format!("/tmp/.X{n}-lock");
            let sock = format!("/tmp/.X11-unix/X{n}");
            if Path::new(&lock).exists() || Path::new(&sock).exists() {
                if Path::new(&lock).exists() && !pid_alive_in_lock(&lock) {
                    let _ = fs::remove_file(&lock);
                    let _ = fs::remove_file(&sock);
                } else {
                    continue;
                }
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
                    "192",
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
        let (display, xvfb) = picked.expect("no free Xvfb display in :315..:319");
        Self {
            display,
            xvfb,
            root,
            home,
            cfg,
            data,
            state,
            runtime,
            daemon: None,
        }
    }

    fn sock(&self) -> PathBuf {
        self.runtime.join("desktop-test.sock")
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-desktop-rs"));
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &self.display)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("QT_SCALE_FACTOR", "2")
            .env("NFUA_DESKTOP_SERVER", self.sock())
            .env("NFUA_DESKTOP_TEST", "1")
            .env("NFUA_LOCK_STATE", "unlocked")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c
    }

    fn spawn_daemon(&mut self) {
        self.spawn_daemon_env(&[]);
    }

    fn spawn_daemon_env(&mut self, vars: &[(&str, &str)]) {
        let mut cmd = self.cmd();
        cmd.envs(vars.iter().copied());
        let child = cmd
            .arg("--daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-desktop-rs");
        self.daemon = Some(child);

        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if ipc::ask(&self.sock(), "PING", Duration::from_millis(300))
                == AskResult::Reply("PONG".into())
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("desktop daemon did not answer PING");
    }

    fn status(&self) -> Value {
        let AskResult::Reply(s) = ipc::ask(&self.sock(), "STATUS", Duration::from_secs(2)) else {
            panic!("STATUS failed");
        };
        serde_json::from_str(&s).unwrap()
    }
}

impl Drop for HiddenXvfb {
    fn drop(&mut self) {
        if let Some(mut d) = self.daemon.take() {
            let _ = ipc::ask(&self.sock(), "quit", Duration::from_secs(1));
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

fn xtest_motion(conn: &RustConnection, root: Window, x: i16, y: i16) {
    conn.xtest_fake_input(6, 0, 0, root, x, y, 0).unwrap();
    conn.sync().unwrap();
}

fn xtest_button(conn: &RustConnection, root: Window, btn: u8, press: bool, x: i16, y: i16) {
    let ev_type = if press { 4 } else { 5 };
    conn.xtest_fake_input(ev_type, btn, 0, root, x, y, 0).unwrap();
    conn.sync().unwrap();
}

fn xtest_key(conn: &RustConnection, root: Window, keycode: u8, press: bool) {
    let ev_type = if press { 2 } else { 3 };
    conn.xtest_fake_input(ev_type, keycode, 0, root, 0, 0, 0).unwrap();
    conn.sync().unwrap();
}

fn xtest_tap_key(conn: &RustConnection, root: Window, keycode: u8) {
    xtest_key(conn, root, keycode, true);
    std::thread::sleep(Duration::from_millis(12));
    xtest_key(conn, root, keycode, false);
    std::thread::sleep(Duration::from_millis(18));
}

#[test]
fn test_desktop_4k_inotify_r18_hue_shift_live_scenes_and_autopause() {
    let mut env = HiddenXvfb::start("desktop-it");
    let desk_cfg = env.cfg.join("nfua").join("desktop");
    fs::create_dir_all(&desk_cfg).unwrap();
    fs::write(
        desk_cfg.join("config.json"),
        json!({
            "wallpaper": {"color": "#1a3c6e", "style": "fill"},
            "wallpaper_hue_shift": "off",
            "special_names": {"home": "Home"},
        })
        .to_string(),
    )
    .unwrap();

    env.spawn_daemon();

    // 1. Initial status: 3 built-in icons (This PC, Home, Recycle Bin)
    let st = env.status();
    assert_eq!(st["item_count"], Value::from(3));
    assert_eq!(st["items"].as_array().unwrap().len(), 3);
    assert_eq!(st["show_icons"], Value::Bool(true));

    // 2. Create a Ukrainian file on fenced temp ~/Desktop -> inotify picks it up!
    fs::write(env.home.join("Desktop").join("Нотатки.txt"), b"hello").unwrap();
    let dl2 = Instant::now() + Duration::from_secs(2);
    let mut count = 3;
    while Instant::now() < dl2 {
        let v = env.status();
        count = v["item_count"].as_u64().unwrap_or(0);
        if count == 4 {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(count, 4, "inotify should pick up new fenced ~/Desktop file");

    // 3. Toggle icons off & back on
    assert_eq!(
        ipc::ask(&env.sock(), "icons off", Duration::from_secs(2)),
        AskResult::Reply("hidden".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "icons on", Duration::from_secs(2)),
        AskResult::Reply("shown".into())
    );

    // 4. R18 4K hue-shift + Aurora Silk + Starfield + Polyhedra benchmarks
    let AskResult::Reply(hb_s) = ipc::ask(&env.sock(), "hue-bench", Duration::from_secs(3)) else {
        panic!("hue-bench failed");
    };
    let hb: Value = serde_json::from_str(&hb_s).unwrap();
    assert_eq!(hb["ok"], Value::Bool(true));
    assert!(hb["bbox_pixels"].as_u64().unwrap_or(0) > 0);

    let AskResult::Reply(ab_s) =
        ipc::ask(&env.sock(), "live-bench aurora-silk", Duration::from_secs(3))
    else {
        panic!("live-bench aurora-silk failed");
    };
    assert_eq!(serde_json::from_str::<Value>(&ab_s).unwrap()["ok"], json!(true));

    let AskResult::Reply(sb_s) =
        ipc::ask(&env.sock(), "live-bench starfield", Duration::from_secs(3))
    else {
        panic!("live-bench starfield failed");
    };
    assert_eq!(serde_json::from_str::<Value>(&sb_s).unwrap()["ok"], json!(true));

    let AskResult::Reply(pb_s) =
        ipc::ask(&env.sock(), "live-bench polyhedra", Duration::from_secs(3))
    else {
        panic!("live-bench polyhedra failed");
    };
    assert_eq!(serde_json::from_str::<Value>(&pb_s).unwrap()["ok"], json!(true));

    // 5. Auto-pause when Game Mode state file is active. Auto-pause only applies while a live
    // scene runs (a static wallpaper has nothing to pause), so switch to one first.
    fs::write(
        desk_cfg.join("config.json"),
        json!({
            "wallpaper": {"color": "#1a3c6e", "style": "fill", "live": "starfield", "live_fps": 30},
            "wallpaper_hue_shift": "off",
            "special_names": {"home": "Home"},
        })
        .to_string(),
    )
    .unwrap();
    wait_for("the live scene", 5, || env.status()["live_mode"] == json!("starfield"));
    let gm_path = env.runtime.join("nfua-gamemode.json");
    fs::write(&gm_path, r#"{"active":true}"#).unwrap();
    // Fast pause reasons are re-read on the 1.5 s heartbeat, not on every status request.
    wait_for("the game mode pause", 5, || env.status()["pause_reason"] == json!("game_mode"));
    let st_gm = env.status();
    assert_eq!(st_gm["live_paused"], Value::Bool(true));
    assert_eq!(st_gm["pause_reason"], json!("game_mode"));
    let _ = fs::remove_file(&gm_path);
    wait_for("the resume", 5, || env.status()["live_paused"] == json!(false));

    // 6. Auto-pause when Lock Screen state file is active
    let ls_dir = env.state.join("nfua").join("lockscreen");
    fs::create_dir_all(&ls_dir).unwrap();
    let ls_path = ls_dir.join("state.json");
    fs::write(&ls_path, r#"{"locked":true}"#).unwrap();
    wait_for("the lock pause", 5, || env.status()["pause_reason"] == json!("locked"));
    let st_ls = env.status();
    assert_eq!(st_ls["live_paused"], Value::Bool(true));
    assert_eq!(st_ls["pause_reason"], json!("locked"));
    let _ = fs::remove_file(&ls_path);
    wait_for("the resume", 5, || env.status()["live_paused"] == json!(false));

    // 7. Auto-pause when a fullscreen X11 window covers the desktop!
    let (c2, s2) = RustConnection::connect(Some(&env.display)).unwrap();
    let scr = &c2.setup().roots[s2];
    let cover_w = c2.generate_id().unwrap();
    c2.create_window(
        scr.root_depth,
        cover_w,
        scr.root,
        0,
        0,
        3840,
        2160,
        0,
        WindowClass::INPUT_OUTPUT,
        scr.root_visual,
        &CreateWindowAux::new(),
    )
    .unwrap();
    c2.map_window(cover_w).unwrap();
    c2.flush().unwrap();

    let dl3 = Instant::now() + Duration::from_secs(2);
    let mut paused = false;
    while Instant::now() < dl3 {
        let v = env.status();
        if v["live_paused"] == Value::Bool(true) {
            paused = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(paused, "Live wallpaper must auto-pause when covered by a fullscreen window");
    let _ = c2.destroy_window(cover_w);
    let _ = c2.flush();

    assert_eq!(
        ipc::ask(&env.sock(), "quit", Duration::from_secs(2)),
        AskResult::Reply("ok".into())
    );
}

#[test]
fn test_desktop_xtest_interactive_drag_marquee_rename_altc_copy_delete() {
    let mut env = HiddenXvfb::start("desktop-xtest");
    let desk_cfg = env.cfg.join("nfua").join("desktop");
    fs::create_dir_all(&desk_cfg).unwrap();
    fs::write(
        desk_cfg.join("config.json"),
        json!({
            "wallpaper": {"color": "#101824", "style": "fill"},
            "special_names": {"home": "Home"},
        })
        .to_string(),
    )
    .unwrap();

    // Seed fenced temp ~/Desktop with test files & folder
    let desk_dir = env.home.join("Desktop");
    fs::create_dir_all(desk_dir.join("Projects")).unwrap();
    fs::write(desk_dir.join("Alpha.txt"), b"alpha content").unwrap();
    fs::write(desk_dir.join("Beta.txt"), b"beta content").unwrap();

    env.spawn_daemon();

    let st0 = env.status();
    let desk_win = st0["window"].as_u64().unwrap() as Window;
    let items0 = st0["items"].as_array().unwrap();
    assert_eq!(items0.len(), 6);

    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;
    let pkeys = PhysicalKeys::from_connection(&conn);
    conn.set_input_focus(InputFocus::POINTER_ROOT, desk_win, x11rb::CURRENT_TIME)
        .unwrap();
    conn.sync().unwrap();

    let find_item = |st: &Value, id: &str| -> Value {
        st["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["id"] == json!(id))
            .cloned()
            .unwrap_or_else(|| panic!("item {id} not found in {st}"))
    };

    // 1. Click on Alpha.txt -> verifies real X11 hit-test & selection
    let alpha = find_item(&st0, "Alpha.txt");
    let ax = alpha["x"].as_i64().unwrap() as i16;
    let ay = alpha["y"].as_i64().unwrap() as i16;
    xtest_motion(&conn, root, ax, ay);
    xtest_button(&conn, root, 1, true, ax, ay);
    std::thread::sleep(Duration::from_millis(20));
    xtest_button(&conn, root, 1, false, ax, ay);
    std::thread::sleep(Duration::from_millis(80));
    let st1 = env.status();
    assert_eq!(st1["selected"], json!(["Alpha.txt"]));

    // 2. Drag-to-reposition Alpha.txt two columns to the right -> snaps to cell [2, row]!
    // Wait past double-click window (400 ms) before dragging the same icon
    std::thread::sleep(Duration::from_millis(450));
    let target_x = ax + 304; // 2 * 152px cell width at 200%
    xtest_motion(&conn, root, ax, ay);
    xtest_button(&conn, root, 1, true, ax, ay);
    std::thread::sleep(Duration::from_millis(25));
    xtest_motion(&conn, root, ax + 120, ay);
    std::thread::sleep(Duration::from_millis(25));
    xtest_motion(&conn, root, target_x, ay);
    std::thread::sleep(Duration::from_millis(25));
    xtest_button(&conn, root, 1, false, target_x, ay);
    std::thread::sleep(Duration::from_millis(100));
    let st2 = env.status();
    let alpha_moved = find_item(&st2, "Alpha.txt");
    assert_eq!(
        alpha_moved["cell"][0].as_f64().unwrap().round() as i32,
        2,
        "Alpha.txt should snap to column 2 after drag"
    );
    assert!(
        desk_cfg.join("positions.json").is_file(),
        "positions.json should be persisted after icon drag"
    );

    // 3. F2 inline rename Alpha.txt -> Renamed.txt (replaces pre-selected stem "Alpha"!)
    let kc_f2 = pkeys.code_for_keysym(XK_F2).unwrap();
    xtest_tap_key(&conn, root, kc_f2);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(env.status()["editing"], Value::Bool(true));
    for ch in ['n', 'e', 'w'] {
        let kc = pkeys.code_for_keysym(ch as u32).unwrap();
        xtest_tap_key(&conn, root, kc);
    }
    let kc_ret = pkeys.code_for_keysym(XK_RETURN).unwrap();
    xtest_tap_key(&conn, root, kc_ret);
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        desk_dir.join("new.txt").is_file(),
        "F2 inline rename should rename Alpha.txt to new.txt on fenced temp Desktop"
    );
    assert!(!desk_dir.join("Alpha.txt").exists());
    let st3 = env.status();
    let renamed_item = find_item(&st3, "new.txt");
    assert_eq!(
        renamed_item["cell"][0].as_f64().unwrap().round() as i32,
        2,
        "Renamed file must keep its dragged grid column!"
    );

    // 4. Marquee rubber-band drag covering column 0 rows 0..2 -> selects multiple icons!
    xtest_motion(&conn, root, 220, 20);
    xtest_button(&conn, root, 1, true, 220, 20);
    std::thread::sleep(Duration::from_millis(25));
    xtest_motion(&conn, root, 40, 480);
    std::thread::sleep(Duration::from_millis(30));
    xtest_button(&conn, root, 1, false, 40, 480);
    std::thread::sleep(Duration::from_millis(80));
    let st4 = env.status();
    assert!(
        st4["selected"].as_array().unwrap().len() >= 2,
        "Marquee drag should select >= 2 icons, got {:?}",
        st4["selected"]
    );

    // 5. Alt+C toggles desktop icons visibility off and back on!
    let kc_alt = pkeys.code_for_keysym(XK_ALT_L).unwrap();
    let kc_c = pkeys.code_for_keysym(b'c' as u32).unwrap();
    xtest_key(&conn, root, kc_alt, true);
    xtest_tap_key(&conn, root, kc_c);
    xtest_key(&conn, root, kc_alt, false);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(env.status()["icons_shown"], Value::Bool(false));

    xtest_key(&conn, root, kc_alt, true);
    xtest_tap_key(&conn, root, kc_c);
    xtest_key(&conn, root, kc_alt, false);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(env.status()["icons_shown"], Value::Bool(true));

    // 6. Select Beta.txt -> Ctrl+C + Ctrl+V duplicates it on fenced temp Desktop!
    assert_eq!(
        ipc::ask(&env.sock(), r#"select ["Beta.txt"]"#, Duration::from_secs(2)),
        AskResult::Reply("ok".into())
    );
    let kc_ctrl = pkeys.code_for_keysym(XK_CONTROL_L).unwrap();
    let kc_v = pkeys.code_for_keysym(b'v' as u32).unwrap();
    xtest_key(&conn, root, kc_ctrl, true);
    xtest_tap_key(&conn, root, kc_c);
    xtest_key(&conn, root, kc_ctrl, false);
    std::thread::sleep(Duration::from_millis(50));

    xtest_key(&conn, root, kc_ctrl, true);
    xtest_tap_key(&conn, root, kc_v);
    xtest_key(&conn, root, kc_ctrl, false);
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        desk_dir.join("Beta (2).txt").is_file(),
        "Ctrl+C / Ctrl+V should paste Beta (2).txt on fenced temp Desktop"
    );

    // 7. Press Delete on Beta.txt -> shows Recycle Bin confirmation dialog first!
    // Cancelling with Escape leaves Beta.txt untouched; confirming with Return moves it to Trash.
    let kc_del = pkeys.code_for_keysym(XK_DELETE).unwrap();
    let kc_esc = pkeys.code_for_keysym(XK_ESCAPE).unwrap();
    let kc_ret = pkeys.code_for_keysym(XK_RETURN).unwrap();
    xtest_tap_key(&conn, root, kc_del);
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        desk_dir.join("Beta.txt").exists(),
        "Delete key must ask for confirmation before moving Beta.txt to Trash"
    );
    xtest_tap_key(&conn, root, kc_esc);
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        desk_dir.join("Beta.txt").exists(),
        "Cancelling Recycle Bin dialog with Escape must keep Beta.txt"
    );

    // Re-focus desktop window (bare Xvfb has no WM to restore focus after modal closes)
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, desk_win, x11rb::CURRENT_TIME);
    let _ = conn.sync();
    xtest_tap_key(&conn, root, kc_del);
    std::thread::sleep(Duration::from_millis(120));
    xtest_tap_key(&conn, root, kc_ret);
    let t_del = Instant::now();
    while desk_dir.join("Beta.txt").exists() && t_del.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(!desk_dir.join("Beta.txt").exists());
    assert!(
        env.data.join("Trash").join("files").join("Beta.txt").is_file(),
        "Confirming Delete dialog should move Beta.txt into fenced temp Trash/files"
    );

    assert_eq!(
        ipc::ask(&env.sock(), "quit", Duration::from_secs(2)),
        AskResult::Reply("ok".into())
    );
}

#[test]
fn test_desktop_xtest_trash_drop_undo_and_rename_conflict_prompt() {
    let mut env = HiddenXvfb::start("desktop-undo");
    let desk_cfg = env.cfg.join("nfua").join("desktop");
    fs::create_dir_all(&desk_cfg).unwrap();
    fs::write(
        desk_cfg.join("config.json"),
        json!({"wallpaper": {"color": "#101824", "style": "fill"}}).to_string(),
    )
    .unwrap();
    let desk_dir = env.home.join("Desktop");
    fs::create_dir_all(&desk_dir).unwrap();
    fs::write(desk_dir.join("Alpha.txt"), b"alpha").unwrap();
    fs::write(desk_dir.join("Beta.txt"), b"beta").unwrap();
    env.spawn_daemon();

    let st0 = env.status();
    let desk_win = st0["window"].as_u64().unwrap() as Window;
    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;
    let pkeys = PhysicalKeys::from_connection(&conn);
    let refocus = || {
        let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, desk_win, x11rb::CURRENT_TIME);
        let _ = conn.sync();
    };
    refocus();
    let spot = |st: &Value, id: &str| -> (i16, i16) {
        let it = st["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["id"] == json!(id))
            .cloned()
            .unwrap_or_else(|| panic!("item {id} not found in {st}"));
        (it["x"].as_i64().unwrap() as i16, it["y"].as_i64().unwrap() as i16)
    };
    let wait_for = |what: &dyn Fn() -> bool| {
        let t = Instant::now();
        while !what() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(30));
        }
    };

    // 1. Drag Beta.txt onto the Recycle Bin, then Ctrl+Z must bring it back.
    let (bx, by) = spot(&st0, "Beta.txt");
    let (tx, ty) = spot(&st0, "::trash");
    xtest_motion(&conn, root, bx, by);
    xtest_button(&conn, root, 1, true, bx, by);
    for i in 1..=6i16 {
        std::thread::sleep(Duration::from_millis(25));
        xtest_motion(&conn, root, bx + (tx - bx) * i / 6, by + (ty - by) * i / 6);
    }
    std::thread::sleep(Duration::from_millis(60));
    xtest_button(&conn, root, 1, false, tx, ty);
    wait_for(&|| !desk_dir.join("Beta.txt").exists());
    assert!(!desk_dir.join("Beta.txt").exists(), "drop on Recycle Bin should trash Beta.txt");
    std::thread::sleep(Duration::from_millis(150));
    refocus();
    let kc_ctrl = pkeys.code_for_keysym(XK_CONTROL_L).unwrap();
    let kc_z = pkeys.code_for_keysym(b'z' as u32).unwrap();
    xtest_key(&conn, root, kc_ctrl, true);
    xtest_tap_key(&conn, root, kc_z);
    xtest_key(&conn, root, kc_ctrl, false);
    wait_for(&|| desk_dir.join("Beta.txt").exists());
    assert!(
        desk_dir.join("Beta.txt").is_file(),
        "Ctrl+Z after a drop on the Recycle Bin must restore the file"
    );

    // 2. F2 on Alpha.txt, type the taken name "Beta", Enter -> asks; Enter (= Yes) renames
    //    to the free "Beta (2).txt" instead of silently keeping the old name.
    std::thread::sleep(Duration::from_millis(450));
    let st1 = env.status();
    let (ax, ay) = spot(&st1, "Alpha.txt");
    xtest_motion(&conn, root, ax, ay);
    xtest_button(&conn, root, 1, true, ax, ay);
    std::thread::sleep(Duration::from_millis(20));
    xtest_button(&conn, root, 1, false, ax, ay);
    std::thread::sleep(Duration::from_millis(80));
    refocus();
    xtest_tap_key(&conn, root, pkeys.code_for_keysym(XK_F2).unwrap());
    std::thread::sleep(Duration::from_millis(60));
    let kc_shift = pkeys.code_for_keysym(XK_SHIFT_L).unwrap();
    xtest_key(&conn, root, kc_shift, true);
    xtest_tap_key(&conn, root, pkeys.code_for_keysym(b'b' as u32).unwrap());
    xtest_key(&conn, root, kc_shift, false);
    for ch in ['e', 't', 'a'] {
        xtest_tap_key(&conn, root, pkeys.code_for_keysym(ch as u32).unwrap());
    }
    let kc_ret = pkeys.code_for_keysym(XK_RETURN).unwrap();
    xtest_tap_key(&conn, root, kc_ret);
    std::thread::sleep(Duration::from_millis(250));
    assert!(desk_dir.join("Alpha.txt").exists(), "a taken name must not rename before asking");
    xtest_tap_key(&conn, root, kc_ret);
    wait_for(&|| desk_dir.join("Beta (2).txt").exists());
    assert!(desk_dir.join("Beta (2).txt").is_file(), "Yes should rename to the free name");
    assert!(desk_dir.join("Beta.txt").is_file() && !desk_dir.join("Alpha.txt").exists());
    assert_eq!(std::fs::read(desk_dir.join("Beta.txt")).unwrap(), b"beta");

    assert_eq!(
        ipc::ask(&env.sock(), "quit", Duration::from_secs(2)),
        AskResult::Reply("ok".into())
    );
}

#[test]
fn test_desktop_xdnd_external_drop_and_context_menu_png() {
    use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, EventMask, PropMode, SelectionNotifyEvent};
    use x11rb::protocol::Event;

    let mut env = HiddenXvfb::start("desktop-xdnd");
    let desk_cfg = env.cfg.join("nfua").join("desktop");
    fs::create_dir_all(&desk_cfg).unwrap();
    fs::write(
        desk_cfg.join("config.json"),
        json!({
            "wallpaper": {"color": "#141820", "style": "fill"},
            "special_names": {"home": "Home"},
        })
        .to_string(),
    )
    .unwrap();

    // External source file outside temp Desktop (still inside temp root!)
    let ext_file = env.root.join("ExternalDrop.txt");
    fs::write(&ext_file, b"dropped via XDND v5").unwrap();

    env.spawn_daemon();
    let st0 = env.status();
    let desk_win = st0["window"].as_u64().unwrap() as Window;

    // 1. Verify desktop advertises XdndAware = 5 and accepts an XDND v5 file drop
    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let scr = &conn.setup().roots[snum];
    let src_win = conn.generate_id().unwrap();
    conn.create_window(
        scr.root_depth,
        src_win,
        scr.root,
        0,
        0,
        10,
        10,
        0,
        WindowClass::INPUT_OUTPUT,
        scr.root_visual,
        &CreateWindowAux::new(),
    )
    .unwrap();
    conn.flush().unwrap();

    let intern = |name: &[u8]| conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
    let xdnd_aware = intern(b"XdndAware");
    let xdnd_enter = intern(b"XdndEnter");
    let xdnd_pos = intern(b"XdndPosition");
    let xdnd_drop = intern(b"XdndDrop");
    let xdnd_finished = intern(b"XdndFinished");
    let xdnd_sel = intern(b"XdndSelection");
    let xdnd_copy = intern(b"XdndActionCopy");
    let uri_list = intern(b"text/uri-list");

    let aware_rep = conn
        .get_property(false, desk_win, xdnd_aware, AtomEnum::ATOM, 0, 4)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(aware_rep.value32().unwrap().next(), Some(5));

    conn.set_selection_owner(src_win, xdnd_sel, x11rb::CURRENT_TIME)
        .unwrap();
    let enter = ClientMessageEvent::new(32, desk_win, xdnd_enter, [src_win, 5 << 24, uri_list, 0, 0]);
    conn.send_event(false, desk_win, EventMask::NO_EVENT, enter)
        .unwrap();
    let pos_packed = ((500u32) << 16) | 300u32;
    let pos = ClientMessageEvent::new(32, desk_win, xdnd_pos, [src_win, 0, pos_packed, 0, xdnd_copy]);
    conn.send_event(false, desk_win, EventMask::NO_EVENT, pos)
        .unwrap();
    let drop_msg = ClientMessageEvent::new(32, desk_win, xdnd_drop, [src_win, 0, 0, 0, 0]);
    conn.send_event(false, desk_win, EventMask::NO_EVENT, drop_msg)
        .unwrap();
    conn.flush().unwrap();

    let uri_payload = format!("file://{}\r\n", ext_file.display());
    let dl = Instant::now() + Duration::from_secs(3);
    let mut got_finished = false;
    let mut got_status = false;
    let mut got_sel_req = false;
    while Instant::now() < dl {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::SelectionRequest(req) if req.selection == xdnd_sel => {
                    got_sel_req = true;
                    let prop = if req.property == x11rb::NONE { req.target } else { req.property };
                    conn.change_property8(
                        PropMode::REPLACE,
                        req.requestor,
                        prop,
                        uri_list,
                        uri_payload.as_bytes(),
                    )
                    .unwrap();
                    let notify = SelectionNotifyEvent {
                        response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
                        sequence: 0,
                        time: req.time,
                        requestor: req.requestor,
                        selection: req.selection,
                        target: req.target,
                        property: prop,
                    };
                    conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify)
                        .unwrap();
                    conn.flush().unwrap();
                }
                Event::ClientMessage(cm) if cm.type_ == xdnd_finished => {
                    got_finished = true;
                }
                Event::ClientMessage(cm) if cm.type_ == intern(b"XdndStatus") => {
                    got_status = true;
                }
                _ => {}
            }
        }
        if got_finished && env.home.join("Desktop").join("ExternalDrop.txt").is_file() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        got_finished,
        "Desktop should send XdndFinished after drop (got_status={got_status}, got_sel_req={got_sel_req}, file_exists={})",
        env.home.join("Desktop").join("ExternalDrop.txt").is_file()
    );
    assert!(
        env.home.join("Desktop").join("ExternalDrop.txt").is_file(),
        "ExternalDrop.txt should be copied onto fenced temp Desktop via XdndTarget"
    );

    // 2. Verify menu-shot renders both empty and item context menus cleanly!
    let empty_png = env.root.join("menu_empty.png");
    let item_png = env.root.join("menu_item.png");
    assert_eq!(
        ipc::ask(&env.sock(), &format!("menu-shot empty {}", empty_png.display()), Duration::from_secs(2)),
        AskResult::Reply("ok".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), &format!("menu-shot item {}", item_png.display()), Duration::from_secs(2)),
        AskResult::Reply("ok".into())
    );
    assert!(empty_png.is_file() && fs::metadata(&empty_png).unwrap().len() > 1000);
    assert!(item_png.is_file() && fs::metadata(&item_png).unwrap().len() > 1000);

    let _ = conn.destroy_window(src_win);
    assert_eq!(
        ipc::ask(&env.sock(), "quit", Duration::from_secs(2)),
        AskResult::Reply("ok".into())
    );
}

/// The window's pixels as the X server shows them (BGR, the pad byte dropped).
fn grab_window(conn: &RustConnection, win: Window, w: u16, h: u16) -> Vec<u8> {
    use x11rb::protocol::xproto::ImageFormat;
    let mut out = Vec::with_capacity(w as usize * h as usize * 3);
    let mut y = 0u16;
    while y < h {
        let rows = 128.min(h - y);
        let img = conn
            .get_image(ImageFormat::Z_PIXMAP, win, 0, y as i16, w, rows, !0)
            .unwrap()
            .reply()
            .unwrap();
        for p in img.data.as_chunks::<4>().0 {
            out.extend_from_slice(&p[..3]);
        }
        y += rows;
    }
    out
}

/// Whether the daemon `pid` has a SysV shared-memory segment (its MIT-SHM 4K surface) mapped.
fn has_shm_surface(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/maps")).unwrap_or_default().contains("/SYSV")
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let dl = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < dl {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn test_desktop_idle_park_releases_the_4k_surface_and_restores_it_pixel_exact() {
    let mut env = HiddenXvfb::start("desktop-park");
    // A picture wallpaper with real detail, scaled up to 4K ("fill").
    let wp = env.root.join("wp.png");
    {
        let (w, h) = (480u32, 270u32);
        let mut data = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                data.extend_from_slice(&[(x / 2) as u8, (y * 255 / h) as u8, ((x ^ y) & 0xff) as u8]);
            }
        }
        let f = fs::File::create(&wp).unwrap();
        let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(&data).unwrap();
    }
    let desk_cfg = env.cfg.join("nfua").join("desktop");
    fs::create_dir_all(&desk_cfg).unwrap();
    fs::write(
        desk_cfg.join("config.json"),
        json!({
            "wallpaper": {"mode": "picture", "image": wp.to_string_lossy(), "style": "fill", "live": "off"},
            "wallpaper_hue_shift": "off",
        })
        .to_string(),
    )
    .unwrap();
    for i in 0..12 {
        fs::write(env.home.join("Desktop").join(format!("Файл {i}.txt")), b"x").unwrap();
    }
    env.spawn_daemon_env(&[("NFUA_DESKTOP_PARK_MS", "600")]);
    let pid = env.daemon.as_ref().unwrap().id();

    let (conn, screen_num) = x11rb::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;
    let st = env.status();
    let win = st["window"].as_u64().unwrap() as Window;
    assert_eq!(st["memory"]["park_after_ms"], json!(600));
    assert_eq!(st["memory"]["surface_bytes"], json!(3840 * 2160 * 4));
    // Every tile under the icons is an opaque picture tile: three bytes per pixel, never four.
    let tiles = st["memory"]["tile_cache_bytes"].as_u64().unwrap();
    assert!(tiles > 0 && tiles.is_multiple_of(3), "RGB24 tiles, got {tiles} bytes");
    let awake = grab_window(&conn, win, 3840, 2160);

    // 1. Quiet for longer than the park delay: the SHM surface is gone, the screen is unchanged.
    wait_for("the desktop to park", 6, || !has_shm_surface(pid));
    assert!(grab_window(&conn, win, 3840, 2160) == awake, "parking changed the picture");

    // 2. A window opened over the desktop and closed again: the X server repaints the exposed
    //    area from the parked pixmap and the daemon stays parked.
    let cover = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        cover,
        root,
        0,
        0,
        1600,
        1200,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().background_pixel(0x00ff00).override_redirect(1),
    )
    .unwrap();
    conn.map_window(cover).unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(150));
    conn.destroy_window(cover).unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(250));
    assert!(!has_shm_surface(pid), "an Expose must not wake a parked desktop");
    assert!(grab_window(&conn, win, 3840, 2160) == awake, "exposed area not repainted exactly");

    // 3. Read-only IPC is answered from the parked state (no 4K read-back): it stays parked.
    let st2 = env.status();
    assert!(st2["memory"]["parks"].as_u64().unwrap() >= 1);
    assert_eq!(st2["memory"]["parked"], json!(true));
    assert_eq!(st2["memory"]["surface_bytes"], json!(0));
    assert_eq!(ipc::ask(&env.sock(), "PING", Duration::from_secs(2)), AskResult::Reply("PONG".into()));
    assert!(!has_shm_surface(pid), "STATUS / PING must not wake a parked desktop");

    // 4. Real work wakes it: the frame comes back byte for byte and the desktop paints on it.
    assert_eq!(
        ipc::ask(&env.sock(), "icons off", Duration::from_secs(2)),
        AskResult::Reply("hidden".into())
    );
    assert!(has_shm_surface(pid), "the surface is back after a wake");
    assert_eq!(env.status()["memory"]["parked"], json!(false));
    assert_eq!(
        ipc::ask(&env.sock(), "icons on", Duration::from_secs(2)),
        AskResult::Reply("shown".into())
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(grab_window(&conn, win, 3840, 2160) == awake, "redraw after unpark differs");

    // 5. And it parks again once things are quiet.
    wait_for("the desktop to park again", 6, || !has_shm_surface(pid));
}

/// Backbuffer snapshot (`shot`, RGBA PNG) as B, G, R triplets like `grab_window`.
fn surface_shot_bgr(env: &HiddenXvfb, name: &str) -> Vec<u8> {
    let path = env.root.join(name);
    let cmd = format!("shot {}", path.display());
    assert_eq!(ipc::ask(&env.sock(), &cmd, Duration::from_secs(5)), AskResult::Reply("ok".into()));
    let dec = png::Decoder::new(std::io::BufReader::new(fs::File::open(&path).unwrap()));
    let mut reader = dec.read_info().unwrap();
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    buf[..info.buffer_size()].as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect()
}

/// Pixels differing by more than `tol` in any channel.
fn count_diff(a: &[u8], b: &[u8], tol: i32) -> usize {
    assert_eq!(a.len(), b.len());
    a.as_chunks::<3>().0.iter()
        .zip(b.as_chunks::<3>().0.iter())
        .filter(|(p, q)| p.iter().zip(q.iter()).any(|(x, y)| (*x as i32 - *y as i32).abs() > tol))
        .count()
}

#[test]
fn test_desktop_live_scenes_incremental_frames_reach_the_screen_exactly() {
    let mut env = HiddenXvfb::start("desktop-live");
    let desk_cfg = env.cfg.join("nfua").join("desktop");
    fs::create_dir_all(&desk_cfg).unwrap();
    let write_cfg = |scene: &str| {
        fs::write(
            desk_cfg.join("config.json"),
            json!({
                "wallpaper": {"color": "#10203a", "style": "fill", "live": scene, "live_fps": 30},
                "wallpaper_hue_shift": "off",
            })
            .to_string(),
        )
        .unwrap();
    };
    write_cfg("aurora-silk");
    // Icons all over the left columns, so ribbons and stars pass under labels.
    for i in 0..24 {
        fs::write(env.home.join("Desktop").join(format!("Файл {i}.txt")), b"x").unwrap();
    }
    env.spawn_daemon();
    let (conn, _) = x11rb::connect(Some(&env.display)).unwrap();
    let st = env.status();
    let win = st["window"].as_u64().unwrap() as Window;
    let gm_path = env.runtime.join("nfua-gamemode.json");

    for scene in ["aurora-silk", "starfield", "polyhedra"] {
        write_cfg(scene);
        wait_for("the scene switch", 5, || env.status()["live_mode"] == json!(scene));
        // Let it animate untouched (sparse STATUS polls): after the first full frame every frame
        // is incremental. Debug builds under parallel test load are slow and the adaptive FPS
        // guard eases off (floor 10 FPS), so wait for frames instead of a fixed time.
        let st0 = env.status();
        let f0 = st0["live_frames"].as_u64().unwrap();
        let mut st = st0.clone();
        let dl = Instant::now() + Duration::from_secs(10);
        while Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(500));
            st = env.status();
            if st["live_frames"].as_u64().unwrap() >= f0 + 12 {
                break;
            }
        }
        let frames = st["live_frames"].as_u64().unwrap() - f0;
        let partial = st["live_partial_frames"].as_u64().unwrap() - st0["live_partial_frames"].as_u64().unwrap();
        eprintln!("{scene}: {frames} frames ({partial} incremental), effective {} FPS, last {} ms",
            st["live_fps_effective"], st["last_live_ms"]);
        assert!(frames >= 12, "{scene}: only {frames} frames in 10 s");
        assert!(partial * 10 >= frames * 8, "{scene}: only {partial} of {frames} frames were incremental");
        assert_eq!(st["live_paused"], json!(false));
        let eff = st["live_fps_effective"].as_u64().unwrap();
        assert!((10..=30).contains(&eff), "effective FPS {eff}");
        // No hardware VBlank on Xvfb: the software timer paces exactly at the adaptive target.
        assert_eq!(st["live_vblank_divisor"], json!(0));
        assert_eq!(st["live_fps_target"].as_u64(), Some(eff));

        // Freeze it (Game Mode auto-pause) and compare what X shows with the backbuffer.
        fs::write(&gm_path, r#"{"active":true}"#).unwrap();
        wait_for("the game mode pause", 5, || env.status()["pause_reason"] == json!("game_mode"));
        let frozen = env.status()["live_frames"].as_u64().unwrap();
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(env.status()["live_frames"].as_u64().unwrap(), frozen, "{scene}: paused wallpaper kept drawing");
        let screen = grab_window(&conn, win, 3840, 2160);
        let back = surface_shot_bgr(&env, &format!("{scene}-back.png"));
        assert_eq!(count_diff(&screen, &back, 0), 0, "{scene}: a dirty region never reached the screen");

        // A full repaint of the same frame (same phase, icons drawn from scratch) must look the
        // same as the incremental result.
        assert_eq!(ipc::ask(&env.sock(), "reload", Duration::from_secs(2)), AskResult::Reply("ok".into()));
        std::thread::sleep(Duration::from_millis(400));
        let full = grab_window(&conn, win, 3840, 2160);
        let off = count_diff(&screen, &full, 2);
        assert!(off == 0, "{scene}: {off} px differ by more than 2 levels from a full repaint");

        let _ = fs::remove_file(&gm_path);
        wait_for("the resume", 5, || env.status()["live_paused"] == json!(false));
    }

    // Hue shift reuses the cached icon overlay: a tick must look like a from-scratch repaint.
    fs::write(
        desk_cfg.join("config.json"),
        json!({
            "wallpaper": {"color": "#10203a", "style": "fill", "live": "off"},
            "wallpaper_hue_shift": "fast",
        })
        .to_string(),
    )
    .unwrap();
    wait_for("hue shift", 5, || env.status()["live_mode"] == json!("hue-shift"));
    let h0 = env.status()["hue_frames"].as_u64().unwrap();
    wait_for("hue ticks", 5, || env.status()["hue_frames"].as_u64().unwrap() >= h0 + 3);
    fs::write(&gm_path, r#"{"active":true}"#).unwrap();
    wait_for("the game mode pause", 5, || env.status()["pause_reason"] == json!("game_mode"));
    std::thread::sleep(Duration::from_millis(400));
    let ticked = grab_window(&conn, win, 3840, 2160);
    assert_eq!(ipc::ask(&env.sock(), "reload", Duration::from_secs(2)), AskResult::Reply("ok".into()));
    std::thread::sleep(Duration::from_millis(400));
    let full = grab_window(&conn, win, 3840, 2160);
    let off = count_diff(&ticked, &full, 2);
    assert!(off == 0, "hue-shift: {off} px differ by more than 2 levels from a full repaint");
    let _ = fs::remove_file(&gm_path);
    assert_eq!(ipc::ask(&env.sock(), "quit", Duration::from_secs(2)), AskResult::Reply("ok".into()));
}
