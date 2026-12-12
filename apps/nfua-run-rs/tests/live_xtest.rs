//! Live X11 XTest interaction & contract integration tests for `nfua-run-rs`.
//!
//! Strictly isolated on private `Xvfb :231..:237` (NEVER touches `:0`..`:99` or live configs),
//! with RAII `Drop` cleanup of every spawned Xvfb and child process.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt, Window};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

static SEQ: AtomicU64 = AtomicU64::new(0);
/// Tests in this binary run in parallel: each takes its own display number so two of them never
/// race for the same free `:N` (the loser's Xvfb dies while it still sees the winner's socket).
static NEXT_DISPLAY: AtomicU64 = AtomicU64::new(231);

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nfua-run-rs"))
}

struct XvfbGuard {
    disp: String,
    child: Child,
}

impl XvfbGuard {
    fn start() -> Self {
        loop {
            let d = NEXT_DISPLAY.fetch_add(1, Ordering::SeqCst);
            if d > 237 {
                break;
            }
            if Path::new(&format!("/tmp/.X{d}-lock")).exists()
                || Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
            {
                continue;
            }
            if let Ok(mut ch) = Command::new("Xvfb")
                .args([
                    &format!(":{d}"),
                    "-screen",
                    "0",
                    "3840x2160x24",
                    "-dpi",
                    "96",
                    "-noreset",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let dl = Instant::now() + Duration::from_secs(3);
                while Instant::now() < dl {
                    if Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                        std::thread::sleep(Duration::from_millis(50));
                        if ch.try_wait().ok().flatten().is_some() {
                            break; // another server owns :d
                        }
                        return Self {
                            disp: format!(":{d}"),
                            child: ch,
                        };
                    }
                    if ch.try_wait().ok().flatten().is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
        panic!("No free Xvfb display in :231..:234");
    }
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        let dl = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dl {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(ref mut ch) = self.0 {
            if ch.try_wait().ok().flatten().is_none() {
                unsafe {
                    libc::kill(ch.id() as libc::pid_t, libc::SIGTERM);
                }
                std::thread::sleep(Duration::from_millis(80));
                let _ = ch.kill();
            }
            let _ = ch.wait();
        }
    }
}

struct TempEnv {
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    cache: PathBuf,
    rt: PathBuf,
}

impl TempEnv {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "nfua-rust-lab-run-it-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = home.join(".config");
        let cache = home.join(".cache");
        let rt = root.join("rt");
        fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
        fs::create_dir_all(cfg.join("nfua/run")).unwrap();
        fs::create_dir_all(home.join("Desktop")).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&rt).unwrap();
        fs::write(
            cfg.join("nfua/shell/theme.json"),
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
        fs::write(
            cfg.join("nfua/run/history.json"),
            json!({"items": ["notepad", "calc", "taskmgr", "https://example.com"]}).to_string(),
        )
        .unwrap();
        Self {
            root,
            home,
            cfg,
            cache,
            rt,
        }
    }

    fn cmd(&self, disp: Option<&str>) -> Command {
        let mut c = Command::new("prlimit");
        c.arg("--core=1:1")
            .arg(bin_path())
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("XDG_CACHE_HOME", &self.cache)
            .env("XDG_RUNTIME_DIR", &self.rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_RUN_DRYRUN", "1")
            .env("NFUA_RUN_NO_PORTAL", "1")
            .env("NFUA_RUN_TEST", "1");
        if let Some(d) = disp {
            c.env("DISPLAY", d);
        } else {
            c.env_remove("DISPLAY");
        }
        c
    }
}

impl Drop for TempEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn ask_sock(sock: &Path, line: &str) -> Result<String, String> {
    let mut s = UnixStream::connect(sock).map_err(|e| e.to_string())?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    s.write_all(format!("{line}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    let mut out = String::new();
    s.read_to_string(&mut out).map_err(|e| e.to_string())?;
    Ok(out.trim().to_string())
}

fn wait_sock(sock: &Path) {
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if sock.exists() && ask_sock(sock, "PING").as_deref() == Ok("PONG") {
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    panic!("Timed out waiting for socket {}", sock.display());
}

fn keysym_to_keycode(conn: &RustConnection, target: u32) -> (u8, bool) {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc - min_kc + 1;
    let rep = conn.get_keyboard_mapping(min_kc, count).unwrap().reply().unwrap();
    let per = rep.keysyms_per_keycode as usize;
    for i in 0..count as usize {
        let kc = min_kc + i as u8;
        if rep.keysyms[i * per] == target {
            return (kc, false);
        }
        if per > 1 && rep.keysyms[i * per + 1] == target {
            return (kc, true);
        }
    }
    panic!("No keycode for keysym 0x{target:x}");
}

fn xtest_key(conn: &RustConnection, keysym: u32) {
    let (kc, need_shift) = keysym_to_keycode(conn, keysym);
    let (shift_kc, _) = keysym_to_keycode(conn, 0xffe1); // Shift_L
    if need_shift {
        conn.xtest_fake_input(2, shift_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    }
    conn.xtest_fake_input(2, kc, 0, x11rb::NONE, 0, 0, 0).unwrap(); // KeyPress
    conn.xtest_fake_input(3, kc, 0, x11rb::NONE, 0, 0, 0).unwrap(); // KeyRelease
    if need_shift {
        conn.xtest_fake_input(3, shift_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    }
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(20));
}

fn xtest_type_ascii(conn: &RustConnection, s: &str) {
    for ch in s.chars() {
        xtest_key(conn, ch as u32);
    }
}

fn xtest_click(conn: &RustConnection, root: Window, x: i16, y: i16) {
    conn.xtest_fake_input(6, 0, 0, root, x, y, 0).unwrap(); // MotionNotify
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(25));
    conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0).unwrap(); // ButtonPress 1
    conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0).unwrap(); // ButtonRelease 1
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(40));
}

fn find_run_window(conn: &RustConnection, root: Window) -> Window {
    let tree = conn.query_tree(root).unwrap().reply().unwrap();
    for w in tree.children.into_iter().rev() {
        if let Ok(c) = conn.get_property(
            false,
            w,
            x11rb::protocol::xproto::AtomEnum::WM_NAME,
            x11rb::protocol::xproto::AtomEnum::STRING,
            0,
            64,
        ) {
            if let Ok(rep) = c.reply() {
                if rep.value == b"Run" {
                    return w;
                }
            }
        }
    }
    panic!("Could not find Run window on root");
}

#[test]
fn test_cli_contracts_and_resolver_aliases() {
    let env = TempEnv::new("cli");

    // 1. --keys --json
    let out = env.cmd(None).args(["--keys", "--json"]).output().unwrap();
    assert!(out.status.success());
    let keys_j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(keys_j.get("history").is_some());
    assert!(keys_j.get("history_size").is_some());
    assert!(keys_j.get("autocomplete").is_some());
    assert!(keys_j.get("clear_history").is_some());

    // 2. --status offline
    let out = env.cmd(None).arg("--status").output().unwrap();
    assert!(out.status.success());
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["running"], json!(false));
    assert_eq!(st["history_items"], json!(4));
    assert_eq!(st["settings"]["history_size"], json!(26));

    // 3. --set / --get
    let out = env.cmd(None).args(["--set", "history_size", "15"]).output().unwrap();
    assert!(out.status.success());
    let out = env.cmd(None).args(["--get", "history_size"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "15");

    // 4. --clear-history
    let out = env.cmd(None).arg("--clear-history").output().unwrap();
    assert!(out.status.success());
    let out = env.cmd(None).arg("--status").output().unwrap();
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["history_items"], json!(0));

    // 5. --resolve for URLs, paths, aliases, and notfound
    for (query, expect_kind) in [
        ("https://example.com", "url"),
        ("~/Desktop", "folder"),
        ("/tmp", "folder"),
        ("cmd", "alias"),
        ("gpedit.msc", "unavailable"),
    ] {
        let out = env.cmd(None).args(["--resolve", query]).output().unwrap();
        let j: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(j["kind"].as_str(), Some(expect_kind), "query={query}, got={j}");
    }

    // Check desktop aliases if installed on host (taskmgr, calc, notepad, regedit, etc.)
    for alias in ["taskmgr", "calc", "notepad", "mspaint", "regedit", "services.msc"] {
        let out = env.cmd(None).args(["--resolve", alias]).output().unwrap();
        let j: Value = serde_json::from_slice(&out.stdout).unwrap();
        if out.status.success() {
            assert_eq!(j["ok"], json!(true), "alias={alias}");
            assert!(!j["argv"].as_array().unwrap().is_empty());
        }
    }

    // 6. --table returns valid JSON with apps & names
    let out = env.cmd(None).arg("--table").output().unwrap();
    assert!(out.status.success());
    let tbl: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(tbl.get("apps").and_then(Value::as_object).is_some());
    assert!(tbl.get("names").and_then(Value::as_object).is_some());
}

#[test]
fn test_live_xtest_typing_dropdown_esc_and_position_restore() {
    let xvfb = XvfbGuard::start();
    let env = TempEnv::new("xtest");
    let sock1 = env.rt.join("run-live-1.sock");

    let ch1 = env
        .cmd(Some(&xvfb.disp))
        .args(["--standalone", "--dry-run", "--test-sock", sock1.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut guard1 = ChildGuard(Some(ch1));
    wait_sock(&sock1);

    let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
    let root = conn.setup().roots[screen_num].root;
    let run_win = find_run_window(&conn, root);

    // Verify initial state has top MRU item ("notepad") fully selected
    let st0: Value = serde_json::from_str(&ask_sock(&sock1, "STATE").unwrap()).unwrap();
    assert_eq!(st0["text"], json!("notepad"));
    assert_eq!(st0["anchor"], json!(0));
    assert_eq!(st0["cursor"], json!(7));

    // 1. Live XTest typing replaces selection and updates text!
    xtest_type_ascii(&conn, "calc");
    std::thread::sleep(Duration::from_millis(60));
    let st1: Value = serde_json::from_str(&ask_sock(&sock1, "STATE").unwrap()).unwrap();
    assert_eq!(st1["text"], json!("calc"), "Live XTest typing failed: {st1}");

    // 2. Live XTest click on ComboBox dropdown arrow opens MRU dropdown!
    let wx = st1["win_x"].as_i64().unwrap() as i16;
    let wy = st1["win_y"].as_i64().unwrap() as i16;
    // At 200% scale: combo x=108..772, y=118..164; arrow is right 34px -> x ~ 754, y ~ 141
    xtest_click(&conn, root, wx + 754, wy + 141);
    std::thread::sleep(Duration::from_millis(80));
    let st2: Value = serde_json::from_str(&ask_sock(&sock1, "STATE").unwrap()).unwrap();
    assert_eq!(st2["dropdown_open"], json!(true), "Dropdown did not open on chevron click: {st2}");

    // 3. Click 3rd entry ("taskmgr") in the MRU dropdown popup!
    // Dropdown starts at (wx + 108, wy + 164), row height = 40px -> row 2 center y = wy + 164 + 2 + 2*40 + 20 = wy + 266
    xtest_click(&conn, root, wx + 220, wy + 266);
    std::thread::sleep(Duration::from_millis(80));
    let st3: Value = serde_json::from_str(&ask_sock(&sock1, "STATE").unwrap()).unwrap();
    assert_eq!(st3["dropdown_open"], json!(false), "Dropdown should close after picking row");
    assert_eq!(st3["text"], json!("taskmgr"), "Clicking MRU row 2 should select 'taskmgr': {st3}");

    // 4. Move window to (420, 310), wait past initial 120ms frame sync, then press Esc to close!
    std::thread::sleep(Duration::from_millis(160));
    conn.configure_window(run_win, &ConfigureWindowAux::new().x(420).y(310))
        .unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(80));

    // Press Esc via XTest to close Run cleanly!
    xtest_key(&conn, 0xff1b);
    let dl = Instant::now() + Duration::from_secs(3);
    let mut exited = false;
    while Instant::now() < dl {
        if let Some(status) = guard1.0.as_mut().unwrap().try_wait().unwrap() {
            assert!(status.success(), "Esc should exit cleanly with code 0");
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(exited, "Pressing Esc via XTest did not close nfua-run-rs");
    guard1.0 = None;

    // 5. Reopen a second instance and verify saved window position (420, 310) is restored!
    let sock2 = env.rt.join("run-live-2.sock");
    let ch2 = env
        .cmd(Some(&xvfb.disp))
        .args(["--standalone", "--dry-run", "--test-sock", sock2.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _guard2 = ChildGuard(Some(ch2));
    wait_sock(&sock2);
    let st4: Value = serde_json::from_str(&ask_sock(&sock2, "STATE").unwrap()).unwrap();
    assert_eq!(st4["win_x"], json!(420), "Restored win_x mismatch: {st4}");
    assert_eq!(st4["win_y"], json!(310), "Restored win_y mismatch: {st4}");
    let _ = ask_sock(&sock2, "QUIT");
}

fn state(sock: &Path) -> Value {
    serde_json::from_str(&ask_sock(sock, "STATE").unwrap()).unwrap()
}

fn xtest_wheel(conn: &RustConnection, root: Window, x: i16, y: i16, button: u8) {
    conn.xtest_fake_input(6, 0, 0, root, x, y, 0).unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(40));
    conn.xtest_fake_input(4, button, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(5, button, 0, root, 0, 0, 0).unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(80));
}

/// Regressions found by the manual QA sweep on a 4K 200% display (2026-12-03):
/// the first Down did nothing, a wheel scroll left the hover on a row away from the pointer,
/// keyboard + hover showed two highlighted rows, the drop-down stayed open after focus moved
/// to another window, and the error box went off the screen edge.
#[test]
fn test_live_manual_qa_regressions() {
    let xvfb = XvfbGuard::start();
    let env = TempEnv::new("qa");
    let items: Vec<String> = (0..15).map(|i| format!("item-{i:02}")).collect();
    fs::write(env.cfg.join("nfua/run/history.json"), json!({ "items": items }).to_string()).unwrap();
    let sock = env.rt.join("run-qa.sock");
    let ch = env
        .cmd(Some(&xvfb.disp))
        .args(["--standalone", "--dry-run", "--test-sock", sock.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _guard = ChildGuard(Some(ch));
    wait_sock(&sock);
    let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
    let screen = conn.setup().roots[screen_num].clone();
    let root = screen.root;
    let run_win = find_run_window(&conn, root);

    // 1. The box opens on item-00; the first Down must show item-01, Up goes back.
    assert_eq!(state(&sock)["text"], json!("item-00"));
    xtest_key(&conn, 0xff54); // Down
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(state(&sock)["text"], json!("item-01"), "first Down must move past the shown item");
    xtest_key(&conn, 0xff52); // Up
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(state(&sock)["text"], json!("item-00"));

    // 2. Open the drop-down, hover row 4, scroll one notch: the row under the pointer is item 5.
    let st = state(&sock);
    let wx = st["win_x"].as_i64().unwrap() as i16;
    let wy = st["win_y"].as_i64().unwrap() as i16;
    xtest_click(&conn, root, wx + 754, wy + 141);
    std::thread::sleep(Duration::from_millis(80));
    let st = state(&sock);
    assert_eq!(st["dropdown_open"], json!(true), "{st}");
    let r: Vec<i64> = st["dd_rect"].as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect();
    let (dx, dy) = (r[0] as i16, r[1] as i16);
    let row_y = dy + 2 + 4 * 40 + 20;
    xtest_wheel(&conn, root, dx + 150, row_y, 5);
    let st = state(&sock);
    assert_eq!(st["dd_hover"], json!(5), "hover must follow the pointer after a wheel scroll: {st}");
    assert_eq!(st["dd_selected"], json!(5), "{st}");

    // 3. Down continues from the hovered row and leaves a single highlight.
    xtest_key(&conn, 0xff54);
    std::thread::sleep(Duration::from_millis(60));
    let st = state(&sock);
    assert_eq!(st["dd_selected"], json!(6), "{st}");
    assert_eq!(st["dd_hover"], Value::Null, "{st}");

    // 4. Focus moves to another window: the drop-down closes.
    let other = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        other,
        root,
        1800,
        200,
        200,
        200,
        0,
        x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &x11rb::protocol::xproto::CreateWindowAux::new(),
    )
    .unwrap();
    conn.map_window(other).unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(40));
    conn.set_input_focus(x11rb::protocol::xproto::InputFocus::PARENT, other, x11rb::CURRENT_TIME)
        .unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let st = state(&sock);
    assert_eq!(st["dropdown_open"], json!(false), "drop-down must close on focus loss: {st}");

    // 5. Run box in the bottom-right corner: the (wider) error box must stay on the screen.
    let (sw, sh) = (i32::from(screen.width_in_pixels), i32::from(screen.height_in_pixels));
    let geo = conn.get_geometry(run_win).unwrap().reply().unwrap();
    conn.configure_window(
        run_win,
        &ConfigureWindowAux::new()
            .x(sw - i32::from(geo.width))
            .y(sh - i32::from(geo.height)),
    )
    .unwrap();
    conn.set_input_focus(x11rb::protocol::xproto::InputFocus::PARENT, run_win, x11rb::CURRENT_TIME)
        .unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let missing = "zzqx-no-such-program";
    assert_eq!(ask_sock(&sock, &format!("SET_TEXT {missing}")).unwrap(), "OK");
    xtest_key(&conn, 0xff0d); // Return
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(state(&sock)["error_open"], json!(true));
    let tree = conn.query_tree(root).unwrap().reply().unwrap();
    let err_win = tree
        .children
        .into_iter()
        .find(|&w| {
            conn.get_property(false, w, x11rb::protocol::xproto::AtomEnum::WM_NAME, x11rb::protocol::xproto::AtomEnum::STRING, 0, 64)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|rep| rep.value == missing.as_bytes())
        })
        .expect("error box window");
    let eg = conn.get_geometry(err_win).unwrap().reply().unwrap();
    let (ex, ey) = (i32::from(eg.x), i32::from(eg.y));
    assert!(ex >= 0 && ey >= 0, "error box off the top-left: {eg:?}");
    assert!(ex + i32::from(eg.width) <= sw, "error box off the right edge: {eg:?}");
    assert!(ey + i32::from(eg.height) <= sh, "error box off the bottom edge: {eg:?}");
    xtest_key(&conn, 0xff1b); // Escape closes the error box only
    std::thread::sleep(Duration::from_millis(80));
    let st = state(&sock);
    assert_eq!(st["error_open"], json!(false), "{st}");
    let _ = ask_sock(&sock, "QUIT");
}

fn xtest_ctrl_key(conn: &RustConnection, keysym: u32) {
    let (ctrl_kc, _) = keysym_to_keycode(conn, 0xffe3); // Control_L
    let (kc, _) = keysym_to_keycode(conn, keysym);
    conn.xtest_fake_input(2, ctrl_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.xtest_fake_input(2, kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, ctrl_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(20));
}

#[test]
fn test_live_fuzzy_dropdown_tab_and_ctrl_enter_admin_dry_run() {
    use std::os::unix::fs::PermissionsExt;
    let xvfb = XvfbGuard::start();
    let env = TempEnv::new("admin");
    fs::write(
        env.cfg.join("nfua/run/history.json"),
        json!({"items": ["notepad"]}).to_string(),
    )
    .unwrap();
    let bin = env.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let tool = bin.join("zqtoolx");
    fs::write(&tool, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let log = env.root.join("launch.jsonl");
    let sock = env.rt.join("run-admin.sock");
    let sys_path = std::env::var("PATH").unwrap_or_default();
    let ch = env
        .cmd(Some(&xvfb.disp))
        .env("PATH", format!("{}:{sys_path}", bin.display()))
        .env("NFUA_RUN_DRYRUN", &log)
        .args(["--standalone", "--dry-run", "--test-sock", sock.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut guard = ChildGuard(Some(ch));
    wait_sock(&sock);
    let (conn, _screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();

    // Typing opens the live fuzzy dropdown (PATH indexed lazily on this first keystroke).
    xtest_type_ascii(&conn, "zqto");
    std::thread::sleep(Duration::from_millis(120));
    let st = state(&sock);
    assert_eq!(st["suggest_open"], json!(true), "{st}");

    // Tab completes the top suggestion and closes the dropdown.
    xtest_key(&conn, 0xff09);
    std::thread::sleep(Duration::from_millis(60));
    let st = state(&sock);
    assert_eq!(st["text"], json!("zqtoolx"), "{st}");
    assert_eq!(st["suggest_open"], json!(false), "{st}");

    // Ctrl+Enter runs it elevated: the dry-run log records a pkexec argv, nothing is spawned.
    xtest_ctrl_key(&conn, 0xff0d);
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl && guard.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let status = guard.0.as_mut().unwrap().try_wait().unwrap();
    assert!(status.is_some_and(|s| s.success()), "Run box should close after Ctrl+Enter");
    guard.0 = None;
    let line = fs::read_to_string(&log).expect("dry-run launch log");
    let rec: Value = serde_json::from_str(line.lines().last().unwrap()).unwrap();
    let argv: Vec<String> = serde_json::from_value(rec["argv"].clone()).unwrap();
    assert_eq!(argv[0], "pkexec", "{argv:?}");
    assert!(argv.iter().any(|a| a.ends_with("zqtoolx")), "{argv:?}");
    // Verify SHOT & SET_TEXT are rejected when NFUA_RUN_TEST is NOT enabled
    let sock_prod = env.rt.join("run-prod-mode.sock");
    let ch_prod = Command::new("prlimit")
        .arg("--core=1:1")
        .arg(bin_path())
        .env("HOME", &env.home)
        .env("XDG_CONFIG_HOME", &env.cfg)
        .env("XDG_DATA_HOME", env.home.join(".local/share"))
        .env("XDG_CACHE_HOME", &env.cache)
        .env("XDG_RUNTIME_DIR", &env.rt)
        .env("NFUA_RUN_DRYRUN", "1")
        .env("NFUA_RUN_NO_PORTAL", "1")
        .env_remove("NFUA_RUN_TEST")
        .env("DISPLAY", &xvfb.disp)
        .args(["--standalone", "--dry-run", "--test-sock", sock_prod.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _guard_prod = ChildGuard(Some(ch_prod));
    wait_sock(&sock_prod);
    let shot_attempt = env.root.join("blocked-shot.png");
    assert_eq!(ask_sock(&sock_prod, &format!("SHOT {}", shot_attempt.display())).unwrap(), "ERR test mode only");
    assert_eq!(ask_sock(&sock_prod, "SET_TEXT blocked").unwrap(), "ERR test mode only");
    assert!(!shot_attempt.exists());
    let _ = ask_sock(&sock_prod, "QUIT");
}
