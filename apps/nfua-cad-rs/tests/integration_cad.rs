use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static XVFB_ALLOC_LOCK: Mutex<()> = Mutex::new(());

use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::shm_surface::PhysicalKeys;
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateWindowAux, EventMask, GrabMode, GrabStatus, ImageFormat,
    MapState, WindowClass,
};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;

struct HiddenXvfb {
    display: String,
    xvfb: Child,
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    runtime: PathBuf,
    daemon: Option<Child>,
}

impl HiddenXvfb {
    fn start(tag: &str) -> Self {
        Self::start_in_range(tag, 260, 264)
    }

    fn start_in_range(tag: &str, lo: u32, hi: u32) -> Self {
        let root = std::env::temp_dir().join(format!(
            "nfua-rust-lab-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = root.join("config");
        let runtime = root.join("runtime");
        fs::create_dir_all(&home).expect("mkdir home");
        fs::create_dir_all(&cfg).expect("mkdir cfg");
        fs::create_dir_all(&runtime).expect("mkdir runtime");
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).expect("chmod runtime");

        let _guard = XVFB_ALLOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut picked = None;
        for n in lo..=hi {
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
        let (display, xvfb) = picked.unwrap_or_else(|| panic!("no free Xvfb display in :{lo}..:{hi}"));
        Self {
            display,
            xvfb,
            root,
            home,
            cfg,
            runtime,
            daemon: None,
        }
    }

    fn sock(&self) -> PathBuf {
        self.runtime.join("cad-test.sock")
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-cad-rs"));
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &self.display)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("QT_SCALE_FACTOR", "2")
            .env("NFUA_CAD_SERVER", self.sock())
            .env("NFUA_CAD_TEST", "1")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c
    }

    fn wait_ready(&self) {
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if matches!(
                ipc::ask(&self.sock(), "PING", Duration::from_millis(300)),
                AskResult::Reply(_)
            ) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("daemon never answered PING");
    }

    fn status(&self) -> Value {
        let AskResult::Reply(s) = ipc::ask(&self.sock(), "STATUS", Duration::from_secs(2)) else {
            panic!("STATUS failed");
        };
        serde_json::from_str(&s).expect("STATUS json")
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

fn tap_keysym(conn: &RustConnection, pk: &PhysicalKeys, keysym: u32) {
    let kc = pk
        .code_for_keysym(keysym)
        .unwrap_or_else(|| panic!("no keycode for 0x{keysym:x}"));
    xtest::fake_input(conn, 2 /* KeyPress */, kc, 0, x11rb::NONE, 0, 0, 0).expect("xtest press");
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(20));
    xtest::fake_input(conn, 3 /* KeyRelease */, kc, 0, x11rb::NONE, 0, 0, 0)
        .expect("xtest release");
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(50));
}

fn click_at(conn: &RustConnection, root: u32, x: i16, y: i16) {
    xtest::fake_input(conn, 6 /* MotionNotify */, 0, 0, root, x, y, 0).expect("xtest motion");
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(20));
    xtest::fake_input(conn, 4 /* ButtonPress */, 1, 0, root, x, y, 0).expect("xtest btn down");
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(20));
    xtest::fake_input(conn, 5 /* ButtonRelease */, 1, 0, root, x, y, 0).expect("xtest btn up");
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(60));
}

fn wheel_at(conn: &RustConnection, root: u32, x: i16, y: i16, button: u8) {
    xtest::fake_input(conn, 6 /* MotionNotify */, 0, 0, root, x, y, 0).expect("xtest motion");
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(15));
    xtest::fake_input(conn, 4 /* ButtonPress */, button, 0, root, x, y, 0).expect("wheel press");
    xtest::fake_input(conn, 5 /* ButtonRelease */, button, 0, root, x, y, 0).expect("wheel rel");
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(70));
}

#[test]
fn test_cad_full_live_x11_grabs_raw_mode_xtest_pick_and_hidden_games() {
    let mut env = HiddenXvfb::start("cad-it1");

    // Seed fake /proc tree with a hidden Proton game (R25!) for --list --json verification
    let fake_proc = env.root.join("fake_proc");
    let mk_p = |pid: u32, comm: &str, ppid: u32, argv: &[&str], env_kv: &[(&str, &str)]| {
        let pdir = fake_proc.join(pid.to_string());
        fs::create_dir_all(&pdir).expect("mkdir proc");
        fs::write(
            pdir.join("stat"),
            format!("{pid} ({comm}) S {ppid} 1 1 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 5000 0 0\n"),
        )
        .expect("stat");
        let mut cmd = Vec::new();
        for a in argv {
            cmd.extend_from_slice(a.as_bytes());
            cmd.push(0);
        }
        fs::write(pdir.join("cmdline"), cmd).expect("cmdline");
        let mut ev = Vec::new();
        for (k, v) in env_kv {
            ev.extend_from_slice(k.as_bytes());
            ev.push(b'=');
            ev.extend_from_slice(v.as_bytes());
            ev.push(0);
        }
        fs::write(pdir.join("environ"), ev).expect("environ");
    };
    mk_p(
        400,
        "reaper",
        1,
        &["reaper", "SteamLaunch", "AppId=12210"],
        &[
            ("DISPLAY", &env.display),
            ("STEAM_COMPAT_DATA_PATH", "/games/12210"),
        ],
    );
    mk_p(
        401,
        "GTAIV.exe",
        400,
        &["Z:\\games\\GTAIV.exe"],
        &[
            ("DISPLAY", &env.display),
            ("WINEPREFIX", "/games/12210/pfx"),
            ("SteamAppId", "12210"),
        ],
    );
    mk_p(
        402,
        "wineserver",
        1,
        &["wineserver"],
        &[("WINEPREFIX", "/games/12210/pfx")],
    );

    let child = env
        .cmd()
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nfua-cad-rs");
    env.daemon = Some(child);
    env.wait_ready();

    // 1. SHOW in normal grab mode + verify already-shown idempotency
    let rep = ipc::ask(&env.sock(), "SHOW cli", Duration::from_secs(2));
    assert!(
        matches!(&rep, AskResult::Reply(s) if s.starts_with("OK shown")),
        "rep={rep:?}"
    );
    let rep_again = ipc::ask(&env.sock(), "SHOW cli", Duration::from_secs(2));
    assert!(
        matches!(&rep_again, AskResult::Reply(s) if s.starts_with("OK already")),
        "rep_again={rep_again:?}"
    );
    let st = env.status();
    assert_eq!(st["visible"], Value::Bool(true));
    assert_eq!(st["grab_keyboard"], Value::Bool(true));
    assert_eq!(st["grab_mouse"], Value::Bool(true));
    assert_eq!(st["page"], json!("main"));
    assert_eq!(st["scale"], json!(2.0));

    // 2. Real X11 XTest keyboard + mouse clicks + wheel scroll
    let (c_in, s_in) = RustConnection::connect(Some(&env.display)).expect("connect x11");
    let root_in = c_in.setup().roots[s_in].root;
    let pk = PhysicalKeys::from_connection(&c_in);

    // Inject 7 programs and test mouse wheel scroll on panel!
    let rows_payload = json!({
        "rows": (0..7).map(|i| json!({
            "win": 100 + i,
            "title": format!("Program {i}"),
            "app": format!("prog{i}"),
            "pid": 5000 + i,
            "kind": if i == 0 { "hung" } else { "window" },
            "age": if i == 0 { 6.0 } else { 0.0 },
            "culprit": i == 0,
            "group": if i == 0 { json!([5000, 5001]) } else { json!([]) }
        })).collect::<Vec<_>>()
    });
    assert_eq!(
        ipc::ask(
            &env.sock(),
            &format!("TEST_STATE {rows_payload}"),
            Duration::from_secs(2)
        ),
        AskResult::Reply("OK".into())
    );
    assert_eq!(env.status()["top"], json!(0));
    // Scroll wheel down at panel center (1920, 350 at 3840x2160@200%)
    wheel_at(&c_in, root_in, 1920, 350, 5);
    assert_eq!(env.status()["top"], json!(1));
    // Scroll wheel back up
    wheel_at(&c_in, root_in, 1920, 350, 4);
    assert_eq!(env.status()["top"], json!(0));

    // Click Troubleshoot corner button (bottom-left: x=24*2+60=108, y=2160-64*2+40=2072)
    click_at(&c_in, root_in, 120, 2072);
    assert_eq!(env.status()["page"], json!("troubleshoot"));

    // Escape returns to main
    tap_keysym(&c_in, &pk, 0xff1b);
    assert_eq!(env.status()["page"], json!("main"));

    // Click bottom-right Power icon (x=3840-72*2+48=3744, y=2160-72*2+48=2064)
    click_at(&c_in, root_in, 3744, 2064);
    assert_eq!(env.status()["focus"], json!("power:shutdown"));
    tap_keysym(&c_in, &pk, 0xff1b);
    assert_eq!(env.status()["focus"], json!("power"));

    // Press 'g' on row 0 (has game group) -> opens Kill game confirm page!
    tap_keysym(&c_in, &pk, b'1' as u32);
    tap_keysym(&c_in, &pk, b'g' as u32);
    assert_eq!(env.status()["page"], json!("confirm"));
    tap_keysym(&c_in, &pk, 0xff1b);
    assert_eq!(env.status()["page"], json!("main"));

    // Create a real client window on Xvfb so Pick mode can click and identify it!
    let dummy_win = c_in.generate_id().expect("wid");
    let screen = &c_in.setup().roots[s_in];
    c_in.create_window(
        screen.root_depth,
        dummy_win,
        root_in,
        500,
        500,
        400,
        300,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().event_mask(EventMask::EXPOSURE),
    )
    .expect("create dummy");
    c_in.map_window(dummy_win).expect("map dummy");
    c_in.flush().expect("flush");
    std::thread::sleep(Duration::from_millis(50));

    // Enter pick mode ('k'), click the dummy window at (700, 650) -> opens Confirm page!
    tap_keysym(&c_in, &pk, b'k' as u32);
    assert_eq!(env.status()["picking"], Value::Bool(true));
    click_at(&c_in, root_in, 700, 650);
    assert_eq!(env.status()["picking"], Value::Bool(false));
    assert_eq!(env.status()["page"], json!("confirm"));
    tap_keysym(&c_in, &pk, 0xff1b);
    let _ = c_in.destroy_window(dummy_win);
    let _ = c_in.flush();

    // Escape on main hides the page and drops RAII grabs
    tap_keysym(&c_in, &pk, 0xff1b);
    assert_eq!(env.status()["visible"], Value::Bool(false));

    // 3. Verify RAII grab was released by acquiring keyboard grab on independent client
    let gk = c_in
        .grab_keyboard(
            false,
            root_in,
            x11rb::CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .expect("grab_kbd")
        .reply()
        .expect("grab_kbd reply");
    assert_eq!(
        gk.status,
        GrabStatus::SUCCESS,
        "RAII CadGrabGuard must release keyboard grab on HIDE"
    );

    // 4. While c_in holds the keyboard grab (fullscreen game!), SHOW falls back to raw mode
    // AND XInput2 raw keys STILL control the page!
    let rep2 = ipc::ask(&env.sock(), "SHOW keys", Duration::from_secs(2));
    assert!(
        matches!(&rep2, AskResult::Reply(s) if s.starts_with("OK shown")),
        "raw SHOW failed: {rep2:?}"
    );
    std::thread::sleep(Duration::from_millis(260));
    let st2 = env.status();
    assert_eq!(st2["visible"], Value::Bool(true));
    assert_eq!(st2["raw_keyboard"], Value::Bool(true));
    assert_eq!(st2["mode"], json!("raw"));

    tap_keysym(&c_in, &pk, b'r' as u32);
    assert_eq!(
        env.status()["page"],
        json!("troubleshoot"),
        "XI2 raw key must work even while a fullscreen game holds XGrabKeyboard!"
    );
    let _ = c_in.ungrab_keyboard(x11rb::CURRENT_TIME);
    let _ = c_in.flush();
    assert_eq!(
        ipc::ask(&env.sock(), "HIDE", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );

    // 5. CLI --list --json with R25 hidden_games
    let out = env
        .cmd()
        .env("NFUA_CAD_PROC", &fake_proc)
        .args(["--list", "--json"])
        .output()
        .expect("--list --json");
    assert!(out.status.success());
    let list_json: Value = serde_json::from_slice(&out.stdout).expect("list json");
    let hg = list_json["hidden_games"].as_array().expect("hg array");
    assert_eq!(hg.len(), 1);
    assert_eq!(hg[0]["appid"], json!("12210"));
    assert_eq!(hg[0]["window_hidden"], Value::Bool(true));
    assert_eq!(hg[0]["label"], json!("Window hidden"));

    // 6. CLI --get / --set / --keys / --status contract
    let out_get = env.cmd().args(["--get", "ping_ms"]).output().expect("--get");
    assert!(out_get.status.success());
    assert_eq!(String::from_utf8_lossy(&out_get.stdout).trim(), "400");
    assert!(env
        .cmd()
        .args(["--set", "ping_ms=500"])
        .output()
        .expect("--set")
        .status
        .success());
    let out_get2 = env.cmd().args(["--get", "ping_ms"]).output().expect("--get2");
    assert_eq!(String::from_utf8_lossy(&out_get2.stdout).trim(), "500");
    let out_keys = env.cmd().args(["--keys"]).output().expect("--keys");
    assert!(String::from_utf8_lossy(&out_keys.stdout).contains("grab_settle_ms"));

    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

#[test]
fn test_cad_lock_refusal_late_show_and_claude_dryrun_gate() {
    let mut env = HiddenXvfb::start("cad-it2");

    // 1. Start daemon with NFUA_CAD_LOCKED=1 -> SHOW must return REFUSED locked!
    let child = env
        .cmd()
        .env("NFUA_CAD_LOCKED", "1")
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn locked daemon");
    env.daemon = Some(child);
    env.wait_ready();

    assert_eq!(
        ipc::ask(&env.sock(), "SHOW cli", Duration::from_secs(2)),
        AskResult::Reply("REFUSED locked".into())
    );
    assert_eq!(env.status()["blocked_locked"], json!(1));
    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    if let Some(mut d) = env.daemon.take() {
        let _ = d.wait();
    }

    // 2. Start daemon with CLAUDE_CODE_ENTRYPOINT=1 -> late SHOW + automation kill gate!
    let child2 = env
        .cmd()
        .env("CLAUDE_CODE_ENTRYPOINT", "1")
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn claude-gated daemon");
    env.daemon = Some(child2);
    env.wait_ready();

    // Late SHOW (mono=1ms, wait=50ms -> deadline 41ms << current monotonic ms)
    assert_eq!(
        ipc::ask(&env.sock(), "SHOW keys mono=1 wait=50", Duration::from_secs(2)),
        AskResult::Reply("LATE".into())
    );
    assert_eq!(env.status()["late"], json!(1));

    // Normal SHOW works, and attempting Force kill under CLAUDE* must be refused!
    let rep = ipc::ask(&env.sock(), "SHOW cli", Duration::from_secs(2));
    assert!(matches!(&rep, AskResult::Reply(s) if s.starts_with("OK shown")));
    let rows_payload = json!({
        "rows": [{
            "win": 777,
            "title": "Test Target",
            "app": "target",
            "pid": 999999,
            "kind": "hung",
            "age": 5.0,
            "culprit": true
        }]
    });
    assert_eq!(
        ipc::ask(
            &env.sock(),
            &format!("TEST_STATE {rows_payload}"),
            Duration::from_secs(2)
        ),
        AskResult::Reply("OK".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "KEY force:0", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    let st = env.status();
    let status_line = st["status_line"].as_str().unwrap_or("");
    assert!(
        status_line.contains("Refused in"),
        "CLAUDE* dry-run gate must refuse signaling: status_line={status_line:?}"
    );

    // 3. Standalone --standalone --dry-run --shot renders valid 3840x2160 PNG
    let shot_path = env.root.join("standalone.png");
    let out = env
        .cmd()
        .args([
            "--standalone",
            "--theme",
            "dark",
            "--page",
            "main",
            "--dry-run",
            "--shot",
            shot_path.to_str().expect("utf8 path"),
        ])
        .output()
        .expect("standalone");
    assert!(out.status.success());
    assert!(shot_path.exists());
    assert!(fs::metadata(&shot_path).expect("meta").len() > 10_000);

    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(c: Child) -> Self {
        Self(Some(c))
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child present")
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let dl = Instant::now() + timeout;
        while Instant::now() < dl {
            if let Some(st) = self.as_mut().try_wait().ok().flatten() {
                self.0 = None;
                return Some(st);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        None
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn find_viewable_cad_window(conn: &RustConnection, root: u32, skip: &[u32]) -> Option<u32> {
    let rep = conn.query_tree(root).ok()?.reply().ok()?;
    for &kid in rep.children.iter().rev() {
        if skip.contains(&kid) {
            continue;
        }
        let attr = conn.get_window_attributes(kid).ok()?.reply().ok()?;
        if attr.map_state != MapState::VIEWABLE {
            continue;
        }
        let name = conn
            .get_property(false, kid, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 64)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .unwrap_or_default();
        if name == "nfua-cad" {
            return Some(kid);
        }
    }
    None
}

fn capture_center_pixels(conn: &RustConnection, win: u32) -> Vec<u8> {
    conn.get_image(
        ImageFormat::Z_PIXMAP,
        win,
        1120,
        540,
        1600,
        1080,
        u32::MAX,
    )
    .expect("get_image")
    .reply()
    .expect("get_image reply")
    .data
}

#[test]
fn test_cad_standalone_interactive_stays_open_navigates_and_exits_on_escape() {
    let mut env = HiddenXvfb::start_in_range("cad-standalone", 230, 234);

    // 1. Start a resident daemon FIRST to verify --standalone NEVER clobbers its InstanceLock or socket!
    let daemon = env
        .cmd()
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");
    env.daemon = Some(daemon);
    env.wait_ready();
    let daemon_win = env.status()["window"].as_u64().unwrap_or(0) as u32;

    let (c_in, s_in) = RustConnection::connect(Some(&env.display)).expect("connect x11");
    let root_in = c_in.setup().roots[s_in].root;
    let pk = PhysicalKeys::from_connection(&c_in);

    // 2. Launch `nfua-cad-rs --standalone` WITHOUT `--shot` (exact Desktop shortcut path!)
    let mut standalone = ChildGuard::new(
        env.cmd()
            .arg("--standalone")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn standalone"),
    );

    // Wait for standalone's fullscreen `nfua-cad` window to appear & be viewable
    let dl = Instant::now() + Duration::from_secs(3);
    let mut stand_win = None;
    while Instant::now() < dl {
        if let Some(w) = find_viewable_cad_window(&c_in, root_in, &[daemon_win]) {
            stand_win = Some(w);
            break;
        }
        assert!(
            standalone.as_mut().try_wait().expect("try_wait").is_none(),
            "nfua-cad-rs --standalone exited prematurely before mapping!"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
    let stand_win = stand_win.expect("standalone fullscreen window never mapped");

    // Send a stray mouse-button release right after launch (simulating Desktop double-click lift)
    // right over Cancel/center — must be ignored during the first 150 ms!
    xtest::fake_input(&c_in, 6 /* MotionNotify */, 0, 0, root_in, 1920, 1500, 0)
        .expect("xtest motion");
    xtest::fake_input(&c_in, 5 /* ButtonRelease */, 1, 0, root_in, 1920, 1500, 0)
        .expect("stray release");
    let _ = c_in.flush();

    // Must stay open >500ms!
    std::thread::sleep(Duration::from_millis(550));
    assert!(
        standalone.as_mut().try_wait().expect("try_wait").is_none(),
        "nfua-cad-rs --standalone must stay open >500ms without --shot!"
    );

    // Live daemon must STILL be healthy & untouched!
    assert!(matches!(
        ipc::ask(&env.sock(), "PING", Duration::from_secs(1)),
        AskResult::Reply(ref s) if s.starts_with("OK ")
    ));
    assert_eq!(env.status()["visible"], Value::Bool(false));

    // Verify standalone holds keyboard + pointer grab!
    let gk_busy = c_in
        .grab_keyboard(
            false,
            root_in,
            x11rb::CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .expect("grab_kbd")
        .reply()
        .expect("grab_kbd reply");
    assert_eq!(
        gk_busy.status,
        GrabStatus::ALREADY_GRABBED,
        "standalone must hold active keyboard grab"
    );

    // 3. Live XTest navigation: Down arrow updates rendered focus frame
    let img_initial = capture_center_pixels(&c_in, stand_win);
    tap_keysym(&c_in, &pk, 0xff54 /* XK_Down */);
    std::thread::sleep(Duration::from_millis(60));
    assert!(
        standalone.as_mut().try_wait().expect("try_wait").is_none(),
        "standalone must remain open after Down navigation"
    );
    let img_after_down = capture_center_pixels(&c_in, stand_win);
    assert_ne!(
        img_initial, img_after_down,
        "Down key via XTest must visibly move keyboard focus on standalone page"
    );

    // 4. Live XTest click on Troubleshoot corner button switches to Troubleshoot page
    click_at(&c_in, root_in, 120, 2072);
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        standalone.as_mut().try_wait().expect("try_wait").is_none(),
        "standalone must remain open on Troubleshoot page"
    );
    let img_troubleshoot = capture_center_pixels(&c_in, stand_win);
    assert_ne!(
        img_after_down, img_troubleshoot,
        "Clicking Troubleshoot via XTest must switch to Troubleshoot page"
    );

    // Escape on Troubleshoot returns to Main (still open!)
    tap_keysym(&c_in, &pk, 0xff1b /* XK_Escape */);
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        standalone.as_mut().try_wait().expect("try_wait").is_none(),
        "Escape from Troubleshoot must return to Main without exiting yet"
    );
    let img_back_main = capture_center_pixels(&c_in, stand_win);
    assert_ne!(
        img_troubleshoot, img_back_main,
        "Escape from Troubleshoot must repaint Main page"
    );

    // 5. Escape on Main exits cleanly (code 0) and releases RAII grabs!
    tap_keysym(&c_in, &pk, 0xff1b /* XK_Escape */);
    let exit_st = standalone
        .wait_exit(Duration::from_secs(2))
        .expect("Escape on Main must cleanly exit standalone");
    assert!(exit_st.success(), "expected exit 0, got {exit_st:?}");

    // Verify RAII CadGrabGuard released keyboard & pointer grabs on exit!
    let gk_free = c_in
        .grab_keyboard(
            false,
            root_in,
            x11rb::CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .expect("grab_kbd_free")
        .reply()
        .expect("grab_kbd_free reply");
    assert_eq!(
        gk_free.status,
        GrabStatus::SUCCESS,
        "RAII CadGrabGuard must release keyboard grab when standalone exits"
    );
    let gp_free = c_in
        .grab_pointer(
            false,
            root_in,
            EventMask::BUTTON_PRESS,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .expect("grab_ptr_free")
        .reply()
        .expect("grab_ptr_free reply");
    assert_eq!(
        gp_free.status,
        GrabStatus::SUCCESS,
        "RAII CadGrabGuard must release pointer grab when standalone exits"
    );

    // 6. Transient AlreadyGrabbed retry test: while c_in holds BOTH grabs on launch,
    // releasing them 50 ms later must allow standalone's 30 ms retry to acquire them!
    let mut standalone2 = ChildGuard::new(
        env.cmd()
            .arg("--standalone")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn standalone2"),
    );
    let dl2 = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl2 {
        if find_viewable_cad_window(&c_in, root_in, &[daemon_win]).is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    std::thread::sleep(Duration::from_millis(50));
    let _ = c_in.ungrab_keyboard(x11rb::CURRENT_TIME);
    let _ = c_in.ungrab_pointer(x11rb::CURRENT_TIME);
    let _ = c_in.flush();

    // Retry every 30ms -> within 150ms standalone2 MUST now hold the keyboard grab!
    let dl3 = Instant::now() + Duration::from_millis(300);
    let mut reacquired = false;
    while Instant::now() < dl3 {
        let rep = c_in
            .grab_keyboard(
                false,
                root_in,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .expect("probe grab")
            .reply()
            .expect("probe grab reply");
        if rep.status == GrabStatus::ALREADY_GRABBED {
            reacquired = true;
            break;
        }
        let _ = c_in.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = c_in.flush();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        reacquired,
        "standalone must retry and acquire grab after transient AlreadyGrabbed clears"
    );
    tap_keysym(&c_in, &pk, 0xff1b /* XK_Escape */);
    let exit_st2 = standalone2
        .wait_exit(Duration::from_secs(2))
        .expect("Escape must exit standalone2");
    assert!(exit_st2.success(), "expected exit 0, got {exit_st2:?}");

    // 7. `--standalone --shot PATH` STILL works identically (1-frame PNG + JSON stdout exit 0)!
    let shot_path = env.root.join("standalone-shot-check.png");
    let shot_out = env
        .cmd()
        .args([
            "--standalone",
            "--theme",
            "light",
            "--page",
            "troubleshoot",
            "--shot",
            shot_path.to_str().expect("utf8 path"),
        ])
        .output()
        .expect("standalone --shot");
    assert!(shot_out.status.success());
    let shot_json: Value =
        serde_json::from_slice(&shot_out.stdout).expect("standalone --shot json stdout");
    assert_eq!(shot_json["page"], json!("troubleshoot"));
    assert!(shot_json["open_ms"].as_f64().is_some());
    assert!(shot_path.exists());
    assert!(fs::metadata(&shot_path).expect("meta").len() > 10_000);

    // Daemon still alive & clean shutdown
    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}
