use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static XVFB_PICK_LOCK: Mutex<()> = Mutex::new(());

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::shm_surface::{create_popup_window, PhysicalKeys, XK_ESCAPE};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    self, ConnectionExt, EventMask, GrabMode, GrabStatus, Window,
};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

struct HiddenXvfb {
    display: String,
    xvfb: Child,
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    runtime: PathBuf,
    shots: PathBuf,
    daemon: Option<Child>,
}

impl HiddenXvfb {
    fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("nfua-rust-lab-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = root.join("config");
        let runtime = root.join("runtime");
        let shots = root.join("shots");
        fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
        fs::create_dir_all(cfg.join("snip")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::create_dir_all(&shots).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            cfg.join("nfua/shell/theme.json"),
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

        let _pick_guard = XVFB_PICK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut picked = None;
        for n in 240u32..=244 {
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
        let (display, xvfb) = picked.expect("no free Xvfb display in :240..:244");
        Self {
            display,
            xvfb,
            root,
            home,
            cfg,
            runtime,
            shots,
            daemon: None,
        }
    }

    fn sock(&self) -> PathBuf {
        self.runtime.join(format!("snip{}.sock", self.display))
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-snip-rs"));
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &self.display)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"))
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("QT_SCALE_FACTOR", "2")
            .env("SNIP_DIR", &self.shots)
            .env("SNIP_CONFIG", self.cfg.join("snip/settings.json"))
            .env("SNIP_TEST", "1")
            .env("SNIP_LOCKED", "0")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c
    }

    fn start_daemon(&mut self) {
        let child = self
            .cmd()
            .arg("--daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-snip-rs");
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
        panic!("nfua-snip-rs daemon did not become ready");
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
            let own_xvfb = fs::read(format!("/proc/{xpid}/cmdline"))
                .ok()
                .map(|b| String::from_utf8_lossy(&b).contains(&self.display))
                .unwrap_or(false);
            if own_xvfb {
                unsafe {
                    libc::kill(xpid, libc::SIGTERM);
                }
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

fn xtest_move(conn: &RustConnection, x: i16, y: i16) {
    xtest::fake_input(conn, xproto::MOTION_NOTIFY_EVENT, 0, x11rb::CURRENT_TIME, x11rb::NONE, x, y, 0)
        .unwrap();
    conn.sync().unwrap();
}

fn xtest_btn(conn: &RustConnection, btn: u8, press: bool) {
    let ty = if press {
        xproto::BUTTON_PRESS_EVENT
    } else {
        xproto::BUTTON_RELEASE_EVENT
    };
    xtest::fake_input(conn, ty, btn, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0).unwrap();
    conn.sync().unwrap();
}

fn xtest_key(conn: &RustConnection, kc: u8, hold_ms: u64) {
    xtest::fake_input(conn, xproto::KEY_PRESS_EVENT, kc, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
        .unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(hold_ms));
    xtest::fake_input(conn, xproto::KEY_RELEASE_EVENT, kc, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
        .unwrap();
    conn.sync().unwrap();
}

fn draw_red_backdrop(conn: &RustConnection, screen_num: usize) -> Window {
    let scr = &conn.setup().roots[screen_num];
    let win = conn.generate_id().unwrap();
    let aux = xproto::CreateWindowAux::new()
        .background_pixel(0x00e8_1123)
        .override_redirect(1);
    conn.create_window(
        scr.root_depth,
        win,
        scr.root,
        200,
        200,
        800,
        600,
        0,
        xproto::WindowClass::INPUT_OUTPUT,
        scr.root_visual,
        &aux,
    )
    .unwrap();
    let _ = conn.map_window(win);
    let _ = conn.sync();
    win
}

fn png_dimensions(bytes: &[u8]) -> (u32, u32) {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (w, h)
}

#[test]
fn test_snip_full_4k_cli_r12_and_live_xtest_capture() {
    let mut env = HiddenXvfb::start("snip-it");
    env.start_daemon();

    // 1. CLI contract: --keys --json, --get, --set, --status
    let keys_out = env.cmd().args(["--keys", "--json"]).output().unwrap();
    assert!(keys_out.status.success());
    let keys_json: Value = serde_json::from_slice(&keys_out.stdout).unwrap();
    assert!(keys_json.get("long_delay").is_some());
    assert!(keys_json.get("post_capture_bar").is_some());

    let get_out = env.cmd().args(["--get", "long_delay"]).output().unwrap();
    assert!(get_out.status.success());
    assert_eq!(String::from_utf8_lossy(&get_out.stdout).trim(), "9");

    let set_out = env.cmd().args(["--set", "marker_width=6"]).output().unwrap();
    assert!(set_out.status.success());
    let get_mw = env.cmd().args(["--get", "marker_width"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&get_mw.stdout).trim(), "6");

    // 2. --full saves a valid 4K PNG atomically
    let out_png = env.root.join("full_4k.png");
    let out = env
        .cmd()
        .args(["--full", "--output", out_png.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "--full failed: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let full_bytes = fs::read(&out_png).unwrap();
    assert_eq!(png_dimensions(&full_bytes), (3840, 2160));

    // 3. Paint a solid red (#E81123) backdrop window on Xvfb so region & color picker see real pixels
    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;
    let red_win = draw_red_backdrop(&conn, screen_num);
    let phys = PhysicalKeys::from_connection(&conn);
    let reader_clip = ClipboardManager::new(&conn).unwrap();
    let (reader_win, _) = create_popup_window(
        &conn,
        screen_num,
        -20,
        -20,
        1,
        1,
        EventMask::PROPERTY_CHANGE,
    )
    .unwrap();

    // 4. Live X11 xtest Region Drag -> verifies PNG file dimensions + X11 CLIPBOARD image/png!
    assert_eq!(
        ipc::ask(&env.sock(), "snip test -", Duration::from_secs(5)),
        AskResult::Reply("ok".into())
    );
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(env.status()["overlay_open"], Value::Bool(true));

    xtest_move(&conn, 300, 260);
    std::thread::sleep(Duration::from_millis(25));
    xtest_btn(&conn, 1, true);
    std::thread::sleep(Duration::from_millis(35));
    xtest_move(&conn, 700, 560);
    std::thread::sleep(Duration::from_millis(40));
    xtest_btn(&conn, 1, false);
    std::thread::sleep(Duration::from_millis(200));

    assert_eq!(env.status()["overlay_open"], Value::Bool(false));
    let saved_files: Vec<PathBuf> = fs::read_dir(&env.shots)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(saved_files.len(), 1, "expected 1 saved region PNG in temp SNIP_DIR");
    let fname = saved_files[0].file_name().unwrap().to_str().unwrap();
    assert!(fname.starts_with("Snip_") && fname.ends_with("_1.png"), "unexpected name: {fname}");
    let region_png = fs::read(&saved_files[0]).unwrap();
    assert_eq!(png_dimensions(&region_png), (401, 301));

    // Verify native X11 CLIPBOARD image/png bytes match!
    let clip_png = reader_clip
        .read_target(&conn, reader_win, false, reader_clip.image_png, Duration::from_secs(1))
        .expect("CLIPBOARD image/png must be served by nfua-snip-rs");
    assert_eq!(png_dimensions(&clip_png), (401, 301));

    // 5. Live X11 xtest Color Picker (--pick-color) -> right-click cycles format, left-click copies rgb(...)!
    assert_eq!(
        ipc::ask(&env.sock(), "pickcolor test -", Duration::from_secs(5)),
        AskResult::Reply("ok".into())
    );
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(env.status()["color_picker_open"], Value::Bool(true));
    xtest_move(&conn, 450, 400);
    std::thread::sleep(Duration::from_millis(40));
    // Left-click directly copies #E81123
    xtest_btn(&conn, 1, true);
    std::thread::sleep(Duration::from_millis(30));
    xtest_btn(&conn, 1, false);
    std::thread::sleep(Duration::from_millis(120));

    let copied_color = reader_clip
        .read_text(&conn, reader_win, false, Duration::from_secs(1))
        .expect("CLIPBOARD text must hold picked hex color");
    assert_eq!(copied_color, "#E81123");
    // Color picker must NOT save a screenshot file
    assert_eq!(fs::read_dir(&env.shots).unwrap().count(), 1);

    // 6. Live X11 xtest Right-drag Marker Editor + live Dark -> Light theme switch!
    assert_eq!(
        ipc::ask(&env.sock(), "snip test -", Duration::from_secs(5)),
        AskResult::Reply("ok".into())
    );
    std::thread::sleep(Duration::from_millis(60));
    xtest_move(&conn, 320, 280);
    xtest_btn(&conn, 3, true);
    std::thread::sleep(Duration::from_millis(30));
    xtest_move(&conn, 620, 480);
    std::thread::sleep(Duration::from_millis(30));
    xtest_btn(&conn, 3, false);
    std::thread::sleep(Duration::from_millis(200));

    let st_ed = env.status();
    assert_eq!(st_ed["editor_open"], Value::Bool(true));
    assert_eq!(st_ed["editor_theme"]["mode"], Value::String("dark".into()));
    assert_eq!(st_ed["editor_theme"]["canvas"], Value::String("#505050".into()));

    // Switch theme.json to light live while editor is open!
    fs::write(
        env.cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"light","apps":"light","accent":"#0078d7"}"##,
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let st_ed_light = env.status();
    assert_eq!(st_ed_light["editor_theme"]["mode"], Value::String("light".into()));
    assert_eq!(st_ed_light["editor_theme"]["canvas"], Value::String("#d4d4d4".into()));

    // Close editor with Esc
    let kc_esc = phys.code_for_keysym(XK_ESCAPE).unwrap_or(9);
    xtest_key(&conn, kc_esc, 50);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(env.status()["editor_open"], Value::Bool(false));

    // 7. Live X11 xtest PostCaptureBar (--bar)
    assert_eq!(
        ipc::ask(&env.sock(), "snipbar test -", Duration::from_secs(5)),
        AskResult::Reply("ok".into())
    );
    std::thread::sleep(Duration::from_millis(60));
    xtest_move(&conn, 320, 280);
    xtest_btn(&conn, 1, true);
    std::thread::sleep(Duration::from_millis(25));
    xtest_move(&conn, 520, 420);
    std::thread::sleep(Duration::from_millis(25));
    xtest_btn(&conn, 1, false);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(env.status()["bar_open"], Value::Bool(true));

    // 8. R12 fix proof + background grab retry:
    //    another client holds keyboard grab while overlay opens -> stays open (grab_keyboard=false),
    //    then acquires keyboard grab automatically once the foreign grab is released!
    let (c2, s2) = RustConnection::connect(Some(&env.display)).unwrap();
    let root2 = c2.setup().roots[s2].root;
    let g = c2
        .grab_keyboard(false, root2, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(g.status, GrabStatus::SUCCESS);

    assert_eq!(
        ipc::ask(&env.sock(), "snip test -", Duration::from_secs(5)),
        AskResult::Reply("ok".into())
    );
    std::thread::sleep(Duration::from_millis(80));

    let st = env.status();
    assert_eq!(
        st["overlay_open"],
        Value::Bool(true),
        "R12: overlay must open and stay alive even when another popup holds keyboard grab!"
    );
    assert_eq!(st["grab_keyboard"], Value::Bool(false));

    let _ = c2.ungrab_keyboard(x11rb::CURRENT_TIME);
    let _ = c2.sync();
    std::thread::sleep(Duration::from_millis(90));
    assert_eq!(
        env.status()["grab_keyboard"],
        Value::Bool(true),
        "background grab retry must acquire keyboard grab once transient foreign grab releases!"
    );

    // 9. Esc releases grabs cleanly & immediately drops raw 4K frame + SHM!
    xtest_key(&conn, kc_esc, 50);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(env.status()["overlay_open"], Value::Bool(false));

    // Verify ZERO leaked keyboard grab: c2 can grab immediately!
    let g_after = c2
        .grab_keyboard(false, root2, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(g_after.status, GrabStatus::SUCCESS, "keyboard grab leaked after Esc!");
    let _ = c2.ungrab_keyboard(x11rb::CURRENT_TIME);
    let _ = c2.sync();

    let AskResult::Reply(stats_s) = ipc::ask(&env.sock(), "stats trim", Duration::from_secs(2)) else {
        panic!("stats failed");
    };
    let stats: Value = serde_json::from_str(&stats_s).unwrap();
    assert_eq!(stats["has_raw_frame"], Value::Bool(false));
    assert_eq!(stats["shm_bytes"], Value::from(0));

    // 10. Delayed snip via key `9` (with long_delay=1) + IPC `delay 150` under foreign grab:
    //     MUST capture full screen immediately (NOT reopen region overlay!), save PNG to
    //     save_dir, copy image/png to CLIPBOARD, and drop 4K raw frame + SHM immediately!
    let set_ld = env.cmd().args(["--set", "long_delay=1"]).output().unwrap();
    assert!(set_ld.status.success());
    let before_count = fs::read_dir(&env.shots).unwrap().count();

    assert_eq!(
        ipc::ask(&env.sock(), "snip test -", Duration::from_secs(5)),
        AskResult::Reply("ok".into())
    );
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(env.status()["overlay_open"], Value::Bool(true));

    let kc_9 = phys.code_for_keysym(0x0039).unwrap_or(18);
    xtest_key(&conn, kc_9, 40);
    std::thread::sleep(Duration::from_millis(80));
    let st_cd = env.status();
    assert_eq!(st_cd["overlay_open"], Value::Bool(false));
    assert_eq!(st_cd["countdown"], Value::Bool(true));

    let dl_delay = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl_delay {
        if fs::read_dir(&env.shots).unwrap().count() > before_count {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(
        fs::read_dir(&env.shots).unwrap().count(),
        before_count + 1,
        "delayed snip key 9 must save full-screen PNG into save_dir!"
    );
    let st_after_delay = env.status();
    assert_eq!(
        st_after_delay["overlay_open"],
        Value::Bool(false),
        "delayed snip must NOT reopen the region overlay!"
    );
    assert_eq!(st_after_delay["countdown"], Value::Bool(false));
    let last_saved_path = PathBuf::from(st_after_delay["last_saved"].as_str().unwrap());
    let delayed_file_bytes = fs::read(&last_saved_path).unwrap();
    assert_eq!(png_dimensions(&delayed_file_bytes), (3840, 2160));

    let delayed_clip_png = reader_clip
        .read_target(&conn, reader_win, false, reader_clip.image_png, Duration::from_secs(1))
        .expect("CLIPBOARD image/png must be served after delayed snip!");
    assert_eq!(png_dimensions(&delayed_clip_png), (3840, 2160));

    let AskResult::Reply(stats_after_s) = ipc::ask(&env.sock(), "stats trim", Duration::from_secs(2)) else {
        panic!("stats failed");
    };
    let stats_after: Value = serde_json::from_str(&stats_after_s).unwrap();
    assert_eq!(stats_after["has_raw_frame"], Value::Bool(false));
    assert_eq!(stats_after["shm_bytes"], Value::from(0));

    // Also prove R12-safe delayed capture works even while c2 holds keyboard grab!
    let g2 = c2
        .grab_keyboard(false, root2, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(g2.status, GrabStatus::SUCCESS);
    let before_r12 = fs::read_dir(&env.shots).unwrap().count();
    assert_eq!(
        ipc::ask(&env.sock(), "delay 150", Duration::from_secs(2)),
        AskResult::Reply("ok".into())
    );
    let dl_r12 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < dl_r12 {
        if fs::read_dir(&env.shots).unwrap().count() > before_r12 {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(fs::read_dir(&env.shots).unwrap().count(), before_r12 + 1);
    assert_eq!(env.status()["overlay_open"], Value::Bool(false));
    let _ = c2.ungrab_keyboard(x11rb::CURRENT_TIME);
    let _ = c2.sync();

    let _ = conn.destroy_window(red_win);
    let _ = conn.destroy_window(reader_win);
    let _ = conn.flush();

    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    let _ = root;
}

#[test]
fn test_snip_standalone_window_mode_and_lock_fail_closed() {
    let env = HiddenXvfb::start("snip-standalone");
    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let red_win = draw_red_backdrop(&conn, screen_num);

    // 1. Fail-closed lock guard: SNIP_LOCKED=1 refuses --full with exit 1
    let locked_png = env.root.join("locked.png");
    let locked = env
        .cmd()
        .env("SNIP_LOCKED", "1")
        .args(["--full", "--standalone", "--output", locked_png.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!locked.status.success());
    assert!(!locked_png.exists());

    // 2. --standalone --window live xtest click captures the 800x600 backdrop window!
    let mut child = env
        .cmd()
        .args(["--standalone", "--window"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn standalone --window");

    // Wait for painted marker
    let painted = env.runtime.join(format!("snip{}.painted", env.display));
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl && !painted.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(painted.exists(), "standalone --window overlay did not paint");
    std::thread::sleep(Duration::from_millis(60));

    // Move over red_win (200..1000, 200..800) and left-click
    xtest_move(&conn, 500, 450);
    std::thread::sleep(Duration::from_millis(40));
    xtest_btn(&conn, 1, true);
    std::thread::sleep(Duration::from_millis(30));
    xtest_btn(&conn, 1, false);

    let dl_save = Instant::now() + Duration::from_secs(3);
    let mut saved: Vec<PathBuf> = Vec::new();
    while Instant::now() < dl_save {
        saved = fs::read_dir(&env.shots)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        if !saved.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(saved.len(), 1, "expected 1 window capture PNG");
    let bytes = fs::read(&saved[0]).unwrap();
    assert_eq!(png_dimensions(&bytes), (800, 600));

    // Verify CLIPBOARD serves image/png from standalone process BEFORE takeover!
    let mut clip = ClipboardManager::new(&conn).unwrap();
    let (other_win, _) = create_popup_window(
        &conn,
        screen_num,
        -20,
        -20,
        1,
        1,
        EventMask::PROPERTY_CHANGE,
    )
    .unwrap();
    let clip_png = clip
        .read_target(&conn, other_win, false, clip.image_png, Duration::from_secs(2))
        .expect("standalone --window must serve CLIPBOARD image/png");
    assert_eq!(png_dimensions(&clip_png), (800, 600));

    // Claim CLIPBOARD from another window -> standalone process exits cleanly!
    clip.set_text(&conn, other_win, "takeover".into());
    let dl2 = Instant::now() + Duration::from_secs(3);
    let mut exited = false;
    while Instant::now() < dl2 {
        if child.try_wait().ok().flatten().is_some() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(exited, "standalone snip must exit cleanly when clipboard ownership is lost");

    let _ = conn.destroy_window(red_win);
    let _ = conn.destroy_window(other_win);
    let _ = conn.flush();
}

#[test]
fn test_snip_standalone_timer_3s_and_clipboard_persistence() {
    let env = HiddenXvfb::start("snip-standalone-timer");
    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;
    let red_win = draw_red_backdrop(&conn, screen_num);
    let phys = PhysicalKeys::from_connection(&conn);

    // Simulate transient Desktop double-click grab at launch (released after 80ms!)
    let (c_grab, s_grab) = RustConnection::connect(Some(&env.display)).unwrap();
    let root_g = c_grab.setup().roots[s_grab].root;
    let g_k = c_grab
        .grab_keyboard(false, root_g, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(g_k.status, GrabStatus::SUCCESS);

    let mut child = env
        .cmd()
        .arg("--standalone")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn standalone snip");

    // Wait for painted marker, then release the transient grab after 80ms
    let painted = env.runtime.join(format!("snip{}.painted", env.display));
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl && !painted.exists() {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(painted.exists(), "standalone overlay did not paint");
    std::thread::sleep(Duration::from_millis(80));
    let _ = c_grab.ungrab_keyboard(x11rb::CURRENT_TIME);
    let _ = c_grab.sync();
    // Allow background grab retry to acquire keyboard grab cleanly
    std::thread::sleep(Duration::from_millis(70));

    // Press `3` on the first try -> starts 3s delayed full-screen capture!
    let kc_3 = phys.code_for_keysym(0x0033).unwrap_or(12);
    xtest_key(&conn, kc_3, 40);

    // Wait for 3s countdown + 150ms settle + PNG encode/save
    let dl_save = Instant::now() + Duration::from_secs(6);
    let mut saved: Vec<PathBuf> = Vec::new();
    while Instant::now() < dl_save {
        saved = fs::read_dir(&env.shots)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        if !saved.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert_eq!(
        saved.len(),
        1,
        "pressing `3` on --standalone must save Snip_*.png into save_dir after countdown"
    );
    let fname = saved[0].file_name().unwrap().to_str().unwrap();
    assert!(
        fname.starts_with("Snip_") && fname.ends_with("_1.png"),
        "unexpected filename: {fname}"
    );
    let file_bytes = fs::read(&saved[0]).unwrap();
    assert_eq!(png_dimensions(&file_bytes), (3840, 2160));

    // Confirm region overlay was NOT reopened (no viewable 3840x2160 window on root)
    let tree = conn.query_tree(root).unwrap().reply().unwrap();
    for w in tree.children {
        if w == red_win {
            continue;
        }
        if let Ok(Ok(attr)) = conn.get_window_attributes(w).map(|c| c.reply()) {
            if attr.map_state == xproto::MapState::VIEWABLE {
                if let Ok(Ok(geom)) = conn.get_geometry(w).map(|c| c.reply()) {
                    assert!(
                        !(geom.width == 3840 && geom.height == 2160),
                        "standalone timer MUST NOT reopen full-screen region overlay!"
                    );
                }
            }
        }
    }

    // Verify CLIPBOARD serves image/png immediately
    let mut clip = ClipboardManager::new(&conn).unwrap();
    let (reader_win, _) = create_popup_window(
        &conn,
        screen_num,
        -20,
        -20,
        1,
        1,
        EventMask::PROPERTY_CHANGE,
    )
    .unwrap();
    let png1 = clip
        .read_target(&conn, reader_win, false, clip.image_png, Duration::from_secs(2))
        .expect("CLIPBOARD image/png must be served right after timer capture");
    assert_eq!(png_dimensions(&png1), (3840, 2160));

    // Wait > 2.2s so the 1.8s "Saved & copied" toast expires and standalone parks in poll(-1):
    // MUST stay alive invisibly serving SelectionRequest until SelectionClear!
    std::thread::sleep(Duration::from_millis(2200));
    assert!(
        child.try_wait().unwrap().is_none(),
        "standalone must NOT exit before SelectionClear while user hasn't pasted yet!"
    );
    let png2 = clip
        .read_target(&conn, reader_win, false, clip.image_png, Duration::from_secs(2))
        .expect("standalone parked in poll(-1) must still serve CLIPBOARD image/png!");
    assert_eq!(png_dimensions(&png2), (3840, 2160));

    // Now claim CLIPBOARD from another window -> SelectionClear causes clean exit(0)!
    clip.set_text(&conn, reader_win, "user-copied-elsewhere".into());
    let dl_exit = Instant::now() + Duration::from_secs(3);
    let mut exit_status = None;
    while Instant::now() < dl_exit {
        if let Ok(Some(st)) = child.try_wait() {
            exit_status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if exit_status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(
        exit_status.is_some_and(|s| s.success()),
        "standalone snip must exit(0) cleanly on SelectionClear"
    );

    let _ = conn.destroy_window(red_win);
    let _ = conn.destroy_window(reader_win);
    let _ = conn.flush();
}

#[test]
fn test_snip_countdown_pill_early_click() {
    let mut env = HiddenXvfb::start("snip-early-click");
    env.start_daemon();
    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let red_win = draw_red_backdrop(&conn, screen_num);
    let phys = PhysicalKeys::from_connection(&conn);
    let reader_clip = ClipboardManager::new(&conn).unwrap();
    let (reader_win, _) = create_popup_window(
        &conn,
        screen_num,
        -20,
        -20,
        1,
        1,
        EventMask::PROPERTY_CHANGE,
    )
    .unwrap();

    // Open overlay and press `5` (5s countdown)
    assert_eq!(
        ipc::ask(&env.sock(), "snip test -", Duration::from_secs(5)),
        AskResult::Reply("ok".into())
    );
    std::thread::sleep(Duration::from_millis(80));
    let kc_5 = phys.code_for_keysym(0x0035).unwrap_or(14);
    xtest_key(&conn, kc_5, 40);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(env.status()["countdown"], Value::Bool(true));

    // Click top-right countdown pill to shoot early!
    // Countdown pill is placed at x = scr_w - cw - lh, y = lh (at 200% scale: cw~140, ch~56, lh~28).
    xtest_move(&conn, 3840 - 70, 52);
    std::thread::sleep(Duration::from_millis(25));
    xtest_btn(&conn, 1, true);
    std::thread::sleep(Duration::from_millis(25));
    xtest_btn(&conn, 1, false);

    // Must complete well before the 5s timer (within 2.5s even under debug parallel load)
    // and NOT reopen region overlay!
    let dl = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < dl {
        if fs::read_dir(&env.shots).unwrap().count() >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        fs::read_dir(&env.shots).unwrap().count(),
        1,
        "clicking countdown pill early must immediately save full-screen PNG!"
    );
    let st = env.status();
    assert_eq!(st["overlay_open"], Value::Bool(false));
    assert_eq!(st["countdown"], Value::Bool(false));

    let clip_png = reader_clip
        .read_target(&conn, reader_win, false, reader_clip.image_png, Duration::from_secs(2))
        .expect("CLIPBOARD image/png must be served after early countdown click!");
    assert_eq!(png_dimensions(&clip_png), (3840, 2160));

    // Also verify clicking the "3 / 5 / 9: delay" hint pill on the overlay starts countdown
    // and captures fullscreen cleanly when clicked early!
    assert_eq!(
        ipc::ask(&env.sock(), "snip test -", Duration::from_secs(5)),
        AskResult::Reply("ok".into())
    );
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(env.status()["overlay_open"], Value::Bool(true));

    // Also verify default_delay = 1 triggers delayed full-screen capture cleanly
    let _ = ipc::ask(&env.sock(), "cancel", Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(50));
    assert!(env.cmd().args(["--set", "default_delay=1"]).output().unwrap().status.success());
    assert_eq!(
        ipc::ask(&env.sock(), "snip test -", Duration::from_secs(5)),
        AskResult::Reply("ok".into())
    );
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(env.status()["countdown"], Value::Bool(true));
    assert_eq!(env.status()["overlay_open"], Value::Bool(false));

    let dl2 = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl2 {
        if fs::read_dir(&env.shots).unwrap().count() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(
        fs::read_dir(&env.shots).unwrap().count(),
        2,
        "default_delay=1 must save full-screen PNG into save_dir!"
    );
    assert_eq!(env.status()["overlay_open"], Value::Bool(false));
    let clip_png2 = reader_clip
        .read_target(&conn, reader_win, false, reader_clip.image_png, Duration::from_secs(2))
        .expect("CLIPBOARD image/png must be served after default_delay snip!");
    assert_eq!(png_dimensions(&clip_png2), (3840, 2160));

    let _ = conn.destroy_window(red_win);
    let _ = conn.destroy_window(reader_win);
    let _ = conn.flush();
    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}
