//! Pure-Rust X11 XInput2 raw key watcher, XSync `IDLETIME` idle alarms, and RAII passive
//! brightness-key grabber for the resident power handler.
//!
//! - Uses `x11rb` XInput 2.2 `XI_RawKeyPress` selected ONLY for ACPI button slave devices
//!   ("Power Button" / "Sleep Button", or `$NFUA_POWER_KEY_DEVICES`). Ordinary keyboard typing
//!   never wakes the handler.
//! - Uses XSync `IDLETIME` positive-transition alarms over the same `x11rb` connection
//!   (zero polling, zero `libX11`/`libXext` dependency).
//! - Any passive brightness-key grab (`XF86MonBrightnessUp` / `XF86MonBrightnessDown`) is
//!   owned by [`BrightnessGrabGuard`], whose `Drop` unconditionally calls `ungrab_key` so
//!   leaked X11 grabs are compile-time impossible.

use crate::power;
use std::collections::HashMap;
use std::io::IoSlice;
use std::os::unix::io::{AsRawFd, RawFd};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::ParseError;
use x11rb::protocol::xinput::{self, ConnectionExt as _, DeviceType, EventMask as XiEventMask};
use x11rb::protocol::dpms::ConnectionExt as _;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt as _, EventMask, GrabMode, ModMask, ScreenSaver, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::TryParse;

struct RawReply(Vec<u8>);

impl TryParse for RawReply {
    fn try_parse(value: &[u8]) -> Result<(Self, &[u8]), ParseError> {
        Ok((Self(value.to_vec()), &[]))
    }
}

const XK_POWER_OFF: u32 = 0x1008_ff2a;
const XK_SLEEP: u32 = 0x1008_ff2f;
const XK_SUSPEND: u32 = 0x1008_ffa7;
const XK_HIBERNATE: u32 = 0x1008_ffa8;
const XK_BRIGHTNESS_UP: u32 = 0x1008_ff02;
const XK_BRIGHTNESS_DOWN: u32 = 0x1008_ff03;

const XI_ALL_DEVICES: u16 = 0;

// XSync protocol minor opcodes
const XSYNC_INITIALIZE: u8 = 0;
const XSYNC_LIST_SYSTEM_COUNTERS: u8 = 1;
const XSYNC_QUERY_COUNTER: u8 = 5;
const XSYNC_CREATE_ALARM: u8 = 8;
const XSYNC_DESTROY_ALARM: u8 = 11;
const XSYNC_ALARM_NOTIFY_OFFSET: u8 = 1;

// XSync CreateAlarm value-mask bits
const XSYNC_CA_COUNTER: u32 = 1 << 0;
const XSYNC_CA_VALUE_TYPE: u32 = 1 << 1;
const XSYNC_CA_VALUE: u32 = 1 << 2;
const XSYNC_CA_TEST_TYPE: u32 = 1 << 3;
const XSYNC_CA_DELTA: u32 = 1 << 4;
const XSYNC_CA_EVENTS: u32 = 1 << 5;

#[derive(Debug, Clone)]
pub enum PowerXEvent {
    Key { name: &'static str, device_id: u16 },
    DevicesChanged,
    Brightness { up: bool },
    Alarm { id: u32 },
    /// A property of the root window changed (selected only while idle timers are armed).
    RootProperty { atom: u32 },
}

/// The X server's actual blanking settings (core screen saver + DPMS extension).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlankingState {
    pub saver_timeout: i16,
    pub dpms_enabled: bool,
    pub dpms_standby: u16,
    pub dpms_suspend: u16,
    pub dpms_off: u16,
}

impl BlankingState {
    /// True when the server already runs the policy `apply_all` wants: screen saver off and
    /// DPMS either disabled (`want_dpms_secs == None`) or enabled with only the off timeout.
    pub fn matches(&self, want_dpms_secs: Option<i64>) -> bool {
        if self.saver_timeout != 0 {
            return false;
        }
        match want_dpms_secs {
            None => !self.dpms_enabled,
            Some(secs) => {
                self.dpms_enabled
                    && self.dpms_standby == 0
                    && self.dpms_suspend == 0
                    && i64::from(self.dpms_off) == secs.clamp(0, i64::from(u16::MAX))
            }
        }
    }
}

/// RAII passive grab guard for laptop brightness keys (`XF86MonBrightnessUp` / `Down`).
/// Dropping this guard always releases every grabbed keycode on the root window.
pub struct BrightnessGrabGuard {
    root: Window,
    grabbed: HashMap<u8, bool>, // keycode -> is_up
}

impl BrightnessGrabGuard {
    pub fn empty(root: Window) -> Self {
        Self {
            root,
            grabbed: HashMap::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        !self.grabbed.is_empty()
    }

    pub fn lookup(&self, keycode: u8) -> Option<bool> {
        self.grabbed.get(&keycode).copied()
    }

    pub fn grab_all(
        &mut self,
        conn: &RustConnection,
        keymap: &HashMap<u32, u8>,
    ) -> HashMap<String, String> {
        let mut status = HashMap::new();
        for (sym, name, is_up) in [
            (XK_BRIGHTNESS_UP, "brightness-up", true),
            (XK_BRIGHTNESS_DOWN, "brightness-down", false),
        ] {
            let Some(&code) = keymap.get(&sym) else {
                status.insert(name.into(), "no key".into());
                continue;
            };
            let ok = conn
                .grab_key(
                    false,
                    self.root,
                    ModMask::ANY,
                    code,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )
                .ok()
                .and_then(|c| c.check().ok())
                .is_some();
            if ok {
                self.grabbed.insert(code, is_up);
                status.insert(name.into(), "grabbed".into());
            } else {
                status.insert(name.into(), "taken".into());
            }
        }
        let _ = conn.flush();
        status
    }

    pub fn release(&mut self, conn: &RustConnection) {
        for code in self.grabbed.drain().map(|(k, _)| k) {
            let _ = conn.ungrab_key(code, self.root, ModMask::ANY);
        }
        let _ = conn.flush();
    }
}

pub struct PowerX11 {
    conn: RustConnection,
    root: Window,
    sync_opcode: Option<u8>,
    sync_alarm_event: Option<u8>,
    idle_counter: Option<u32>,
    pub devices: HashMap<u16, String>,
    keycode_to_power: HashMap<u8, &'static str>,
    keysym_to_code: HashMap<u32, u8>,
    pub bright_guard: BrightnessGrabGuard,
    alarms: Vec<u32>,
}

impl Drop for PowerX11 {
    fn drop(&mut self) {
        self.bright_guard.release(&self.conn);
        let ids: Vec<u32> = std::mem::take(&mut self.alarms);
        for id in ids {
            self.destroy_alarm_raw(id);
        }
    }
}

impl PowerX11 {
    pub fn connect() -> Result<Self, String> {
        Self::connect_to(None)
    }

    /// [`connect`](Self::connect) to an explicit display (`None` = `$DISPLAY`).
    pub fn connect_to(display: Option<&str>) -> Result<Self, String> {
        let (conn, screen_num) = RustConnection::connect(display)
            .map_err(|e| format!("cannot open X11 display: {e}"))?;
        let root = conn.setup().roots[screen_num].root;

        // Require XInput 2.2
        conn.xinput_xi_query_version(2, 2)
            .map_err(|e| format!("XInput query failed: {e}"))?
            .reply()
            .map_err(|e| format!("XInput 2.2 unavailable: {e}"))?;

        let (keycode_to_power, keysym_to_code) = build_keymaps(&conn);

        // Optional XSync extension for IDLETIME alarms
        let (sync_opcode, sync_alarm_event, idle_counter) = init_xsync(&conn);

        let mut this = Self {
            conn,
            root,
            sync_opcode,
            sync_alarm_event,
            idle_counter,
            devices: HashMap::new(),
            keycode_to_power,
            keysym_to_code,
            bright_guard: BrightnessGrabGuard::empty(root),
            alarms: Vec::new(),
        };
        this.select_devices();
        Ok(this)
    }

    pub fn raw_fd(&self) -> RawFd {
        self.conn.stream().as_raw_fd()
    }

    pub fn conn(&self) -> &RustConnection {
        &self.conn
    }

    pub fn root(&self) -> Window {
        self.root
    }

    /// Reset the X11 screen saver and DPMS idle timer without injecting fake user input.
    pub fn reset_screen_saver(&self) {
        let _ = self.conn.force_screen_saver(ScreenSaver::RESET);
        let _ = self.conn.flush();
    }

    /// Select (or stop selecting) root `PropertyNotify` on this connection only. Selected while
    /// idle timers are armed so a fullscreen switch is seen at once, without any polling.
    pub fn select_root_properties(&self, on: bool) {
        let mask = if on {
            EventMask::PROPERTY_CHANGE
        } else {
            EventMask::NO_EVENT
        };
        let _ = self
            .conn
            .change_window_attributes(self.root, &ChangeWindowAttributesAux::new().event_mask(mask));
        let _ = self.conn.flush();
    }

    /// Read the server's real screen-saver and DPMS settings (`None` without the DPMS extension
    /// or on a lost connection).
    pub fn blanking_state(&self) -> Option<BlankingState> {
        let ss = self.conn.get_screen_saver().ok()?.reply().ok()?;
        let info = self.conn.dpms_info().ok()?.reply().ok()?;
        let t = self.conn.dpms_get_timeouts().ok()?.reply().ok()?;
        Some(BlankingState {
            saver_timeout: ss.timeout as i16,
            dpms_enabled: info.state,
            dpms_standby: t.standby_timeout,
            dpms_suspend: t.suspend_timeout,
            dpms_off: t.off_timeout,
        })
    }

    /// Arm a one-shot "user is back" alarm: `IDLETIME` negative transition through 1 ms, i.e.
    /// the first real input after a forced display-off. Replaces `old`; returns the new id (0
    /// without XSync).
    pub fn set_wake_alarm(&mut self, old: u32) -> u32 {
        if old != 0 {
            self.destroy_alarm_raw(old);
            self.alarms.retain(|&a| a != old);
        }
        let (Some(op), Some(counter)) = (self.sync_opcode, self.idle_counter) else {
            return 0;
        };
        let Ok(alarm_id) = self.conn.generate_id() else {
            return 0;
        };
        if create_xsync_alarm_with(&self.conn, op, alarm_id, counter, 1, XSYNC_NEGATIVE_TRANSITION) {
            self.alarms.push(alarm_id);
            let _ = self.conn.flush();
            alarm_id
        } else {
            0
        }
    }

    /// Destroy one alarm created by [`Self::set_alarm`] / [`Self::set_wake_alarm`].
    pub fn clear_alarm(&mut self, id: u32) {
        if id != 0 {
            self.destroy_alarm_raw(id);
            self.alarms.retain(|&a| a != id);
            let _ = self.conn.flush();
        }
    }

    pub fn select_devices(&mut self) {
        let pats = device_patterns();
        let mut matched = HashMap::new();
        if let Ok(cookie) = self.conn.xinput_xi_query_device(XI_ALL_DEVICES) {
            if let Ok(reply) = cookie.reply() {
                for dev in reply.infos {
                    if matches!(
                        dev.type_,
                        DeviceType::SLAVE_KEYBOARD | DeviceType::FLOATING_SLAVE
                    ) {
                        let name = String::from_utf8_lossy(&dev.name).into_owned();
                        let low = name.to_ascii_lowercase();
                        if pats.iter().any(|p| low.contains(p)) {
                            matched.insert(dev.deviceid, name);
                        }
                    }
                }
            }
        }
        self.devices = matched;

        let mut masks = Vec::new();
        // HierarchyChanged on all devices
        masks.push(XiEventMask {
            deviceid: XI_ALL_DEVICES,
            mask: vec![xinput::XIEventMask::HIERARCHY],
        });
        let mut dev_ids: Vec<u16> = self.devices.keys().copied().collect();
        dev_ids.sort_unstable();
        for dev in dev_ids {
            masks.push(XiEventMask {
                deviceid: dev,
                mask: vec![xinput::XIEventMask::RAW_KEY_PRESS],
            });
        }
        let _ = self.conn.xinput_xi_select_events(self.root, &masks);
        let _ = self.conn.flush();
    }

    pub fn grab_brightness(&mut self) -> HashMap<String, String> {
        self.bright_guard.grab_all(&self.conn, &self.keysym_to_code)
    }

    pub fn ungrab_brightness(&mut self) {
        self.bright_guard.release(&self.conn);
    }

    /// Create or replace an XSync `IDLETIME` positive-transition alarm.
    /// `seconds == 0.0` destroys `old` and returns `0`.
    pub fn set_alarm(&mut self, seconds: f64, old: u32, from_now: bool) -> u32 {
        if old != 0 {
            self.destroy_alarm_raw(old);
            self.alarms.retain(|&a| a != old);
        }
        if seconds <= 0.0 {
            let _ = self.conn.flush();
            return 0;
        }
        let (Some(op), Some(counter)) = (self.sync_opcode, self.idle_counter) else {
            return 0;
        };
        let mut ms = (seconds * 1000.0).round().max(1.0) as i64;
        if from_now {
            if let Some(idle_ms) = query_xsync_counter(&self.conn, op, counter) {
                if idle_ms >= ms {
                    ms += idle_ms;
                }
            }
        }
        let Ok(alarm_id) = self.conn.generate_id() else {
            return 0;
        };
        if create_xsync_alarm(&self.conn, op, alarm_id, counter, ms) {
            self.alarms.push(alarm_id);
            let _ = self.conn.flush();
            alarm_id
        } else {
            0
        }
    }

    fn destroy_alarm_raw(&self, alarm_id: u32) {
        let Some(op) = self.sync_opcode else {
            return;
        };
        let mut req = [0u8; 8];
        req[0] = op;
        req[1] = XSYNC_DESTROY_ALARM;
        req[2..4].copy_from_slice(&2u16.to_ne_bytes());
        req[4..8].copy_from_slice(&alarm_id.to_ne_bytes());
        let bufs = [IoSlice::new(&req)];
        let _ = self.conn.send_request_without_reply(&bufs, Vec::new());
    }

    /// Drain all queued X11 events. Returns `Err(())` if the X connection was lost.
    pub fn drain_events(&mut self) -> Result<Vec<PowerXEvent>, ()> {
        let mut out = Vec::new();
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(ev)) => self.translate_event(ev, &mut out),
                Ok(None) => break,
                Err(_) => return Err(()),
            }
        }
        Ok(out)
    }

    fn translate_event(&self, ev: Event, out: &mut Vec<PowerXEvent>) {
        match ev {
            Event::XinputRawKeyPress(raw) => {
                if self.devices.contains_key(&raw.deviceid)
                    || self.devices.contains_key(&raw.sourceid)
                {
                    let code = (raw.detail & 0xff) as u8;
                    if let Some(&name) = self.keycode_to_power.get(&code) {
                        let dev = if raw.sourceid != 0 {
                            raw.sourceid
                        } else {
                            raw.deviceid
                        };
                        out.push(PowerXEvent::Key {
                            name,
                            device_id: dev,
                        });
                    }
                }
            }
            Event::XinputHierarchy(_) => {
                out.push(PowerXEvent::DevicesChanged);
            }
            Event::KeyPress(kp) => {
                if let Some(up) = self.bright_guard.lookup(kp.detail) {
                    out.push(PowerXEvent::Brightness { up });
                }
            }
            Event::PropertyNotify(pn) if pn.window == self.root => {
                out.push(PowerXEvent::RootProperty { atom: pn.atom });
            }
            Event::SyncAlarmNotify(an) => {
                out.push(PowerXEvent::Alarm { id: an.alarm });
            }
            // Raw fallback, should SYNC ever be missing from this connection's extension cache.
            Event::Unknown(raw) => {
                if let Some(alarm_ev) = self.sync_alarm_event {
                    if let Some(id) = parse_xsync_alarm_notify(&raw, alarm_ev) {
                        out.push(PowerXEvent::Alarm { id });
                    }
                }
            }
            _ => {}
        }
    }
}

fn device_patterns() -> Vec<String> {
    if let Some(raw) = power::power_env("KEY_DEVICES") {
        let pats: Vec<String> = raw
            .split(',')
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .collect();
        if !pats.is_empty() {
            return pats;
        }
    }
    vec!["power button".into(), "sleep button".into()]
}

fn build_keymaps(conn: &RustConnection) -> (HashMap<u8, &'static str>, HashMap<u32, u8>) {
    let mut code_to_power = HashMap::new();
    let mut sym_to_code = HashMap::new();
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    if let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) {
        if let Ok(reply) = cookie.reply() {
            let per = reply.keysyms_per_keycode as usize;
            if per > 0 {
                for idx in 0..count as usize {
                    let kc = min_kc.wrapping_add(idx as u8);
                    // A short (malformed) reply must not panic the power-button handler.
                    let Some(row) = reply.keysyms.get(idx * per..(idx + 1) * per) else {
                        break;
                    };
                    for &sym in row {
                        if sym == 0 {
                            continue;
                        }
                        sym_to_code.entry(sym).or_insert(kc);
                        let p_name = match sym {
                            XK_POWER_OFF => Some("power"),
                            XK_SLEEP | XK_SUSPEND => Some("sleep"),
                            XK_HIBERNATE => Some("hibernate"),
                            _ => None,
                        };
                        if let Some(n) = p_name {
                            code_to_power.entry(kc).or_insert(n);
                        }
                    }
                }
            }
        }
    }
    (code_to_power, sym_to_code)
}

fn init_xsync(conn: &RustConnection) -> (Option<u8>, Option<u8>, Option<u32>) {
    // Through x11rb's extension cache, not a bare QueryExtension: once SYNC is cached its
    // AlarmNotify parses as typed `Event::SyncAlarmNotify` on this connection, instead of
    // depending on which cached extension happens to sit at the nearest lower event base.
    let Some(ext) = conn.extension_information("SYNC").ok().flatten() else {
        return (None, None, None);
    };
    let op = ext.major_opcode;
    let alarm_ev = ext.first_event.wrapping_add(XSYNC_ALARM_NOTIFY_OFFSET);

    // XSync Initialize (3.1)
    let mut init_req = [0u8; 8];
    init_req[0] = op;
    init_req[1] = XSYNC_INITIALIZE;
    init_req[2..4].copy_from_slice(&2u16.to_ne_bytes());
    init_req[4] = 3;
    init_req[5] = 1;
    let bufs = [IoSlice::new(&init_req)];
    let Ok(cookie) = conn.send_request_with_reply::<RawReply>(&bufs, Vec::new()) else {
        return (None, None, None);
    };
    if cookie.reply().is_err() {
        return (None, None, None);
    }

    // XSync ListSystemCounters
    let mut list_req = [0u8; 4];
    list_req[0] = op;
    list_req[1] = XSYNC_LIST_SYSTEM_COUNTERS;
    list_req[2..4].copy_from_slice(&1u16.to_ne_bytes());
    let bufs = [IoSlice::new(&list_req)];
    let Ok(cookie) = conn.send_request_with_reply::<RawReply>(&bufs, Vec::new()) else {
        return (Some(op), Some(alarm_ev), None);
    };
    let Ok(RawReply(rep)) = cookie.reply() else {
        return (Some(op), Some(alarm_ev), None);
    };
    if rep.len() < 32 {
        return (Some(op), Some(alarm_ev), None);
    }
    let count = u32::from_ne_bytes([rep[8], rep[9], rep[10], rep[11]]) as usize;
    let mut off = 32usize;
    let mut idle_counter = None;
    for _ in 0..count {
        if off + 14 > rep.len() {
            break;
        }
        let counter = u32::from_ne_bytes([rep[off], rep[off + 1], rep[off + 2], rep[off + 3]]);
        let name_len = u16::from_ne_bytes([rep[off + 12], rep[off + 13]]) as usize;
        let name_start = off + 14;
        let name_end = name_start + name_len;
        if name_end > rep.len() {
            break;
        }
        if &rep[name_start..name_end] == b"IDLETIME" {
            idle_counter = Some(counter);
            break;
        }
        let padded = (14 + name_len + 3) & !3;
        off += padded;
    }
    (Some(op), Some(alarm_ev), idle_counter)
}

fn query_xsync_counter(conn: &RustConnection, op: u8, counter: u32) -> Option<i64> {
    let mut req = [0u8; 8];
    req[0] = op;
    req[1] = XSYNC_QUERY_COUNTER;
    req[2..4].copy_from_slice(&2u16.to_ne_bytes());
    req[4..8].copy_from_slice(&counter.to_ne_bytes());
    let bufs = [IoSlice::new(&req)];
    let RawReply(rep) = conn
        .send_request_with_reply::<RawReply>(&bufs, Vec::new())
        .ok()?
        .reply()
        .ok()?;
    if rep.len() < 16 {
        return None;
    }
    let hi = i32::from_ne_bytes([rep[8], rep[9], rep[10], rep[11]]) as i64;
    let lo = u32::from_ne_bytes([rep[12], rep[13], rep[14], rep[15]]) as i64;
    Some((hi << 32) | lo)
}

/// XSync alarm test types.
const XSYNC_POSITIVE_TRANSITION: u32 = 0;
const XSYNC_NEGATIVE_TRANSITION: u32 = 1;

fn create_xsync_alarm(
    conn: &RustConnection,
    op: u8,
    alarm_id: u32,
    counter: u32,
    wait_ms: i64,
) -> bool {
    create_xsync_alarm_with(conn, op, alarm_id, counter, wait_ms, XSYNC_POSITIVE_TRANSITION)
}

fn create_xsync_alarm_with(
    conn: &RustConnection,
    op: u8,
    alarm_id: u32,
    counter: u32,
    wait_ms: i64,
    test_type: u32,
) -> bool {
    let mask = XSYNC_CA_COUNTER
        | XSYNC_CA_VALUE_TYPE
        | XSYNC_CA_VALUE
        | XSYNC_CA_TEST_TYPE
        | XSYNC_CA_DELTA
        | XSYNC_CA_EVENTS;
    // Header (4) + id (4) + mask (4) + 8 u32 values (32) = 44 bytes = 11 4-byte words
    let mut req = [0u8; 44];
    req[0] = op;
    req[1] = XSYNC_CREATE_ALARM;
    req[2..4].copy_from_slice(&11u16.to_ne_bytes());
    req[4..8].copy_from_slice(&alarm_id.to_ne_bytes());
    req[8..12].copy_from_slice(&mask.to_ne_bytes());
    // counter
    req[12..16].copy_from_slice(&counter.to_ne_bytes());
    // value_type = Absolute (0)
    req[16..20].copy_from_slice(&0u32.to_ne_bytes());
    // wait_value hi, lo
    let hi = (wait_ms >> 32) as i32;
    let lo = (wait_ms & 0xffff_ffff) as u32;
    req[20..24].copy_from_slice(&hi.to_ne_bytes());
    req[24..28].copy_from_slice(&lo.to_ne_bytes());
    // test_type
    req[28..32].copy_from_slice(&test_type.to_ne_bytes());
    // delta hi, lo = (0, 0)
    req[32..36].copy_from_slice(&0i32.to_ne_bytes());
    req[36..40].copy_from_slice(&0u32.to_ne_bytes());
    // events = 1 (true)
    req[40..44].copy_from_slice(&1u32.to_ne_bytes());
    let bufs = [IoSlice::new(&req)];
    conn.send_request_without_reply(&bufs, Vec::new()).is_ok()
}

/// Extract the `XSyncAlarm` ID from a raw XSync `AlarmNotify` wire event (`raw[4..8]`).
pub fn parse_xsync_alarm_notify(raw: &[u8], alarm_ev: u8) -> Option<u32> {
    if raw.len() < 8 || (raw[0] & 0x7f) != alarm_ev {
        return None;
    }
    Some(u32::from_ne_bytes([raw[4], raw[5], raw[6], raw[7]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live: an IDLETIME alarm on a private `Xvfb :250..:254` must come back from
    /// `drain_events` as `PowerXEvent::Alarm` with the id `set_alarm` returned (this is what
    /// drives idle display-off, sleep and the display-back-on wake). Xvfb is torn down on drop.
    #[test]
    fn idle_alarm_fires_live_xvfb() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        struct Xvfb(std::process::Child);
        impl Drop for Xvfb {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let Some((xvfb, display)) = (250..=254).find_map(|d| {
            let sock = format!("/tmp/.X11-unix/X{d}");
            if std::path::Path::new(&format!("/tmp/.X{d}-lock")).exists()
                || std::path::Path::new(&sock).exists()
            {
                return None;
            }
            let ch = Command::new("Xvfb")
                .args([&format!(":{d}"), "-screen", "0", "640x480x24", "-noreset"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let g = Xvfb(ch);
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                if std::path::Path::new(&sock).exists() {
                    return Some((g, format!(":{d}")));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            None
        }) else {
            eprintln!("no Xvfb display free in :250..:254; skipping");
            return;
        };
        let mut x = PowerX11::connect_to(Some(&display)).expect("connect Xvfb");
        assert!(x.sync_alarm_event.is_some() && x.idle_counter.is_some(), "Xvfb has SYNC IDLETIME");
        let id = x.set_alarm(0.3, 0, true);
        assert_ne!(id, 0, "set_alarm created no alarm");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut fired = false;
        while !fired && Instant::now() < deadline {
            let evs = x.drain_events().expect("X connection");
            fired = evs.iter().any(|e| matches!(e, PowerXEvent::Alarm { id: got } if *got == id));
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(x);
        drop(xvfb);
        assert!(fired, "IDLETIME alarm {id:#x} never reached drain_events");
    }

    #[test]
    fn xsync_alarm_notify_reads_alarm_id_from_bytes_4_to_8() {
        let alarm_ev = 92u8;
        let expected_id = 0x0140_0007u32;
        let mut raw = [0u8; 32];
        raw[0] = alarm_ev;
        raw[1] = 1; // XSyncAlarmNotify
        raw[4..8].copy_from_slice(&expected_id.to_ne_bytes());
        // Put non-matching counter_value_hi in bytes 8..12 to prove we do not read 8..12.
        raw[8..12].copy_from_slice(&0xDEAD_BEEFu32.to_ne_bytes());
        assert_eq!(parse_xsync_alarm_notify(&raw, alarm_ev), Some(expected_id));

        // SendEvent bit (0x80) should still match
        raw[0] = alarm_ev | 0x80;
        assert_eq!(parse_xsync_alarm_notify(&raw, alarm_ev), Some(expected_id));

        // Wrong event code or truncated event rejected
        raw[0] = alarm_ev + 1;
        assert_eq!(parse_xsync_alarm_notify(&raw, alarm_ev), None);
        assert_eq!(parse_xsync_alarm_notify(&[alarm_ev, 1, 0, 0, 1, 2, 3], alarm_ev), None);
    }
}
