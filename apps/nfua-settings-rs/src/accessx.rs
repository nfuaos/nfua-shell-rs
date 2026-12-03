//! Sticky, Slow, Bounce and Mouse Keys straight through the X server's keyboard controls (XKB).
//!
//! The controls live as long as the X server does.

use x11rb::protocol::xkb::{self, AXOption, BoolCtrl, Control, VMod};
use x11rb::protocol::xproto::ModMask;

use crate::sys_backends::A11yKeyboardState;

type AnyError = Box<dyn std::error::Error>;

const USE_CORE_KEYBOARD: xkb::DeviceSpec = 0x100;

/// The control behind a switch, by the name the settings page uses.
fn control_of(prop: &str) -> Option<BoolCtrl> {
    Some(match prop {
        "/StickyKeys" => BoolCtrl::STICKY_KEYS,
        "/SlowKeys" => BoolCtrl::SLOW_KEYS,
        "/BounceKeys" => BoolCtrl::BOUNCE_KEYS,
        "/MouseKeys" => BoolCtrl::MOUSE_KEYS,
        _ => return None,
    })
}

fn connect(display: Option<&str>) -> Result<x11rb::rust_connection::RustConnection, AnyError> {
    let (conn, _) = x11rb::connect(display)?;
    if !xkb::use_extension(&conn, 1, 0)?.reply()?.supported {
        return Err("the X server has no XKB".into());
    }
    Ok(conn)
}

pub fn read() -> Option<A11yKeyboardState> {
    read_on(None).ok()
}

fn read_on(display: Option<&str>) -> Result<A11yKeyboardState, AnyError> {
    let on = xkb::get_controls(&connect(display)?, USE_CORE_KEYBOARD)?.reply()?.enabled_controls;
    Ok(A11yKeyboardState {
        sticky_keys: on.contains(BoolCtrl::STICKY_KEYS),
        slow_keys: on.contains(BoolCtrl::SLOW_KEYS),
        bounce_keys: on.contains(BoolCtrl::BOUNCE_KEYS),
        mouse_keys: on.contains(BoolCtrl::MOUSE_KEYS),
        until_sign_out: true,
    })
}

pub fn set(prop: &str, on: bool) -> Result<(), String> {
    set_on(None, prop, on).map_err(|e| format!("Keyboard controls: {e}"))
}

fn set_on(display: Option<&str>, prop: &str, on: bool) -> Result<(), AnyError> {
    let mut which = control_of(prop).ok_or("unknown switch")?;
    if on && which == BoolCtrl::MOUSE_KEYS {
        // Crawls at one pixel per step without it. On by default, so it stays when the keys go off.
        which |= BoolCtrl::MOUSE_KEYS_ACCEL;
    }
    let conn = connect(display)?;
    let now = xkb::get_controls(&conn, USE_CORE_KEYBOARD)?.reply()?;
    let (mods, vmods) = (ModMask::default(), VMod::default());
    let (ax, off) = (AXOption::default(), BoolCtrl::default());
    // `which` is the only thing that changes, every other value is masked out.
    xkb::set_controls(
        &conn, USE_CORE_KEYBOARD, mods, mods, mods, mods, vmods, vmods, vmods, vmods,
        now.mouse_keys_dflt_btn, now.groups_wrap, ax, which, if on { which } else { off }, Control::default(),
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, off, off, ax, ax, &now.per_key_repeat,
    )?
    .check()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    struct Xvfb(Child);
    impl Drop for Xvfb {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A private hidden screen, never the real one.
    fn xvfb() -> Option<(Xvfb, String)> {
        for n in 335..350 {
            let sock = format!("/tmp/.X11-unix/X{n}");
            if Path::new(&sock).exists() || Path::new(&format!("/tmp/.X{n}-lock")).exists() {
                continue;
            }
            let child = Command::new("prlimit")
                .args(["--core=1:1", "Xvfb", &format!(":{n}"), "-nolisten", "tcp", "-noreset"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let guard = Xvfb(child);
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(5) {
                if x11rb::connect(Some(&format!(":{n}"))).is_ok() {
                    return Some((guard, format!(":{n}")));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        None
    }

    #[test]
    fn switches_reach_the_x_server_one_by_one() {
        assert!(control_of("/Nope").is_none());
        let Some((_server, display)) = xvfb() else {
            eprintln!("NOT TESTED: no Xvfb");
            return;
        };
        let d = Some(display.as_str());
        let flags = || {
            let s = read_on(d).unwrap();
            [s.sticky_keys, s.slow_keys, s.bounce_keys, s.mouse_keys]
        };
        let before = {
            let c = connect(d).unwrap();
            xkb::get_controls(&c, USE_CORE_KEYBOARD).unwrap().reply().unwrap()
        };
        assert_eq!(flags(), [false; 4]);
        for (i, prop) in ["/StickyKeys", "/SlowKeys", "/BounceKeys", "/MouseKeys"].iter().enumerate() {
            set_on(d, prop, true).unwrap();
            let mut want = [false; 4];
            want[i] = true;
            assert_eq!(flags(), want, "{prop}");
            set_on(d, prop, false).unwrap();
            assert_eq!(flags(), [false; 4], "{prop}");
        }
        let c = connect(d).unwrap();
        let after = xkb::get_controls(&c, USE_CORE_KEYBOARD).unwrap().reply().unwrap();
        let rest = |r: &xkb::GetControlsReply| {
            let delays = [r.repeat_delay, r.repeat_interval, r.slow_keys_delay, r.debounce_delay, r.mouse_keys_delay];
            (r.enabled_controls, delays, r.groups_wrap, r.mouse_keys_dflt_btn, r.per_key_repeat)
        };
        assert_eq!(rest(&after), rest(&before), "only the switches are touched");
    }
}
