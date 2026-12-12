//! Automated Live X11 `xtest` Interaction Tests for `nfua-notepad-rs`.
//!
//! Runs strictly on an isolated private `Xvfb :195..:199` display at 200% HiDPI
//! (`3840x2160`, `QT_SCREEN_SCALE_FACTORS=2`) with `prlimit --core=1:1`, isolated `HOME`,
//! and RAII `Drop` cleanup of every spawned process and temp folder.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::shm_surface::{PhysicalKeys, XK_END, XK_ESCAPE, XK_RETURN};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ClientMessageEvent, ConnectionExt as XprotoExt, EventMask, BUTTON_PRESS_EVENT,
    BUTTON_RELEASE_EVENT, CLIENT_MESSAGE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
    MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt;

const XK_BACKSPACE: u32 = 0xff08;
const XK_SHIFT_L: u32 = 0xffe1;
const XK_CONTROL_L: u32 = 0xffe3;

struct XvfbGuard {
    disp_num: u32,
    display: String,
    xvfb: Child,
    app: Option<Child>,
    tmp_dir: PathBuf,
}

fn lock_is_live(d: u32) -> bool {
    let lock = PathBuf::from(format!("/tmp/.X{d}-lock"));
    let Ok(txt) = fs::read_to_string(&lock) else {
        return false;
    };
    if let Ok(pid) = txt.trim().parse::<u32>() {
        if Path::new(&format!("/proc/{pid}")).exists() {
            return true;
        }
    }
    let _ = fs::remove_file(&lock);
    let _ = fs::remove_file(format!("/tmp/.X11-unix/X{d}"));
    false
}

impl XvfbGuard {
    fn start() -> Self {
        // A per-test sequence number: `Instant::now().elapsed()` is ~0, so
        // parallel tests used to share (and delete) one folder.
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let tmp_dir = env::temp_dir().join(format!(
            "nfua-rust-lab-np-xtest-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&tmp_dir).expect("create tmp dir");

        for d in 195..=199 {
            if lock_is_live(d) {
                continue;
            }
            let mut child = Command::new("Xvfb")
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
                .expect("spawn Xvfb");
            let sock = PathBuf::from(format!("/tmp/.X11-unix/X{d}"));
            let lock = PathBuf::from(format!("/tmp/.X{d}-lock"));
            let dl = Instant::now() + Duration::from_secs(3);
            while Instant::now() < dl {
                // The display is ours only when OUR Xvfb wrote the lock: a
                // parallel test may have started a server on it a moment ago
                // (then this Xvfb exits and the next display is tried).
                let owned = fs::read_to_string(&lock)
                    .ok()
                    .and_then(|t| t.trim().parse::<u32>().ok())
                    == Some(child.id());
                if owned && sock.exists() {
                    return Self {
                        disp_num: d,
                        display: format!(":{d}"),
                        xvfb: child,
                        app: None,
                        tmp_dir,
                    };
                }
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        panic!("No free Xvfb display in :195..:199");
    }

    fn stop_app(&mut self) {
        if let Some(mut a) = self.app.take() {
            let _ = a.kill();
            let _ = a.wait();
        }
    }
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        self.stop_app();
        let _ = self.xvfb.kill();
        let _ = self.xvfb.wait();
        let _ = fs::remove_file(format!("/tmp/.X{}-lock", self.disp_num));
        let _ = fs::remove_file(format!("/tmp/.X11-unix/X{}", self.disp_num));
        let _ = fs::remove_dir_all(&self.tmp_dir);
    }
}

fn ask_sock(sock: &Path, cmd: &str) -> String {
    let mut s = UnixStream::connect(sock).expect("connect test sock");
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    writeln!(s, "{cmd}").expect("write cmd");
    let mut line = String::new();
    let mut br = BufReader::new(s);
    br.read_line(&mut line).expect("read reply");
    line.trim().to_string()
}

fn try_ask_sock(sock: &Path, cmd: &str) -> Option<String> {
    let mut s = UnixStream::connect(sock).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(800)));
    writeln!(s, "{cmd}").ok()?;
    let mut line = String::new();
    let mut br = BufReader::new(s);
    br.read_line(&mut line).ok()?;
    Some(line.trim().to_string())
}

fn state_json(sock: &Path) -> Value {
    let raw = ask_sock(sock, "STATE");
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid STATE JSON: {e} ({raw})"))
}

fn wait_dialog_state(sock: &Path, expected_kind: &str) -> Value {
    let dl = Instant::now() + Duration::from_secs(4);
    while Instant::now() < dl {
        if let Some(raw) = try_ask_sock(sock, "DIALOG_STATE") {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if v.get("dialog").and_then(Value::as_str) == Some(expected_kind) {
                    return v;
                }
            }
        }
        thread::sleep(Duration::from_millis(30));
    }
    panic!("Timed out waiting for modal dialog '{expected_kind}'");
}

fn wait_sock_ready(sock: &Path) {
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if sock.exists() && try_ask_sock(sock, "PING").as_deref() == Some("PONG") {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("nfua-notepad-rs test socket did not respond");
}

fn pos_xy(sock: &Path, line: usize, col: usize) -> (i16, i16) {
    let raw = ask_sock(sock, &format!("POS_XY {line} {col}"));
    let v: Value = serde_json::from_str(&raw).expect("POS_XY json");
    (
        v["root_x"].as_i64().unwrap() as i16,
        v["root_y"].as_i64().unwrap() as i16,
    )
}

fn move_mouse(conn: &RustConnection, x: i16, y: i16) {
    xtest::fake_input(conn, MOTION_NOTIFY_EVENT, 0, 0, x11rb::NONE, x, y, 0).unwrap();
    let _ = conn.sync();
}

fn click_at(conn: &RustConnection, x: i16, y: i16, button: u8) {
    move_mouse(conn, x, y);
    xtest::fake_input(conn, BUTTON_PRESS_EVENT, button, 0, x11rb::NONE, 0, 0, 0).unwrap();
    xtest::fake_input(conn, BUTTON_RELEASE_EVENT, button, 0, x11rb::NONE, 0, 0, 0).unwrap();
    let _ = conn.sync();
}

fn tap_key(conn: &RustConnection, kc: u8) {
    xtest::fake_input(conn, KEY_PRESS_EVENT, kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    xtest::fake_input(conn, KEY_RELEASE_EVENT, kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    let _ = conn.sync();
}

fn tap_ctrl_key(conn: &RustConnection, ctrl_kc: u8, kc: u8) {
    xtest::fake_input(conn, KEY_PRESS_EVENT, ctrl_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    xtest::fake_input(conn, KEY_PRESS_EVENT, kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    xtest::fake_input(conn, KEY_RELEASE_EVENT, kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    xtest::fake_input(conn, KEY_RELEASE_EVENT, ctrl_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    let _ = conn.sync();
}

fn tap_ctrl_shift_key(conn: &RustConnection, ctrl_kc: u8, shift_kc: u8, kc: u8) {
    xtest::fake_input(conn, KEY_PRESS_EVENT, ctrl_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    xtest::fake_input(conn, KEY_PRESS_EVENT, shift_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    xtest::fake_input(conn, KEY_PRESS_EVENT, kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    xtest::fake_input(conn, KEY_RELEASE_EVENT, kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    xtest::fake_input(conn, KEY_RELEASE_EVENT, shift_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    xtest::fake_input(conn, KEY_RELEASE_EVENT, ctrl_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    let _ = conn.sync();
}

fn send_wm_delete_to_focused_or_first(conn: &RustConnection, screen_num: usize) {
    let root = conn.setup().roots[screen_num].root;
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
    let tree = conn.query_tree(root).unwrap().reply().unwrap();
    let target = *tree.children.first().expect("expected top-level window");
    let ev = ClientMessageEvent {
        response_type: CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: target,
        type_: wm_protocols,
        data: [wm_delete, x11rb::CURRENT_TIME, 0, 0, 0].into(),
    };
    conn.send_event(false, target, EventMask::NO_EVENT, ev).unwrap();
    let _ = conn.flush();
}

fn init_isolated_env(base: &Path, settings_json: &str) -> (PathBuf, PathBuf, PathBuf) {
    let home = base.join("home");
    let cfg = home.join(".config");
    let rt = base.join("rt");
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(cfg.join("nfua/notepad")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"light","apps":"light","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
    fs::write(cfg.join("nfua/notepad/settings.json"), settings_json).unwrap();
    (home, cfg, rt)
}

#[allow(clippy::too_many_arguments)]
fn spawn_notepad(
    bin: &Path,
    display: &str,
    home: &Path,
    cfg: &Path,
    rt: &Path,
    sock: &Path,
    extra_args: &[&str],
    extra_env: &[(&str, &str)],
) -> Child {
    let mut cmd = Command::new("prlimit");
    cmd.args(["--core=1:1", bin.to_str().unwrap()]);
    for a in extra_args {
        cmd.arg(a);
    }
    cmd.args(["--test-sock", sock.to_str().unwrap()])
        .env_clear()
        .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
        .env("DISPLAY", display)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", cfg)
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_RUNTIME_DIR", rt)
        .env("QT_SCREEN_SCALE_FACTORS", "2")
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .env("NFUA_NOTEPAD_NO_PORTAL", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.spawn().expect("spawn nfua-notepad-rs")
}

#[test]
fn test_live_x11_notepad_full_editor_interaction() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-notepad-rs"));
    let mut g = XvfbGuard::start();

    let (home, cfg, rt) = init_isolated_env(
        &g.tmp_dir,
        r#"{"width":1000,"height":640,"x":100,"y":100,"theme":"light","statusbar":true,"wrap":false}"#,
    );

    let mut doc_body = String::from(
        "Header line alpha\n\
         Second line here\n\
         The quick brown fox jumps over the lazy dog 0123456789.\n\
         Ukrainian Cyrillic UTF-8: Привіт Київ — є і ї ґ!\n",
    );
    for i in 5..=60 {
        doc_body.push_str(&format!("Line number {i}: scrollable content row.\n"));
    }
    let sample_file = g.tmp_dir.join("test_doc.txt");
    fs::write(&sample_file, &doc_body).unwrap();

    let sock = rt.join("notepad-test.sock");
    g.app = Some(spawn_notepad(
        &bin,
        &g.display,
        &home,
        &cfg,
        &rt,
        &sock,
        &[sample_file.to_str().unwrap(), "--standalone"],
        &[],
    ));
    wait_sock_ready(&sock);

    let (conn, _screen_num) = RustConnection::connect(Some(&g.display)).expect("X11 connect");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let kc_ctrl = pkeys.code_for_keysym(XK_CONTROL_L).expect("Ctrl_L keycode");
    let kc_bs = pkeys.code_for_keysym(XK_BACKSPACE).expect("Backspace keycode");
    let kc_esc = pkeys.code_for_keysym(XK_ESCAPE).expect("Escape keycode");
    let kc_ret = pkeys.code_for_keysym(XK_RETURN).expect("Return keycode");
    let kc_end = pkeys.code_for_keysym(XK_END).expect("End keycode");
    let kc_of = |ch: char| pkeys.code_for_keysym(ch as u32).unwrap_or_else(|| panic!("kc {ch}"));

    // 0. Verify native HiDPI themed Xcursor loaded cleanly (zero tiny legacy glyph cursor!)
    let st0 = state_json(&sock);
    assert_eq!(
        st0["has_themed_ibeam"], true,
        "must load native HiDPI themed I-beam Xcursor via libXcursor + XRender: {st0}"
    );
    assert!(
        st0["cursor_size_px"].as_u64().unwrap_or(0) >= 24,
        "HiDPI Xcursor must be >=24px (never tiny 16px bitmap): {st0}"
    );

    // 1. REAL X11 Click at line 2, col 5 -> assert caret == (2, 5) -> type "xyz"
    let (x25, y25) = pos_xy(&sock, 2, 5);
    click_at(&conn, x25, y25, 1);
    thread::sleep(Duration::from_millis(80));
    let st = state_json(&sock);
    assert_eq!(st["cur_line"], 2, "click must move caret to line 2: {st}");
    assert_eq!(st["cur_col"], 5, "click must move caret to col 5: {st}");

    for ch in ['x', 'y', 'z'] {
        tap_key(&conn, kc_of(ch));
    }
    thread::sleep(Duration::from_millis(80));
    let st = state_json(&sock);
    assert_eq!(
        st["lines"][1].as_str().unwrap(),
        "Secoxyznd line here",
        "typing after click must insert right at (line=2, col=5)"
    );
    assert_eq!(st["cur_line"], 2);
    assert_eq!(st["cur_col"], 8);

    // 2. REAL X11 Drag-Select across 8 chars on line 3 ("quick br") -> Backspace deletes it!
    let (sx, sy) = pos_xy(&sock, 3, 5);
    let (ex, ey) = pos_xy(&sock, 3, 13);
    move_mouse(&conn, sx, sy);
    xtest::fake_input(&conn, BUTTON_PRESS_EVENT, 1, 0, x11rb::NONE, 0, 0, 0).unwrap();
    let _ = conn.sync();
    for step in 1..=8 {
        let ix = sx + ((ex - sx) * step) / 8;
        let iy = sy + ((ey - sy) * step) / 8;
        move_mouse(&conn, ix, iy);
        thread::sleep(Duration::from_millis(12));
    }
    xtest::fake_input(&conn, BUTTON_RELEASE_EVENT, 1, 0, x11rb::NONE, 0, 0, 0).unwrap();
    let _ = conn.sync();
    thread::sleep(Duration::from_millis(80));
    let st = state_json(&sock);
    assert_eq!(
        st["selected_text"].as_str().unwrap(),
        "quick br",
        "drag across 8 chars must select exact substring"
    );

    tap_key(&conn, kc_bs);
    thread::sleep(Duration::from_millis(80));
    let st = state_json(&sock);
    assert_eq!(st["selected_text"].as_str().unwrap(), "");
    assert_eq!(
        st["lines"][2].as_str().unwrap(),
        "The own fox jumps over the lazy dog 0123456789.",
        "Backspace must delete the dragged 8-char selection"
    );

    // 3. Double-click selects word ("jumps") + Triple-click selects whole line 1
    let (wx, wy) = pos_xy(&sock, 3, 14);
    click_at(&conn, wx, wy, 1);
    thread::sleep(Duration::from_millis(40));
    click_at(&conn, wx, wy, 1);
    thread::sleep(Duration::from_millis(80));
    let st = state_json(&sock);
    assert_eq!(
        st["selected_text"].as_str().unwrap(),
        "jumps",
        "double-click must select whole word"
    );

    thread::sleep(Duration::from_millis(430));
    let (l1x, l1y) = pos_xy(&sock, 1, 4);
    click_at(&conn, l1x, l1y, 1);
    thread::sleep(Duration::from_millis(40));
    click_at(&conn, l1x, l1y, 1);
    thread::sleep(Duration::from_millis(40));
    click_at(&conn, l1x, l1y, 1);
    thread::sleep(Duration::from_millis(80));
    let st = state_json(&sock);
    assert_eq!(
        st["selected_text"].as_str().unwrap(),
        "Header line alpha",
        "triple-click must select entire line 1"
    );

    // 4. Real X11 CLIPBOARD Ctrl+C / Ctrl+V + Undo (Ctrl+Z) / Redo (Ctrl+Y)
    tap_ctrl_key(&conn, kc_ctrl, kc_of('c'));
    thread::sleep(Duration::from_millis(60));
    tap_key(&conn, kc_end);
    tap_ctrl_key(&conn, kc_ctrl, kc_of('v'));
    thread::sleep(Duration::from_millis(80));
    let st = state_json(&sock);
    assert_eq!(
        st["lines"][0].as_str().unwrap(),
        "Header line alphaHeader line alpha",
        "Ctrl+C / Ctrl+V must round-trip via X11 CLIPBOARD"
    );

    tap_ctrl_key(&conn, kc_ctrl, kc_of('z'));
    thread::sleep(Duration::from_millis(60));
    let st = state_json(&sock);
    assert_eq!(st["lines"][0].as_str().unwrap(), "Header line alpha", "Ctrl+Z must undo paste");

    tap_ctrl_key(&conn, kc_ctrl, kc_of('y'));
    thread::sleep(Duration::from_millis(60));
    let st = state_json(&sock);
    assert_eq!(
        st["lines"][0].as_str().unwrap(),
        "Header line alphaHeader line alpha",
        "Ctrl+Y must redo paste"
    );

    // 5. Click `Edit` menu -> opens dropdown -> Escape closes with ZERO grab leak!
    let st = state_json(&sock);
    let edit_x = st["menu_rects"][1]["root_cx"].as_i64().unwrap() as i16;
    let edit_y = st["menu_rects"][1]["root_cy"].as_i64().unwrap() as i16;
    click_at(&conn, edit_x, edit_y, 1);
    thread::sleep(Duration::from_millis(160));
    tap_key(&conn, kc_esc);
    thread::sleep(Duration::from_millis(160));
    let (cx13, cy13) = pos_xy(&sock, 1, 3);
    click_at(&conn, cx13, cy13, 1);
    thread::sleep(Duration::from_millis(100));
    let st = state_json(&sock);
    assert_eq!(st["cur_line"], 1, "zero grab leak after Edit menu Esc");
    assert_eq!(st["cur_col"], 3, "zero grab leak after Edit menu Esc");

    // 6. Ctrl+F finds & highlights match ("fox"), Esc closes Find bar
    tap_ctrl_key(&conn, kc_ctrl, kc_of('f'));
    thread::sleep(Duration::from_millis(80));
    for ch in ['f', 'o', 'x'] {
        tap_key(&conn, kc_of(ch));
    }
    tap_key(&conn, kc_ret);
    thread::sleep(Duration::from_millis(80));
    let st = state_json(&sock);
    assert_eq!(st["bar_mode"].as_str().unwrap(), "Find");
    assert_eq!(st["find_query"].as_str().unwrap(), "fox");
    assert_eq!(st["selected_text"].as_str().unwrap(), "fox");
    assert!(st["find_matches"].as_u64().unwrap() >= 1);

    tap_key(&conn, kc_esc);
    thread::sleep(Duration::from_millis(60));
    let st = state_json(&sock);
    assert_eq!(st["bar_mode"].as_str().unwrap(), "None", "Esc must close Find bar");

    // 7. Mouse wheel scroll down & back up cleanly
    let ed_x = (st["win_root_x"].as_i64().unwrap() + 300) as i16;
    let ed_y = (st["win_root_y"].as_i64().unwrap() + 300) as i16;
    click_at(&conn, ed_x, ed_y, 5);
    click_at(&conn, ed_x, ed_y, 5);
    thread::sleep(Duration::from_millis(80));
    let st = state_json(&sock);
    assert_eq!(st["scroll_row"].as_u64().unwrap(), 6, "2 wheel-down notches must scroll 6 rows");

    click_at(&conn, ed_x, ed_y, 4);
    click_at(&conn, ed_x, ed_y, 4);
    thread::sleep(Duration::from_millis(80));
    let st = state_json(&sock);
    assert_eq!(st["scroll_row"].as_u64().unwrap(), 0, "2 wheel-up notches must scroll back to top");

    assert_eq!(ask_sock(&sock, "QUIT"), "OK");
}

#[test]
fn test_unsaved_changes_modal_dialog_cancel_save_and_dont_save() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-notepad-rs"));
    let mut g = XvfbGuard::start();
    let (home, cfg, rt) = init_isolated_env(
        &g.tmp_dir,
        r#"{"width":900,"height":600,"x":120,"y":120,"theme":"light","statusbar":true,"wrap":false}"#,
    );

    let file = g.tmp_dir.join("notes.txt");
    fs::write(&file, "Initial content").unwrap();
    let sock = rt.join("notepad-unsaved.sock");

    // --- Part A: Cancel keeps window open & edits intact; Save writes to disk and closes!
    g.app = Some(spawn_notepad(
        &bin,
        &g.display,
        &home,
        &cfg,
        &rt,
        &sock,
        &[file.to_str().unwrap(), "--standalone"],
        &[],
    ));
    wait_sock_ready(&sock);

    let (conn, screen_num) = RustConnection::connect(Some(&g.display)).expect("X11 connect");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let kc_ctrl = pkeys.code_for_keysym(XK_CONTROL_L).unwrap();
    let kc_of = |ch: char| pkeys.code_for_keysym(ch as u32).unwrap();

    // Focus editor & type "EDITED " at start of line 1
    let (x1, y1) = pos_xy(&sock, 1, 1);
    click_at(&conn, x1, y1, 1);
    thread::sleep(Duration::from_millis(60));
    for ch in ['e', 'd', 'i', 't', ' '] {
        tap_key(&conn, kc_of(ch));
    }
    thread::sleep(Duration::from_millis(80));
    let st = state_json(&sock);
    assert_eq!(st["modified"], true);
    assert_eq!(st["lines"][0].as_str().unwrap(), "edit Initial content");

    // Press Ctrl+Q -> Unsaved Changes modal dialog MUST appear!
    tap_ctrl_key(&conn, kc_ctrl, kc_of('q'));
    let dlg = wait_dialog_state(&sock, "unsaved");
    assert_eq!(dlg["title"], "Notepad");
    assert!(
        dlg["message"]
            .as_str()
            .unwrap()
            .contains("Do you want to save changes to"),
        "unexpected message: {dlg}"
    );
    assert_eq!(dlg["buttons"][0]["label"], "Save");
    assert_eq!(dlg["buttons"][1]["label"], "Don't Save");
    assert_eq!(dlg["buttons"][2]["label"], "Cancel");

    // Click Cancel -> window stays open and edits remain intact!
    let cancel_x = dlg["buttons"][2]["root_cx"].as_i64().unwrap() as i16;
    let cancel_y = dlg["buttons"][2]["root_cy"].as_i64().unwrap() as i16;
    click_at(&conn, cancel_x, cancel_y, 1);
    thread::sleep(Duration::from_millis(120));

    let st_after = state_json(&sock);
    assert_eq!(st_after["modified"], true, "Cancel must keep document modified");
    assert_eq!(
        st_after["lines"][0].as_str().unwrap(),
        "edit Initial content",
        "Cancel must preserve all edits"
    );

    // Send real WM_DELETE_WINDOW -> Unsaved Changes dialog pops up -> click Save!
    send_wm_delete_to_focused_or_first(&conn, screen_num);
    let dlg2 = wait_dialog_state(&sock, "unsaved");
    let save_x = dlg2["buttons"][0]["root_cx"].as_i64().unwrap() as i16;
    let save_y = dlg2["buttons"][0]["root_cy"].as_i64().unwrap() as i16;
    click_at(&conn, save_x, save_y, 1);

    let exit = g.app.as_mut().unwrap().wait().expect("wait exit after Save");
    assert!(exit.success(), "Save must exit cleanly");
    g.app = None;
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "edit Initial content",
        "Save button must atomically write edits to disk before closing"
    );

    // --- Part B: Don't Save discards edits and closes cleanly without modifying disk!
    g.app = Some(spawn_notepad(
        &bin,
        &g.display,
        &home,
        &cfg,
        &rt,
        &sock,
        &[file.to_str().unwrap(), "--standalone"],
        &[],
    ));
    wait_sock_ready(&sock);
    let (x1, y1) = pos_xy(&sock, 1, 1);
    click_at(&conn, x1, y1, 1);
    thread::sleep(Duration::from_millis(60));
    for ch in ['b', 'a', 'd'] {
        tap_key(&conn, kc_of(ch));
    }
    thread::sleep(Duration::from_millis(80));
    tap_ctrl_key(&conn, kc_ctrl, kc_of('q'));
    let dlg3 = wait_dialog_state(&sock, "unsaved");
    let dont_x = dlg3["buttons"][1]["root_cx"].as_i64().unwrap() as i16;
    let dont_y = dlg3["buttons"][1]["root_cy"].as_i64().unwrap() as i16;
    click_at(&conn, dont_x, dont_y, 1);

    let exit2 = g.app.as_mut().unwrap().wait().expect("wait exit after Don't Save");
    assert!(exit2.success(), "Don't Save must exit cleanly");
    g.app = None;
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "edit Initial content",
        "Don't Save must leave file on disk untouched"
    );
}

#[test]
fn test_rich_font_picker_google_search_help_and_geometry_persistence() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-notepad-rs"));
    let mut g = XvfbGuard::start();
    let (home, cfg, rt) = init_isolated_env(
        &g.tmp_dir,
        r#"{"width":920,"height":600,"x":220,"y":140,"theme":"dark","statusbar":true,"wrap":false}"#,
    );
    let browser_log = g.tmp_dir.join("browser_urls.log");
    let sample_file = g.tmp_dir.join("search_doc.txt");
    fs::write(&sample_file, "Rust X11 Notepad\nSecond line\n").unwrap();
    let sock = rt.join("notepad-polish.sock");

    // Launch WITHOUT --standalone so geometry and font settings persist to isolated settings.json!
    g.app = Some(spawn_notepad(
        &bin,
        &g.display,
        &home,
        &cfg,
        &rt,
        &sock,
        &[sample_file.to_str().unwrap()],
        &[(
            "NFUA_TEST_BROWSER_LOG",
            browser_log.to_str().unwrap(),
        )],
    ));
    wait_sock_ready(&sock);

    let (conn, screen_num) = RustConnection::connect(Some(&g.display)).expect("X11 connect");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let kc_ctrl = pkeys.code_for_keysym(XK_CONTROL_L).unwrap();
    let kc_esc = pkeys.code_for_keysym(XK_ESCAPE).unwrap();
    let kc_of = |ch: char| pkeys.code_for_keysym(ch as u32).unwrap();

    // 1. Verify exact startup geometry at 200% HiDPI (logical 220,140,920,600 -> phys 440,280,1840,1200)
    let st0 = state_json(&sock);
    assert_eq!(st0["win_root_x"], 440, "exact restored x without jump: {st0}");
    assert_eq!(st0["win_root_y"], 280, "exact restored y without jump: {st0}");
    assert_eq!(st0["win_w"], 1840, "exact restored width: {st0}");
    assert_eq!(st0["win_h"], 1200, "exact restored height: {st0}");

    // 2. Search the web (Ctrl+E): triple-click line 1 -> Ctrl+E -> verify exact URL logged!
    let (l1x, l1y) = pos_xy(&sock, 1, 3);
    click_at(&conn, l1x, l1y, 1);
    thread::sleep(Duration::from_millis(35));
    click_at(&conn, l1x, l1y, 1);
    thread::sleep(Duration::from_millis(35));
    click_at(&conn, l1x, l1y, 1);
    thread::sleep(Duration::from_millis(80));
    tap_ctrl_key(&conn, kc_ctrl, kc_of('e'));
    thread::sleep(Duration::from_millis(100));
    let logged = fs::read_to_string(&browser_log).expect("Google search URL must be logged");
    assert_eq!(
        logged.trim(),
        "https://www.google.com/search?q=Rust%20X11%20Notepad"
    );

    // 3. Rich Font Picker: open Format -> Font..., filter to "Noto Mono", select Bold, click OK!
    assert_eq!(ask_sock(&sock, "ACTION fmt_font"), "OK");
    let fdlg = wait_dialog_state(&sock, "font");
    assert!(
        fdlg["total_families"].as_u64().unwrap_or(0) > 10,
        "Font picker must enumerate >10 real system font families: {fdlg}"
    );
    let fam_x = fdlg["fam_input_cx"].as_i64().unwrap() as i16;
    let fam_y = fdlg["fam_input_cy"].as_i64().unwrap() as i16;
    click_at(&conn, fam_x, fam_y, 1);
    thread::sleep(Duration::from_millis(60));
    for ch in ['n', 'o', 't', 'o', ' ', 'm', 'o', 'n', 'o'] {
        tap_key(&conn, kc_of(ch));
    }
    thread::sleep(Duration::from_millis(80));
    let bold_x = fdlg["style_bold_cx"].as_i64().unwrap() as i16;
    let bold_y = fdlg["style_bold_cy"].as_i64().unwrap() as i16;
    click_at(&conn, bold_x, bold_y, 1);
    thread::sleep(Duration::from_millis(80));

    let fdlg2 = wait_dialog_state(&sock, "font");
    assert_eq!(fdlg2["selected_family"], "Noto Mono");
    assert_eq!(fdlg2["selected_style"], "Bold");

    let ok_x = fdlg2["ok_cx"].as_i64().unwrap() as i16;
    let ok_y = fdlg2["ok_cy"].as_i64().unwrap() as i16;
    click_at(&conn, ok_x, ok_y, 1);
    thread::sleep(Duration::from_millis(120));

    let st_font = state_json(&sock);
    assert_eq!(st_font["font_family"], "Noto Mono");
    assert_eq!(st_font["font_style"], "Bold");
    assert!(
        st_font["font_file"].as_str().unwrap_or("").contains('.'),
        "resolved font file must be loaded: {st_font}"
    );

    // 4. Help -> About Notepad & Help -> View Help dialogs render all sections & shortcuts!
    assert_eq!(ask_sock(&sock, "ACTION help_about"), "OK");
    let adlg = wait_dialog_state(&sock, "about");
    assert_eq!(adlg["title"], "About Notepad");
    assert_eq!(adlg["features_count"], 4);
    assert_eq!(adlg["shortcuts_count"], 14);
    tap_key(&conn, kc_esc);
    thread::sleep(Duration::from_millis(100));

    assert_eq!(ask_sock(&sock, "ACTION help_view"), "OK");
    let hdlg = wait_dialog_state(&sock, "help");
    assert_eq!(hdlg["sections_count"], 4);
    assert_eq!(hdlg["shortcuts_count"], 14);
    let hok_x = hdlg["ok_cx"].as_i64().unwrap() as i16;
    let hok_y = hdlg["ok_cy"].as_i64().unwrap() as i16;
    click_at(&conn, hok_x, hok_y, 1);
    thread::sleep(Duration::from_millis(100));

    // 5. Close cleanly via WM_DELETE_WINDOW (unmodified) and verify settings.json persisted font & geometry!
    send_wm_delete_to_focused_or_first(&conn, screen_num);
    let exit = g.app.as_mut().unwrap().wait().expect("wait clean close");
    assert!(exit.success());
    g.app = None;

    let saved_raw = fs::read_to_string(cfg.join("nfua/notepad/settings.json")).unwrap();
    let saved: Value = serde_json::from_str(&saved_raw).unwrap();
    assert_eq!(saved["font_family"], "Noto Mono");
    assert_eq!(saved["font_style"], "Bold");
    assert_eq!(saved["x"], 220);
    assert_eq!(saved["y"], 140);
    assert_eq!(saved["width"], 920);
    assert_eq!(saved["height"], 600);
}

#[test]
fn test_cli_contract_keys_status_get_set() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-notepad-rs"));
    let tmp = env::temp_dir().join(format!("nfua-rust-lab-np-cli-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let cfg_path = tmp.join("settings.json");

    let run = |args: &[&str]| {
        Command::new(&bin)
            .args(args)
            .env("NFUA_NOTEPAD_SETTINGS", &cfg_path)
            .env("NFUA_NOTEPAD_RUNDIR", tmp.join("run"))
            .output()
            .expect("run cli")
    };

    let out_keys = run(&["--keys", "--json"]);
    assert!(out_keys.status.success());
    let kv: Value = serde_json::from_slice(&out_keys.stdout).expect("keys json");
    for k in [
        "wrap", "statusbar", "zoom", "theme", "dark", "super", "code_mode", "restore_unsaved",
        "keep_on_close", "font_family", "font_style", "font_pt", "new_eol",
    ] {
        assert!(kv.get(k).is_some(), "missing key {k}");
    }

    assert!(run(&["--set", "wrap=true"]).status.success());
    assert!(run(&["--set", "theme=light"]).status.success());
    assert!(run(&["--set", "zoom=150"]).status.success());
    assert!(run(&["--set", "code_mode=auto"]).status.success());
    assert_eq!(
        String::from_utf8_lossy(&run(&["--get", "code_mode"]).stdout).trim(),
        "\"auto\""
    );
    assert!(run(&["--set", "code_mode=code"]).status.success());
    assert_eq!(
        String::from_utf8_lossy(&run(&["--get", "super"]).stdout).trim(),
        "true"
    );
    assert!(run(&["--set", "code_mode=plain"]).status.success());
    assert_eq!(
        String::from_utf8_lossy(&run(&["--get", "super"]).stdout).trim(),
        "false"
    );

    let out_get = run(&["--get", "wrap"]);
    assert_eq!(String::from_utf8_lossy(&out_get.stdout).trim(), "true");

    let out_st = run(&["--status"]);
    assert!(out_st.status.success());
    let sv: Value = serde_json::from_slice(&out_st.stdout).expect("status json");
    assert_eq!(sv["app"], "nfua-notepad");
    assert_eq!(sv["theme"], "light");
    assert_eq!(sv["settings"]["wrap"], true);
    assert_eq!(sv["settings"]["zoom"], 150);

    let bad = run(&["--set", "zoom=9999"]);
    assert_eq!(bad.status.code(), Some(2));

    let _ = fs::remove_dir_all(&tmp);
}

/// Regression (manual QA 2026-12-03): Ctrl+navigation keys were decoded as
/// letter shortcuts (`Home` 0xff50 -> 'p' = Print, `Left` -> 'q' = Exit,
/// `Right` -> 's' = Save, `Page_Down` -> 'v' = Paste); End / Up on a wrapped
/// row jumped a row too far or got stuck; the Go To field appended to its
/// prefilled number and took letters.
#[test]
fn test_ctrl_navigation_wrapped_rows_and_goto_field() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-notepad-rs"));
    let mut g = XvfbGuard::start();
    let (home, cfg, rt) = init_isolated_env(
        &g.tmp_dir,
        r#"{"width":1000,"height":640,"x":100,"y":100,"theme":"light","statusbar":true,"wrap":true,"zoom":100}"#,
    );
    let mut body = String::new();
    for i in 1..=12 {
        body.push_str(&format!("row{i} {} END{i}\n", "abcdefghij".repeat(40)));
    }
    let file = g.tmp_dir.join("wrapped.txt");
    fs::write(&file, &body).unwrap();
    let sock = rt.join("notepad-test.sock");
    g.app = Some(spawn_notepad(
        &bin,
        &g.display,
        &home,
        &cfg,
        &rt,
        &sock,
        &[file.to_str().unwrap(), "--standalone"],
        &[],
    ));
    wait_sock_ready(&sock);

    let (conn, _screen_num) = RustConnection::connect(Some(&g.display)).expect("X11 connect");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let kc = |ks: u32| pkeys.code_for_keysym(ks).unwrap_or_else(|| panic!("kc {ks:#x}"));
    let kc_ctrl = kc(XK_CONTROL_L);
    let settle = || thread::sleep(Duration::from_millis(120));

    let (x, y) = pos_xy(&sock, 3, 40);
    click_at(&conn, x, y, 1);
    settle();

    // Ctrl+Home must move to the start, not open the (modal) Print dialog.
    tap_ctrl_key(&conn, kc_ctrl, kc(0xff50));
    settle();
    let st = state_json(&sock);
    assert_eq!((st["cur_line"].as_u64(), st["cur_col"].as_u64()), (Some(1), Some(1)), "{st}");

    // Ctrl+Right = next word (not Save), Ctrl+Left = previous word (not Exit).
    tap_key(&conn, kc('x' as u32));
    settle();
    tap_ctrl_key(&conn, kc_ctrl, kc(0xff53));
    tap_ctrl_key(&conn, kc_ctrl, kc(0xff51));
    settle();
    let st = state_json(&sock);
    assert_eq!(st["modified"], true, "Ctrl+Right must not save: {st}");
    assert_eq!(st["cur_line"], 1, "{st}");
    assert_eq!(fs::read_to_string(&file).unwrap(), body, "file must be untouched");
    // Ctrl+Page Down must not paste.
    tap_ctrl_key(&conn, kc_ctrl, kc(0xff56));
    settle();
    let st = state_json(&sock);
    assert_eq!(st["line_count"], 13, "{st}");
    assert_eq!(st["lines"][0].as_str().unwrap(), format!("x{}", body.lines().next().unwrap()));

    // End on a wrapped row stays on that row: pressing it twice changes nothing,
    // and Home then returns to the row start (not the next row's start).
    let (x, y) = pos_xy(&sock, 2, 20);
    click_at(&conn, x, y, 1);
    settle();
    tap_key(&conn, kc(XK_END));
    settle();
    let end1 = state_json(&sock)["cur_col"].as_u64().unwrap();
    tap_key(&conn, kc(XK_END));
    settle();
    let end2 = state_json(&sock)["cur_col"].as_u64().unwrap();
    assert_eq!(end1, end2, "End must be idempotent on a wrapped row");
    assert!(end1 < 400, "End must stop at the visual row end, got col {end1}");
    tap_key(&conn, kc(0xff50));
    settle();
    let home_col = state_json(&sock)["cur_col"].as_u64().unwrap();
    assert!(home_col <= 20, "Home must return to the row start, got col {home_col}");

    // Up from deep inside line 3 always reaches line 1 (never sticks at a row edge).
    let (x, y) = pos_xy(&sock, 3, 300);
    click_at(&conn, x, y, 1);
    settle();
    tap_key(&conn, kc(XK_END));
    for _ in 0..40 {
        tap_key(&conn, kc(0xff52));
    }
    settle();
    let st = state_json(&sock);
    assert_eq!(st["cur_line"], 1, "Up must reach the first line: {st}");

    // Go To: the prefilled number is replaced by typing, letters are ignored.
    tap_ctrl_key(&conn, kc_ctrl, kc('g' as u32));
    settle();
    for ks in ['a' as u32, '7' as u32, 'q' as u32] {
        tap_key(&conn, kc(ks));
    }
    tap_key(&conn, kc(XK_RETURN));
    settle();
    let st = state_json(&sock);
    assert_eq!(st["bar_mode"], "None", "{st}");
    assert_eq!(st["cur_line"], 7, "Go To must jump to line 7: {st}");
}

#[test]
fn test_live_x11_plain_default_toggle_json_format_and_markdown_preview() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-notepad-rs"));
    let mut g = XvfbGuard::start();
    let (home, cfg, rt) = init_isolated_env(
        &g.tmp_dir,
        r#"{"width":1000,"height":640,"x":100,"y":100,"theme":"dark","statusbar":true,"wrap":false}"#,
    );

    // 1. Plain .txt file starts in classic distraction-free Plain mode (gutter_w == 0)
    let txt_file = g.tmp_dir.join("plain.txt");
    fs::write(&txt_file, "alpha beta gamma\nsecond line\n").unwrap();
    let sock = rt.join("notepad-code-1.sock");
    g.app = Some(spawn_notepad(
        &bin,
        &g.display,
        &home,
        &cfg,
        &rt,
        &sock,
        &[txt_file.to_str().unwrap(), "--standalone"],
        &[],
    ));
    wait_sock_ready(&sock);

    let (conn, _) = RustConnection::connect(Some(&g.display)).expect("X11 connect");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let kc_ctrl = pkeys.code_for_keysym(XK_CONTROL_L).unwrap();
    let kc_shift = pkeys.code_for_keysym(XK_SHIFT_L).unwrap();
    let kc_of = |ch: char| pkeys.code_for_keysym(ch as u32).unwrap();
    let settle = || thread::sleep(Duration::from_millis(90));

    let st = state_json(&sock);
    assert_eq!(st["code_mode"], false, "plain .txt must start in Plain mode");
    assert_eq!(st["gutter_w"], 0);
    assert_eq!(st["lang"], "Plain Text");
    assert!(st["preview_pill_rect"].is_null());

    // 1-click Code pill enables Code mode + gutter cleanly and preserves caret X offset!
    let cx = st["code_pill_rect"]["root_cx"].as_i64().unwrap() as i16;
    let cy = st["code_pill_rect"]["root_cy"].as_i64().unwrap() as i16;
    click_at(&conn, cx, cy, 1);
    settle();
    let st = state_json(&sock);
    assert_eq!(st["code_mode"], true);
    assert!(st["gutter_w"].as_i64().unwrap() > 0);
    assert!(st["text_x0"].as_i64().unwrap() > st["gutter_w"].as_i64().unwrap());

    let (x16, y16) = pos_xy(&sock, 1, 6);
    click_at(&conn, x16, y16, 1);
    settle();
    let st = state_json(&sock);
    assert_eq!((st["cur_line"].as_u64(), st["cur_col"].as_u64()), (Some(1), Some(6)));
    tap_key(&conn, kc_of('x'));
    settle();
    assert_eq!(state_json(&sock)["lines"][0].as_str().unwrap(), "alphax beta gamma");

    // 1-click Plain pill returns to distraction-free mode instantaneously
    let px = st["plain_pill_rect"]["root_cx"].as_i64().unwrap() as i16;
    let py = st["plain_pill_rect"]["root_cy"].as_i64().unwrap() as i16;
    click_at(&conn, px, py, 1);
    settle();
    let st = state_json(&sock);
    assert_eq!(st["code_mode"], false);
    assert_eq!(st["gutter_w"], 0);

    // Ctrl+Shift+M flips Code Mode <-> Plain Mode
    tap_ctrl_shift_key(&conn, kc_ctrl, kc_shift, kc_of('m'));
    settle();
    assert_eq!(state_json(&sock)["code_mode"], true);
    tap_ctrl_shift_key(&conn, kc_ctrl, kc_shift, kc_of('m'));
    settle();
    assert_eq!(state_json(&sock)["code_mode"], false);

    assert_eq!(ask_sock(&sock, "QUIT"), "OK");
    let _ = g.app.take().unwrap().wait();

    // 2. JSON file: non-intrusive auto-suggest + Ctrl+Shift+F 2-space pretty-print + Ctrl+Z undo + invalid safety
    let json_file = g.tmp_dir.join("data.json");
    fs::write(&json_file, r#"{"b":2,"a":[1,true]}"#).unwrap();
    let sock2 = rt.join("notepad-code-2.sock");
    g.app = Some(spawn_notepad(
        &bin,
        &g.display,
        &home,
        &cfg,
        &rt,
        &sock2,
        &[json_file.to_str().unwrap(), "--standalone"],
        &[],
    ));
    wait_sock_ready(&sock2);
    let st = state_json(&sock2);
    assert_eq!(st["code_mode"], false);
    assert_eq!(st["lang"], "JSON");
    assert!(st["status_notice"].as_str().unwrap_or("").contains("JSON detected"));

    tap_ctrl_shift_key(&conn, kc_ctrl, kc_shift, kc_of('f'));
    settle();
    let st = state_json(&sock2);
    assert!(st["line_count"].as_u64().unwrap() >= 5, "Ctrl+Shift+F must pretty-print JSON: {st}");
    assert_eq!(st["lines"][1].as_str().unwrap(), "  \"a\": [");
    assert_eq!(st["status_notice"], "Formatted JSON (2-space indent)");

    tap_ctrl_key(&conn, kc_ctrl, kc_of('z'));
    settle();
    assert_eq!(state_json(&sock2)["lines"][0].as_str().unwrap(), r#"{"b":2,"a":[1,true]}"#);

    // Corrupt JSON and verify Ctrl+Shift+F refuses cleanly without losing text
    let (jx, jy) = pos_xy(&sock2, 1, 1);
    click_at(&conn, jx, jy, 1);
    settle();
    tap_key(&conn, kc_of('z'));
    settle();
    tap_ctrl_shift_key(&conn, kc_ctrl, kc_shift, kc_of('f'));
    settle();
    let st_bad = state_json(&sock2);
    assert_eq!(st_bad["lines"][0].as_str().unwrap(), r#"z{"b":2,"a":[1,true]}"#);
    assert!(st_bad["status_notice"].as_str().unwrap_or("").starts_with("Invalid JSON (Ln "));

    assert_eq!(ask_sock(&sock2, "QUIT"), "OK");
    let _ = g.app.take().unwrap().wait();

    // 3. Markdown file: Code toggle exposes Preview pill -> split preview -> live edit -> Plain closes cleanly
    let md_file = g.tmp_dir.join("notes.md");
    fs::write(&md_file, "# Heading\n\nBody with **bold** and `code`.\n\n- item 1\n---\n").unwrap();
    let sock3 = rt.join("notepad-code-3.sock");
    g.app = Some(spawn_notepad(
        &bin,
        &g.display,
        &home,
        &cfg,
        &rt,
        &sock3,
        &[md_file.to_str().unwrap(), "--standalone"],
        &[],
    ));
    wait_sock_ready(&sock3);
    assert_eq!(state_json(&sock3)["lang"], "Markdown");
    assert!(state_json(&sock3)["preview_pill_rect"].is_null());

    tap_ctrl_shift_key(&conn, kc_ctrl, kc_shift, kc_of('m'));
    settle();
    let st_md = state_json(&sock3);
    assert_eq!(st_md["code_mode"], true);
    let prx = st_md["preview_pill_rect"]["root_cx"].as_i64().unwrap() as i16;
    let pry = st_md["preview_pill_rect"]["root_cy"].as_i64().unwrap() as i16;
    click_at(&conn, prx, pry, 1);
    settle();
    let st_split = state_json(&sock3);
    assert_eq!(st_split["md_preview"], true);
    assert!(!st_split["preview_rect"].is_null(), "split preview pane must render: {st_split}");
    assert!(
        st_split["preview_rect"]["x"].as_i64().unwrap()
            >= st_split["editor_rect"]["x"].as_i64().unwrap()
                + st_split["editor_rect"]["w"].as_i64().unwrap()
    );

    // Live edit in editor while split preview stays active
    let (mx, my) = pos_xy(&sock3, 1, 1);
    click_at(&conn, mx, my, 1);
    settle();
    tap_key(&conn, kc_of('x'));
    settle();
    let st_edited = state_json(&sock3);
    assert_eq!(st_edited["md_preview"], true);
    assert_eq!(st_edited["lines"][0].as_str().unwrap(), "x# Heading");

    // Clicking Plain closes split preview + gutter together
    let ppx = st_split["plain_pill_rect"]["root_cx"].as_i64().unwrap() as i16;
    let ppy = st_split["plain_pill_rect"]["root_cy"].as_i64().unwrap() as i16;
    click_at(&conn, ppx, ppy, 1);
    settle();
    let st_back = state_json(&sock3);
    assert_eq!(st_back["code_mode"], false);
    assert_eq!(st_back["md_preview"], false);
    assert!(st_back["preview_rect"].is_null());
    assert_eq!(st_back["gutter_w"], 0);

    assert_eq!(ask_sock(&sock3, "QUIT"), "OK");
    let _ = g.app.take().unwrap().wait();

    // 4. `code_mode: "auto"` enables Code mode for .rs while keeping .txt distraction-free
    let rs_file = g.tmp_dir.join("main.rs");
    fs::write(&rs_file, "fn main() {}\n").unwrap();
    fs::write(
        cfg.join("nfua/notepad/settings.json"),
        r#"{"width":1000,"height":640,"x":100,"y":100,"theme":"dark","code_mode":"auto"}"#,
    )
    .unwrap();
    let sock4 = rt.join("notepad-code-4.sock");
    g.app = Some(spawn_notepad(
        &bin,
        &g.display,
        &home,
        &cfg,
        &rt,
        &sock4,
        &[rs_file.to_str().unwrap(), "--standalone"],
        &[],
    ));
    wait_sock_ready(&sock4);
    let st_rs = state_json(&sock4);
    assert_eq!(st_rs["lang"], "Rust");
    assert_eq!(st_rs["code_mode"], true);
    assert!(st_rs["gutter_w"].as_i64().unwrap() > 0);
    assert_eq!(ask_sock(&sock4, "QUIT"), "OK");
    let _ = g.app.take().unwrap().wait();

    let sock5 = rt.join("notepad-code-5.sock");
    g.app = Some(spawn_notepad(
        &bin,
        &g.display,
        &home,
        &cfg,
        &rt,
        &sock5,
        &[txt_file.to_str().unwrap(), "--standalone"],
        &[],
    ));
    wait_sock_ready(&sock5);
    let st_txt_auto = state_json(&sock5);
    assert_eq!(st_txt_auto["lang"], "Plain Text");
    assert_eq!(st_txt_auto["code_mode"], false);
    assert_eq!(st_txt_auto["gutter_w"], 0);
    assert_eq!(ask_sock(&sock5, "QUIT"), "OK");
}
