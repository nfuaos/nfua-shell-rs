//! Test-only: a private `dbus-daemon` (its own socket in a temp dir, never the real buses) for
//! stand-in services, reaped through its own `Child` handle.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

use zbus::blocking::Connection;

pub struct PrivateBus {
    child: Child,
    addr: String,
    dir: std::path::PathBuf,
}

impl PrivateBus {
    /// `None` when `dbus-daemon` is not available (the caller skips its test).
    pub fn start() -> Option<Self> {
        let dir = std::env::temp_dir().join(format!(
            "nfua-sysprop-bus-{}-{}",
            std::process::id(),
            crate::ssh_install::new_token()
        ));
        std::fs::create_dir_all(&dir).ok()?;
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .arg(format!("--address=unix:path={}", dir.join("bus").display()))
            .env("XDG_RUNTIME_DIR", &dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut line = String::new();
        BufReader::new(child.stdout.take()?).read_line(&mut line).ok()?;
        Some(Self { child, addr: line.trim().to_string(), dir })
    }

    pub fn connect(&self) -> Connection {
        zbus::blocking::connection::Builder::address(self.addr.as_str()).unwrap().build().unwrap()
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
