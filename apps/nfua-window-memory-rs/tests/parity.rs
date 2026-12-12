//! End-to-end CLI and live X11 integration tests for `nfua-window-memory-rs`.
//!
//! Safety & isolation:
//! - Every test fences `HOME`, `XDG_STATE_HOME`, `XDG_RUNTIME_DIR`, `XDG_CONFIG_HOME` to a private
//!   temp directory cleaned up on exit.
//! - Live X11 tests use ONLY private hidden `Xvfb` displays in `:475..=:479`, with `RLIMIT_CORE=1`,
//!   `QT_NO_XDG_DESKTOP_PORTAL=1`, and RAII `Drop` cleanup verifying exact PID termination.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::os::unix::fs::{self as unix_fs, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, CreateWindowAux, PropMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

const BIN: &str = env!("CARGO_BIN_EXE_nfua-window-memory-rs");
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
static XVFB_LOCK: Mutex<()> = Mutex::new(());

struct TempSandbox {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    run: PathBuf,
    spots: PathBuf,
    old_spots: PathBuf,
    log: PathBuf,
}

impl TempSandbox {
    fn new(tag: &str) -> Self {
        let root = env::temp_dir().join(format!(
            "nfua-rust-lab-wm-it-{}-{}-{}",
            tag,
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let state = root.join("state");
        let run = root.join("run");
        let spots = state.join("nfua").join("window-memory").join("spots");
        let old_spots = state.join("window-memory");
        let log = state
            .join("nfua")
            .join("window-memory")
            .join("nfua-window-memory.log");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&run).unwrap();
        fs::set_permissions(&run, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            root,
            home,
            state,
            run,
            spots,
            old_spots,
            log,
        }
    }

    fn base_env(&self) -> HashMap<String, String> {
        let mut e = HashMap::new();
        if let Ok(path) = env::var("PATH") {
            e.insert("PATH".into(), path);
        }
        e.insert("HOME".into(), self.home.to_string_lossy().into_owned());
        e.insert(
            "XDG_CONFIG_HOME".into(),
            self.home.join(".config").to_string_lossy().into_owned(),
        );
        e.insert(
            "XDG_STATE_HOME".into(),
            self.state.to_string_lossy().into_owned(),
        );
        e.insert(
            "XDG_RUNTIME_DIR".into(),
            self.run.to_string_lossy().into_owned(),
        );
        e.insert("QT_NO_XDG_DESKTOP_PORTAL".into(), "1".into());
        e.insert("NO_AT_BRIDGE".into(), "1".into());
        e
    }

    fn run_bin(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut env_map = self.base_env();
        for (k, v) in extra_env {
            env_map.insert((*k).to_string(), (*v).to_string());
        }
        let mut cmd = Command::new(BIN);
        cmd.args(args).env_clear().envs(&env_map);
        // SAFETY: `setrlimit` is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                let lim = libc::rlimit {
                    rlim_cur: 1,
                    rlim_max: 1,
                };
                libc::setrlimit(libc::RLIMIT_CORE, &lim);
                Ok(())
            });
        }
        cmd.output().expect("spawn nfua-window-memory-rs")
    }

    fn write_spot(&self, name: &str, line: &str) {
        fs::create_dir_all(&self.spots).unwrap();
        fs::write(self.spots.join(name), format!("{line}\n")).unwrap();
    }

    fn read_spot_4(&self, name: &str) -> Option<String> {
        let text = fs::read_to_string(self.spots.join(name)).ok()?;
        let parts: Vec<&str> = text.split_whitespace().take(4).collect();
        if parts.len() == 4 {
            Some(parts.join(" "))
        } else {
            None
        }
    }
}

impl Drop for TempSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Private Xvfb server strictly on displays `:475..=:479` with RAII PID teardown.
struct PrivateXvfb {
    display: u32,
    child: Child,
}

impl PrivateXvfb {
    fn start(size: &str) -> Option<Self> {
        for n in 475..=479u32 {
            let lock = format!("/tmp/.X{n}-lock");
            let sock = format!("/tmp/.X11-unix/X{n}");
            if Path::new(&lock).exists() || Path::new(&sock).exists() {
                continue;
            }
            let mut cmd = Command::new("Xvfb");
            cmd.args([
                &format!(":{n}"),
                "-screen",
                "0",
                &format!("{size}x24"),
                "-nolisten",
                "tcp",
                "-noreset",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
            // SAFETY: `setrlimit` is async-signal-safe.
            unsafe {
                cmd.pre_exec(|| {
                    let lim = libc::rlimit {
                        rlim_cur: 1,
                        rlim_max: 1,
                    };
                    libc::setrlimit(libc::RLIMIT_CORE, &lim);
                    Ok(())
                });
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(_) => return None,
            };
            let disp_str = format!(":{n}");
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if RustConnection::connect(Some(&disp_str)).is_ok() {
                    return Some(Self { display: n, child });
                }
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        None
    }

    fn display_str(&self) -> String {
        format!(":{}", self.display)
    }
}

impl Drop for PrivateXvfb {
    fn drop(&mut self) {
        let pid = self.child.id() as libc::pid_t;
        // SAFETY: terminating our own spawned Xvfb child by exact PID.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_bar(dir: &Path, edge: &str, rect: [i32; 4], wa: [i32; 4], monitor: [i32; 4], scale: f64) -> PathBuf {
    let p = dir.join(format!("bar-{edge}.json"));
    let doc = json!({
        "version": 1,
        "edge": edge,
        "rect": rect,
        "shown_rect": rect,
        "workarea": wa,
        "scale": scale,
        "monitor": monitor,
    });
    fs::write(&p, serde_json::to_string(&doc).unwrap()).unwrap();
    p
}

#[test]
fn test_edges_monitors_scales_and_validation() {
    let sb = TempSandbox::new("edges");
    sb.write_spot("topleft", "0 0 1600 1000 2 60");
    sb.write_spot("bottomright", "2200 1090 1636 1000 2 60");
    sb.write_spot("full", "0 0 3836 2098 2 60");
    sb.write_spot("middle", "1000 600 1600 900 2 60");
    sb.write_spot("away", "5000 3000 2400 1400 2 60");

    // No taskbar file: unchanged
    let out = sb.run_bin(&["mpv-geometry", "topleft"], &[]);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1600x1000+0+0");

    // All four taskbar edges clamp properly
    let bar = 92;
    let edges: &[(&str, [i32; 4], [i32; 4])] = &[
        ("bottom", [0, 2160 - bar, 3840, bar], [0, 0, 3840, 2160 - bar]),
        ("top", [0, 0, 3840, bar], [0, bar, 3840, 2160 - bar]),
        ("left", [0, 0, 124, 2160], [124, 0, 3840 - 124, 2160]),
        ("right", [3840 - 124, 0, 124, 2160], [0, 0, 3840 - 124, 2160]),
    ];
    for &(edge, rect, wa) in edges {
        let bf = write_bar(&sb.root, edge, rect, wa, [0, 0, 3840, 2160], 2.0);
        let bf_s = bf.to_string_lossy();
        let m = sb.run_bin(
            &["mpv-geometry", "middle"],
            &[("NFUA_TASKBAR_GEOMETRY_FILE", &bf_s)],
        );
        assert_eq!(String::from_utf8_lossy(&m.stdout).trim(), "1600x900+1000+600");

        let br = sb.run_bin(
            &["mpv-geometry", "bottomright"],
            &[("NFUA_TASKBAR_GEOMETRY_FILE", &bf_s)],
        );
        let txt = String::from_utf8_lossy(&br.stdout).trim().to_string();
        let parts: Vec<&str> = txt.split('+').collect();
        let wh: Vec<i32> = parts[0].split('x').map(|s| s.parse().unwrap()).collect();
        let x: i32 = parts[1].parse().unwrap();
        let y: i32 = parts[2].parse().unwrap();
        assert!(x >= wa[0] && y >= wa[1] && x + wh[0] + 4 <= wa[0] + wa[2] && y + wh[1] + 62 <= wa[1] + wa[3]);
    }

    // browser-args == chrome-args + scale sources
    let bf_left = write_bar(
        &sb.root,
        "left",
        [0, 0, 124, 2160],
        [124, 0, 3840 - 124, 2160],
        [0, 0, 3840, 2160],
        2.0,
    );
    let bf_left_s = bf_left.to_string_lossy();
    let b1 = sb.run_bin(
        &["browser-args", "topleft"],
        &[("NFUA_TASKBAR_GEOMETRY_FILE", &bf_left_s), ("QT_SCREEN_SCALE_FACTORS", "2")],
    );
    let b2 = sb.run_bin(
        &["chrome-args", "topleft"],
        &[("NFUA_TASKBAR_GEOMETRY_FILE", &bf_left_s), ("QT_SCREEN_SCALE_FACTORS", "2")],
    );
    assert_eq!(b1.stdout, b2.stdout);
    assert_eq!(
        String::from_utf8_lossy(&b1.stdout),
        "--window-position=62,0\n--window-size=800,500\n"
    );

    // 150% scale fractional rounding
    let f150 = sb.run_bin(&["browser-args", "middle"], &[("NFUA_WINDOW_MEMORY_SCALE", "1.5")]);
    assert_eq!(
        String::from_utf8_lossy(&f150.stdout),
        "--window-position=667,400\n--window-size=1066,600\n"
    );

    // Legacy WINDOW_MEMORY_SCALE fallback and NFUA_WINDOW_MEMORY_SCALE precedence
    let old_s = sb.run_bin(&["browser-args", "middle"], &[("WINDOW_MEMORY_SCALE", "2")]);
    assert_eq!(
        String::from_utf8_lossy(&old_s.stdout),
        "--window-position=500,300\n--window-size=800,450\n"
    );
    let new_wins = sb.run_bin(
        &["browser-args", "middle"],
        &[("NFUA_WINDOW_MEMORY_SCALE", "1"), ("WINDOW_MEMORY_SCALE", "2")],
    );
    assert_eq!(
        String::from_utf8_lossy(&new_wins.stdout),
        "--window-position=1000,600\n--window-size=1600,900\n"
    );

    // Stand-in xfconf-query fractional scale (factor 1 x 144 dpi / 96 = 1.5)
    let fakebin = sb.root.join("fakebin");
    fs::create_dir_all(&fakebin).unwrap();
    let xfq = fakebin.join("xfconf-query");
    fs::write(
        &xfq,
        "#!/bin/sh\ncase \"$*\" in\n  *WindowScalingFactor*) echo 1;;\n  */Xft/DPI*) echo 144;;\n  *) exit 1;;\nesac\n",
    )
    .unwrap();
    fs::set_permissions(&xfq, fs::Permissions::from_mode(0o755)).unwrap();
    let path_x = format!("{}:{}", fakebin.display(), env::var("PATH").unwrap_or_default());
    let xf_out = sb.run_bin(&["browser-args", "middle"], &[("PATH", &path_x)]);
    assert_eq!(
        String::from_utf8_lossy(&xf_out.stdout),
        "--window-position=667,400\n--window-size=1066,600\n"
    );

    // Screen size override clamping
    let sc = sb.run_bin(
        &["mpv-geometry", "away"],
        &[("NFUA_WINDOW_MEMORY_SCREEN", "1920x1080")],
    );
    assert_eq!(String::from_utf8_lossy(&sc.stdout).trim(), "1920x1080+1720+880");

    // Stand-in xrandr dual-monitor test
    sb.write_spot("second-low", "2400 600 1000 600 2 60");
    let fake_xr = sb.root.join("fake-xrandr");
    fs::write(
        &fake_xr,
        "#!/bin/sh\n[ \"$1\" = --listmonitors ] || exit 1\necho 'Monitors: 2'\necho ' 0: +*OUT-1 1920/527x1080/296+0+0  OUT-1'\necho ' 1: +OUT-2 1920/527x1080/296+1920+0  OUT-2'\n",
    )
    .unwrap();
    fs::set_permissions(&fake_xr, fs::Permissions::from_mode(0o755)).unwrap();
    let bf_dual = write_bar(
        &sb.root,
        "dual-bottom",
        [0, 1040, 1920, 40],
        [0, 0, 1920, 1040],
        [0, 0, 1920, 1080],
        1.0,
    );
    let xr_out = sb.run_bin(
        &["mpv-geometry", "second-low"],
        &[
            ("DISPLAY", ":47999"),
            ("NFUA_WINDOW_MEMORY_XRANDR", &fake_xr.to_string_lossy()),
            ("NFUA_WINDOW_MEMORY_SCREEN", "3840x1080"),
            ("NFUA_TASKBAR_GEOMETRY_FILE", &bf_dual.to_string_lossy()),
        ],
    );
    assert_eq!(String::from_utf8_lossy(&xr_out.stdout).trim(), "1000x600+2400+418");

    // NAME validation & no-display error logging
    for bad in ["../outside", "/tmp/evil", "..", ".", "a/b", ""] {
        let r = sb.run_bin(&["mpv-geometry", bad], &[]);
        assert_eq!(r.status.code(), Some(2));
        assert!(r.stdout.is_empty());
        let err = String::from_utf8_lossy(&r.stderr);
        assert!(err.starts_with("nfua-window-memory: ") && err.contains("plain file name"));
    }

    let nox = sb.run_bin(&["track", "t", "--class", "x", "--timeout", "1"], &[]);
    assert_eq!(nox.status.code(), Some(1));
    let nox_err = String::from_utf8_lossy(&nox.stderr);
    assert!(nox_err.contains("cannot open the X display"));
    assert!(nox_err.contains("neither put back nor remembered"));
    let log_txt = fs::read_to_string(&sb.log).unwrap();
    assert_eq!(log_txt.matches("cannot open the X display").count(), 1);

    // --status JSON contract
    let st = sb.run_bin(&["--status"], &[]);
    assert_eq!(st.status.code(), Some(0));
    let v: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(v["app"], "nfua-window-memory");
    assert!(v["spots_count"].as_u64().unwrap() >= 5);
}

#[test]
fn test_concurrent_8_process_migration() {
    let sb = TempSandbox::new("race");
    fs::create_dir_all(&sb.old_spots).unwrap();
    for i in 0..20 {
        fs::write(sb.old_spots.join(format!("r{i}")), format!("{i} 2 300 400\n")).unwrap();
    }
    let env_map = sb.base_env();
    let mut children: Vec<Child> = (0..8)
        .map(|_| {
            Command::new(BIN)
                .arg("--migrate")
                .env_clear()
                .envs(&env_map)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut outs = Vec::new();
    for c in children.drain(..) {
        let o = c.wait_with_output().unwrap();
        assert_eq!(o.status.code(), Some(0));
        outs.push(String::from_utf8_lossy(&o.stdout).trim().to_string());
    }
    assert_eq!(outs.iter().filter(|s| s.as_str() == "moved").count(), 1, "{outs:?}");
    assert!(!outs.iter().any(|s| s == "failed"), "{outs:?}");
    assert_eq!(fs::read_dir(&sb.spots).unwrap().count(), 20);
    assert!(fs::symlink_metadata(&sb.old_spots).unwrap().file_type().is_symlink());
    assert_eq!(
        fs::read_link(&sb.old_spots).unwrap(),
        PathBuf::from("nfua/window-memory/spots")
    );
    // Keep unused import check satisfied on unix_fs if needed
    let _ = unix_fs::symlink::<&Path, &Path>;
}

fn create_test_window(
    conn: &RustConnection,
    screen_num: usize,
    rect: (i16, i16, u16, u16),
    instance: &str,
    pid: u32,
) -> Window {
    let (x, y, w, h) = rect;
    let screen = &conn.setup().roots[screen_num];
    let win = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        win,
        screen.root,
        x,
        y,
        w,
        h,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new(),
    )
    .unwrap();
    let mut cls = Vec::new();
    cls.extend_from_slice(instance.as_bytes());
    cls.push(0);
    cls.extend_from_slice(b"Wmtest\0");
    conn.change_property8(PropMode::REPLACE, win, AtomEnum::WM_CLASS, AtomEnum::STRING, &cls)
        .unwrap();
    let pid_atom = conn.intern_atom(false, b"_NET_WM_PID").unwrap().reply().unwrap().atom;
    conn.change_property32(PropMode::REPLACE, win, pid_atom, AtomEnum::CARDINAL, &[pid])
        .unwrap();
    conn.map_window(win).unwrap();
    conn.flush().unwrap();
    win
}

#[test]
fn test_live_x11_map_restore_move_resize_save_reopen_on_xvfb_475() {
    let _guard = XVFB_LOCK.lock().unwrap();
    let Some(xvfb) = PrivateXvfb::start("1920x1080") else {
        panic!("Xvfb not available on :475..:479");
    };
    let disp = xvfb.display_str();
    let sb = TempSandbox::new("x11-e2e");
    let mut env_map = sb.base_env();
    env_map.insert("DISPLAY".into(), disp.clone());

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).unwrap();
    let my_pid = std::process::id();

    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // 1. Track window by --pid: verify initial save, move save, resize save, skip when maximized, destroy exit.
    let win = create_test_window(&conn, screen_num, (200, 150, 800, 600), "e2eapp", my_pid);
    let mut tracker = ChildGuard(
        Command::new(BIN)
            .args(["track", "e2e", "--pid", &my_pid.to_string()])
            .env_clear()
            .envs(&env_map)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    // Wait for initial spot save
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if sb.read_spot_4("e2e").as_deref() == Some("200 150 800 600") {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(sb.read_spot_4("e2e").as_deref(), Some("200 150 800 600"));

    // Move + resize window
    conn.configure_window(
        win,
        &ConfigureWindowAux::new()
            .x(420)
            .y(260)
            .width(960)
            .height(640),
    )
    .unwrap();
    conn.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if sb.read_spot_4("e2e").as_deref() == Some("420 260 960 640") {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(sb.read_spot_4("e2e").as_deref(), Some("420 260 960 640"));

    // Mark maximized in _NET_WM_STATE + move: MUST NOT overwrite saved spot
    let st_atom = conn.intern_atom(false, b"_NET_WM_STATE").unwrap().reply().unwrap().atom;
    let max_v = conn
        .intern_atom(false, b"_NET_WM_STATE_MAXIMIZED_VERT")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let max_h = conn
        .intern_atom(false, b"_NET_WM_STATE_MAXIMIZED_HORZ")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.change_property32(PropMode::REPLACE, win, st_atom, AtomEnum::ATOM, &[max_v, max_h])
        .unwrap();
    conn.configure_window(
        win,
        &ConfigureWindowAux::new().x(0).y(0).width(1920).height(1080),
    )
    .unwrap();
    conn.flush().unwrap();
    thread::sleep(Duration::from_millis(650));
    assert_eq!(sb.read_spot_4("e2e").as_deref(), Some("420 260 960 640"));

    // Destroy window -> tracker exits promptly
    let t0 = Instant::now();
    conn.destroy_window(win).unwrap();
    conn.flush().unwrap();
    let exit_deadline = Instant::now() + Duration::from_secs(3);
    let mut exited = false;
    while Instant::now() < exit_deadline {
        if let Ok(Some(status)) = tracker.0.try_wait() {
            assert_eq!(status.code(), Some(0));
            exited = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(exited, "tracker did not exit on DestroyNotify");
    assert!(t0.elapsed() < Duration::from_secs(2));

    // 2. Reopen new window with --class --restore --fork -> restored to exact saved coordinates (420, 260, 960, 640)!
    let fork_status = Command::new(BIN)
        .args([
            "track",
            "e2e",
            "--class",
            "^E2ERESTORE$",
            "--restore",
            "--fork",
            "--timeout",
            "10",
        ])
        .env_clear()
        .envs(&env_map)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(fork_status.code(), Some(0));

    // Create new window at a completely different initial position (50, 60, 500, 300)
    let win2 = create_test_window(&conn, screen_num, (50, 60, 500, 300), "e2erestore", my_pid);
    let restore_deadline = Instant::now() + Duration::from_secs(3);
    let mut restored = (0i16, 0i16, 0u16, 0u16);
    while Instant::now() < restore_deadline {
        let g = conn.get_geometry(win2).unwrap().reply().unwrap();
        restored = (g.x, g.y, g.width, g.height);
        if restored == (420, 260, 960, 640) {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(restored, (420, 260, 960, 640), "reopened window was not restored to exact saved coordinates");

    // 3. One-shot --save --win and --restore --win
    conn.configure_window(
        win2,
        &ConfigureWindowAux::new().x(111).y(222).width(700).height(450),
    )
    .unwrap();
    conn.flush().unwrap();
    let save_out = sb.run_bin(
        &["--save", "oneshot", "--win", &win2.to_string()],
        &[("DISPLAY", &disp)],
    );
    assert_eq!(save_out.status.code(), Some(0));
    assert_eq!(sb.read_spot_4("oneshot").as_deref(), Some("111 222 700 450"));

    conn.configure_window(
        win2,
        &ConfigureWindowAux::new().x(10).y(10).width(400).height(300),
    )
    .unwrap();
    conn.flush().unwrap();
    let rest_out = sb.run_bin(
        &["--restore", "oneshot", "--win", &win2.to_string()],
        &[("DISPLAY", &disp)],
    );
    assert_eq!(rest_out.status.code(), Some(0));
    let g2 = conn.get_geometry(win2).unwrap().reply().unwrap();
    assert_eq!((g2.x, g2.y, g2.width, g2.height), (111, 222, 700, 450));

    // Cleanly destroy win2 so the forked tracker exits immediately.
    conn.destroy_window(win2).unwrap();
    conn.flush().unwrap();
    thread::sleep(Duration::from_millis(150));

    // 4. --pid process exits without creating a window -> tracker exits via pidfd immediately (<< 30s timeout)
    let mut sleeper = Command::new("sleep").arg("0.2").spawn().unwrap();
    let t_pid0 = Instant::now();
    let pid_exit = sb.run_bin(
        &["track", "gone", "--pid", &sleeper.id().to_string(), "--timeout", "30"],
        &[("DISPLAY", &disp)],
    );
    let _ = sleeper.wait();
    assert_eq!(pid_exit.status.code(), Some(0));
    assert!(t_pid0.elapsed() < Duration::from_secs(2));
}
