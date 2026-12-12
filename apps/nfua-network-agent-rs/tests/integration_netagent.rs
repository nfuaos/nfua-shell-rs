use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;

static NEXT_DISP: AtomicU32 = AtomicU32::new(350);

struct ProcGuard(Option<Child>);
impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let pid = c.id() as libc::pid_t;
            if pid > 1 {
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
                let dl = Instant::now() + Duration::from_millis(800);
                while Instant::now() < dl {
                    if c.try_wait().ok().flatten().is_some() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn free_display_350() -> u32 {
    for _ in 0..20 {
        let d = NEXT_DISP.fetch_add(1, Ordering::Relaxed);
        if d > 369 {
            break;
        }
        if !PathBuf::from(format!("/tmp/.X{d}-lock")).exists()
            && !PathBuf::from(format!("/tmp/.X11-unix/X{d}")).exists()
        {
            return d;
        }
    }
    panic!("no free Xvfb display in :350..:369");
}

fn spawn_xvfb(disp_n: u32) -> ProcGuard {
    let disp = format!(":{disp_n}");
    let g = ProcGuard(Some(
        Command::new("prlimit")
            .args([
                "--core=1:1",
                "Xvfb",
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
    ));
    let xsock = PathBuf::from(format!("/tmp/.X11-unix/X{disp_n}"));
    let t0 = Instant::now();
    while !xsock.exists() && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(xsock.exists(), "Xvfb :{disp_n} failed to start");
    g
}

fn status_json(sock: &Path) -> Option<Value> {
    if let AskResult::Reply(st) = ipc::ask(sock, "STATUS", Duration::from_millis(400)) {
        serde_json::from_str::<Value>(&st).ok()
    } else {
        None
    }
}

fn wait_status<F: Fn(&Value) -> bool>(sock: &Path, timeout: Duration, pred: F) -> Value {
    let t0 = Instant::now();
    while t0.elapsed() < timeout {
        if let Some(v) = status_json(sock) {
            if pred(&v) {
                return v;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let last = status_json(sock);
    panic!("wait_status timed out; last={last:?}");
}

fn xtest_click(conn: &RustConnection, x: i16, y: i16, button: u8) {
    let root = conn.setup().roots[0].root;
    conn.xtest_fake_input(6, 0, 0, root, x, y, 0).unwrap(); // MotionNotify
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    conn.xtest_fake_input(4, button, 0, root, x, y, 0).unwrap(); // ButtonPress
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    conn.xtest_fake_input(5, button, 0, root, x, y, 0).unwrap(); // ButtonRelease
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(35));
}

fn xtest_type_ascii(conn: &RustConnection, text: &str) {
    let pkeys = nfua_common_rs::shm_surface::PhysicalKeys::from_connection(conn);
    let shift_kc = pkeys.code_for_keysym(0xffe1).unwrap_or(50);
    let root = conn.setup().roots[0].root;
    for ch in text.chars() {
        let ks = ch as u32;
        if let Some(kc) = pkeys.code_for_keysym(ks) {
            let need_shift = ch.is_ascii_uppercase() || "!@#$%^&*()_+{}|:\"<>?~".contains(ch);
            if need_shift {
                conn.xtest_fake_input(2, shift_kc, 0, root, 0, 0, 0).unwrap();
            }
            conn.xtest_fake_input(2, kc, 0, root, 0, 0, 0).unwrap();
            conn.xtest_fake_input(3, kc, 0, root, 0, 0, 0).unwrap();
            if need_shift {
                conn.xtest_fake_input(3, shift_kc, 0, root, 0, 0, 0).unwrap();
            }
            conn.flush().unwrap();
            std::thread::sleep(Duration::from_millis(12));
        }
    }
}

fn xtest_keysym(conn: &RustConnection, keysym: u32) {
    let pkeys = nfua_common_rs::shm_surface::PhysicalKeys::from_connection(conn);
    let root = conn.setup().roots[0].root;
    let kc = pkeys.code_for_keysym(keysym).expect("keysym mapping");
    conn.xtest_fake_input(2, kc, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, kc, 0, root, 0, 0, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(25));
}

fn rect_center(v: &Value) -> (i16, i16) {
    let x = v["x"].as_i64().unwrap() + v["w"].as_i64().unwrap() / 2;
    let y = v["y"].as_i64().unwrap() + v["h"].as_i64().unwrap() / 2;
    (x as i16, y as i16)
}

#[test]
fn test_network_agent_dbus_secret_roundtrip_and_flyout_live_xtest() {
    let disp_n = free_display_350();
    let disp = format!(":{disp_n}");
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-netag-{}", std::process::id()));
    let rt = tmp.join("rt");
    let cfg = tmp.join("cfg");
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

    let _xvfb = spawn_xvfb(disp_n);

    let bus_sock = rt.join("bus");
    let bus_addr = format!("unix:path={}", bus_sock.display());
    let _dbus = ProcGuard(Some(
        Command::new("prlimit")
            .args([
                "--core=1:1",
                "dbus-daemon",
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
    assert!(bus_sock.exists());

    let sock = rt.join("net-agent.sock");
    let dry_log = tmp.join("dryrun.log");
    let bin = env!("CARGO_BIN_EXE_nfua-network-agent-rs");
    let mut daemon = ProcGuard(Some(
        Command::new("prlimit")
            .args(["--core=1:1", bin, "--daemon"])
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_NET_AGENT_SERVER", &sock)
            .env("NFUA_NET_AGENT_TEST", "1")
            .env("NFUA_LOCK_STATE", "unlocked")
            .env("NFUA_NET_DRYRUN", &dry_log)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn net agent"),
    ));

    // 1. Hidden startup: D-Bus ready + 0 SHM bytes
    let st0 = wait_status(&sock, Duration::from_secs(5), |j| j["dbus_ready"] == true);
    assert_eq!(st0["visible"], false);
    assert_eq!(st0["shm_bytes"], 0);
    assert_eq!(st0["registered"], true);

    let (xconn, _) = RustConnection::connect(Some(&disp)).expect("x11 connect");

    // 2. Real blocking GetSecrets over isolated D-Bus -> X11 xtest typing + Connect -> verifies returned secret!
    let bus_addr_t = bus_addr.clone();
    let gdbus_handle = std::thread::spawn(move || {
        Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "io.github.nfuaos.NetworkAgentTest",
                "--object-path",
                "/org/freedesktop/NetworkManager/SecretAgent",
                "--method",
                "org.freedesktop.NetworkManager.SecretAgent.GetSecrets",
                "{'connection': {'id': <'HomeNet'>, 'uuid': <'u-1'>, 'type': <'802-11-wireless'>}, '802-11-wireless-security': {'key-mgmt': <'wpa-psk'>, 'psk-flags': <uint32 1>}}",
                "/org/freedesktop/NetworkManager/Settings/7",
                "802-11-wireless-security",
                "@as []",
                "3",
            ])
            .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr_t)
            .output()
            .expect("gdbus GetSecrets")
    });

    let st_modal = wait_status(&sock, Duration::from_secs(4), |j| {
        j["visible"] == true && j["mode"] == "secret"
    });
    assert_eq!(st_modal["modal"]["retry"], true);

    // Click eye toggle & type password via real X11 xtest
    let (ex, ey) = rect_center(&st_modal["modal"]["first_eye_rect"]);
    xtest_click(&xconn, ex, ey, 1);
    let st_eye = wait_status(&sock, Duration::from_secs(2), |j| {
        j["modal"]["revealed"][0] == true
    });
    assert_eq!(st_eye["modal"]["revealed"][0], true);

    xtest_type_ascii(&xconn, "WifiPass2026");
    let st_typed = wait_status(&sock, Duration::from_secs(2), |j| {
        j["modal"]["field_lens"][0] == 12
    });
    // Passphrase MUST NEVER appear in STATUS JSON!
    assert!(!st_typed.to_string().contains("WifiPass2026"));

    // Click Connect button via xtest
    let (cx, cy) = rect_center(&st_typed["modal"]["connect_rect"]);
    xtest_click(&xconn, cx, cy, 1);

    let out = gdbus_handle.join().expect("gdbus thread");
    assert!(out.status.success(), "gdbus stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("WifiPass2026"),
        "expected returned secret in D-Bus reply, got: {stdout}"
    );

    // Modal closed & SHM dropped to 0 immediately
    let st_after = wait_status(&sock, Duration::from_secs(2), |j| {
        j["visible"] == false && j["shm_bytes"] == 0
    });
    assert_eq!(st_after["answered"], 1);

    // 3. Concurrent CancelGetSecrets aborts waiting GetSecrets immediately!
    let bus_addr_c = bus_addr.clone();
    let gdbus_cancel_waiter = std::thread::spawn(move || {
        Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "io.github.nfuaos.NetworkAgentTest",
                "--object-path",
                "/org/freedesktop/NetworkManager/SecretAgent",
                "--method",
                "org.freedesktop.NetworkManager.SecretAgent.GetSecrets",
                "{'connection': {'id': <'CancelNet'>, 'type': <'802-11-wireless'>}}",
                "/org/freedesktop/NetworkManager/Settings/9",
                "802-11-wireless-security",
                "@as []",
                "1",
            ])
            .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr_c)
            .output()
            .expect("gdbus GetSecrets cancel")
    });
    wait_status(&sock, Duration::from_secs(3), |j| {
        j["visible"] == true && j["mode"] == "secret"
    });
    let cst = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "io.github.nfuaos.NetworkAgentTest",
            "--object-path",
            "/org/freedesktop/NetworkManager/SecretAgent",
            "--method",
            "org.freedesktop.NetworkManager.SecretAgent.CancelGetSecrets",
            "/org/freedesktop/NetworkManager/Settings/9",
            "802-11-wireless-security",
        ])
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .status()
        .expect("CancelGetSecrets");
    assert!(cst.success());
    let c_out = gdbus_cancel_waiter.join().expect("cancel waiter");
    assert!(!c_out.status.success());
    assert!(String::from_utf8_lossy(&c_out.stderr).contains("AgentCanceled"));
    wait_status(&sock, Duration::from_secs(2), |j| {
        j["visible"] == false && j["shm_bytes"] == 0
    });

    // 4. Live X11 xtest on Bottom-Right Flyout: expand row, autoconnect, inline password, VPN, Airplane, Wheel!
    let rc_show = Command::new(bin)
        .arg("--show")
        .env("NFUA_NET_AGENT_SERVER", &sock)
        .status()
        .expect("--show");
    assert!(rc_show.success());

    let st_fly = wait_status(&sock, Duration::from_secs(2), |j| {
        j["visible"] == true && j["mode"] == "flyout"
    });
    assert!(st_fly["open_ms"].as_f64().unwrap_or(999.0) < 50.0);
    // Positioned at bottom-right of 3840x2160 screen
    assert!(st_fly["rect"]["x"].as_i64().unwrap() > 2500);
    // Bottom edge anchored on the work area (taller since the ping card sits in the footer).
    let fly_bottom = st_fly["rect"]["y"].as_i64().unwrap() + st_fly["rect"]["h"].as_i64().unwrap();
    assert!(fly_bottom > 1900, "rect {}", st_fly["rect"]);
    assert!(st_fly["rect"]["y"].as_i64().unwrap() > 400, "rect {}", st_fly["rect"]);

    // Live ping card: one fenced round on open, six tiered rows, Re-ping fires on mouse-up only.
    assert_eq!(st_fly["ping"]["active"], true);
    assert_eq!(st_fly["ping"]["rounds"], 1);
    assert_eq!(st_fly["ping"]["link"], "Ethernet \u{b7} 1000 Mbps");
    assert_eq!(st_fly["ping"]["button"], "Re-ping");
    let prow = st_fly["ping"]["rows"].as_array().unwrap();
    assert_eq!(prow.len(), 6);
    assert_eq!(prow[0]["label"], "Router");
    assert_eq!(prow[0]["tier"], "good");
    assert_eq!(prow[5]["tier"], "bad");
    let card = &st_fly["flyout"]["ping_card_rect"];
    let link = &st_fly["flyout"]["link_rect"];
    assert!(
        card["y"].as_i64().unwrap() + card["h"].as_i64().unwrap() <= link["y"].as_i64().unwrap(),
        "card sits above the settings link"
    );
    let (px, py) = rect_center(&st_fly["flyout"]["ping_button_rect"]);
    let root = xconn.setup().roots[0].root;
    // Press, drag off, release: cancelled.
    xconn.xtest_fake_input(6, 0, 0, root, px, py, 0).unwrap();
    xconn.xtest_fake_input(4, 1, 0, root, px, py, 0).unwrap();
    xconn.flush().unwrap();
    wait_status(&sock, Duration::from_secs(2), |j| j["flyout"]["ping_pressed"] == true);
    assert_eq!(status_json(&sock).unwrap()["ping"]["rounds"], 1, "press alone never fires");
    xconn.xtest_fake_input(6, 0, 0, root, px, py - 200, 0).unwrap();
    xconn.xtest_fake_input(5, 1, 0, root, px, py - 200, 0).unwrap();
    xconn.flush().unwrap();
    let st_off = wait_status(&sock, Duration::from_secs(2), |j| j["flyout"]["ping_pressed"] == false);
    assert_eq!(st_off["ping"]["rounds"], 1, "drag-off release cancels");
    assert_eq!(st_off["visible"], true);
    // Plain click: fires on release.
    xtest_click(&xconn, px, py, 1);
    wait_status(&sock, Duration::from_secs(2), |j| j["ping"]["rounds"] == 2);

    // Click "Neighbour" Wi-Fi row
    let neigh_row = st_fly["flyout"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "wifi:Neighbour")
        .expect("Neighbour row");
    let (nx, ny) = rect_center(&neigh_row["rect"]);
    xtest_click(&xconn, nx, ny, 1);

    let st_sel = wait_status(&sock, Duration::from_secs(2), |j| {
        j["flyout"]["selected"] == "wifi:Neighbour"
    });
    let sel_row = st_sel["flyout"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "wifi:Neighbour")
        .unwrap();

    // Click "Connect" button -> opens inline password input
    let (bx, by) = rect_center(&sel_row["buttons"]["connect"]);
    xtest_click(&xconn, bx, by, 1);
    let st_pw = wait_status(&sock, Duration::from_secs(2), |j| {
        j["flyout"]["ask_password"] == "Neighbour"
    });
    assert!(st_pw["flyout"]["password_rect"].is_object());

    // Type password via real xtest + Enter -> connects & never logs password!
    xtest_type_ascii(&xconn, "HomeKey9876");
    wait_status(&sock, Duration::from_secs(2), |j| {
        j["flyout"]["password_len"] == 11
    });
    xtest_keysym(&xconn, 0xff0d); // Return
    let st_conn = wait_status(&sock, Duration::from_secs(2), |j| {
        j["network"]["last_action"]
            .as_str()
            .is_some_and(|s| s.contains("wifi-connect-new Neighbour"))
    });
    assert!(!st_conn.to_string().contains("HomeKey9876"));
    let dry_txt = fs::read_to_string(&dry_log).unwrap_or_default();
    assert!(!dry_txt.contains("HomeKey9876"));

    // Click VPN "Connect" button
    let (vx, vy) = rect_center(&st_conn["flyout"]["vpns"][0]["button"]);
    xtest_click(&xconn, vx, vy, 1);
    let st_vpn = wait_status(&sock, Duration::from_secs(2), |j| {
        j["network"]["vpn_active"] == true
    });

    // Click Airplane mode tile -> toggles airplane ON & Wi-Fi OFF
    let (ax, ay) = rect_center(&st_vpn["flyout"]["airplane_tile_rect"]);
    xtest_click(&xconn, ax, ay, 1);
    let st_air = wait_status(&sock, Duration::from_secs(2), |j| {
        j["network"]["airplane"] == true && j["network"]["wifi_on"] == false
    });
    // Click Airplane mode tile again -> restores Wi-Fi ON
    let (ax2, ay2) = rect_center(&st_air["flyout"]["airplane_tile_rect"]);
    xtest_click(&xconn, ax2, ay2, 1);
    wait_status(&sock, Duration::from_secs(2), |j| {
        j["network"]["airplane"] == false && j["network"]["wifi_on"] == true
    });

    // Test long AP list + WheelCoalescer scrolling via real Button5 events
    assert!(matches!(
        ipc::ask(&sock, "MOCK_LONG", Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    let st_long = wait_status(&sock, Duration::from_secs(2), |j| {
        j["flyout"]["max_scroll_px"].as_i64().unwrap_or(0) > 0
    });
    let fx = (st_long["rect"]["x"].as_i64().unwrap() + 200) as i16;
    let fy = (st_long["rect"]["y"].as_i64().unwrap() + 200) as i16;
    xtest_click(&xconn, fx, fy, 5); // Button5 scroll down
    wait_status(&sock, Duration::from_secs(2), |j| {
        j["flyout"]["scroll_px"].as_i64().unwrap_or(0) > 0
    });

    // Test --toggle closes flyout & drops SHM to 0, plus --keys/--get/--set/--quit
    assert!(Command::new(bin)
        .arg("--toggle")
        .env("NFUA_NET_AGENT_SERVER", &sock)
        .status()
        .unwrap()
        .success());
    wait_status(&sock, Duration::from_secs(2), |j| {
        j["visible"] == false && j["shm_bytes"] == 0
    });

    assert!(Command::new(bin)
        .args(["--set", "timeout_sec=120"])
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("NFUA_NET_AGENT_SERVER", &sock)
        .status()
        .unwrap()
        .success());
    let get_out = Command::new(bin)
        .args(["--get", "timeout_sec"])
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("NFUA_NET_AGENT_SERVER", &sock)
        .output()
        .unwrap();
    assert!(get_out.status.success());
    assert_eq!(String::from_utf8_lossy(&get_out.stdout).trim(), "120");

    assert!(Command::new(bin)
        .arg("--quit")
        .env("NFUA_NET_AGENT_SERVER", &sock)
        .status()
        .unwrap()
        .success());
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_single_active_disconnect_warning_vpn_cancel_and_standalone_cli() {
    let disp_n = free_display_350();
    let disp = format!(":{disp_n}");
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-netag2-{}", std::process::id()));
    let rt = tmp.join("rt");
    let cfg = tmp.join("cfg");
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"light","apps":"light","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

    let _xvfb = spawn_xvfb(disp_n);

    let bus_sock = rt.join("bus");
    let bus_addr = format!("unix:path={}", bus_sock.display());
    let _dbus = ProcGuard(Some(
        Command::new("prlimit")
            .args([
                "--core=1:1",
                "dbus-daemon",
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
    assert!(bus_sock.exists());

    let bin = env!("CARGO_BIN_EXE_nfua-network-agent-rs");

    // 1. Standalone CLI --shot (flyout + secret prompt) & --keys
    let fly_png = tmp.join("standalone_flyout.png");
    let out_fly = Command::new("prlimit")
        .args([
            "--core=1:1",
            bin,
            "--standalone",
            "--dry-run",
            "--theme",
            "light",
            "--shot",
            fly_png.to_str().unwrap(),
        ])
        .env("DISPLAY", &disp)
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .env("QT_SCREEN_SCALE_FACTORS", "2")
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .output()
        .expect("standalone flyout");
    assert!(out_fly.status.success());
    assert!(fly_png.is_file() && fs::metadata(&fly_png).unwrap().len() > 2000);

    let keys_out = Command::new(bin)
        .arg("--keys")
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", &cfg)
        .output()
        .expect("--keys");
    assert!(keys_out.status.success());
    let ktxt = String::from_utf8_lossy(&keys_out.stdout);
    assert!(ktxt.contains("remember_secrets") && ktxt.contains("timeout_sec"));

    // 2. Last-active-connection disconnect warning + VPN SecretAgent UserCanceled via xtest
    let sock = rt.join("net-agent-2.sock");
    let mut daemon = ProcGuard(Some(
        Command::new("prlimit")
            .args(["--core=1:1", bin, "--daemon"])
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_NET_AGENT_SERVER", &sock)
            .env("NFUA_NET_AGENT_TEST", "1")
            .env("NFUA_LOCK_STATE", "unlocked")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn net agent 2"),
    ));
    wait_status(&sock, Duration::from_secs(4), |j| j["dbus_ready"] == true);
    let (xconn, _) = RustConnection::connect(Some(&disp)).expect("x11 connect");

    assert!(matches!(
        ipc::ask(&sock, "MOCK_SINGLE_ACTIVE", Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    assert!(matches!(
        ipc::ask(&sock, "SHOW", Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    let st_s = wait_status(&sock, Duration::from_secs(2), |j| {
        j["visible"] == true && j["mode"] == "flyout"
    });
    let (ex, ey) = rect_center(&st_s["flyout"]["rows"][0]["rect"]);
    xtest_click(&xconn, ex, ey, 1);
    let st_exp = wait_status(&sock, Duration::from_secs(2), |j| {
        j["flyout"]["selected"] == "eth:enp5s0"
    });
    let (dx, dy) = rect_center(&st_exp["flyout"]["rows"][0]["buttons"]["disconnect"]);
    xtest_click(&xconn, dx, dy, 1);
    let st_warn = wait_status(&sock, Duration::from_secs(2), |j| {
        j["flyout"]["asking"] == true
    });
    // Confirm disconnect anyway
    let (yx, yy) = rect_center(&st_warn["flyout"]["rows"][0]["buttons"]["yes"]);
    xtest_click(&xconn, yx, yy, 1);
    wait_status(&sock, Duration::from_secs(2), |j| {
        j["flyout"]["asking"] == false && j["network"]["active_devices"].as_array().unwrap().is_empty()
    });
    let _ = ipc::ask(&sock, "HIDE", Duration::from_secs(2));

    // VPN GetSecrets -> click Cancel via xtest -> returns UserCanceled
    let bus_addr_v = bus_addr.clone();
    let vpn_waiter = std::thread::spawn(move || {
        Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "io.github.nfuaos.NetworkAgentTest",
                "--object-path",
                "/org/freedesktop/NetworkManager/SecretAgent",
                "--method",
                "org.freedesktop.NetworkManager.SecretAgent.GetSecrets",
                "{'connection': {'id': <'Office VPN'>, 'type': <'vpn'>}, 'vpn': {'data': <{'username': 'jdoe', 'password-flags': '1'}>}}",
                "/org/freedesktop/NetworkManager/Settings/11",
                "vpn",
                "['password']",
                "1",
            ])
            .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr_v)
            .output()
            .expect("gdbus vpn")
    });
    let st_v = wait_status(&sock, Duration::from_secs(3), |j| {
        j["visible"] == true && j["mode"] == "secret"
    });
    let (kx, ky) = rect_center(&st_v["modal"]["cancel_rect"]);
    xtest_click(&xconn, kx, ky, 1);
    let v_out = vpn_waiter.join().expect("vpn waiter");
    assert!(!v_out.status.success());
    assert!(String::from_utf8_lossy(&v_out.stderr).contains("UserCanceled"));
    wait_status(&sock, Duration::from_secs(2), |j| {
        j["visible"] == false && j["shm_bytes"] == 0
    });

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
    let _ = fs::remove_dir_all(&tmp);
}
