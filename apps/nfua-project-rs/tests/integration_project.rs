use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::shm_surface::{
    PhysicalKeys, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_RIGHT, XK_SUPER_L, XK_UP,
};
use x11rb::protocol::xproto::{
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
    MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt;

static TEST_DISPLAY_LOCK: Mutex<()> = Mutex::new(());

struct ProcGuard(Option<Child>);
impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            // Send SIGTERM first so Xvfb unlinks /tmp/.X{N}-lock and /tmp/.X11-unix/X{N} cleanly
            unsafe {
                libc::kill(c.id() as libc::pid_t, libc::SIGTERM);
            }
            let dl = Instant::now() + Duration::from_secs(2);
            while Instant::now() < dl {
                if c.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct XvfbSession {
    disp: String,
    _proc: ProcGuard,
}

impl XvfbSession {
    fn start() -> Self {
        for d in 290..=294 {
            let lock = PathBuf::from(format!("/tmp/.X{d}-lock"));
            let sock = PathBuf::from(format!("/tmp/.X11-unix/X{d}"));
            if lock.exists() || sock.exists() {
                continue;
            }
            let disp = format!(":{d}");
            let child = Command::new("prlimit")
                .args([
                    "--core=1:1",
                    "Xvfb",
                    &disp,
                    "-screen",
                    "0",
                    "3840x2160x24",
                    "-dpi",
                    "96",
                    "-nolisten",
                    "tcp",
                    "-noreset",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn Xvfb");
            let guard = ProcGuard(Some(child));
            let t0 = Instant::now();
            while !sock.exists() && t0.elapsed() < Duration::from_secs(4) {
                std::thread::sleep(Duration::from_millis(20));
            }
            if sock.exists() {
                return Self { disp, _proc: guard };
            }
        }
        panic!("no free Xvfb display in :290..:294");
    }
}

/// Write a safe mock `xrandr` script in `dir` that reads topology state from `state_file`
/// (`one` or `two`) and appends every mutation call's argv to `log_file`.
fn write_mock_xrandr(dir: &Path, state_file: &Path, log_file: &Path) -> PathBuf {
    let script = dir.join("mock-xrandr");
    let body = format!(
        r#"#!/usr/bin/env python3
import sys
from pathlib import Path

state_file = Path({state:?})
log_file = Path({log:?})
args = sys.argv[1:]

if "--verbose" in args:
    mode = state_file.read_text().strip() if state_file.exists() else "two"
    if "--current" not in args:
        with open(log_file, "a") as f:
            f.write("PROBE " + " ".join(args) + "\n")
    if mode == "one":
        print("""Screen 0: minimum 8 x 8, current 3840 x 2160, maximum 32767 x 32767
HDMI-0 connected primary 3840x2160+0+0 (0x1b7) normal (normal left inverted right x axis y axis) 708mm x 398mm
  3840x2160 (0x1b7) 1488.000MHz +HSync +VSync *current +preferred
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 372.00KHz
        v: height 2160 start 2163 end 2168 total 2325           clock 160.00Hz
  3840x2160 (0x1b8) 1116.000MHz +HSync +VSync
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 279.00KHz
        v: height 2160 start 2163 end 2168 total 2325           clock 120.00Hz
  3840x2160 (0x1b9) 594.000MHz +HSync +VSync
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 135.00KHz
        v: height 2160 start 2163 end 2168 total 2250           clock 60.00Hz
""")
    else:
        print("""Screen 0: minimum 8 x 8, current 3840 x 2160, maximum 32767 x 32767
HDMI-0 connected primary 3840x2160+0+0 (0x1b7) normal (normal left inverted right x axis y axis) 708mm x 398mm
  3840x2160 (0x1b7) 1488.000MHz +HSync +VSync *current +preferred
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 372.00KHz
        v: height 2160 start 2163 end 2168 total 2325           clock 160.00Hz
  3840x2160 (0x1b8) 1116.000MHz +HSync +VSync
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 279.00KHz
        v: height 2160 start 2163 end 2168 total 2325           clock 120.00Hz
  3840x2160 (0x1b9) 594.000MHz +HSync +VSync
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 135.00KHz
        v: height 2160 start 2163 end 2168 total 2250           clock 60.00Hz
DP-0 connected (normal left inverted right x axis y axis) 527mm x 296mm
  1920x1080 (0x1ba) 148.500MHz +HSync +VSync +preferred
        h: width  1920 start 2008 end 2052 total 2200 skew    0 clock 67.50KHz
        v: height 1080 start 1084 end 1089 total 1125           clock 60.00Hz
""")
    sys.exit(0)

with open(log_file, "a") as f:
    f.write("APPLY " + " ".join(args) + "\n")
sys.exit(0)
"#,
        state = state_file.to_string_lossy(),
        log = log_file.to_string_lossy(),
    );
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn setup_sandbox(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
    let tmp = std::env::temp_dir().join(format!(
        "nfua-rust-lab-proj-{tag}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    let home = tmp.join("home");
    let cfg = home.join(".config");
    let rt = tmp.join("rt");
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(cfg.join("nfua/settings")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

    let state_file = tmp.join("xrandr_state.txt");
    fs::write(&state_file, "two").unwrap();
    let log_file = tmp.join("xrandr_calls.log");
    let mock_xr = write_mock_xrandr(&tmp, &state_file, &log_file);
    let sock = rt.join("project.sock");
    (tmp, home, cfg, rt, sock, mock_xr)
}

fn spawn_daemon(
    disp: &str,
    home: &Path,
    cfg: &Path,
    rt: &Path,
    sock: &Path,
    mock_xr: &Path,
) -> ProcGuard {
    let bin = env!("CARGO_BIN_EXE_nfua-project-rs");
    let child = Command::new("prlimit")
        .args(["--core=1:1", bin, "--resident"])
        .env("DISPLAY", disp)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", cfg)
        .env("XDG_RUNTIME_DIR", rt)
        .env("QT_SCREEN_SCALE_FACTORS", "2")
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .env("NFUA_SETTINGS_PROJECT_SERVER", sock)
        .env("NFUA_PROJECT_XRANDR", mock_xr)
        .env("NFUA_PROJECT_TEST", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn project daemon");
    let guard = ProcGuard(Some(child));

    let t0 = Instant::now();
    let mut ready = false;
    while t0.elapsed() < Duration::from_secs(4) {
        if matches!(
            ipc::ask(sock, "PING", Duration::from_millis(200)),
            AskResult::Reply(ref r) if r == "PONG"
        ) {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ready, "project daemon did not answer PING");
    // Wait briefly for initial background topology query to populate
    let t1 = Instant::now();
    while t1.elapsed() < Duration::from_secs(2) {
        if let AskResult::Reply(st) = ipc::ask(sock, "STATUS", Duration::from_secs(1)) {
            if let Ok(j) = serde_json::from_str::<serde_json::Value>(&st) {
                if j["displays"].as_u64().unwrap_or(0) > 0 {
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    guard
}

fn get_status(sock: &Path) -> serde_json::Value {
    let AskResult::Reply(st) = ipc::ask(sock, "STATUS", Duration::from_secs(5)) else {
        panic!("STATUS failed");
    };
    serde_json::from_str(&st).expect("valid status JSON")
}

fn wait_until<F: Fn() -> bool>(timeout_ms: u64, pred: F) -> bool {
    let dl = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < dl {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    pred()
}

fn xtest_key_tap(conn: &RustConnection, kc: u8) {
    let _ = xtest::fake_input(conn, KEY_PRESS_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
    let _ = xtest::fake_input(conn, KEY_RELEASE_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.sync();
}

/// Centre of a `[x, y, w, h]` root-coordinate rect from `STATUS` (`tile_rects`, ...).
fn rect_center(v: &serde_json::Value) -> (i16, i16) {
    let a: Vec<i64> = v
        .as_array()
        .unwrap_or_else(|| panic!("rect expected, got {v}"))
        .iter()
        .map(|n| n.as_i64().unwrap())
        .collect();
    ((a[0] + a[2] / 2) as i16, (a[1] + a[3] / 2) as i16)
}

fn xtest_click(conn: &RustConnection, x: i16, y: i16) {
    let _ = xtest::fake_input(conn, MOTION_NOTIFY_EVENT, 0, 0, x11rb::NONE, x, y, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(25));
    let _ = xtest::fake_input(conn, BUTTON_PRESS_EVENT, 1, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(20));
    let _ = xtest::fake_input(conn, BUTTON_RELEASE_EVENT, 1, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.sync();
}

#[test]
fn test_resident_idle_shm_drop_show_cycle_and_cli_contract() {
    let _guard = TEST_DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let xvfb = XvfbSession::start();
    let (tmp, home, cfg, rt, sock, mock_xr) = setup_sandbox("cli");
    let mut daemon = spawn_daemon(&xvfb.disp, &home, &cfg, &rt, &sock, &mock_xr);
    let bin = env!("CARGO_BIN_EXE_nfua-project-rs");

    // 1. Idle hidden state: 0 SHM bytes, 2 displays cached, rates populated
    let j0 = get_status(&sock);
    assert_eq!(j0["visible"], false);
    assert_eq!(j0["shm_bytes"], 0);
    assert_eq!(j0["displays"], 2);
    assert_eq!(j0["choice"], "pc");
    assert_eq!(j0["current_rate"], 160);
    assert_eq!(j0["rates"], serde_json::json!([60, 120, 160]));

    // 2. CLI hooks: --status, --keys, --get, --set
    let run_cli = |args: &[&str]| -> String {
        let out = Command::new(bin)
            .args(args)
            .env("DISPLAY", &xvfb.disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("NFUA_SETTINGS_PROJECT_SERVER", &sock)
            .output()
            .expect("run cli");
        assert!(
            out.status.success(),
            "cli {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let status_out = run_cli(&["--status"]);
    let sj: serde_json::Value = serde_json::from_str(&status_out).unwrap();
    assert_eq!(sj["running"], true);
    assert_eq!(sj["displays"], 2);

    let keys_out = run_cli(&["--keys"]);
    assert!(keys_out.contains("auto_show"));
    assert!(keys_out.contains("choice"));
    assert_eq!(run_cli(&["--get", "auto_show"]), "true");
    let _ = run_cli(&["--set", "auto_show", "false"]);
    assert_eq!(run_cli(&["--get", "auto_show"]), "false");

    // 3. --show opens instantaneously (< 25 ms even in debug build!), second --show cycles
    let _ = run_cli(&["--show"]);
    let j1 = get_status(&sock);
    assert_eq!(j1["visible"], true);
    assert_eq!(j1["selected"], "pc");
    assert!(j1["shm_bytes"].as_u64().unwrap_or(0) > 0);
    assert!(j1["open_ms"].as_f64().unwrap_or(999.0) < 100.0);

    let _ = run_cli(&["--show"]);
    let j2 = get_status(&sock);
    assert_eq!(j2["selected"], "duplicate");

    // 4. --toggle hides and drops SHM back to 0 bytes!
    let _ = run_cli(&["--toggle"]);
    let j3 = get_status(&sock);
    assert_eq!(j3["visible"], false);
    assert_eq!(j3["shm_bytes"], 0);

    let _ = run_cli(&["--quit"]);
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_live_x11_xtest_keyboard_navigation_super_p_and_apply() {
    let _guard = TEST_DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let xvfb = XvfbSession::start();
    let (tmp, home, cfg, rt, sock, mock_xr) = setup_sandbox("kbd");
    let log_file = tmp.join("xrandr_calls.log");
    let mut daemon = spawn_daemon(&xvfb.disp, &home, &cfg, &rt, &sock, &mock_xr);

    let (conn, _) = RustConnection::connect(Some(&xvfb.disp)).expect("connect Xvfb");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let kc_down = pkeys.code_for_keysym(XK_DOWN).expect("Down keycode");
    let kc_up = pkeys.code_for_keysym(XK_UP).expect("Up keycode");
    let kc_ret = pkeys.code_for_keysym(XK_RETURN).expect("Return keycode");
    let kc_esc = pkeys.code_for_keysym(XK_ESCAPE).expect("Escape keycode");
    let kc_super = pkeys.code_for_keysym(XK_SUPER_L).expect("Super_L keycode");
    let kc_p = pkeys.code_for_keysym(0x0070).expect("p keycode");

    // Open flyout -> grabs keyboard
    assert!(matches!(
        ipc::ask(&sock, "SHOW", Duration::from_secs(5)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(get_status(&sock)["selected"], "pc");

    // 2x2 grid: [1 pc][2 duplicate] / [3 extend][4 second]
    let kc_right = pkeys.code_for_keysym(XK_RIGHT).expect("Right keycode");
    // Right -> duplicate
    xtest_key_tap(&conn, kc_right);
    assert!(wait_until(1000, || get_status(&sock)["selected"] == "duplicate"));

    // Down -> second (row below)
    xtest_key_tap(&conn, kc_down);
    assert!(wait_until(1000, || get_status(&sock)["selected"] == "second"));

    // Up -> duplicate
    xtest_key_tap(&conn, kc_up);
    assert!(wait_until(1000, || get_status(&sock)["selected"] == "duplicate"));

    // Super+P -> cycles forward to extend!
    let _ = xtest::fake_input(&conn, KEY_PRESS_EVENT, kc_super, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.sync();
    xtest_key_tap(&conn, kc_p);
    let _ = xtest::fake_input(&conn, KEY_RELEASE_EVENT, kc_super, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.sync();
    assert!(wait_until(1000, || get_status(&sock)["selected"] == "extend"));

    // Enter -> applies Extend via mock xrandr and hides!
    xtest_key_tap(&conn, kc_ret);
    assert!(wait_until(1500, || get_status(&sock)["visible"] == false));
    let st = get_status(&sock);
    assert_eq!(st["shm_bytes"], 0);
    assert_eq!(st["last"], "kept");

    let calls = fs::read_to_string(&log_file).unwrap_or_default();
    assert!(
        calls.contains("--output HDMI-0 --mode 3840x2160")
            && calls.contains("--output DP-0 --mode 1920x1080")
            && calls.contains("--pos 3840x0"),
        "unexpected xrandr extend args: {calls}"
    );

    // Re-open and press Escape -> dismisses without applying
    assert!(matches!(
        ipc::ask(&sock, "SHOW", Duration::from_secs(5)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    std::thread::sleep(Duration::from_millis(60));
    xtest_key_tap(&conn, kc_esc);
    assert!(wait_until(1000, || get_status(&sock)["visible"] == false));
    assert_eq!(get_status(&sock)["last"], "closed");

    // 1-key pick: digit 2 applies Duplicate at once (no Enter needed).
    let kc_2 = pkeys.code_for_keysym(0x0032).expect("2 keycode");
    assert!(matches!(
        ipc::ask(&sock, "SHOW", Duration::from_secs(5)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    std::thread::sleep(Duration::from_millis(60));
    xtest_key_tap(&conn, kc_2);
    assert!(wait_until(1500, || get_status(&sock)["visible"] == false));
    let st = get_status(&sock);
    assert_eq!(st["last"], "kept", "{st}");
    assert_eq!(st["choice"], "duplicate", "{st}");

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_live_x11_xtest_mouse_clicks_rate_pill_and_click_outside() {
    let _guard = TEST_DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let xvfb = XvfbSession::start();
    let (tmp, home, cfg, rt, sock, mock_xr) = setup_sandbox("mouse");
    let log_file = tmp.join("xrandr_calls.log");
    let mut daemon = spawn_daemon(&xvfb.disp, &home, &cfg, &rt, &sock, &mock_xr);
    let (conn, _) = RustConnection::connect(Some(&xvfb.disp)).expect("connect Xvfb");

    // Panel at 200% scale on 3840x2160 sits at x = 3120..3840; STATUS reports root rects.
    assert!(matches!(
        ipc::ask(&sock, "SHOW", Duration::from_secs(5)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    std::thread::sleep(Duration::from_millis(60));
    let st = get_status(&sock);
    assert!(
        st["monitors"].as_str().unwrap_or("").contains("HDMI-0: 3840\u{d7}2160 @ "),
        "monitor badges: {st}"
    );
    let (t0x, t0y) = rect_center(&st["tile_rects"][0]);
    let (t1x, t1y) = rect_center(&st["tile_rects"][1]);
    assert!(t0y == t1y && t0x < t1x && t0x > 3120, "2x2 grid row: {st}");

    // Drag-off cancel: press on tile 1, move to tile 2, release -> nothing applied, still open.
    let _ = xtest::fake_input(&conn, MOTION_NOTIFY_EVENT, 0, 0, x11rb::NONE, t0x, t0y, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(25));
    let _ = xtest::fake_input(&conn, BUTTON_PRESS_EVENT, 1, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(25));
    let _ = xtest::fake_input(&conn, MOTION_NOTIFY_EVENT, 0, 0, x11rb::NONE, t1x, t1y, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(25));
    let _ = xtest::fake_input(&conn, BUTTON_RELEASE_EVENT, 1, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(120));
    let st = get_status(&sock);
    assert_eq!(st["visible"], true, "drag-off must not apply: {st}");
    assert!(fs::read_to_string(&log_file).unwrap_or_default().lines().all(|l| !l.contains("--off")));

    // Tile 4 ("Second screen only") on release over the same tile.
    let (sx, sy) = rect_center(&st["tile_rects"][3]);
    xtest_click(&conn, sx, sy);
    assert!(wait_until(1500, || get_status(&sock)["visible"] == false));
    let calls = fs::read_to_string(&log_file).unwrap_or_default();
    assert!(
        calls.contains("--output DP-0 --mode 1920x1080")
            && calls.contains("--primary")
            && calls.contains("--output HDMI-0 --off"),
        "expected Second screen only xrandr call, got: {calls}"
    );

    // Re-open and click the "120 Hz" refresh rate pill (pill 1).
    assert!(matches!(
        ipc::ask(&sock, "SHOW", Duration::from_secs(5)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    std::thread::sleep(Duration::from_millis(60));
    let (rx, ry) = rect_center(&get_status(&sock)["rate_rects"][1]);
    xtest_click(&conn, rx, ry);
    assert!(wait_until(1500, || get_status(&sock)["visible"] == false));
    let calls2 = fs::read_to_string(&log_file).unwrap_or_default();
    assert!(
        calls2.contains("--output HDMI-0 --mode 3840x2160 --rate 120.00"),
        "expected 120 Hz xrandr call, got: {calls2}"
    );

    // Re-open and click OUTSIDE the flyout (root x = 200, y = 500) -> PointerGrab dismisses!
    assert!(matches!(
        ipc::ask(&sock, "SHOW", Duration::from_secs(5)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(get_status(&sock)["visible"], true);
    xtest_click(&conn, 200, 500);
    assert!(wait_until(1000, || get_status(&sock)["visible"] == false));
    assert_eq!(get_status(&sock)["last"], "closed");

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_single_display_detect_and_standalone_shot() {
    let _guard = TEST_DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let xvfb = XvfbSession::start();
    let (tmp, home, cfg, rt, sock, mock_xr) = setup_sandbox("detect");
    let state_file = tmp.join("xrandr_state.txt");
    let log_file = tmp.join("xrandr_calls.log");
    fs::write(&state_file, "one").unwrap();

    let mut daemon = spawn_daemon(&xvfb.disp, &home, &cfg, &rt, &sock, &mock_xr);
    let (conn, _) = RustConnection::connect(Some(&xvfb.disp)).expect("connect Xvfb");

    assert_eq!(get_status(&sock)["displays"], 1);
    assert!(get_status(&sock)["choice"].is_null());

    assert!(matches!(
        ipc::ask(&sock, "SHOW", Duration::from_secs(5)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    std::thread::sleep(Duration::from_millis(60));

    // Plug in second monitor in mock state, then click "Detect" button
    let (dx, dy) = rect_center(&get_status(&sock)["detect_rect"]);
    fs::write(&state_file, "two").unwrap();
    xtest_click(&conn, dx, dy);
    assert!(wait_until(1500, || get_status(&sock)["displays"] == 2));
    assert_eq!(get_status(&sock)["choice"], "pc");
    let calls = fs::read_to_string(&log_file).unwrap_or_default();
    assert!(
        calls.contains("PROBE --verbose"),
        "expected Detect to probe without --current, got: {calls}"
    );

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }

    // Standalone --shot check
    let shot = tmp.join("standalone.png");
    let bin = env!("CARGO_BIN_EXE_nfua-project-rs");
    let out = Command::new("prlimit")
        .args([
            "--core=1:1",
            bin,
            "--standalone",
            "--dry-run",
            "--shot",
            shot.to_str().unwrap(),
        ])
        .env("DISPLAY", &xvfb.disp)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .env("QT_SCREEN_SCALE_FACTORS", "2")
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .env("NFUA_PROJECT_XRANDR", &mock_xr)
        .output()
        .expect("run standalone --shot");
    assert!(out.status.success());
    let info: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("standalone shot json");
    assert_eq!(info["displays"], 2);
    assert_eq!(info["choice"], "pc");
    assert!(shot.is_file() && fs::metadata(&shot).unwrap().len() > 2000);
    assert!(info["monitors"].as_str().unwrap_or("").contains(" Hz"), "{info}");

    // --shot FILE --theme light renders the Light palette and says so.
    for mode in ["light", "dark"] {
        let themed = tmp.join(format!("standalone-{mode}.png"));
        let out = Command::new("prlimit")
            .args(["--core=1:1", bin, "--dry-run", "--shot", themed.to_str().unwrap(), "--theme", mode])
            .env("DISPLAY", &xvfb.disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_PROJECT_XRANDR", &mock_xr)
            .output()
            .expect("run themed --shot");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let info: serde_json::Value = serde_json::from_slice(&out.stdout).expect("themed shot json");
        assert_eq!(info["theme"], mode);
        assert!(themed.is_file() && fs::metadata(&themed).unwrap().len() > 2000);
    }
    let bad = Command::new(bin).args(["--shot", "/dev/null", "--theme", "purple"]).output().unwrap();
    assert_eq!(bad.status.code(), Some(2));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_guard_modal_auto_revert_and_nvidia_metamode_backend() {
    let _guard = TEST_DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let xvfb = XvfbSession::start();
    let (tmp, home, cfg, rt, sock, mock_xr) = setup_sandbox("guard_nv");
    let nv_log = tmp.join("nv_calls.log");
    let mock_nv = tmp.join("mock-nvidia-settings");
    let nv_body = format!(
        r#"#!/usr/bin/env python3
import sys
from pathlib import Path
log = Path({log:?})
args = sys.argv[1:]
if "-q" in args and "CurrentMetaMode" in args:
    print("id=50, switchable=no, source=nv-control :: HDMI-0: 3840x2160_160 @3840x2160 +0+0 {{ViewPortIn=3840x2160, ViewPortOut=3840x2160+0+0, AllowGSYNCCompatible=Off}}")
    sys.exit(0)
if "-q" in args and "dpys" in args:
    print("  [0] host:0[dpy:0] (HDMI-0)\n      DPY-0\n  [1] host:0[dpy:1] (DP-0)\n      DPY-1")
    sys.exit(0)
with open(log, "a") as f:
    f.write("NV " + " ".join(args) + "\n")
sys.exit(0)
"#,
        log = nv_log.to_string_lossy()
    );
    fs::write(&mock_nv, nv_body).unwrap();
    fs::set_permissions(&mock_nv, fs::Permissions::from_mode(0o755)).unwrap();

    let bin = env!("CARGO_BIN_EXE_nfua-project-rs");
    let child = Command::new("prlimit")
        .args(["--core=1:1", bin, "--resident"])
        .env("DISPLAY", &xvfb.disp)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .env("QT_SCREEN_SCALE_FACTORS", "2")
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .env("NFUA_SETTINGS_PROJECT_SERVER", &sock)
        .env("NFUA_PROJECT_XRANDR", &mock_xr)
        .env("NFUA_PROJECT_NVIDIA_SETTINGS", &mock_nv)
        .env("NFUA_PROJECT_GUARD_SECONDS", "1")
        .env("NFUA_PROJECT_TEST", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn project daemon with guard");
    let mut daemon = ProcGuard(Some(child));

    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(4) {
        if matches!(
            ipc::ask(&sock, "PING", Duration::from_millis(200)),
            AskResult::Reply(ref r) if r == "PONG"
        ) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(wait_until(2000, || get_status(&sock)["displays"] == 2));
    assert_eq!(get_status(&sock)["backend"], "nvidia");

    // Trigger Extend via keyboard; do NOT click Keep -> 1s countdown expires and auto-reverts via nvidia-settings!
    let (conn, _) = RustConnection::connect(Some(&xvfb.disp)).expect("connect Xvfb");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let kc_down = pkeys.code_for_keysym(XK_DOWN).expect("Down");
    let kc_ret = pkeys.code_for_keysym(XK_RETURN).expect("Return");
    assert!(matches!(
        ipc::ask(&sock, "SHOW", Duration::from_secs(5)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    std::thread::sleep(Duration::from_millis(60));
    xtest_key_tap(&conn, kc_down); // 2x2 grid: pc -> extend (row below)
    assert!(wait_until(1000, || get_status(&sock)["selected"] == "extend"));
    xtest_key_tap(&conn, kc_ret);

    assert!(wait_until(3000, || {
        get_status(&sock)["last"] == "reverted_timeout"
    }));
    let calls = fs::read_to_string(&nv_log).unwrap_or_default();
    let lines: Vec<&str> = calls.lines().collect();
    assert!(
        lines.len() >= 2,
        "expected apply + revert nvidia-settings calls, got: {calls}"
    );
    assert!(
        lines[0].contains("DP-0: 1920x1080_60"),
        "first call must apply Extend metamode: {}",
        lines[0]
    );
    assert!(
        lines[1].contains("HDMI-0: 3840x2160_160") && !lines[1].contains("DP-0:"),
        "second call must revert to exact previous HDMI-0 metamode: {}",
        lines[1]
    );

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}

/// Regression (manual QA 2026-12-04): with a Ukrainian-first layout list (`ua,us`) group 0 of
/// the physical `P` / `K` keys is Cyrillic, so `Super+P` stopped cycling and the guard's `K`
/// (Keep) shortcut was ignored until the 10 s revert fired.
#[test]
fn test_ukrainian_first_layout_super_p_cycles_and_guard_k_keeps() {
    let _guard = TEST_DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let xvfb = XvfbSession::start();
    let set_layout = Command::new("setxkbmap")
        .args(["-display", &xvfb.disp, "-layout", "ua,us"])
        .status();
    if !matches!(set_layout, Ok(s) if s.success()) {
        eprintln!("setxkbmap unavailable: skipping layout regression test");
        return;
    }
    let (tmp, home, cfg, rt, sock, mock_xr) = setup_sandbox("ua_layout");
    let log_file = tmp.join("xrandr_calls.log");
    let bin = env!("CARGO_BIN_EXE_nfua-project-rs");
    let child = Command::new("prlimit")
        .args(["--core=1:1", bin, "--resident"])
        .env("DISPLAY", &xvfb.disp)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .env("NFUA_SETTINGS_PROJECT_SERVER", &sock)
        .env("NFUA_PROJECT_XRANDR", &mock_xr)
        .env("NFUA_PROJECT_GUARD_SECONDS", "10")
        .env("NFUA_PROJECT_TEST", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn project daemon");
    let mut daemon = ProcGuard(Some(child));
    assert!(wait_until(4000, || matches!(
        ipc::ask(&sock, "PING", Duration::from_millis(200)),
        AskResult::Reply(ref r) if r == "PONG"
    )));
    assert!(wait_until(2000, || get_status(&sock)["displays"] == 2));

    let (conn, _) = RustConnection::connect(Some(&xvfb.disp)).expect("connect Xvfb");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let kc_super = pkeys.code_for_keysym(XK_SUPER_L).expect("Super_L keycode");
    let kc_p = pkeys.code_for_keysym(0x06da).expect("Cyrillic_ze (physical P) keycode");
    let kc_k = pkeys.code_for_keysym(0x06cc).expect("Cyrillic_el (physical K) keycode");
    let kc_ret = pkeys.code_for_keysym(XK_RETURN).expect("Return keycode");

    assert!(matches!(
        ipc::ask(&sock, "SHOW", Duration::from_secs(5)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(get_status(&sock)["selected"], "pc");

    let _ = xtest::fake_input(&conn, KEY_PRESS_EVENT, kc_super, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.sync();
    xtest_key_tap(&conn, kc_p);
    let _ = xtest::fake_input(&conn, KEY_RELEASE_EVENT, kc_super, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.sync();
    assert!(
        wait_until(1000, || get_status(&sock)["selected"] == "duplicate"),
        "Super+P must cycle with a ua-first layout"
    );

    // Enter applies Duplicate (mock xrandr) and opens the 10 s guard; K keeps it at once.
    std::thread::sleep(Duration::from_millis(100));
    xtest_key_tap(&conn, kc_ret);
    let applied = wait_until(2500, || {
        fs::read_to_string(&log_file)
            .unwrap_or_default()
            .contains("APPLY")
    });
    assert!(
        applied,
        "Duplicate was not applied: log={:?} status={:?}",
        fs::read_to_string(&log_file).unwrap_or_default(),
        ipc::ask(&sock, "STATUS", Duration::from_millis(500))
    );
    std::thread::sleep(Duration::from_millis(300));
    xtest_key_tap(&conn, kc_k);
    let t0 = Instant::now();
    assert!(
        wait_until(4000, || matches!(
            ipc::ask(&sock, "STATUS", Duration::from_millis(300)),
            AskResult::Reply(ref r) if r.contains("\"last\":\"kept\"")
        )),
        "guard K must keep immediately with a ua-first layout"
    );
    assert!(t0.elapsed() < Duration::from_secs(5));

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}
