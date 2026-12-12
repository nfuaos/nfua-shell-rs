//! Live proof that a keymap change reaches [`xkb::is_keymap_change_event`] after
//! [`xkb::enable_xkb_text_input`]: a real `setxkbmap` on a private `Xvfb :245..:249` must
//! arrive as a *typed* XKB event (XKEYBOARD is in x11rb's extension cache) and the helper must
//! accept it. RAII teardown leaves zero Xvfb processes behind, even on panic.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::xkb;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

struct XvfbGuard {
    child: Child,
    display: String,
}

impl XvfbGuard {
    fn start() -> Self {
        for d in 245..=249 {
            let lock = format!("/tmp/.X{d}-lock");
            let sock = format!("/tmp/.X11-unix/X{d}");
            if Path::new(&lock).exists() || Path::new(&sock).exists() {
                continue;
            }
            if let Ok(mut ch) = Command::new("Xvfb")
                .args([&format!(":{d}"), "-screen", "0", "640x480x24", "-noreset"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let deadline = Instant::now() + Duration::from_secs(4);
                while Instant::now() < deadline {
                    if Path::new(&sock).exists() {
                        return Self { child: ch, display: format!(":{d}") };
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
        panic!("failed to acquire a free Xvfb display in :245..:249");
    }
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn setxkbmap(display: &str, layouts: &str) {
    let ok = Command::new("setxkbmap")
        .args(["-display", display, "-layout", layouts])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(ok, "setxkbmap -layout {layouts} failed on {display}");
}

/// Wait up to 3 s for a keymap-change event; returns (helper accepted, arrived typed).
fn wait_keymap_change(conn: &RustConnection, first: Option<u8>) -> (bool, bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        while let Some(ev) = conn.poll_for_event().expect("X connection") {
            if xkb::is_keymap_change_event(&ev, first) {
                let typed = matches!(ev, Event::XkbNewKeyboardNotify(_) | Event::XkbMapNotify(_));
                return (true, typed);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    (false, false)
}

#[test]
fn keymap_change_arrives_typed_and_is_accepted_live() {
    if Command::new("setxkbmap").arg("-version").output().is_err() {
        eprintln!("setxkbmap not installed; skipping");
        return;
    }
    let xvfb = XvfbGuard::start();
    setxkbmap(&xvfb.display, "us");
    let (conn, _) = RustConnection::connect(Some(&xvfb.display)).expect("connect Xvfb");
    let first = xkb::enable_xkb_text_input(&conn);
    assert!(first.is_some(), "Xvfb has XKEYBOARD");
    conn.flush().unwrap();

    // Add a layout, then drop it again: each must refresh the keymap.
    for layouts in ["us,ua", "us"] {
        setxkbmap(&xvfb.display, layouts);
        let (seen, typed) = wait_keymap_change(&conn, first);
        assert!(seen, "no keymap-change event after setxkbmap -layout {layouts}");
        assert!(typed, "XKB event arrived raw: XKEYBOARD missing from the extension cache");
        // Drain the rest of this burst before the next change.
        std::thread::sleep(Duration::from_millis(100));
        while conn.poll_for_event().unwrap().is_some() {}
    }
}
