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
use x11rb::wrapper::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateWindowAux, EventMask, GrabMode, GrabStatus, ImageFormat,
    InputFocus, MapState, PropMode, WindowClass,
};
use x11rb::protocol::xtest;
use x11rb::protocol::Event;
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

    /// `NFUA_CAD_IT_DISPLAYS=LO-HI` (both `>= 100`) moves every test into one hidden range.
    fn display_range(lo: u32, hi: u32) -> (u32, u32) {
        std::env::var("NFUA_CAD_IT_DISPLAYS")
            .ok()
            .and_then(|v| {
                let (a, b) = v.split_once('-')?;
                Some((a.trim().parse::<u32>().ok()?, b.trim().parse::<u32>().ok()?))
            })
            .filter(|&(a, b)| a >= 100 && a <= b)
            .unwrap_or((lo, hi))
    }

    fn start_in_range(tag: &str, lo: u32, hi: u32) -> Self {
        let (lo, hi) = Self::display_range(lo, hi);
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

/// SHOW over a foreign fullscreen override-redirect window succeeds, the periodic lock check
/// does not hide the page again, then HIDE.
fn assert_shows_over_cover(env: &HiddenXvfb) {
    let rep = ipc::ask(&env.sock(), "SHOW cli", Duration::from_secs(2));
    assert!(
        matches!(&rep, AskResult::Reply(s) if s.starts_with("OK shown")),
        "SHOW over a fullscreen override-redirect window: {rep:?}"
    );
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        env.status()["visible"],
        Value::Bool(true),
        "the page must stay up over a window that is not the locker's"
    );
    assert_eq!(
        ipc::ask(&env.sock(), "HIDE", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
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

    // 4. While c_in holds the keyboard grab (fullscreen game!), CAD takes the slave keyboards
    // from the grabbed master, so its keys control the page and never reach the game.
    let rep2 = ipc::ask(&env.sock(), "SHOW keys", Duration::from_secs(2));
    assert!(
        matches!(&rep2, AskResult::Reply(s) if s.starts_with("OK shown")),
        "SHOW over a keyboard grab failed: {rep2:?}"
    );
    std::thread::sleep(Duration::from_millis(260));
    let st2 = env.status();
    assert_eq!(st2["visible"], Value::Bool(true));
    assert_eq!(st2["raw_keyboard"], Value::Bool(false), "{st2}");
    assert_eq!(st2["grab_keyboard"], Value::Bool(true), "{st2}");
    assert_eq!(st2["mode"], json!("grab"));
    while let Ok(Some(_)) = c_in.poll_for_event() {}

    tap_keysym(&c_in, &pk, b'r' as u32);
    assert_eq!(
        env.status()["page"],
        json!("troubleshoot"),
        "keys must work even while a fullscreen game holds XGrabKeyboard!"
    );
    let mut leaked = 0;
    while let Ok(Some(ev)) = c_in.poll_for_event() {
        if matches!(ev, Event::KeyPress(_) | Event::KeyRelease(_)) {
            leaked += 1;
        }
    }
    assert_eq!(leaked, 0, "the grabbing game must not see keys typed into the page");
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
    if let Some(mut d) = env.daemon.take() {
        let _ = d.wait();
    }

    // 4. Without NFUA_CAD_TEST=1 (even with NFUA_COMMON_RESTART_TEST=1): test IPC commands are
    // rejected, and a foreign fullscreen override-redirect window (game, overlay, frozen
    // screensaver) never makes SHOW refuse: only verified lock state does.
    let child3 = env
        .cmd()
        .env_remove("NFUA_CAD_TEST")
        .env("NFUA_COMMON_RESTART_TEST", "1")
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn non-test daemon");
    env.daemon = Some(child3);
    env.wait_ready();

    assert_eq!(
        ipc::ask(&env.sock(), "TEST_STATE {\"rows\":[]}", Duration::from_secs(2)),
        AskResult::Reply("ERR unknown command".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "KEY force:0", Duration::from_secs(2)),
        AskResult::Reply("ERR unknown command".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "SHOT /tmp/should-not-write.png", Duration::from_secs(2)),
        AskResult::Reply("ERR unknown command".into())
    );

    let (c_ov, s_ov) = RustConnection::connect(Some(&env.display)).expect("connect x11");
    let root_ov = c_ov.setup().roots[s_ov].root;
    let scr_ov = &c_ov.setup().roots[s_ov];
    let curtain = c_ov.generate_id().expect("wid");
    c_ov.create_window(
        scr_ov.root_depth,
        curtain,
        root_ov,
        0,
        0,
        scr_ov.width_in_pixels,
        scr_ov.height_in_pixels,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::EXPOSURE),
    )
    .expect("create curtain");
    c_ov.map_window(curtain).expect("map curtain");
    c_ov.sync().expect("sync curtain");

    assert_shows_over_cover(&env);
    let _ = c_ov.destroy_window(curtain);
    let _ = c_ov.sync();

    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

#[test]
fn test_cad_lock_refusal_late_show_and_agent_dryrun_gate() {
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

    // 2. Start daemon marked as an agent session (neutral read-only marker) -> late SHOW +
    // automation kill gate!
    let child2 = env
        .cmd()
        .env(nfua_common_rs::agent_gate::READONLY_VAR, "1")
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn agent-gated daemon");
    env.daemon = Some(child2);
    env.wait_ready();

    // Late SHOW (mono=1ms, wait=50ms -> deadline 41ms << current monotonic ms)
    assert_eq!(
        ipc::ask(&env.sock(), "SHOW keys mono=1 wait=50", Duration::from_secs(2)),
        AskResult::Reply("LATE".into())
    );
    assert_eq!(env.status()["late"], json!(1));

    // Normal SHOW works, and attempting Force kill in an agent session must be refused!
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
        "agent-session dry-run gate must refuse signaling: status_line={status_line:?}"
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
    if let Some(mut d) = env.daemon.take() {
        let _ = d.wait();
    }

    // 4. Without NFUA_CAD_TEST=1 (even with NFUA_COMMON_RESTART_TEST=1): test IPC commands are
    // rejected, and a foreign fullscreen override-redirect window (game, overlay, frozen
    // screensaver) never makes SHOW refuse: only verified lock state does.
    let child3 = env
        .cmd()
        .env_remove("NFUA_CAD_TEST")
        .env("NFUA_COMMON_RESTART_TEST", "1")
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn non-test daemon");
    env.daemon = Some(child3);
    env.wait_ready();

    assert_eq!(
        ipc::ask(&env.sock(), "TEST_STATE {\"rows\":[]}", Duration::from_secs(2)),
        AskResult::Reply("ERR unknown command".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "KEY force:0", Duration::from_secs(2)),
        AskResult::Reply("ERR unknown command".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "SHOT /tmp/should-not-write.png", Duration::from_secs(2)),
        AskResult::Reply("ERR unknown command".into())
    );

    let (c_ov, s_ov) = RustConnection::connect(Some(&env.display)).expect("connect x11");
    let root_ov = c_ov.setup().roots[s_ov].root;
    let scr_ov = &c_ov.setup().roots[s_ov];
    let curtain = c_ov.generate_id().expect("wid");
    c_ov.create_window(
        scr_ov.root_depth,
        curtain,
        root_ov,
        0,
        0,
        scr_ov.width_in_pixels,
        scr_ov.height_in_pixels,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::EXPOSURE),
    )
    .expect("create curtain");
    c_ov.map_window(curtain).expect("map curtain");
    c_ov.sync().expect("sync curtain");

    assert_shows_over_cover(&env);
    let _ = c_ov.destroy_window(curtain);
    let _ = c_ov.sync();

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
    if let Some(mut d) = env.daemon.take() {
        let _ = d.wait();
    }

    // 4. Without NFUA_CAD_TEST=1 (even with NFUA_COMMON_RESTART_TEST=1): test IPC commands are
    // rejected, and a foreign fullscreen override-redirect window (game, overlay, frozen
    // screensaver) never makes SHOW refuse: only verified lock state does.
    let child3 = env
        .cmd()
        .env_remove("NFUA_CAD_TEST")
        .env("NFUA_COMMON_RESTART_TEST", "1")
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn non-test daemon");
    env.daemon = Some(child3);
    env.wait_ready();

    assert_eq!(
        ipc::ask(&env.sock(), "TEST_STATE {\"rows\":[]}", Duration::from_secs(2)),
        AskResult::Reply("ERR unknown command".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "KEY force:0", Duration::from_secs(2)),
        AskResult::Reply("ERR unknown command".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "SHOT /tmp/should-not-write.png", Duration::from_secs(2)),
        AskResult::Reply("ERR unknown command".into())
    );

    let (c_ov, s_ov) = RustConnection::connect(Some(&env.display)).expect("connect x11");
    let root_ov = c_ov.setup().roots[s_ov].root;
    let scr_ov = &c_ov.setup().roots[s_ov];
    let curtain = c_ov.generate_id().expect("wid");
    c_ov.create_window(
        scr_ov.root_depth,
        curtain,
        root_ov,
        0,
        0,
        scr_ov.width_in_pixels,
        scr_ov.height_in_pixels,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::EXPOSURE),
    )
    .expect("create curtain");
    c_ov.map_window(curtain).expect("map curtain");
    c_ov.sync().expect("sync curtain");

    assert_shows_over_cover(&env);
    let _ = c_ov.destroy_window(curtain);
    let _ = c_ov.sync();

    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}


#[test]
fn test_cad_allows_nfua_wm_override_frame_attributes_client_and_restores_focus() {
    let mut env = HiddenXvfb::start_in_range("cad-wm-frame", 265, 270);
    let child = env
        .cmd()
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");
    env.daemon = Some(child);
    env.wait_ready();

    let (conn, scr_num) = RustConnection::connect(Some(&env.display)).expect("connect x11");
    let root = conn.setup().roots[scr_num].root;
    let scr = &conn.setup().roots[scr_num];
    let scr_w = scr.width_in_pixels;
    let scr_h = scr.height_in_pixels;
    let atoms = nfua_cad_rs::x11_cad::Atoms::intern(&conn).expect("intern atoms");

    // Build a `nfua-wm`-style override-redirect fullscreen frame wrapping a managed `WM_STATE` client.
    let wm_frame = conn.generate_id().expect("frame id");
    conn.create_window(
        scr.root_depth,
        wm_frame,
        root,
        0,
        0,
        scr_w,
        scr_h,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
    )
    .expect("create wm_frame");
    conn.change_property8(
        PropMode::REPLACE,
        wm_frame,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"WMFrameWindow",
    )
    .expect("frame name");

    let game_win = conn.generate_id().expect("game id");
    conn.create_window(
        scr.root_depth,
        game_win,
        wm_frame,
        0,
        0,
        scr_w,
        scr_h,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().event_mask(EventMask::EXPOSURE),
    )
    .expect("create game_win");
    conn.change_property8(
        PropMode::REPLACE,
        game_win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"ArenaGame",
    )
    .expect("game name");
    conn.change_property32(
        PropMode::REPLACE,
        game_win,
        atoms.wm_state,
        atoms.wm_state,
        &[1u32, 0u32],
    )
    .expect("set WM_STATE");

    conn.map_window(game_win).expect("map game_win");
    conn.map_window(wm_frame).expect("map wm_frame");
    conn.set_input_focus(InputFocus::POINTER_ROOT, game_win, x11rb::CURRENT_TIME)
        .expect("focus game_win");
    conn.sync().expect("sync frame+game");

    // 1. `nfua-wm`-style frame must NOT be mistaken for a screen-lock curtain, and `window_at`
    // must resolve through the override-redirect frame to the managed client window.
    let mon = (0, 0, scr_w as i32, scr_h as i32);
    assert!(nfua_cad_rs::x11_cad::wraps_managed_client(&conn, &atoms, wm_frame));
    assert!(nfua_cad_rs::x11_cad::covering_overrides(&conn, root, &atoms, &[], mon, mon).is_empty());
    assert_eq!(
        nfua_cad_rs::x11_cad::window_at(
            &conn,
            root,
            &atoms,
            (scr_w / 2) as i32,
            (scr_h / 2) as i32,
            &[],
        ),
        game_win,
        "window_at must resolve override-redirect WM frame to managed game client"
    );

    // 2. CAD SHOW must SUCCEED over the fullscreen game frame (not REFUSED locked!).
    let show_reply = ipc::ask(&env.sock(), "SHOW cli", Duration::from_secs(2));
    match show_reply {
        AskResult::Reply(ref s) if s.starts_with("OK shown") => {}
        other => panic!("expected OK shown over nfua-wm fullscreen frame, got {other:?}"),
    }

    // 3. CAD HIDE must restore X11 input focus back to `game_win`.
    assert_eq!(
        ipc::ask(&env.sock(), "HIDE", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    let restored = conn
        .get_input_focus()
        .expect("get_input_focus")
        .reply()
        .expect("focus reply")
        .focus;
    assert_eq!(
        restored, game_win,
        "CAD hide must restore X11 input focus to the previous client window"
    );

    // 4. Listing and ping-round attribution must resolve to `game_win`, NEVER `wm_frame`.
    let out = env.cmd().args(["--list", "--json"]).output().expect("--list");
    assert!(out.status.success());
    let list_json: Value = serde_json::from_slice(&out.stdout).expect("list json");
    let wins = list_json["windows"].as_array().expect("windows array");
    assert!(
        wins.iter().any(|w| w["window"] == json!(game_win) && w["title"] == json!("ArenaGame")),
        "expected managed game client in --list, got {wins:?}"
    );
    assert!(
        !wins.iter().any(|w| w["window"] == json!(wm_frame)),
        "WM frame must never be attributed in --list: {wins:?}"
    );

    // Also exercise `PingTracker` override-redirect scanning when `_NET_CLIENT_LIST` does not
    // include `game_win`: `hang.rs` must still attribute `game_win` (and its PID), never `wm_frame`.
    let mut dummy_proc = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn dummy game proc");
    let game_pid = dummy_proc.id();
    conn.change_property32(
        PropMode::REPLACE,
        wm_frame,
        atoms.net_wm_pid,
        AtomEnum::CARDINAL,
        &[1u32],
    )
    .expect("set wm_frame _NET_WM_PID");
    conn.change_property32(
        PropMode::REPLACE,
        game_win,
        atoms.net_wm_pid,
        AtomEnum::CARDINAL,
        &[game_pid],
    )
    .expect("set game_win _NET_WM_PID");
    let dummy = conn.generate_id().expect("dummy id");
    conn.change_property32(
        PropMode::REPLACE,
        root,
        atoms.net_client_list,
        AtomEnum::WINDOW,
        &[dummy],
    )
    .expect("set dummy _NET_CLIENT_LIST");
    conn.sync().expect("sync client list");
    let mut tracker = nfua_cad_rs::hang::PingTracker::new();
    tracker.start_now();
    // Pass `xres_ok = false` here because `game_win` was created by this test process (whose own
    // PID is always self-protected); this verifies frame->client resolution and PID attribution.
    let cands = tracker
        .poll_step(&conn, root, &atoms, false, &[], mon, 20, 5.0)
        .expect("ping round completes immediately when no window supports _NET_WM_PING");
    let _ = dummy_proc.kill();
    let _ = dummy_proc.wait();
    assert!(
        cands
            .iter()
            .any(|c| c.win == game_win && c.pid == game_pid && c.title == "ArenaGame"),
        "PingTracker must resolve override-redirect frame to game_win with game_pid: {cands:?}"
    );
    assert!(
        !cands.iter().any(|c| c.win == wm_frame),
        "PingTracker must never emit the WM frame as a killable candidate: {cands:?}"
    );

    // 5. A bare override-redirect fullscreen window (no WM_STATE descendant: a frameless game,
    // an overlay, a frozen screensaver) covers the screen, but it is not the locker's, so the
    // page still shows over it and stays up.
    let curtain = conn.generate_id().expect("curtain id");
    conn.create_window(
        scr.root_depth,
        curtain,
        root,
        0,
        0,
        scr_w,
        scr_h,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().override_redirect(1),
    )
    .expect("create curtain");
    conn.map_window(curtain).expect("map curtain");
    conn.sync().expect("sync curtain");
    let covers = nfua_cad_rs::x11_cad::covering_overrides(&conn, root, &atoms, &[], mon, mon);
    assert_eq!(covers, vec![curtain]);
    let owner = nfua_cad_rs::x11_cad::cover_owner(&conn, true, curtain);
    assert_eq!(owner, nfua_cad_rs::x11_cad::CoverOwner::Other);
    assert!(!nfua_cad_rs::x11_cad::screen_locked(false, false, &[owner]));
    assert_shows_over_cover(&env);

    let _ = conn.destroy_window(curtain);
    let _ = conn.destroy_window(game_win);
    let _ = conn.destroy_window(wm_frame);
    let _ = conn.sync();
    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

/// Write an executable stand-in script into `dir`.
fn standin(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, format!("#!/bin/sh\n{body}\n")).expect("write stand-in");
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).expect("chmod stand-in");
    p
}

fn wait_for<F: Fn(&Value) -> bool>(env: &HiddenXvfb, what: &str, ok: F) -> Value {
    let dl = Instant::now() + Duration::from_secs(5);
    loop {
        let st = env.status();
        if ok(&st) {
            return st;
        }
        assert!(Instant::now() < dl, "timed out waiting for {what}: {st}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn status_line(st: &Value) -> String {
    st["status_line"].as_str().unwrap_or("").to_string()
}

fn key(env: &HiddenXvfb, act: &str) {
    assert_eq!(
        ipc::ask(&env.sock(), &format!("KEY {act}"), Duration::from_secs(2)),
        AskResult::Reply("OK".into()),
        "KEY {act}"
    );
}

fn show(env: &HiddenXvfb) {
    let rep = ipc::ask(&env.sock(), "SHOW cli", Duration::from_secs(2));
    assert!(matches!(&rep, AskResult::Reply(s) if s.starts_with("OK")), "SHOW: {rep:?}");
}

fn wait_ran(log: &Path, what: &str) -> String {
    let dl = Instant::now() + Duration::from_secs(3);
    loop {
        let txt = fs::read_to_string(log).unwrap_or_default();
        if txt.contains(what) || Instant::now() >= dl {
            return txt;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn test_cad_leaving_actions_report_failures_and_session_commands_are_strict() {
    let mut env = HiddenXvfb::start_in_range("cad-launch", 271, 275);
    let bin = env.root.join("standins");
    fs::create_dir_all(&bin).expect("mkdir standins");
    let log = env.root.join("ran.log");
    let log_s = log.to_str().expect("utf8").to_string();
    // Stand-ins only: nothing here can lock, switch, sign out or power off anything.
    standin(&bin, "nfua-taskmgr", "exit 3");
    standin(&bin, "nfua-sessiond", &format!("echo \"sessiond $*\" >> '{log_s}'\nexit 0"));
    standin(&bin, "shutdown-countdown", &format!("echo countdown >> '{log_s}'\nexit 0"));
    standin(&bin, "nfua-lockscreen", &format!("echo \"lockscreen $*\" >> '{log_s}'\nexit 1"));
    // Taskbar power entries: the user's countdown is honoured, a shell command is ignored.
    let tb = env.cfg.join("nfua").join("taskbar");
    fs::create_dir_all(&tb).expect("mkdir taskbar cfg");
    fs::write(
        tb.join("config.json"),
        json!({"power": {"shutdown": "shutdown-countdown", "restart": "sh -c 'echo pwned'"}}).to_string(),
    )
    .expect("taskbar cfg");
    // nfua-cad's own commands: one missing program, and a Sign out override that must not win.
    let cad = env.cfg.join("nfua").join("cad");
    fs::create_dir_all(&cad).expect("mkdir cad cfg");
    fs::write(
        cad.join("config.json"),
        json!({"commands": {"password": "nfua-test-missing-tool", "signout": "loginctl terminate-user nobody"}})
            .to_string(),
    )
    .expect("cad cfg");

    let path = format!("{}:/usr/bin:/bin", bin.display());
    let child = env
        .cmd()
        .env("PATH", &path)
        .env("NFUA_CAD_STANDINS", &bin)
        .env("NFUA_CAD_TEST_SWITCH", "0")
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");
    env.daemon = Some(child);
    env.wait_ready();
    let ran = || fs::read_to_string(&log).unwrap_or_default();

    // Switch user: the probe said no, so the tile is disabled and says why when asked.
    show(&env);
    let st = wait_for(&env, "switch probe", |s| s["switch_available"] == json!(false));
    assert_eq!(st["visible"], Value::Bool(true));
    key(&env, "switch");
    let st = env.status();
    assert_eq!(st["visible"], Value::Bool(true));
    assert!(status_line(&st).contains("Not available"), "{st}");
    assert!(!ran().contains("lockscreen"), "a disabled Switch user never runs the helper");

    // Missing command: the page stays and names the problem.
    key(&env, "password");
    let st = env.status();
    assert_eq!(st["visible"], Value::Bool(true), "a missing command must not hide the page");
    let line = status_line(&st);
    assert!(
        line.contains("Could not start") && line.contains("nfua-test-missing-tool is not installed"),
        "{line}"
    );

    // Refused command (a real system program in test mode): reported, nothing run.
    key(&env, "lock");
    let st = env.status();
    assert_eq!(st["visible"], Value::Bool(true));
    assert!(status_line(&st).contains("Could not start"), "{st}");

    // Quick failing exit: the page hides, then comes back with the exit code.
    key(&env, "taskmgr");
    let st = wait_for(&env, "Task Manager failure", |s| {
        s["visible"] == json!(true) && status_line(s).contains("exit 3")
    });
    assert!(status_line(&st).contains("Task Manager"), "{st}");

    // Sign out: always `nfua-sessiond --logout`, whatever the config says.
    key(&env, "signout");
    assert_eq!(env.status()["page"], json!("confirm"));
    key(&env, "confirm:signout");
    wait_for(&env, "sign out", |s| s["visible"] == json!(false));
    assert!(ran().contains("sessiond --logout"), "{}", ran());
    assert!(!ran().contains("terminate"));

    // Shut down: the user's own countdown from the taskbar config runs.
    show(&env);
    key(&env, "power:shutdown");
    key(&env, "confirm:shutdown");
    wait_for(&env, "shut down", |s| s["visible"] == json!(false));
    let txt = wait_ran(&log, "countdown");
    assert!(txt.contains("countdown"), "{txt}");

    // Restart: the shell command in the taskbar config is ignored; nfua-sessiond --reboot runs.
    show(&env);
    key(&env, "power:restart");
    key(&env, "confirm:restart");
    wait_for(&env, "restart", |s| s["visible"] == json!(false));
    let txt = wait_ran(&log, "sessiond --reboot");
    assert!(txt.contains("sessiond --reboot"), "{txt}");
    assert!(!txt.contains("pwned"));
    let last_error = env.status()["last_error"].as_str().unwrap_or("").to_string();
    assert!(last_error.contains("ignored"), "{last_error}");

    // Sign out with nfua-sessiond missing: said on the page, nothing else is tried.
    fs::remove_file(bin.join("nfua-sessiond")).expect("rm sessiond stand-in");
    show(&env);
    key(&env, "signout");
    key(&env, "confirm:signout");
    let st = env.status();
    assert_eq!(st["visible"], Value::Bool(true));
    let line = status_line(&st);
    assert!(line.contains("Sign out could not start") && line.contains("nfua-sessiond"), "{line}");
    assert!(!ran().contains("terminate"));

    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

#[test]
fn test_cad_scale_follows_resource_manager_and_scale_json_live() {
    let mut env = HiddenXvfb::start_in_range("cad-scale", 276, 280);
    let shell_dir = env.cfg.join("nfua").join("shell");
    fs::create_dir_all(&shell_dir).expect("mkdir shell cfg");
    let child = env
        .cmd()
        .env_remove("QT_SCALE_FACTOR")
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");
    env.daemon = Some(child);
    env.wait_ready();

    let (conn, scr) = RustConnection::connect(Some(&env.display)).expect("connect x11");
    let root = conn.setup().roots[scr].root;
    let set_dpi = |dpi: u32| {
        conn.change_property8(
            PropMode::REPLACE,
            root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            format!("Xft.dpi:\t{dpi}\n").as_bytes(),
        )
        .expect("set RESOURCE_MANAGER");
        conn.sync().expect("sync");
    };

    // Re-resolved on show: a scale set while hidden is used at once.
    set_dpi(192);
    show(&env);
    assert_eq!(env.status()["scale"], json!(2.0));
    assert_eq!(env.status()["screen"], json!([3840, 2160]));

    // Live while shown: RESOURCE_MANAGER change.
    set_dpi(144);
    wait_for(&env, "scale 1.5", |s| s["scale"] == json!(1.5));

    // Live while shown: scale.json (once nothing above it in the order says otherwise).
    conn.delete_property(root, AtomEnum::RESOURCE_MANAGER.into())
        .expect("delete RESOURCE_MANAGER");
    conn.sync().expect("sync");
    wait_for(&env, "scale 1.0 without any source", |s| s["scale"] == json!(1.0));
    fs::write(shell_dir.join("scale.json"), r#"{"scale": 1.75}"#).expect("scale.json");
    wait_for(&env, "scale 1.75", |s| s["scale"] == json!(1.75));
    assert_eq!(env.status()["visible"], Value::Bool(true));

    // Hidden, then shown again: still current.
    assert_eq!(
        ipc::ask(&env.sock(), "HIDE", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    fs::write(shell_dir.join("scale.json"), r#"{"scale": 1.25}"#).expect("scale.json");
    show(&env);
    assert_eq!(env.status()["scale"], json!(1.25));

    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

/// A client window that takes the focus and the keyboard (and optionally the pointer) the way
/// the password prompt and the snipping overlay do, and reports what reached it.
struct GrabbingClient {
    conn: RustConnection,
    root: u32,
    win: u32,
}

impl GrabbingClient {
    fn new(display: &str, pointer_too: bool) -> Self {
        let (conn, scr_num) = RustConnection::connect(Some(display)).expect("connect x11");
        let scr = &conn.setup().roots[scr_num];
        let root = scr.root;
        let win = conn.generate_id().expect("id");
        conn.create_window(
            scr.root_depth,
            win,
            root,
            400,
            400,
            600,
            300,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(
                EventMask::KEY_PRESS
                    | EventMask::KEY_RELEASE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::FOCUS_CHANGE,
            ),
        )
        .expect("create prompt");
        conn.map_window(win).expect("map prompt");
        conn.sync().expect("sync");
        std::thread::sleep(Duration::from_millis(50));
        conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME)
            .expect("focus prompt");
        let k = conn
            .grab_keyboard(false, win, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
            .expect("grab kbd")
            .reply()
            .expect("grab kbd reply");
        assert_eq!(k.status, GrabStatus::SUCCESS);
        if pointer_too {
            let p = conn
                .grab_pointer(
                    false,
                    win,
                    EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    x11rb::CURRENT_TIME,
                )
                .expect("grab ptr")
                .reply()
                .expect("grab ptr reply");
            assert_eq!(p.status, GrabStatus::SUCCESS);
        }
        conn.sync().expect("sync");
        Self { conn, root, win }
    }

    /// Key and button events received since the last call (keycodes / buttons, press = true).
    fn input(&self) -> Vec<(char, u8, bool)> {
        let _ = self.conn.sync();
        std::thread::sleep(Duration::from_millis(40));
        let mut out = Vec::new();
        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            match ev {
                Event::KeyPress(e) => out.push(('k', e.detail, true)),
                Event::KeyRelease(e) => out.push(('k', e.detail, false)),
                Event::ButtonPress(e) => out.push(('b', e.detail, true)),
                Event::ButtonRelease(e) => out.push(('b', e.detail, false)),
                _ => {}
            }
        }
        out
    }

    fn has_focus(&self) -> bool {
        self.conn
            .get_input_focus()
            .expect("focus")
            .reply()
            .expect("focus reply")
            .focus
            == self.win
    }

    /// Core modifier and button state of the master devices.
    fn master_mask(&self) -> u16 {
        self.conn
            .query_pointer(self.root)
            .expect("query pointer")
            .reply()
            .expect("query pointer reply")
            .mask
            .into()
    }

    fn pointer_at(&self) -> (i16, i16) {
        let r = self
            .conn
            .query_pointer(self.root)
            .expect("query pointer")
            .reply()
            .expect("query pointer reply");
        (r.root_x, r.root_y)
    }
}

fn fake_key(conn: &RustConnection, code: u8, down: bool) {
    xtest::fake_input(conn, if down { 2 } else { 3 }, code, 0, x11rb::NONE, 0, 0, 0).expect("xtest key");
    conn.sync().expect("sync");
}

/// A password prompt holds the focus and the keyboard; Ctrl+Alt+Del shows the security page.
/// The page owns the keyboard anyway: nothing typed there (`qwz`, Esc) reaches the prompt, Esc
/// closes the page only, the focus goes back to the prompt and no modifier is left stuck.
#[test]
fn test_cad_owns_the_keyboard_over_a_prompt_that_holds_a_grab() {
    let mut env = HiddenXvfb::start_in_range("cad-over-prompt", 276, 280);
    let child = env
        .cmd()
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");
    env.daemon = Some(child);
    env.wait_ready();

    let (typist, _) = RustConnection::connect(Some(&env.display)).expect("connect typist");
    let pk = PhysicalKeys::from_connection(&typist);
    let code = |sym: u32| pk.code_for_keysym(sym).unwrap_or_else(|| panic!("keysym 0x{sym:x}"));
    let (ctrl, alt, del, esc) = (code(0xffe3), code(0xffe9), code(0xffff), code(0xff1b));

    let prompt = GrabbingClient::new(&env.display, false);
    let _ = prompt.input();

    // The chord itself goes to the prompt (it holds the keyboard when it is pressed).
    for c in [ctrl, alt, del] {
        fake_key(&typist, c, true);
    }
    let rep = ipc::ask(&env.sock(), "SHOW cli", Duration::from_secs(2));
    assert!(matches!(&rep, AskResult::Reply(s) if s.starts_with("OK shown")), "{rep:?}");
    std::thread::sleep(Duration::from_millis(120));
    let st = env.status();
    assert_eq!(st["grab_slaves"], json!(0), "slaves are not taken while keys are down: {st}");
    for c in [del, alt, ctrl] {
        fake_key(&typist, c, false);
    }
    let st = wait_for(&env, "keyboard taken from the prompt", |s| {
        s["grab_keyboard"] == Value::Bool(true) && s["mode"] == json!("grab")
    });
    assert!(st["grab_slaves"].as_u64().unwrap_or(0) > 0, "{st}");
    let _ = prompt.input();

    for sym in [b'q' as u32, b'w' as u32, b'z' as u32] {
        tap_keysym(&typist, &pk, sym);
    }
    assert_eq!(env.status()["visible"], Value::Bool(true));
    assert_eq!(prompt.input(), vec![], "keys typed into the page must not reach the prompt");

    // Esc: press and release both stay with the page, which closes alone.
    fake_key(&typist, esc, true);
    std::thread::sleep(Duration::from_millis(60));
    fake_key(&typist, esc, false);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(env.status()["visible"], Value::Bool(false));
    assert_eq!(prompt.input(), vec![], "Esc must not reach (and cancel) the prompt");
    assert!(prompt.has_focus(), "the focus goes back to the prompt");
    assert_eq!(prompt.master_mask() & 0xff, 0, "no modifier may stay stuck");

    // The prompt types normally again.
    tap_keysym(&typist, &pk, b'a' as u32);
    let a = code(b'a' as u32);
    assert_eq!(prompt.input(), vec![('k', a, true), ('k', a, false)]);

    // Once the prompt lets go while the page is up, the page switches to its own core grab.
    let rep = ipc::ask(&env.sock(), "SHOW cli", Duration::from_secs(2));
    assert!(matches!(&rep, AskResult::Reply(s) if s.starts_with("OK shown")), "{rep:?}");
    wait_for(&env, "slaves taken", |s| s["grab_slaves"].as_u64().unwrap_or(0) > 0);
    prompt.conn.ungrab_keyboard(x11rb::CURRENT_TIME).expect("ungrab");
    prompt.conn.sync().expect("sync");
    let st = wait_for(&env, "core grab instead of slaves", |s| s["grab_slaves"] == json!(0));
    assert_eq!(st["grab_keyboard"], Value::Bool(true), "{st}");
    let busy = prompt
        .conn
        .grab_keyboard(false, prompt.win, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .expect("grab")
        .reply()
        .expect("grab reply");
    assert_eq!(busy.status, GrabStatus::ALREADY_GRABBED, "the page holds the core grab now");
    assert_eq!(
        ipc::ask(&env.sock(), "HIDE", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

/// A snipping overlay holds the keyboard and the pointer: the page still opens and owns both.
/// The cursor follows the mouse, clicks and keys stay with the page, Esc closes only the page.
#[test]
fn test_cad_owns_keyboard_and_pointer_over_an_overlay_that_grabs_both() {
    let mut env = HiddenXvfb::start_in_range("cad-over-overlay", 281, 285);
    let child = env
        .cmd()
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");
    env.daemon = Some(child);
    env.wait_ready();

    let (typist, scr) = RustConnection::connect(Some(&env.display)).expect("connect typist");
    let root = typist.setup().roots[scr].root;
    let pk = PhysicalKeys::from_connection(&typist);
    let overlay = GrabbingClient::new(&env.display, true);
    let _ = overlay.input();

    show(&env);
    let st = wait_for(&env, "keyboard and pointer taken", |s| {
        s["grab_keyboard"] == Value::Bool(true) && s["grab_mouse"] == Value::Bool(true)
    });
    assert_eq!(st["mode"], json!("grab"), "{st}");

    // The visible cursor follows the taken mouse.
    xtest::fake_input(&typist, 6, 0, 0, root, 1234, 987, 0).expect("motion");
    typist.sync().expect("sync");
    let dl = Instant::now() + Duration::from_secs(1);
    while overlay.pointer_at() != (1234, 987) && Instant::now() < dl {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(overlay.pointer_at(), (1234, 987), "the cursor must follow the mouse");

    // A click on an empty part of the page and the troubleshoot key: all for the page.
    click_at(&typist, root, 1900, 1500);
    tap_keysym(&typist, &pk, b'r' as u32);
    assert_eq!(env.status()["page"], json!("troubleshoot"));
    tap_keysym(&typist, &pk, 0xff1b);
    assert_eq!(env.status()["page"], json!("main"));
    tap_keysym(&typist, &pk, 0xff1b);
    assert_eq!(env.status()["visible"], Value::Bool(false));
    assert_eq!(overlay.input(), vec![], "nothing done on the page may reach the overlay");
    assert_eq!(overlay.master_mask() & 0x1fff, 0, "no key or button may stay down");

    // The overlay gets its input back.
    click_at(&typist, root, 500, 500);
    assert_eq!(overlay.input(), vec![('b', 1, true), ('b', 1, false)]);
}

/// Without any other grab, an Esc held past the page's close never reaches the window that
/// gets the focus back: CAD keeps the keyboard until the key is up.
#[test]
fn test_cad_keeps_the_esc_release_after_closing() {
    let mut env = HiddenXvfb::start_in_range("cad-esc-release", 286, 290);
    let child = env
        .cmd()
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");
    env.daemon = Some(child);
    env.wait_ready();

    let (typist, _) = RustConnection::connect(Some(&env.display)).expect("connect typist");
    let pk = PhysicalKeys::from_connection(&typist);
    let esc = pk.code_for_keysym(0xff1b).expect("Esc");
    let app = GrabbingClient::new(&env.display, false);
    app.conn.ungrab_keyboard(x11rb::CURRENT_TIME).expect("ungrab");
    app.conn.sync().expect("sync");
    let _ = app.input();

    show(&env);
    assert_eq!(env.status()["grab_slaves"], json!(0), "a free keyboard is grabbed the usual way");
    fake_key(&typist, esc, true);
    let st = wait_for(&env, "page closed on Esc", |s| s["visible"] == Value::Bool(false));
    assert_eq!(st["release_drain"], Value::Bool(true), "{st}");
    std::thread::sleep(Duration::from_millis(150));
    fake_key(&typist, esc, false);
    wait_for(&env, "keyboard given back", |s| s["release_drain"] == Value::Bool(false));
    assert_eq!(app.input(), vec![], "the Esc release belongs to the page");
    assert!(app.has_focus());
    tap_keysym(&typist, &pk, b'a' as u32);
    let a = pk.code_for_keysym(b'a' as u32).expect("a");
    assert_eq!(app.input(), vec![('k', a, true), ('k', a, false)]);
}
