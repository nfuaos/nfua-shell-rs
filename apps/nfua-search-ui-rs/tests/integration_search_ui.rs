//! Integration & live X11 `xtest` tests for `nfua-search-ui-rs`.
//!
//! Strictly isolated on private `Xvfb :295..:299` with `HOME`, `XDG_CONFIG_HOME`,
//! `XDG_RUNTIME_DIR`, and `NFUA_SEARCH_*` overrides. Never touches `:0` or live configs.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

struct ProcGuard(Option<Child>);
impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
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

/// Serializes display picking inside this test binary: two tests running in parallel used to
/// both see `:295` free, both spawn Xvfb, and the loser (which exits at once with "server
/// already active") still found the winner's socket, so both daemons shared one display and
/// stole each other's keyboard grab.
static XVFB_PICK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn spawn_xvfb_in_slice() -> (u32, String, ProcGuard) {
    let _pick = XVFB_PICK.lock().unwrap_or_else(|e| e.into_inner());
    for d in 295..=299 {
        if PathBuf::from(format!("/tmp/.X{d}-lock")).exists()
            || PathBuf::from(format!("/tmp/.X11-unix/X{d}")).exists()
        {
            continue;
        }
        let disp = format!(":{d}");
        if let Ok(mut ch) = Command::new("Xvfb")
            .args([&disp, "-screen", "0", "3840x2160x24", "-dpi", "96", "-nolisten", "tcp"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            let xsock = PathBuf::from(format!("/tmp/.X11-unix/X{d}"));
            let t0 = Instant::now();
            while !xsock.exists() && t0.elapsed() < Duration::from_secs(4) {
                if ch.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            // Only accept the display if OUR Xvfb is the one serving it (another process may
            // have won the race for this number and our child already exited).
            if xsock.exists() {
                std::thread::sleep(Duration::from_millis(60));
                if ch.try_wait().ok().flatten().is_none() {
                    return (d, disp, ProcGuard(Some(ch)));
                }
                continue;
            }
            let _ = ch.kill();
            let _ = ch.wait();
        }
    }
    panic!("no free Xvfb display in :295..:299");
}

fn wait_pong(sock: &Path) {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(5) {
        if matches!(ipc::ask(sock, "PING", Duration::from_millis(200)), AskResult::Reply(ref r) if r == "PONG")
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("daemon never replied PONG on {}", sock.display());
}

fn ask_stats(sock: &Path) -> Value {
    let AskResult::Reply(r) = ipc::ask(sock, "STATS", Duration::from_secs(2)) else {
        panic!("STATS failed");
    };
    let json_str = r.strip_prefix("OK ").unwrap_or(&r);
    serde_json::from_str(json_str).expect("valid STATS JSON")
}

fn keycode_for_keysym(conn: &RustConnection, target: u32) -> u8 {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let rep = conn.get_keyboard_mapping(min_kc, count).unwrap().reply().unwrap();
    let per = rep.keysyms_per_keycode as usize;
    for i in 0..count as usize {
        if rep.keysyms.get(i * per).copied() == Some(target) {
            return min_kc + i as u8;
        }
    }
    panic!("keysym 0x{target:x} not found in keymap");
}

fn send_key(conn: &RustConnection, keysym: u32) {
    let kc = keycode_for_keysym(conn, keysym);
    conn.xtest_fake_input(x11rb::protocol::xproto::KEY_PRESS_EVENT, kc, 0, x11rb::NONE, 0, 0, 0)
        .unwrap();
    conn.xtest_fake_input(x11rb::protocol::xproto::KEY_RELEASE_EVENT, kc, 0, x11rb::NONE, 0, 0, 0)
        .unwrap();
    conn.sync().unwrap();
}

fn send_click(conn: &RustConnection, root_x: i16, root_y: i16, button: u8) {
    conn.xtest_fake_input(x11rb::protocol::xproto::MOTION_NOTIFY_EVENT, 0, 0, x11rb::NONE, root_x, root_y, 0)
        .unwrap();
    conn.xtest_fake_input(x11rb::protocol::xproto::BUTTON_PRESS_EVENT, button, 0, x11rb::NONE, 0, 0, 0)
        .unwrap();
    conn.xtest_fake_input(x11rb::protocol::xproto::BUTTON_RELEASE_EVENT, button, 0, x11rb::NONE, 0, 0, 0)
        .unwrap();
    conn.sync().unwrap();
}

#[test]
fn test_search_ui_calc_query_shot_and_shm_drop() {
    let (_d, disp, _xvfb) = spawn_xvfb_in_slice();
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-sui-a-{}", std::process::id()));
    let rt = tmp.join("rt");
    let cfg = tmp.join("cfg");
    fs::create_dir_all(&rt).unwrap();
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

    let sock = rt.join("search-ui.sock");
    let shot = tmp.join("search-ui.png");
    let bin = env!("CARGO_BIN_EXE_nfua-search-ui-rs");
    let mut daemon = ProcGuard(Some(
        Command::new(bin)
            .arg("--daemon")
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("NFUA_SEARCH_FLYOUT_SOCKET", &sock)
            .env("NFUA_SEARCH_SOCKET", rt.join("offline-searchd.sock"))
            .env("NFUA_SEARCH_UI_TEST", "1")
            .env("NFUA_SEARCH_DRYRUN", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn search-ui daemon"),
    ));

    wait_pong(&sock);

    // Startup hidden SHM = 0
    let j0 = ask_stats(&sock);
    assert_eq!(j0["visible"], false);
    assert_eq!(j0["shm_bytes"], 0);

    // Math query opens panel & evaluates live even when searchd is offline
    assert!(matches!(
        ipc::ask(&sock, "QUERY 240*16", Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    std::thread::sleep(Duration::from_millis(60));
    let j1 = ask_stats(&sock);
    assert_eq!(j1["visible"], true);
    assert_eq!(j1["selected_name"], "= 3840");
    assert!(j1["hits"].as_u64().unwrap_or(0) >= 1);
    assert!(j1["shm_bytes"].as_u64().unwrap_or(0) > 0);

    assert!(matches!(
        ipc::ask(&sock, &format!("SHOT {}", shot.display()), Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    assert!(shot.is_file() && fs::metadata(&shot).unwrap().len() > 2000);

    // Hide drops SHM back to 0!
    assert!(matches!(
        ipc::ask(&sock, "HIDE", Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    let j2 = ask_stats(&sock);
    assert_eq!(j2["visible"], false);
    assert_eq!(j2["shm_bytes"], 0);

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_search_ui_live_xtest_searchd_typing_navigation_click_and_escape() {
    let (_d, disp, _xvfb) = spawn_xvfb_in_slice();
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-sui-b-{}", std::process::id()));
    let rt = tmp.join("rt");
    let cfg = tmp.join("cfg");
    let docs = tmp.join("Documents");
    fs::create_dir_all(rt.join("nfua/taskbar")).unwrap();
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(&docs).unwrap();

    let f1 = docs.join("Project Plan.txt");
    fs::write(&f1, "NFUA OS roadmap\n").unwrap();
    let f1_str = f1.to_string_lossy().into_owned();
    let docs_str = docs.to_string_lossy().into_owned();

    // Taskbar geometry at bottom of 3840x2160 @ 200%
    fs::write(
        rt.join("nfua/taskbar/geometry.json"),
        r#"{"version":1,"edge":"bottom","scale":2.0,"monitor":[0,0,3840,2160],"rect":[0,2080,3840,80],"parts":{"start":[0,2080,96,80],"search":[96,2080,96,80]}}"#,
    )
    .unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

    // Spawn mock searchd speaking exact searchd.py / nfua-searchd-rs JSON-lines protocol
    let ssock = rt.join("mock-searchd.sock");
    let listener = UnixListener::bind(&ssock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop_srv = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_srv);
    let f1_clone = f1_str.clone();
    let docs_clone = docs_str.clone();
    let srv_thread = std::thread::spawn(move || {
        while !stop_clone.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    while !stop_clone.load(Ordering::SeqCst) {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) => break,
                            Ok(_) => {
                                let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
                                let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
                                let op = req.get("op").and_then(Value::as_str).unwrap_or("");
                                let resp = match op {
                                    "home" => json!({
                                        "id": id, "ok": true,
                                        "apps": [
                                            {"type": "app", "key": "app:nfua-explorer", "name": "File Explorer", "icon": "nfua-explorer", "argv": ["nfua-explorer"]},
                                            {"type": "app", "key": "app:nfua-calc", "name": "Calculator", "icon": "nfua-calc", "argv": ["nfua-calc"]}
                                        ],
                                        "recent": [
                                            {"type": "file", "key": format!("file:{f1_clone}"), "name": "Project Plan.txt", "path": f1_clone, "dir": docs_clone, "kind": "doc", "cat": "documents", "size": 16, "mtime": 1796169600}
                                        ],
                                        "searches": ["plan"]
                                    }),
                                    "status" => json!({
                                        "id": id, "ok": true,
                                        "indexer": {"state": "idle", "entries": 1234, "manual_pause": false},
                                        "stats": {"entries": 1234}
                                    }),
                                    "search" => {
                                        let q = req.get("q").and_then(Value::as_str).unwrap_or("");
                                        let cat = req.get("cat").and_then(Value::as_str).unwrap_or("all");
                                        let doc_item = json!({
                                            "type": "file", "key": format!("file:{f1_clone}"), "name": "Project Plan.txt",
                                            "path": f1_clone, "dir": docs_clone, "kind": "doc", "cat": "documents",
                                            "size": 16, "mtime": 1796169600, "content": true
                                        });
                                        let app_item = json!({
                                            "type": "app", "key": "app:nfua-notepad", "name": "Notepad",
                                            "icon": "nfua-notepad", "argv": ["nfua-notepad"]
                                        });
                                        if cat == "all" {
                                            json!({
                                                "id": id, "ok": true, "q": q, "cat": cat,
                                                "best": doc_item,
                                                "groups": [
                                                    {"cat": "apps", "title": "Apps", "items": [app_item], "more": 0}
                                                ],
                                                "items": [], "took_ms": 0.25, "state": "idle"
                                            })
                                        } else {
                                            json!({
                                                "id": id, "ok": true, "q": q, "cat": cat,
                                                "best": doc_item,
                                                "groups": [],
                                                "items": [doc_item],
                                                "took_ms": 0.21, "state": "idle"
                                            })
                                        }
                                    }
                                    "snippet" => json!({
                                        "id": id, "ok": true,
                                        "lines": ["NFUA OS roadmap"]
                                    }),
                                    _ => json!({"id": id, "ok": true}),
                                };
                                let _ = writeln!(stream, "{resp}");
                            }
                            Err(_) => {}
                        }
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    });

    let fsock = rt.join("flyout.sock");
    let bin = env!("CARGO_BIN_EXE_nfua-search-ui-rs");
    let mut daemon = ProcGuard(Some(
        Command::new(bin)
            .arg("--daemon")
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("NFUA_SEARCH_FLYOUT_SOCKET", &fsock)
            .env("NFUA_SEARCH_SOCKET", &ssock)
            .env("NFUA_TASKBAR_GEOMETRY_FILE", rt.join("nfua/taskbar/geometry.json"))
            .env("NFUA_SEARCH_UI_TEST", "1")
            .env("NFUA_SEARCH_DRYRUN", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn search-ui daemon"),
    ));

    wait_pong(&fsock);

    // 1. SHOW -> anchored cleanly above bottom taskbar (x=96, y=2080-1292=788, 790x646)
    assert!(matches!(ipc::ask(&fsock, "SHOW", Duration::from_secs(2)), AskResult::Reply(ref r) if r == "OK"));
    std::thread::sleep(Duration::from_millis(80));
    let st = ask_stats(&fsock);
    assert_eq!(st["visible"], true);
    assert_eq!(st["online"], true);
    assert_eq!(st["geometry"], json!([96, 788, 790, 646]));
    assert_eq!(st["selected_name"], "File Explorer");

    // 2. Real X11 XTEST typing: "plan"
    let (conn, _) = RustConnection::connect(Some(&disp)).unwrap();
    for ks in [0x0070u32, 0x006c, 0x0061, 0x006e] {
        send_key(&conn, ks);
        std::thread::sleep(Duration::from_millis(15));
    }
    std::thread::sleep(Duration::from_millis(80));
    let st = ask_stats(&fsock);
    assert_eq!(st["text"], "plan");
    assert_eq!(st["selected_name"], "Project Plan.txt");
    assert_eq!(st["actions"], json!(["open", "location", "copy"]));

    // 3. Real X11 Down arrow moves selection to Notepad
    send_key(&conn, 0xff54);
    std::thread::sleep(Duration::from_millis(40));
    let st = ask_stats(&fsock);
    assert_eq!(st["selected_name"], "Notepad");

    // 4. Real X11 Tab switches category tab from All -> Apps
    send_key(&conn, 0xff09);
    std::thread::sleep(Duration::from_millis(60));
    let st = ask_stats(&fsock);
    assert_eq!(st["tab"], "apps");

    // 5. Real X11 Right arrow enters right preview pane focus, Left exits
    send_key(&conn, 0xff53);
    std::thread::sleep(Duration::from_millis(40));
    let st = ask_stats(&fsock);
    assert_eq!(st["pane_focus"], true);
    send_key(&conn, 0xff51);
    std::thread::sleep(Duration::from_millis(40));
    let st = ask_stats(&fsock);
    assert_eq!(st["pane_focus"], false);

    // 6. Real X11 mouse click on "Documents" tab (window at x=96, y=788; Documents tab around logical x=140, y=23 -> root px (96 + 280, 788 + 46))
    send_click(&conn, 96 + 280, 788 + 46, 1);
    std::thread::sleep(Duration::from_millis(60));
    let st = ask_stats(&fsock);
    assert_eq!(st["tab"], "documents");

    // 7. Real X11 Escape key closes flyout and drops SHM back to 0!
    send_key(&conn, 0xff1b);
    std::thread::sleep(Duration::from_millis(60));
    let st = ask_stats(&fsock);
    assert_eq!(st["visible"], false);
    assert_eq!(st["shm_bytes"], 0);

    // 8. Protocol P1 BOX mode works end-to-end
    assert!(matches!(ipc::ask(&fsock, "BOX 96 2080 480 80", Duration::from_secs(2)), AskResult::Reply(ref r) if r == "OK"));
    assert!(matches!(ipc::ask(&fsock, "BOXTEXT 12*12", Duration::from_secs(2)), AskResult::Reply(ref r) if r == "OK"));
    std::thread::sleep(Duration::from_millis(60));
    let st = ask_stats(&fsock);
    assert_eq!(st["visible"], true);
    assert_eq!(st["text"], "12*12");
    assert!(matches!(ipc::ask(&fsock, "BOXCLOSE", Duration::from_secs(2)), AskResult::Reply(ref r) if r == "OK"));
    let st = ask_stats(&fsock);
    assert_eq!(st["visible"], false);
    assert_eq!(st["shm_bytes"], 0);

    let _ = ipc::ask(&fsock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    stop_srv.store(true, Ordering::SeqCst);
    let _ = srv_thread.join();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_search_ui_cli_hooks_and_usage_error() {
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-sui-c-{}", std::process::id()));
    let cfg = tmp.join("cfg");
    let rt = tmp.join("rt");
    fs::create_dir_all(&cfg).unwrap();
    fs::create_dir_all(&rt).unwrap();
    let bin = env!("CARGO_BIN_EXE_nfua-search-ui-rs");

    // Unknown flag exits 2 cleanly (never triggers TOGGLE)
    let bad = Command::new(bin)
        .arg("--nonexistent-flag")
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));

    // --keys --json
    let keys = Command::new(bin)
        .args(["--keys", "--json"])
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .output()
        .unwrap();
    assert!(keys.status.success());
    let kj: Value = serde_json::from_slice(&keys.stdout).unwrap();
    assert!(kj.get("memory_cap").is_some());
    assert!(kj.get("flyout.layout").is_some());

    // --set and --get
    let set = Command::new(bin)
        .args(["--set", "flyout.layout=compact"])
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .output()
        .unwrap();
    assert!(set.status.success());

    let get = Command::new(bin)
        .args(["--get", "flyout.layout"])
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .output()
        .unwrap();
    assert!(get.status.success());
    let gv: Value = serde_json::from_slice(&get.stdout).unwrap();
    assert_eq!(gv, json!("compact"));

    // --status JSON
    let st = Command::new(bin)
        .arg("--status")
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .output()
        .unwrap();
    assert!(st.status.success());
    let sj: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(sj["settings"]["flyout.layout"], "compact");
    assert_eq!(sj["running"], false);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_search_ui_xtest_clipboard_roundtrip_and_click_outside_dismiss() {
    let (_d, disp, _xvfb) = spawn_xvfb_in_slice();
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-sui-d-{}", std::process::id()));
    let rt = tmp.join("rt");
    let cfg = tmp.join("cfg");
    fs::create_dir_all(&rt).unwrap();
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

    let fsock = rt.join("flyout-clip.sock");
    let bin = env!("CARGO_BIN_EXE_nfua-search-ui-rs");
    let mut daemon = ProcGuard(Some(
        Command::new(bin)
            .arg("--daemon")
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("NFUA_SEARCH_FLYOUT_SOCKET", &fsock)
            .env("NFUA_SEARCH_SOCKET", rt.join("offline-searchd.sock"))
            .env("NFUA_SEARCH_UI_TEST", "1")
            .env("NFUA_SEARCH_DRYRUN", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn search-ui daemon"),
    ));

    wait_pong(&fsock);

    // Open with "abc"
    assert!(matches!(ipc::ask(&fsock, "QUERY abc", Duration::from_secs(2)), AskResult::Reply(ref r) if r == "OK"));
    std::thread::sleep(Duration::from_millis(60));
    let (conn, _) = RustConnection::connect(Some(&disp)).unwrap();

    let ctrl_kc = keycode_for_keysym(&conn, 0xffe3); // Control_L
    let a_kc = keycode_for_keysym(&conn, 0x0061);
    let c_kc = keycode_for_keysym(&conn, 0x0063);
    let v_kc = keycode_for_keysym(&conn, 0x0076);
    let bs_kc = keycode_for_keysym(&conn, 0xff08);

    // Ctrl+A, Ctrl+C
    for &k in &[a_kc, c_kc] {
        conn.xtest_fake_input(x11rb::protocol::xproto::KEY_PRESS_EVENT, ctrl_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
        conn.xtest_fake_input(x11rb::protocol::xproto::KEY_PRESS_EVENT, k, 0, x11rb::NONE, 0, 0, 0).unwrap();
        conn.xtest_fake_input(x11rb::protocol::xproto::KEY_RELEASE_EVENT, k, 0, x11rb::NONE, 0, 0, 0).unwrap();
        conn.xtest_fake_input(x11rb::protocol::xproto::KEY_RELEASE_EVENT, ctrl_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
        conn.sync().unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }

    // Backspace clears selected text
    conn.xtest_fake_input(x11rb::protocol::xproto::KEY_PRESS_EVENT, bs_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.xtest_fake_input(x11rb::protocol::xproto::KEY_RELEASE_EVENT, bs_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(ask_stats(&fsock)["text"], "");

    // Ctrl+V pastes "abc" back from ClipboardManager!
    conn.xtest_fake_input(x11rb::protocol::xproto::KEY_PRESS_EVENT, ctrl_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.xtest_fake_input(x11rb::protocol::xproto::KEY_PRESS_EVENT, v_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.xtest_fake_input(x11rb::protocol::xproto::KEY_RELEASE_EVENT, v_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.xtest_fake_input(x11rb::protocol::xproto::KEY_RELEASE_EVENT, ctrl_kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(ask_stats(&fsock)["text"], "abc");

    // Click outside window (at 3000, 100 on 3840x2160 screen) -> popup closes cleanly!
    send_click(&conn, 3000, 100, 1);
    std::thread::sleep(Duration::from_millis(60));
    let st = ask_stats(&fsock);
    assert_eq!(st["visible"], false);
    assert_eq!(st["shm_bytes"], 0);

    let _ = ipc::ask(&fsock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}

/// Manual-QA regressions (2026-12-03):
/// 1. A keyboard remap after the daemon started (layout switch, `setxkbmap`, a tool binding a
///    spare keycode) must be picked up: the daemon used to keep its startup keymap forever, so
///    keys on the remapped keycode typed nothing.
/// 2. Rows activate on the RELEASE over the same row; pressing a row and dragging away cancels
///    (it used to launch on the press).
#[test]
fn test_search_ui_live_keymap_reload_and_click_on_release() {
    let (_d, disp, _xvfb) = spawn_xvfb_in_slice();
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-sui-e-{}", std::process::id()));
    let rt = tmp.join("rt");
    let cfg = tmp.join("cfg");
    fs::create_dir_all(&rt).unwrap();
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

    let fsock = rt.join("flyout-remap.sock");
    let bin = env!("CARGO_BIN_EXE_nfua-search-ui-rs");
    let mut daemon = ProcGuard(Some(
        Command::new(bin)
            .arg("--daemon")
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("XDG_DATA_HOME", tmp.join("data"))
            .env("XDG_DATA_DIRS", tmp.join("no-system-apps"))
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("NFUA_SEARCH_FLYOUT_SOCKET", &fsock)
            .env("NFUA_SEARCH_SOCKET", rt.join("offline-searchd.sock"))
            .env("NFUA_SEARCH_UI_TEST", "1")
            .env("NFUA_SEARCH_DRYRUN", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn search-ui daemon"),
    ));
    wait_pong(&fsock);

    assert!(matches!(ipc::ask(&fsock, "QUERY 2+2", Duration::from_secs(2)), AskResult::Reply(ref r) if r == "OK"));
    std::thread::sleep(Duration::from_millis(80));
    let st = ask_stats(&fsock);
    assert_eq!(st["visible"], true);
    assert_eq!(st["text"], "2+2");

    let (conn, _) = RustConnection::connect(Some(&disp)).unwrap();

    // --- 1. Remap a spare (empty) keycode to Cyrillic ze AFTER the daemon started ---
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let rep = conn.get_keyboard_mapping(min_kc, count).unwrap().reply().unwrap();
    let per = rep.keysyms_per_keycode as usize;
    let spare = (0..count as usize)
        .rev()
        .find(|&i| rep.keysyms[i * per..(i + 1) * per].iter().all(|&k| k == 0))
        .map(|i| min_kc + i as u8)
        .expect("a spare keycode");
    let mut syms = vec![0u32; per];
    syms[0] = 0x06da; // Cyrillic_ze
    syms[1] = 0x06fa; // Cyrillic_ZE
    conn.change_keyboard_mapping(1, spare, per as u8, &syms).unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    // Put the caret at the end (QUERY leaves it there) and type the remapped key
    conn.xtest_fake_input(x11rb::protocol::xproto::KEY_PRESS_EVENT, spare, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.xtest_fake_input(x11rb::protocol::xproto::KEY_RELEASE_EVENT, spare, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(ask_stats(&fsock)["text"], "2+2з", "remapped key must type through the fresh keymap");

    // Back to a clean calculator query
    let bs = keycode_for_keysym(&conn, 0xff08);
    conn.xtest_fake_input(x11rb::protocol::xproto::KEY_PRESS_EVENT, bs, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.xtest_fake_input(x11rb::protocol::xproto::KEY_RELEASE_EVENT, bs, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let st = ask_stats(&fsock);
    assert_eq!(st["text"], "2+2");
    assert_eq!(st["selected_name"], "= 4");

    // --- 2. Click on release: press the best-match row, drag off it, release -> nothing ---
    let g = st["geometry"].as_array().unwrap();
    let (wx, wy) = (g[0].as_i64().unwrap() as i16, g[1].as_i64().unwrap() as i16);
    // Best match row sits at logical y ~84..146 inside the list (x 0..330)
    let (row_x, row_y) = (wx + 2 * 150, wy + 2 * 115);
    let mv = |x: i16, y: i16| {
        conn.xtest_fake_input(x11rb::protocol::xproto::MOTION_NOTIFY_EVENT, 0, 0, x11rb::NONE, x, y, 0)
            .unwrap();
        conn.sync().unwrap();
        std::thread::sleep(Duration::from_millis(30));
    };
    let btn = |press: bool| {
        let t = if press {
            x11rb::protocol::xproto::BUTTON_PRESS_EVENT
        } else {
            x11rb::protocol::xproto::BUTTON_RELEASE_EVENT
        };
        conn.xtest_fake_input(t, 1, 0, x11rb::NONE, 0, 0, 0).unwrap();
        conn.sync().unwrap();
        std::thread::sleep(Duration::from_millis(60));
    };
    mv(row_x, row_y);
    btn(true);
    assert_eq!(ask_stats(&fsock)["visible"], true, "a press alone must not activate the row");
    mv(row_x, wy + 2 * 400); // empty list area below the rows
    btn(false);
    let st = ask_stats(&fsock);
    assert_eq!(st["visible"], true, "dragging off the row before release cancels the click");

    // A real click (press + release on the row) activates: calc result -> Copy -> flyout closes
    mv(row_x, row_y);
    btn(true);
    btn(false);
    let st = ask_stats(&fsock);
    assert_eq!(st["visible"], false);

    let _ = ipc::ask(&fsock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}

fn read_x11_clipboard(disp: &str) -> Option<String> {
    use x11rb::protocol::xproto::{AtomEnum, CreateWindowAux, EventMask, WindowClass};
    let (conn, screen_num) = RustConnection::connect(Some(disp)).ok()?;
    let root = conn.setup().roots[screen_num].root;
    let win = conn.generate_id().ok()?;
    conn.create_window(
        x11rb::COPY_FROM_PARENT as u8,
        win,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .ok()?;
    let clip_atom = conn.intern_atom(false, b"CLIPBOARD").ok()?.reply().ok()?.atom;
    let utf8_atom = conn.intern_atom(false, b"UTF8_STRING").ok()?.reply().ok()?.atom;
    let prop_atom = conn.intern_atom(false, b"NFUA_TEST_CLIP").ok()?.reply().ok()?.atom;
    conn.convert_selection(win, clip_atom, utf8_atom, prop_atom, x11rb::CURRENT_TIME)
        .ok()?;
    conn.flush().ok()?;

    let dl = Instant::now() + Duration::from_millis(600);
    while Instant::now() < dl {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            if let x11rb::protocol::Event::SelectionNotify(sn) = ev {
                if sn.property == x11rb::NONE {
                    return None;
                }
                let rep = conn
                    .get_property(true, win, sn.property, AtomEnum::ANY, 0, 4096)
                    .ok()?
                    .reply()
                    .ok()?;
                return Some(String::from_utf8_lossy(&rep.value).into_owned());
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

fn decode_png_rgb_counts(path: &Path, target: (u8, u8, u8)) -> usize {
    let f = fs::File::open(path).unwrap();
    let mut dec = png::Decoder::new(std::io::BufReader::new(f));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().unwrap();
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    let raw = &buf[..info.buffer_size()];
    let step = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        other => panic!("unexpected PNG color type: {other:?}"),
    };
    raw.chunks_exact(step)
        .filter(|px| (px[0], px[1], px[2]) == target)
        .count()
}

#[test]
fn test_search_ui_power_palette_xtest_color_unit_clipboard_warm_cream_and_commands() {
    let (_d, disp, _xvfb) = spawn_xvfb_in_slice();
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-sui-pp-{}", std::process::id()));
    let rt = tmp.join("rt");
    let cfg = tmp.join("cfg");
    fs::create_dir_all(&rt).unwrap();
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();

    // Activate Warm Cream preset (`modern_colors`, light mode, Modern style)
    let warm = nfua_common_rs::themes_gallery::find_theme("warm-cream").unwrap();
    nfua_common_rs::themes_gallery::apply_theme_to_config_dir(warm, &cfg.join("nfua")).unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

    let fsock = rt.join("flyout-pp.sock");
    let shot_color = tmp.join("shot-color.png");
    let bin = env!("CARGO_BIN_EXE_nfua-search-ui-rs");
    let mut daemon = ProcGuard(Some(
        Command::new(bin)
            .arg("--daemon")
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("NFUA_SEARCH_FLYOUT_SOCKET", &fsock)
            .env("NFUA_SEARCH_SOCKET", rt.join("offline-searchd.sock"))
            .env("NFUA_SEARCH_UI_TEST", "1")
            .env("NFUA_SEARCH_DRYRUN", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn search-ui daemon"),
    ));
    wait_pong(&fsock);

    let (conn, _) = RustConnection::connect(Some(&disp)).unwrap();

    // 1. Live #HEX Color Swatch + Warm Cream modern_colors surfaces + SHOT PNG verification
    assert!(matches!(
        ipc::ask(&fsock, "QUERY #0078D7", Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    std::thread::sleep(Duration::from_millis(80));
    let st = ask_stats(&fsock);
    assert_eq!(st["visible"], true);
    assert_eq!(st["selected_name"], "#0078D7");
    assert_eq!(st["theme"], "light");
    assert_eq!(st["ui_style"], "modern");
    assert_eq!(st["actions"], json!(["copy", "copy_alt", "copy_third"]));

    assert!(matches!(
        ipc::ask(&fsock, &format!("SHOT {}", shot_color.display()), Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    // Verify BOTH Warm Cream canvas (#faf5eb) AND #0078D7 visual swatch square pixels in PNG!
    assert!(
        decode_png_rgb_counts(&shot_color, (0xfa, 0xf5, 0xeb)) > 50_000,
        "Warm Cream canvas #faf5eb missing from live SHOT"
    );
    assert!(
        decode_png_rgb_counts(&shot_color, (0x00, 0x78, 0xd7)) > 15_000,
        "#0078D7 swatch preview pixels missing from live SHOT"
    );

    // Press Return -> copies #0078D7 straight to X11 CLIPBOARD and hides!
    send_key(&conn, 0xff0d);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(ask_stats(&fsock)["visible"], false);
    assert_eq!(read_x11_clipboard(&disp).as_deref(), Some("#0078D7"));

    // 2. Data transfer converter (`1000 mbps to mb/s`) -> Enter copies "125 MB/s" to X11 CLIPBOARD!
    assert!(matches!(
        ipc::ask(&fsock, "QUERY 1000 mbps to mb/s", Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    std::thread::sleep(Duration::from_millis(80));
    let st_u = ask_stats(&fsock);
    assert_eq!(st_u["selected_name"], "= 125 MB/s");
    assert_eq!(st_u["actions"], json!(["copy", "copy_alt"]));
    send_key(&conn, 0xff0d);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(ask_stats(&fsock)["visible"], false);
    assert_eq!(read_x11_clipboard(&disp).as_deref(), Some("125 MB/s"));

    // 3. 1-keypress OS commands (`theme sakura`, `lang uk`, `wallpaper borealis`) execute safely in dry-run
    for (query, exp_name, exp_cmd) in [
        ("theme sakura", "Sakura Pastel", vec!["power-cmd", "theme", "sakura-pastel"]),
        ("lang uk", "Ukrainian · Українська [uk]", vec!["power-cmd", "lang", "uk"]),
        ("wallpaper borealis", "Aurora Borealis (Live)", vec!["power-cmd", "wallpaper", "borealis"]),
    ] {
        assert!(matches!(
            ipc::ask(&fsock, &format!("QUERY {query}"), Duration::from_secs(2)),
            AskResult::Reply(ref r) if r == "OK"
        ));
        std::thread::sleep(Duration::from_millis(80));
        let st_c = ask_stats(&fsock);
        assert_eq!(st_c["selected_name"], exp_name, "{query}: {st_c}");
        assert_eq!(st_c["actions"], json!(["apply", "open_settings"]));
        send_key(&conn, 0xff0d);
        std::thread::sleep(Duration::from_millis(60));
        let after = ask_stats(&fsock);
        assert_eq!(after["visible"], false);
        assert!(
            after["launched"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry == &json!(exp_cmd)),
            "expected {exp_cmd:?} in launched: {after}"
        );
    }

    let _ = ipc::ask(&fsock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}
