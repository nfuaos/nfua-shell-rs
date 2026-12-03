//! Hotkeys that also work while a fullscreen program holds the whole keyboard.
//!
//! No passive grab fires then, but raw XInput2 events still reach the root window. A press that also
//! arrives as an ordinary key event is dropped here, so every press counts exactly once.

use std::collections::VecDeque;

use x11rb::protocol::xinput::{self, XIEventMask};
use x11rb::protocol::xproto::{ConnectionExt as _, KeyPressEvent, Window, KEY_PRESS_EVENT};
use x11rb::rust_connection::RustConnection;

const XI_ALL_MASTER_DEVICES: u16 = 1;

#[derive(Debug, Default)]
pub struct RawKeys {
    watching: bool,
    /// Raw presses whose ordinary event may still be queued behind them.
    waiting: VecDeque<KeyPressEvent>,
    /// Keycode and time of the last press handed out by [`Self::take`].
    taken: Option<(u8, u32)>,
}

impl RawKeys {
    /// Start or stop watching raw key presses. Nothing is watched without a hotkey that needs it.
    pub fn watch(&mut self, conn: &RustConnection, root: Window, on: bool) {
        if on == self.watching {
            return;
        }
        // Before XInput 2.1 grabs hide raw events too.
        let version = xinput::xi_query_version(conn, 2, 2).ok().and_then(|c| c.reply().ok());
        if version.is_none_or(|v| (v.major_version, v.minor_version) < (2, 1)) {
            return;
        }
        let mask = if on { XIEventMask::RAW_KEY_PRESS } else { XIEventMask::default() };
        let mask = xinput::EventMask { deviceid: XI_ALL_MASTER_DEVICES, mask: vec![mask] };
        if xinput::xi_select_events(conn, root, &[mask]).is_ok_and(|c| c.check().is_ok()) {
            self.watching = on;
        }
    }

    pub fn watching(&self) -> bool {
        self.watching
    }

    /// Remember a raw press with the modifiers held now.
    ///
    /// The server queues both events of one press together, so this round trip also guarantees that
    /// the ordinary one, if there is any, has arrived before the event queue runs dry.
    pub fn press(&mut self, conn: &RustConnection, root: Window, detail: u8, time: u32) {
        let Some(p) = conn.query_pointer(root).ok().and_then(|c| c.reply().ok()) else { return };
        self.waiting.push_back(KeyPressEvent {
            response_type: KEY_PRESS_EVENT,
            detail,
            sequence: 0,
            time,
            root,
            event: root,
            child: p.child,
            root_x: p.root_x,
            root_y: p.root_y,
            event_x: p.root_x,
            event_y: p.root_y,
            state: p.mask,
            same_screen: true,
        });
    }

    /// An ordinary press arrived. `false` when it was handled as a raw one before: a frozen keyboard
    /// delivers it late.
    pub fn ordinary(&mut self, code: u8, time: u32) -> bool {
        self.waiting.retain(|k| (k.detail, k.time) != (code, time));
        self.taken != Some((code, time))
    }

    /// The next raw press nobody else delivered. Only for when the event queue is empty.
    pub fn take(&mut self) -> Option<KeyPressEvent> {
        let k = self.waiting.pop_front()?;
        self.taken = Some((k.detail, k.time));
        Some(k)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_press_counts_once() {
        let key = |detail, time| KeyPressEvent {
            response_type: KEY_PRESS_EVENT,
            detail,
            sequence: 0,
            time,
            root: 1,
            event: 1,
            child: 0,
            root_x: 0,
            root_y: 0,
            event_x: 0,
            event_y: 0,
            state: 8u16.into(),
            same_screen: true,
        };
        let mut raw = RawKeys { waiting: [key(23, 100), key(23, 180), key(9, 180)].into(), ..RawKeys::default() };
        assert!(raw.ordinary(23, 180), "the ordinary event wins");
        assert_eq!(raw.take().map(|k| (k.detail, k.time)), Some((23, 100)));
        assert!(!raw.ordinary(23, 100), "delivered late: already handled");
        assert!(raw.ordinary(23, 260), "the next press is a new one");
        assert_eq!(raw.take().map(|k| (k.detail, k.time)), Some((9, 180)));
        assert!(raw.take().is_none());
    }
}
