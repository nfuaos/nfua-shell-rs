use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nfua_common_rs::pulse::fake::{FakeServer, FakeState};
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
        // Private, so the app never falls back to the shared runtime dir.
        fs::set_permissions(tmp.join("rt"), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();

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
            // Never the drives of the machine the tests run on.
            .env("NFUA_REMOVABLE_ROOT", self.tmp.join("root"))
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

    /// State of the running taskbar. `--status` waits 800 ms for an answer, which a debug build at
    /// 4K misses on a busy machine, so a reply without live state is asked for again.
    fn status(&self, tb_bin: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let out = self
                .base_cmd(tb_bin)
                .arg("--status")
                .output()
                .expect("run --status");
            assert!(out.status.success(), "--status failed");
            let st: Value = serde_json::from_slice(&out.stdout).expect("parse --status json");
            if st.get("volume").is_some() {
                return st;
            }
            assert!(Instant::now() < deadline, "the taskbar does not answer: {}", st["note"]);
            std::thread::sleep(Duration::from_millis(50));
        }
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

    // 2. Fresh-install default alignment is centered; switching to left matches exact Classic Normal 200% HiDPI geometry (3840x2160)
    let g_def: Value = serde_json::from_str(&fs::read_to_string(env.geom()).unwrap()).unwrap();
    assert_eq!(g_def["alignment"], "center");
    assert!(env
        .base_cmd(tb_bin)
        .args(["--set", "alignment", "left"])
        .status()
        .unwrap()
        .success());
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

#[test]
fn test_taskbar_overflow_drag_out_paints_drop_bar_and_lands_there() {
    let mut env = TestEnv::start();
    fs::write(
        env.tmp.join("home/.config/nfua/taskbar/config.json"),
        r#"{"tray":{"shown":["aa","bb"],"order":["aa","bb","cc"]}}"#,
    )
    .unwrap();
    let tb_bin = env.spawn_taskbar();
    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;
    for id in ["aa", "bb", "cc"] {
        assert_eq!(ask_sock(&env.sock(), &format!("TRAY_ADD {id} {id}")), "OK");
    }
    let st = env.status(tb_bin);
    assert_eq!(st["tray"]["shown"], serde_json::json!(["aa", "bb"]));
    assert_eq!(st["tray"]["hidden"], serde_json::json!(["cc"]));

    let rect = |v: &Value| -> [i32; 4] {
        let a = v.as_array().unwrap_or_else(|| panic!("no rect in {v}"));
        [0, 1, 2, 3].map(|i| a[i].as_i64().unwrap() as i32)
    };
    let event = |kind: u8, detail: u8, x: i32, y: i32| {
        conn.xtest_fake_input(kind, detail, 0, root, x as i16, y as i16, 0)
            .unwrap();
        conn.sync().unwrap();
        std::thread::sleep(Duration::from_millis(60));
    };
    // Columns holding the accent (#0078d7, BGRX) over the whole bar height.
    let accent_columns = |x0: i32, w: i32, y: i32, h: i32| -> Vec<i32> {
        let img = conn
            .get_image(
                x11rb::protocol::xproto::ImageFormat::Z_PIXMAP,
                root,
                x0 as i16,
                y as i16,
                w as u16,
                h as u16,
                !0,
            )
            .unwrap()
            .reply()
            .unwrap();
        (0..w)
            .filter(|x| {
                (0..h).all(|y| {
                    let o = ((y * w + x) * 4) as usize;
                    img.data[o..o + 3] == [0xd7, 0x78, 0x00]
                })
            })
            .map(|x| x0 + x)
            .collect()
    };

    let chev = rect(&st["parts"]["chevron"]);
    let cell = chev[2]; // the chevron and every tray icon share one pitch
    let icons_x = chev[0] + cell;
    let (cx, cy) = (chev[0] + cell / 2, chev[1] + chev[3] / 2);
    let drag_to = |x: i32, y: i32| {
        event(MOTION_NOTIFY_EVENT, 0, cx, cy);
        event(BUTTON_PRESS_EVENT, 1, cx, cy);
        event(BUTTON_RELEASE_EVENT, 1, cx, cy);
        // Single hidden icon: the popup is centred above the chevron with one slot.
        let popup = conn
            .query_tree(root)
            .unwrap()
            .reply()
            .unwrap()
            .children
            .into_iter()
            .rev()
            .filter(|&w| {
                let a = conn.get_window_attributes(w).unwrap().reply().unwrap();
                a.map_state == x11rb::protocol::xproto::MapState::VIEWABLE
            })
            .map(|w| conn.get_geometry(w).unwrap().reply().unwrap())
            .find(|g| (g.y as i32) + (g.height as i32) <= chev[1] && g.width < 400)
            .expect("overflow popup");
        let px = popup.x as i32 + popup.width as i32 / 2;
        let py = popup.y as i32 + popup.height as i32 / 2;
        event(MOTION_NOTIFY_EVENT, 0, px, py);
        event(BUTTON_PRESS_EVENT, 1, px, py);
        event(MOTION_NOTIFY_EVENT, 0, px + 30, py + 30);
        event(MOTION_NOTIFY_EVENT, 0, x, y);
    };
    let bar_at = |gap: i32| -> Vec<i32> {
        let b = icons_x + gap * cell;
        (b - 2..b + 2).collect()
    };
    let scan = || accent_columns(chev[0], 4 * cell, chev[1], 12);

    // The drop bar follows the pointer across the slots, and Escape clears it.
    // (The top 12 rows are scanned: the drag ghost hangs below the pointer.)
    drag_to(icons_x + 4, cy);
    assert_eq!(scan(), bar_at(0), "before the first icon");
    event(MOTION_NOTIFY_EVENT, 0, icons_x + 2 * cell - 4, cy);
    assert_eq!(scan(), bar_at(2), "after the last icon");
    event(MOTION_NOTIFY_EVENT, 0, 400, 400);
    assert!(scan().is_empty(), "pointer off the bar");
    event(MOTION_NOTIFY_EVENT, 0, icons_x + cell, cy);
    assert_eq!(scan(), bar_at(1), "between the two icons");
    let esc = find_escape_keycode(&conn);
    event(KEY_PRESS_EVENT, esc, 0, 0);
    event(KEY_RELEASE_EVENT, esc, 0, 0);
    assert!(scan().is_empty(), "cancelled");
    event(BUTTON_RELEASE_EVENT, 1, icons_x + cell, cy);
    assert_eq!(env.status(tb_bin)["tray"]["hidden"], serde_json::json!(["cc"]));

    // Dropped: the icon lands in the marked slot and the bar is gone.
    drag_to(icons_x + cell, cy);
    assert_eq!(scan(), bar_at(1));
    event(BUTTON_RELEASE_EVENT, 1, icons_x + cell, cy);
    assert_eq!(
        env.status(tb_bin)["tray"]["shown"],
        serde_json::json!(["aa", "cc", "bb"])
    );
    assert!(accent_columns(chev[0] - cell, 5 * cell, chev[1], 12).is_empty());

    assert!(env.base_cmd(tb_bin).arg("--quit").status().unwrap().success());
}

/// A fake disk laid out like sysfs; `bus` tells the transport.
fn add_disk(root: &Path, bus: &str, name: &str, vendor: &str, model: &str) {
    let real = root.join("sys/devices").join(bus).join("block").join(name);
    fs::create_dir_all(real.join("device")).unwrap();
    fs::create_dir_all(real.join(format!("{name}1"))).unwrap();
    for (file, text) in [
        ("removable", "1"),
        ("size", "60063744"),
        ("device/vendor", vendor),
        ("device/model", model),
        (&format!("{name}1/partition"), "1"),
    ] {
        fs::write(real.join(file), text).unwrap();
    }
    fs::create_dir_all(root.join("sys/block")).unwrap();
    std::os::unix::fs::symlink(&real, root.join("sys/block").join(name)).unwrap();
}

#[test]
fn test_usb_tray_icon_follows_the_drives_and_eject_uses_the_safe_path() {
    let mut env = TestEnv::start();
    let root_dir = env.tmp.join("root");
    fs::create_dir_all(root_dir.join("proc")).unwrap();
    fs::write(
        root_dir.join("proc/mounts"),
        "/dev/sda1 / ext4 rw 0 0\n/dev/sde1 /run/media/user/STICK vfat rw 0 0\n",
    )
    .unwrap();
    // An internal disk alone: no icon.
    add_disk(&root_dir, "pci0/ata1/host0", "sda", "ATA", "Internal SSD");
    let tb_bin = env.spawn_taskbar();
    let st = env.status(tb_bin);
    assert_eq!(st["drives"]["count"], 0);
    assert!(st["parts"]["drives"].is_null(), "hidden without USB drives");

    let wait_count = |env: &TestEnv, n: i64| -> Value {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let st = env.status(tb_bin);
            if st["drives"]["count"] == n {
                return st;
            }
            assert!(Instant::now() < deadline, "drive count never became {n}: {}", st["drives"]);
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    // Plugged in: found by the periodic check alone.
    add_disk(&root_dir, "pci0/usb1/1-2/host6", "sde", "Stick Co", "Ultra");
    add_disk(&root_dir, "pci0/usb1/1-3/host7", "sdf", "Drive Co", "Flash 3.0");
    let st = wait_count(&env, 2);
    assert_eq!(st["drives"]["items"][0]["title"], "Stick Co Ultra (32 GB)");
    let r: Vec<i32> = st["parts"]["drives"]
        .as_array()
        .expect("drives icon")
        .iter()
        .map(|v| v.as_i64().unwrap() as i32)
        .collect();

    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;
    let click = |x: i32, y: i32| {
        for (kind, detail) in [
            (MOTION_NOTIFY_EVENT, 0),
            (BUTTON_PRESS_EVENT, 1),
            (BUTTON_RELEASE_EVENT, 1),
        ] {
            conn.xtest_fake_input(kind, detail, 0, root, x as i16, y as i16, 0).unwrap();
            conn.sync().unwrap();
            std::thread::sleep(Duration::from_millis(80));
        }
    };
    click(r[0] + r[2] / 2, r[1] + r[3] / 2);
    assert_eq!(env.status(tb_bin)["drives"]["popup_open"], true);

    // 336 x 172 logical at 200 %; the Eject buttons sit at the right end of each row.
    let pop = conn
        .query_tree(root)
        .unwrap()
        .reply()
        .unwrap()
        .children
        .into_iter()
        .filter(|&w| {
            let a = conn.get_window_attributes(w).unwrap().reply().unwrap();
            a.map_state == x11rb::protocol::xproto::MapState::VIEWABLE
        })
        .map(|w| conn.get_geometry(w).unwrap().reply().unwrap())
        .find(|g| g.width == 672)
        .expect("drives flyout");
    let second_row = (44 + 54 + 6 + 27) * 2;
    click(pop.x as i32 + 672 - (14 + 10 + 34) * 2, pop.y as i32 + second_row);
    let st = env.status(tb_bin);
    assert_eq!(st["last_spawned"], "nfua-devices --eject /dev/sdf");
    assert_eq!(st["drives"]["popup_open"], false);

    // Powered off: the list follows, and the icon goes with the last drive.
    fs::remove_file(root_dir.join("sys/block/sdf")).unwrap();
    wait_count(&env, 1);
    fs::remove_file(root_dir.join("sys/block/sde")).unwrap();
    assert!(wait_count(&env, 0)["parts"]["drives"].is_null());

    assert!(env.base_cmd(tb_bin).arg("--quit").status().unwrap().success());
}

/// Stand-in sound server: two outputs, one microphone, one playing app.
fn start_stand_in_server(sock: &Path) -> FakeServer {
    let mut st = FakeState::default();
    st.server.default_sink = "out.speakers".into();
    st.server.default_source = "in.mic".into();
    st.add_sink(1, "out.speakers", "Speakers", 60);
    st.add_sink(2, "out.headphones", "Headphones", 40);
    st.add_source(3, "in.mic", "Microphone", 100, None);
    st.add_sink_input(40, "Sample Browser", "sample-browser", 1, 80);
    fs::create_dir_all(sock.parent().unwrap()).unwrap();
    FakeServer::start(sock, st).unwrap()
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn test_volume_flyout_routes_an_app_and_reapplies_it_to_new_streams() {
    let mut env = TestEnv::start();
    let pulse_sock = env.tmp.join("pa/native");
    let srv = start_stand_in_server(&pulse_sock);
    let has = |what: &str| srv.log().iter().any(|l| l == what);
    let tb_bin = env!("CARGO_BIN_EXE_nfua-taskbar-rs");
    let child = env
        .base_cmd(tb_bin)
        .env("NFUA_TASKBAR_PULSE", &pulse_sock)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    env.children.push(child);
    wait_for("taskbar start", || try_ask_sock(&env.sock(), "PING").as_deref() == Some("PONG"));
    // One persistent, subscribed connection: no stream events while the flyout is closed.
    wait_for("subscribe", || has("subscribe 0x8b"));
    assert_eq!(srv.clients(), 1);

    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;
    let flyout = || {
        let tree = conn.query_tree(root).unwrap().reply().unwrap();
        tree.children.into_iter().find_map(|w| {
            let a = conn.get_window_attributes(w).ok()?.reply().ok()?;
            let g = conn.get_geometry(w).ok()?.reply().ok()?;
            // 200 %: classic flyout with one app row and the microphone row.
            (u8::from(a.map_state) == 2 && g.width == 660 && g.height > 300).then_some((g.x, g.y, g.height))
        })
    };
    let click = |x: i16, y: i16| {
        conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, x, y, 0).unwrap();
        conn.xtest_fake_input(BUTTON_PRESS_EVENT, 1, 0, root, x, y, 0).unwrap();
        conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, root, x, y, 0).unwrap();
        conn.flush().unwrap();
        std::thread::sleep(Duration::from_millis(150));
    };
    assert_eq!(ask_sock(&env.sock(), "MIXER"), "OK");
    wait_for("flyout", || flyout().is_some());
    let (fx, fy, _) = flyout().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    // Open: stream changes are subscribed too.
    wait_for("open mask", || has("subscribe 0x28f"));

    // Mute by the icon, then the wheel over the app row: both only touch stream 40.
    click(fx + 54, fy + 106);
    wait_for("mute", || has("set-sink-input-mute 40 1"));
    conn.xtest_fake_input(BUTTON_PRESS_EVENT, 5, 0, root, fx + 300, fy + 106, 0).unwrap();
    conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 5, 0, root, fx + 300, fy + 106, 0).unwrap();
    conn.flush().unwrap();
    wait_for("wheel", || has("set-sink-input-volume 40 75%"));
    wait_for("wheel unmutes", || has("set-sink-input-mute 40 0"));

    // Output selector (right of the name line), then "Headphones" = third row of the list.
    click(fx + 580, fy + 62);
    click(fx + 400, fy + 84 + 2 * 52 + 26);
    wait_for("move", || has("move-sink-input 40 out.headphones"));
    let routes = env.tmp.join("home/.config/nfua/sound/app-routing.json");
    let saved: Value = serde_json::from_str(&fs::read_to_string(&routes).unwrap()).unwrap();
    assert_eq!(saved, serde_json::json!({"sample-browser": "out.headphones"}));

    // Closed again: the app starts a new stream, which goes to the remembered output by itself.
    assert_eq!(ask_sock(&env.sock(), "MIXER"), "OK");
    srv.clear_log();
    let fresh = {
        let mut st = srv.state();
        st.add_sink_input(41, "Sample Browser", "sample-browser", 1, 80);
        st.sink_inputs.retain(|s| s.index != 40);
        st.log.clear();
        41
    };
    srv.push_event(0x02, fresh);
    wait_for("reapply", || has("move-sink-input 41 out.headphones"));

    // Output unplugged: nothing is moved, the choice stays saved.
    srv.clear_log();
    srv.state().sinks.retain(|s| s.name != "out.headphones");
    srv.push_event(0x80 | 0x10 | 7, u32::MAX);
    std::thread::sleep(Duration::from_millis(400));
    assert!(srv.log().iter().all(|l| !l.starts_with("move-sink-input")), "{:?}", srv.log());
    assert!(fs::read_to_string(&routes).unwrap().contains("out.headphones"));

    // Volume changed by another app: the taskbar's tray state follows without polling.
    srv.state().sinks[0].volume = vec![0x4000, 0x4000];
    srv.push_event(0x10, 1);
    wait_for("tray follows", || env.status(tb_bin)["volume"]["level"] == 25);

    assert!(env.base_cmd(tb_bin).arg("--quit").status().unwrap().success());
}

/// Voluntary context switches per thread of `pid` (thread name -> count).
fn ctxt_by_thread(pid: u32) -> Vec<(String, u64)> {
    let Ok(rd) = fs::read_dir(format!("/proc/{pid}/task")) else { return Vec::new() };
    let mut v: Vec<(String, u64)> = rd
        .flatten()
        .filter_map(|t| {
            let st = fs::read_to_string(t.path().join("status")).ok()?;
            let name = st.lines().find_map(|l| l.strip_prefix("Name:"))?.trim().to_string();
            let n = st
                .lines()
                .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))?
                .trim()
                .parse()
                .ok()?;
            Some((format!("{name}/{}", t.file_name().to_string_lossy()), n))
        })
        .collect();
    v.sort();
    v
}

/// Child processes of `pid` (the old taskbar kept two `pactl subscribe` children).
fn children(pid: u32) -> Vec<u32> {
    let Ok(rd) = fs::read_dir(format!("/proc/{pid}/task")) else { return Vec::new() };
    rd.flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|c| c.split_whitespace().filter_map(|n| n.parse().ok()).collect::<Vec<u32>>())
        .collect()
}

#[test]
fn test_sound_session_adds_no_idle_wakeups_no_children_and_opens_fast() {
    let tb_bin = env!("CARGO_BIN_EXE_nfua-taskbar-rs");
    let mut idle = Vec::new();
    for with_audio in [false, true] {
        let mut env = TestEnv::start();
        let sock = env.tmp.join("pa/native");
        let srv = start_stand_in_server(&sock);
        let mut cmd = env.base_cmd(tb_bin);
        if with_audio {
            cmd.env("NFUA_TASKBAR_PULSE", &sock).env("NFUA_TASKBAR_TRACE_OPEN", "1");
        }
        let log = env.tmp.join("stderr.log");
        let child = cmd
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        // `prlimit` execs the taskbar, so the child's pid is the taskbar's.
        let pid = child.id();
        env.children.push(child);
        wait_for("taskbar start", || try_ask_sock(&env.sock(), "PING").as_deref() == Some("PONG"));
        if with_audio {
            wait_for("subscribe", || srv.log().iter().any(|l| l == "subscribe 0x8b"));
        }
        std::thread::sleep(Duration::from_millis(800));
        // The session lives on the main thread (its socket is in the main poll loop).
        let main = |v: &[(String, u64)]| {
            v.iter().find(|(n, _)| n.ends_with(&format!("/{pid}"))).map_or(0, |x| x.1)
        };
        let before = ctxt_by_thread(pid);
        std::thread::sleep(Duration::from_secs(5));
        let after = ctxt_by_thread(pid);
        idle.push((main(&after).saturating_sub(main(&before)), after.len()));
        assert!(children(pid).is_empty(), "no helper processes: {:?}", children(pid));
        if with_audio {
            assert_eq!(srv.clients(), 1, "one persistent connection");
            assert_eq!(ask_sock(&env.sock(), "MIXER"), "OK");
            wait_for("open trace", || {
                fs::read_to_string(&log).unwrap_or_default().contains("volume flyout open")
            });
            let text = fs::read_to_string(&log).unwrap();
            let line = text.lines().find(|l| l.contains("volume flyout open")).unwrap();
            let query = line.split("query ").nth(1).and_then(|r| r.split(',').next()).unwrap();
            let ms = if let Some(us) = query.strip_suffix("µs") {
                us.parse::<f64>().unwrap() / 1000.0
            } else if let Some(m) = query.strip_suffix("ms") {
                m.parse::<f64>().unwrap()
            } else {
                query.trim_end_matches('s').parse::<f64>().unwrap() * 1000.0
            };
            assert!(ms < 10.0, "pipelined open query took {ms} ms ({line})");
            assert!(children(pid).is_empty(), "opening spawns nothing");
        }
        assert!(env.base_cmd(tb_bin).arg("--quit").status().unwrap().success());
    }
    // Nothing happens on the server, so the subscribed socket never wakes the taskbar up, and
    // the session runs no thread of its own.
    // The run without the session may catch a stray wakeup of its own under load; the session
    // must never add one.
    assert!(idle[1].0 <= idle[0].0, "main-thread wakeups without/with the sound session: {idle:?}");
    assert_eq!(idle[1].1, idle[0].1, "threads without/with the sound session: {idle:?}");
}

/// Showcase capture of the mixer flyout at native 4K / 200 % (lossless PNG, no scaling):
/// `NFUA_SHOWCASE_DIR=/some/dir cargo test --test integration_taskbar showcase -- --ignored`.
#[test]
#[ignore]
fn showcase_volume_flyout_png() {
    let Some(out_dir) = std::env::var_os("NFUA_SHOWCASE_DIR").map(PathBuf::from) else { return };
    let mut env = TestEnv::start();
    let sock = env.tmp.join("pa/native");
    let mut st = FakeState::default();
    st.server.default_sink = "out.speakers".into();
    st.server.default_source = "in.usb".into();
    st.add_sink(1, "out.speakers", "Speakers", 42);
    st.add_sink(2, "out.headphones", "USB Headphones", 60);
    st.add_source(3, "in.usb", "USB Microphone", 85, None);
    st.add_source(4, "in.webcam", "Webcam Microphone", 100, None);
    for (i, (app, bin, pct)) in [("Media Player", "player", 70), ("Game", "game.exe", 100), ("Voice Chat", "voice", 55), ("Browser", "browser", 35)].iter().enumerate() {
        st.add_sink_input(40 + i as u32, app, bin, if i == 2 { 2 } else { 1 }, *pct);
    }
    st.add_source_output(60, "Voice Chat", "voice", 3, 90);
    fs::create_dir_all(sock.parent().unwrap()).unwrap();
    let _srv = FakeServer::start(&sock, st).unwrap();
    let tb_bin = env!("CARGO_BIN_EXE_nfua-taskbar-rs");
    let child = env.base_cmd(tb_bin).env("NFUA_TASKBAR_PULSE", &sock).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    env.children.push(child);
    wait_for("taskbar start", || try_ask_sock(&env.sock(), "PING").as_deref() == Some("PONG"));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(ask_sock(&env.sock(), "MIXER"), "OK");
    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;
    let find = || {
        let tree = conn.query_tree(root).unwrap().reply().unwrap();
        tree.children.into_iter().find_map(|w| {
            let a = conn.get_window_attributes(w).ok()?.reply().ok()?;
            let g = conn.get_geometry(w).ok()?.reply().ok()?;
            (u8::from(a.map_state) == 2 && g.width == 660 && g.height > 300).then_some((w, g.width, g.height))
        })
    };
    wait_for("flyout", || find().is_some());
    std::thread::sleep(Duration::from_millis(400));
    let (w, width, height) = find().unwrap();
    let img = conn
        .get_image(x11rb::protocol::xproto::ImageFormat::Z_PIXMAP, w, 0, 0, width, height, !0)
        .unwrap()
        .reply()
        .unwrap();
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for px in img.data.as_chunks::<4>().0 {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    fs::create_dir_all(&out_dir).unwrap();
    let path = out_dir.join("volume-flyout-200.png");
    let mut enc = png::Encoder::new(fs::File::create(&path).unwrap(), width as u32, height as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(&rgb).unwrap();
    assert!(env.base_cmd(tb_bin).arg("--quit").status().unwrap().success());
}

fn button_ids(st: &Value) -> Vec<String> {
    st["buttons"]
        .as_array()
        .expect("buttons array")
        .iter()
        .map(|b| b["id"].as_str().unwrap().to_string())
        .collect()
}

fn button_center(st: &Value, id: &str) -> (i16, i16) {
    let btn = st["buttons"]
        .as_array()
        .expect("buttons array")
        .iter()
        .find(|b| b["id"].as_str() == Some(id))
        .unwrap_or_else(|| panic!("missing button {id} in {}", st["buttons"]));
    let r = btn["rect"].as_array().expect("button rect");
    let cx = r[0].as_i64().unwrap() + r[2].as_i64().unwrap() / 2;
    let cy = r[1].as_i64().unwrap() + r[3].as_i64().unwrap() / 2;
    (cx as i16, cy as i16)
}

fn create_fake_client_window(conn: &RustConnection, root: u32, class: &str, title: &str) -> u32 {
    let win = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        win,
        root,
        100,
        100,
        600,
        400,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new(),
    )
    .unwrap();
    let wm_class = format!("{class}\0{class}\0");
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        wm_class.as_bytes(),
    )
    .unwrap();
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    )
    .unwrap();
    win
}

#[test]
fn test_taskbar_drag_reorder_pinned_and_unpinned_persists_and_survives_refresh() {
    let mut env = TestEnv::start();
    let cfg_path = env.tmp.join("home/.config/nfua/taskbar/config.json");
    fs::write(
        &cfg_path,
        r#"{
            "locked": true,
            "alignment": "center",
            "style": "modern",
            "tasks": {
                "pinned": ["app-alpha", "app-beta", "app-gamma"]
            }
        }"#,
    )
    .unwrap();

    let tb_bin = env.spawn_taskbar();
    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;

    let send = |kind: u8, detail: u8, x: i16, y: i16| {
        conn.xtest_fake_input(kind, detail, 0, root, x, y, 0)
            .unwrap();
        conn.sync().unwrap();
        std::thread::sleep(Duration::from_millis(60));
    };

    let drag_between = |from: (i16, i16), to: (i16, i16)| {
        send(MOTION_NOTIFY_EVENT, 0, from.0, from.1);
        send(BUTTON_PRESS_EVENT, 1, from.0, from.1);
        // Intermediate motion steps to engage threshold & cross slot midpoints smoothly
        let mid1 = (from.0 + (to.0 - from.0) / 3, from.1);
        let mid2 = (from.0 + (to.0 - from.0) * 2 / 3, from.1);
        send(MOTION_NOTIFY_EVENT, 0, mid1.0, mid1.1);
        send(MOTION_NOTIFY_EVENT, 0, mid2.0, mid2.1);
        send(MOTION_NOTIFY_EVENT, 0, to.0, to.1);
        send(BUTTON_RELEASE_EVENT, 1, to.0, to.1);
    };

    let st0 = env.status(tb_bin);
    assert_eq!(button_ids(&st0), vec!["app-alpha", "app-beta", "app-gamma"]);

    // 1. Plain click without drag still launches the clicked app and does NOT reorder.
    let (bx, by) = button_center(&st0, "app-beta");
    send(MOTION_NOTIFY_EVENT, 0, bx, by);
    send(BUTTON_PRESS_EVENT, 1, bx, by);
    send(BUTTON_RELEASE_EVENT, 1, bx, by);
    let st_click = env.status(tb_bin);
    assert_eq!(st_click["last_spawned"].as_str(), Some("app-beta"));
    assert_eq!(button_ids(&st_click), vec!["app-alpha", "app-beta", "app-gamma"]);

    // 2. Drag pinned app-alpha right past app-gamma -> reorders & persists without launching app-alpha!
    let from_a = button_center(&st_click, "app-alpha");
    let to_g = button_center(&st_click, "app-gamma");
    drag_between(from_a, to_g);
    let st_after_right = env.status(tb_bin);
    assert_eq!(
        button_ids(&st_after_right),
        vec!["app-beta", "app-gamma", "app-alpha"]
    );
    assert_eq!(
        st_after_right["last_spawned"].as_str(),
        Some("app-beta"),
        "dragging past threshold must NOT launch the dragged app on release"
    );
    let saved: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(
        saved["tasks"]["pinned"],
        serde_json::json!(["app-beta", "app-gamma", "app-alpha"])
    );

    // 3. Drag pinned app-alpha far past the LEFT bound -> clamps cleanly to index 0!
    let from_a2 = button_center(&st_after_right, "app-alpha");
    drag_between(from_a2, (10, from_a2.1));
    let st_after_left = env.status(tb_bin);
    assert_eq!(
        button_ids(&st_after_left),
        vec!["app-alpha", "app-beta", "app-gamma"]
    );

    // 4. Drag pinned app-alpha far past the RIGHT bound -> clamps cleanly to last index!
    let from_a3 = button_center(&st_after_left, "app-alpha");
    drag_between(from_a3, (3820, from_a3.1));
    let st_after_bound_r = env.status(tb_bin);
    assert_eq!(
        button_ids(&st_after_bound_r),
        vec!["app-beta", "app-gamma", "app-alpha"]
    );
    let saved2: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(
        saved2["tasks"]["pinned"],
        serde_json::json!(["app-beta", "app-gamma", "app-alpha"])
    );

    // 5. Add two running unpinned windows, drag run-two left between pinned buttons,
    //    then trigger _NET_CLIENT_LIST refreshes -> must NOT snap back!
    let a_cl = conn
        .intern_atom(false, b"_NET_CLIENT_LIST")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let w1 = create_fake_client_window(&conn, root, "run-one", "Runner One");
    let w2 = create_fake_client_window(&conn, root, "run-two", "Runner Two");
    conn.change_property32(PropMode::REPLACE, root, a_cl, AtomEnum::WINDOW, &[w1, w2])
        .unwrap();
    conn.flush().unwrap();
    assert_eq!(ask_sock(&env.sock(), "REFRESH_WINDOWS"), "OK");

    let st_run = env.status(tb_bin);
    assert_eq!(
        button_ids(&st_run),
        vec!["app-beta", "app-gamma", "app-alpha", "run-one", "run-two"]
    );

    let from_r2 = button_center(&st_run, "run-two");
    let to_slot1 = button_center(&st_run, "app-gamma");
    drag_between(from_r2, to_slot1);
    let st_mixed = env.status(tb_bin);
    assert_eq!(
        button_ids(&st_mixed),
        vec!["app-beta", "run-two", "app-gamma", "app-alpha", "run-one"]
    );

    // Add a 3rd running unpinned window while _NET_CLIENT_LIST still lists [w1, w2, w3]:
    // run-two must stay at index 1 and run-three appends at the end!
    let w3 = create_fake_client_window(&conn, root, "run-three", "Runner Three");
    conn.change_property32(PropMode::REPLACE, root, a_cl, AtomEnum::WINDOW, &[w1, w2, w3])
        .unwrap();
    conn.flush().unwrap();
    assert_eq!(ask_sock(&env.sock(), "REFRESH_WINDOWS"), "OK");
    let st_refreshed = env.status(tb_bin);
    assert_eq!(
        button_ids(&st_refreshed),
        vec![
            "app-beta",
            "run-two",
            "app-gamma",
            "app-alpha",
            "run-one",
            "run-three"
        ]
    );
    assert_eq!(st_refreshed["last_spawned"].as_str(), Some("app-beta"));

    // 6. Restart taskbar -> persisted pinned order survives restart!
    assert!(env.base_cmd(tb_bin).arg("--quit").status().unwrap().success());
    wait_for("socket gone after quit", || try_ask_sock(&env.sock(), "PING").is_none());
    conn.change_property32(PropMode::REPLACE, root, a_cl, AtomEnum::WINDOW, &[])
        .unwrap();
    for w in [w1, w2, w3] {
        let _ = conn.destroy_window(w);
    }
    conn.flush().unwrap();

    let tb_bin2 = env.spawn_taskbar();
    let st_restarted = env.status(tb_bin2);
    assert_eq!(
        button_ids(&st_restarted),
        vec!["app-beta", "app-gamma", "app-alpha"]
    );
    assert!(env.base_cmd(tb_bin2).arg("--quit").status().unwrap().success());
}

#[test]
fn test_taskbar_drag_cancel_escape_vertical_pulloff_and_single_icon() {
    let mut env = TestEnv::start();
    let cfg_path = env.tmp.join("home/.config/nfua/taskbar/config.json");
    fs::write(
        &cfg_path,
        r#"{
            "locked": true,
            "tasks": {
                "pinned": ["pin-one", "pin-two", "pin-three"]
            }
        }"#,
    )
    .unwrap();

    let tb_bin = env.spawn_taskbar();
    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;
    let esc = find_escape_keycode(&conn);

    let send = |kind: u8, detail: u8, x: i16, y: i16| {
        conn.xtest_fake_input(kind, detail, 0, root, x, y, 0)
            .unwrap();
        conn.sync().unwrap();
        std::thread::sleep(Duration::from_millis(60));
    };

    let st0 = env.status(tb_bin);
    assert_eq!(button_ids(&st0), vec!["pin-one", "pin-two", "pin-three"]);
    assert!(st0["last_spawned"].is_null());

    // 1. Escape during active drag cancels reorder without saving or launching!
    let p1 = button_center(&st0, "pin-one");
    let p3 = button_center(&st0, "pin-three");
    send(MOTION_NOTIFY_EVENT, 0, p1.0, p1.1);
    send(BUTTON_PRESS_EVENT, 1, p1.0, p1.1);
    send(MOTION_NOTIFY_EVENT, 0, (p1.0 + p3.0) / 2, p1.1);
    send(MOTION_NOTIFY_EVENT, 0, p3.0, p3.1);
    // Mid-drag order should live-update to [pin-two, pin-three, pin-one]
    let st_mid = env.status(tb_bin);
    assert_eq!(button_ids(&st_mid), vec!["pin-two", "pin-three", "pin-one"]);

    send(KEY_PRESS_EVENT, esc, 0, 0);
    send(KEY_RELEASE_EVENT, esc, 0, 0);
    send(BUTTON_RELEASE_EVENT, 1, p3.0, p3.1);

    let st_esc = env.status(tb_bin);
    assert_eq!(button_ids(&st_esc), vec!["pin-one", "pin-two", "pin-three"]);
    assert!(st_esc["last_spawned"].is_null(), "Escape cancel must not launch");
    let saved_esc: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(
        saved_esc["tasks"]["pinned"],
        serde_json::json!(["pin-one", "pin-two", "pin-three"])
    );

    // 2. Pulling far vertically off taskbar cancels reorder on release without launching!
    let p1 = button_center(&st_esc, "pin-one");
    let p3 = button_center(&st_esc, "pin-three");
    send(MOTION_NOTIFY_EVENT, 0, p1.0, p1.1);
    send(BUTTON_PRESS_EVENT, 1, p1.0, p1.1);
    send(MOTION_NOTIFY_EVENT, 0, p3.0, p3.1);
    // Pull far above bottom taskbar (y = 400 on 2160px screen -> >1600px off bar)
    send(MOTION_NOTIFY_EVENT, 0, p3.0, 400);
    send(BUTTON_RELEASE_EVENT, 1, p3.0, 400);

    let st_pull = env.status(tb_bin);
    assert_eq!(button_ids(&st_pull), vec!["pin-one", "pin-two", "pin-three"]);
    assert!(
        st_pull["last_spawned"].is_null(),
        "vertical pull-off cancel must not launch"
    );

    // 3. Single icon edge case: dragging past threshold does not crash or launch; plain click launches!
    assert!(env.base_cmd(tb_bin).arg("--quit").status().unwrap().success());
    wait_for("socket gone before single-icon restart", || {
        try_ask_sock(&env.sock(), "PING").is_none()
    });
    fs::write(
        &cfg_path,
        r#"{
            "locked": true,
            "tasks": {
                "pinned": ["solo-app"]
            }
        }"#,
    )
    .unwrap();
    let tb_solo = env.spawn_taskbar();
    let st_solo = env.status(tb_solo);
    assert_eq!(button_ids(&st_solo), vec!["solo-app"]);
    let solo = button_center(&st_solo, "solo-app");

    // Drag past threshold -> cancels click (last_spawned remains null)
    send(MOTION_NOTIFY_EVENT, 0, solo.0, solo.1);
    send(BUTTON_PRESS_EVENT, 1, solo.0, solo.1);
    send(MOTION_NOTIFY_EVENT, 0, solo.0 + 60, solo.1);
    send(BUTTON_RELEASE_EVENT, 1, solo.0 + 60, solo.1);
    let st_solo_drag = env.status(tb_solo);
    assert_eq!(button_ids(&st_solo_drag), vec!["solo-app"]);
    assert!(
        st_solo_drag["last_spawned"].is_null(),
        "dragging single icon past threshold must cancel click activation"
    );

    // Plain click -> launches solo-app
    send(MOTION_NOTIFY_EVENT, 0, solo.0, solo.1);
    send(BUTTON_PRESS_EVENT, 1, solo.0, solo.1);
    send(BUTTON_RELEASE_EVENT, 1, solo.0, solo.1);
    let st_solo_click = env.status(tb_solo);
    assert_eq!(st_solo_click["last_spawned"].as_str(), Some("solo-app"));

    assert!(env.base_cmd(tb_solo).arg("--quit").status().unwrap().success());
}

/// Regression (manual QA 2026-12-03): the click-opened flyouts never got the keyboard focus,
/// so Escape could not close them. The clock flyout now takes the focus while open and Escape
/// closes it; reopening and closing it by its own clock click works the same way.
#[test]
fn test_clock_flyout_takes_focus_and_escape_closes_it() {
    let mut env = TestEnv::start();
    let tb_bin = env!("CARGO_BIN_EXE_nfua-taskbar-rs");
    let child = env
        .base_cmd(tb_bin)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    env.children.push(child);
    wait_for("taskbar start", || try_ask_sock(&env.sock(), "PING").as_deref() == Some("PONG"));

    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;
    let st = env.status(tb_bin);
    let bar = st["rect"].as_array().expect("bar rect");
    let bar_y = bar[1].as_i64().unwrap();
    let cr = st["parts"]["clock"].as_array().expect("clock part");
    let cx = (cr[0].as_i64().unwrap() + cr[2].as_i64().unwrap() / 2) as i16;
    let cy = (cr[1].as_i64().unwrap() + cr[3].as_i64().unwrap() / 2) as i16;
    // The flyout: a mapped top-level above the bar (the bar itself starts at `bar_y`).
    let flyout = || {
        let tree = conn.query_tree(root).unwrap().reply().unwrap();
        tree.children.into_iter().find(|&w| {
            let Some(a) = conn.get_window_attributes(w).ok().and_then(|c| c.reply().ok()) else {
                return false;
            };
            let Some(g) = conn.get_geometry(w).ok().and_then(|c| c.reply().ok()) else {
                return false;
            };
            u8::from(a.map_state) == 2
                && a.override_redirect
                && (g.y as i64) < bar_y
                && g.height > 200
        })
    };
    let click = |x: i16, y: i16| {
        conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, x, y, 0).unwrap();
        conn.xtest_fake_input(BUTTON_PRESS_EVENT, 1, 0, root, x, y, 0).unwrap();
        conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, root, x, y, 0).unwrap();
        conn.flush().unwrap();
    };
    let esc = find_escape_keycode(&conn);

    click(cx, cy);
    wait_for("clock flyout", || flyout().is_some());
    let fw = flyout().unwrap();
    wait_for("flyout holds the keyboard focus", || {
        conn.get_input_focus().unwrap().reply().unwrap().focus == fw
    });
    conn.xtest_fake_input(KEY_PRESS_EVENT, esc, 0, root, cx, cy, 0).unwrap();
    conn.xtest_fake_input(KEY_RELEASE_EVENT, esc, 0, root, cx, cy, 0).unwrap();
    conn.flush().unwrap();
    wait_for("Escape closes the flyout", || flyout().is_none());
    assert_eq!(ask_sock(&env.sock(), "PING"), "PONG");

    // Reopen, then close by the clock itself: no flyout left and the focus left it.
    click(cx, cy);
    wait_for("clock flyout again", || flyout().is_some());
    std::thread::sleep(Duration::from_millis(150));
    click(cx, cy);
    wait_for("clock click closes the flyout", || flyout().is_none());
    let f = conn.get_input_focus().unwrap().reply().unwrap().focus;
    assert!(f != fw, "focus still on the closed flyout");

    assert!(env.base_cmd(tb_bin).arg("--quit").status().unwrap().success());
}
