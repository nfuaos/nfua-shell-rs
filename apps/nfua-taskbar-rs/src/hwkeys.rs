//! Hardware-key passthrough while a taskbar flyout holds keyboard focus/grab (`hwkeys.py` parity).
//!
//! Recognized keys:
//! - `XF86AudioRaiseVolume`, `XF86AudioLowerVolume`, `XF86AudioMute`, `XF86AudioMicMute`
//! - `XF86AudioPlay`, `XF86AudioPause`, `XF86AudioNext`, `XF86AudioPrev`, `XF86AudioStop`
//! - `XF86MonBrightnessUp`, `XF86MonBrightnessDown`
//! - `XF86KbdBrightnessUp`, `XF86KbdBrightnessDown`, `XF86KbdLightOnOff`
//! - `XF86RFKill`, `XF86WLAN`, `XF86Bluetooth`
//! - `XF86TouchpadToggle`, `XF86TouchpadOn`, `XF86TouchpadOff`
//!
//! Volume keys are handled directly by the taskbar (keeping the flyout open so the slider
//! tracks live); other hardware keys dismiss the flyout, sync X11, and replay the keycode
//! via XTest once the physical key is released so the normal desktop handler (e.g. Xfce
//! shortcut / `nfua-osd` / `nfua-power` / media player) receives it cleanly.

use std::thread;
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

pub const XK_XF86_MON_BRIGHTNESS_UP: u32 = 0x1008_FF02;
pub const XK_XF86_MON_BRIGHTNESS_DOWN: u32 = 0x1008_FF03;
pub const XK_XF86_KBD_LIGHT_ON_OFF: u32 = 0x1008_FF04;
pub const XK_XF86_KBD_BRIGHTNESS_UP: u32 = 0x1008_FF05;
pub const XK_XF86_KBD_BRIGHTNESS_DOWN: u32 = 0x1008_FF06;

pub const XK_XF86_AUDIO_LOWER_VOLUME: u32 = 0x1008_FF11;
pub const XK_XF86_AUDIO_MUTE: u32 = 0x1008_FF12;
pub const XK_XF86_AUDIO_RAISE_VOLUME: u32 = 0x1008_FF13;
pub const XK_XF86_AUDIO_PLAY: u32 = 0x1008_FF14;
pub const XK_XF86_AUDIO_STOP: u32 = 0x1008_FF15;
pub const XK_XF86_AUDIO_PREV: u32 = 0x1008_FF16;
pub const XK_XF86_AUDIO_NEXT: u32 = 0x1008_FF17;
pub const XK_XF86_AUDIO_PAUSE: u32 = 0x1008_FF31;
pub const XK_XF86_AUDIO_MIC_MUTE: u32 = 0x1008_FFB2;

pub const XK_XF86_BLUETOOTH: u32 = 0x1008_FF94;
pub const XK_XF86_WLAN: u32 = 0x1008_FF95;
pub const XK_XF86_TOUCHPAD_TOGGLE: u32 = 0x1008_FFA9;
pub const XK_XF86_TOUCHPAD_ON: u32 = 0x1008_FFB0;
pub const XK_XF86_TOUCHPAD_OFF: u32 = 0x1008_FFB1;
pub const XK_XF86_RFKILL: u32 = 0x1008_FFB5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareKeyAction {
    VolumeUp,
    VolumeDown,
    VolumeMute,
    Replay,
}

/// Classify a keysym as a hardware media / brightness / radio key.
pub fn classify_hardware_keysym(keysym: u32) -> Option<HardwareKeyAction> {
    match keysym {
        XK_XF86_AUDIO_RAISE_VOLUME => Some(HardwareKeyAction::VolumeUp),
        XK_XF86_AUDIO_LOWER_VOLUME => Some(HardwareKeyAction::VolumeDown),
        XK_XF86_AUDIO_MUTE => Some(HardwareKeyAction::VolumeMute),
        XK_XF86_MON_BRIGHTNESS_UP
        | XK_XF86_MON_BRIGHTNESS_DOWN
        | XK_XF86_KBD_LIGHT_ON_OFF
        | XK_XF86_KBD_BRIGHTNESS_UP
        | XK_XF86_KBD_BRIGHTNESS_DOWN
        | XK_XF86_AUDIO_PLAY
        | XK_XF86_AUDIO_STOP
        | XK_XF86_AUDIO_PREV
        | XK_XF86_AUDIO_NEXT
        | XK_XF86_AUDIO_PAUSE
        | XK_XF86_AUDIO_MIC_MUTE
        | XK_XF86_BLUETOOTH
        | XK_XF86_WLAN
        | XK_XF86_TOUCHPAD_TOGGLE
        | XK_XF86_TOUCHPAD_ON
        | XK_XF86_TOUCHPAD_OFF
        | XK_XF86_RFKILL => Some(HardwareKeyAction::Replay),
        _ => None,
    }
}

#[allow(dead_code)]
pub fn is_hardware_keysym(keysym: u32) -> bool {
    classify_hardware_keysym(keysym).is_some()
}

/// Look up the primary keysym for `keycode` from the X server's keyboard mapping.
pub fn keysym_for_keycode(conn: &RustConnection, keycode: u8) -> u32 {
    conn.get_keyboard_mapping(keycode, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|rep| rep.keysyms.first().copied())
        .unwrap_or(0)
}

/// Replay `keycode` via XTest on a fresh X11 connection once the physical key is released
/// (up to 1500ms wait), matching `hwkeys.py`'s `_replay()`.
pub fn replay_keycode_async(keycode: u8) {
    let _ = thread::Builder::new()
        .name("hwkeys-replay".into())
        .spawn(move || {
            let Ok((conn, _)) = RustConnection::connect(None) else {
                return;
            };
            let byte_idx = (keycode / 8) as usize;
            let bit_mask = 1u8 << (keycode % 8);
            for _ in 0..150 {
                let still_down = conn
                    .query_keymap()
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| (r.keys[byte_idx] & bit_mask) != 0)
                    .unwrap_or(false);
                if !still_down {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, keycode, 0, x11rb::NONE, 0, 0, 0);
            let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, keycode, 0, x11rb::NONE, 0, 0, 0);
            let _ = conn.flush();
        });
}
