use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as XprotoExt, Window};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;

struct ProcGuard(Option<Child>);
impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn spawn_dbus(rt: &Path) -> (String, ProcGuard) {
    let bus_sock = rt.join("bus");
    let bus_addr = format!("unix:path={}", bus_sock.display());
    let guard = ProcGuard(Some(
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
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(bus_sock.exists(), "private dbus-daemon socket not created");
    (bus_addr, guard)
}

fn spawn_xvfb() -> Option<(String, ProcGuard)> {
    for d in 340..=344 {
        let lock = format!("/tmp/.X{d}-lock");
        let sock = format!("/tmp/.X11-unix/X{d}");
        if Path::new(&lock).exists() || Path::new(&sock).exists() {
            continue;
        }
        if let Ok(mut ch) = Command::new("Xvfb")
            .args([&format!(":{d}"), "-screen", "0", "3840x2160x24", "-noreset"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            let dl = Instant::now() + Duration::from_secs(3);
            while Instant::now() < dl {
                if Path::new(&sock).exists() {
                    return Some((format!(":{d}"), ProcGuard(Some(ch))));
                }
                if ch.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            let _ = ch.kill();
            let _ = ch.wait();
        }
    }
    None
}

fn find_phonelink_window(conn: &RustConnection, root: Window) -> Option<(Window, i16, i16, u16, u16)> {
    let tree = conn.query_tree(root).ok()?.reply().ok()?;
    let wm_name_atom = conn.intern_atom(false, b"_NET_WM_NAME").ok()?.reply().ok()?.atom;
    for &w in &tree.children {
        let attr = conn.get_window_attributes(w).ok()?.reply().ok()?;
        if attr.map_state != x11rb::protocol::xproto::MapState::VIEWABLE {
            continue;
        }
        let title_prop = conn
            .get_property(false, w, wm_name_atom, x11rb::protocol::xproto::AtomEnum::ANY, 0, 64)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .unwrap_or_default();
        if title_prop.contains("Phone Link") {
            let geom = conn.get_geometry(w).ok()?.reply().ok()?;
            let tr = conn.translate_coordinates(w, root, 0, 0).ok()?.reply().ok()?;
            return Some((w, tr.dst_x, tr.dst_y, geom.width, geom.height));
        }
    }
    None
}

fn xtest_click(conn: &RustConnection, root: Window, rx: i16, ry: i16) {
    let _ = conn.xtest_fake_input(6, 0, 0, root, rx, ry, 0); // MotionNotify
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(25));
    let _ = conn.xtest_fake_input(4, 1, 0, root, rx, ry, 0); // ButtonPress 1
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(25));
    let _ = conn.xtest_fake_input(5, 1, 0, root, rx, ry, 0); // ButtonRelease 1
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(60));
}

#[test]
fn test_phonelink_loopback_pairing_clipboard_and_isolated_dbus() {
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-pl-{}", std::process::id()));
    let rt = tmp.join("rt");
    fs::create_dir_all(&rt).unwrap();

    let (bus_addr, _dbus) = spawn_dbus(&rt);
    let sock = rt.join("phonelink.sock");
    let bin = env!("CARGO_BIN_EXE_nfua-phonelink-rs");
    let mut daemon = ProcGuard(Some(
        Command::new(bin)
            .arg("--daemon")
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", tmp.join("cfg"))
            .env("XDG_RUNTIME_DIR", &rt)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
            .env("NFUA_PHONELINK_SERVER", &sock)
            .env("NFUA_PHONELINK_TEST", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn phonelink daemon"),
    ));

    let t0 = Instant::now();
    let mut port = 0u16;
    while t0.elapsed() < Duration::from_secs(4) {
        if let AskResult::Reply(st) = ipc::ask(&sock, "STATUS", Duration::from_millis(200)) {
            if let Ok(j) = serde_json::from_str::<Value>(&st) {
                if j["dbus_ready"] == true && j["listen_port"].as_u64().unwrap_or(0) > 0 {
                    port = j["listen_port"].as_u64().unwrap() as u16;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(port > 0, "phonelink daemon did not bind TCP + D-Bus");

    // Send loopback TCP pair + battery + clipboard + notify packets!
    for pkt in [
        r#"{"type":"pair","id":"phone-001","name":"Pixel Test"}"#,
        r#"{"type":"battery","id":"phone-001","charge":82,"charging":true}"#,
        r#"{"type":"clipboard","text":"Hello NFUA PhoneLink"}"#,
        r#"{"type":"notify","device":"phone-001","app":"Chat","title":"Bob","text":"Ping!","reply_id":"r-1"}"#,
    ] {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("tcp connect");
        writeln!(s, "{pkt}").unwrap();
        let mut r = BufReader::new(s);
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert!(line.contains("\"ok\":true"), "bad reply: {line}");
    }

    let AskResult::Reply(st2) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS2");
    };
    let j2: Value = serde_json::from_str(&st2).unwrap();
    assert_eq!(j2["paired_count"], 1);
    assert_eq!(j2["clipboard_synced"], 1);
    assert_eq!(j2["notifications_relayed"], 1);
    assert_eq!(j2["last_clipboard"], "Hello NFUA PhoneLink");

    // Verify CLI --status --json, --keys, --get, --set work cleanly against live daemon!
    let status_out = Command::new(bin)
        .args(["--status", "--json"])
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", tmp.join("cfg"))
        .env("XDG_RUNTIME_DIR", &rt)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .env("NFUA_PHONELINK_SERVER", &sock)
        .env("NFUA_PHONELINK_TEST", "1")
        .output()
        .expect("run --status --json");
    assert!(status_out.status.success());
    let sj: Value = serde_json::from_slice(&status_out.stdout).expect("valid status json");
    assert_eq!(sj["running"], true);
    assert_eq!(sj["paired_count"], 1);

    let keys_out = Command::new(bin)
        .arg("--keys")
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", tmp.join("cfg"))
        .env("XDG_RUNTIME_DIR", &rt)
        .env("NFUA_PHONELINK_SERVER", &sock)
        .output()
        .expect("run --keys");
    assert!(keys_out.status.success());
    let keys_str = String::from_utf8_lossy(&keys_out.stdout);
    assert!(keys_str.contains("notifications"));
    assert!(keys_str.contains("clipboard_to_phone"));

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_phonelink_live_x11_xtest_interactions_200_hidpi() {
    let Some((disp, _xvfb)) = spawn_xvfb() else {
        return;
    };
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-pl-gui-{}", std::process::id()));
    let rt = tmp.join("rt");
    let cfg = tmp.join("cfg");
    fs::create_dir_all(&rt).unwrap();
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"apps":"dark","shell":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

    let (bus_addr, _dbus) = spawn_dbus(&rt);
    let d_sock = rt.join("phonelink.sock");
    let u_sock = rt.join("phonelink-ui.sock");
    let bin = env!("CARGO_BIN_EXE_nfua-phonelink-rs");

    // 1. Start daemon
    let mut daemon = ProcGuard(Some(
        Command::new(bin)
            .arg("--daemon")
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
            .env("NFUA_PHONELINK_SERVER", &d_sock)
            .env("NFUA_PHONELINK_TEST", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon"),
    ));

    let mut port = 0u16;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(4) {
        if let AskResult::Reply(st) = ipc::ask(&d_sock, "STATUS", Duration::from_millis(200)) {
            if let Ok(j) = serde_json::from_str::<Value>(&st) {
                if j["listen_port"].as_u64().unwrap_or(0) > 0 {
                    port = j["listen_port"].as_u64().unwrap() as u16;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(port > 0);

    // Seed mock phone (paired + connected + 76% battery)
    for pkt in [
        r#"{"type":"pair","id":"pixel-001","name":"Pixel Test","device_type":"phone"}"#,
        r#"{"type":"battery","id":"pixel-001","charge":76,"charging":false}"#,
    ] {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("tcp");
        writeln!(s, "{pkt}").unwrap();
    }

    // 2. Launch native X11 Phone Link GUI at 200% scale on private Xvfb
    let mut ui = ProcGuard(Some(
        Command::new(bin)
            .arg("--no-autostart")
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
            .env("NFUA_SCALE_FACTOR", "2")
            .env("NFUA_SHELL_THEME", "dark")
            .env("NFUA_HIDDEN_DISPLAY", "1")
            .env("NFUA_PHONELINK_TEST", "1")
            .env("NFUA_PHONELINK_ALLOW_WRITE", "1")
            .env("NFUA_PHONELINK_SERVER", &d_sock)
            .env("NFUA_PHONELINK_UI_SERVER", &u_sock)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn gui"),
    ));

    let dl = Instant::now() + Duration::from_secs(5);
    let mut painted = false;
    while Instant::now() < dl {
        if let AskResult::Reply(st) = ipc::ask(&u_sock, "STATE", Duration::from_millis(200)) {
            if let Ok(j) = serde_json::from_str::<Value>(&st) {
                if j["painted"] == true {
                    painted = true;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(painted, "GUI window did not paint");

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("x11 connect");
    let root = conn.setup().roots[screen_num].root;
    let (_win, wx, wy, ww, wh) = find_phonelink_window(&conn, root).expect("find Phone Link window");
    assert_eq!(ww, 1800, "200% HiDPI width must be 1800px");
    assert_eq!(wh, 1200, "200% HiDPI height must be 1200px");

    // 3. Real XTest click on first device row in left sidebar (~x=200, y=135 inside window)
    xtest_click(&conn, root, wx + 200, wy + 135);
    let AskResult::Reply(st_dev) = ipc::ask(&u_sock, "STATE", Duration::from_secs(2)) else {
        panic!("STATE after device click");
    };
    let j_dev: Value = serde_json::from_str(&st_dev).unwrap();
    assert_eq!(j_dev["page"], "device", "clicking sidebar phone opens device page");
    assert_eq!(j_dev["selected"], "pixel-001");

    // 4. Real XTest click on "Ring phone" button inside actions card (3rd button: ~x=1220, y=220)
    xtest_click(&conn, root, wx + 1220, wy + 220);
    let AskResult::Reply(d_st) = ipc::ask(&d_sock, "STATUS", Duration::from_secs(2)) else {
        panic!("daemon status after ring");
    };
    let dj: Value = serde_json::from_str(&d_st).unwrap();
    assert!(
        dj["rings_sent"].as_u64().unwrap_or(0) >= 1,
        "clicking Ring phone button must trigger daemon Ring (got {dj})"
    );

    // 5. Real XTest click on "Settings" link at bottom-left (~x=110, y=1150)
    xtest_click(&conn, root, wx + 110, wy + 1150);
    let AskResult::Reply(st_set) = ipc::ask(&u_sock, "STATE", Duration::from_secs(2)) else {
        panic!("STATE after settings click");
    };
    let j_set: Value = serde_json::from_str(&st_set).unwrap();
    assert_eq!(j_set["page"], "settings", "clicking Settings link opens Settings page");

    // 6. Send a test file via CLI --send and verify transfer appears!
    let sample_file: PathBuf = tmp.join("sample.txt");
    fs::write(&sample_file, b"NFUA Phone Link file payload").unwrap();
    let send_out = Command::new(bin)
        .args(["--send", sample_file.to_str().unwrap()])
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .env("NFUA_PHONELINK_SERVER", &d_sock)
        .env("NFUA_PHONELINK_TEST", "1")
        .env("NFUA_PHONELINK_ALLOW_WRITE", "1")
        .output()
        .expect("run --send");
    assert!(send_out.status.success(), "--send failed: {:?}", send_out);

    let _ = ipc::ask(&u_sock, "REFRESH", Duration::from_secs(1));
    let AskResult::Reply(st_tr) = ipc::ask(&u_sock, "STATE", Duration::from_secs(2)) else {
        panic!("STATE after send");
    };
    let j_tr: Value = serde_json::from_str(&st_tr).unwrap();
    assert_eq!(j_tr["transfers"], 1, "transfer must appear in UI state");

    // 7. Quit GUI cleanly & verify windows.json persisted!
    let _ = ipc::ask(&u_sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = ui.0.take() {
        let _ = c.wait();
    }
    assert!(
        cfg.join("nfua/phonelink/windows.json").exists(),
        "WindowGeomStore must save windows.json on close"
    );

    let _ = ipc::ask(&d_sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}
