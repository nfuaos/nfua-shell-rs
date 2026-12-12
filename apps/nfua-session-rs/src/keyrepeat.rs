//! Keyboard repeat delay and rate through the XKB controls of the core keyboard.
//!
//! Uses a connection of its own: a client that announced XKB gets its key events in another form, and
//! the hotkey connection must stay as it is.

use x11rb::protocol::xkb::{self, AXOption, BoolCtrl, Control, VMod};
use x11rb::protocol::xproto::ModMask;
use x11rb::rust_connection::RustConnection;

const USE_CORE_KEYBOARD: xkb::DeviceSpec = 0x100;

/// Wanted values; 0 leaves that one untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyRepeat {
    /// Milliseconds a key is held before it repeats.
    pub delay: u16,
    /// Repeats per second.
    pub rate: u16,
}

impl KeyRepeat {
    pub fn is_set(self) -> bool {
        self.delay != 0 || self.rate != 0
    }

    /// Delay and interval in milliseconds, given the present ones.
    fn over(self, delay: u16, interval: u16) -> (u16, u16) {
        let or = |v: u16, old: u16| if v == 0 { old } else { v };
        (
            or(self.delay, delay),
            1000u16.checked_div(self.rate).map_or(interval, |v| v.max(1)),
        )
    }

    /// Set what differs, over a connection of its own made for this call. `Ok(true)` when something
    /// did.
    pub fn apply(self) -> Result<bool, Box<dyn std::error::Error>> {
        RepeatConn::default().apply(self)
    }

    fn apply_on(self, conn: &RustConnection) -> Result<bool, Box<dyn std::error::Error>> {
        let now = xkb::get_controls(conn, USE_CORE_KEYBOARD)?.reply()?;
        let (delay, interval) = self.over(now.repeat_delay, now.repeat_interval);
        if (delay, interval) == (now.repeat_delay, now.repeat_interval) {
            return Ok(false);
        }
        let (mods, vmods) = (ModMask::default(), VMod::default());
        let (ax, off) = (AXOption::default(), BoolCtrl::default());
        // Only the repeat values count, everything else is masked out.
        let repeat = Control::from(u32::from(BoolCtrl::REPEAT_KEYS));
        xkb::set_controls(
            conn, USE_CORE_KEYBOARD, mods, mods, mods, mods, vmods, vmods, vmods, vmods,
            now.mouse_keys_dflt_btn, now.groups_wrap, ax, off, off, repeat, delay, interval,
            0, 0, 0, 0, 0, 0, 0, 0, off, off, ax, ax, &now.per_key_repeat,
        )?
        .check()?;
        Ok(true)
    }
}

/// The XKB connection the repeat is set over, opened once and kept: the server reports a new
/// keyboard mapping whenever another keyboard is used, and each report checks the repeat again.
#[derive(Default)]
pub struct RepeatConn(Option<RustConnection>);

impl RepeatConn {
    fn connect() -> Result<RustConnection, Box<dyn std::error::Error>> {
        let (conn, _) = x11rb::connect(None)?;
        if !xkb::use_extension(&conn, 1, 0)?.reply()?.supported {
            return Err("the X server has no XKB".into());
        }
        Ok(conn)
    }

    /// Set what differs. A broken connection is opened again once.
    pub fn apply(&mut self, want: KeyRepeat) -> Result<bool, Box<dyn std::error::Error>> {
        if !want.is_set() {
            return Ok(false);
        }
        for attempt in 0..2 {
            if self.0.is_none() {
                self.0 = Some(Self::connect()?);
            }
            let Some(conn) = &self.0 else { continue };
            match want.apply_on(conn) {
                Ok(done) => return Ok(done),
                Err(e) => {
                    self.0 = None;
                    if attempt == 1 {
                        return Err(e);
                    }
                }
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_keeps_the_present_value() {
        assert!(!KeyRepeat::default().is_set());
        assert_eq!(KeyRepeat::default().over(660, 40), (660, 40));
        assert_eq!(KeyRepeat { delay: 250, rate: 40 }.over(660, 40), (250, 25));
        assert_eq!(KeyRepeat { delay: 0, rate: 25 }.over(660, 33), (660, 40));
        assert_eq!(KeyRepeat { delay: 250, rate: 0 }.over(660, 33), (250, 33));
    }
}
