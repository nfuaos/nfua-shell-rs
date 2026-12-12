//! Shared hidden-Xvfb harness for the `nfua-snip-rs` integration test binaries.
#![allow(dead_code, unused_imports)]

pub use std::fs;
use std::os::unix::fs::PermissionsExt;
pub use std::path::{Path, PathBuf};
pub use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
pub use std::time::{Duration, Instant};

static XVFB_PICK_LOCK: Mutex<()> = Mutex::new(());

pub use nfua_common_rs::clipboard::ClipboardManager;
pub use nfua_common_rs::ipc::{self, AskResult};
pub use nfua_common_rs::shm_surface::{create_popup_window, PhysicalKeys, XK_ESCAPE};
pub use serde_json::Value;
pub use x11rb::connection::Connection;
pub use x11rb::protocol::xproto::{
    self, ConnectionExt, EventMask, GrabMode, GrabStatus, Window,
};
pub use x11rb::protocol::xtest;
pub use x11rb::rust_connection::RustConnection;
pub use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub struct HiddenXvfb {
    pub display: String,
    pub xvfb: Child,
    pub root: PathBuf,
    pub home: PathBuf,
    pub cfg: PathBuf,
    pub runtime: PathBuf,
    pub shots: PathBuf,
    pub daemon: Option<Child>,
}

impl HiddenXvfb {
    pub fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("nfua-rust-lab-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = root.join("config");
        let runtime = root.join("runtime");
        let shots = root.join("shots");
        fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
        fs::create_dir_all(cfg.join("snip")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        // Private, so the app never falls back to the shared runtime dir.
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir_all(&shots).unwrap();
        fs::write(
            cfg.join("nfua/shell/theme.json"),
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

        let _pick_guard = XVFB_PICK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut picked = None;
        for n in 240u32..=244 {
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
        let (display, xvfb) = picked.expect("no free Xvfb display in :240..:244");
        Self {
            display,
            xvfb,
            root,
            home,
            cfg,
            runtime,
            shots,
            daemon: None,
        }
    }

    pub fn sock(&self) -> PathBuf {
        self.runtime.join(format!("snip{}.sock", self.display))
    }

    pub fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-snip-rs"));
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &self.display)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"))
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("QT_SCALE_FACTOR", "2")
            .env("SNIP_DIR", &self.shots)
            .env("SNIP_CONFIG", self.cfg.join("snip/settings.json"))
            .env("SNIP_TEST", "1")
            .env("SNIP_LOCKED", "0")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c
    }

    pub fn start_daemon(&mut self) {
        let child = self
            .cmd()
            .arg("--daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-snip-rs");
        self.daemon = Some(child);
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if ipc::ask(&self.sock(), "PING", Duration::from_millis(300))
                == AskResult::Reply("PONG".into())
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("nfua-snip-rs daemon did not become ready");
    }

    pub fn status(&self) -> Value {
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
            let own_xvfb = fs::read(format!("/proc/{xpid}/cmdline"))
                .ok()
                .map(|b| String::from_utf8_lossy(&b).contains(&self.display))
                .unwrap_or(false);
            if own_xvfb {
                unsafe {
                    libc::kill(xpid, libc::SIGTERM);
                }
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

pub fn xtest_move(conn: &RustConnection, x: i16, y: i16) {
    xtest::fake_input(conn, xproto::MOTION_NOTIFY_EVENT, 0, x11rb::CURRENT_TIME, x11rb::NONE, x, y, 0)
        .unwrap();
    conn.sync().unwrap();
}

pub fn xtest_btn(conn: &RustConnection, btn: u8, press: bool) {
    let ty = if press {
        xproto::BUTTON_PRESS_EVENT
    } else {
        xproto::BUTTON_RELEASE_EVENT
    };
    xtest::fake_input(conn, ty, btn, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0).unwrap();
    conn.sync().unwrap();
}

pub fn xtest_key(conn: &RustConnection, kc: u8, hold_ms: u64) {
    xtest::fake_input(conn, xproto::KEY_PRESS_EVENT, kc, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
        .unwrap();
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(hold_ms));
    xtest::fake_input(conn, xproto::KEY_RELEASE_EVENT, kc, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
        .unwrap();
    conn.sync().unwrap();
}

pub fn draw_red_backdrop(conn: &RustConnection, screen_num: usize) -> Window {
    let scr = &conn.setup().roots[screen_num];
    let win = conn.generate_id().unwrap();
    let aux = xproto::CreateWindowAux::new()
        .background_pixel(0x00e8_1123)
        .override_redirect(1);
    conn.create_window(
        scr.root_depth,
        win,
        scr.root,
        200,
        200,
        800,
        600,
        0,
        xproto::WindowClass::INPUT_OUTPUT,
        scr.root_visual,
        &aux,
    )
    .unwrap();
    let _ = conn.map_window(win);
    let _ = conn.sync();
    win
}

pub fn png_dimensions(bytes: &[u8]) -> (u32, u32) {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (w, h)
}
