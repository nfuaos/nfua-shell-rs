//! End-to-end integration + live X11 `xtest` tests for `nfua-polkit-agent-rs`.
//!
//! Strictly isolated on private `Xvfb :345..:349` and private `dbus-daemon` (never touches `:0`
//! or the host system PolicyKit authority). All child processes are reaped via RAII `Drop` guards.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;

const OBJECT_PATH: &str = "/org/nfua/PolicyKit1/AuthenticationAgent";

struct ProcGuard(Option<Child>);
impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let pid = c.id() as libc::pid_t;
            if pid > 0 {
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
            let dl = Instant::now() + Duration::from_millis(800);
            while Instant::now() < dl {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(Duration::from_millis(15));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct XvfbGuard {
    display: u32,
    proc: ProcGuard,
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        drop(self.proc.0.take().map(|c| ProcGuard(Some(c))));
        let _ = fs::remove_file(format!("/tmp/.X{}-lock", self.display));
        let _ = fs::remove_file(format!("/tmp/.X11-unix/X{}", self.display));
    }
}

struct DirGuard(PathBuf);
impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

static DISPLAY_LOCK: Mutex<()> = Mutex::new(());

fn stale_lock_clean(d: u32) {
    let lock = PathBuf::from(format!("/tmp/.X{d}-lock"));
    if let Ok(txt) = fs::read_to_string(&lock) {
        if let Ok(pid) = txt.trim().parse::<libc::pid_t>() {
            // SAFETY: `kill(pid, 0)` only probes process existence.
            let alive = unsafe { libc::kill(pid, 0) == 0 };
            if !alive {
                let _ = fs::remove_file(&lock);
                let _ = fs::remove_file(format!("/tmp/.X11-unix/X{d}"));
            }
        }
    }
}

fn start_xvfb() -> (u32, String, XvfbGuard) {
    for d in 345..=349 {
        stale_lock_clean(d);
        if PathBuf::from(format!("/tmp/.X{d}-lock")).exists()
            || PathBuf::from(format!("/tmp/.X11-unix/X{d}")).exists()
        {
            continue;
        }
        let disp = format!(":{d}");
        let child = Command::new("Xvfb")
            .args([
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
        let guard = XvfbGuard {
            display: d,
            proc: ProcGuard(Some(child)),
        };
        let xsock = PathBuf::from(format!("/tmp/.X11-unix/X{d}"));
        let t0 = Instant::now();
        while !xsock.exists() && t0.elapsed() < Duration::from_secs(4) {
            thread::sleep(Duration::from_millis(20));
        }
        if xsock.exists() {
            return (d, disp, guard);
        }
    }
    panic!("no free Xvfb display in :345..:349");
}

fn find_client_window(conn: &RustConnection, root: u32) -> Option<(u32, i16, i16, u16, u16)> {
    let tree = conn.query_tree(root).ok()?.reply().ok()?;
    for &w in tree.children.iter().rev() {
        let Ok(Ok(attr)) = conn.get_window_attributes(w).map(|c| c.reply()) else {
            continue;
        };
        if attr.map_state != x11rb::protocol::xproto::MapState::VIEWABLE {
            continue;
        }
        let Ok(Ok(geom)) = conn.get_geometry(w).map(|c| c.reply()) else {
            continue;
        };
        if geom.width >= 400 && geom.height >= 200 {
            return Some((w, geom.x, geom.y, geom.width, geom.height));
        }
    }
    None
}

fn xtest_click(conn: &RustConnection, root_x: i16, root_y: i16) {
    let _ = xtest::fake_input(conn, 6, 0, 0, 0, root_x, root_y, 0); // MotionNotify
    let _ = conn.flush();
    thread::sleep(Duration::from_millis(25));
    let _ = xtest::fake_input(conn, 4, 1, 0, 0, root_x, root_y, 0); // ButtonPress 1
    let _ = conn.flush();
    thread::sleep(Duration::from_millis(25));
    let _ = xtest::fake_input(conn, 5, 1, 0, 0, root_x, root_y, 0); // ButtonRelease 1
    let _ = conn.flush();
    thread::sleep(Duration::from_millis(45));
}

fn keycode_for_keysym(conn: &RustConnection, target: u32) -> Option<(u8, bool)> {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let rep = conn.get_keyboard_mapping(min_kc, count).ok()?.reply().ok()?;
    let per = rep.keysyms_per_keycode as usize;
    if per == 0 {
        return None;
    }
    for i in 0..count as usize {
        let kc = min_kc + i as u8;
        let base = i * per;
        if rep.keysyms.get(base).copied() == Some(target) {
            return Some((kc, false));
        }
        if per > 1 && rep.keysyms.get(base + 1).copied() == Some(target) {
            return Some((kc, true));
        }
    }
    None
}

fn xtest_tap_keysym(conn: &RustConnection, ks: u32) {
    let Some((kc, shifted)) = keycode_for_keysym(conn, ks) else {
        panic!("keysym 0x{ks:x} not found in keymap");
    };
    let shift_kc = if shifted {
        keycode_for_keysym(conn, 0xffe1).map(|(c, _)| c)
    } else {
        None
    };
    if let Some(sk) = shift_kc {
        let _ = xtest::fake_input(conn, 2, sk, 0, 0, 0, 0, 0);
    }
    let _ = xtest::fake_input(conn, 2, kc, 0, 0, 0, 0, 0); // KeyPress
    let _ = xtest::fake_input(conn, 3, kc, 0, 0, 0, 0, 0); // KeyRelease
    if let Some(sk) = shift_kc {
        let _ = xtest::fake_input(conn, 3, sk, 0, 0, 0, 0, 0);
    }
    let _ = conn.flush();
    thread::sleep(Duration::from_millis(18));
}

fn xtest_type_ascii(conn: &RustConnection, text: &str) {
    for ch in text.chars() {
        xtest_tap_keysym(conn, ch as u32);
    }
}

fn ask_state(sock: &Path) -> Value {
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        if let AskResult::Reply(r) = ipc::ask(sock, "STATE", Duration::from_millis(300)) {
            if let Ok(v) = serde_json::from_str::<Value>(&r) {
                return v;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("failed to fetch STATE from {}", sock.display());
}

fn setup_fake_home(tmp: &Path, theme: &str) -> (PathBuf, PathBuf, PathBuf) {
    let home = tmp.join("home");
    let cfg = home.join(".config");
    let rt = tmp.join("rt");
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        format!(r##"{{"shell":"{theme}","apps":"{theme}","accent":"#0078d7"}}"##),
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
    fs::write(cfg.join("nfua/shell/font-roles.json"), r#"{"ui":"Arial"}"#).unwrap();
    (home, cfg, rt)
}

#[test]
fn test_live_x11_xtest_preview_interactive_controls() {
    let _guard = DISPLAY_LOCK.lock().unwrap();
    let (_d, disp, _xvfb) = start_xvfb();
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-polkit-xtest-{}", std::process::id()));
    let _dir = DirGuard(tmp.clone());
    let (home, cfg, rt) = setup_fake_home(&tmp, "dark");

    // Configure dual layout (us,ua) on private Xvfb so kbdPill cycling works live!
    let _ = Command::new("setxkbmap")
        .args(["-display", &disp, "-layout", "us,ua"])
        .status();

    let sock = rt.join("preview.sock");
    let shot = tmp.join("preview_live.png");
    let bin = env!("CARGO_BIN_EXE_nfua-polkit-agent-rs");
    let mut proc = ProcGuard(Some(
        Command::new(bin)
            .args([
                "--preview",
                "--multi-user",
                "--test-sock",
                sock.to_str().unwrap(),
            ])
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_LOCALE", "en")
            .env("LANG", "C.UTF-8")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn preview"),
    ));

    // Wait for test socket & mapped X11 window
    let st0 = ask_state(&sock);
    assert_eq!(st0["details_open"], false);
    assert_eq!(st0["revealed"], false);
    assert_eq!(st0["pass_len"], 0);
    assert_eq!(st0["selected_identity"], 0);
    assert_eq!(st0["kbd_label"], "EN");
    assert_eq!(st0["width_px"], 840);
    let h0 = st0["height_px"].as_u64().unwrap();

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb");
    let root = conn.setup().roots[screen_num].root;
    let t0 = Instant::now();
    let win_geom = loop {
        if let Some(g) = find_client_window(&conn, root) {
            break g;
        }
        assert!(t0.elapsed() < Duration::from_secs(3), "preview window not mapped");
        thread::sleep(Duration::from_millis(20));
    };
    let (win, wx, wy, _, _) = win_geom;
    let _ = conn.set_input_focus(
        x11rb::protocol::xproto::InputFocus::POINTER_ROOT,
        win,
        x11rb::CURRENT_TIME,
    );
    let _ = conn.flush();
    thread::sleep(Duration::from_millis(40));

    // 1. Click Details toggle -> expands pane and grows window height
    let dcx = wx + st0["rects"]["details_btn"]["cx"].as_i64().unwrap() as i16;
    let dcy = wy + st0["rects"]["details_btn"]["cy"].as_i64().unwrap() as i16;
    xtest_click(&conn, dcx, dcy);
    let st1 = ask_state(&sock);
    assert_eq!(st1["details_open"], true, "Details button must expand pane");
    assert!(
        st1["height_px"].as_u64().unwrap() > h0 + 60,
        "Dialog height must grow when Details expands"
    );

    // 2. Click password input & type secret via real X11 keystrokes
    let (wx, wy) = find_client_window(&conn, root).map(|g| (g.1, g.2)).unwrap();
    let pcx = wx + st1["rects"]["password_field"]["cx"].as_i64().unwrap() as i16;
    let pcy = wy + st1["rects"]["password_field"]["cy"].as_i64().unwrap() as i16;
    xtest_click(&conn, pcx, pcy);
    xtest_type_ascii(&conn, "sec123");
    let st2 = ask_state(&sock);
    assert_eq!(st2["pass_len"], 6, "Typed 6 password characters via xtest");
    assert!(
        !st2.to_string().contains("sec123"),
        "STATE JSON must never leak secret password"
    );

    // 3. Click Eye button -> reveals password, click again -> masks password
    let ecx = wx + st2["rects"]["eye_btn"]["cx"].as_i64().unwrap() as i16;
    let ecy = wy + st2["rects"]["eye_btn"]["cy"].as_i64().unwrap() as i16;
    xtest_click(&conn, ecx, ecy);
    let st3 = ask_state(&sock);
    assert_eq!(st3["revealed"], true, "Eye button must reveal password");
    xtest_click(&conn, ecx, ecy);
    let st4 = ask_state(&sock);
    assert_eq!(st4["revealed"], false, "Second click on eye button masks again");

    // 4. Click keyboard layout pill -> switches EN -> UA -> EN
    let kcx = wx + st4["rects"]["kbd_pill"]["cx"].as_i64().unwrap() as i16;
    let kcy = wy + st4["rects"]["kbd_pill"]["cy"].as_i64().unwrap() as i16;
    xtest_click(&conn, kcx, kcy);
    let st5 = ask_state(&sock);
    assert_eq!(st5["kbd_label"], "UA", "Clicking kbdPill cycles EN -> UA");
    xtest_click(&conn, kcx, kcy);
    let st6 = ask_state(&sock);
    assert_eq!(st6["kbd_label"], "EN", "Clicking kbdPill again cycles UA -> EN");

    // 5. Identity dropdown selection (when multiple identities exist)
    if st6["identity_count"].as_u64().unwrap() > 1 {
        let icx = wx + st6["rects"]["identity_combo"]["cx"].as_i64().unwrap() as i16;
        let icy = wy + st6["rects"]["identity_combo"]["cy"].as_i64().unwrap() as i16;
        xtest_click(&conn, icx, icy);
        let st_open = ask_state(&sock);
        assert_eq!(st_open["dropdown_open"], true, "Identity combo opens dropdown");
        let opt1 = &st_open["rects"]["dropdown_rows"][1];
        let o1x = wx + opt1["cx"].as_i64().unwrap() as i16;
        let o1y = wy + opt1["cy"].as_i64().unwrap() as i16;
        xtest_click(&conn, o1x, o1y);
        let st_sel = ask_state(&sock);
        assert_eq!(st_sel["dropdown_open"], false);
        assert_eq!(st_sel["selected_identity"], 1);
        assert_eq!(st_sel["selected_username"], "root");
        assert_eq!(
            st_sel["pass_len"], 0,
            "Switching account must drop the password typed for the previous account"
        );
    }

    // 6. Real Caps Lock toggle via X11 xtest (0xffe5 = XK_Caps_Lock) + take screenshot
    xtest_tap_keysym(&conn, 0xffe5);
    thread::sleep(Duration::from_millis(60));
    let st_caps = ask_state(&sock);
    assert_eq!(st_caps["caps_on"], true, "Real Caps Lock key must activate Caps Lock warning");
    assert!(matches!(
        ipc::ask(&sock, &format!("SHOT {}", shot.display()), Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    assert!(shot.is_file() && fs::metadata(&shot).unwrap().len() > 2000);
    // Turn Caps Lock back off
    xtest_tap_keysym(&conn, 0xffe5);
    thread::sleep(Duration::from_millis(60));
    let st_caps_off = ask_state(&sock);
    assert_eq!(st_caps_off["caps_on"], false, "Second Caps Lock tap must clear Caps Lock warning");

    // 7. Click Approve in preview mode -> clears & zeroizes password, shows preview banner
    // Wait for SUBMIT_ARM_DELAY (400ms) since window map so the arming guard permits submission.
    if let Some(rem) = Duration::from_millis(450).checked_sub(t0.elapsed()) {
        thread::sleep(rem);
    }
    let (wx, wy) = find_client_window(&conn, root).map(|g| (g.1, g.2)).unwrap();
    let acx = wx + st_caps_off["rects"]["approve_btn"]["cx"].as_i64().unwrap() as i16;
    let acy = wy + st_caps_off["rects"]["approve_btn"]["cy"].as_i64().unwrap() as i16;
    xtest_click(&conn, acx, acy);
    let st_ok = ask_state(&sock);
    assert_eq!(st_ok["pass_len"], 0, "Preview Approve wipes password field");
    assert!(
        st_ok["info_text"]
            .as_str()
            .unwrap_or("")
            .contains("Preview mode"),
        "Preview Approve shows info banner"
    );

    // 7b. HIGH-1: FocusOut drops input_focused and ignores typed keys until focus returns
    let _ = conn.set_input_focus(
        x11rb::protocol::xproto::InputFocus::POINTER_ROOT,
        root,
        x11rb::CURRENT_TIME,
    );
    let _ = conn.flush();
    thread::sleep(Duration::from_millis(60));
    let st_unfocused = ask_state(&sock);
    assert_eq!(st_unfocused["has_x_focus"], false);
    assert_eq!(st_unfocused["input_focused"], false);
    xtest_type_ascii(&conn, "abc");
    assert_eq!(ask_state(&sock)["pass_len"], 0, "Unfocused dialog must ignore typed chars");
    let _ = conn.set_input_focus(
        x11rb::protocol::xproto::InputFocus::POINTER_ROOT,
        win,
        x11rb::CURRENT_TIME,
    );
    let _ = conn.flush();
    thread::sleep(Duration::from_millis(60));
    assert_eq!(ask_state(&sock)["has_x_focus"], true);

    // 8. Press Escape -> exits cleanly with exit code 0
    xtest_tap_keysym(&conn, 0xff1b);
    let mut child = proc.0.take().unwrap();
    let dl = Instant::now() + Duration::from_secs(3);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < dl, "Escape did not close preview dialog");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "Preview dialog exited cleanly on Escape");
}

#[test]
fn test_live_layout_list_reloads_after_keymap_change() {
    // Regression: the layout list was read only when the dialog opened, so after a keymap
    // change to `us,ua` while it was open the layout pill stayed on EN and could not switch.
    if Command::new("setxkbmap").arg("-version").output().is_err() {
        eprintln!("setxkbmap not installed: skipping");
        return;
    }
    let _guard = DISPLAY_LOCK.lock().unwrap();
    let (_d, disp, _xvfb) = start_xvfb();
    let tmp = std::env::temp_dir().join(format!("nfua-polkit-kbdreload-{}", std::process::id()));
    let _dir = DirGuard(tmp.clone());
    let (home, cfg, rt) = setup_fake_home(&tmp, "dark");
    let set_layout = |layout: &str| {
        let ok = Command::new("setxkbmap")
            .args(["-display", &disp, "-layout", layout])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "setxkbmap {layout} failed");
    };
    set_layout("us");

    let sock = rt.join("kbd.sock");
    let bin = env!("CARGO_BIN_EXE_nfua-polkit-agent-rs");
    let _proc = ProcGuard(Some(
        Command::new(bin)
            .args(["--preview", "--test-sock", sock.to_str().unwrap()])
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn preview"),
    ));
    let st0 = ask_state(&sock);
    assert_eq!(st0["kbd_label"], "EN");

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb");
    let root = conn.setup().roots[screen_num].root;
    let t0 = Instant::now();
    let (_, wx, wy, _, _) = loop {
        if let Some(g) = find_client_window(&conn, root) {
            break g;
        }
        assert!(t0.elapsed() < Duration::from_secs(3), "preview window not mapped");
        thread::sleep(Duration::from_millis(20));
    };
    let kcx = wx + st0["rects"]["kbd_pill"]["cx"].as_i64().unwrap() as i16;
    let kcy = wy + st0["rects"]["kbd_pill"]["cy"].as_i64().unwrap() as i16;

    // Single layout: the pill has nothing to cycle to.
    xtest_click(&conn, kcx, kcy);
    assert_eq!(ask_state(&sock)["kbd_label"], "EN");

    // Add a second layout while the dialog is open, then the pill must switch to it.
    set_layout("us,ua");
    thread::sleep(Duration::from_millis(250));
    let dl = Instant::now() + Duration::from_secs(3);
    loop {
        xtest_click(&conn, kcx, kcy);
        if ask_state(&sock)["kbd_label"] == "UA" {
            break;
        }
        assert!(Instant::now() < dl, "layout pill never switched to UA after keymap change");
        thread::sleep(Duration::from_millis(100));
    }
    assert!(matches!(
        ipc::ask(&sock, "QUIT", Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
}

#[test]
fn test_daemon_isolated_dbus_helper_auth_cancel_and_shm_drop() {
    let _guard = DISPLAY_LOCK.lock().unwrap();
    let (_d, disp, _xvfb) = start_xvfb();
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-polkit-e2e-{}", std::process::id()));
    let _dir = DirGuard(tmp.clone());
    let (home, cfg, rt) = setup_fake_home(&tmp, "dark");

    // Private isolated session dbus-daemon (NEVER touches host system polkit!)
    let bus_sock = rt.join("bus");
    let bus_addr = format!("unix:path={}", bus_sock.display());
    let _dbus = ProcGuard(Some(
        Command::new("dbus-daemon")
            .args([
                "--session",
                &format!("--address={bus_addr}"),
                "--nofork",
                "--nopidfile",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dbus-daemon"),
    ));
    let t0 = Instant::now();
    while !bus_sock.exists() && t0.elapsed() < Duration::from_secs(4) {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(bus_sock.exists());

    // Write stand-in polkit-agent-helper-1 script (password + 2FA + zero secret logging)
    let helper_log = tmp.join("helper.log");
    let fake_helper = tmp.join("fake_helper.py");
    fs::write(
        &fake_helper,
        r#"#!/usr/bin/env python3
import os, sys
user = sys.argv[1] if len(sys.argv) > 1 else ""
cookie = sys.stdin.readline().rstrip("\r\n")
logp = os.environ.get("FAKE_HELPER_LOG")
if logp:
    with open(logp, "a") as f:
        f.write(f"start:{user}:{cookie}\n")
sys.stdout.write("PAM_PROMPT_ECHO_OFF Password:\n")
sys.stdout.flush()
pw = sys.stdin.readline().rstrip("\r\n")
if pw == "goodpass":
    sys.stdout.write("SUCCESS\n")
    sys.stdout.flush()
    sys.exit(0)
sys.stdout.write("PAM_ERROR_MSG Incorrect test password.\nFAILURE\n")
sys.stdout.flush()
sys.exit(1)
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_helper).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_helper, perms).unwrap();

    let sock = rt.join("polkit.sock");
    let bin = env!("CARGO_BIN_EXE_nfua-polkit-agent-rs");
    let mut daemon = ProcGuard(Some(
        Command::new(bin)
            .args(["--daemon", "--standalone"])
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_LOCALE", "en")
            .env("LANG", "C.UTF-8")
            .env("NFUA_POLKIT_AGENT_SERVER", &sock)
            .env("NFUA_POLKIT_TEST", "1")
            .env("NFUA_POLKIT_USE_SESSION_BUS", "1")
            .env("NFUA_POLKIT_HELPER_PATH", &fake_helper)
            .env("FAKE_HELPER_LOG", &helper_log)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn polkit daemon"),
    ));

    // Wait for dbus_ready and verify idle shm_bytes == 0!
    let t0 = Instant::now();
    let mut ready = false;
    while t0.elapsed() < Duration::from_secs(4) {
        if let AskResult::Reply(st) = ipc::ask(&sock, "STATUS", Duration::from_millis(200)) {
            if let Ok(j) = serde_json::from_str::<Value>(&st) {
                if j["dbus_ready"] == true {
                    assert_eq!(j["shm_bytes"], 0, "Idle daemon must have 0 SHM bytes");
                    assert_eq!(j["object_path"], OBJECT_PATH);
                    assert_eq!(j["tray_icon"], false);
                    ready = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(ready, "polkit daemon dbus not ready");

    // 1. Trigger async BeginAuthentication (blocks on D-Bus until user authenticates!)
    let call1 = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "io.github.nfuaos.PolkitAgentTest",
            "--object-path",
            OBJECT_PATH,
            "--method",
            "org.freedesktop.PolicyKit1.AuthenticationAgent.BeginAuthentication",
            "io.github.nfuaos.firewall.apply",
            "Authentication is required to update firewall rules",
            "nfua-firewall",
            "{}",
            "cookie-auth-1",
            "[('unix-user', {'uid': <uint32 1000>})]",
        ])
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gdbus BeginAuthentication #1");

    // Wait until dialog becomes visible
    let t0 = Instant::now();
    let mut visible = false;
    while t0.elapsed() < Duration::from_secs(3) {
        if let AskResult::Reply(st) = ipc::ask(&sock, "STATUS", Duration::from_millis(200)) {
            if let Ok(j) = serde_json::from_str::<Value>(&st) {
                if j["visible"] == true {
                    visible = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(visible, "polkit dialog did not become visible for call1");

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb");
    let root = conn.setup().roots[screen_num].root;
    let t0 = Instant::now();
    let win = loop {
        if let Some((w, _, _, _, _)) = find_client_window(&conn, root) {
            break w;
        }
        assert!(t0.elapsed() < Duration::from_secs(3), "dialog X11 window not found for call1");
        thread::sleep(Duration::from_millis(20));
    };
    let _ = conn.set_input_focus(
        x11rb::protocol::xproto::InputFocus::POINTER_ROOT,
        win,
        x11rb::CURRENT_TIME,
    );
    let _ = conn.flush();
    thread::sleep(Duration::from_millis(30));

    // MED-2: Wait out 400 ms arming delay, verify empty Enter when hidden is refused, then test wrong/good password!
    xtest_tap_keysym(&conn, 0xff0d); // too early (<400ms): ignored!
    thread::sleep(Duration::from_millis(420));
    xtest_tap_keysym(&conn, 0xff0d); // empty hidden password: refused locally!
    let st_empty = ask_state(&sock);
    assert!(
        !st_empty["error_text"].as_str().unwrap_or("").is_empty(),
        "Empty hidden password must be refused locally"
    );

    // Type WRONG password + Enter -> stays open and shows PAM error!
    xtest_type_ascii(&conn, "wrongpw");
    xtest_tap_keysym(&conn, 0xff0d);
    let t0 = Instant::now();
    let mut saw_err = false;
    while t0.elapsed() < Duration::from_secs(3) {
        let st = ask_state(&sock);
        if st["error_text"]
            .as_str()
            .unwrap_or("")
            .contains("Incorrect test password")
        {
            saw_err = true;
            assert_eq!(st["pass_len"], 0, "Wrong password cleared immediately");
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_err, "Dialog must display PAM_ERROR_MSG on failure");

    // Now type CORRECT password + Enter -> helper returns SUCCESS -> D-Bus call finishes Ok(())!
    xtest_type_ascii(&conn, "goodpass");
    xtest_tap_keysym(&conn, 0xff0d);
    let out1 = call1.wait_with_output().expect("wait gdbus #1");
    assert!(
        out1.status.success(),
        "BeginAuthentication must return Ok(()) after helper SUCCESS: {}",
        String::from_utf8_lossy(&out1.stderr)
    );

    // Verify dialog closed and SHM dropped to 0!
    let t0 = Instant::now();
    let mut shm_dropped = false;
    while t0.elapsed() < Duration::from_secs(2) {
        if let AskResult::Reply(st) = ipc::ask(&sock, "STATUS", Duration::from_millis(200)) {
            if let Ok(j) = serde_json::from_str::<Value>(&st) {
                if j["visible"] == false && j["shm_bytes"] == 0 {
                    shm_dropped = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(shm_dropped, "Daemon must close dialog and drop SHM to 0 after auth");

    // Verify helper log never contains passwords
    let log_text = fs::read_to_string(&helper_log).unwrap_or_default();
    assert!(!log_text.contains("goodpass"));
    assert!(!log_text.contains("wrongpw"));

    // 2. Trigger BeginAuthentication #2 and cancel via CancelAuthentication -> returns PolicyKit1.Error.Cancelled!
    let call2 = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "io.github.nfuaos.PolkitAgentTest",
            "--object-path",
            OBJECT_PATH,
            "--method",
            "org.freedesktop.PolicyKit1.AuthenticationAgent.BeginAuthentication",
            "io.github.nfuaos.diskmgmt.format",
            "Format disk /dev/sdb1",
            "drive-harddisk",
            "{}",
            "cookie-cancel-2",
            "[('unix-user', {'uid': <uint32 1000>})]",
        ])
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gdbus BeginAuthentication #2");

    let t0 = Instant::now();
    let mut visible2 = false;
    while t0.elapsed() < Duration::from_secs(3) {
        if let AskResult::Reply(st) = ipc::ask(&sock, "STATUS", Duration::from_millis(200)) {
            if let Ok(j) = serde_json::from_str::<Value>(&st) {
                if j["visible"] == true {
                    visible2 = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(visible2, "polkit dialog did not become visible for call2");

    let cancel_st = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "io.github.nfuaos.PolkitAgentTest",
            "--object-path",
            OBJECT_PATH,
            "--method",
            "org.freedesktop.PolicyKit1.AuthenticationAgent.CancelAuthentication",
            "cookie-cancel-2",
        ])
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .status()
        .expect("gdbus CancelAuthentication");
    assert!(cancel_st.success());

    let out2 = call2.wait_with_output().expect("wait gdbus #2");
    assert!(!out2.status.success(), "Cancelled BeginAuthentication must return D-Bus error");
    let err2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        err2.contains("PolicyKit1.Error.Cancelled"),
        "Expected PolicyKit1.Error.Cancelled, got: {err2}"
    );

    // 3. Test CLI --status while running, then --quit
    let st_out = Command::new(bin)
        .args(["--status", "--json"])
        .env("NFUA_POLKIT_AGENT_SERVER", &sock)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .output()
        .expect("run --status");
    assert!(st_out.status.success());
    let st_json: Value = serde_json::from_slice(&st_out.stdout).expect("valid status json");
    assert_eq!(st_json["running"], true);
    assert_eq!(st_json["visible"], false);
    assert_eq!(st_json["shm_bytes"], 0);

    let q_st = Command::new(bin)
        .arg("--quit")
        .env("NFUA_POLKIT_AGENT_SERVER", &sock)
        .env("XDG_RUNTIME_DIR", &rt)
        .status()
        .expect("run --quit");
    assert!(q_st.success());
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
}

#[test]
fn test_helper_unix_socket_protocol_end_to_end() {
    let _guard = DISPLAY_LOCK.lock().unwrap();
    let (_d, disp, _xvfb) = start_xvfb();
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-polkit-sock-{}", std::process::id()));
    let _dir = DirGuard(tmp.clone());
    let (home, cfg, rt) = setup_fake_home(&tmp, "light");

    let helper_sock = rt.join("agent-helper.sock");
    let listener = UnixListener::bind(&helper_sock).expect("bind helper sock");
    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let seen_srv = Arc::clone(&seen);

    let srv_thread = thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let mut user = String::new();
        let mut cookie = String::new();
        let _ = reader.read_line(&mut user);
        let _ = reader.read_line(&mut cookie);
        seen_srv
            .lock()
            .unwrap()
            .push((user.trim().to_string(), cookie.trim().to_string()));
        let _ = writer.write_all(b"PAM_PROMPT_ECHO_OFF Password:\n");
        let _ = writer.flush();
        let mut pw = String::new();
        let _ = reader.read_line(&mut pw);
        if pw.trim() == "sockpw99" {
            let _ = writer.write_all(b"SUCCESS\n");
        } else {
            let _ = writer.write_all(b"PAM_ERROR_MSG Denied.\nFAILURE\n");
        }
        let _ = writer.flush();
    });

    let bus_sock = rt.join("bus");
    let bus_addr = format!("unix:path={}", bus_sock.display());
    let _dbus = ProcGuard(Some(
        Command::new("dbus-daemon")
            .args([
                "--session",
                &format!("--address={bus_addr}"),
                "--nofork",
                "--nopidfile",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dbus-daemon"),
    ));
    let t0 = Instant::now();
    while !bus_sock.exists() && t0.elapsed() < Duration::from_secs(4) {
        thread::sleep(Duration::from_millis(20));
    }

    let sock = rt.join("polkit.sock");
    let bin = env!("CARGO_BIN_EXE_nfua-polkit-agent-rs");
    let mut daemon = ProcGuard(Some(
        Command::new(bin)
            .args(["--daemon", "--standalone"])
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_LOCALE", "en")
            .env("LANG", "C.UTF-8")
            .env("NFUA_POLKIT_AGENT_SERVER", &sock)
            .env("NFUA_POLKIT_TEST", "1")
            .env("NFUA_POLKIT_USE_SESSION_BUS", "1")
            .env("NFUA_POLKIT_HELPER_SOCKET", &helper_sock)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn polkit daemon"),
    ));

    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(4) {
        if let AskResult::Reply(st) = ipc::ask(&sock, "STATUS", Duration::from_millis(200)) {
            if let Ok(j) = serde_json::from_str::<Value>(&st) {
                if j["dbus_ready"] == true {
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(25));
    }

    let call = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "io.github.nfuaos.PolkitAgentTest",
            "--object-path",
            OBJECT_PATH,
            "--method",
            "org.freedesktop.PolicyKit1.AuthenticationAgent.BeginAuthentication",
            "io.github.nfuaos.settings.apply",
            "Socket helper test",
            "",
            "{}",
            "sock-ck-1",
            "[('unix-user', {'uid': <uint32 1000>})]",
        ])
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gdbus");

    let t0 = Instant::now();
    let mut visible2 = false;
    while t0.elapsed() < Duration::from_secs(3) {
        if let AskResult::Reply(st) = ipc::ask(&sock, "STATUS", Duration::from_millis(200)) {
            if let Ok(j) = serde_json::from_str::<Value>(&st) {
                if j["visible"] == true {
                    visible2 = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(visible2, "polkit dialog did not become visible for call2");

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb");
    let root = conn.setup().roots[screen_num].root;
    let t0 = Instant::now();
    let win = loop {
        if let Some((w, _, _, _, _)) = find_client_window(&conn, root) {
            break w;
        }
        assert!(t0.elapsed() < Duration::from_secs(3), "dialog X11 window not found for socket helper test");
        thread::sleep(Duration::from_millis(20));
    };
    let _ = conn.set_input_focus(
        x11rb::protocol::xproto::InputFocus::POINTER_ROOT,
        win,
        x11rb::CURRENT_TIME,
    );
    let _ = conn.flush();
    thread::sleep(Duration::from_millis(420));

    xtest_type_ascii(&conn, "sockpw99");
    xtest_tap_keysym(&conn, 0xff0d);

    let out = call.wait_with_output().expect("wait gdbus");
    assert!(out.status.success(), "Socket helper auth must succeed");
    srv_thread.join().unwrap();
    let rec = seen.lock().unwrap();
    assert_eq!(rec.len(), 1);
    assert_eq!(rec[0].1, "sock-ck-1");

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
}

#[test]
fn test_cli_stopped_status_version_and_unknown_arg() {
    let bin = env!("CARGO_BIN_EXE_nfua-polkit-agent-rs");
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-polkit-cli-{}", std::process::id()));
    let _dir = DirGuard(tmp.clone());
    let (home, cfg, rt) = setup_fake_home(&tmp, "dark");

    let st = Command::new(bin)
        .args(["--status", "--json"])
        .env("NFUA_POLKIT_AGENT_SERVER", rt.join("missing.sock"))
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .output()
        .expect("run --status");
    assert!(st.status.success());
    let j: Value = serde_json::from_slice(&st.stdout).expect("valid stopped status json");
    assert_eq!(j["running"], false);
    assert_eq!(j["registered"], false);
    assert_eq!(j["object_path"], OBJECT_PATH);
    assert_eq!(j["tray_icon"], false);

    let ver = Command::new(bin).arg("--version").output().expect("--version");
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).contains("nfua-polkit-agent"));

    let bad = Command::new(bin).arg("--bogus-flag").output().expect("bogus");
    assert_eq!(bad.status.code(), Some(2));
}
