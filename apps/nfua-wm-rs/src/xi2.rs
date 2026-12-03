//! Raw XInput2 watcher: key chords that also work while a fullscreen program holds the keyboard.
//!
//! Raw events reach the root no matter who grabbed the devices. They are only observed, never eaten.

use nfua_common_rs::lockwatch::{self, LockCheckOptions};
use nfua_common_rs::paths;
use nfua_common_rs::session;
use nfua_common_rs::shm_surface::{PhysicalKeys, XK_DELETE, XK_SUPER_L, XK_SUPER_R};
use std::os::unix::process::CommandExt as _;
use std::process::Stdio;
use x11rb::protocol::xinput::{self, XIEventMask};
use x11rb::protocol::xproto::{ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

const XK_KP_DELETE: u32 = 0xff9f;
const XI_ALL_MASTER_DEVICES: u16 = 1;
const SHIFT: u16 = 1;
const CTRL: u16 = 1 << 2;
const ALT: u16 = 1 << 3;
const BUTTONS: u16 = 0x1f00;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hook {
    /// Ctrl+Alt+Del
    Security,
    /// Super pressed and released with nothing in between.
    SuperTap,
}

impl Hook {
    /// `hooks` = the `raw_input_hooks` setting, `cad_free` = root released Ctrl+Alt+Del.
    fn enabled(self, hooks: bool, cad_free: bool) -> bool {
        match self {
            Self::Security => !cad_free,
            Self::SuperTap => hooks,
        }
    }
}

/// Whether there is anything to watch for. Ctrl+Alt+Del does not depend on the setting.
pub fn needed(hooks: bool) -> bool {
    hooks || !session::cad_rebind_allowed()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Super,
    Delete,
    Other,
}

impl Key {
    fn from_keysym(sym: u32) -> Self {
        match sym {
            XK_SUPER_L | XK_SUPER_R => Self::Super,
            XK_DELETE | XK_KP_DELETE => Self::Delete,
            _ => Self::Other,
        }
    }
}

/// The chord logic, free of any X connection.
#[derive(Debug, Default)]
pub struct Detector {
    armed: bool,
}

impl Detector {
    /// `held` = core modifier and button state before this press.
    pub fn press(&mut self, key: Key, held: u16) -> Option<Hook> {
        self.armed = key == Key::Super && held & (SHIFT | CTRL | ALT | BUTTONS) == 0;
        (key == Key::Delete && held & CTRL != 0 && held & ALT != 0).then_some(Hook::Security)
    }

    pub fn release(&mut self, key: Key) -> Option<Hook> {
        (key == Key::Super && std::mem::take(&mut self.armed)).then_some(Hook::SuperTap)
    }

    /// A mouse button or wheel step: Super+click is not a tap.
    pub fn button(&mut self) {
        self.armed = false;
    }
}

#[derive(Debug)]
pub struct Watcher {
    keys: PhysicalKeys,
    detector: Detector,
}

impl Watcher {
    pub fn start(conn: &RustConnection, root: Window) -> Option<Self> {
        let v = xinput::xi_query_version(conn, 2, 2).ok()?.reply().ok()?;
        // Before 2.1 raw events stop during grabs, which is all this is for.
        if (v.major_version, v.minor_version) < (2, 1) {
            return None;
        }
        let mask = XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE | XIEventMask::RAW_BUTTON_PRESS;
        select(conn, root, mask)?;
        Some(Self { keys: PhysicalKeys::from_connection(conn), detector: Detector::default() })
    }

    pub fn stop(self, conn: &RustConnection, root: Window) {
        let _ = select(conn, root, XIEventMask::default());
    }

    pub fn keymap_changed(&mut self, conn: &RustConnection) {
        self.keys = PhysicalKeys::from_connection(conn);
    }

    pub fn pressed(&mut self, conn: &RustConnection, root: Window, code: u32) -> Option<Hook> {
        let key = self.key(code);
        // The live state, not a tally of our own: that one would go stale across a console switch.
        let held = if key == Key::Other {
            0
        } else {
            conn.query_pointer(root).ok()?.reply().ok()?.mask.into()
        };
        self.detector.press(key, held)
    }

    pub fn released(&mut self, code: u32) -> Option<Hook> {
        let key = self.key(code);
        self.detector.release(key)
    }

    pub fn button(&mut self) {
        self.detector.button();
    }

    fn key(&self, code: u32) -> Key {
        Key::from_keysym(u8::try_from(code).map_or(0, |c| self.keys.group0_keysym(c)))
    }
}

fn select(conn: &RustConnection, root: Window, mask: XIEventMask) -> Option<()> {
    let m = xinput::EventMask { deviceid: XI_ALL_MASTER_DEVICES, mask: vec![mask] };
    xinput::xi_select_events(conn, root, &[m]).ok()?.check().ok()
}

/// Run the program behind `hook` unless it is switched off (`hooks` = the `raw_input_hooks` setting)
/// or the screen is locked.
pub fn launch(hook: Hook, hooks: bool) {
    if !hook.enabled(hooks, session::cad_rebind_allowed()) {
        return;
    }
    let look = LockCheckOptions { fail_closed: false, query_logind: false, ..Default::default() };
    if lockwatch::session_lock_state(&look).is_locked() {
        return;
    }
    let (applet, arg) = match hook {
        Hook::Security => ("nfua-cad", "--show"),
        Hook::SuperTap => ("nfua-startmenu", "--toggle"),
    };
    let mut cmd = paths::applet_command(applet);
    cmd.arg(arg).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: sigemptyset and sigprocmask are async-signal-safe and only touch the child.
    unsafe {
        cmd.pre_exec(|| {
            // The WM blocks its signals for signalfd; the child must not inherit that.
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            Ok(())
        });
    }
    if let Err(e) = paths::spawn_reaped(&mut cmd) {
        crate::wm::debug(&format!("{applet}: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lone_super_taps_only() {
        let mut d = Detector::default();
        assert_eq!(d.press(Key::Super, 0), None);
        assert_eq!(d.release(Key::Super), Some(Hook::SuperTap));
        assert_eq!(d.release(Key::Super), None, "once per press");
        // Super+other key, in both release orders.
        d.press(Key::Super, 0);
        d.press(Key::Other, 0);
        assert_eq!(d.release(Key::Other), None);
        assert_eq!(d.release(Key::Super), None);
        // Super+click, Ctrl+Super and Super while a button is held.
        d.press(Key::Super, 0);
        d.button();
        assert_eq!(d.release(Key::Super), None);
        for held in [CTRL, ALT, SHIFT, 0x100] {
            d.press(Key::Super, held);
            assert_eq!(d.release(Key::Super), None);
        }
        // Caps Lock and Num Lock do not matter.
        d.press(Key::Super, 0x12);
        assert_eq!(d.release(Key::Super), Some(Hook::SuperTap));
    }

    #[test]
    fn only_root_switches_the_security_chord_off() {
        for hooks in [false, true] {
            assert!(Hook::Security.enabled(hooks, false));
            assert!(!Hook::Security.enabled(hooks, true));
            for cad_free in [false, true] {
                assert_eq!(Hook::SuperTap.enabled(hooks, cad_free), hooks);
            }
        }
        assert!(needed(true));
    }

    #[test]
    fn security_chord_needs_both_modifiers() {
        let mut d = Detector::default();
        assert_eq!(d.press(Key::Delete, CTRL | ALT), Some(Hook::Security));
        assert_eq!(d.press(Key::Delete, CTRL | ALT | 0x12), Some(Hook::Security));
        assert_eq!(d.press(Key::Delete, CTRL), None);
        assert_eq!(d.press(Key::Delete, ALT), None);
        assert_eq!(d.press(Key::Other, CTRL | ALT), None);
        assert_eq!(Key::from_keysym(XK_KP_DELETE), Key::Delete);
    }
}
