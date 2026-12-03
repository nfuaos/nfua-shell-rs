//! Hidden Xvfb + private daemon for the integration tests (never the real session).
#![allow(dead_code)]

pub mod peer;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::Value;

/// One hidden screen at a time: the assigned display slice is small.
static TURN: Mutex<()> = Mutex::new(());

pub struct HiddenXvfb {
    pub display: String,
    xvfb: Child,
    pub root: PathBuf,
    pub home: PathBuf,
    pub cfg: PathBuf,
    pub data: PathBuf,
    pub runtime: PathBuf,
    pub daemon: Option<Child>,
    _turn: MutexGuard<'static, ()>,
}

impl HiddenXvfb {
    pub fn start(tag: &str) -> Self {
        let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!(
            "nfua-rust-lab-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = root.join("config");
        let data = root.join("data");
        let runtime = root.join("runtime");
        fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
        fs::create_dir_all(cfg.join("nfua/clipboard")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            cfg.join("nfua/shell/theme.json"),
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
        fs::write(
            cfg.join("nfua/clipboard/clipboard.json"),
            r#"{"position":"screen"}"#,
        )
        .unwrap();

        let mut picked = None;
        // Strictly assigned display slice :250..:254
        for n in 250u32..=254 {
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
                // Only our own server counts (prlimit execs, so the pid is the child's).
                let ours = fs::read_to_string(&lock)
                    .is_ok_and(|s| s.trim() == child.id().to_string());
                if ours && Path::new(&sock).exists() {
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
        let (display, xvfb) = picked.expect("no free Xvfb display in :250..:254");
        Self {
            display,
            xvfb,
            root,
            home,
            cfg,
            data,
            runtime,
            daemon: None,
            _turn: turn,
        }
    }

    pub fn sock(&self) -> PathBuf {
        self.runtime.join("clip-test.sock")
    }

    pub fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-clipboard-rs"));
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &self.display)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("QT_SCALE_FACTOR", "2")
            .env("NFUA_CLIPBOARD_SERVER", self.sock())
            .env("NFUA_CLIPBOARD_TEST", "1")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c
    }

    pub fn spawn_daemon(&mut self) {
        let child = self
            .cmd()
            .arg("--daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-clipboard-rs");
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

    pub fn stats(&self) -> Value {
        let AskResult::Reply(s) = ipc::ask(&self.sock(), "STATS", Duration::from_secs(2)) else {
            panic!("STATS failed");
        };
        serde_json::from_str(&s).expect("valid stats json")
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
