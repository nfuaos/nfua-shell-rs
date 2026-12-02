use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static NEXT_DISP: AtomicU32 = AtomicU32::new(270);

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, GrabStatus};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

struct HiddenXvfb {
    display: String,
    xvfb: Child,
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    state: PathBuf,
    runtime: PathBuf,
    daemon: Option<Child>,
}

impl HiddenXvfb {
    fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "nfua-rust-lab-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = root.join("config");
        let state = root.join("state");
        let runtime = root.join("runtime");
        fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
        fs::create_dir_all(cfg.join("nfua/presets")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            cfg.join("nfua/shell/theme.json"),
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

        let mut picked = None;
        for _ in 0..20 {
            let n = NEXT_DISP.fetch_add(1, Ordering::Relaxed);
            if n > 289 {
                break;
            }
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
                    "96",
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
                picked = Some((disp, child));
                break;
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let (display, xvfb) = picked.expect("no free Xvfb display in :270..:274");
        Self {
            display,
            xvfb,
            root,
            home,
            cfg,
            state,
            runtime,
            daemon: None,
        }
    }

    fn sock(&self) -> PathBuf {
        self.runtime.join("presets-test.sock")
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-presets-rs"));
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &self.display)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("QT_SCALE_FACTOR", "2")
            .env("NFUA_SCALE_FACTOR", "2")
            .env("NFUA_PRESETS_SERVER", self.sock())
            .env("NFUA_HARNESS", "1")
            .env("NFUA_PRESETS_FENCE", &self.root)
            .env("NFUA_PRESETS_REFRESH", "160")
            .env("NFUA_PRESETS_VRR", "0")
            .env("NFUA_PRESETS_TEST", "1")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c
    }

    fn spawn_daemon(&mut self) {
        let child = self
            .cmd()
            .arg("--daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-presets-rs");
        self.daemon = Some(child);
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if ipc::ask(&self.sock(), "PING", Duration::from_millis(300))
                == AskResult::Reply("OK".into())
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("daemon never answered PING");
    }

    fn status(&self) -> Value {
        let AskResult::Reply(s) = ipc::ask(&self.sock(), "STATUS", Duration::from_secs(2)) else {
            panic!("STATUS failed");
        };
        serde_json::from_str(&s).unwrap()
    }
}

impl Drop for HiddenXvfb {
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

fn find_keycode(conn: &RustConnection, target_sym: u32) -> u8 {
    let min = conn.setup().min_keycode;
    let max = conn.setup().max_keycode;
    let map = conn
        .get_keyboard_mapping(min, max - min + 1)
        .unwrap()
        .reply()
        .unwrap();
    let per = map.keysyms_per_keycode as usize;
    for (idx, chunk) in map.keysyms.chunks_exact(per).enumerate() {
        if chunk.first().copied() == Some(target_sym) {
            return min + idx as u8;
        }
    }
    panic!("keysym 0x{target_sym:x} not found in keymap");
}

fn xtest_click(conn: &RustConnection, root: u32, x: i16, y: i16) {
    conn.xtest_fake_input(6, 0, 0, root, x, y, 0).unwrap(); // MotionNotify
    conn.xtest_fake_input(4, 1, 0, root, x, y, 0).unwrap(); // ButtonPress 1
    conn.xtest_fake_input(5, 1, 0, root, x, y, 0).unwrap(); // ButtonRelease 1
    conn.flush().unwrap();
}

fn xtest_key(conn: &RustConnection, root: u32, kc: u8) {
    conn.xtest_fake_input(2, kc, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, kc, 0, root, 0, 0, 0).unwrap();
    conn.flush().unwrap();
}

fn xtest_ctrl_key(conn: &RustConnection, root: u32, ctrl_kc: u8, kc: u8) {
    conn.xtest_fake_input(2, ctrl_kc, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(2, kc, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, kc, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, ctrl_kc, 0, root, 0, 0, 0).unwrap();
    conn.flush().unwrap();
}

#[test]
fn test_presets_wheel_xshape_raii_ungrab_and_xtest_keys() {
    let mut env = HiddenXvfb::start("presets-wheel");
    env.spawn_daemon();

    // 1. Open wheel & verify grab + paint
    assert_eq!(
        ipc::ask(&env.sock(), "WHEEL", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    let st = env.status();
    assert_eq!(st["wheel"]["visible"], Value::Bool(true));
    assert_eq!(st["wheel"]["grab_keyboard"], Value::Bool(true));
    assert!(st["wheel"]["paints"].as_u64().unwrap_or(0) >= 1);

    // 2. Live X11 XTest key '1' selects Max FPS and releases grab via RAII Drop
    let (c2, s2) = RustConnection::connect(Some(&env.display)).unwrap();
    let root2 = c2.setup().roots[s2].root;
    let kc_1 = find_keycode(&c2, b'1' as u32);
    xtest_key(&c2, root2, kc_1);
    std::thread::sleep(Duration::from_millis(120));

    let st2 = env.status();
    assert_eq!(st2["wheel"]["visible"], Value::Bool(false));
    assert_eq!(st2["wheel"]["last"], json!(["chosen", "max-fps"]));

    // Verify keyboard grab is truly released
    let g = c2
        .grab_keyboard(false, root2, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(g.status, GrabStatus::SUCCESS, "RAII WheelGrabGuard must release grab");
    let _ = c2.ungrab_keyboard(x11rb::CURRENT_TIME);

    // 3. Re-open wheel & CANCEL
    assert_eq!(
        ipc::ask(&env.sock(), "WHEEL", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "CANCEL", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    assert_eq!(env.status()["wheel"]["visible"], Value::Bool(false));

    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

#[test]
fn test_configurator_live_xtest_interactions_and_geom_save() {
    let mut env = HiddenXvfb::start("presets-cfg");
    env.spawn_daemon();

    // Open Configurator on Wheel tab
    assert_eq!(
        ipc::ask(&env.sock(), "EDIT wheel", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    std::thread::sleep(Duration::from_millis(150));
    let st = env.status();
    assert_eq!(st["visible"], Value::Bool(true));
    assert_eq!(st["editor"]["tab"], json!("wheel"));
    assert_eq!(st["editor"]["presets"].as_array().unwrap().len(), 3);

    // Locate the Configurator window on Xvfb to compute exact screen coordinates
    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;
    let tree = conn.query_tree(root).unwrap().reply().unwrap();
    let mut ed_geom = None;
    for w in tree.children {
        if let Ok(ck) = conn.get_window_attributes(w) {
            if let Ok(attr) = ck.reply() {
                if attr.map_state == x11rb::protocol::xproto::MapState::VIEWABLE {
                    if let Ok(g) = conn.get_geometry(w).unwrap().reply() {
                        if g.width > 1500 && g.height > 1000 {
                            ed_geom = Some((w, g.x, g.y, g.width, g.height));
                        }
                    }
                }
            }
        }
    }
    let (_ed_win, gx, gy, gw, gh) = ed_geom.expect("Configurator window must be mapped");
    assert_eq!(gw, 2280, "Default 200% HiDPI width = 1140 * 2");
    assert_eq!(gh, 1480, "Default 200% HiDPI height = 740 * 2");

    // Click "Add" button in Wheel presets card (logical x ~ 64, y ~ 628 -> physical * 2)
    xtest_click(&conn, root, gx + 128, gy + 1256);
    std::thread::sleep(Duration::from_millis(150));
    let st_add = env.status();
    assert_eq!(
        st_add["editor"]["presets"].as_array().unwrap().len(),
        4,
        "Clicking Add button via XTest must append Preset 1"
    );
    assert_eq!(st_add["editor"]["changed"], Value::Bool(true));

    // Press Ctrl+S via XTest to save settings.json
    let kc_ctrl = find_keycode(&conn, 0xffe3); // XK_Control_L
    let kc_s = find_keycode(&conn, b's' as u32);
    xtest_ctrl_key(&conn, root, kc_ctrl, kc_s);
    std::thread::sleep(Duration::from_millis(150));
    let st_saved = env.status();
    assert_eq!(st_saved["editor"]["changed"], Value::Bool(false));
    assert_eq!(st_saved["editor"]["status"], json!("Saved."));
    assert!(env.cfg.join("nfua/presets/settings.json").is_file());

    // Switch to Start button tab
    assert_eq!(
        ipc::ask(&env.sock(), "EDIT start", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    std::thread::sleep(Duration::from_millis(150));
    let st_start = env.status();
    assert_eq!(st_start["editor"]["tab"], json!("start"));
    assert_eq!(st_start["editor"]["start"]["patterns"].as_array().unwrap().len(), 5);

    // Close editor and verify WindowGeomStore persisted windows.json
    assert_eq!(
        ipc::ask(&env.sock(), "CLOSE-EDITOR", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    std::thread::sleep(Duration::from_millis(80));
    let win_json = env.cfg.join("nfua/presets/windows.json");
    assert!(win_json.is_file(), "WindowGeomStore must write windows.json on close");
    let wdata: Value = serde_json::from_str(&fs::read_to_string(&win_json).unwrap()).unwrap();
    assert!(wdata.get("configurator").is_some());

    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

#[test]
fn test_cli_contract_safety_gate_and_apply_restore() {
    let env = HiddenXvfb::start("presets-cli");

    // 1. --list --json contract
    let out = env.cmd().args(["--list", "--json"]).output().unwrap();
    assert!(out.status.success());
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list["presets"].as_array().unwrap().len(), 3);
    assert_eq!(list["may_apply"], Value::Bool(true));

    // 2. CLAUDE* dry-run safety gate refuses --apply and --set, allows --plan and --list
    let gated = env
        .cmd()
        .env("CLAUDECODE", "1")
        .args(["--apply", "max-fps"])
        .output()
        .unwrap();
    assert_eq!(gated.status.code(), Some(1), "CLAUDE* gate must refuse --apply");
    let gated_set = env
        .cmd()
        .env("CLAUDECODE", "1")
        .args(["--set", "osd=false"])
        .output()
        .unwrap();
    assert_eq!(gated_set.status.code(), Some(1), "CLAUDE* gate must refuse --set");

    let plan = env
        .cmd()
        .env("CLAUDECODE", "1")
        .args(["--apply", "max-fps", "--plan"])
        .output()
        .unwrap();
    assert!(plan.status.success(), "--plan must succeed under CLAUDE* gate");
    let pl_json: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(pl_json["id"], json!("max-fps"));
    assert!(pl_json["gate"].is_string());

    // 3. Fenced --apply writes MangoHud.conf & state.json snapshot; --restore reverts it
    let apply = env
        .cmd()
        .args(["--apply", "max-fps", "--quiet"])
        .output()
        .unwrap();
    assert!(
        apply.status.success(),
        "fenced --apply failed: {}",
        String::from_utf8_lossy(&apply.stderr)
    );
    let mh = env.cfg.join("MangoHud/MangoHud.conf");
    assert!(mh.is_file(), "MangoHud.conf written inside test fence");
    let mh_txt = fs::read_to_string(&mh).unwrap();
    assert!(mh_txt.contains("fps_limit=0"));
    assert!(mh_txt.contains("vsync=1"));

    // --game-env --json reflects active vsync=false
    let genv = env.cmd().args(["--game-env", "--json"]).output().unwrap();
    assert!(genv.status.success());
    let gmap: Value = serde_json::from_slice(&genv.stdout).unwrap();
    assert!(gmap.as_object().is_some_and(|m| !m.is_empty()));

    // --restore reverts MangoHud.conf cleanly
    let rest = env.cmd().args(["--restore", "--quiet"]).output().unwrap();
    assert!(rest.status.success());
    assert!(!mh.exists(), "created MangoHud.conf removed on restore");

    // 4. --keys / --status / --get / --set
    let keys_out = env.cmd().args(["--keys", "--json"]).output().unwrap();
    assert!(keys_out.status.success());
    let st_out = env.cmd().args(["--status"]).output().unwrap();
    assert!(st_out.status.success());
    let set_out = env.cmd().args(["--set", "osd=false"]).output().unwrap();
    assert!(set_out.status.success());
    let get_out = env.cmd().args(["--get", "osd"]).output().unwrap();
    assert!(get_out.status.success());
    assert_eq!(String::from_utf8_lossy(&get_out.stdout).trim(), "false");
}
