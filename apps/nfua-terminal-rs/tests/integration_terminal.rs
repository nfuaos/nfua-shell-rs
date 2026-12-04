use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nfua_common_rs::shm_surface::{
    PhysicalKeys, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT,
};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageData, ClientMessageEvent, ConfigureWindowAux, ConnectionExt,
    CreateWindowAux, EventMask, GrabMode, GrabStatus, InputFocus, PropMode, WindowClass,
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, CLIENT_MESSAGE_EVENT, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

// Serialize Xvfb tests so they never race for the same display slot in :180..:184.
static XVFB_LOCK: Mutex<()> = Mutex::new(());

struct ProcGuard(Option<Child>);
impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct TmpDirGuard(PathBuf);
impl Drop for TmpDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct XvfbGuard {
    disp_n: u32,
    child: Option<Child>,
}
impl Drop for XvfbGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let pid = c.id() as libc::pid_t;
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let dl = Instant::now() + Duration::from_millis(500);
            let mut exited = false;
            while Instant::now() < dl {
                if let Ok(Some(_)) = c.try_wait() {
                    exited = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            if !exited {
                let _ = c.kill();
                let _ = c.wait();
            }
            let _ = fs::remove_file(format!("/tmp/.X{}-lock", self.disp_n));
            let _ = fs::remove_file(format!("/tmp/.X11-unix/X{}", self.disp_n));
        }
    }
}

fn display_in_use(d: u32) -> bool {
    let lock = PathBuf::from(format!("/tmp/.X{d}-lock"));
    let sock = PathBuf::from(format!("/tmp/.X11-unix/X{d}"));
    if let Ok(raw) = fs::read_to_string(&lock) {
        if let Ok(pid) = raw.trim().parse::<libc::pid_t>() {
            if pid > 0 && unsafe { libc::kill(pid, 0) } == 0 {
                return true;
            }
        }
        // Stale lock from dead Xvfb inside our dedicated :180..:184 slice
        let _ = fs::remove_file(&lock);
        let _ = fs::remove_file(&sock);
        return false;
    }
    if sock.exists() {
        // Socket without lock: check if live
        if UnixStream::connect(&sock).is_ok() {
            return true;
        }
        let _ = fs::remove_file(&sock);
    }
    false
}

fn free_display(preferred: Option<u32>) -> u32 {
    if let Some(d) = preferred {
        if (180..=184).contains(&d) && !display_in_use(d) {
            return d;
        }
    }
    for d in 180..=184 {
        if !display_in_use(d) {
            return d;
        }
    }
    panic!("no free Xvfb display in :180..:184");
}

fn spawn_xvfb() -> (u32, String, XvfbGuard) {
    spawn_xvfb_on(None)
}

fn spawn_xvfb_on(preferred: Option<u32>) -> (u32, String, XvfbGuard) {
    let disp_n = free_display(preferred);
    let disp = format!(":{disp_n}");
    let xvfb = XvfbGuard {
        disp_n,
        child: Some(
            Command::new("Xvfb")
                .args([
                    &disp,
                    "-screen",
                    "0",
                    "3840x2160x24",
                    "-dpi",
                    "192",
                    "-nolisten",
                    "tcp",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn Xvfb"),
        ),
    };
    let xsock = PathBuf::from(format!("/tmp/.X11-unix/X{disp_n}"));
    let t0 = Instant::now();
    while !xsock.exists() && t0.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(xsock.exists(), "Xvfb socket did not appear for {disp}");
    (disp_n, disp, xvfb)
}

fn ask_sock(sock: &Path, line: &str) -> String {
    let mut stream = UnixStream::connect(sock).expect("connect ipc sock");
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    stream
        .write_all(format!("{line}\n").as_bytes())
        .expect("write ipc");
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    buf.truncate(pos);
                    break;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn wait_for_pong(sock: &Path) {
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if sock.exists() {
            if let Ok(mut s) = UnixStream::connect(sock) {
                let _ = s.set_read_timeout(Some(Duration::from_millis(400)));
                if s.write_all(b"PING\n").is_ok() {
                    let mut b = [0u8; 16];
                    if let Ok(n) = s.read(&mut b) {
                        if String::from_utf8_lossy(&b[..n]).trim() == "PONG" {
                            return;
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("terminal IPC socket did not answer PONG: {}", sock.display());
}

fn xtest_move(conn: &RustConnection, x: i16, y: i16) {
    let _ = conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, x11rb::NONE, x, y, 0);
    let _ = conn.flush();
}

fn xtest_click(conn: &RustConnection, btn: u8, x: i16, y: i16) {
    xtest_move(conn, x, y);
    std::thread::sleep(Duration::from_millis(15));
    let _ = conn.xtest_fake_input(BUTTON_PRESS_EVENT, btn, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(15));
    let _ = conn.xtest_fake_input(BUTTON_RELEASE_EVENT, btn, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
}

fn xtest_key(conn: &RustConnection, kc: u8) {
    let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
}

fn xtest_combo(conn: &RustConnection, mods: &[u8], kc: u8) {
    for &m in mods {
        let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, m, 0, x11rb::NONE, 0, 0, 0);
    }
    let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
    for &m in mods.iter().rev() {
        let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, m, 0, x11rb::NONE, 0, 0, 0);
    }
    let _ = conn.flush();
}

fn xtest_type_ascii(conn: &RustConnection, pkeys: &PhysicalKeys, text: &str) {
    let shift_kc = pkeys.code_for_keysym(0xffe1).expect("Shift_L keycode");
    for ch in text.chars() {
        let (need_shift, base_sym): (bool, u32) = match ch {
            'A'..='Z' => (true, ch.to_ascii_lowercase() as u32),
            '_' => (true, b'-' as u32),
            _ => (false, ch as u32),
        };
        if let Some(kc) = pkeys.code_for_keysym(base_sym) {
            if need_shift {
                xtest_combo(conn, &[shift_kc], kc);
            } else {
                xtest_key(conn, kc);
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    }
}

fn find_hit(sock: &Path, id: &str) -> (i16, i16) {
    let raw = ask_sock(sock, "HITS");
    let arr: Vec<serde_json::Value> = serde_json::from_str(&raw).expect("parse HITS json");
    for h in arr {
        if h["id"].as_str() == Some(id) {
            let x = h["x"].as_i64().unwrap() + h["w"].as_i64().unwrap() / 2;
            let y = h["y"].as_i64().unwrap() + h["h"].as_i64().unwrap() / 2;
            return (x as i16, y as i16);
        }
    }
    panic!("hit rect {id:?} not found in HITS: {raw}");
}

#[test]
fn test_terminal_pty_seq_100k_and_200_hidpi_shot() {
    let _guard = XVFB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bin = env!("CARGO_BIN_EXE_nfua-terminal-rs");

    // 1. Real PTY seq 1 100000 throughput test
    let out = Command::new("prlimit")
        .args(["--core=1:1", bin, "--bench-seq"])
        .output()
        .expect("run --bench-seq");
    assert!(out.status.success());
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(j["scrollback_lines"], 10000);
    assert_eq!(j["last_line"], "100000");
    assert!(j["seq_100k_ms"].as_f64().unwrap() < 2000.0);

    // 2. Offline CLI hooks contract parity
    let tmp = TmpDirGuard(
        std::env::temp_dir().join(format!("nfua-rust-lab-term-cli-{}", std::process::id())),
    );
    let cfg_dir = tmp.0.join(".config");
    let rt_dir = tmp.0.join("rt");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(&rt_dir).unwrap();

    let keys_out = Command::new("prlimit")
        .args(["--core=1:1", bin, "--keys", "--json"])
        .env("HOME", &tmp.0)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("XDG_RUNTIME_DIR", &rt_dir)
        .output()
        .expect("--keys --json");
    assert!(keys_out.status.success());
    let keys_json: serde_json::Value = serde_json::from_slice(&keys_out.stdout).expect("keys json");
    assert!(keys_json["mode"].is_object());
    assert!(keys_json["theme"].is_object());
    assert!(keys_json["suggestions"].is_object());

    let set_out = Command::new("prlimit")
        .args(["--core=1:1", bin, "--set", "theme", "light"])
        .env("HOME", &tmp.0)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("XDG_RUNTIME_DIR", &rt_dir)
        .output()
        .expect("--set theme light");
    assert!(set_out.status.success());

    let get_out = Command::new("prlimit")
        .args(["--core=1:1", bin, "--get", "theme"])
        .env("HOME", &tmp.0)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("XDG_RUNTIME_DIR", &rt_dir)
        .output()
        .expect("--get theme");
    assert!(get_out.status.success());
    let get_val: serde_json::Value = serde_json::from_slice(&get_out.stdout).expect("get json");
    assert_eq!(get_val, "light");

    // 3. Real Xvfb (:180..:184) 200% HiDPI render + TrueColor + Cyrillic + R26 ghost-text shot
    let (_disp_n, disp, _xvfb) = spawn_xvfb();
    let shot = tmp.0.join("term_light.png");
    let o2 = Command::new("prlimit")
        .args(["--core=1:1", bin, "--shot", &shot.display().to_string()])
        .env("DISPLAY", &disp)
        .env("HOME", &tmp.0)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("XDG_RUNTIME_DIR", &rt_dir)
        .env("QT_SCREEN_SCALE_FACTORS", "2")
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .output()
        .expect("run terminal --shot");
    assert!(o2.status.success(), "shot failed: {:?}", o2);
    assert!(shot.is_file() && fs::metadata(&shot).unwrap().len() > 4000);
}

#[test]
fn test_live_xtest_pty_selection_zero_flicker_tabs_theme_and_context_menu() {
    let _guard = XVFB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bin = env!("CARGO_BIN_EXE_nfua-terminal-rs");
    let (_disp_n, disp, _xvfb) = spawn_xvfb();

    let tmp = TmpDirGuard(
        std::env::temp_dir().join(format!("nfua-rust-lab-term-live-{}", std::process::id())),
    );
    let home = tmp.0.join("home");
    let cfg = home.join(".config");
    let rt = tmp.0.join("rt");
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(cfg.join("nfua/terminal")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
    // Disable cursor blink during test so repaint counter strictly tracks mouse/UI repaints!
    fs::write(
        cfg.join("nfua/terminal/settings.json"),
        r#"{"mode":"easy","theme":"dark","cursor_blink":false}"#,
    )
    .unwrap();

    let sock = rt.join("term-xtest.sock");
    let mut term = ProcGuard(Some(
        Command::new("prlimit")
            .args(["--core=1:1", bin, "--standalone"])
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("NFUA_TERMINAL_SERVER", &sock)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("SHELL", "/bin/bash")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-terminal-rs"),
    ));

    wait_for_pong(&sock);
    std::thread::sleep(Duration::from_millis(350));

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let st0: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st0["tabs"], 1);
    assert_eq!(st0["easy_mode"], true);
    assert_eq!(st0["dark"], true);

    let win = st0["win_id"].as_u64().unwrap() as u32;
    let geom = conn
        .translate_coordinates(win, conn.setup().roots[screen_num].root, 0, 0)
        .unwrap()
        .reply()
        .unwrap();
    let wx = geom.dst_x;
    let wy = geom.dst_y;

    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(80));

    let ctrl_kc = pkeys.code_for_keysym(0xffe3).expect("Control_L");
    let shift_kc = pkeys.code_for_keysym(0xffe1).expect("Shift_L");
    let ret_kc = pkeys.code_for_keysym(XK_RETURN).expect("Return");
    let esc_kc = pkeys.code_for_keysym(XK_ESCAPE).expect("Escape");
    let c_kc = pkeys.code_for_keysym(b'c' as u32).expect("c");
    let v_kc = pkeys.code_for_keysym(b'v' as u32).expect("v");
    let t_kc = pkeys.code_for_keysym(b't' as u32).expect("t");

    // ------------------------------------------------------------------
    // 1. Live bash PTY execution: clear; echo NFUA_OK_777
    // ------------------------------------------------------------------
    xtest_type_ascii(&conn, &pkeys, "clear; echo NFUA_OK_777");
    xtest_key(&conn, ret_kc);
    std::thread::sleep(Duration::from_millis(350));

    // Read grid geometry & check exact screen output by selecting line 0 (output of echo)
    let st1: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    let gx = st1["grid_x"].as_i64().unwrap() as i16;
    let gy = st1["grid_y"].as_i64().unwrap() as i16;
    let cw = st1["cell_w"].as_i64().unwrap() as i16;
    let ch = st1["cell_h"].as_i64().unwrap() as i16;

    // ------------------------------------------------------------------
    // 2. Drag-select exact cells ("NFUA_OK") + prove ZERO repaints within same cell!
    // ------------------------------------------------------------------
    let row0_y = wy + gy + ch / 2;
    let col0_x = wx + gx + cw / 2;
    let col6_x = wx + gx + 6 * cw + cw / 2;

    xtest_move(&conn, col0_x, row0_y);
    std::thread::sleep(Duration::from_millis(20));
    let _ = conn.xtest_fake_input(BUTTON_PRESS_EVENT, 1, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(20));
    xtest_move(&conn, col6_x, row0_y);
    std::thread::sleep(Duration::from_millis(80));

    let st_drag1: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(
        st_drag1["selected_text"].as_str().unwrap(),
        "NFUA_OK",
        "drag-select must highlight exact cells; status={st_drag1}"
    );
    let repaints_before_jitter = st_drag1["repaints"].as_u64().unwrap();

    // Move pointer 6 times INSIDE THE EXACT SAME CELL (col 6) while holding Button 1 -> MUST trigger 0 repaints!
    for dx in [1i16, 2, -1, 1, -2, 0] {
        xtest_move(&conn, col6_x + dx, row0_y);
        std::thread::sleep(Duration::from_millis(15));
    }
    let st_drag2: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    let repaints_after_jitter = st_drag2["repaints"].as_u64().unwrap();
    assert_eq!(
        repaints_after_jitter, repaints_before_jitter,
        "dragging within same cell must cause ZERO repaints (zero flicker!)"
    );
    let _ = conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(40));

    // ------------------------------------------------------------------
    // 3. Double-click selects entire word "NFUA_OK_777"
    // ------------------------------------------------------------------
    let word_x = wx + gx + 2 * cw + cw / 2;
    xtest_click(&conn, 1, word_x, row0_y);
    std::thread::sleep(Duration::from_millis(40));
    xtest_click(&conn, 1, word_x, row0_y);
    std::thread::sleep(Duration::from_millis(100));
    let st_dbl: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(
        st_dbl["selected_text"].as_str().unwrap(),
        "NFUA_OK_777",
        "double-click must select whole word"
    );

    // ------------------------------------------------------------------
    // 4. Easy Mode Notepad Ctrl+C (copy + clear selection) & Ctrl+V (paste into prompt!)
    // ------------------------------------------------------------------
    xtest_combo(&conn, &[ctrl_kc], c_kc);
    std::thread::sleep(Duration::from_millis(100));
    let st_cp: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(
        st_cp["selected_text"].as_str().unwrap(),
        "",
        "Easy Mode Ctrl+C must copy and clear selection"
    );

    xtest_combo(&conn, &[ctrl_kc], v_kc);
    std::thread::sleep(Duration::from_millis(200));
    let st_paste: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert!(
        st_paste["cur_line"]
            .as_str()
            .unwrap()
            .contains("NFUA_OK_777"),
        "Easy Mode Ctrl+V must paste copied word into prompt; cur_line={}",
        st_paste["cur_line"]
    );

    // ------------------------------------------------------------------
    // 5. 1-Click White / Dark Mode Toggle Button on Tab Bar!
    // ------------------------------------------------------------------
    let (th_x, th_y) = find_hit(&sock, "toggle_theme");
    xtest_click(&conn, 1, wx + th_x, wy + th_y);
    std::thread::sleep(Duration::from_millis(120));
    let st_white: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_white["dark"], false, "1-click White Mode button must switch to light");
    assert_eq!(st_white["theme"], "light");

    // Click again -> back to Dark Mode
    let (th_x2, th_y2) = find_hit(&sock, "toggle_theme");
    xtest_click(&conn, 1, wx + th_x2, wy + th_y2);
    std::thread::sleep(Duration::from_millis(120));
    let st_dark2: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_dark2["dark"], true, "1-click Dark Mode button must switch back to dark");

    // ------------------------------------------------------------------
    // 6. 1-Click Easy / Standard Mode Toggle Button
    // ------------------------------------------------------------------
    let (m_x, m_y) = find_hit(&sock, "toggle_mode");
    xtest_click(&conn, 1, wx + m_x, wy + m_y);
    std::thread::sleep(Duration::from_millis(120));
    let st_std: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_std["mode"], "standard");
    assert_eq!(st_std["easy_mode"], false);
    let (m_x2, m_y2) = find_hit(&sock, "toggle_mode");
    xtest_click(&conn, 1, wx + m_x2, wy + m_y2);
    std::thread::sleep(Duration::from_millis(120));
    let st_easy2: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_easy2["mode"], "easy");

    // ------------------------------------------------------------------
    // 7. Ctrl+Shift+T opens Tab 2 & clicking Tab 1 switches back!
    // ------------------------------------------------------------------
    xtest_combo(&conn, &[ctrl_kc, shift_kc], t_kc);
    std::thread::sleep(Duration::from_millis(250));
    let st_t2: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_t2["tabs"], 2, "Ctrl+Shift+T must open tab 2");
    assert_eq!(st_t2["active_tab"], 1);

    let (tab0_x, tab0_y) = find_hit(&sock, "tab:0");
    xtest_click(&conn, 1, wx + tab0_x, wy + tab0_y);
    std::thread::sleep(Duration::from_millis(120));
    let st_t1: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_t1["active_tab"], 0, "clicking tab 1 must switch back");

    // ------------------------------------------------------------------
    // 8. Right-click opens context menu & Esc dismisses with ZERO grab leak!
    // ------------------------------------------------------------------
    xtest_click(&conn, 3, wx + gx + 120, wy + gy + 120);
    std::thread::sleep(Duration::from_millis(180));
    xtest_key(&conn, esc_kc);
    std::thread::sleep(Duration::from_millis(180));

    let root = conn.setup().roots[screen_num].root;
    let kb_grab = conn
        .grab_keyboard(
            false,
            root,
            x11rb::CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(
        kb_grab.status,
        GrabStatus::SUCCESS,
        "keyboard grab leaked after Esc dismiss!"
    );
    let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);

    let ptr_grab = conn
        .grab_pointer(
            false,
            root,
            EventMask::NO_EVENT,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(
        ptr_grab.status,
        GrabStatus::SUCCESS,
        "pointer grab leaked after Esc dismiss!"
    );
    let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
    let _ = conn.flush();

    // Clean quit
    assert_eq!(ask_sock(&sock, "QUIT"), "OK");
    if let Some(ref mut c) = term.0 {
        let dl = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl {
            if let Ok(Some(st)) = c.try_wait() {
                assert!(st.success(), "clean quit exit status: {st}");
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

fn send_wm_delete(conn: &RustConnection, win: u32) {
    let wm_protocols = conn
        .intern_atom(false, b"WM_PROTOCOLS")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let wm_delete = conn
        .intern_atom(false, b"WM_DELETE_WINDOW")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let ev = ClientMessageEvent {
        response_type: CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: win,
        type_: wm_protocols,
        data: ClientMessageData::from([wm_delete, x11rb::CURRENT_TIME, 0, 0, 0]),
    };
    conn.send_event(false, win, EventMask::NO_EVENT, ev)
        .expect("send WM_DELETE_WINDOW");
    conn.flush().unwrap();
}

fn wait_child_exit_ok(guard: &mut ProcGuard, label: &str) {
    let child = guard.0.as_mut().expect("child present");
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if let Ok(Some(st)) = child.try_wait() {
            assert!(st.success(), "{label}: expected clean exit, got {st}");
            guard.0 = None;
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("{label}: child did not exit cleanly within 5s");
}

fn query_x11_rect(conn: &RustConnection, root: u32, win: u32) -> (i32, i32, u32, u32) {
    let tr = conn
        .translate_coordinates(win, root, 0, 0)
        .unwrap()
        .reply()
        .unwrap();
    let g = conn.get_geometry(win).unwrap().reply().unwrap();
    (
        i32::from(tr.dst_x),
        i32::from(tr.dst_y),
        u32::from(g.width),
        u32::from(g.height),
    )
}

#[test]
fn test_live_geometry_persistence_and_zero_drift() {
    let _guard = XVFB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bin = env!("CARGO_BIN_EXE_nfua-terminal-rs");
    let (_disp_n, disp, _xvfb) = spawn_xvfb_on(Some(181));

    let tmp = TmpDirGuard(
        std::env::temp_dir().join(format!("nfua-rust-lab-term-geom-{}", std::process::id())),
    );
    let home = tmp.0.join("home");
    let cfg = home.join(".config");
    let rt = tmp.0.join("rt");
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(cfg.join("nfua/terminal")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb :181");
    let root = conn.setup().roots[screen_num].root;
    let pkeys = PhysicalKeys::from_connection(&conn);
    let win_json = cfg.join("nfua/terminal/windows.json");

    let spawn_term = |extra_args: &[&str], sock: &Path| -> ProcGuard {
        let _ = fs::remove_file(sock);
        let mut cmd = Command::new("prlimit");
        cmd.arg("--core=1:1").arg(bin);
        for a in extra_args {
            cmd.arg(a);
        }
        cmd.env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("NFUA_TERMINAL_SERVER", sock)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("SHELL", "/bin/bash")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let guard = ProcGuard(Some(cmd.spawn().expect("spawn nfua-terminal-rs")));
        wait_for_pong(sock);
        std::thread::sleep(Duration::from_millis(120));
        guard
    };

    // ------------------------------------------------------------------
    // 1. Launch #1 (normal mode), move & resize to (240, 180, 1100, 700),
    //    verify debounced write, then close via WM_DELETE_WINDOW.
    // ------------------------------------------------------------------
    let sock1 = rt.join("term-geom-1.sock");
    let mut t1 = spawn_term(&[], &sock1);
    let st1: serde_json::Value = serde_json::from_str(&ask_sock(&sock1, "STATUS")).unwrap();
    let win1 = st1["win_id"].as_u64().unwrap() as u32;

    conn.configure_window(
        win1,
        &ConfigureWindowAux::new()
            .x(240)
            .y(180)
            .width(1100)
            .height(700),
    )
    .unwrap();
    conn.flush().unwrap();

    // Debounced save should persist even before closing (~400ms debounce).
    let dl = Instant::now() + Duration::from_secs(2);
    while !win_json.exists() && Instant::now() < dl {
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        win_json.exists(),
        "debounced move/resize must persist windows.json before close"
    );

    send_wm_delete(&conn, win1);
    wait_child_exit_ok(&mut t1, "launch 1 WM_DELETE_WINDOW");

    // ------------------------------------------------------------------
    // 2. Launch #2 (WITHOUT --geometry): must reopen at exact (240, 180, 1100, 700)
    //    and have WM_NORMAL_HINTS set with USPosition|PPosition|NorthWestGravity!
    // ------------------------------------------------------------------
    let sock2 = rt.join("term-geom-2.sock");
    let mut t2 = spawn_term(&[], &sock2);
    let st2: serde_json::Value = serde_json::from_str(&ask_sock(&sock2, "STATUS")).unwrap();
    let win2 = st2["win_id"].as_u64().unwrap() as u32;
    assert_eq!(
        query_x11_rect(&conn, root, win2),
        (240, 180, 1100, 700),
        "reopened terminal must match exact saved geometry"
    );

    // Check WM_NORMAL_HINTS (USPosition=1 | USSize=2 | PPosition=4 | PSize=8 | PWinGravity=512, NorthWest=1)
    let hints_reply = conn
        .get_property(
            false,
            win2,
            AtomEnum::WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            0,
            18,
        )
        .unwrap()
        .reply()
        .unwrap();
    let hints: Vec<u32> = hints_reply.value32().unwrap().collect();
    assert_eq!(hints.len(), 18);
    let expected_bits = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 9);
    assert_eq!(
        hints[0] & expected_bits,
        expected_bits,
        "WM_NORMAL_HINTS flags must include USPosition|USSize|PPosition|PSize|PWinGravity"
    );
    assert_eq!(hints[17], 1, "WM_NORMAL_HINTS win_gravity must be NorthWestGravity");

    send_wm_delete(&conn, win2);
    wait_child_exit_ok(&mut t2, "launch 2 WM_DELETE_WINDOW");

    // ------------------------------------------------------------------
    // 3. Launch #3 (--standalone, repeated open/close): ZERO drift!
    //    Then move to (420, 260, 1280, 760) and close via Ctrl+Shift+Q!
    // ------------------------------------------------------------------
    let sock3 = rt.join("term-geom-3.sock");
    let mut t3 = spawn_term(&["--standalone"], &sock3);
    let st3: serde_json::Value = serde_json::from_str(&ask_sock(&sock3, "STATUS")).unwrap();
    let win3 = st3["win_id"].as_u64().unwrap() as u32;
    assert_eq!(
        query_x11_rect(&conn, root, win3),
        (240, 180, 1100, 700),
        "repeated open/close/reopen must have ZERO drift"
    );

    conn.configure_window(
        win3,
        &ConfigureWindowAux::new()
            .x(420)
            .y(260)
            .width(1280)
            .height(760),
    )
    .unwrap();
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win3, x11rb::CURRENT_TIME);
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(100));

    let ctrl_kc = pkeys.code_for_keysym(0xffe3).expect("Control_L");
    let shift_kc = pkeys.code_for_keysym(0xffe1).expect("Shift_L");
    let q_kc = pkeys.code_for_keysym(b'q' as u32).expect("q");
    xtest_combo(&conn, &[ctrl_kc, shift_kc], q_kc);
    wait_child_exit_ok(&mut t3, "launch 3 Ctrl+Shift+Q");

    // ------------------------------------------------------------------
    // 4. Launch #4: must reopen at (420, 260, 1280, 760); close via IPC QUIT.
    // ------------------------------------------------------------------
    let sock4 = rt.join("term-geom-4.sock");
    let mut t4 = spawn_term(&[], &sock4);
    let st4: serde_json::Value = serde_json::from_str(&ask_sock(&sock4, "STATUS")).unwrap();
    let win4 = st4["win_id"].as_u64().unwrap() as u32;
    assert_eq!(
        query_x11_rect(&conn, root, win4),
        (420, 260, 1280, 760),
        "Ctrl+Shift+Q must persist moved/resized geometry"
    );
    assert_eq!(ask_sock(&sock4, "QUIT"), "OK");
    wait_child_exit_ok(&mut t4, "launch 4 QUIT");

    // ------------------------------------------------------------------
    // 5. Launch #5 with explicit `--geometry 900x600+500+320`:
    //    must honor CLI geometry AND NOT clobber saved (420, 260, 1280, 760)!
    // ------------------------------------------------------------------
    let sock5 = rt.join("term-geom-5.sock");
    let mut t5 = spawn_term(&["--geometry", "900x600+500+320"], &sock5);
    let st5: serde_json::Value = serde_json::from_str(&ask_sock(&sock5, "STATUS")).unwrap();
    let win5 = st5["win_id"].as_u64().unwrap() as u32;
    assert_eq!(
        query_x11_rect(&conn, root, win5),
        (500, 320, 900, 600),
        "--geometry CLI flag must override saved geometry"
    );
    send_wm_delete(&conn, win5);
    wait_child_exit_ok(&mut t5, "launch 5 --geometry");

    let sock6 = rt.join("term-geom-6.sock");
    let mut t6 = spawn_term(&[], &sock6);
    let st6: serde_json::Value = serde_json::from_str(&ask_sock(&sock6, "STATUS")).unwrap();
    let win6 = st6["win_id"].as_u64().unwrap() as u32;
    assert_eq!(
        query_x11_rect(&conn, root, win6),
        (420, 260, 1280, 760),
        "--geometry launch must not overwrite previously saved geometry"
    );

    // Move to (310, 195, 1150, 680) and close by typing `exit` in the last tab!
    conn.configure_window(
        win6,
        &ConfigureWindowAux::new()
            .x(310)
            .y(195)
            .width(1150)
            .height(680),
    )
    .unwrap();
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win6, x11rb::CURRENT_TIME);
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let ret_kc = pkeys.code_for_keysym(XK_RETURN).expect("Return");
    xtest_type_ascii(&conn, &pkeys, "exit");
    xtest_key(&conn, ret_kc);
    wait_child_exit_ok(&mut t6, "launch 6 exit in last tab");

    let sock_final = rt.join("term-geom-final.sock");
    let mut t_final = spawn_term(&[], &sock_final);
    let st_final: serde_json::Value =
        serde_json::from_str(&ask_sock(&sock_final, "STATUS")).unwrap();
    let win_final = st_final["win_id"].as_u64().unwrap() as u32;
    assert_eq!(
        query_x11_rect(&conn, root, win_final),
        (310, 195, 1150, 680),
        "exiting shell in last tab must persist moved/resized geometry"
    );
    send_wm_delete(&conn, win_final);
    wait_child_exit_ok(&mut t_final, "launch final close");
}

#[test]
fn test_live_reparented_wm_frame_extents_zero_drift() {
    let _guard = XVFB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bin = env!("CARGO_BIN_EXE_nfua-terminal-rs");
    let (_disp_n, disp, _xvfb) = spawn_xvfb_on(Some(181));

    let tmp = TmpDirGuard(
        std::env::temp_dir().join(format!("nfua-rust-lab-term-frame-{}", std::process::id())),
    );
    let home = tmp.0.join("home");
    let cfg = home.join(".config");
    let rt = tmp.0.join("rt");
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(cfg.join("nfua/terminal")).unwrap();
    fs::create_dir_all(&rt).unwrap();

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb :181");
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let net_frame_extents = conn
        .intern_atom(false, b"_NET_FRAME_EXTENTS")
        .unwrap()
        .reply()
        .unwrap()
        .atom;

    // Simulate an XFWM4 outer frame at (300, 220) with borders [left=6, right=6, top=32, bottom=6]
    let frame_x: i16 = 300;
    let frame_y: i16 = 220;
    let (ext_l, ext_r, ext_t, ext_b): (u32, u32, u32, u32) = (6, 6, 32, 6);
    let client_w: u16 = 1040;
    let client_h: u16 = 640;

    let frame_win = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        frame_win,
        root,
        frame_x,
        frame_y,
        client_w + (ext_l + ext_r) as u16,
        client_h + (ext_t + ext_b) as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new(),
    )
    .unwrap();
    conn.map_window(frame_win).unwrap();
    conn.flush().unwrap();

    // Launch #1, reparent its window into our mock WM frame at (6, 32) and set _NET_FRAME_EXTENTS
    let sock1 = rt.join("term-frame-1.sock");
    let mut t1 = ProcGuard(Some(
        Command::new("prlimit")
            .args(["--core=1:1", bin, "--standalone"])
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("NFUA_TERMINAL_SERVER", &sock1)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("SHELL", "/bin/bash")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn term 1"),
    ));
    wait_for_pong(&sock1);
    std::thread::sleep(Duration::from_millis(120));

    let st1: serde_json::Value = serde_json::from_str(&ask_sock(&sock1, "STATUS")).unwrap();
    let win1 = st1["win_id"].as_u64().unwrap() as u32;

    conn.reparent_window(win1, frame_win, ext_l as i16, ext_t as i16)
        .unwrap();
    conn.configure_window(
        win1,
        &ConfigureWindowAux::new()
            .width(u32::from(client_w))
            .height(u32::from(client_h)),
    )
    .unwrap();
    conn.change_property32(
        PropMode::REPLACE,
        win1,
        net_frame_extents,
        AtomEnum::CARDINAL,
        &[ext_l, ext_r, ext_t, ext_b],
    )
    .unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(100));

    // Verify client's root coords really are shifted by titlebar/border: (306, 252)
    assert_eq!(
        query_x11_rect(&conn, root, win1),
        (306, 252, u32::from(client_w), u32::from(client_h))
    );

    send_wm_delete(&conn, win1);
    wait_child_exit_ok(&mut t1, "framed launch 1 close");
    let _ = conn.destroy_window(frame_win);
    let _ = conn.flush();

    // Verify windows.json recorded outer frame (300, 220), NOT client (306, 252)!
    let raw = fs::read_to_string(cfg.join("nfua/terminal/windows.json")).unwrap();
    let saved: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(saved["main"]["px"]["x"], 300);
    assert_eq!(saved["main"]["px"]["y"], 220);
    assert_eq!(saved["main"]["px"]["w"], 1040);
    assert_eq!(saved["main"]["px"]["h"], 640);

    // Launch #2 (unframed): must request exact outer frame coordinates (300, 220) -> ZERO drift!
    let sock2 = rt.join("term-frame-2.sock");
    let mut t2 = ProcGuard(Some(
        Command::new("prlimit")
            .args(["--core=1:1", bin, "--standalone"])
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("NFUA_TERMINAL_SERVER", &sock2)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("SHELL", "/bin/bash")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn term 2"),
    ));
    wait_for_pong(&sock2);
    std::thread::sleep(Duration::from_millis(120));

    let st2: serde_json::Value = serde_json::from_str(&ask_sock(&sock2, "STATUS")).unwrap();
    let win2 = st2["win_id"].as_u64().unwrap() as u32;
    assert_eq!(
        query_x11_rect(&conn, root, win2),
        (300, 220, 1040, 640),
        "reopened window must use outer frame (300, 220) with zero titlebar drift"
    );

    send_wm_delete(&conn, win2);
    wait_child_exit_ok(&mut t2, "framed launch 2 close");
}

fn screen_lines(sock: &Path) -> Vec<String> {
    let raw = ask_sock(sock, "SCREEN");
    serde_json::from_str(&raw).expect("parse SCREEN json")
}

fn wait_for_output_line(sock: &Path, exact: &str, timeout: Duration) -> Vec<String> {
    let dl = Instant::now() + timeout;
    loop {
        let lines = screen_lines(sock);
        if lines.iter().any(|l| l.trim() == exact) {
            return lines;
        }
        if Instant::now() >= dl {
            panic!("screen did not contain exact line {exact:?} within {:?}; screen={lines:?}", timeout);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_screen_contains(sock: &Path, needle: &str, timeout: Duration) -> Vec<String> {
    let dl = Instant::now() + timeout;
    loop {
        let lines = screen_lines(sock);
        if lines.iter().any(|l| l.contains(needle)) {
            return lines;
        }
        if Instant::now() >= dl {
            panic!("screen did not contain {needle:?} within {:?}; screen={lines:?}", timeout);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn test_live_easy_mode_notepad_prompt_editing() {
    let _guard = XVFB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bin = env!("CARGO_BIN_EXE_nfua-terminal-rs");
    let (_disp_n, disp, _xvfb) = spawn_xvfb_on(Some(182));

    let tmp = TmpDirGuard(
        std::env::temp_dir().join(format!("nfua-rust-lab-term-easy-{}", std::process::id())),
    );
    let home = tmp.0.join("home");
    let cfg = home.join(".config");
    let rt = tmp.0.join("rt");
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(cfg.join("nfua/terminal")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(
        cfg.join("nfua/terminal/settings.json"),
        r#"{"mode":"easy","theme":"dark","cursor_blink":false,"suggestions":false}"#,
    )
    .unwrap();

    let sock = rt.join("term-easy.sock");
    let mut term = ProcGuard(Some(
        Command::new("prlimit")
            .args([
                "--core=1:1",
                bin,
                "--standalone",
                "--",
                "/bin/bash",
                "--norc",
                "--noprofile",
            ])
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("NFUA_TERMINAL_SERVER", &sock)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-terminal-rs"),
    ));

    wait_for_pong(&sock);
    wait_for_screen_contains(&sock, "$", Duration::from_secs(3));

    let (conn, _screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb :182");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let st0: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    let win = st0["win_id"].as_u64().unwrap() as u32;
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(80));

    let ctrl_kc = pkeys.code_for_keysym(0xffe3).expect("Control_L");
    let shift_kc = pkeys.code_for_keysym(0xffe1).expect("Shift_L");
    let ret_kc = pkeys.code_for_keysym(XK_RETURN).expect("Return");
    let bs_kc = pkeys.code_for_keysym(0xff08).expect("BackSpace");
    let left_kc = pkeys.code_for_keysym(XK_LEFT).expect("Left");
    let a_kc = pkeys.code_for_keysym(b'a' as u32).expect("a");
    let x_kc = pkeys.code_for_keysym(b'x' as u32).expect("x");
    let v_kc = pkeys.code_for_keysym(b'v' as u32).expect("v");
    let z_kc = pkeys.code_for_keysym(b'z' as u32).expect("z");

    // ------------------------------------------------------------------
    // 1. Ctrl+A selects ONLY typed command -> typing replaces entire line!
    //    `echo hello world` -> Ctrl+A -> `echo replaced` + Enter => outputs `replaced`!
    // ------------------------------------------------------------------
    xtest_type_ascii(&conn, &pkeys, "echo hello world");
    std::thread::sleep(Duration::from_millis(120));

    xtest_combo(&conn, &[ctrl_kc], a_kc);
    std::thread::sleep(Duration::from_millis(80));
    let st_sel: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(
        st_sel["selected_text"].as_str().unwrap(),
        "echo hello world",
        "Ctrl+A in Easy Mode must select ONLY the typed command, not the prompt prefix"
    );

    xtest_type_ascii(&conn, &pkeys, "echo replaced");
    xtest_key(&conn, ret_kc);
    let lines1 = wait_for_output_line(&sock, "replaced", Duration::from_secs(3));
    assert!(
        !lines1.iter().any(|l| l.trim() == "hello world"),
        "Old text `hello world` must NOT have been executed; screen={lines1:?}"
    );

    // ------------------------------------------------------------------
    // 2. Select middle word (`hello`) via Left + Ctrl+Shift+Left -> type `FIXED`!
    //    `echo hello world` -> Left×6 -> Ctrl+Shift+Left -> `FIXED` + Enter => `FIXED world`!
    // ------------------------------------------------------------------
    xtest_type_ascii(&conn, &pkeys, "echo hello world");
    std::thread::sleep(Duration::from_millis(120));
    for _ in 0..6 {
        xtest_key(&conn, left_kc);
        std::thread::sleep(Duration::from_millis(15));
    }
    std::thread::sleep(Duration::from_millis(80));
    xtest_combo(&conn, &[ctrl_kc, shift_kc], left_kc);
    std::thread::sleep(Duration::from_millis(80));
    let st_w: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(
        st_w["selected_text"].as_str().unwrap(),
        "hello",
        "Ctrl+Shift+Left must select word `hello`; status={st_w}"
    );
    xtest_type_ascii(&conn, &pkeys, "FIXED");
    xtest_key(&conn, ret_kc);
    let _lines2 = wait_for_output_line(&sock, "FIXED world", Duration::from_secs(3));

    // ------------------------------------------------------------------
    // 3. Select word (`badword`) via Shift+Left×7 -> Backspace deletes ONLY selected span!
    // ------------------------------------------------------------------
    xtest_type_ascii(&conn, &pkeys, "echo ok_bs badword");
    std::thread::sleep(Duration::from_millis(120));
    for _ in 0..7 {
        xtest_combo(&conn, &[shift_kc], left_kc);
        std::thread::sleep(Duration::from_millis(12));
    }
    std::thread::sleep(Duration::from_millis(60));
    let st_bs: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_bs["selected_text"].as_str().unwrap(), "badword");
    xtest_key(&conn, bs_kc);
    std::thread::sleep(Duration::from_millis(80));
    xtest_key(&conn, ret_kc);
    let _lines3 = wait_for_output_line(&sock, "ok_bs", Duration::from_secs(3));

    // ------------------------------------------------------------------
    // 4. Ctrl+X Cut selected word -> Clipboard, then Ctrl+V replaces selected dummy word!
    // ------------------------------------------------------------------
    xtest_type_ascii(&conn, &pkeys, "echo cut_token");
    std::thread::sleep(Duration::from_millis(120));
    xtest_combo(&conn, &[ctrl_kc, shift_kc], left_kc);
    std::thread::sleep(Duration::from_millis(60));
    xtest_combo(&conn, &[ctrl_kc], x_kc);
    std::thread::sleep(Duration::from_millis(120));
    let st_cut: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(
        st_cut["clipboard_text"].as_str().unwrap(),
        "cut_token",
        "Ctrl+X must copy selected span to CLIPBOARD"
    );
    assert!(
        !st_cut["cur_line"].as_str().unwrap().contains("cut_token"),
        "Ctrl+X must delete selected span from prompt line; cur_line={}",
        st_cut["cur_line"]
    );

    // Type `dummy`, select it, Ctrl+V replaces `dummy` with `cut_token`!
    xtest_type_ascii(&conn, &pkeys, "dummy");
    std::thread::sleep(Duration::from_millis(100));
    xtest_combo(&conn, &[ctrl_kc, shift_kc], left_kc);
    std::thread::sleep(Duration::from_millis(60));
    xtest_combo(&conn, &[ctrl_kc], v_kc);
    std::thread::sleep(Duration::from_millis(120));
    xtest_key(&conn, ret_kc);
    let _lines4 = wait_for_output_line(&sock, "cut_token", Duration::from_secs(3));

    // ------------------------------------------------------------------
    // 5. Ctrl+Z at shell prompt sends readline Undo (\x1f)!
    // ------------------------------------------------------------------
    xtest_type_ascii(&conn, &pkeys, "undo_me");
    std::thread::sleep(Duration::from_millis(100));
    let before_undo: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    let len_before = before_undo["cur_line"].as_str().unwrap().len();
    xtest_combo(&conn, &[ctrl_kc], z_kc);
    std::thread::sleep(Duration::from_millis(120));
    let after_undo: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    let len_after = after_undo["cur_line"].as_str().unwrap().len();
    assert!(
        len_after < len_before,
        "Ctrl+Z in Easy Mode at shell prompt must trigger readline undo; before={len_before} after={len_after}"
    );

    assert_eq!(ask_sock(&sock, "QUIT"), "OK");
    wait_child_exit_ok(&mut term, "easy mode test quit");
}

#[test]
fn test_live_pro_mouse_url_osc52_shortcuts_and_auto_disengage() {
    let _guard = XVFB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bin = env!("CARGO_BIN_EXE_nfua-terminal-rs");
    let (_disp_n, disp, _xvfb) = spawn_xvfb_on(Some(183));

    let tmp = TmpDirGuard(
        std::env::temp_dir().join(format!("nfua-rust-lab-term-pro-{}", std::process::id())),
    );
    let home = tmp.0.join("home");
    let cfg = home.join(".config");
    let rt = tmp.0.join("rt");
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(cfg.join("nfua/terminal")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(
        cfg.join("nfua/terminal/settings.json"),
        r#"{"mode":"easy","theme":"dark","cursor_blink":false,"suggestions":false}"#,
    )
    .unwrap();

    let open_log = tmp.0.join("opened.log");
    let spawn_log = tmp.0.join("spawned.log");
    let raw_log = tmp.0.join("pty_raw.log");
    let helper_py = tmp.0.join("probe.py");
    let url_script = tmp.0.join("urls.sh");

    fs::write(
        &url_script,
        "#!/bin/sh\n\
         printf '\\033[2J\\033[H'\n\
         printf 'Visit https://nfua.test/pro-guide now\\n'\n\
         printf 'Click \\033]8;;https://nfua.test/osc8-link\\033\\\\OpenDocs\\033]8;;\\033\\\\ ok\\n'\n\
         printf '\\033]52;c;T0tfT1NDNTJfT0s=\\007'\n",
    )
    .unwrap();

    let py_src = [
        "import os, select, sys, termios, tty, time",
        "fd = sys.stdin.fileno()",
        "old = termios.tcgetattr(fd)",
        "buf = bytearray()",
        "try:",
        "    tty.setraw(fd)",
        "    sys.stdout.write('\\x1b[?1049h\\x1b[?1000h\\x1b[?1006h\\x1b[?1004h\\x1b[HALT_READY\\r\\n')",
        "    sys.stdout.flush()",
        "    dl = time.time() + 4.0",
        "    while time.time() < dl:",
        "        r, _, _ = select.select([fd], [], [], 0.05)",
        "        if r:",
        "            ch = os.read(fd, 4096)",
        "            if not ch:",
        "                break",
        "            buf.extend(ch)",
        "            if b'Q' in ch:",
        "                break",
        "finally:",
        "    sys.stdout.write('\\x1b[?1000l\\x1b[?1006l\\x1b[?1004l\\x1b[?1049l')",
        "    sys.stdout.flush()",
        "    termios.tcsetattr(fd, termios.TCSADRAIN, old)",
        &format!("    open({:?}, 'wb').write(bytes(buf))", raw_log.display().to_string()),
    ]
    .join("\n");
    fs::write(&helper_py, py_src).unwrap();

    let sock = rt.join("term-pro.sock");
    let mut term = ProcGuard(Some(
        Command::new("prlimit")
            .args([
                "--core=1:1",
                bin,
                "--standalone",
                "--",
                "/bin/bash",
                "--norc",
                "--noprofile",
            ])
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("NFUA_TERMINAL_SERVER", &sock)
            .env("NFUA_TERMINAL_OPEN_LOG", &open_log)
            .env("NFUA_TERMINAL_SPAWN_LOG", &spawn_log)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-terminal-rs"),
    ));

    wait_for_pong(&sock);
    wait_for_screen_contains(&sock, "$", Duration::from_secs(3));

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb :183");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let st0: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    let win = st0["win_id"].as_u64().unwrap() as u32;
    let geom = conn
        .translate_coordinates(win, conn.setup().roots[screen_num].root, 0, 0)
        .unwrap()
        .reply()
        .unwrap();
    let wx = geom.dst_x;
    let wy = geom.dst_y;
    let gx = st0["grid_x"].as_i64().unwrap() as i16;
    let gy = st0["grid_y"].as_i64().unwrap() as i16;
    let cw = st0["cell_w"].as_i64().unwrap() as i16;
    let ch = st0["cell_h"].as_i64().unwrap() as i16;

    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(80));

    let ctrl_kc = pkeys.code_for_keysym(0xffe3).expect("Control_L");
    let shift_kc = pkeys.code_for_keysym(0xffe1).expect("Shift_L");
    let alt_kc = pkeys.code_for_keysym(0xffe9).expect("Alt_L");
    let ret_kc = pkeys.code_for_keysym(XK_RETURN).expect("Return");
    let left_kc = pkeys.code_for_keysym(XK_LEFT).expect("Left");
    let right_kc = pkeys.code_for_keysym(XK_RIGHT).expect("Right");
    let home_kc = pkeys.code_for_keysym(XK_HOME).expect("Home");
    let end_kc = pkeys.code_for_keysym(XK_END).expect("End");
    let f11_kc = pkeys.code_for_keysym(0xffc8).expect("F11");
    let k_kc = pkeys.code_for_keysym(b'k' as u32).expect("k");
    let n_kc = pkeys.code_for_keysym(b'n' as u32).expect("n");
    let o_kc = pkeys.code_for_keysym(b'o' as u32).expect("o");
    let t_kc = pkeys.code_for_keysym(b't' as u32).expect("t");
    let w_kc = pkeys.code_for_keysym(b'w' as u32).expect("w");
    let a_kc = pkeys.code_for_keysym(b'a' as u32).expect("a");
    let z_kc = pkeys.code_for_keysym(b'z' as u32).expect("z");
    let one_kc = pkeys.code_for_keysym(b'1' as u32).expect("1");
    let two_kc = pkeys.code_for_keysym(b'2' as u32).expect("2");
    let zero_kc = pkeys.code_for_keysym(b'0' as u32).expect("0");

    // ------------------------------------------------------------------
    // 1. Run URL + OSC 8 + OSC 52 helper script
    // ------------------------------------------------------------------
    xtest_type_ascii(&conn, &pkeys, &format!("sh {}", url_script.display()));
    xtest_key(&conn, ret_kc);
    wait_for_screen_contains(&sock, "OpenDocs", Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(80));

    // Verify OSC 52 base64 copied `OK_OSC52_OK` straight to X11 CLIPBOARD!
    let st_osc52: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(
        st_osc52["clipboard_text"].as_str().unwrap(),
        "OK_OSC52_OK",
        "OSC 52 must copy decoded base64 text to X11 CLIPBOARD"
    );

    // Move mouse over row 0 plain URL (`Visit https://nfua.test/pro-guide now` -> col 12)
    let url0_x = wx + gx + 12 * cw + cw / 2;
    let url0_y = wy + gy + ch / 2;
    xtest_move(&conn, url0_x, url0_y);
    std::thread::sleep(Duration::from_millis(60));
    let st_ibeam: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(
        st_ibeam["cursor_kind"].as_str().unwrap(),
        "ibeam",
        "pointer over terminal grid must use HiDPI I-beam cursor"
    );

    // Hold Ctrl -> hover highlights URL & switches to hand cursor -> Click opens it!
    let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, ctrl_kc, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(80));
    let st_hov: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(
        st_hov["hovered_url"].as_str().unwrap(),
        "https://nfua.test/pro-guide"
    );
    assert_eq!(
        st_hov["cursor_kind"].as_str().unwrap(),
        "hand",
        "Ctrl+hover over URL must switch to HiDPI hand cursor"
    );
    let _ = conn.xtest_fake_input(BUTTON_PRESS_EVENT, 1, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(80));

    // Ctrl+Click row 1 OSC 8 hyperlink (`Click OpenDocs ok` -> col 8)
    let url1_x = wx + gx + 8 * cw + cw / 2;
    let url1_y = wy + gy + ch + ch / 2;
    xtest_move(&conn, url1_x, url1_y);
    std::thread::sleep(Duration::from_millis(60));
    let _ = conn.xtest_fake_input(BUTTON_PRESS_EVENT, 1, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, ctrl_kc, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(120));

    let opened = fs::read_to_string(&open_log).expect("read open log");
    assert!(
        opened.contains("https://nfua.test/pro-guide"),
        "Ctrl+Click must open plain URL; log={opened:?}"
    );
    assert!(
        opened.contains("https://nfua.test/osc8-link"),
        "Ctrl+Click must open OSC 8 hyperlink; log={opened:?}"
    );

    // ------------------------------------------------------------------
    // 2. Hardened Linux Shortcuts: Ctrl+Shift+K, Alt+1/2, Split Nav, Ctrl+Shift+N, F11, Ctrl+Wheel
    // ------------------------------------------------------------------
    xtest_type_ascii(&conn, &pkeys, "seq 1 80");
    xtest_key(&conn, ret_kc);
    wait_for_screen_contains(&sock, "80", Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(100));
    let st_sb: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert!(
        st_sb["scrollback_lines"].as_u64().unwrap() > 20,
        "seq 1 80 must populate scrollback"
    );

    // Switch to Standard Mode momentarily to test Shift+Home / Shift+End scrollback jump
    let (m_x, m_y) = find_hit(&sock, "toggle_mode");
    xtest_click(&conn, 1, wx + m_x, wy + m_y);
    std::thread::sleep(Duration::from_millis(80));
    xtest_combo(&conn, &[shift_kc], home_kc);
    std::thread::sleep(Duration::from_millis(60));
    let st_top: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_top["scroll_offset"], st_top["scrollback_lines"]);
    xtest_combo(&conn, &[shift_kc], end_kc);
    std::thread::sleep(Duration::from_millis(60));
    let st_bot: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_bot["scroll_offset"], 0);
    // Toggle back to Easy Mode
    xtest_click(&conn, 1, wx + m_x, wy + m_y);
    std::thread::sleep(Duration::from_millis(80));

    // Ctrl+Shift+K clears screen AND scrollback buffer!
    xtest_combo(&conn, &[ctrl_kc, shift_kc], k_kc);
    std::thread::sleep(Duration::from_millis(120));
    let st_clr: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(
        st_clr["scrollback_lines"], 0,
        "Ctrl+Shift+K must clear scrollback completely"
    );

    // Alt+1 / Alt+2 direct tab jump
    xtest_combo(&conn, &[ctrl_kc, shift_kc], t_kc);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&ask_sock(&sock, "STATUS")).unwrap()["active_tab"],
        1
    );
    xtest_combo(&conn, &[alt_kc], one_kc);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&ask_sock(&sock, "STATUS")).unwrap()["active_tab"],
        0
    );
    xtest_combo(&conn, &[alt_kc], two_kc);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&ask_sock(&sock, "STATUS")).unwrap()["active_tab"],
        1
    );
    xtest_combo(&conn, &[ctrl_kc, shift_kc], w_kc);
    std::thread::sleep(Duration::from_millis(120));

    // Horizontal split + Alt+Shift+Left/Right spatial pane navigation!
    let pane1_id = serde_json::from_str::<serde_json::Value>(&ask_sock(&sock, "STATUS")).unwrap()
        ["active_pane_id"]
        .as_u64()
        .unwrap();
    xtest_combo(&conn, &[ctrl_kc, shift_kc], o_kc);
    std::thread::sleep(Duration::from_millis(220));
    let pane2_id = serde_json::from_str::<serde_json::Value>(&ask_sock(&sock, "STATUS")).unwrap()
        ["active_pane_id"]
        .as_u64()
        .unwrap();
    assert_ne!(pane1_id, pane2_id);
    xtest_combo(&conn, &[alt_kc, shift_kc], left_kc);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&ask_sock(&sock, "STATUS")).unwrap()
            ["active_pane_id"]
            .as_u64()
            .unwrap(),
        pane1_id,
        "Alt+Shift+Left must focus left split pane"
    );
    xtest_combo(&conn, &[alt_kc, shift_kc], right_kc);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&ask_sock(&sock, "STATUS")).unwrap()
            ["active_pane_id"]
            .as_u64()
            .unwrap(),
        pane2_id,
        "Alt+Shift+Right must focus right split pane"
    );
    // Close second split pane cleanly
    xtest_type_ascii(&conn, &pkeys, "exit");
    xtest_key(&conn, ret_kc);
    std::thread::sleep(Duration::from_millis(200));

    // Ctrl+Shift+N spawns new independent window in active cwd
    xtest_combo(&conn, &[ctrl_kc, shift_kc], n_kc);
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        spawn_log.exists() && !fs::read_to_string(&spawn_log).unwrap().trim().is_empty(),
        "Ctrl+Shift+N must spawn new window in active pane cwd"
    );

    // F11 toggles fullscreen
    xtest_key(&conn, f11_kc);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&ask_sock(&sock, "STATUS")).unwrap()["fullscreen"],
        true
    );
    xtest_key(&conn, f11_kc);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&ask_sock(&sock, "STATUS")).unwrap()["fullscreen"],
        false
    );

    // Ctrl+Wheel burst (3 rapid Button4 events from scroll multiplier -> MUST zoom ONLY +1pt!)
    let fs_before = serde_json::from_str::<serde_json::Value>(&ask_sock(&sock, "STATUS")).unwrap()
        ["font_size"]
        .as_i64()
        .unwrap();
    xtest_move(&conn, wx + gx + 40, wy + gy + 40);
    let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, ctrl_kc, 0, x11rb::NONE, 0, 0, 0);
    for _ in 0..3 {
        let _ = conn.xtest_fake_input(BUTTON_PRESS_EVENT, 4, 0, x11rb::NONE, 0, 0, 0);
        let _ = conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 4, 0, x11rb::NONE, 0, 0, 0);
    }
    let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, ctrl_kc, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(100));
    let fs_after = serde_json::from_str::<serde_json::Value>(&ask_sock(&sock, "STATUS")).unwrap()
        ["font_size"]
        .as_i64()
        .unwrap();
    assert_eq!(
        fs_after,
        fs_before + 1,
        "Ctrl+Wheel burst of 3 events must coalesce to +1pt zoom"
    );
    xtest_combo(&conn, &[ctrl_kc], zero_kc);
    std::thread::sleep(Duration::from_millis(80));

    // ------------------------------------------------------------------
    // 3. Live SGR Mouse Reporting (?1000h + ?1006h), Shift Bypass, & alt_screen Auto-Disengage!
    // ------------------------------------------------------------------
    xtest_type_ascii(&conn, &pkeys, &format!("python3 {}", helper_py.display()));
    xtest_key(&conn, ret_kc);
    wait_for_screen_contains(&sock, "ALT_READY", Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(100));

    let st_alt: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_alt["alt_screen"], true);
    assert_eq!(st_alt["mouse_mode"], "normal");
    assert_eq!(st_alt["mouse_sgr"], true);
    assert_eq!(st_alt["focus_reporting"], true);

    // Click cell (row=3, col=5) WITHOUT Shift -> must send SGR press & release `\x1b[<0;6;4M` / `m`!
    let click_x = wx + gx + 5 * cw + cw / 2;
    let click_y = wy + gy + 3 * ch + ch / 2;
    xtest_click(&conn, 1, click_x, click_y);
    std::thread::sleep(Duration::from_millis(80));

    // Hold Shift and drag across "ALT_READY" on row 0 -> MUST bypass mouse reporting & select locally!
    let r0_y = wy + gy + ch / 2;
    xtest_move(&conn, wx + gx + cw / 2, r0_y);
    let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, shift_kc, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.xtest_fake_input(BUTTON_PRESS_EVENT, 1, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(25));
    xtest_move(&conn, wx + gx + 8 * cw + cw / 2, r0_y);
    std::thread::sleep(Duration::from_millis(40));
    let _ = conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, shift_kc, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(80));
    let st_shift_sel: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(
        st_shift_sel["selected_text"].as_str().unwrap(),
        "ALT_READY",
        "Shift+Drag inside SGR mouse app must bypass mouse reporting and select locally!"
    );

    // Auto-Disengage in alt_screen: Ctrl+A (\x01), Ctrl+Z (\x1a), Shift+Left (\x1b[1;2D), Shift+Right (\x1b[1;2C)
    xtest_combo(&conn, &[ctrl_kc], a_kc);
    std::thread::sleep(Duration::from_millis(25));
    xtest_combo(&conn, &[ctrl_kc], z_kc);
    std::thread::sleep(Duration::from_millis(25));
    xtest_combo(&conn, &[shift_kc], left_kc);
    std::thread::sleep(Duration::from_millis(25));
    xtest_combo(&conn, &[shift_kc], right_kc);
    std::thread::sleep(Duration::from_millis(40));

    // Press 'Q' to finish probe script cleanly
    xtest_type_ascii(&conn, &pkeys, "Q");
    let dl = Instant::now() + Duration::from_secs(3);
    while !raw_log.exists() && Instant::now() < dl {
        std::thread::sleep(Duration::from_millis(30));
    }
    let raw = fs::read(&raw_log).expect("read pty_raw.log");
    let raw_lossy = String::from_utf8_lossy(&raw);
    assert!(
        raw_lossy.contains("\x1b[<0;6;4M") && raw_lossy.contains("\x1b[<0;6;4m"),
        "SGR mouse click must reach PTY; got={raw_lossy:?}"
    );
    assert!(
        raw.contains(&0x01),
        "Ctrl+A must pass raw 0x01 in alt_screen; got={raw_lossy:?}"
    );
    assert!(
        raw.contains(&0x1a),
        "Ctrl+Z must pass raw 0x1a in alt_screen; got={raw_lossy:?}"
    );
    assert!(
        raw_lossy.contains("\x1b[1;2D") && raw_lossy.contains("\x1b[1;2C"),
        "Shift+Left/Right must pass raw xterm escapes in alt_screen; got={raw_lossy:?}"
    );

    assert_eq!(ask_sock(&sock, "QUIT"), "OK");
    wait_child_exit_ok(&mut term, "pro features test quit");
}

fn zombie_children_of(parent: u32) -> Vec<u32> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            // `pid (comm) S ppid ...`: parse after the last ')'.
            let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r.trim().to_string()) else {
                continue;
            };
            let mut f = rest.split_whitespace();
            let state = f.next().unwrap_or("");
            let ppid: u32 = f.next().and_then(|p| p.parse().ok()).unwrap_or(0);
            if ppid == parent && state == "Z" {
                out.push(pid);
            }
        }
    }
    out
}

/// Regression (manual QA 2026-12-03): keys whose keysym was mapped after launch
/// (layout change, on-screen keyboard, synthetic input) were silently dropped
/// because the keymap was never reloaded on MappingNotify; and closing a tab
/// left its shell behind as a zombie until the terminal exited.
#[test]
fn test_live_keymap_change_and_closed_tab_reaped() {
    let _guard = XVFB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bin = env!("CARGO_BIN_EXE_nfua-terminal-rs");
    let (_disp_n, disp, _xvfb) = spawn_xvfb_on(Some(184));

    let tmp = TmpDirGuard(
        std::env::temp_dir().join(format!("nfua-rust-lab-term-keymap-{}", std::process::id())),
    );
    let home = tmp.0.join("home");
    let cfg = home.join(".config");
    let rt = tmp.0.join("rt");
    fs::create_dir_all(cfg.join("nfua/terminal")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(
        cfg.join("nfua/terminal/settings.json"),
        r#"{"mode":"standard","theme":"dark","cursor_blink":false,"suggestions":false}"#,
    )
    .unwrap();

    let sock = rt.join("term-keymap.sock");
    let mut term = ProcGuard(Some(
        Command::new(bin)
            .args(["--standalone", "--", "/bin/bash", "--norc", "--noprofile"])
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("NFUA_TERMINAL_SERVER", &sock)
            .env("SHELL", "/bin/sh")
            .env("LANG", "C.UTF-8")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-terminal-rs"),
    ));
    let term_pid = term.0.as_ref().unwrap().id();

    wait_for_pong(&sock);
    wait_for_screen_contains(&sock, "$", Duration::from_secs(3));

    let (conn, _screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let st0: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    let win = st0["win_id"].as_u64().unwrap() as u32;
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(80));

    // 1. Map a spare keycode to Ukrainian `ї` AFTER the terminal started.
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let map = conn
        .get_keyboard_mapping(min_kc, max_kc - min_kc + 1)
        .unwrap()
        .reply()
        .unwrap();
    let per = map.keysyms_per_keycode as usize;
    let spare = (min_kc..=max_kc)
        .rev()
        .find(|&kc| {
            let i = (kc - min_kc) as usize * per;
            map.keysyms[i..i + per].iter().all(|&k| k == 0)
        })
        .expect("a spare keycode");
    let mut syms = vec![0u32; per];
    syms[0] = 0x06a7; // Ukrainian_yi
    if per > 1 {
        syms[1] = 0x06b7; // Ukrainian_YI
    }
    conn.change_keyboard_mapping(1, spare, per as u8, &syms).unwrap();
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(150));

    let ret_kc = pkeys.code_for_keysym(XK_RETURN).expect("Return");
    xtest_type_ascii(&conn, &pkeys, "echo K");
    xtest_key(&conn, spare);
    xtest_key(&conn, spare);
    xtest_type_ascii(&conn, &pkeys, "K");
    std::thread::sleep(Duration::from_millis(60));
    xtest_key(&conn, ret_kc);
    wait_for_output_line(&sock, "KїїK", Duration::from_secs(3));

    // 2. Open a tab, close it: its shell must be reaped, not left as a zombie.
    let ctrl_kc = pkeys.code_for_keysym(0xffe3).expect("Control_L");
    let shift_kc = pkeys.code_for_keysym(0xffe1).expect("Shift_L");
    let t_kc = pkeys.code_for_keysym(b't' as u32).expect("t");
    let w_kc = pkeys.code_for_keysym(b'w' as u32).expect("w");
    xtest_combo(&conn, &[ctrl_kc, shift_kc], t_kc);
    let dl = Instant::now() + Duration::from_secs(3);
    loop {
        let st: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
        if st["tabs"].as_u64() == Some(2) {
            break;
        }
        assert!(Instant::now() < dl, "second tab did not open: {st}");
        std::thread::sleep(Duration::from_millis(25));
    }
    std::thread::sleep(Duration::from_millis(300));
    xtest_combo(&conn, &[ctrl_kc, shift_kc], w_kc);
    let dl = Instant::now() + Duration::from_secs(4);
    loop {
        let st: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
        let zombies = zombie_children_of(term_pid);
        if st["tabs"].as_u64() == Some(1) && zombies.is_empty() {
            break;
        }
        assert!(
            Instant::now() < dl,
            "closed tab's shell left as zombie: tabs={} zombies={zombies:?}",
            st["tabs"]
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // Restore the keymap and quit.
    conn.change_keyboard_mapping(1, spare, per as u8, &vec![0u32; per]).unwrap();
    let _ = conn.flush();
    if let Some(mut c) = term.0.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}
