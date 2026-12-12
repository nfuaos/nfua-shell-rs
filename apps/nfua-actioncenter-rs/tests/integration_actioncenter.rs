use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static XVFB_PICK_LOCK: Mutex<u32> = Mutex::new(310);

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, GrabStatus};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;
use zbus::zvariant::Value as ZValue;

struct HiddenXvfbDbus {
    display: String,
    xvfb: Child,
    dbus_child: Child,
    dbus_addr: String,
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    data: PathBuf,
    runtime: PathBuf,
    stub: PathBuf,
    daemon: Option<Child>,
}

impl HiddenXvfbDbus {
    fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("nfua-rust-lab-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = root.join("config");
        let data = root.join("data");
        let runtime = root.join("runtime");
        let stub = root.join("stub");
        for d in [&home, &cfg, &data, &runtime, &stub] {
            fs::create_dir_all(d).unwrap();
        }
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();

        // Populate deterministic stub state
        fs::write(stub.join("volume"), "0.65 0").unwrap();
        fs::write(stub.join("brightness.value"), "80").unwrap();
        fs::write(stub.join("network"), "Wired connection 1").unwrap();
        fs::write(stub.join("mic"), "1").unwrap();
        fs::write(stub.join("load"), r#"{"cpu":12,"ram":34,"gpu":7}"#).unwrap();
        fs::write(
            runtime.join("tb.json"),
            r#"{"version":1,"edge":"bottom","workarea":[0,0,3840,2080],"monitor":[0,0,3840,2160]}"#,
        )
        .unwrap();

        let mut picked = None;
        {
            let mut next_disp = XVFB_PICK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let start = *next_disp;
            for offset in 0u32..20 {
                let n = 310 + ((start - 310 + offset) % 20);
                let lock = format!("/tmp/.X{n}-lock");
                let sock = format!("/tmp/.X11-unix/X{n}");
                if Path::new(&lock).exists() || Path::new(&sock).exists() {
                    continue;
                }
                let disp = format!(":{n}");
                let mut child = Command::new("prlimit")
                    .args([
                        "--core=1:1",
                        "Xvfb",
                        &disp,
                        "-noreset",
                        "-screen",
                        "0",
                        "3840x2160x24",
                        "-dpi",
                        "192",
                        "-nolisten",
                        "tcp",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("spawn Xvfb");
                let dl = Instant::now() + Duration::from_secs(3);
                let mut ready = false;
                while Instant::now() < dl {
                    if Path::new(&sock).exists() {
                        ready = true;
                        break;
                    }
                    if child.try_wait().ok().flatten().is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                if ready {
                    *next_disp = 310 + ((n - 310 + 1) % 20);
                    picked = Some((disp, child));
                    break;
                }
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let (display, xvfb) = picked.expect("no free Xvfb display in :310..:329");

        // Private session D-Bus daemon bound strictly to our isolated runtime dir
        let bus_sock = runtime.join("bus.sock");
        let dbus_addr = format!("unix:path={}", bus_sock.display());
        let dbus_child = Command::new("dbus-daemon")
            .args([
                "--session",
                "--nofork",
                "--nopidfile",
                &format!("--address={dbus_addr}"),
            ])
            .env_clear()
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("HOME", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn private dbus-daemon");
        let dl = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl && !bus_sock.exists() {
            std::thread::sleep(Duration::from_millis(15));
        }

        Self {
            display,
            xvfb,
            dbus_child,
            dbus_addr,
            root,
            home,
            cfg,
            data,
            runtime,
            stub,
            daemon: None,
        }
    }

    fn sock(&self) -> PathBuf {
        self.runtime.join("ac-test.sock")
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-actioncenter-rs"));
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &self.display)
            .env("DBUS_SESSION_BUS_ADDRESS", &self.dbus_addr)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("QT_SCALE_FACTOR", "2")
            .env("NFUA_AC_SERVER", self.sock())
            .env("NFUA_AC_CONFIG", self.cfg.join("nfua/actioncenter/config.json"))
            .env("NFUA_AC_DATA", self.data.join("nfua/actioncenter"))
            .env("NFUA_AC_STUB", &self.stub)
            .env("NFUA_TASKBAR_GEOMETRY_FILE", self.runtime.join("tb.json"))
            .env("NFUA_AC_TEST", "1")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c
    }
}

impl Drop for HiddenXvfbDbus {
    fn drop(&mut self) {
        if let Some(mut d) = self.daemon.take() {
            let _ = ipc::ask(&self.sock(), "QUIT", Duration::from_secs(1));
            let dl = Instant::now() + Duration::from_secs(1);
            while Instant::now() < dl {
                if d.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            let _ = d.kill();
            let _ = d.wait();
        }
        let _ = self.dbus_child.kill();
        let _ = self.dbus_child.wait();
        let xpid = self.xvfb.id() as libc::pid_t;
        if xpid > 1 {
            unsafe {
                libc::kill(xpid, libc::SIGTERM);
            }
            let dl = Instant::now() + Duration::from_secs(1);
            while Instant::now() < dl {
                if self.xvfb.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        let _ = self.xvfb.kill();
        let _ = self.xvfb.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn xtest_click(conn: &RustConnection, root: u32, x: i16, y: i16) {
    conn.xtest_fake_input(6, 0, 0, root, x, y, 0).unwrap(); // MotionNotify
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(30));
    conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0).unwrap(); // ButtonPress 1
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(30));
    conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0).unwrap(); // ButtonRelease 1
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(80));
}

#[test]
fn test_actioncenter_dbus_actions_xtest_panel_shm_drop_and_raii_ungrab() {
    let mut env = HiddenXvfbDbus::start("ac-it");
    let child = env
        .cmd()
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nfua-actioncenter-rs");
    env.daemon = Some(child);

    // Wait for Unix socket + org.freedesktop.Notifications ownership
    let dl = Instant::now() + Duration::from_secs(5);
    let mut ready = false;
    while Instant::now() < dl {
        if let AskResult::Reply(s) = ipc::ask(&env.sock(), "STATUS", Duration::from_millis(300)) {
            if let Ok(v) = serde_json::from_str::<Value>(&s) {
                if v["dbus_ready"] == Value::Bool(true) {
                    ready = true;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(ready, "org.freedesktop.Notifications D-Bus server did not become ready");

    // 1. Verify GetCapabilities & GetServerInformation
    let bus = zbus::blocking::connection::Builder::address(env.dbus_addr.as_str())
        .unwrap()
        .build()
        .unwrap();
    let caps: Vec<String> = bus
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "GetCapabilities",
            &(),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    assert!(caps.iter().any(|c| c == "actions"));
    assert!(caps.iter().any(|c| c == "persistence"));

    let info: (String, String, String, String) = bus
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "GetServerInformation",
            &(),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    assert_eq!(info.1, "NFUA OS");
    assert_eq!(info.3, "1.2");

    // Spawn a gdbus monitor on our private session bus to capture live ActionInvoked & NotificationClosed!
    let mut mon = Command::new("gdbus")
        .args([
            "monitor",
            "--session",
            "--dest",
            "org.freedesktop.Notifications",
            "--object-path",
            "/org/freedesktop/Notifications",
        ])
        .env_clear()
        .env("DBUS_SESSION_BUS_ADDRESS", &env.dbus_addr)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn gdbus monitor");
    std::thread::sleep(Duration::from_millis(120));

    // 2. Send Clock-style critical Notify() with 3 clickable action buttons!
    let mut hints: HashMap<&str, ZValue<'_>> = HashMap::new();
    hints.insert("urgency", ZValue::U8(2));
    hints.insert("resident", ZValue::Bool(true));
    let actions = vec!["stop", "Stop", "snooze", "Snooze 5 min", "restart", "Restart"];
    let nid1: u32 = bus
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "Clock",
                0u32,
                "",
                "Timer finished",
                "Coffee timer (05:00) has ended.",
                actions,
                hints,
                0i32,
            ),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    assert!(nid1 >= 1);

    // Wait for toast + grab its exact "stop" button screen coords from STATS
    let (xconn, xscr) = RustConnection::connect(Some(&env.display)).unwrap();
    let xroot = xconn.setup().roots[xscr].root;

    let dl2 = Instant::now() + Duration::from_secs(2);
    let mut stop_btn: Option<(i16, i16)> = None;
    while Instant::now() < dl2 {
        if let AskResult::Reply(s) = ipc::ask(&env.sock(), "STATS", Duration::from_secs(1)) {
            let v: Value = serde_json::from_str(&s).unwrap();
            if let Some(arr) = v["toast_btns"].as_array() {
                if let Some(first) = arr.first() {
                    if let Some(r) = first.get("stop").and_then(|x| x.as_array()) {
                        let cx = (r[0].as_i64().unwrap() + r[2].as_i64().unwrap() / 2) as i16;
                        let cy = (r[1].as_i64().unwrap() + r[3].as_i64().unwrap() / 2) as i16;
                        stop_btn = Some((cx, cy));
                        break;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let (sx, sy) = stop_btn.expect("Clock toast 'stop' button rect not reported in STATS");

    // 3. Click the live toast's 'Stop' button via X11 XTest!
    xtest_click(&xconn, xroot, sx, sy);

    // Verify toast dismissed & ActionInvoked recorded
    let AskResult::Reply(st_after) = ipc::ask(&env.sock(), "STATS", Duration::from_secs(1)) else {
        panic!("STATS after click failed");
    };
    let st_v: Value = serde_json::from_str(&st_after).unwrap();
    assert_eq!(st_v["toasts"].as_array().unwrap().len(), 0);
    let invoked = st_v["invoked"].as_array().unwrap();
    assert!(
        invoked.iter().any(|x| x[0] == nid1 && x[1] == "stop"),
        "expected ActionInvoked({nid1}, 'stop'), got {invoked:?}"
    );

    // 4. Send a second critical notification and click its '×' button -> emits NotificationClosed(nid2, 2)!
    let mut hints2: HashMap<&str, ZValue<'_>> = HashMap::new();
    hints2.insert("urgency", ZValue::U8(2));
    let nid2: u32 = bus
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "Clock",
                0u32,
                "",
                "Alarm",
                "Wake up!",
                Vec::<&str>::new(),
                hints2,
                0i32,
            ),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let AskResult::Reply(st_c) = ipc::ask(&env.sock(), "STATS", Duration::from_secs(1)) else {
        panic!("STATS failed");
    };
    let st_cv: Value = serde_json::from_str(&st_c).unwrap();
    let close_r = st_cv["toast_btns"][0]["_close"].as_array().unwrap();
    let cx = (close_r[0].as_i64().unwrap() + close_r[2].as_i64().unwrap() / 2) as i16;
    let cy = (close_r[1].as_i64().unwrap() + close_r[3].as_i64().unwrap() / 2) as i16;
    xtest_click(&xconn, xroot, cx, cy);

    std::thread::sleep(Duration::from_millis(150));
    let _ = mon.kill();
    let mon_out = mon.wait_with_output().unwrap();
    let mon_txt = String::from_utf8_lossy(&mon_out.stdout);
    assert!(
        mon_txt.contains("ActionInvoked") && mon_txt.contains("'stop'"),
        "gdbus monitor did not receive ActionInvoked('stop') over private D-Bus! stdout:\n{mon_txt}"
    );
    assert!(
        mon_txt.contains("NotificationClosed") && mon_txt.contains(&format!("uint32 {nid2}, uint32 2")),
        "gdbus monitor did not receive NotificationClosed({nid2}, 2) over private D-Bus! stdout:\n{mon_txt}"
    );

    // 5. Send Ukrainian notification + open Action Center panel -> hides toast, grabs keyboard, allocates SHM
    let hints3: HashMap<&str, ZValue<'_>> = HashMap::new();
    let _: u32 = bus
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "NFUA System",
                0u32,
                "",
                "Привіт Київ — Оновлення готове",
                "Усі 15 сервісів працюють стабільно є і ї ґ",
                Vec::<&str>::new(),
                hints3,
                5000i32,
            ),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));

    assert_eq!(
        ipc::ask(&env.sock(), "SHOW", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    let AskResult::Reply(s2) = ipc::ask(&env.sock(), "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS after SHOW failed");
    };
    let st2: Value = serde_json::from_str(&s2).unwrap();
    assert_eq!(st2["visible"], Value::Bool(true));
    assert_eq!(st2["toast_open"], Value::Bool(false));
    assert_eq!(st2["unseen"], Value::from(0));
    assert_eq!(st2["grab_keyboard"], Value::Bool(true));
    assert!(st2["shm_bytes"].as_u64().unwrap_or(0) > 0);

    // 6. Test io.github.nfuaos.ActionCenter1 D-Bus control service (separate bus connection from Notifications!)
    let notif_owner: String = bus
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &("org.freedesktop.Notifications",),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    let ac_owner: String = bus
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &("io.github.nfuaos.ActionCenter1",),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    assert_ne!(
        notif_owner, ac_owner,
        "ActionCenter1 must live on a separate D-Bus connection from Notifications"
    );
    assert!(
        bus.call_method(
            Some("org.freedesktop.Notifications"),
            "/io/github/nfuaos/ActionCenter1",
            Some("io.github.nfuaos.ActionCenter1"),
            "SetFocusAssist",
            &(true,),
        )
        .is_err(),
        "Notifications bus connection must not expose ActionCenter1"
    );

    let _: bool = bus
        .call_method(
            Some("io.github.nfuaos.ActionCenter1"),
            "/io/github/nfuaos/ActionCenter1",
            Some("io.github.nfuaos.ActionCenter1"),
            "ToggleFocusAssist",
            &(),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    std::thread::sleep(Duration::from_millis(80));
    let AskResult::Reply(sdnd) = ipc::ask(&env.sock(), "STATUS", Duration::from_secs(1)) else {
        panic!("STATUS failed");
    };
    let st_dnd: Value = serde_json::from_str(&sdnd).unwrap();
    assert_eq!(st_dnd["dnd"], Value::Bool(true));

    // 7. Clear all + Undo + Clear all + HIDE -> drops SHM to 0 bytes & releases RAII keyboard grab!
    assert_eq!(ipc::ask(&env.sock(), "CLEAR", Duration::from_secs(2)), AskResult::Reply("OK".into()));
    assert_eq!(ipc::ask(&env.sock(), "UNDO", Duration::from_secs(2)), AskResult::Reply("OK".into()));
    let AskResult::Reply(su) = ipc::ask(&env.sock(), "STATUS", Duration::from_secs(1)) else {
        panic!("STATUS failed");
    };
    assert_eq!(serde_json::from_str::<Value>(&su).unwrap()["entries"], Value::from(1));

    assert_eq!(ipc::ask(&env.sock(), "CLEAR", Duration::from_secs(2)), AskResult::Reply("OK".into()));
    assert_eq!(ipc::ask(&env.sock(), "HIDE", Duration::from_secs(2)), AskResult::Reply("OK".into()));
    let AskResult::Reply(s3) = ipc::ask(&env.sock(), "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS after HIDE failed");
    };
    let st3: Value = serde_json::from_str(&s3).unwrap();
    assert_eq!(st3["visible"], Value::Bool(false));
    assert_eq!(st3["entries"], Value::from(0));
    assert_eq!(st3["shm_bytes"], Value::from(0));

    let g = xconn
        .grab_keyboard(false, xroot, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(g.status, GrabStatus::SUCCESS, "RAII PanelGrab must release keyboard grab on HIDE");
    let _ = xconn.ungrab_keyboard(x11rb::CURRENT_TIME);

    let gp = xconn
        .grab_pointer(
            false,
            xroot,
            x11rb::protocol::xproto::EventMask::BUTTON_PRESS,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(gp.status, GrabStatus::SUCCESS, "RAII PanelGrab must release pointer grab on HIDE");
    let _ = xconn.ungrab_pointer(x11rb::CURRENT_TIME);

    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

#[test]
fn test_actioncenter_panel_xtest_widgets_and_cli_contract() {
    let mut env = HiddenXvfbDbus::start("ac-panel");
    let child = env
        .cmd()
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nfua-actioncenter-rs");
    env.daemon = Some(child);

    let dl = Instant::now() + Duration::from_secs(5);
    let mut ready = false;
    while Instant::now() < dl {
        if let AskResult::Reply(s) = ipc::ask(&env.sock(), "STATUS", Duration::from_millis(300)) {
            if let Ok(v) = serde_json::from_str::<Value>(&s) {
                if v["dbus_ready"] == Value::Bool(true) {
                    ready = true;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(ready);

    // Verify CLI flags: --keys --json, --get, --set, --dnd, --status
    let out_keys = env.cmd().args(["--keys", "--json"]).output().unwrap();
    assert!(out_keys.status.success());
    let keys_txt = String::from_utf8_lossy(&out_keys.stdout);
    assert!(keys_txt.contains("panel_width") && keys_txt.contains("toast_corner"));

    let out_set = env.cmd().args(["--set", "toast_ms=6000"]).output().unwrap();
    assert!(out_set.status.success());
    let out_get = env.cmd().args(["--get", "toast_ms"]).output().unwrap();
    assert!(out_get.status.success());
    assert_eq!(String::from_utf8_lossy(&out_get.stdout).trim(), "6000");

    let out_dnd = env.cmd().args(["--dnd", "on"]).output().unwrap();
    assert!(out_dnd.status.success());
    let out_st = env.cmd().arg("--status").output().unwrap();
    assert!(out_st.status.success());
    let st_json: Value = serde_json::from_slice(&out_st.stdout).unwrap();
    assert_eq!(st_json["dnd"], Value::Bool(true));

    // Reset DND off, open panel, send real X11 XTest clicks to panel widgets!
    assert!(env.cmd().args(["--dnd", "off"]).status().unwrap().success());
    assert_eq!(ipc::ask(&env.sock(), "SHOW", Duration::from_secs(2)), AskResult::Reply("OK".into()));
    std::thread::sleep(Duration::from_millis(120));

    let (xconn, xscr) = RustConnection::connect(Some(&env.display)).unwrap();
    let xroot = xconn.setup().roots[xscr].root;

    let get_stats = || -> Value {
        let AskResult::Reply(s) = ipc::ask(&env.sock(), "STATS", Duration::from_secs(1)) else {
            panic!("STATS failed");
        };
        serde_json::from_str(&s).unwrap()
    };
    let center = |v: &Value| -> (i16, i16) {
        let a = v.as_array().unwrap();
        (
            (a[0].as_i64().unwrap() + a[2].as_i64().unwrap() / 2) as i16,
            (a[1].as_i64().unwrap() + a[3].as_i64().unwrap() / 2) as i16,
        )
    };

    let s0 = get_stats();
    assert_eq!(s0["visible"], Value::Bool(true));
    assert_eq!(s0["dnd"], Value::Bool(false));
    assert_eq!(s0["awake"], Value::Bool(false));
    assert_eq!(s0["collapsed"], Value::Bool(false));

    // 1. Click Focus assist tile -> dnd becomes true!
    let (dx, dy) = center(&s0["geom"]["tiles"]["dnd"]);
    xtest_click(&xconn, xroot, dx, dy);
    assert_eq!(get_stats()["dnd"], Value::Bool(true), "XTest click on Focus assist tile must toggle dnd");

    // 2. Click Keep awake pill (left half, away from dropdown chevron) -> awake becomes true!
    let aw_arr = s0["geom"]["awake"].as_array().unwrap();
    let ax = (aw_arr[0].as_i64().unwrap() + 36) as i16;
    let ay = (aw_arr[1].as_i64().unwrap() + aw_arr[3].as_i64().unwrap() / 2) as i16;
    xtest_click(&xconn, xroot, ax, ay);
    assert_eq!(get_stats()["awake"], Value::Bool(true), "XTest click on Keep awake pill must toggle awake");

    // 3. Click Brightness slider at ~25% -> brightness updates!
    let bri_arr = s0["geom"]["bri"].as_array().unwrap();
    let bx = (bri_arr[0].as_i64().unwrap() + bri_arr[2].as_i64().unwrap() / 4) as i16;
    let by = (bri_arr[1].as_i64().unwrap() + bri_arr[3].as_i64().unwrap() / 2) as i16;
    xtest_click(&xconn, xroot, bx, by);
    let b_after = get_stats()["brightness"].as_i64().unwrap();
    assert!((15..=35).contains(&b_after), "XTest click on brightness slider expected ~25, got {b_after}");

    // 4. Click Collapse link -> collapsed becomes true!
    let (cx, cy) = center(&get_stats()["geom"]["collapse"]);
    xtest_click(&xconn, xroot, cx, cy);
    assert_eq!(get_stats()["collapsed"], Value::Bool(true), "XTest click on Collapse must collapse tiles");

    // 5. Click outside panel (e.g. x=200, y=200 on 3840x2160) -> closes panel automatically!
    xtest_click(&xconn, xroot, 200, 200);
    assert_eq!(get_stats()["visible"], Value::Bool(false), "Click outside panel must close panel");

    let status = || -> Value {
        let AskResult::Reply(s) = ipc::ask(&env.sock(), "STATUS", Duration::from_secs(1)) else {
            panic!("STATUS failed");
        };
        serde_json::from_str(&s).unwrap()
    };
    let show = || {
        assert_eq!(ipc::ask(&env.sock(), "SHOW", Duration::from_secs(2)), AskResult::Reply("OK".into()));
        std::thread::sleep(Duration::from_millis(80));
    };
    let foreign_grab = || {
        let g = xconn
            .grab_pointer(
                false,
                xroot,
                x11rb::protocol::xproto::EventMask::BUTTON_PRESS,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(g.status, GrabStatus::SUCCESS, "no pointer grab may be left behind");
    };

    // 6. Opened while another client still holds the pointer: the grab is taken once it is free.
    foreign_grab();
    show();
    assert_eq!(status()["grab_pointer"], Value::Bool(false));
    xconn.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
    xconn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(status()["grab_pointer"], Value::Bool(true), "pointer grab must be retried");
    xtest_click(&xconn, xroot, 200, 200);
    assert_eq!(get_stats()["visible"], Value::Bool(false), "outside click after a retried grab");

    // 7. Another client keeps the pointer: an outside click still closes the panel.
    foreign_grab();
    show();
    xtest_click(&xconn, xroot, 200, 200);
    assert_eq!(get_stats()["visible"], Value::Bool(false), "outside click without the grab");
    xconn.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();

    // 8. The server silently drops the grab when the window is unmapped and mapped again.
    show();
    let geo = status()["geometry"].as_array().cloned();
    let geo = geo.unwrap_or_else(|| get_stats()["geometry"].as_array().unwrap().clone());
    let want: Vec<i64> = geo.iter().map(|v| v.as_i64().unwrap()).collect();
    let panel = xconn
        .query_tree(xroot)
        .unwrap()
        .reply()
        .unwrap()
        .children
        .into_iter()
        .find(|&w| {
            let g = xconn.get_geometry(w).unwrap().reply().unwrap();
            let got = [g.x as i64, g.y as i64, g.width as i64, g.height as i64];
            got[..] == want[..]
        })
        .expect("panel window");
    xconn.unmap_window(panel).unwrap();
    xconn.map_window(panel).unwrap();
    xconn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(400));
    xtest_click(&xconn, xroot, 200, 200);
    assert_eq!(get_stats()["visible"], Value::Bool(false), "outside click after a lost grab");
    foreign_grab();
    xconn.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
    xconn.sync().unwrap();

    assert_eq!(ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)), AskResult::Reply("OK".into()));
}
