//! Keys that a fullscreen program keeps for itself.
//!
//! Games can hold the whole keyboard, and then no passive grab ever fires. Raw XInput2 events still
//! reach the root window. A press that also arrives as an ordinary key event is dropped here, so
//! everything behind [`RawKeys::next_event`] sees each press exactly once.

use std::collections::VecDeque;
use x11rb::connection::Connection;
use x11rb::errors::ConnectionError;
use x11rb::protocol::xinput::{self, XIEventMask};
use x11rb::protocol::xproto::{ConnectionExt as _, KeyPressEvent, Window, KEY_PRESS_EVENT};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const XI_ALL_MASTER_DEVICES: u16 = 1;

#[derive(Debug, Default)]
pub struct RawKeys {
    /// Raw presses whose ordinary event may still be queued behind them.
    waiting: VecDeque<KeyPressEvent>,
    /// The event returned last was one of them.
    from_raw: bool,
}

impl RawKeys {
    /// Watch raw key presses. `false`: the server is too old (before XInput 2.1 grabs hide them).
    pub fn watch(conn: &RustConnection, root: Window) -> bool {
        let version = xinput::xi_query_version(conn, 2, 2).ok().and_then(|c| c.reply().ok());
        if version.is_none_or(|v| (v.major_version, v.minor_version) < (2, 1)) {
            return false;
        }
        let mask = xinput::EventMask {
            deviceid: XI_ALL_MASTER_DEVICES,
            mask: vec![XIEventMask::RAW_KEY_PRESS],
        };
        xinput::xi_select_events(conn, root, &[mask]).is_ok_and(|c| c.check().is_ok())
    }

    /// Remember a raw press when the modifiers held with it are `wanted`.
    ///
    /// The server queues both events of one press together, so this round trip also guarantees that
    /// the ordinary one, if there is any, has arrived before [`Self::next_event`] runs dry.
    pub fn press(&mut self, conn: &RustConnection, root: Window, code: u32, time: u32, wanted: impl Fn(u16) -> bool) {
        let Ok(detail) = u8::try_from(code) else { return };
        let Some(p) = conn.query_pointer(root).ok().and_then(|c| c.reply().ok()) else { return };
        if !wanted(p.mask.into()) {
            return;
        }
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

    /// Whether the event returned last was a press only seen as a raw event.
    pub fn from_raw(&self) -> bool {
        self.from_raw
    }

    fn seen(&mut self, code: u8, time: u32) {
        self.waiting.retain(|k| (k.detail, k.time) != (code, time));
    }

    /// Next event; raw presses nobody else delivered come last, as ordinary key presses.
    pub fn next_event(&mut self, conn: &RustConnection) -> Result<Option<Event>, ConnectionError> {
        let ev = conn.poll_for_event()?;
        self.from_raw = ev.is_none() && !self.waiting.is_empty();
        if let Some(Event::KeyPress(k)) = &ev {
            self.seen(k.detail, k.time);
        }
        Ok(ev.or_else(|| self.waiting.pop_front().map(Event::KeyPress)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_that_arrived_normally_is_not_repeated() {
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
        let mut raw = RawKeys { waiting: [key(23, 100), key(23, 180), key(9, 180)].into(), from_raw: false };
        raw.seen(23, 180);
        let left: Vec<_> = raw.waiting.iter().map(|k| (k.detail, k.time)).collect();
        assert_eq!(left, [(23, 100), (9, 180)]);
    }
}
