//! Mouse, touchpad and keyboard accessibility settings of the session.
//!
//! The X server forgets them when it ends, so they are set again at sign-in, when `config.json` changes
//! and, for pointers, when a device is plugged in. Uses a connection of its own, like
//! [`crate::keyrepeat`].

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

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
const DEVICE_NODE: &str = "Device Node";
/// Touchpad-specific and scroll properties.
const TAPPING: &str = "libinput Tapping Enabled";
const NATURAL_SCROLL: &str = "libinput Natural Scrolling Enabled";
const DISABLE_WHILE_TYPING: &str = "libinput Disable While Typing Enabled";

const SWITCHES: [(&str, &str); 9] = [
    ("mouse_left_handed", "swap the mouse buttons"),
    ("touchpad_enabled", "touchpad"),
    ("touchpad_tap_to_click", "tap touchpad to click"),
    ("touchpad_natural_scroll", "reverse touchpad scroll direction"),
    ("touchpad_disable_while_typing", "disable touchpad while typing"),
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
    pub touchpad_tap_to_click: Option<bool>,
    pub touchpad_natural_scroll: Option<bool>,
    pub touchpad_disable_while_typing: Option<bool>,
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
            touchpad_tap_to_click: switch(2),
            touchpad_natural_scroll: switch(3),
            touchpad_disable_while_typing: switch(4),
            speed: speed.map(|n| (n - 6) as f32 / 5.0),
            keys: [switch(5), switch(6), switch(7), switch(8)],
        }
    }

    pub fn has_pointer(&self) -> bool {
        self.left_handed.is_some()
            || self.touchpad.is_some()
            || self.touchpad_tap_to_click.is_some()
            || self.touchpad_natural_scroll.is_some()
            || self.touchpad_disable_while_typing.is_some()
            || self.speed.is_some()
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
        let (natural_scroll, dwt, device_node) =
            (atom(NATURAL_SCROLL)?, atom(DISABLE_WHILE_TYPING)?, atom(DEVICE_NODE)?);
        let mut changed = 0;
        for dev in conn.xinput_xi_query_device(XI_ALL_DEVICES)?.reply()?.infos {
            // A device that has just been unplugged only fails its own requests.
            let Some(props) = conn.xinput_xi_list_properties(dev.deviceid).ok().and_then(|c| c.reply().ok()) else {
                continue;
            };
            let has = |p: u32| props.properties.contains(&p);
            let touchpad = (has(device_node)
                && device_node_path(&conn, dev.deviceid, device_node).is_some_and(|p| is_udev_touchpad_node(&p)))
                || has(tapping)
                || has(dwt);
            let byte = |on: Option<bool>| on.map(|on| (u32::from(AtomEnum::INTEGER), 8, vec![u8::from(on)]));
            let of_speed = |v: f32| (float, 32, v.to_ne_bytes().to_vec());
            let jobs = [
                // The same devices the Settings page changes.
                (left, byte(self.left_handed), has(left) && has(speed)),
                (speed, self.speed.map(of_speed), has(speed)),
                (enabled, byte(self.touchpad), touchpad && has(enabled)),
                (tapping, byte(self.touchpad_tap_to_click), touchpad && has(tapping)),
                (natural_scroll, byte(self.touchpad_natural_scroll), touchpad && has(natural_scroll)),
                (dwt, byte(self.touchpad_disable_while_typing), touchpad && has(dwt)),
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

fn device_node_path(conn: &RustConnection, dev: u16, prop: u32) -> Option<String> {
    let rep = conn
        .xinput_xi_get_property(dev, false, prop, u32::from(AtomEnum::STRING), 0, 128)
        .ok()?
        .reply()
        .ok()?;
    let xinput::XIGetPropertyItems::Data8(bytes) = rep.items else {
        return None;
    };
    let slice = bytes.split(|&b| b == 0).next().unwrap_or(&[]);
    let s = std::str::from_utf8(slice).ok()?.trim();
    (!s.is_empty()).then(|| s.to_string())
}

fn udev_data_has_touchpad(udev_data_dir: &Path, major: u32, minor: u32) -> bool {
    let p = udev_data_dir.join(format!("c{major}:{minor}"));
    let Ok(text) = fs::read_to_string(p) else {
        return false;
    };
    text.lines().any(|line| line.trim() == "E:ID_INPUT_TOUCHPAD=1")
}

fn is_udev_touchpad_node(node: &str) -> bool {
    let Ok(meta) = fs::metadata(node) else {
        return false;
    };
    let rdev = meta.rdev();
    let maj = libc::major(rdev);
    let min = libc::minor(rdev);
    udev_data_has_touchpad(Path::new("/run/udev/data"), maj, min)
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

/// Whether a hierarchy event brings a keyboard: a slave keyboard that was added, attached or
/// enabled. A new mouse needs no keyboard layouts (a flapping wireless mouse used to set them
/// again every time).
pub fn keyboard_added(ev: &xinput::HierarchyEvent) -> bool {
    use xinput::{DeviceType, HierarchyMask};
    let fresh = HierarchyMask::SLAVE_ADDED | HierarchyMask::SLAVE_ATTACHED | HierarchyMask::DEVICE_ENABLED;
    ev.infos
        .iter()
        .any(|i| i.type_ == DeviceType::SLAVE_KEYBOARD && u32::from(i.flags) & u32::from(fresh) != 0)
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
    fn touchpad_persistence_keys_and_udev_marker() {
        let p = prefs(json!({
            "touchpad_tap_to_click": "on",
            "touchpad_natural_scroll": "off",
            "touchpad_disable_while_typing": "on"
        }));
        assert!(p.has_pointer());
        assert_eq!(p.touchpad_tap_to_click, Some(true));
        assert_eq!(p.touchpad_natural_scroll, Some(false));
        assert_eq!(p.touchpad_disable_while_typing, Some(true));

        let dir = std::env::temp_dir().join(format!("nfua-session-udev-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("c13:68"), "E:ID_INPUT_MOUSE=1\nE:ID_INPUT_TOUCHPAD=1\n").unwrap();
        fs::write(dir.join("c13:69"), "E:ID_INPUT_MOUSE=1\n").unwrap();
        assert!(udev_data_has_touchpad(&dir, 13, 68));
        assert!(!udev_data_has_touchpad(&dir, 13, 69));
        assert!(!udev_data_has_touchpad(&dir, 13, 99));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mouse_keys_bring_their_acceleration() {
        let both = BoolCtrl::MOUSE_KEYS | BoolCtrl::MOUSE_KEYS_ACCEL;
        assert_eq!(prefs(json!({"a11y_mouse_keys": "on"})).controls(), (both, both));
        let off = (BoolCtrl::MOUSE_KEYS, BoolCtrl::default());
        assert_eq!(prefs(json!({"a11y_mouse_keys": "off"})).controls(), off);
    }

    #[test]
    fn only_a_new_keyboard_sets_the_layouts_again() {
        use xinput::{DeviceType, HierarchyEvent, HierarchyInfo, HierarchyMask};
        let ev = |type_: DeviceType, flags: HierarchyMask| HierarchyEvent {
            response_type: 35,
            extension: 0,
            sequence: 0,
            length: 0,
            event_type: 11,
            deviceid: 0,
            time: 0,
            flags,
            infos: vec![HierarchyInfo { deviceid: 12, attachment: 3, type_, enabled: true, flags }],
        };
        let kbd = DeviceType::SLAVE_KEYBOARD;
        assert!(keyboard_added(&ev(kbd, HierarchyMask::SLAVE_ATTACHED | HierarchyMask::DEVICE_ENABLED)));
        assert!(keyboard_added(&ev(kbd, HierarchyMask::SLAVE_ADDED)));
        assert!(!keyboard_added(&ev(kbd, HierarchyMask::SLAVE_REMOVED)));
        assert!(!keyboard_added(&ev(DeviceType::SLAVE_POINTER, HierarchyMask::DEVICE_ENABLED)), "a mouse");
        assert!(!keyboard_added(&ev(DeviceType::FLOATING_SLAVE, HierarchyMask::SLAVE_ADDED)));
        assert!(device_added(&ev(DeviceType::SLAVE_POINTER, HierarchyMask::SLAVE_ADDED)));
    }
}
