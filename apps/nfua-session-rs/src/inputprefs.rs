//! Mouse, touchpad and keyboard accessibility settings of the session.
//!
//! The X server forgets them when it ends, so they are set again at sign-in, when `config.json` changes
//! and, for pointers, when a device is plugged in. Uses a connection of its own, like
//! [`crate::keyrepeat`].

use nfua_common_rs::cli::{KeySpec, KeyTable};
use x11rb::protocol::xinput::{self, ConnectionExt as _, XIEventMask};
use x11rb::protocol::xkb::{self, AXOption, BoolCtrl, Control, VMod};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, ModMask, Window};
use x11rb::rust_connection::RustConnection;

use crate::config::SessionConfig;

type AnyError = Box<dyn std::error::Error>;

const USE_CORE_KEYBOARD: xkb::DeviceSpec = 0x100;
const XI_ALL_DEVICES: u16 = 0;
/// Positions of the pointer speed slider in NFUA Settings; the middle one is speed 0.
const NOTCHES: i64 = 11;

const LEFT_HANDED: &str = "libinput Left Handed Enabled";
const SPEED: &str = "libinput Accel Speed";
const ENABLED: &str = "Device Enabled";
/// Only touchpads have it.
const TAPPING: &str = "libinput Tapping Enabled";

const SWITCHES: [(&str, &str); 6] = [
    ("mouse_left_handed", "swap the mouse buttons"),
    ("touchpad_enabled", "touchpad"),
    ("a11y_sticky_keys", "press Shift, Ctrl and Alt one at a time"),
    ("a11y_slow_keys", "keys have to be held for a moment"),
    ("a11y_bounce_keys", "ignore quick repeated presses"),
    ("a11y_mouse_keys", "move the pointer with the number pad"),
];

pub fn add_keys(t: &mut KeyTable) {
    for (name, what) in SWITCHES {
        t.insert(name, KeySpec::word("auto", &["auto", "on", "off"], format!("{what}; auto = leave as it is")));
    }
    t.insert("pointer_speed", KeySpec::int(0, 0, NOTCHES, "mouse speed, 1 to 11 with 6 in the middle; 0 = leave as it is"));
}

/// Wanted values; `None` leaves that one untouched.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct InputPrefs {
    pub left_handed: Option<bool>,
    pub touchpad: Option<bool>,
    pub speed: Option<f32>,
    /// Sticky, slow, bounce and mouse keys.
    pub keys: [Option<bool>; 4],
}

const KEY_CONTROLS: [BoolCtrl; 4] =
    [BoolCtrl::STICKY_KEYS, BoolCtrl::SLOW_KEYS, BoolCtrl::BOUNCE_KEYS, BoolCtrl::MOUSE_KEYS];

impl InputPrefs {
    pub fn from_config(cfg: &SessionConfig) -> Self {
        let switch = |i: usize| match cfg.text(SWITCHES[i].0) {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        };
        let speed = Some(cfg.int("pointer_speed")).filter(|n| (1..=NOTCHES).contains(n));
        Self {
            left_handed: switch(0),
            touchpad: switch(1),
            speed: speed.map(|n| (n - 6) as f32 / 5.0),
            keys: [switch(2), switch(3), switch(4), switch(5)],
        }
    }

    pub fn has_pointer(&self) -> bool {
        self.left_handed.is_some() || self.touchpad.is_some() || self.speed.is_some()
    }

    /// XKB controls to change and, of those, the ones to switch on.
    fn controls(&self) -> (BoolCtrl, BoolCtrl) {
        let (mut which, mut on) = (BoolCtrl::default(), BoolCtrl::default());
        for (want, ctrl) in self.keys.iter().zip(KEY_CONTROLS) {
            which |= if want.is_some() { ctrl } else { BoolCtrl::default() };
            on |= if *want == Some(true) { ctrl } else { BoolCtrl::default() };
        }
        if on.contains(BoolCtrl::MOUSE_KEYS) {
            // The pointer crawls without it.
            which |= BoolCtrl::MOUSE_KEYS_ACCEL;
            on |= BoolCtrl::MOUSE_KEYS_ACCEL;
        }
        (which, on)
    }

    /// Set the keyboard switches that differ.
    pub fn apply_keys(&self) -> Result<bool, AnyError> {
        let (which, on) = self.controls();
        if which == BoolCtrl::default() {
            return Ok(false);
        }
        let (conn, _) = x11rb::connect(None)?;
        if !xkb::use_extension(&conn, 1, 0)?.reply()?.supported {
            return Err("the X server has no XKB".into());
        }
        let now = xkb::get_controls(&conn, USE_CORE_KEYBOARD)?.reply()?;
        if now.enabled_controls & which == on {
            return Ok(false);
        }
        let (mods, vmods) = (ModMask::default(), VMod::default());
        let (ax, none) = (AXOption::default(), BoolCtrl::default());
        // Only `which` counts, everything else is masked out.
        xkb::set_controls(
            &conn, USE_CORE_KEYBOARD, mods, mods, mods, mods, vmods, vmods, vmods, vmods,
            now.mouse_keys_dflt_btn, now.groups_wrap, ax, which, on, Control::default(),
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, none, none, ax, ax, &now.per_key_repeat,
        )?
        .check()?;
        Ok(true)
    }

    /// Set the mouse and touchpad properties that differ, on every device that has them.
    pub fn apply_pointers(&self) -> Result<usize, AnyError> {
        if !self.has_pointer() {
            return Ok(0);
        }
        let (conn, _) = x11rb::connect(None)?;
        let version = conn.xinput_xi_query_version(2, 2)?.reply()?;
        if version.major_version < 2 {
            return Err("the X server has no XInput 2".into());
        }
        let atom = |name: &str| -> Result<u32, AnyError> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
        let (left, speed) = (atom(LEFT_HANDED)?, atom(SPEED)?);
        let (enabled, tapping, float) = (atom(ENABLED)?, atom(TAPPING)?, atom("FLOAT")?);
        let mut changed = 0;
        for dev in conn.xinput_xi_query_device(XI_ALL_DEVICES)?.reply()?.infos {
            // A device that has just been unplugged only fails its own requests.
            let Some(props) = conn.xinput_xi_list_properties(dev.deviceid).ok().and_then(|c| c.reply().ok()) else {
                continue;
            };
            let has = |p: u32| props.properties.contains(&p);
            let touchpad = has(tapping);
            let byte = |on: Option<bool>| on.map(|on| (u32::from(AtomEnum::INTEGER), 8, vec![u8::from(on)]));
            let of_speed = |v: f32| (float, 32, v.to_ne_bytes().to_vec());
            let jobs = [
                // The same devices the Settings page changes.
                (left, byte(self.left_handed), has(left) && has(speed)),
                (speed, self.speed.map(of_speed), has(speed)),
                (enabled, byte(self.touchpad), touchpad && has(enabled)),
            ];
            for (prop, value, _) in jobs.into_iter().filter(|j| j.2) {
                let Some((kind, format, data)) = value else { continue };
                if set_property(&conn, dev.deviceid, prop, kind, format, &data).unwrap_or(false) {
                    changed += 1;
                }
            }
        }
        Ok(changed)
    }
}

/// Change a one-item device property. `Ok(false)` when it has that value already.
fn set_property(conn: &RustConnection, dev: u16, prop: u32, kind: u32, format: u8, data: &[u8]) -> Result<bool, AnyError> {
    let now = conn.xinput_xi_get_property(dev, false, prop, kind, 0, 1)?.reply()?;
    let same = match &now.items {
        xinput::XIGetPropertyItems::Data8(v) => v.as_slice() == data,
        xinput::XIGetPropertyItems::Data32(v) => {
            v.len() == 1 && v[0].to_ne_bytes().as_slice() == data
        }
        _ => false,
    };
    if same {
        return Ok(false);
    }
    let aux = if format == 8 {
        xinput::XIChangePropertyAux::Data8(data.to_vec())
    } else {
        xinput::XIChangePropertyAux::Data32(vec![u32::from_ne_bytes(data.try_into()?)])
    };
    conn.xinput_xi_change_property(dev, x11rb::protocol::xproto::PropMode::REPLACE, prop, kind, 1, &aux)?.check()?;
    Ok(true)
}

/// Ask for an event when a device is plugged in. Not tied to the raw key events of
/// [`crate::rawkeys`]: those are selected for the master devices.
pub fn watch_devices(conn: &RustConnection, root: Window) -> Result<(), AnyError> {
    conn.xinput_xi_query_version(2, 2)?.reply()?;
    let mask = xinput::EventMask { deviceid: XI_ALL_DEVICES, mask: vec![XIEventMask::HIERARCHY] };
    conn.xinput_xi_select_events(root, &[mask])?.check()?;
    Ok(())
}

/// Whether a hierarchy event brings a new device.
pub fn device_added(ev: &xinput::HierarchyEvent) -> bool {
    ev.flags.contains(xinput::HierarchyMask::SLAVE_ADDED)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn prefs(v: serde_json::Value) -> InputPrefs {
        InputPrefs::from_config(&SessionConfig::from_map(v.as_object().unwrap()))
    }

    #[test]
    fn nothing_is_touched_unless_asked_for() {
        let none = prefs(json!({}));
        assert_eq!(none, InputPrefs::default());
        assert!(!none.has_pointer());
        assert_eq!(none.controls(), (BoolCtrl::default(), BoolCtrl::default()));
        // No display is needed to find out that there is nothing to do.
        assert_eq!((none.apply_keys().unwrap(), none.apply_pointers().unwrap()), (false, 0));
        assert_eq!(prefs(json!({"mouse_left_handed": "auto", "pointer_speed": 0, "a11y_slow_keys": 7})), none);
        assert_eq!(prefs(json!({"pointer_speed": 12})), none, "out of range");
    }

    #[test]
    fn values_come_from_the_config() {
        let p = prefs(json!({"mouse_left_handed": "on", "touchpad_enabled": "off", "pointer_speed": 11,
                             "a11y_sticky_keys": "on", "a11y_bounce_keys": "off"}));
        assert_eq!((p.left_handed, p.touchpad, p.speed), (Some(true), Some(false), Some(1.0)));
        assert_eq!(p.keys, [Some(true), None, Some(false), None]);
        assert_eq!(p.controls(), (BoolCtrl::STICKY_KEYS | BoolCtrl::BOUNCE_KEYS, BoolCtrl::STICKY_KEYS));
        assert_eq!(prefs(json!({"pointer_speed": 6})).speed, Some(0.0));
        assert_eq!(prefs(json!({"pointer_speed": 1})).speed, Some(-1.0));
    }

    #[test]
    fn mouse_keys_bring_their_acceleration() {
        let both = BoolCtrl::MOUSE_KEYS | BoolCtrl::MOUSE_KEYS_ACCEL;
        assert_eq!(prefs(json!({"a11y_mouse_keys": "on"})).controls(), (both, both));
        let off = (BoolCtrl::MOUSE_KEYS, BoolCtrl::default());
        assert_eq!(prefs(json!({"a11y_mouse_keys": "off"})).controls(), off);
    }
}
