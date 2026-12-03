//! Keyboard repeat delay and rate through the XKB controls of the core keyboard.
//!
//! Uses a connection of its own: a client that announced XKB gets its key events in another form, and
//! the hotkey connection must stay as it is.

use x11rb::protocol::xkb::{self, AXOption, BoolCtrl, Control, VMod};
use x11rb::protocol::xproto::ModMask;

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
        (or(self.delay, delay), if self.rate == 0 { interval } else { (1000 / self.rate).max(1) })
    }

    /// Set what differs. `Ok(true)` when something did.
    pub fn apply(self) -> Result<bool, Box<dyn std::error::Error>> {
        if !self.is_set() {
            return Ok(false);
        }
        let (conn, _) = x11rb::connect(None)?;
        if !xkb::use_extension(&conn, 1, 0)?.reply()?.supported {
            return Err("the X server has no XKB".into());
        }
        let now = xkb::get_controls(&conn, USE_CORE_KEYBOARD)?.reply()?;
        let (delay, interval) = self.over(now.repeat_delay, now.repeat_interval);
        if (delay, interval) == (now.repeat_delay, now.repeat_interval) {
            return Ok(false);
        }
        let (mods, vmods) = (ModMask::default(), VMod::default());
        let (ax, off) = (AXOption::default(), BoolCtrl::default());
        // Only the repeat values count, everything else is masked out.
        let repeat = Control::from(u32::from(BoolCtrl::REPEAT_KEYS));
        xkb::set_controls(
            &conn, USE_CORE_KEYBOARD, mods, mods, mods, mods, vmods, vmods, vmods, vmods,
            now.mouse_keys_dflt_btn, now.groups_wrap, ax, off, off, repeat, delay, interval,
            0, 0, 0, 0, 0, 0, 0, 0, off, off, ax, ax, &now.per_key_repeat,
        )?
        .check()?;
        Ok(true)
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
