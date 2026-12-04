//! Native `zbus` D-Bus services for `nfua-actioncenter-rs`:
//! 1. `org.freedesktop.Notifications` (`/org/freedesktop/Notifications`)
//!    - `Notify`, `CloseNotification`, `GetCapabilities`, `GetServerInformation`, `Inhibit`, `UnInhibit`
//!    - Emits `ActionInvoked(u, s)` & `NotificationClosed(u, u)` directly from the owning connection!
//! 2. `io.github.nfuaos.ActionCenter1` (`/io/github/nfuaos/ActionCenter1`)
//!    and legacy `net.local.ActionCenter` (`/ActionCenter`)
//!    - Properties `Unseen`, `Total`, `FocusAssist`, `Visible`, `FocusAssistHolds`
//!    - Methods `Toggle`, `Show`, `Hide`, `ToggleFocusAssist`, `SetFocusAssist`,
//!      `HoldFocusAssist`, `ReleaseFocusAssist`.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use zbus::blocking::Connection as DbusConnection;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Structure, Value as ZValue};

pub const NOTIF_SERVICE: &str = "org.freedesktop.Notifications";
pub const NOTIF_PATH: &str = "/org/freedesktop/Notifications";
pub const NOTIF_IFACE: &str = "org.freedesktop.Notifications";

pub const AC_NEW_SERVICE: &str = "io.github.nfuaos.ActionCenter1";
pub const AC_NEW_PATH: &str = "/io/github/nfuaos/ActionCenter1";
pub const AC_OLD_SERVICE: &str = "net.local.ActionCenter";
pub const AC_OLD_PATH: &str = "/ActionCenter";

#[derive(Debug, Clone)]
pub struct IncomingNotification {
    pub nid: u32,
    pub replaces_id: u32,
    pub owner: String,
    pub app_name: String,
    pub app_icon: String,
    pub desktop_entry: String,
    pub summary: String,
    pub body: String,
    pub actions: Vec<(String, String)>,
    pub urgency: u8,
    pub transient: bool,
    pub resident: bool,
    pub sender_pid: u32,
    pub value: Option<i32>,
    pub image_path: String,
    pub image_data: Option<RawImageData>,
    pub expire_timeout: i32,
}

#[derive(Debug, Clone)]
pub struct RawImageData {
    pub width: u32,
    pub height: u32,
    pub rowstride: u32,
    pub has_alpha: bool,
    pub channels: i32,
    pub data: Vec<u8>,
}

pub enum DbusToMain {
    Notify(IncomingNotification),
    CloseByApp(u32),
    InhibitChanged(bool),
    AcToggle,
    AcShow,
    AcHide,
    AcToggleDnd,
    AcSetDnd(bool),
    AcHoldsChanged(Vec<String>),
}

pub enum MainToDbus {
    EmitActionInvoked { nid: u32, action_key: String },
    EmitNotificationClosed { nid: u32, reason: u32 },
    UpdateProps {
        unseen: i32,
        total: i32,
        focus_assist: bool,
        visible: bool,
    },
}

pub struct SharedQueue {
    events: Mutex<VecDeque<DbusToMain>>,
    wake_fd: libc::c_int,
    next_id: AtomicU32,
    next_cookie: AtomicU32,
    inhibits: Mutex<HashMap<u32, String>>,
    holds: Mutex<HashMap<u32, String>>,
    owner: Mutex<String>,
    props: Mutex<AcProps>,
}

#[derive(Debug, Clone, Default)]
struct AcProps {
    unseen: i32,
    total: i32,
    focus_assist: bool,
    visible: bool,
}

impl SharedQueue {
    pub fn new(wake_fd: libc::c_int) -> Self {
        Self {
            events: Mutex::new(VecDeque::new()),
            wake_fd,
            next_id: AtomicU32::new(1),
            next_cookie: AtomicU32::new(1),
            inhibits: Mutex::new(HashMap::new()),
            holds: Mutex::new(HashMap::new()),
            owner: Mutex::new(String::new()),
            props: Mutex::new(AcProps::default()),
        }
    }

    pub fn push(&self, ev: DbusToMain) {
        if let Ok(mut q) = self.events.lock() {
            q.push_back(ev);
        }
        let b = [1u8];
        unsafe {
            libc::write(self.wake_fd, b.as_ptr().cast(), 1);
        }
    }

    pub fn drain(&self) -> Vec<DbusToMain> {
        let mut out = Vec::new();
        if let Ok(mut q) = self.events.lock() {
            while let Some(ev) = q.pop_front() {
                out.push(ev);
            }
        }
        out
    }

    pub fn owner_name(&self) -> String {
        self.owner.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn inhibited(&self) -> bool {
        self.inhibits.lock().map(|m| !m.is_empty()).unwrap_or(false)
    }

    pub fn hold_names(&self) -> Vec<String> {
        let Ok(m) = self.holds.lock() else {
            return Vec::new();
        };
        let mut pairs: Vec<(u32, String)> = m.iter().map(|(&k, v)| (k, v.clone())).collect();
        pairs.sort_by_key(|(k, _)| *k);
        pairs.into_iter().map(|(_, v)| v).collect()
    }
}

fn hint_str(hints: &HashMap<String, OwnedValue>, key: &str) -> String {
    hints
        .get(key)
        .and_then(|v| <&str>::try_from(v).ok().map(String::from))
        .unwrap_or_default()
}

fn hint_bool(hints: &HashMap<String, OwnedValue>, key: &str) -> bool {
    let Some(v) = hints.get(key) else {
        return false;
    };
    if let Ok(b) = bool::try_from(v) {
        return b;
    }
    if let Ok(n) = u8::try_from(v) {
        return n != 0;
    }
    if let Ok(n) = i32::try_from(v) {
        return n != 0;
    }
    if let Ok(n) = u32::try_from(v) {
        return n != 0;
    }
    false
}

fn hint_i32(hints: &HashMap<String, OwnedValue>, key: &str) -> Option<i32> {
    let v = hints.get(key)?;
    if let Ok(n) = i32::try_from(v) {
        return Some(n);
    }
    if let Ok(n) = u32::try_from(v) {
        return Some(n as i32);
    }
    if let Ok(n) = u8::try_from(v) {
        return Some(n as i32);
    }
    if let Ok(n) = i64::try_from(v) {
        return Some(n as i32);
    }
    if let Ok(n) = f64::try_from(v) {
        return Some(n.round() as i32);
    }
    None
}

fn parse_raw_image(hints: &HashMap<String, OwnedValue>) -> Option<RawImageData> {
    let val = hints
        .get("image-data")
        .or_else(|| hints.get("image_data"))
        .or_else(|| hints.get("icon_data"))?;
    let zv: &ZValue<'_> = val;
    let st: &Structure<'_> = match zv {
        ZValue::Structure(s) => s,
        _ => return None,
    };
    let f = st.fields();
    if f.len() < 7 {
        return None;
    }
    let width = i32::try_from(&f[0]).ok()?;
    let height = i32::try_from(&f[1]).ok()?;
    let rowstride = i32::try_from(&f[2]).ok()?;
    let has_alpha = bool::try_from(&f[3]).ok()?;
    let bits_per_sample = i32::try_from(&f[4]).ok()?;
    let channels = i32::try_from(&f[5]).ok()?;
    let data: Vec<u8> = match &f[6] {
        ZValue::Array(arr) => arr
            .iter()
            .filter_map(|x| u8::try_from(x).ok())
            .collect(),
        _ => return None,
    };
    if width <= 0
        || width > 4096
        || height <= 0
        || height > 4096
        || bits_per_sample != 8
        || (channels != 3 && channels != 4)
    {
        return None;
    }
    // GdkPixbuf-style buffers pad every row to `rowstride` except the last one,
    // so the minimum valid size is `rowstride * (h - 1) + w * channels`.
    let row_bytes = (width as usize) * (channels as usize);
    if rowstride <= 0
        || (rowstride as usize) < row_bytes
        || (rowstride as usize) * (height as usize - 1) + row_bytes > data.len()
    {
        return None;
    }
    Some(RawImageData {
        width: width as u32,
        height: height as u32,
        rowstride: rowstride as u32,
        has_alpha,
        channels,
        data,
    })
}

/// Save raw notification `image-data` to `dest_png` (downscaled to max 96px side).
pub fn save_raw_image_png(raw: &RawImageData, dest_png: &Path) -> bool {
    let w = raw.width as usize;
    let h = raw.height as usize;
    let stride = raw.rowstride as usize;
    let ch = raw.channels as usize;
    let mut rgba = vec![255u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let si = y * stride + x * ch;
            if si + ch > raw.data.len() {
                continue;
            }
            let di = (y * w + x) * 4;
            rgba[di] = raw.data[si];
            rgba[di + 1] = raw.data[si + 1];
            rgba[di + 2] = raw.data[si + 2];
            rgba[di + 3] = if raw.has_alpha && ch == 4 {
                raw.data[si + 3]
            } else {
                255
            };
        }
    }
    let (ow, oh, out_buf) = if w > 96 || h > 96 {
        let scale = (96.0 / w as f32).min(96.0 / h as f32);
        let nw = ((w as f32 * scale).round() as usize).max(1);
        let nh = ((h as f32 * scale).round() as usize).max(1);
        let mut scaled = vec![0u8; nw * nh * 4];
        for dy in 0..nh {
            let sy = (dy * h / nh).min(h - 1);
            for dx in 0..nw {
                let sx = (dx * w / nw).min(w - 1);
                let si = (sy * w + sx) * 4;
                let di = (dy * nw + dx) * 4;
                scaled[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
            }
        }
        (nw as u32, nh as u32, scaled)
    } else {
        (w as u32, h as u32, rgba)
    };
    if let Some(p) = dest_png.parent() {
        let _ = fs::create_dir_all(p);
    }
    let Ok(f) = File::create(dest_png) else {
        return false;
    };
    let mut enc = png::Encoder::new(BufWriter::new(f), ow, oh);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let Ok(mut writer) = enc.write_header() else {
        return false;
    };
    writer.write_image_data(&out_buf).is_ok()
}

struct NotifServer {
    queue: Arc<SharedQueue>,
}

#[interface(name = "org.freedesktop.Notifications")]
impl NotifServer {
    fn get_capabilities(&self) -> Vec<String> {
        vec![
            "actions".into(),
            "body".into(),
            "body-hyperlinks".into(),
            "body-markup".into(),
            "icon-static".into(),
            "persistence".into(),
            "sound".into(),
            "inhibitions".into(),
        ]
    }

    fn get_server_information(&self) -> (&str, &str, &str, &str) {
        ("NFUA Notification Center", "NFUA OS", "1.0", "1.2")
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let nid = if replaces_id != 0 {
            replaces_id
        } else {
            let mut id = self.queue.next_id.fetch_add(1, Ordering::Relaxed);
            if id == 0 || id >= 0xFFFF_FFF0 {
                self.queue.next_id.store(2, Ordering::Relaxed);
                id = 1;
            }
            id
        };
        let urgency = hint_i32(&hints, "urgency").unwrap_or(1).clamp(0, 2) as u8;
        let desktop_entry = hint_str(&hints, "desktop-entry");
        let transient = hint_bool(&hints, "transient");
        let resident = hint_bool(&hints, "resident");
        let sender_pid = hint_i32(&hints, "sender-pid").unwrap_or(0).max(0) as u32;
        let value = hint_i32(&hints, "value").map(|v| v.clamp(0, 100));
        let image_path = {
            let p = hint_str(&hints, "image-path");
            if p.is_empty() {
                hint_str(&hints, "image_path")
            } else {
                p
            }
        };
        let image_data = parse_raw_image(&hints);

        let mut act_pairs = Vec::new();
        let mut it = actions.into_iter();
        while let (Some(k), Some(label)) = (it.next(), it.next()) {
            act_pairs.push((k, label));
        }

        self.queue.push(DbusToMain::Notify(IncomingNotification {
            nid,
            replaces_id,
            owner: self.queue.owner_name(),
            app_name,
            app_icon,
            desktop_entry,
            summary,
            body,
            actions: act_pairs,
            urgency,
            transient,
            resident,
            sender_pid,
            value,
            image_path,
            image_data,
            expire_timeout,
        }));
        nid
    }

    async fn close_notification(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        id: u32,
    ) {
        self.queue.push(DbusToMain::CloseByApp(id));
        let _ = Self::notification_closed(&emitter, id, 3).await;
    }

    fn inhibit(
        &self,
        _desktop_entry: String,
        reason: String,
        _hints: HashMap<String, OwnedValue>,
    ) -> u32 {
        let cookie = self.queue.next_cookie.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut m) = self.queue.inhibits.lock() {
            m.insert(cookie, reason);
        }
        self.queue
            .push(DbusToMain::InhibitChanged(self.queue.inhibited()));
        cookie
    }

    fn un_inhibit(&self, cookie: u32) {
        let removed = self
            .queue
            .inhibits
            .lock()
            .map(|mut m| m.remove(&cookie).is_some())
            .unwrap_or(false);
        if removed {
            self.queue
                .push(DbusToMain::InhibitChanged(self.queue.inhibited()));
        }
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn activation_token(
        emitter: &SignalEmitter<'_>,
        id: u32,
        activation_token: &str,
    ) -> zbus::Result<()>;
}

struct AcControlService {
    queue: Arc<SharedQueue>,
}

#[interface(name = "io.github.nfuaos.ActionCenter1")]
impl AcControlService {
    #[zbus(property)]
    fn unseen(&self) -> i32 {
        self.queue.props.lock().map(|p| p.unseen).unwrap_or(0)
    }

    #[zbus(property)]
    fn total(&self) -> i32 {
        self.queue.props.lock().map(|p| p.total).unwrap_or(0)
    }

    #[zbus(property)]
    fn focus_assist(&self) -> bool {
        self.queue.props.lock().map(|p| p.focus_assist).unwrap_or(false)
    }

    #[zbus(property)]
    fn visible(&self) -> bool {
        self.queue.props.lock().map(|p| p.visible).unwrap_or(false)
    }

    #[zbus(property)]
    fn focus_assist_holds(&self) -> Vec<String> {
        self.queue.hold_names()
    }

    fn toggle(&self) {
        self.queue.push(DbusToMain::AcToggle);
    }

    fn show(&self) {
        self.queue.push(DbusToMain::AcShow);
    }

    fn hide(&self) {
        self.queue.push(DbusToMain::AcHide);
    }

    fn toggle_focus_assist(&self) -> bool {
        let next = self
            .queue
            .props
            .lock()
            .map(|p| !p.focus_assist)
            .unwrap_or(true);
        self.queue.push(DbusToMain::AcToggleDnd);
        next
    }

    fn set_focus_assist(&self, on: bool) {
        self.queue.push(DbusToMain::AcSetDnd(on));
    }

    fn hold_focus_assist(&self, who: String) -> u32 {
        let clean: String = who.trim().chars().take(64).collect();
        let label = if clean.is_empty() {
            "unknown".to_string()
        } else {
            clean
        };
        let cookie = self.queue.next_cookie.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut m) = self.queue.holds.lock() {
            if m.len() >= 64 {
                return 0;
            }
            m.insert(cookie, label);
        }
        self.queue
            .push(DbusToMain::AcHoldsChanged(self.queue.hold_names()));
        cookie
    }

    fn release_focus_assist(&self, cookie: u32) {
        let removed = self
            .queue
            .holds
            .lock()
            .map(|mut m| m.remove(&cookie).is_some())
            .unwrap_or(false);
        if removed {
            self.queue
                .push(DbusToMain::AcHoldsChanged(self.queue.hold_names()));
        }
    }
}

pub struct DbusHandle {
    pub tx: mpsc::Sender<MainToDbus>,
    pub ready: Arc<AtomicBool>,
    pub ac_svc_ok: Arc<AtomicBool>,
}

pub fn spawn_dbus_thread(
    queue: Arc<SharedQueue>,
    stop: Arc<AtomicBool>,
) -> DbusHandle {
    let (tx, rx) = mpsc::channel::<MainToDbus>();
    let ready = Arc::new(AtomicBool::new(false));
    let ac_svc_ok = Arc::new(AtomicBool::new(false));
    let ready_c = Arc::clone(&ready);
    let ac_ok_c = Arc::clone(&ac_svc_ok);

    thread::spawn(move || {
        let Ok(bus) = DbusConnection::session() else {
            return;
        };
        if let Some(u) = bus.unique_name() {
            if let Ok(mut own) = queue.owner.lock() {
                *own = u.as_str().to_string();
            }
        }

        // 1. Register org.freedesktop.Notifications
        if bus
            .object_server()
            .at(
                NOTIF_PATH,
                NotifServer {
                    queue: Arc::clone(&queue),
                },
            )
            .is_ok()
        {
            for _ in 0..10 {
                if bus.request_name(NOTIF_SERVICE).is_ok() {
                    ready_c.store(true, Ordering::SeqCst);
                    break;
                }
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_millis(200));
            }
        }

        // 2. Register io.github.nfuaos.ActionCenter1 (and legacy net.local.ActionCenter)
        let ok_new = bus
            .object_server()
            .at(
                AC_NEW_PATH,
                AcControlService {
                    queue: Arc::clone(&queue),
                },
            )
            .is_ok()
            && bus.request_name(AC_NEW_SERVICE).is_ok();
        let _ = bus.object_server().at(
            AC_OLD_PATH,
            AcControlService {
                queue: Arc::clone(&queue),
            },
        );
        let _ = bus.request_name(AC_OLD_SERVICE);
        if ok_new {
            ac_ok_c.store(true, Ordering::SeqCst);
        }

        while !stop.load(Ordering::Relaxed) {
            match rx.recv_timeout(Duration::from_millis(120)) {
                Ok(cmd) => match cmd {
                    MainToDbus::EmitActionInvoked { nid, action_key } => {
                        let _ = bus.emit_signal(
                            None::<&str>,
                            NOTIF_PATH,
                            NOTIF_IFACE,
                            "ActionInvoked",
                            &(nid, action_key.as_str()),
                        );
                    }
                    MainToDbus::EmitNotificationClosed { nid, reason } => {
                        let _ = bus.emit_signal(
                            None::<&str>,
                            NOTIF_PATH,
                            NOTIF_IFACE,
                            "NotificationClosed",
                            &(nid, reason),
                        );
                    }
                    MainToDbus::UpdateProps {
                        unseen,
                        total,
                        focus_assist,
                        visible,
                    } => {
                        let changed = if let Ok(mut p) = queue.props.lock() {
                            let c = p.unseen != unseen
                                || p.total != total
                                || p.focus_assist != focus_assist
                                || p.visible != visible;
                            p.unseen = unseen;
                            p.total = total;
                            p.focus_assist = focus_assist;
                            p.visible = visible;
                            c
                        } else {
                            false
                        };
                        if changed {
                            let mut map: HashMap<&str, ZValue<'_>> = HashMap::new();
                            map.insert("Unseen", ZValue::I32(unseen));
                            map.insert("Total", ZValue::I32(total));
                            map.insert("FocusAssist", ZValue::Bool(focus_assist));
                            map.insert("Visible", ZValue::Bool(visible));
                            let empty: Vec<&str> = Vec::new();
                            let _ = bus.emit_signal(
                                None::<&str>,
                                AC_NEW_PATH,
                                "org.freedesktop.DBus.Properties",
                                "PropertiesChanged",
                                &(AC_NEW_SERVICE, map, empty),
                            );
                        }
                    }
                },
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    DbusHandle {
        tx,
        ready,
        ac_svc_ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hints_with(w: i32, h: i32, rowstride: i32, channels: i32, len: usize) -> HashMap<String, OwnedValue> {
        let data = vec![7u8; len];
        let v = ZValue::from((w, h, rowstride, channels == 4, 8i32, channels, data));
        let mut m = HashMap::new();
        m.insert("image-data".to_string(), OwnedValue::try_from(v).unwrap());
        m
    }

    #[test]
    fn raw_image_accepts_unpadded_last_row_and_rejects_short_or_bogus_buffers() {
        // 3x2 RGB, rowstride 12 (padded), last row only 9 bytes: 12 + 9 = 21.
        let ok = parse_raw_image(&hints_with(3, 2, 12, 3, 21)).expect("GdkPixbuf-style buffer");
        assert_eq!((ok.width, ok.height, ok.rowstride), (3, 2, 12));
        // Fully padded buffer still fine.
        assert!(parse_raw_image(&hints_with(3, 2, 12, 3, 24)).is_some());
        // One byte short of the last row.
        assert!(parse_raw_image(&hints_with(3, 2, 12, 3, 20)).is_none());
        // Rowstride smaller than one row of pixels.
        assert!(parse_raw_image(&hints_with(3, 2, 8, 3, 64)).is_none());
        // Zero / negative / oversized geometry and bad channel counts.
        assert!(parse_raw_image(&hints_with(0, 2, 12, 3, 64)).is_none());
        assert!(parse_raw_image(&hints_with(3, -1, 12, 3, 64)).is_none());
        assert!(parse_raw_image(&hints_with(5000, 1, 20_000, 4, 20_000)).is_none());
        assert!(parse_raw_image(&hints_with(3, 2, 12, 2, 64)).is_none());
        // Wrong hint type is ignored, not a panic.
        let mut bad = HashMap::new();
        bad.insert("image-data".to_string(), OwnedValue::from(5i32));
        assert!(parse_raw_image(&bad).is_none());
    }

    #[test]
    fn save_raw_image_png_handles_unpadded_last_row() {
        let hints = hints_with(3, 2, 12, 3, 21);
        let raw = parse_raw_image(&hints).unwrap();
        let dir = std::env::temp_dir().join(format!("nfua-ac-rawimg-{}", std::process::id()));
        let dest = dir.join("img.png");
        assert!(save_raw_image_png(&raw, &dest));
        assert!(dest.is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
