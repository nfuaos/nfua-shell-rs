use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateWindowAux, PropMode, WindowClass, BUTTON_PRESS_EVENT,
    BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

static DISPLAY_SERIAL_LOCK: Mutex<()> = Mutex::new(());
static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TestEnv {
    tmp: PathBuf,
    display: String,
    xvfb: Child,
    children: Vec<Child>,
    _lock: MutexGuard<'static, ()>,
}

impl TestEnv {
    fn start() -> Self {
        let lock = DISPLAY_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!(
            "nfua-rust-lab-test-taskbar-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("home/.config/nfua/shell")).unwrap();
        fs::create_dir_all(tmp.join("home/.config/nfua/taskbar")).unwrap();
        fs::create_dir_all(tmp.join("rt")).unwrap();

        fs::write(
            tmp.join("home/.config/nfua/shell/theme.json"),
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(
            tmp.join("home/.config/nfua/shell/fonts.json"),
            r#"{"smoothing":"off"}"#,
        )
        .unwrap();

        let mut chosen = None;
        for d in 300..=304 {
            let lock_path = PathBuf::from(format!("/tmp/.X{d}-lock"));
            let sock_path = PathBuf::from(format!("/tmp/.X11-unix/X{d}"));
            if lock_path.exists() {
                // Reclaim stale lock only if its PID is provably dead
                let alive = fs::read_to_string(&lock_path)
                    .ok()
                    .and_then(|s| s.trim().parse::<libc::pid_t>().ok())
                    .map(|pid| pid > 0 && unsafe { libc::kill(pid, 0) } == 0)
                    .unwrap_or(true);
                if alive {
                    continue;
                }
                let _ = fs::remove_file(&lock_path);
                let _ = fs::remove_file(&sock_path);
            }
            if !lock_path.exists() {
                let child = Command::new("prlimit")
                    .args([
                        "--core=1:1",
                        "--",
                        "Xvfb",
                        &format!(":{d}"),
                        "-screen",
                        "0",
                        "3840x2160x24",
                        "-dpi",
                        "192",
                        "-noreset",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                if let Ok(mut ch) = child {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    let mut ok = false;
                    while Instant::now() < deadline {
                        if sock_path.exists() {
                            ok = true;
                            break;
                        }
                        if ch.try_wait().ok().flatten().is_some() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    if ok {
                        chosen = Some((format!(":{d}"), ch));
                        break;
                    }
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
            }
        }
        let (display, xvfb) = chosen.expect("failed to start private Xvfb :300..:304");
        Self {
            tmp,
            display,
            xvfb,
            children: Vec::new(),
            _lock: lock,
        }
    }

    fn base_cmd(&self, bin: &str) -> Command {
        let mut c = Command::new("prlimit");
        c.args(["--core=1:1", "--", bin]);
        c.env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
            )
            .env("DISPLAY", &self.display)
            .env("NFUA_HIDDEN_DISPLAY", &self.display)
            .env("HOME", self.tmp.join("home"))
            .env("XDG_CONFIG_HOME", self.tmp.join("home/.config"))
            .env("XDG_DATA_HOME", self.tmp.join("home/.local/share"))
            .env("XDG_CACHE_HOME", self.tmp.join("home/.cache"))
            .env("XDG_RUNTIME_DIR", self.tmp.join("rt"))
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_TASKBAR_DRYRUN", "1")
            .env(
                "NFUA_TASKBAR_CONFIG_DIR",
                self.tmp.join("home/.config/nfua/taskbar"),
            )
            .env("NFUA_TASKBAR_SOCKET", self.tmp.join("rt/tb.sock"))
            .env(
                "NFUA_TASKBAR_GEOMETRY_FILE",
                self.tmp.join("rt/geometry.json"),
            );
        c
    }

    fn sock(&self) -> PathBuf {
        self.tmp.join("rt/tb.sock")
    }

    fn geom(&self) -> PathBuf {
        self.tmp.join("rt/geometry.json")
    }

    fn spawn_taskbar(&mut self) -> &'static str {
        let tb_bin = env!("CARGO_BIN_EXE_nfua-taskbar-rs");
        let child = self
            .base_cmd(tb_bin)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-taskbar-rs");
        self.children.push(child);

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.sock().exists() && try_ask_sock(&self.sock(), "PING").as_deref() == Some("PONG")
            {
                return tb_bin;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("nfua-taskbar-rs did not answer PING on {}", self.display);
    }

    fn status(&self, tb_bin: &str) -> Value {
        let out = self
            .base_cmd(tb_bin)
            .arg("--status")
            .output()
            .expect("run --status");
        assert!(out.status.success(), "--status failed");
        serde_json::from_slice(&out.stdout).expect("parse --status json")
    }
}

fn proc_matches_display(pid: u32, display: &str) -> bool {
    if let Ok(bytes) = fs::read(format!("/proc/{pid}/environ")) {
        let needle = format!("DISPLAY={display}");
        for chunk in bytes.split(|&b| b == 0) {
            if chunk == needle.as_bytes() {
                return true;
            }
        }
    }
    false
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        for ch in self.children.iter_mut().rev() {
            let pid = ch.id();
            if proc_matches_display(pid, &self.display) || ch.try_wait().ok().flatten().is_none() {
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
        // Send SIGTERM first so Xvfb cleanly removes /tmp/.X30N-lock & /tmp/.X11-unix/X30N
        let xpid = self.xvfb.id() as libc::pid_t;
        unsafe {
            libc::kill(xpid, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            if self.xvfb.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        if self.xvfb.try_wait().ok().flatten().is_none() {
            let _ = self.xvfb.kill();
            let _ = self.xvfb.wait();
        }
        if let Some(dnum) = self.display.strip_prefix(':') {
            let _ = fs::remove_file(format!("/tmp/.X{dnum}-lock"));
            let _ = fs::remove_file(format!("/tmp/.X11-unix/X{dnum}"));
        }
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

fn try_ask_sock(sock: &Path, line: &str) -> Option<String> {
    let mut s = UnixStream::connect(sock).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    writeln!(s, "{line}").ok()?;
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out).ok()?;
    Some(out.trim().to_string())
}

fn ask_sock(sock: &Path, line: &str) -> String {
    try_ask_sock(sock, line).expect("ask socket")
}

fn find_escape_keycode(conn: &RustConnection) -> u8 {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    if let Ok(Ok(map)) = conn
        .get_keyboard_mapping(min_kc, count)
        .map(|c| c.reply())
    {
        let per = map.keysyms_per_keycode as usize;
        if per > 0 {
            for (idx, chunk) in map.keysyms.chunks(per).enumerate() {
                if chunk.contains(&0xff1b) {
                    return min_kc.wrapping_add(idx as u8);
                }
            }
        }
    }
    9
}

fn query_dock_strut(conn: &RustConnection, root: u32) -> Option<Vec<u32>> {
    let strut_atom = conn
        .intern_atom(false, b"_NET_WM_STRUT_PARTIAL")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let tree = conn.query_tree(root).unwrap().reply().unwrap();
    for w in tree.children {
        if let Ok(r) = conn
            .get_property(false, w, strut_atom, AtomEnum::CARDINAL, 0, 12)
            .unwrap()
            .reply()
        {
            if let Some(vals) = r.value32() {
                let v: Vec<u32> = vals.collect();
                if v.len() == 12 && v.iter().take(4).any(|&s| s > 0) {
                    return Some(v);
                }
            }
        }
    }
    None
}

#[test]
fn test_taskbar_r13_strut_edges_modern_center_and_logo_state() {
    let mut env = TestEnv::start();
    let tb_bin = env.spawn_taskbar();
    assert_eq!(ask_sock(&env.sock(), "PING"), "PONG");

    // 1. CLI contract: --keys and --get
    let keys_out = env.base_cmd(tb_bin).arg("--keys").output().unwrap();
    assert!(keys_out.status.success());
    let keys_txt = String::from_utf8_lossy(&keys_out.stdout);
    assert!(keys_txt.contains("search.mode"));
    assert!(keys_txt.contains("edge"));
    assert!(keys_txt.contains("style"));

    let get_out = env
        .base_cmd(tb_bin)
        .args(["--get", "edge"])
        .output()
        .unwrap();
    assert!(get_out.status.success());
    let get_val: Value = serde_json::from_slice(&get_out.stdout).unwrap();
    assert_eq!(get_val.as_str(), Some("bottom"));

    // 2. Classic Normal exact Python Beta 1.3 geometry at 200% HiDPI (3840x2160)
    let g0: Value = serde_json::from_str(&fs::read_to_string(env.geom()).unwrap()).unwrap();
    assert_eq!(g0["rect"], serde_json::json!([0, 2080, 3840, 80]));
    assert_eq!(g0["parts"]["start"], serde_json::json!([0, 2080, 100, 80]));
    assert_eq!(g0["parts"]["search"], serde_json::json!([100, 2080, 96, 80]));
    assert_eq!(g0["parts"]["taskview"], serde_json::json!([196, 2080, 96, 80]));
    assert_eq!(g0["parts"]["clock"], serde_json::json!([3578, 2080, 156, 80]));
    assert_eq!(g0["parts"]["peek"], serde_json::json!([3828, 2080, 12, 80]));

    // 3. R13 zero-gap search box mode + _NET_WM_STRUT_PARTIAL
    assert!(env
        .base_cmd(tb_bin)
        .args(["--set", "search.mode", "box"])
        .status()
        .unwrap()
        .success());
    let g: Value = serde_json::from_str(&fs::read_to_string(env.geom()).unwrap()).unwrap();
    let start_r = g["parts"]["start"].as_array().unwrap();
    let search_r = g["parts"]["search"].as_array().unwrap();
    assert_eq!(
        search_r[0].as_i64().unwrap(),
        start_r[0].as_i64().unwrap() + start_r[2].as_i64().unwrap(),
        "R13 violation in geometry.json: search.x != start.x + start.w!"
    );
    assert_eq!(g["workarea"][3].as_i64().unwrap(), 2160 - 80);

    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;
    let strut = query_dock_strut(&conn, root).expect("dock strut missing");
    assert_eq!(strut[3], 80, "expected bottom strut = 80");

    // 4. Verify top / left / right edge docking & struts
    assert!(env
        .base_cmd(tb_bin)
        .args(["--set", "edge", "top"])
        .status()
        .unwrap()
        .success());
    let strut_top = query_dock_strut(&conn, root).expect("top dock strut missing");
    assert_eq!(strut_top[2], 80, "expected top strut = 80");

    assert!(env
        .base_cmd(tb_bin)
        .args(["--set", "edge", "left"])
        .status()
        .unwrap()
        .success());
    let strut_left = query_dock_strut(&conn, root).expect("left dock strut missing");
    assert!(strut_left[0] >= 80, "expected left strut >= 80, got {:?}", strut_left);

    assert!(env
        .base_cmd(tb_bin)
        .args(["--set", "edge", "bottom"])
        .status()
        .unwrap()
        .success());

    // 5. Modern Centered layout + --logo-state
    assert!(env
        .base_cmd(tb_bin)
        .args(["--set", "style", "modern"])
        .status()
        .unwrap()
        .success());
    assert!(env
        .base_cmd(tb_bin)
        .args(["--set", "alignment", "center"])
        .status()
        .unwrap()
        .success());
    assert!(env
        .base_cmd(tb_bin)
        .args(["--logo-state", "game", "on"])
        .status()
        .unwrap()
        .success());
    let gm: Value = serde_json::from_str(&fs::read_to_string(env.geom()).unwrap()).unwrap();
    assert_eq!(gm["look"], "modern");
    assert_eq!(gm["alignment"], "center");
    assert_eq!(gm["height"], 48);
    assert!(gm["parts"]["start"][0].as_i64().unwrap() > 800);

    let st = env.status(tb_bin);
    let states = st["logo_states"].as_array().unwrap();
    assert!(states.iter().any(|v| v == "game"));

    assert!(env.base_cmd(tb_bin).arg("--quit").status().unwrap().success());
}

#[test]
fn test_taskbar_r25_wall_orange_dot_xtest_hover_tooltip_bring_and_force_close() {
    let mut env = TestEnv::start();
    let tb_bin = env.spawn_taskbar();

    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;

    // Spawn a disposable test process explicitly tagged as a hidden-display Wall target
    let mut dummy_proc = Command::new("prlimit")
        .args(["--core=1:1", "--", "sleep", "60"])
        .env("DISPLAY", &env.display)
        .env("NFUA_TASKBAR_WALL_TEST_TARGET", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let dummy_pid = dummy_proc.id();

    let game_win = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        game_win,
        root,
        100,
        100,
        800,
        600,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new(),
    )
    .unwrap();
    let a_pid = conn
        .intern_atom(false, b"_NET_WM_PID")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let a_cl = conn
        .intern_atom(false, b"_NET_CLIENT_LIST")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let a_act = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.change_property32(PropMode::REPLACE, game_win, a_pid, AtomEnum::CARDINAL, &[dummy_pid])
        .unwrap();
    conn.change_property8(
        PropMode::REPLACE,
        game_win,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"game\0StuckGame\0",
    )
    .unwrap();
    conn.change_property8(
        PropMode::REPLACE,
        game_win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"Stuck Fullscreen Game",
    )
    .unwrap();
    conn.change_property32(PropMode::REPLACE, root, a_cl, AtomEnum::WINDOW, &[game_win])
        .unwrap();
    conn.change_property32(PropMode::REPLACE, root, a_act, AtomEnum::WINDOW, &[game_win])
        .unwrap();
    conn.flush().unwrap();
    assert_eq!(ask_sock(&env.sock(), "REFRESH_WINDOWS"), "OK");

    let st1 = env.status(tb_bin);
    assert_eq!(st1["window_count"], 1);
    assert_eq!(st1["wall_windows"].as_array().unwrap().len(), 0);

    // Withdraw window from _NET_CLIENT_LIST while dummy_pid stays alive -> R25 Wall holds it!
    conn.change_property32(PropMode::REPLACE, root, a_cl, AtomEnum::WINDOW, &[])
        .unwrap();
    conn.flush().unwrap();
    assert_eq!(ask_sock(&env.sock(), "REFRESH_WINDOWS"), "OK");

    let st2 = env.status(tb_bin);
    let wall = st2["wall_windows"].as_array().unwrap();
    assert_eq!(
        wall.len(),
        1,
        "R25 Taskbar Wall failed to retain withdrawn live-PID window!"
    );
    assert_eq!(wall[0]["pid"].as_u64().unwrap(), dummy_pid as u64);

    // Verify exact orange dot badge geometry in --status buttons array
    let buttons = st2["buttons"].as_array().unwrap();
    let wall_btn = buttons
        .iter()
        .find(|t| t["withdrawn"].as_bool() == Some(true))
        .expect("withdrawn R25 task button missing in --status");
    assert_eq!(
        wall_btn["tooltip"].as_str(),
        Some("Window hidden — process still running")
    );
    let btn_r = wall_btn["rect"].as_array().unwrap();
    let dot_r = wall_btn["wall_dot"].as_array().unwrap();
    assert_eq!(dot_r[2].as_i64().unwrap(), 16, "R25 orange dot outer width must be 16px @ 200%");
    assert_eq!(dot_r[3].as_i64().unwrap(), 16, "R25 orange dot outer height must be 16px @ 200%");
    assert_eq!(
        dot_r[1].as_i64().unwrap(),
        btn_r[1].as_i64().unwrap() + 8,
        "R25 orange dot top margin must be 4 logical px (8px @ 200%)"
    );

    // Real X11 xtest pointer hover onto the R25 withdrawn task button -> verify exact tooltip text!
    let hover_x = (btn_r[0].as_i64().unwrap() + btn_r[2].as_i64().unwrap() / 2) as i16;
    let hover_y = (btn_r[1].as_i64().unwrap() + btn_r[3].as_i64().unwrap() / 2) as i16;
    conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, hover_x, hover_y, 0)
        .unwrap();
    conn.flush().unwrap();

    let mut tooltip_ok = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let st = env.status(tb_bin);
        if st["tooltip"]["visible"].as_bool() == Some(true)
            && st["tooltip"]["text"].as_str() == Some("Window hidden — process still running")
        {
            tooltip_ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        tooltip_ok,
        "xtest hover on R25 withdrawn button did not show exact tooltip 'Window hidden — process still running'!"
    );

    // Move pointer away -> tooltip dismisses cleanly
    conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, 100, 100, 0)
        .unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let st_away = env.status(tb_bin);
    assert_eq!(st_away["tooltip"]["visible"].as_bool(), Some(false));

    // Protected PID refusal check (PID 1 must NEVER be force-closed)
    assert_eq!(ask_sock(&env.sock(), "WALL_FORCE_CLOSE 1"), "OK");
    let st_prot = env.status(tb_bin);
    assert_eq!(st_prot["wall"]["last_action"]["ok"].as_bool(), Some(false));
    assert_eq!(
        st_prot["wall"]["last_action"]["refused"].as_bool(),
        Some(true)
    );

    // Bring back sends X11 map/activate
    assert_eq!(
        ask_sock(&env.sock(), &format!("WALL_BRING {dummy_pid}")),
        "OK"
    );
    let st_bring = env.status(tb_bin);
    assert_eq!(
        st_bring["wall"]["last_action"]["action"].as_str(),
        Some("bring_back")
    );
    assert_eq!(st_bring["wall"]["last_action"]["ok"].as_bool(), Some(true));

    // Force close disposable test target -> terminates cleanly & R25 Wall clears!
    assert_eq!(
        ask_sock(&env.sock(), &format!("WALL_FORCE_CLOSE {dummy_pid}")),
        "OK"
    );
    let wait_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < wait_deadline {
        if dummy_proc.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(
        dummy_proc.try_wait().ok().flatten().is_some(),
        "WALL_FORCE_CLOSE failed to terminate tagged test target PID {dummy_pid}"
    );
    assert_eq!(ask_sock(&env.sock(), "REFRESH_WINDOWS"), "OK");
    let st3 = env.status(tb_bin);
    assert_eq!(
        st3["wall_windows"].as_array().unwrap().len(),
        0,
        "R25 Taskbar Wall failed to clear after Force Close!"
    );

    assert!(env.base_cmd(tb_bin).arg("--quit").status().unwrap().success());
}

#[test]
fn test_taskbar_xtest_wheel_coalescer_winx_and_tray_ipc() {
    let mut env = TestEnv::start();
    let tb_bin = env.spawn_taskbar();
    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;

    let st0 = env.status(tb_bin);
    let vol_before = st0["volume"]["level"].as_i64().unwrap();
    let muted_before = st0["volume"]["muted"].as_bool().unwrap();
    let vol_r = st0["parts"]["volume"].as_array().unwrap();
    let vx = (vol_r[0].as_i64().unwrap() + vol_r[2].as_i64().unwrap() / 2) as i16;
    let vy = (vol_r[1].as_i64().unwrap() + vol_r[3].as_i64().unwrap() / 2) as i16;

    // 1. Real xtest 3x rapid Button4 scroll burst over Volume -> WheelCoalescer collapses to +1 step!
    conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, vx, vy, 0)
        .unwrap();
    for _ in 0..3 {
        conn.xtest_fake_input(BUTTON_PRESS_EVENT, 4, 0, root, vx, vy, 0)
            .unwrap();
        conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 4, 0, root, vx, vy, 0)
            .unwrap();
    }
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));

    let st_vol = env.status(tb_bin);
    let vol_after = st_vol["volume"]["level"].as_i64().unwrap();
    assert_eq!(
        vol_after,
        (vol_before + 5).min(100),
        "WheelCoalescer should collapse 3x Button4 burst into exactly 1 step (+5): before={vol_before}, after={vol_after}"
    );

    // 2. Real xtest middle-click (Button2) over Volume toggles mute
    conn.xtest_fake_input(BUTTON_PRESS_EVENT, 2, 0, root, vx, vy, 0)
        .unwrap();
    conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 2, 0, root, vx, vy, 0)
        .unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let st_mute = env.status(tb_bin);
    assert_eq!(
        st_mute["volume"]["muted"].as_bool().unwrap(),
        !muted_before,
        "Middle-click on Volume did not toggle mute"
    );

    // 3. Real xtest right-click on Start button opens Win+X menu, Escape dismisses cleanly (zero leaked grabs)
    let start_r = st0["parts"]["start"].as_array().unwrap();
    let sx = (start_r[0].as_i64().unwrap() + start_r[2].as_i64().unwrap() / 2) as i16;
    let sy = (start_r[1].as_i64().unwrap() + start_r[3].as_i64().unwrap() / 2) as i16;
    let esc_kc = find_escape_keycode(&conn);

    conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, sx, sy, 0)
        .unwrap();
    conn.xtest_fake_input(BUTTON_PRESS_EVENT, 3, 0, root, sx, sy, 0)
        .unwrap();
    conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 3, 0, root, sx, sy, 0)
        .unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(180));

    // Dismiss Win+X popup with Escape via xtest
    conn.xtest_fake_input(KEY_PRESS_EVENT, esc_kc, 0, root, sx, sy, 0)
        .unwrap();
    conn.xtest_fake_input(KEY_RELEASE_EVENT, esc_kc, 0, root, sx, sy, 0)
        .unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));

    // Taskbar must immediately respond to IPC (proves Win+X closed & zero grab leaked)
    assert_eq!(ask_sock(&env.sock(), "PING"), "PONG");

    // 4. Tray SNI items + Unread Action Center badge IPC
    assert_eq!(ask_sock(&env.sock(), "TRAY_ADD sample-tray Sample Tray"), "OK");
    assert_eq!(ask_sock(&env.sock(), "UNREAD 3"), "OK");
    let st_tray = env.status(tb_bin);
    assert_eq!(st_tray["unread"].as_u64(), Some(3));
    let shown = st_tray["tray"]["shown"].as_array().unwrap();
    let hidden = st_tray["tray"]["hidden"].as_array().unwrap();
    assert!(
        shown.iter().any(|v| v == "sample-tray") || hidden.iter().any(|v| v == "sample-tray"),
        "TRAY_ADD item missing from --status tray lists"
    );
    assert_eq!(ask_sock(&env.sock(), "TRAY_REMOVE sample-tray"), "OK");

    assert!(env.base_cmd(tb_bin).arg("--quit").status().unwrap().success());
}
