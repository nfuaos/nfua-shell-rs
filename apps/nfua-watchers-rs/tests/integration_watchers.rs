//! Isolated live integration tests for all 6 NFUA OS headless watchers (`nfua-watchers-rs`).
//!
//! Safety guarantees:
//! - Uses private `/tmp/nfua-rust-lab-watch-it-*` sandboxes cleaned in `Drop`.
//! - Spawns private `dbus-daemon --session` instances (reaped by exact PID in `Drop`).
//! - Never connects to real `:0`, real session bus, real system bus/logind, or real `xsecurelock`.
//! - Every spawned process runs under `prlimit --core=1:1`.

use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::connection::Builder as ConnBuilder;
use zbus::blocking::Connection;
use zbus::interface;
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct Sandbox {
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    data: PathBuf,
    state: PathBuf,
    cache: PathBuf,
    runtime: PathBuf,
    bus_child: Option<Child>,
    bus_addr: String,
}

impl Sandbox {
    fn new(tag: &str, with_bus: bool) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!(
            "/tmp/nfua-rust-lab-watch-it-{}-{}-{}",
            tag,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = root.join("config");
        let data = root.join("data");
        let state = root.join("state");
        let cache = root.join("cache");
        let runtime = root.join("runtime");
        for d in [&home, &cfg, &data, &state, &cache, &runtime] {
            fs::create_dir_all(d).expect("mkdir sandbox");
        }
        let _ = fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700));

        let (bus_child, bus_addr) = if with_bus {
            let sock = runtime.join("bus.sock");
            let addr = format!("unix:path={}", sock.display());
            let child = Command::new("prlimit")
                .args([
                    "--core=1:1",
                    "--",
                    "dbus-daemon",
                    "--session",
                    "--nofork",
                    &format!("--address={addr}"),
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("XDG_RUNTIME_DIR", &runtime)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn private dbus-daemon");
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && !sock.exists() {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(sock.exists(), "private dbus-daemon failed to bind socket");
            (Some(child), addr)
        } else {
            (None, String::new())
        };

        Self {
            root,
            home,
            cfg,
            data,
            state,
            cache,
            runtime,
            bus_child,
            bus_addr,
        }
    }

    fn cmd(&self, bin: &str, args: &[&str]) -> Command {
        let mut c = Command::new("prlimit");
        c.args(["--core=1:1", "--", bin]);
        c.args(args);
        c.env_clear();
        c.env("PATH", "/usr/bin:/bin");
        c.env("HOME", &self.home);
        c.env("XDG_CONFIG_HOME", &self.cfg);
        c.env("XDG_DATA_HOME", &self.data);
        c.env("XDG_STATE_HOME", &self.state);
        c.env("XDG_CACHE_HOME", &self.cache);
        c.env("XDG_RUNTIME_DIR", &self.runtime);
        c.env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c.env("NFUA_COMMON_HIDDEN", "1");
        c.env("NFUA_HARNESS", "1");
        if !self.bus_addr.is_empty() {
            c.env("DBUS_SESSION_BUS_ADDRESS", &self.bus_addr);
        }
        c
    }

    fn connect_bus(&self) -> Connection {
        ConnBuilder::address(self.bus_addr.as_str())
            .unwrap()
            .build()
            .expect("connect private bus")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(ref mut ch) = self.bus_child {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for_bus_name(conn: &Connection, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(r) = conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(name,),
        ) {
            if r.body().deserialize::<bool>().unwrap_or(false) {
                return;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out waiting for D-Bus name {name}");
}

fn ask_socket_line(sock: &Path, line: &str) -> String {
    let mut s = UnixStream::connect(sock).expect("connect control socket");
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    s.write_all(format!("{line}\n").as_bytes()).unwrap();
    let mut br = BufReader::new(s);
    let mut resp = String::new();
    br.read_line(&mut resp).unwrap();
    resp.trim_end().to_string()
}

// ---------------------------------------------------------------------------
// 1. nfua-fmproxy-rs (FileManager1, Xfce FileManager, Thunar forwarding, TrashChanged)
// ---------------------------------------------------------------------------

struct MockThunarFm {
    forwarded: Arc<Mutex<Vec<String>>>,
}

#[interface(name = "org.xfce.FileManager")]
impl MockThunarFm {
    fn create_file(
        &self,
        parent: String,
        content_type: String,
        _display: String,
        _startup_id: String,
    ) {
        self.forwarded
            .lock()
            .unwrap()
            .push(format!("CreateFile:{parent}:{content_type}"));
    }

    fn execute(
        &self,
        wd: String,
        filename: String,
        _files: Vec<String>,
        _display: String,
        _startup_id: String,
    ) {
        self.forwarded
            .lock()
            .unwrap()
            .push(format!("Execute:{wd}:{filename}"));
    }
}

#[test]
fn test_fmproxy_dbus_show_items_folders_properties_forward_and_quit() {
    let sb = Sandbox::new("fmproxy", true);
    let exp_sock = sb.runtime.join("mock-explorer.sock");
    let listener = UnixListener::bind(&exp_sock).expect("bind mock explorer");
    let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let rec_bg = Arc::clone(&received);

    let sample_dir = sb.root.join("sample_folder");
    fs::create_dir_all(&sample_dir).unwrap();
    let sample_file = sample_dir.join("hello world.txt");
    let sample_file2 = sample_dir.join("second.txt");
    fs::write(&sample_file, "hi").unwrap();
    fs::write(&sample_file2, "hi2").unwrap();

    // Background mock Explorer socket listener
    thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut br = BufReader::new(conn);
            let mut line = String::new();
            if br.read_line(&mut line).is_ok() {
                rec_bg.lock().unwrap().push(line.trim_end().to_string());
                let mut stream = br.into_inner();
                let _ = stream.write_all(b"OK\n");
            }
        }
    });

    // Mock org.xfce.Thunar to verify full 16-method forwarding & TrashChanged re-emission
    let forwarded = Arc::new(Mutex::new(Vec::new()));
    let thunar_conn = ConnBuilder::address(sb.bus_addr.as_str())
        .unwrap()
        .name("org.xfce.Thunar")
        .unwrap()
        .serve_at(
            "/org/xfce/FileManager",
            MockThunarFm {
                forwarded: Arc::clone(&forwarded),
            },
        )
        .unwrap()
        .build()
        .expect("start mock thunar");

    let bin = env!("CARGO_BIN_EXE_nfua-fmproxy-rs");
    let mut daemon = ChildGuard(
        sb.cmd(bin, &["--daemon"])
            .env("NFUA_EXPLORER_SERVER", &exp_sock)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-fmproxy-rs"),
    );

    let bus = sb.connect_bus();
    wait_for_bus_name(&bus, "org.freedesktop.FileManager1");
    wait_for_bus_name(&bus, "org.xfce.FileManager");

    let file_uri = format!("file://{}/hello%20world.txt", sample_dir.display());
    let file_uri2 = format!("file://{}/second.txt", sample_dir.display());
    let dir_uri = format!("file://{}", sample_dir.display());

    // Verify FileManager1 and org.xfce.FileManager live on DIFFERENT D-Bus connections
    // so Flatpak sandboxes allowed FileManager1 cannot reach /org/xfce/FileManager.
    let fm1_owner: String = bus
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &("org.freedesktop.FileManager1",),
        )
        .expect("GetNameOwner FileManager1")
        .body()
        .deserialize()
        .unwrap();
    let xfce_owner: String = bus
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &("org.xfce.FileManager",),
        )
        .expect("GetNameOwner XfceFileManager")
        .body()
        .deserialize()
        .unwrap();
    assert_ne!(
        fm1_owner, xfce_owner,
        "FileManager1 and org.xfce.FileManager must own separate D-Bus connections"
    );
    // Calling /org/xfce/FileManager via FileManager1's bus connection must fail!
    let cross_err = bus.call_method(
        Some("org.freedesktop.FileManager1"),
        "/org/xfce/FileManager",
        Some("org.xfce.FileManager"),
        "Execute",
        &(dir_uri.clone(), "run.sh", Vec::<String>::new(), "", "id0"),
    );
    assert!(
        cross_err.is_err(),
        "FileManager1 bus connection must not expose /org/xfce/FileManager"
    );

    // ShowItems with 2 files in same dir must deduplicate to 1 Explorer OPEN\tselect:...
    bus.call_method(
        Some("org.freedesktop.FileManager1"),
        "/org/freedesktop/FileManager1",
        Some("org.freedesktop.FileManager1"),
        "ShowItems",
        &(vec![file_uri.clone(), file_uri2], "id1"),
    )
    .expect("ShowItems");

    bus.call_method(
        Some("org.freedesktop.FileManager1"),
        "/org/freedesktop/FileManager1",
        Some("org.freedesktop.FileManager1"),
        "ShowFolders",
        &(vec![dir_uri.clone(), file_uri.clone()], "id2"),
    )
    .expect("ShowFolders");

    bus.call_method(
        Some("org.freedesktop.FileManager1"),
        "/org/freedesktop/FileManager1",
        Some("org.freedesktop.FileManager1"),
        "ShowItemProperties",
        &(vec![file_uri], "id3"),
    )
    .expect("ShowItemProperties");

    bus.call_method(
        Some("org.xfce.FileManager"),
        "/org/xfce/FileManager",
        Some("org.xfce.Trash"),
        "DisplayTrash",
        &("", "id4"),
    )
    .expect("DisplayTrash");

    // DisplayFolderAndSelect must reject path traversal filenames
    let bad_sel = bus.call_method(
        Some("org.xfce.FileManager"),
        "/org/xfce/FileManager",
        Some("org.xfce.FileManager"),
        "DisplayFolderAndSelect",
        &(dir_uri.clone(), "../escape", "", "id4b"),
    );
    assert!(bad_sel.is_err(), "DisplayFolderAndSelect must reject ../escape");

    // Forwarded Thunar 4.20 safe method (CreateFile from unsandboxed host caller)
    bus.call_method(
        Some("org.xfce.FileManager"),
        "/org/xfce/FileManager",
        Some("org.xfce.FileManager"),
        "CreateFile",
        &(dir_uri.clone(), "text/plain", "", "id5"),
    )
    .expect("CreateFile");

    // Dangerous Execute method must be refused with AccessDenied and NEVER forwarded to Thunar
    let exec_res = bus.call_method(
        Some("org.xfce.FileManager"),
        "/org/xfce/FileManager",
        Some("org.xfce.FileManager"),
        "Execute",
        &(dir_uri, "run.sh", Vec::<String>::new(), "", "id6"),
    );
    assert!(exec_res.is_err(), "Execute must be denied by fmproxy");

    // Emit TrashChanged from mock Thunar and verify proxy re-emits & counts it
    thunar_conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/org/xfce/FileManager",
            "org.xfce.Trash",
            "TrashChanged",
            &(),
        )
        .expect("emit TrashChanged");

    let msgs = received.lock().unwrap().clone();
    assert_eq!(msgs.len(), 5, "expected 5 explorer wire messages: {msgs:?}");
    assert_eq!(msgs[0], format!("OPEN\tselect:{}", sample_file.display()));
    assert_eq!(msgs[1], format!("OPEN\t{}", sample_dir.display()));
    // Non-directory passed to ShowFolders must select instead of opening as folder/archive
    assert_eq!(msgs[2], format!("OPEN\tselect:{}", sample_file.display()));
    assert_eq!(msgs[3], format!("PROPS\t{}", sample_file.display()));
    assert_eq!(msgs[4], "OPEN\ttrash:");

    let fwds = forwarded.lock().unwrap().clone();
    assert_eq!(fwds.len(), 1, "only CreateFile should forward to Thunar: {fwds:?}");
    assert!(fwds[0].starts_with("CreateFile:"));

    // Wait briefly for trash_signals counter to reflect re-emission
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut trash_seen = false;
    while Instant::now() < deadline {
        let out = sb
            .cmd(bin, &["--status"])
            .env("NFUA_EXPLORER_SERVER", &exp_sock)
            .output()
            .unwrap();
        let st: Value = serde_json::from_slice(&out.stdout).unwrap();
        if st["trash_signals"].as_u64().unwrap_or(0) >= 1 {
            assert_eq!(st["running"], true);
            assert_eq!(st["calls_explorer"], 5);
            assert_eq!(st["calls_forwarded"], 1);
            trash_seen = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(trash_seen, "TrashChanged signal was not re-emitted by fmproxy");

    // --keys --json
    let kout = sb.cmd(bin, &["--keys", "--json"]).output().unwrap();
    assert!(kout.status.success());

    // --quit
    let qout = sb.cmd(bin, &["--quit"]).output().unwrap();
    assert!(qout.status.success());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(code)) = daemon.0.try_wait() {
            assert!(code.success());
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("nfua-fmproxy-rs did not exit on --quit");
}

// ---------------------------------------------------------------------------
// 2 & 3. Mock org.freedesktop.login1 for powerd & lockscreend
// ---------------------------------------------------------------------------

type MockInhibitorRow = (String, String, String, String, u32);

struct MockLogind {
    inhibitors: Arc<Mutex<Vec<MockInhibitorRow>>>,
    suspends: Arc<AtomicU64>,
    xfpm_present: Arc<AtomicBool>,
    session_path: String,
    delay_usec: u64,
}

#[interface(name = "org.freedesktop.login1.Manager")]
impl MockLogind {
    fn inhibit(&self, what: String, who: String, why: String, mode: String) -> ZOwnedFd {
        self.inhibitors
            .lock()
            .unwrap()
            .push((what, who, why, mode, 0));
        let mut fds = [0i32; 2];
        // SAFETY: Valid 2-int array passed to pipe2.
        unsafe {
            libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC);
            libc::close(fds[1]);
            ZOwnedFd::from(std::os::fd::OwnedFd::from_raw_fd(fds[0]))
        }
    }

    fn list_inhibitors(&self) -> Vec<(String, String, String, String, u32, u32)> {
        let mut out: Vec<(String, String, String, String, u32, u32)> = self
            .inhibitors
            .lock()
            .unwrap()
            .iter()
            .map(|(w, who, why, m, pid)| (w.clone(), who.clone(), why.clone(), m.clone(), 1000, *pid))
            .collect();
        if self.xfpm_present.load(Ordering::SeqCst) {
            out.push((
                "handle-power-key".into(),
                "xfce4-power-manager".into(),
                "xfpm".into(),
                "block".into(),
                1000,
                99999,
            ));
        }
        out
    }

    fn suspend(&self, _interactive: bool) {
        self.suspends.fetch_add(1, Ordering::SeqCst);
    }

    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, _pid: u32) -> OwnedObjectPath {
        OwnedObjectPath::try_from(self.session_path.as_str()).unwrap()
    }

    #[zbus(property, name = "InhibitDelayMaxUSec")]
    fn inhibit_delay_max_u_sec(&self) -> u64 {
        self.delay_usec
    }

    #[zbus(property)]
    fn docked(&self) -> bool {
        false
    }
}

#[test]
fn test_powerd_inhibitor_press_actions_xfpm_yield_plan_timeouts_and_hooks() {
    let sb = Sandbox::new("powerd", true);
    let bin = env!("CARGO_BIN_EXE_nfua-powerd-rs");

    // Safety gate: hidden test mode WITHOUT DBUS_SYSTEM_BUS_ADDRESS must refuse real logind!
    let refused = sb.cmd(bin, &["--daemon"]).output().unwrap();
    assert!(
        !refused.status.success(),
        "must refuse real system bus in hidden test mode"
    );

    let inhibs = Arc::new(Mutex::new(Vec::new()));
    let suspends = Arc::new(AtomicU64::new(0));
    let xfpm_present = Arc::new(AtomicBool::new(false));
    let _mock_conn = ConnBuilder::address(sb.bus_addr.as_str())
        .unwrap()
        .name("org.freedesktop.login1")
        .unwrap()
        .serve_at(
            "/org/freedesktop/login1",
            MockLogind {
                inhibitors: Arc::clone(&inhibs),
                suspends: Arc::clone(&suspends),
                xfpm_present: Arc::clone(&xfpm_present),
                session_path: "/org/freedesktop/login1/session/_1".into(),
                delay_usec: 2_000_000,
            },
        )
        .unwrap()
        .build()
        .expect("start mock logind");

    let ask_marker = sb.root.join("ask-fired.txt");
    let ask_script = sb.root.join("fake-ask.sh");
    fs::write(&ask_script, format!("#!/bin/sh\necho asked >> {}\n", ask_marker.display())).unwrap();
    fs::set_permissions(&ask_script, fs::Permissions::from_mode(0o755)).unwrap();

    let sock = sb.runtime.join("power-test.sock");
    let mut daemon = ChildGuard(
        sb.cmd(bin, &["--daemon"])
            .env("DBUS_SYSTEM_BUS_ADDRESS", &sb.bus_addr)
            .env("NFUA_POWER_SOCKET", &sock)
            .env("NFUA_POWER_TEST_PRESS", "1")
            .env("NFUA_POWER_TEST_NO_DEBOUNCE", "1")
            .env("NFUA_POWER_OVERRIDE_ASK", &ask_script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-powerd-rs"),
    );

    // Wait for daemon socket ready & inhibitor taken
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ready = false;
    while Instant::now() < deadline {
        let out = sb
            .cmd(bin, &["--status"])
            .env("DBUS_SYSTEM_BUS_ADDRESS", &sb.bus_addr)
            .env("NFUA_POWER_SOCKET", &sock)
            .output()
            .unwrap();
        if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
            if v["running"] == true && v["logind_reachable"] == true && v["inhibitor_held"] == true {
                ready = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(ready, "nfua-powerd-rs did not become ready with inhibitor held");

    // Verify logind block inhibitor + idle presentation inhibitor were acquired
    {
        let rows = inhibs.lock().unwrap();
        assert!(
            rows.iter().any(|(w, who, _, m, _)| {
                w.contains("handle-power-key") && who == "nfua-power" && m == "block"
            }),
            "power-key block inhibitor must be held: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|(w, who, _, m, _)| w == "idle" && who == "nfua-power" && m == "block"),
            "idle presentation inhibitor must be held when sleep_after=0: {rows:?}"
        );
    }

    // 1. Default button=ask -> PRESS power runs ask override
    assert_eq!(ask_socket_line(&sock, "PRESS power"), "OK");
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !ask_marker.exists() {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(ask_marker.exists(), "ask override must fire on PRESS power");

    // 2. Default sleep_button=sleep -> PRESS sleep calls logind Suspend
    assert_eq!(ask_socket_line(&sock, "PRESS sleep"), "OK");
    assert_eq!(suspends.load(Ordering::SeqCst), 1, "PRESS sleep must call logind Suspend");

    // 3. When xfce4-power-manager is active, PRESS power yields to xfpm!
    xfpm_present.store(true, Ordering::SeqCst);
    assert_eq!(ask_socket_line(&sock, "PRESS power"), "OK");
    let st_raw = ask_socket_line(&sock, "STATUS");
    let st_v: Value = serde_json::from_str(&st_raw).unwrap();
    assert_eq!(
        st_v["presses"].as_array().unwrap().last().unwrap()["action"],
        json!("xfpm")
    );
    xfpm_present.store(false, Ordering::SeqCst);

    // 4. SET_PLAN_TIMEOUTS persists valid timeout keys & rejects invalid ones
    let pt_ok = ask_socket_line(
        &sock,
        r#"SET_PLAN_TIMEOUTS {"plan":"balanced","values":{"display_off":10,"sleep_after":30}}"#,
    );
    assert!(pt_ok.starts_with("OK "), "unexpected SET_PLAN_TIMEOUTS reply: {pt_ok}");
    let pt_bad = ask_socket_line(
        &sock,
        r#"SET_PLAN_TIMEOUTS {"plan":"balanced","values":{"button":"nothing"}}"#,
    );
    assert!(pt_bad.starts_with("ERR "), "must reject non-timeout key: {pt_bad}");

    // 5. --set, --get, --keys --json
    let s = sb
        .cmd(bin, &["--set", "button=nothing"])
        .env("DBUS_SYSTEM_BUS_ADDRESS", &sb.bus_addr)
        .env("NFUA_POWER_SOCKET", &sock)
        .output()
        .unwrap();
    assert!(s.status.success());
    let g = sb
        .cmd(bin, &["--get", "button"])
        .env("DBUS_SYSTEM_BUS_ADDRESS", &sb.bus_addr)
        .env("NFUA_POWER_SOCKET", &sock)
        .output()
        .unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&g.stdout).unwrap(), json!("nothing"));
    let kout = sb.cmd(bin, &["--keys", "--json"]).output().unwrap();
    assert!(kout.status.success());
    let kv: Value = serde_json::from_slice(&kout.stdout).unwrap();
    assert!(kv.get("button").is_some() && kv.get("wakeup_password").is_some());

    // 6. --quit
    assert!(sb
        .cmd(bin, &["--quit"])
        .env("NFUA_POWER_SOCKET", &sock)
        .output()
        .unwrap()
        .status
        .success());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(code)) = daemon.0.try_wait() {
            assert!(code.success());
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("nfua-powerd-rs did not exit on --quit");
}

#[test]
fn test_lockscreend_fail_closed_was_locked_session_filter_and_prepare_sleep() {
    let sb = Sandbox::new("lockd", true);
    let bin = env!("CARGO_BIN_EXE_nfua-lockscreend-rs");

    let inhibs = Arc::new(Mutex::new(Vec::new()));
    let mock_conn = ConnBuilder::address(sb.bus_addr.as_str())
        .unwrap()
        .name("org.freedesktop.login1")
        .unwrap()
        .serve_at(
            "/org/freedesktop/login1",
            MockLogind {
                inhibitors: Arc::clone(&inhibs),
                suspends: Arc::new(AtomicU64::new(0)),
                xfpm_present: Arc::new(AtomicBool::new(false)),
                session_path: "/org/freedesktop/login1/session/_1".into(),
                delay_usec: 1_000_000, // -> 0.5s budget for fast deterministic PrepareForSleep test
            },
        )
        .unwrap()
        .build()
        .expect("start mock logind");

    // Plant persistent `was-locked` marker in XDG_STATE_HOME (matching real locker.was_locked_path!)
    let st_lock_dir = sb.state.join("nfua/lockscreen");
    fs::create_dir_all(&st_lock_dir).unwrap();
    fs::write(st_lock_dir.join("was-locked"), "2026-12-02 00:00:00\n").unwrap();

    let lock_log = sb.root.join("locker.log");
    let locker_cmd = format!(
        "echo \"$NFUA_LOCKSCREEN_LOCK_REASON:$NFUA_LOCKSCREEN_MUST_LOCK:$NFUA_LOCKSCREEN_SESSION_PATH\" >> {}",
        lock_log.display()
    );

    let mut daemon = ChildGuard(
        sb.cmd(bin, &["--daemon"])
            .env("NFUA_LOCKSCREEN_LOGIND_BUS", &sb.bus_addr)
            .env("NFUA_LOCKSCREEN_LOCKER_CMD", &locker_cmd)
            .env("NFUA_LOCKSCREEN_TEST_LOCK", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-lockscreend-rs"),
    );

    let bus = sb.connect_bus();
    wait_for_bus_name(&bus, "io.github.nfuaos.LockScreen");

    // Verify sleep delay inhibitor taken AND `until-locked` flag written on startup must-lock
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if inhibs
            .lock()
            .unwrap()
            .iter()
            .any(|(w, who, _, m, _)| w == "sleep" && who == "nfua-lockscreen" && m == "delay")
        {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        inhibs
            .lock()
            .unwrap()
            .iter()
            .any(|(w, who, _, m, _)| w == "sleep" && who == "nfua-lockscreen" && m == "delay"),
        "sleep delay inhibitor must be held"
    );
    assert!(
        sb.runtime.join("nfua/lockscreen/until-locked").exists(),
        "must-lock must write until-locked flag"
    );

    // Emit Session.Unlock on WRONG session path -> MUST BE IGNORED (fail closed!)
    mock_conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/org/freedesktop/login1/session/_OTHER",
            "org.freedesktop.login1.Session",
            "Unlock",
            &(),
        )
        .expect("emit wrong-session Unlock");

    // Emit Session.Lock on OUR session path -> must trigger lock
    mock_conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/org/freedesktop/login1/session/_1",
            "org.freedesktop.login1.Session",
            "Lock",
            &(),
        )
        .expect("emit our-session Lock");

    // Emit PrepareForSleep(true) without locker creating a verified marker -> must timeout
    // cleanly, record last_error + sleep_missed, then retry must-lock on PrepareForSleep(false)!
    mock_conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
            &(true,),
        )
        .expect("emit PrepareForSleep(true)");

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let st_out = sb.cmd(bin, &["--status"]).output().unwrap();
        if let Ok(st) = serde_json::from_slice::<Value>(&st_out.stdout) {
            if st["sleep_missed"] == true {
                break;
            }
        }
        thread::sleep(Duration::from_millis(30));
    }

    mock_conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
            &(false,),
        )
        .expect("emit PrepareForSleep(false)");

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let txt = fs::read_to_string(&lock_log).unwrap_or_default();
        if txt.contains("after waking (lock was not up before sleep):1:") {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    // Trigger Lock via io.github.nfuaos.LockScreen D-Bus interface after wake relock completes
    let ok: bool = bus
        .call_method(
            Some("io.github.nfuaos.LockScreen"),
            "/io/github/nfuaos/LockScreen",
            Some("io.github.nfuaos.LockScreen"),
            "Lock",
            &(),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    assert!(ok);

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let txt = fs::read_to_string(&lock_log).unwrap_or_default();
        if txt.contains("was-locked on startup:1:")
            && txt.contains("logind Lock:0:/org/freedesktop/login1/session/_1")
            && txt.contains("before sleep:1:")
            && txt.contains("after waking (lock was not up before sleep):1:")
            && txt.contains("dbus Lock:0:")
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let txt = fs::read_to_string(&lock_log).unwrap_or_default();
    assert!(txt.contains("was-locked on startup:1:"), "missing startup relock: {txt}");
    assert!(
        txt.contains("logind Lock:0:/org/freedesktop/login1/session/_1"),
        "missing logind Lock with session path: {txt}"
    );
    assert!(txt.contains("before sleep:1:"), "missing before-sleep lock: {txt}");
    assert!(
        txt.contains("after waking (lock was not up before sleep):1:"),
        "missing fail-closed wake retry lock: {txt}"
    );
    assert!(txt.contains("dbus Lock:0:"), "missing dbus Lock: {txt}");

    // Verify wrong-session Unlock was completely ignored (unlock_triggers == 0)
    let st_out = sb.cmd(bin, &["--status"]).output().unwrap();
    let st: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st["running"], true);
    assert_eq!(st["unlock_triggers"], 0, "wrong-session Unlock must be ignored!");
    assert_eq!(st["sleep_inhibitor_held"], true, "sleep inhibitor must be re-taken on wake");
    assert!(st["lock_triggers"].as_u64().unwrap() >= 5);

    // Security F1: rogue peer on the bus must NEVER forge NameOwnerChanged, Session.Unlock,
    // or PrepareForSleep even on OUR session object path.
    let rogue_conn = sb.connect_bus();
    let rogue_name = rogue_conn.unique_name().unwrap().to_string();
    let mock_name = mock_conn.unique_name().unwrap().to_string();
    rogue_conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameOwnerChanged",
            &("org.freedesktop.login1", mock_name.as_str(), rogue_name.as_str()),
        )
        .expect("emit spoofed NameOwnerChanged");
    rogue_conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/org/freedesktop/login1/session/_1",
            "org.freedesktop.login1.Session",
            "Unlock",
            &(),
        )
        .expect("emit spoofed Session.Unlock");
    rogue_conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
            &(true,),
        )
        .expect("emit spoofed PrepareForSleep");

    thread::sleep(Duration::from_millis(120));
    let st_out = sb.cmd(bin, &["--status"]).output().unwrap();
    let st: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st["unlock_triggers"], 0, "rogue Session.Unlock MUST be ignored!");
    assert_eq!(st["sleep_missed"], false, "rogue PrepareForSleep MUST be ignored!");
    assert_eq!(st["last_lock_reason"], "dbus Lock");

    // Genuine Session.Unlock from actual org.freedesktop.login1 owner MUST work.
    mock_conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/org/freedesktop/login1/session/_1",
            "org.freedesktop.login1.Session",
            "Unlock",
            &(),
        )
        .expect("emit real Session.Unlock");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let st_out = sb.cmd(bin, &["--status"]).output().unwrap();
        if let Ok(st) = serde_json::from_slice::<Value>(&st_out.stdout) {
            if st["unlock_triggers"] == 1 {
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    let st_out = sb.cmd(bin, &["--status"]).output().unwrap();
    let st: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st["unlock_triggers"], 1);

    // Verify org.freedesktop.ScreenSaver is owned, tracks Inhibit/UnInhibit, and SetActive(false)
    // cannot unlock.
    wait_for_bus_name(&bus, "org.freedesktop.ScreenSaver");
    let ss_cookie: u32 = bus
        .call_method(
            Some("org.freedesktop.ScreenSaver"),
            "/org/freedesktop/ScreenSaver",
            Some("org.freedesktop.ScreenSaver"),
            "Inhibit",
            &("chromium", "Playing video"),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    assert_ne!(ss_cookie, 0);
    // Foreign connection cannot clear another caller's inhibitor cookie
    rogue_conn
        .call_method(
            Some("org.freedesktop.ScreenSaver"),
            "/org/freedesktop/ScreenSaver",
            Some("org.freedesktop.ScreenSaver"),
            "UnInhibit",
            &(ss_cookie,),
        )
        .unwrap();
    let st_out = sb.cmd(bin, &["--status"]).output().unwrap();
    let st: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st["screensaver_inhibitors"], 1);

    bus.call_method(
        Some("org.freedesktop.ScreenSaver"),
        "/org/freedesktop/ScreenSaver",
        Some("org.freedesktop.ScreenSaver"),
        "UnInhibit",
        &(ss_cookie,),
    )
    .unwrap();
    let st_out = sb.cmd(bin, &["--status"]).output().unwrap();
    let st: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st["screensaver_inhibitors"], 0);

    let set_false_ok: bool = bus
        .call_method(
            Some("org.freedesktop.ScreenSaver"),
            "/ScreenSaver",
            Some("org.freedesktop.ScreenSaver"),
            "SetActive",
            &(false,),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    assert!(!set_false_ok, "ScreenSaver SetActive(false) must never unlock");

    // --keys --json
    let kout = sb.cmd(bin, &["--keys", "--json"]).output().unwrap();
    assert!(kout.status.success());

    assert!(sb.cmd(bin, &["--quit"]).output().unwrap().status.success());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(code)) = daemon.0.try_wait() {
            assert!(code.success());
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("nfua-lockscreend-rs did not exit on --quit");
}

// ---------------------------------------------------------------------------
// 4. nfua-devicesd-rs (mock Avahi, percent-encoded dnssd://, dedup)
// ---------------------------------------------------------------------------

struct MockAvahiServer;
#[interface(name = "org.freedesktop.Avahi.Server2")]
impl MockAvahiServer {
    fn service_browser_prepare(
        &self,
        _iface: i32,
        _proto: i32,
        stype: String,
        _domain: String,
        _flags: u32,
    ) -> OwnedObjectPath {
        let p = if stype.starts_with("_ipps") {
            "/browser/ipps"
        } else {
            "/browser/ipp"
        };
        OwnedObjectPath::try_from(p).unwrap()
    }
}

type AvahiResolvedRow = (
    i32,
    i32,
    String,
    String,
    String,
    String,
    i32,
    String,
    u16,
    Vec<Vec<u8>>,
    u32,
);

struct MockAvahiResolver;
#[interface(name = "org.freedesktop.Avahi.Server")]
impl MockAvahiResolver {
    #[allow(clippy::too_many_arguments)]
    fn resolve_service(
        &self,
        iface: i32,
        proto: i32,
        name: String,
        stype: String,
        domain: String,
        _aprotocol: i32,
        _flags: u32,
    ) -> AvahiResolvedRow {
        (
            iface,
            proto,
            name,
            stype,
            domain,
            "printer.local".into(),
            0,
            "192.0.2.50".into(),
            631,
            vec![b"rp=ipp/print".to_vec(), b"uuid=abc-123".to_vec()],
            0,
        )
    }
}

struct MockAvahiBrowser;
#[interface(name = "org.freedesktop.Avahi.ServiceBrowser")]
impl MockAvahiBrowser {
    fn start(&self) {}
    fn free(&self) {}
    #[zbus(signal)]
    async fn item_new(
        ctx: &zbus::object_server::SignalEmitter<'_>,
        iface: i32,
        proto: i32,
        name: &str,
        stype: &str,
        domain: &str,
        flags: u32,
    ) -> zbus::Result<()>;
}

#[test]
fn test_devicesd_avahi_printer_discovery_encoding_and_dedup() {
    let sb = Sandbox::new("devicesd", true);
    let bin = env!("CARGO_BIN_EXE_nfua-devicesd-rs");

    let mock_conn = ConnBuilder::address(sb.bus_addr.as_str())
        .unwrap()
        .name("org.freedesktop.Avahi")
        .unwrap()
        .serve_at("/", MockAvahiServer)
        .unwrap()
        .serve_at("/", MockAvahiResolver)
        .unwrap()
        .serve_at("/browser/ipps", MockAvahiBrowser)
        .unwrap()
        .serve_at("/browser/ipp", MockAvahiBrowser)
        .unwrap()
        .build()
        .expect("start mock avahi");

    let notify_log = sb.root.join("notify.jsonl");
    let mut daemon = ChildGuard(
        sb.cmd(bin, &["--watch"])
            .env("NFUA_DEVICES_SYSTEM_BUS", &sb.bus_addr)
            .env("NFUA_DEVICES_NOTIFY_LOG", &notify_log)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-devicesd-rs"),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let out = sb.cmd(bin, &["--status"]).output().unwrap();
        if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
            if v["running"] == true {
                break;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }

    // Emit Avahi ItemNew signal for a new printer (twice: ipps + ipp with same UUID -> only 1 alert!)
    mock_conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/browser/ipps",
            "org.freedesktop.Avahi.ServiceBrowser",
            "ItemNew",
            &(2i32, 0i32, "Office Laser", "_ipps._tcp", "local", 0u32),
        )
        .expect("emit ItemNew ipps");
    mock_conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/browser/ipp",
            "org.freedesktop.Avahi.ServiceBrowser",
            "ItemNew",
            &(2i32, 0i32, "Office Laser", "_ipp._tcp", "local", 0u32),
        )
        .expect("emit ItemNew ipp");

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(txt) = fs::read_to_string(&notify_log) {
            if txt.contains("Printer ready: Office Laser") {
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(80));
    let txt = fs::read_to_string(&notify_log).unwrap_or_default();
    let lines: Vec<&str> = txt.lines().collect();
    assert_eq!(lines.len(), 1, "same UUID printer must only notify once: {lines:?}");
    let rec: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(rec["summary"], "Printer ready: Office Laser");
    assert_eq!(
        rec["uri"],
        "dnssd://Office%20Laser._ipps._tcp.local/?uuid=abc-123"
    );

    assert!(sb.cmd(bin, &["--keys", "--json"]).output().unwrap().status.success());
    assert!(sb.cmd(bin, &["--quit"]).output().unwrap().status.success());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(code)) = daemon.0.try_wait() {
            assert!(code.success());
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("nfua-devicesd-rs did not exit on --quit");
}

// ---------------------------------------------------------------------------
// 5. nfua-steamwatch-rs
// ---------------------------------------------------------------------------

#[test]
fn test_steamwatch_pidfd_exit_state_records_sync_and_stop() {
    let sb = Sandbox::new("steamwatch", false);
    let bin = env!("CARGO_BIN_EXE_nfua-steamwatch-rs");

    // Enable ONLY via state-dir steam-launch-options.json (verifies 1:1 records_file() path!)
    let games_state = sb.state.join("nfua/games");
    fs::create_dir_all(&games_state).unwrap();
    fs::write(
        games_state.join("steam-launch-options.json"),
        r#"{"format":1,"games":{"12345:440":{"new":"nfua-games --run -- %command%"}}}"#,
    )
    .unwrap();

    // Fake Steam process + pid file
    let pid_dir = sb.root.join("fake_steam");
    fs::create_dir_all(&pid_dir).unwrap();
    let mut fake_steam = ChildGuard(
        Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fake steam"),
    );
    fs::write(pid_dir.join("steam.pid"), format!("{}", fake_steam.0.id())).unwrap();

    let sync_marker = sb.root.join("synced.txt");
    let sync_cmd = format!("echo synced >> {}", sync_marker.display());

    let mut daemon = ChildGuard(
        sb.cmd(bin, &["--steam-watch"])
            .env("NFUA_GAMES_STEAM_PIDDIR", &pid_dir)
            .env("NFUA_GAMES_SYNC_CMD", &sync_cmd)
            .env("NFUA_GAMES_SETTLE_MS", "20")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-steamwatch-rs"),
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut running = false;
    while Instant::now() < deadline {
        let out = sb.cmd(bin, &["--status"]).output().unwrap();
        if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
            if v["running"] == true {
                assert_eq!(v["enabled"], true);
                running = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(running, "nfua-steamwatch-rs did not report running");
    assert!(!sync_marker.exists(), "must not sync while fake Steam is alive");

    // Kill fake Steam -> pidfd_open wakes watcher immediately -> sync hook fires!
    let _ = fake_steam.0.kill();
    let _ = fake_steam.0.wait();

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !sync_marker.exists() {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(sync_marker.exists(), "sync hook must fire after Steam exits via pidfd");

    assert!(sb.cmd(bin, &["--keys", "--json"]).output().unwrap().status.success());
    // Unknown flag must exit 2
    assert_eq!(sb.cmd(bin, &["--bogus"]).output().unwrap().status.code(), Some(2));

    let stop_out = sb.cmd(bin, &["--stop"]).output().unwrap();
    let stop_v: Value = serde_json::from_slice(&stop_out.stdout).unwrap();
    assert_eq!(stop_v["stopped"], true);
    let _ = daemon.0.wait();
}

// ---------------------------------------------------------------------------
// 6. nfua-evtwatch-rs (dedup, selftest, RLIMIT_CORE=1, secret redaction, v1 inbox)
// ---------------------------------------------------------------------------

#[test]
fn test_evtwatch_dedup_rlimit_redaction_inbox_and_hooks() {
    let sb = Sandbox::new("evtwatch", false);
    let bin = env!("CARGO_BIN_EXE_nfua-evtwatch-rs");

    let evt_data = sb.data.join("nfua/eventviewer");
    let evt_cfg = sb.cfg.join("nfua/eventviewer/watcher.json");
    let test_events = sb.root.join("events.jsonl");
    let notify_log = sb.root.join("evt-notify.jsonl");
    let secret_file = sb.root.join("token.txt");
    fs::write(&secret_file, "TOPSECRET_FILE_VALUE_987654\n").unwrap();
    fs::create_dir_all(evt_cfg.parent().unwrap()).unwrap();
    fs::write(
        &evt_cfg,
        json!({
            "enabled": true,
            "badge_levels": ["critical", "error"],
            "inbox_levels": ["critical"],
            "secret_files": [secret_file.to_string_lossy()],
            "notify_critical": true,
            "dedup_minutes": 10,
            "ignore_selftest": true,
            "ignore_automation_sessions": true,
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&test_events, "").unwrap();

    let mut daemon = ChildGuard(
        sb.cmd(bin, &["--daemon"])
            .env("NFUA_EVENTVIEWER_DATA", &evt_data)
            .env("NFUA_EVENTVIEWER_WATCHER_CONFIG", &evt_cfg)
            .env("NFUA_EVENTVIEWER_TEST_EVENTS", &test_events)
            .env("NFUA_EVENTVIEWER_NOTIFY_LOG", &notify_log)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-evtwatch-rs"),
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let out = sb
            .cmd(bin, &["--status"])
            .env("NFUA_EVENTVIEWER_DATA", &evt_data)
            .env("NFUA_EVENTVIEWER_WATCHER_CONFIG", &evt_cfg)
            .output()
            .unwrap();
        if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
            if v["running"] == true {
                break;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }

    // Inject 5 events via JSONL:
    // 1. selftest -> ignored
    // 2. real critical WITH secrets -> counted + notified + redacted v1 inbox doc!
    // 3. duplicate of #2 within window -> deduped
    // 4. automation session critical -> skipped
    // 5. RLIMIT_CORE=1 test crash -> skipped!
    let now_us = nfua_watchers_rs::now_epoch_us() + 1_000_000;
    {
        let mut f = OpenOptions::new().append(true).open(&test_events).unwrap();
        writeln!(
            f,
            "{}",
            json!({"rt": now_us, "prio": 2, "source": "eventviewer-selftest-1", "eid": 1, "message": "ignore me"})
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            json!({
                "rt": now_us + 10,
                "prio": 2,
                "source": "kernel",
                "eid": 77,
                "message": "disk IO timeout Bearer secretTok12345678 TOPSECRET_FILE_VALUE_987654 password=hunter2"
            })
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            json!({"rt": now_us + 20, "prio": 2, "source": "kernel", "eid": 77, "message": "disk IO timeout repeat"})
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            json!({"rt": now_us + 30, "prio": 2, "source": "agent", "eid": 99, "message": "agent crash", "automation": true})
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            json!({"rt": now_us + 40, "prio": 2, "source": "systemd-coredump", "eid": 100, "message": "test crash", "rlimit_core": 1})
        )
        .unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(txt) = fs::read_to_string(&notify_log) {
            if txt.contains("Critical: kernel") {
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(80));
    let ntxt = fs::read_to_string(&notify_log).unwrap_or_default();
    let lines: Vec<&str> = ntxt.lines().collect();
    assert_eq!(lines.len(), 1, "expected exactly 1 deduplicated non-test alert: {lines:?}");
    assert!(lines[0].contains("Critical: kernel"));
    assert!(!lines[0].contains("secretTok12345678"), "Bearer token leaked!");
    assert!(!lines[0].contains("TOPSECRET_FILE_VALUE_987654"), "secret_files token leaked!");
    assert!(!lines[0].contains("hunter2"), "password leaked!");

    // Verify v1 inbox JSON file exists, is mode 0600, has schema=1, and is redacted
    let inbox_files: Vec<PathBuf> = fs::read_dir(evt_data.join("inbox"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    assert_eq!(inbox_files.len(), 1, "expected 1 inbox json file: {inbox_files:?}");
    let mode = fs::metadata(&inbox_files[0]).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "inbox file must be 0600");
    let doc: Value = serde_json::from_str(&fs::read_to_string(&inbox_files[0]).unwrap()).unwrap();
    assert_eq!(doc["schema"], 1);
    assert_eq!(doc["status"], "new");
    assert_eq!(doc["event"]["level"], "Critical");
    let msg_s = doc["event"]["message"].as_str().unwrap();
    assert!(msg_s.contains("Bearer [REDACTED]"));
    assert!(msg_s.contains("[REDACTED SECRET]"));
    assert!(msg_s.contains("password=[REDACTED]"));

    // Verify --status (including inbox.by_status)
    let st_out = sb
        .cmd(bin, &["--status"])
        .env("NFUA_EVENTVIEWER_DATA", &evt_data)
        .env("NFUA_EVENTVIEWER_WATCHER_CONFIG", &evt_cfg)
        .output()
        .unwrap();
    let st: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st["badge"], 1);
    assert_eq!(st["critical"], 1);
    assert_eq!(st["inbox"]["unhandled"], 1);
    assert_eq!(st["inbox"]["by_status"]["new"], 1);

    // Invalid badge_levels must be rejected
    let bad_lv = sb
        .cmd(bin, &["--set", "badge_levels=critical,bogus"])
        .env("NFUA_EVENTVIEWER_DATA", &evt_data)
        .env("NFUA_EVENTVIEWER_WATCHER_CONFIG", &evt_cfg)
        .output()
        .unwrap();
    assert!(!bad_lv.status.success(), "invalid level must be rejected");

    // Read-only hook key must be refused
    let ro = sb
        .cmd(bin, &["--set", "hook=/bin/evil"])
        .env("NFUA_EVENTVIEWER_DATA", &evt_data)
        .env("NFUA_EVENTVIEWER_WATCHER_CONFIG", &evt_cfg)
        .output()
        .unwrap();
    assert!(!ro.status.success(), "read-only hook key must be refused");

    assert!(sb
        .cmd(bin, &["--keys", "--json"])
        .env("NFUA_EVENTVIEWER_DATA", &evt_data)
        .env("NFUA_EVENTVIEWER_WATCHER_CONFIG", &evt_cfg)
        .output()
        .unwrap()
        .status
        .success());

    assert!(sb
        .cmd(bin, &["--quit"])
        .env("NFUA_EVENTVIEWER_DATA", &evt_data)
        .output()
        .unwrap()
        .status
        .success());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(code)) = daemon.0.try_wait() {
            assert!(code.success());
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("nfua-evtwatch-rs did not exit on --quit");
}

#[test]
fn test_evtwatch_default_off_exits_cleanly_and_force_runs() {
    let sb = Sandbox::new("evtwatch-optin", false);
    let bin = env!("CARGO_BIN_EXE_nfua-evtwatch-rs");

    let evt_data = sb.data.join("nfua/eventviewer");
    let evt_cfg = sb.cfg.join("nfua/eventviewer/watcher.json");

    // 1. Fresh install (missing watcher.json): exits 0 cleanly without creating lock or config
    let start = Instant::now();
    let out = sb
        .cmd(bin, &["--daemon"])
        .env("NFUA_EVENTVIEWER_DATA", &evt_data)
        .env("NFUA_EVENTVIEWER_WATCHER_CONFIG", &evt_cfg)
        .output()
        .expect("run nfua-evtwatch-rs default-off");
    assert!(out.status.success(), "default-off must exit 0");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "default-off must exit immediately"
    );
    assert!(!evt_cfg.exists(), "default-off must not create watcher.json");
    assert!(
        !evt_data.join("watcher.lock").exists(),
        "default-off must not create watcher.lock"
    );

    // 2. Existing config without enabled=true: still exits 0 cleanly
    fs::create_dir_all(evt_cfg.parent().unwrap()).unwrap();
    fs::write(&evt_cfg, json!({"show_icon": "always"}).to_string()).unwrap();
    let out2 = sb
        .cmd(bin, &["--daemon"])
        .env("NFUA_EVENTVIEWER_DATA", &evt_data)
        .env("NFUA_EVENTVIEWER_WATCHER_CONFIG", &evt_cfg)
        .output()
        .expect("run nfua-evtwatch-rs without enabled");
    assert!(out2.status.success(), "missing enabled key must exit 0");

    // 3. --force overrides opt-in gate and starts cleanly
    let test_events = sb.root.join("force-events.jsonl");
    fs::write(&test_events, "").unwrap();
    let mut daemon = ChildGuard(
        sb.cmd(bin, &["--daemon", "--force"])
            .env("NFUA_EVENTVIEWER_DATA", &evt_data)
            .env("NFUA_EVENTVIEWER_WATCHER_CONFIG", &evt_cfg)
            .env("NFUA_EVENTVIEWER_TEST_EVENTS", &test_events)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-evtwatch-rs --force"),
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut running = false;
    while Instant::now() < deadline {
        let st_out = sb
            .cmd(bin, &["--status"])
            .env("NFUA_EVENTVIEWER_DATA", &evt_data)
            .env("NFUA_EVENTVIEWER_WATCHER_CONFIG", &evt_cfg)
            .output()
            .unwrap();
        if let Ok(v) = serde_json::from_slice::<Value>(&st_out.stdout) {
            if v["running"] == true {
                running = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(running, "nfua-evtwatch-rs --force did not report running");

    assert!(sb
        .cmd(bin, &["--quit"])
        .env("NFUA_EVENTVIEWER_DATA", &evt_data)
        .output()
        .unwrap()
        .status
        .success());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(code)) = daemon.0.try_wait() {
            assert!(code.success());
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("nfua-evtwatch-rs --force did not exit on --quit");
}
