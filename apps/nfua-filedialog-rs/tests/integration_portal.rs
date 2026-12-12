use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

struct KillGuard(Option<Child>);
impl Drop for KillGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            unsafe {
                libc::kill(c.id() as libc::pid_t, libc::SIGTERM);
            }
            let dl = Instant::now() + Duration::from_millis(400);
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

struct DirGuard(PathBuf);
impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

static XVFB_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn spawn_private_dbus(tmp: &Path) -> (String, KillGuard) {
    let _ = fs::set_permissions(tmp, fs::Permissions::from_mode(0o700));
    let bus_sock = tmp.join("bus.sock");
    let bus_addr = format!("unix:path={}", bus_sock.display());
    let data_dir = tmp.join("dbus-data");
    let _ = fs::create_dir_all(&data_dir);
    let dbus = Command::new("dbus-daemon")
        .args(["--session", "--nofork", &format!("--address={bus_addr}")])
        .env("HOME", tmp)
        .env("XDG_RUNTIME_DIR", tmp)
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_DATA_DIRS", &data_dir)
        .env_remove("DISPLAY")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("dbus-daemon");
    let g = KillGuard(Some(dbus));
    let t0 = Instant::now();
    while !bus_sock.exists() && t0.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(bus_sock.exists(), "private dbus-daemon socket ready");
    (bus_addr, g)
}

fn spawn_private_xvfb(preferred: u32) -> (String, KillGuard) {
    let _g = XVFB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cands = vec![preferred, 326, 327, 328, 329];
    cands.extend(650u32..=669);
    for d in cands {
        if Path::new(&format!("/tmp/.X{d}-lock")).exists()
            || Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
        {
            continue;
        }
        let xvfb = Command::new("Xvfb")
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
            .expect("Xvfb");
        let g = KillGuard(Some(xvfb));
        let sock = PathBuf::from(format!("/tmp/.X11-unix/X{d}"));
        let t0 = Instant::now();
        while !sock.exists() && t0.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(25));
        }
        if sock.exists() {
            return (format!(":{d}"), g);
        }
    }
    panic!("No free Xvfb display in :326..:329 or :650..:669");
}

fn ask_unix_sock(sock: &Path, cmd: &str) -> Result<String, String> {
    let mut s = UnixStream::connect(sock).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(3))).ok();
    s.write_all(format!("{cmd}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = s.read(&mut tmp).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.ends_with(b"\n") {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).trim().to_string())
}

fn wait_sock_ready(sock: &Path) {
    let dl = Instant::now() + Duration::from_secs(4);
    while Instant::now() < dl {
        if sock.exists() && ask_unix_sock(sock, "PING").as_deref() == Ok("PONG") {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("test socket never became ready: {}", sock.display());
}

fn keysym_to_keycode(conn: &RustConnection, target_sym: u32) -> u8 {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc - min_kc + 1;
    let rep = conn
        .get_keyboard_mapping(min_kc, count)
        .unwrap()
        .reply()
        .unwrap();
    let per = rep.keysyms_per_keycode as usize;
    for i in 0..count as usize {
        if rep.keysyms[i * per] == target_sym {
            return min_kc + i as u8;
        }
    }
    panic!("keysym 0x{target_sym:x} not mapped in Xvfb keymap");
}

fn xtest_click(conn: &RustConnection, x: i16, y: i16, btn: u8) {
    let root = conn.setup().roots[0].root;
    conn.xtest_fake_input(6, 0, 0, root, x, y, 0).unwrap(); // MotionNotify
    conn.xtest_fake_input(4, btn, 0, root, x, y, 0).unwrap(); // ButtonPress
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(30));
    conn.xtest_fake_input(5, btn, 0, root, x, y, 0).unwrap(); // ButtonRelease
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(45));
}

fn xtest_key(conn: &RustConnection, keysym: u32) {
    let root = conn.setup().roots[0].root;
    let kc = keysym_to_keycode(conn, keysym);
    conn.xtest_fake_input(2, kc, 0, root, 0, 0, 0).unwrap(); // KeyPress
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    conn.xtest_fake_input(3, kc, 0, root, 0, 0, 0).unwrap(); // KeyRelease
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(30));
}

fn xtest_type_ascii(conn: &RustConnection, text: &str) {
    for b in text.bytes() {
        xtest_key(conn, b as u32);
    }
}

fn wait_exit_timeout(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if let Some(st) = child.try_wait().unwrap() {
            return st;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("child process did not exit within {timeout:?}");
}

fn find_window(conn: &RustConnection, title_substr: &str) -> (u32, i16, i16, u16, u16) {
    let root = conn.setup().roots[0].root;
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        let tree = conn.query_tree(root).unwrap().reply().unwrap();
        for &w in &tree.children {
            let Some(attrs) = conn.get_window_attributes(w).ok().and_then(|c| c.reply().ok()) else {
                continue;
            };
            if attrs.map_state != x11rb::protocol::xproto::MapState::VIEWABLE {
                continue;
            }
            if let Some(prop) = conn
                .get_property(
                    false,
                    w,
                    x11rb::protocol::xproto::AtomEnum::WM_NAME,
                    x11rb::protocol::xproto::AtomEnum::STRING,
                    0,
                    256,
                )
                .ok()
                .and_then(|c| c.reply().ok())
            {
                let name = String::from_utf8_lossy(&prop.value);
                if name.contains(title_substr) {
                    let g = conn.get_geometry(w).unwrap().reply().unwrap();
                    let tr = conn
                        .translate_coordinates(w, root, 0, 0)
                        .unwrap()
                        .reply()
                        .unwrap();
                    return (w, tr.dst_x, tr.dst_y, g.width, g.height);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    panic!("window with title '{title_substr}' not found");
}

fn focus_window(conn: &RustConnection, win: u32) {
    let _ = conn.set_input_focus(
        x11rb::protocol::xproto::InputFocus::PARENT,
        win,
        x11rb::CURRENT_TIME,
    );
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(35));
}

#[test]
fn test_filedialog_portal_dbus_open_save_savefiles_and_version() {
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-fd-dbus-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let _dir_guard = DirGuard(tmp.clone());

    let (bus_addr, _g_dbus) = spawn_private_dbus(&tmp);
    let sample = tmp.join("chosen.txt");
    fs::write(&sample, b"ok").unwrap();

    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-filedialog-rs"));
    let daemon = Command::new(&bin)
        .arg("--serve")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .env("NFUA_FILEDIALOG_ALLOW_DIRECT", "1")
        .env("NFUA_FILEDIALOG_MOCK_URI", &sample)
        .env("XDG_RUNTIME_DIR", &tmp)
        .env("XDG_CONFIG_HOME", tmp.join("cfg"))
        .env("HOME", &tmp)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("nfua-filedialog-rs --serve");
    let _g_d = KillGuard(Some(daemon));

    let conn = zbus::blocking::connection::Builder::address(bus_addr.as_str())
        .unwrap()
        .build()
        .unwrap();

    let dbus_proxy = zbus::blocking::fdo::DBusProxy::new(&conn).unwrap();
    let bus_name: zbus::names::BusName<'_> =
        "org.freedesktop.impl.portal.desktop.nfua".try_into().unwrap();
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        if dbus_proxy.name_has_owner(bus_name.clone()).unwrap_or(false) {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.impl.portal.desktop.nfua",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.impl.portal.FileChooser",
    )
    .unwrap();

    // Verify version == 4
    let mut ver: Option<u32> = None;
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        if let Ok(v) = proxy.get_property::<u32>("version") {
            ver = Some(v);
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(ver, Some(4), "FileChooser portal version property must be 4");

    // 1. OpenFile
    let h1 = ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1/open1").unwrap();
    let opts: HashMap<&str, Value<'_>> = HashMap::new();
    let (code, map) = proxy
        .call::<_, _, (u32, HashMap<String, OwnedValue>)>(
            "OpenFile",
            &(h1, "org.test.App", "", "Open", opts),
        )
        .unwrap();
    assert_eq!(code, 0);
    assert!(map.contains_key("uris"));

    // 2. SaveFile
    let h2 = ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1/save1").unwrap();
    let mut save_opts: HashMap<&str, Value<'_>> = HashMap::new();
    save_opts.insert("current_name", Value::Str("report.txt".into()));
    let (code2, map2) = proxy
        .call::<_, _, (u32, HashMap<String, OwnedValue>)>(
            "SaveFile",
            &(h2, "org.test.App", "", "Save As", save_opts),
        )
        .unwrap();
    assert_eq!(code2, 0);
    assert!(map2.contains_key("uris"));

    // 3. SaveFiles
    let h3 = ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1/savefiles1").unwrap();
    let opts3: HashMap<&str, Value<'_>> = HashMap::new();
    let (code3, map3) = proxy
        .call::<_, _, (u32, HashMap<String, OwnedValue>)>(
            "SaveFiles",
            &(h3, "org.test.App", "", "Save Files", opts3),
        )
        .unwrap();
    assert_eq!(code3, 0);
    assert!(map3.contains_key("uris"));

    // 4. Settings portal ReadAll bounds check over D-Bus
    let settings_proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.impl.portal.desktop.nfua",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.impl.portal.Settings",
    )
    .unwrap();
    let ok_settings: HashMap<String, HashMap<String, OwnedValue>> = settings_proxy
        .call("ReadAll", &(vec!["org.gnome.*".to_string()],))
        .unwrap();
    assert_eq!(ok_settings.len(), 1);
    assert!(ok_settings.contains_key("org.gnome.desktop.interface"));
    let too_many_ns: Vec<String> = vec!["org.gnome.*".to_string(); 65];
    assert!(
        settings_proxy
            .call::<_, _, HashMap<String, HashMap<String, OwnedValue>>>("ReadAll", &(too_many_ns,))
            .is_err(),
        "Settings.ReadAll must reject > 64 namespace filters"
    );
}

#[test]
fn test_filedialog_ipc_status_get_set_keys_quit_and_idle_exit() {
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-fd-ipc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let _dir_guard = DirGuard(tmp.clone());

    let (bus_addr, _g_dbus) = spawn_private_dbus(&tmp);
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-filedialog-rs"));
    let cfg_home = tmp.join("cfg");

    let daemon = Command::new(&bin)
        .arg("--serve")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .env("XDG_RUNTIME_DIR", &tmp)
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("HOME", &tmp)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("--serve");
    let mut g_daemon = KillGuard(Some(daemon));

    // Wait for live IPC --status to report running: true + theme_which: "apps"
    let dl = Instant::now() + Duration::from_secs(3);
    let mut status_ok = false;
    while Instant::now() < dl {
        let out = Command::new(&bin)
            .arg("--status")
            .env("XDG_RUNTIME_DIR", &tmp)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
            .env("XDG_CONFIG_HOME", &cfg_home)
            .env("HOME", &tmp)
            .output()
            .unwrap();
        let txt = String::from_utf8_lossy(&out.stdout);
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
            if val["running"] == serde_json::json!(true)
                && val["theme_which"] == serde_json::json!("apps")
            {
                assert_eq!(val["version"], serde_json::json!(4), "status={txt}");
                assert_eq!(
                    val["bus_name"],
                    serde_json::json!("org.freedesktop.impl.portal.desktop.nfua")
                );
                status_ok = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(status_ok, "--status reported running daemon via live IPC");

    // Bus scoping: a CLI on a different session bus must not see (or be locked out by) this
    // private-bus daemon.
    let other_out = Command::new(&bin)
        .arg("--status")
        .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/other-bus.sock", tmp.display()))
        .env("XDG_RUNTIME_DIR", &tmp)
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("HOME", &tmp)
        .output()
        .unwrap();
    let other_txt = String::from_utf8_lossy(&other_out.stdout);
    let other_val: serde_json::Value = serde_json::from_str(other_txt.trim()).unwrap_or_default();
    assert_ne!(other_val["running"], serde_json::json!(true), "other bus status={other_txt}");

    // --set view large && --get view
    let set_out = Command::new(&bin)
        .args(["--set", "view", "large"])
        .env("XDG_RUNTIME_DIR", &tmp)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("HOME", &tmp)
        .output()
        .unwrap();
    assert!(set_out.status.success());

    let get_out = Command::new(&bin)
        .args(["--get", "view"])
        .env("XDG_RUNTIME_DIR", &tmp)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("HOME", &tmp)
        .output()
        .unwrap();
    assert!(get_out.status.success());
    let get_val: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&get_out.stdout).trim()).unwrap();
    assert_eq!(get_val, serde_json::json!("large"));

    // --keys --json
    let keys_out = Command::new(&bin)
        .args(["--keys", "--json"])
        .env("XDG_RUNTIME_DIR", &tmp)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("HOME", &tmp)
        .output()
        .unwrap();
    assert!(keys_out.status.success());
    let keys_txt = String::from_utf8_lossy(&keys_out.stdout);
    assert!(keys_txt.contains("idle_minutes"));
    assert!(keys_txt.contains("save_collapsed"));

    // --quit stops daemon cleanly
    let quit_out = Command::new(&bin)
        .arg("--quit")
        .env("XDG_RUNTIME_DIR", &tmp)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("HOME", &tmp)
        .output()
        .unwrap();
    assert!(quit_out.status.success());
    let mut daemon_proc = g_daemon.0.take().unwrap();
    let _ = wait_exit_timeout(&mut daemon_proc, Duration::from_secs(3));

    // Verify 30-min idle auto-exit (accelerated to 1s via NFUA_FILEDIALOG_IDLE_SECS=1)
    let idle_daemon = Command::new(&bin)
        .arg("--serve")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .env("XDG_RUNTIME_DIR", &tmp)
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("HOME", &tmp)
        .env("NFUA_FILEDIALOG_IDLE_SECS", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("idle --serve");
    let mut g_idle = KillGuard(Some(idle_daemon));
    let mut idle_proc = g_idle.0.take().unwrap();
    let st = wait_exit_timeout(&mut idle_proc, Duration::from_secs(4));
    assert!(st.success(), "idle daemon must auto-exit cleanly");
}

#[test]
fn test_filedialog_live_x11_xtest_search_newfolder_save_overwrite_and_portal_close() {
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-fd-xtest-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let sample = tmp.join("sample");
    let home = tmp.join("home");
    let cfg = home.join(".config");
    let rt = tmp.join("rt");
    fs::create_dir_all(sample.join("SubFolder")).unwrap();
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(home.join("Documents")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(sample.join("alpha.txt"), b"hello").unwrap();
    fs::write(sample.join("README.md"), b"# readme").unwrap();
    fs::write(sample.join("existing.txt"), b"already here").unwrap();
    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
    let _dir_guard = DirGuard(tmp.clone());

    let (disp, _g_xvfb) = spawn_private_xvfb(327);
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-filedialog-rs"));

    // ------------------------------------------------------------------
    // Part A: Open mode live X11 xtest (search live filter + New folder + Cancel)
    // ------------------------------------------------------------------
    let sock = rt.join("open_xtest.sock");
    let open_child = Command::new("prlimit")
        .args([
            "--core=1:1",
            bin.to_str().unwrap(),
            "--open",
            "--dir",
            sample.to_str().unwrap(),
            "--title",
            "XTestOpenDialog",
            "--filter",
            "Text Documents|*.txt;*.md",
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
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn open dialog");
    let mut g_open = KillGuard(Some(open_child));
    wait_sock_ready(&sock);

    let (conn, _) = RustConnection::connect(Some(&disp)).unwrap();
    let (owin, wx, wy, ww, _wh) = find_window(&conn, "XTestOpenDialog");
    focus_window(&conn, owin);

    let st0: serde_json::Value =
        serde_json::from_str(&ask_unix_sock(&sock, "STATE").unwrap()).unwrap();
    let rows0 = st0["rows"].as_array().unwrap();
    assert_eq!(rows0.len(), 4); // SubFolder + README.md + alpha.txt + existing.txt

    // Click Search box (top-right inside ChromeBar: x = wx + ww - 160, y = wy + 37)
    xtest_click(&conn, wx + ww as i16 - 160, wy + 37, 1);
    xtest_type_ascii(&conn, "readme");
    std::thread::sleep(Duration::from_millis(80));
    let st1: serde_json::Value =
        serde_json::from_str(&ask_unix_sock(&sock, "STATE").unwrap()).unwrap();
    let rows1: Vec<&str> = st1["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(rows1, vec!["README.md"], "Search box live-filtered file list");

    // Press Escape to clear search
    xtest_key(&conn, 0xff1b);
    std::thread::sleep(Duration::from_millis(80));
    let st2: serde_json::Value =
        serde_json::from_str(&ask_unix_sock(&sock, "STATE").unwrap()).unwrap();
    assert_eq!(st2["rows"].as_array().unwrap().len(), 4);

    // Click "New folder" button (command bar y = wy + 74 + 34 = wy + 108, x = wx + 220)
    xtest_click(&conn, wx + 220, wy + 108, 1);
    std::thread::sleep(Duration::from_millis(100));
    assert!(sample.join("New folder").is_dir(), "New folder button created directory");
    // Commit inline rename with Enter
    xtest_key(&conn, 0xff0d);
    std::thread::sleep(Duration::from_millis(60));

    // Press Escape to cancel Open dialog cleanly
    xtest_key(&conn, 0xff1b);
    let mut open_proc = g_open.0.take().unwrap();
    let open_status = wait_exit_timeout(&mut open_proc, Duration::from_secs(5));
    assert_eq!(open_status.code(), Some(1), "Escape cancels dialog with code 1");

    // ------------------------------------------------------------------
    // Part B: Save mode live X11 xtest (overwrite confirmation dialog + fresh save)
    // ------------------------------------------------------------------
    let sock_s = rt.join("save_xtest.sock");
    let save_child = Command::new("prlimit")
        .args([
            "--core=1:1",
            bin.to_str().unwrap(),
            "--save",
            "--dir",
            sample.to_str().unwrap(),
            "--name",
            "existing.txt",
            "--title",
            "XTestSaveDialog",
            "--filter",
            "Text Documents|*.txt",
            "--test-sock",
            sock_s.to_str().unwrap(),
        ])
        .env("DISPLAY", &disp)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_RUNTIME_DIR", &rt)
        .env("QT_SCREEN_SCALE_FACTORS", "2")
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .env("NFUA_LOCALE", "en")
        .env("LANG", "C.UTF-8")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn save dialog");
    let mut g_save = KillGuard(Some(save_child));
    wait_sock_ready(&sock_s);
    let (swin, _, _, _, _) = find_window(&conn, "XTestSaveDialog");
    focus_window(&conn, swin);
    // Wait past SUBMIT_ARM_DELAY (400ms) so the dialog arms submission against clickjacking.
    std::thread::sleep(Duration::from_millis(450));

    // File name box has focus with "existing" stem selected -> Enter triggers "Confirm Save As"!
    xtest_key(&conn, 0xff0d);
    let (cwin, _, _, _, _) = find_window(&conn, "Confirm Save As");
    focus_window(&conn, cwin);
    // Press Escape to decline overwrite
    xtest_key(&conn, 0xff1b);
    std::thread::sleep(Duration::from_millis(120));

    // Restore focus to Save dialog, type a fresh stem -> "fresh.txt"!
    focus_window(&conn, swin);
    xtest_type_ascii(&conn, "fresh");
    xtest_key(&conn, 0xff0d);
    let mut save_proc = g_save.0.take().unwrap();
    let save_status = wait_exit_timeout(&mut save_proc, Duration::from_secs(5));
    assert!(save_status.success(), "Save dialog accepted fresh.txt");
    let mut chosen = String::new();
    if let Some(mut out) = save_proc.stdout.take() {
        out.read_to_string(&mut chosen).unwrap();
    }
    assert_eq!(chosen.trim(), sample.join("fresh.txt").display().to_string());

    // ------------------------------------------------------------------
    // Part C: Private D-Bus portal live OpenFile cancelled by Request.Close() -> code 2
    // ------------------------------------------------------------------
    let (bus_addr, _g_dbus) = spawn_private_dbus(&rt);
    let portal = Command::new("prlimit")
        .args(["--core=1:1", bin.to_str().unwrap(), "--serve"])
        .env("DISPLAY", &disp)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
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
        .expect("portal --serve");
    let _g_portal = KillGuard(Some(portal));

    let bus_conn = zbus::blocking::connection::Builder::address(bus_addr.as_str())
        .unwrap()
        .build()
        .unwrap();
    let dbus_proxy = zbus::blocking::fdo::DBusProxy::new(&bus_conn).unwrap();
    let bus_name: zbus::names::BusName<'_> =
        "org.freedesktop.impl.portal.desktop.nfua".try_into().unwrap();
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        if dbus_proxy.name_has_owner(bus_name.clone()).unwrap_or(false) {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let fc_proxy = zbus::blocking::Proxy::new(
        &bus_conn,
        "org.freedesktop.impl.portal.desktop.nfua",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.impl.portal.FileChooser",
    )
    .unwrap();
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        if fc_proxy.get_property::<u32>("version").is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    // Unauthorized caller (not owning org.freedesktop.portal.Desktop) must be rejected on FileChooser and Settings!
    {
        let h_unauth = ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1/unauth").unwrap();
        let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let unauth_res = fc_proxy.call::<_, _, (u32, HashMap<String, OwnedValue>)>(
            "OpenFile",
            &(h_unauth, "org.evil.Sandbox", "", "Spoof", empty_opts),
        );
        assert!(
            unauth_res.is_err(),
            "Direct FileChooser backend call from non-portal sender must be rejected"
        );
        let settings_unauth = zbus::blocking::Proxy::new(
            &bus_conn,
            "org.freedesktop.impl.portal.desktop.nfua",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.impl.portal.Settings",
        )
        .unwrap();
        assert!(
            settings_unauth
                .call::<_, _, HashMap<String, HashMap<String, OwnedValue>>>(
                    "ReadAll",
                    &(Vec::<String>::new(),),
                )
                .is_err(),
            "Direct Settings backend call from non-portal sender must be rejected"
        );
    }

    let req_path = "/org/freedesktop/portal/desktop/request/1/close_live";
    let bus_addr_bg = bus_addr.clone();
    let sample_str = sample.display().to_string();
    let (conn_tx, conn_rx) = std::sync::mpsc::channel::<zbus::blocking::Connection>();
    let caller = std::thread::spawn(move || {
        // Authorized xdg-desktop-portal frontend claims org.freedesktop.portal.Desktop.
        let c = zbus::blocking::connection::Builder::address(bus_addr_bg.as_str())
            .unwrap()
            .name("org.freedesktop.portal.Desktop")
            .unwrap()
            .build()
            .unwrap();
        let _ = conn_tx.send(c.clone());
        let p = zbus::blocking::Proxy::new(
            &c,
            "org.freedesktop.impl.portal.desktop.nfua",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.impl.portal.FileChooser",
        )
        .unwrap();
        let h = ObjectPath::try_from(req_path).unwrap();
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        let mut fb = sample_str.into_bytes();
        fb.push(0);
        opts.insert("current_folder", Value::from(fb));
        p.call::<_, _, (u32, HashMap<String, OwnedValue>)>(
            "OpenFile",
            &(h, "org.test.Close", "", "LivePortalClose", opts),
        )
        .unwrap()
    });
    let creator_conn = conn_rx.recv_timeout(Duration::from_secs(3)).unwrap();

    // Wait for live X11 dialog to appear
    let _ = find_window(&conn, "LivePortalClose");

    // Unauthorized sender calling Request.Close() must be rejected!
    let unauth_req_proxy = zbus::blocking::Proxy::new(
        &bus_conn,
        "org.freedesktop.impl.portal.desktop.nfua",
        req_path,
        "org.freedesktop.impl.portal.Request",
    )
    .unwrap();
    assert!(
        unauth_req_proxy.call::<_, _, ()>("Close", &()).is_err(),
        "Unauthorized sender must not be able to close another sender's portal request"
    );

    // Authorized creator / org.freedesktop.portal.Desktop calling Request.Close() succeeds
    let req_proxy = zbus::blocking::Proxy::new(
        &creator_conn,
        "org.freedesktop.impl.portal.desktop.nfua",
        req_path,
        "org.freedesktop.impl.portal.Request",
    )
    .unwrap();
    req_proxy.call::<_, _, ()>("Close", &()).unwrap();
    let (close_code, _) = caller.join().unwrap();
    assert_eq!(close_code, 2, "Request.Close() must return portal response code 2");
}
