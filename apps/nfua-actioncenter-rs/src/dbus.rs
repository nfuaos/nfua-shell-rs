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
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Cursor, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::store::{trim_clean, MAX_ACTIONS, MAX_ACTION_CHARS, MAX_APP_CHARS, MAX_ICON_CHARS};
use zbus::blocking::Connection as DbusConnection;
use zbus::interface;
use zbus::message::Header as DbusHeader;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Structure, Value as ZValue};

pub const MAX_EVENT_QUEUE: usize = 512;
pub const MAX_COOKIES_TOTAL: usize = 32;
pub const MAX_COOKIES_PER_CALLER: usize = 4;
pub const MAX_IMAGE_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_QUEUED_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_IMAGE_SIDE: u32 = 96;
pub const MAX_PNG_DIM: u32 = 4096;
pub const MAX_RAW_IMAGE_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_IMAGE_PATH_CHARS: usize = 4096;
pub const MAX_NID_OWNERS: usize = 4096;
pub const MAX_BURST_PER_SENDER: usize = 30;
pub const BURST_WINDOW: Duration = Duration::from_secs(5);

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
    pub image_icon: String,
    pub image_bytes: Option<Vec<u8>>,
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
    Notify(Box<IncomingNotification>),
    CloseByApp { nid: u32, caller: String },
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

#[derive(Debug, Clone)]
struct CookieEntry {
    caller: String,
    value: String,
}

pub struct SharedQueue {
    events: Mutex<VecDeque<DbusToMain>>,
    wake_fd: libc::c_int,
    next_id: AtomicU32,
    next_cookie: AtomicU32,
    queued_image_bytes: AtomicUsize,
    inhibits: Mutex<HashMap<u32, CookieEntry>>,
    holds: Mutex<HashMap<u32, CookieEntry>>,
    nid_owners: Mutex<(HashMap<u32, String>, VecDeque<u32>)>,
    sender_burst: Mutex<HashMap<String, VecDeque<Instant>>>,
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
            queued_image_bytes: AtomicUsize::new(0),
            inhibits: Mutex::new(HashMap::new()),
            holds: Mutex::new(HashMap::new()),
            nid_owners: Mutex::new((HashMap::new(), VecDeque::new())),
            sender_burst: Mutex::new(HashMap::new()),
            owner: Mutex::new(String::new()),
            props: Mutex::new(AcProps::default()),
        }
    }

    pub fn allow_sender_burst(&self, caller: &str) -> bool {
        if caller.is_empty() {
            return true;
        }
        let Ok(mut map) = self.sender_burst.lock() else {
            return false;
        };
        let now = Instant::now();
        if map.len() > 512 && !map.contains_key(caller) {
            map.retain(|_, q| {
                while q.front().is_some_and(|t| now.duration_since(*t) > BURST_WINDOW) {
                    q.pop_front();
                }
                !q.is_empty()
            });
            if map.len() > 512 {
                return false;
            }
        }
        let q = map.entry(caller.to_string()).or_default();
        while q.front().is_some_and(|t| now.duration_since(*t) > BURST_WINDOW) {
            q.pop_front();
        }
        if q.len() >= MAX_BURST_PER_SENDER {
            return false;
        }
        q.push_back(now);
        true
    }

    pub fn register_nid_owner(&self, nid: u32, caller: &str) {
        if nid == 0 || caller.is_empty() {
            return;
        }
        if let Ok(mut g) = self.nid_owners.lock() {
            let (ref mut map, ref mut order) = *g;
            if !map.contains_key(&nid) {
                order.push_back(nid);
            }
            map.insert(nid, caller.to_string());
            while map.len() > MAX_NID_OWNERS {
                if let Some(old) = order.pop_front() {
                    map.remove(&old);
                } else {
                    break;
                }
            }
        }
    }

    pub fn nid_owned_by(&self, nid: u32, caller: &str) -> bool {
        if nid == 0 || caller.is_empty() {
            return false;
        }
        self.nid_owners
            .lock()
            .ok()
            .and_then(|g| g.0.get(&nid).map(|own| own == caller))
            .unwrap_or(false)
    }

    pub fn reserve_image_bytes(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let mut cur = self.queued_image_bytes.load(Ordering::Relaxed);
        loop {
            let Some(next) = cur.checked_add(bytes) else {
                return false;
            };
            if next > MAX_QUEUED_IMAGE_BYTES {
                return false;
            }
            match self.queued_image_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    fn release_image_bytes(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut cur = self.queued_image_bytes.load(Ordering::Relaxed);
        loop {
            let next = cur.saturating_sub(bytes);
            match self.queued_image_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    fn notif_image_bytes(ev: &DbusToMain) -> usize {
        match ev {
            DbusToMain::Notify(n) => {
                n.image_bytes.as_ref().map_or(0, Vec::len)
                    + n.image_data.as_ref().map_or(0, |d| d.data.len())
            }
            _ => 0,
        }
    }

    pub fn is_notify_full(&self) -> bool {
        self.events
            .lock()
            .map(|q| q.len() >= MAX_EVENT_QUEUE)
            .unwrap_or(true)
    }

    pub fn push(&self, ev: DbusToMain) -> bool {
        if let Ok(mut q) = self.events.lock() {
            if q.len() >= MAX_EVENT_QUEUE {
                match ev {
                    DbusToMain::Notify(_) => return false,
                    _ => {
                        if let Some(pos) = q.iter().position(|x| matches!(x, DbusToMain::Notify(_))) {
                            if let Some(dropped) = q.remove(pos) {
                                self.release_image_bytes(Self::notif_image_bytes(&dropped));
                            }
                        } else {
                            return false;
                        }
                    }
                }
            }
            q.push_back(ev);
        } else {
            return false;
        }
        if self.wake_fd >= 0 {
            let b = [1u8];
            unsafe {
                libc::write(self.wake_fd, b.as_ptr().cast(), 1);
            }
        }
        true
    }

    pub fn drain(&self) -> Vec<DbusToMain> {
        let mut out = Vec::new();
        let mut released = 0usize;
        if let Ok(mut q) = self.events.lock() {
            while let Some(ev) = q.pop_front() {
                released = released.saturating_add(Self::notif_image_bytes(&ev));
                out.push(ev);
            }
        }
        self.release_image_bytes(released);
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
        let mut pairs: Vec<(u32, String)> = m
            .iter()
            .map(|(&k, v)| (k, v.value.clone()))
            .collect();
        pairs.sort_by_key(|(k, _)| *k);
        pairs.into_iter().map(|(_, v)| v).collect()
    }

    fn alloc_cookie(&self) -> u32 {
        loop {
            let c = self.next_cookie.fetch_add(1, Ordering::Relaxed);
            if c != 0 {
                return c;
            }
        }
    }

    fn insert_cookie(
        &self,
        map: &Mutex<HashMap<u32, CookieEntry>>,
        caller: &str,
        value: String,
    ) -> u32 {
        if caller.is_empty() {
            return 0;
        }
        let Ok(mut m) = map.lock() else {
            return 0;
        };
        if m.len() >= MAX_COOKIES_TOTAL {
            return 0;
        }
        let per_caller = m.values().filter(|e| e.caller == caller).count();
        if per_caller >= MAX_COOKIES_PER_CALLER {
            return 0;
        }
        let mut cookie = self.alloc_cookie();
        while m.contains_key(&cookie) {
            cookie = self.alloc_cookie();
        }
        m.insert(
            cookie,
            CookieEntry {
                caller: caller.to_string(),
                value,
            },
        );
        cookie
    }

    fn remove_cookie(
        &self,
        map: &Mutex<HashMap<u32, CookieEntry>>,
        caller: &str,
        cookie: u32,
    ) -> bool {
        if cookie == 0 || caller.is_empty() {
            return false;
        }
        let Ok(mut m) = map.lock() else {
            return false;
        };
        if m.get(&cookie).is_some_and(|e| e.caller == caller) {
            m.remove(&cookie).is_some()
        } else {
            false
        }
    }

    pub fn add_inhibit(&self, caller: &str, reason: &str) -> u32 {
        let clean = trim_clean(reason, 256, true);
        let cookie = self.insert_cookie(&self.inhibits, caller, clean);
        if cookie != 0 {
            let _ = self.push(DbusToMain::InhibitChanged(self.inhibited()));
        }
        cookie
    }

    pub fn remove_inhibit(&self, caller: &str, cookie: u32) -> bool {
        let removed = self.remove_cookie(&self.inhibits, caller, cookie);
        if removed {
            let _ = self.push(DbusToMain::InhibitChanged(self.inhibited()));
        }
        removed
    }

    pub fn add_hold(&self, caller: &str, who: &str) -> u32 {
        let clean = trim_clean(who, 64, true);
        let label = if clean.is_empty() {
            "unknown".to_string()
        } else {
            clean
        };
        let cookie = self.insert_cookie(&self.holds, caller, label);
        if cookie != 0 {
            let _ = self.push(DbusToMain::AcHoldsChanged(self.hold_names()));
        }
        cookie
    }

    pub fn remove_hold(&self, caller: &str, cookie: u32) -> bool {
        let removed = self.remove_cookie(&self.holds, caller, cookie);
        if removed {
            let _ = self.push(DbusToMain::AcHoldsChanged(self.hold_names()));
        }
        removed
    }

    pub fn drop_caller(&self, caller: &str) {
        if caller.is_empty() {
            return;
        }
        let mut inh_changed = false;
        if let Ok(mut m) = self.inhibits.lock() {
            let before = m.len();
            m.retain(|_, e| e.caller != caller);
            inh_changed = m.len() != before;
        }
        if inh_changed {
            let _ = self.push(DbusToMain::InhibitChanged(self.inhibited()));
        }
        let mut hold_changed = false;
        if let Ok(mut m) = self.holds.lock() {
            let before = m.len();
            m.retain(|_, e| e.caller != caller);
            hold_changed = m.len() != before;
        }
        if hold_changed {
            let _ = self.push(DbusToMain::AcHoldsChanged(self.hold_names()));
        }
    }
}

fn is_pseudo_fs_path(p: &Path) -> bool {
    p.starts_with("/proc") || p.starts_with("/sys") || p.starts_with("/dev")
}

/// Parse PNG signature + IHDR chunk dimensions (`(width, height)`), rejecting invalid/huge images.
pub fn parse_png_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let ihdr_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if ihdr_len != 13 || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if (1..=MAX_PNG_DIM).contains(&w) && (1..=MAX_PNG_DIM).contains(&h) {
        Some((w, h))
    } else {
        None
    }
}

/// Safely read a bounded (`1..=16 MiB`), non-blocking regular PNG file with dims `<= 4096`.
/// Blocks `/proc`, `/sys`, `/dev`, FIFOs/devices (via `O_NONBLOCK` + `fstat`), and PNG header bombs.
pub fn read_image_file_bounded(path: &Path) -> Option<Vec<u8>> {
    if !path.is_absolute() || is_pseudo_fs_path(path) {
        return None;
    }
    let sm = fs::symlink_metadata(path).ok()?;
    let ft = sm.file_type();
    if !ft.is_file() && !ft.is_symlink() {
        return None;
    }
    if let Ok(canon) = fs::canonicalize(path) {
        if is_pseudo_fs_path(&canon) {
            return None;
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let len = meta.len();
    if !(1..=MAX_IMAGE_FILE_BYTES).contains(&len) {
        return None;
    }
    let cap = (len as usize).min(MAX_IMAGE_FILE_BYTES as usize);
    let mut buf = Vec::with_capacity(cap);
    file.take(MAX_IMAGE_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.is_empty() || buf.len() > MAX_IMAGE_FILE_BYTES as usize {
        return None;
    }
    parse_png_dims(&buf)?;
    Some(buf)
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
    if width <= 0
        || width > MAX_PNG_DIM as i32
        || height <= 0
        || height > MAX_PNG_DIM as i32
        || bits_per_sample != 8
        || (channels != 3 && channels != 4)
    {
        return None;
    }
    // GdkPixbuf-style buffers pad every row to `rowstride` except the last one,
    // so the minimum valid size is `rowstride * (h - 1) + w * channels`.
    let row_bytes = (width as usize).checked_mul(channels as usize)?;
    if rowstride <= 0 || (rowstride as usize) < row_bytes {
        return None;
    }
    let needed = (rowstride as usize)
        .checked_mul(height as usize - 1)?
        .checked_add(row_bytes)?;
    if needed > MAX_RAW_IMAGE_BYTES {
        return None;
    }
    let ZValue::Array(arr) = &f[6] else {
        return None;
    };
    if arr.len() < needed || arr.len() > MAX_RAW_IMAGE_BYTES {
        return None;
    }
    let mut data = Vec::with_capacity(arr.len());
    for x in arr.iter() {
        data.push(u8::try_from(x).ok()?);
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

fn encode_rgba_downscaled_png(w: usize, h: usize, rgba: &[u8]) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || rgba.len() < w.checked_mul(h)?.checked_mul(4)? {
        return None;
    }
    let max_side = MAX_IMAGE_SIDE as usize;
    let (ow, oh, out_buf) = if w > max_side || h > max_side {
        let scale = (max_side as f32 / w as f32).min(max_side as f32 / h as f32);
        let nw = ((w as f32 * scale).round() as usize).clamp(1, max_side);
        let nh = ((h as f32 * scale).round() as usize).clamp(1, max_side);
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
        (w as u32, h as u32, rgba[..w * h * 4].to_vec())
    };
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, ow, oh);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(&out_buf).ok()?;
    }
    Some(out)
}

/// Convert raw notification `image-data` directly to a compact `<= 96x96` PNG byte buffer.
pub fn encode_raw_image_png_96(raw: &RawImageData) -> Option<Vec<u8>> {
    let w = raw.width as usize;
    let h = raw.height as usize;
    let stride = raw.rowstride as usize;
    let ch = raw.channels as usize;
    if w == 0 || h == 0 || w > MAX_PNG_DIM as usize || h > MAX_PNG_DIM as usize {
        return None;
    }
    let mut rgba = vec![255u8; w.checked_mul(h)?.checked_mul(4)?];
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
    encode_rgba_downscaled_png(w, h, &rgba)
}

/// Decode a validated PNG and downscale it to `<= 96x96` PNG bytes before queuing or disk save.
pub fn downscale_png_bytes_96(bytes: &[u8]) -> Option<Vec<u8>> {
    let (w, h) = parse_png_dims(bytes)?;
    if w <= MAX_IMAGE_SIDE && h <= MAX_IMAGE_SIDE && bytes.len() <= 128 * 1024 {
        return Some(bytes.to_vec());
    }
    let mut dec = png::Decoder::new(Cursor::new(bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let info = reader.info();
    let iw = info.width as usize;
    let ih = info.height as usize;
    if iw == 0 || ih == 0 || iw > MAX_PNG_DIM as usize || ih > MAX_PNG_DIM as usize {
        return None;
    }
    let buf_size = reader.output_buffer_size();
    if buf_size > MAX_RAW_IMAGE_BYTES {
        return None;
    }
    let mut raw = vec![0u8; buf_size];
    let frame = reader.next_frame(&mut raw).ok()?;
    let slice = &raw[..frame.buffer_size()];
    let mut rgba = vec![255u8; iw.checked_mul(ih)?.checked_mul(4)?];
    match frame.color_type {
        png::ColorType::Rgba => {
            let n = rgba.len();
            if slice.len() < n {
                return None;
            }
            rgba.copy_from_slice(&slice[..n]);
        }
        png::ColorType::Rgb => {
            let need = iw * ih * 3;
            if slice.len() < need {
                return None;
            }
            for i in 0..(iw * ih) {
                rgba[i * 4] = slice[i * 3];
                rgba[i * 4 + 1] = slice[i * 3 + 1];
                rgba[i * 4 + 2] = slice[i * 3 + 2];
                rgba[i * 4 + 3] = 255;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            let need = iw * ih * 2;
            if slice.len() < need {
                return None;
            }
            for i in 0..(iw * ih) {
                let g = slice[i * 2];
                rgba[i * 4] = g;
                rgba[i * 4 + 1] = g;
                rgba[i * 4 + 2] = g;
                rgba[i * 4 + 3] = slice[i * 2 + 1];
            }
        }
        png::ColorType::Grayscale => {
            let need = iw * ih;
            if slice.len() < need {
                return None;
            }
            for i in 0..(iw * ih) {
                let g = slice[i];
                rgba[i * 4] = g;
                rgba[i * 4 + 1] = g;
                rgba[i * 4 + 2] = g;
                rgba[i * 4 + 3] = 255;
            }
        }
        _ => return None,
    }
    encode_rgba_downscaled_png(iw, ih, &rgba)
}

/// Save raw notification `image-data` to `dest_png` (downscaled to max 96px side).
pub fn save_raw_image_png(raw: &RawImageData, dest_png: &Path) -> bool {
    let Some(png_bytes) = encode_raw_image_png_96(raw) else {
        return false;
    };
    if let Some(p) = dest_png.parent() {
        let _ = fs::create_dir_all(p);
    }
    let Ok(mut f) = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(dest_png)
    else {
        return false;
    };
    use std::io::Write;
    let mut bw = BufWriter::new(&mut f);
    bw.write_all(&png_bytes).is_ok() && bw.flush().is_ok()
}

fn caller_bus_name(hdr: &DbusHeader<'_>) -> String {
    hdr.sender()
        .map(|s| s.as_str().to_string())
        .unwrap_or_default()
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
        #[zbus(header)] hdr: DbusHeader<'_>,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let caller = caller_bus_name(&hdr);
        if self.queue.is_notify_full() || !self.queue.allow_sender_burst(&caller) {
            return 0;
        }
        // Only the original D-Bus sender may replace an existing notification ID.
        let (nid, effective_replaces_id) =
            if replaces_id != 0 && self.queue.nid_owned_by(replaces_id, &caller) {
                (replaces_id, replaces_id)
            } else {
                let mut id = self.queue.next_id.fetch_add(1, Ordering::Relaxed);
                if id == 0 || id >= 0xFFFF_FFF0 {
                    self.queue.next_id.store(2, Ordering::Relaxed);
                    id = 1;
                }
                (id, 0)
            };
        let app_name = trim_clean(&app_name, MAX_APP_CHARS, true);
        let app_icon = trim_clean(&app_icon, MAX_ICON_CHARS, true);
        let summary = trim_clean(&summary, 4096, false);
        let body = trim_clean(&body, 20_000, false);
        let urgency = hint_i32(&hints, "urgency").unwrap_or(1).clamp(0, 2) as u8;
        let desktop_entry = trim_clean(&hint_str(&hints, "desktop-entry"), MAX_APP_CHARS, true);
        let transient = hint_bool(&hints, "transient");
        let resident = hint_bool(&hints, "resident");
        let sender_pid = hint_i32(&hints, "sender-pid").unwrap_or(0).max(0) as u32;
        let value = hint_i32(&hints, "value").map(|v| v.clamp(0, 100));
        let raw_img_path = {
            let p = hint_str(&hints, "image-path");
            if p.is_empty() {
                hint_str(&hints, "image_path")
            } else {
                p
            }
        };
        let image_path = trim_clean(&raw_img_path, MAX_IMAGE_PATH_CHARS, true);
        // Downscale image-data / image-path to <= 96x96 PNG BEFORE queuing to cap RAM & disk.
        let mut image_bytes = parse_raw_image(&hints).and_then(|raw| encode_raw_image_png_96(&raw));
        let mut image_icon = String::new();
        if image_bytes.is_none() && !image_path.is_empty() {
            let p = image_path.strip_prefix("file://").unwrap_or(&image_path);
            if p.starts_with('/') {
                image_bytes = read_image_file_bounded(Path::new(p))
                    .and_then(|b| downscale_png_bytes_96(&b));
            } else {
                image_icon = trim_clean(p, MAX_ICON_CHARS, true);
            }
        }
        let reserved_bytes = if let Some(ref b) = image_bytes {
            if self.queue.reserve_image_bytes(b.len()) {
                b.len()
            } else {
                image_bytes = None;
                0
            }
        } else {
            0
        };

        let mut act_pairs = Vec::new();
        let mut it = actions.into_iter();
        while let (Some(k), Some(label)) = (it.next(), it.next()) {
            let k = trim_clean(&k, MAX_ACTION_CHARS, true);
            let label = trim_clean(&label, MAX_ACTION_CHARS, true);
            if !k.is_empty() {
                act_pairs.push((k, label));
                if act_pairs.len() >= MAX_ACTIONS {
                    break;
                }
            }
        }

        let owner_for_entry = if caller.is_empty() {
            self.queue.owner_name()
        } else {
            caller.clone()
        };
        if self.queue.push(DbusToMain::Notify(Box::new(IncomingNotification {
            nid,
            replaces_id: effective_replaces_id,
            owner: owner_for_entry,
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
            image_icon,
            image_bytes,
            image_data: None,
            expire_timeout,
        }))) {
            self.queue.register_nid_owner(nid, &caller);
            nid
        } else {
            self.queue.release_image_bytes(reserved_bytes);
            0
        }
    }

    async fn close_notification(
        &self,
        #[zbus(header)] hdr: DbusHeader<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        id: u32,
    ) {
        let caller = caller_bus_name(&hdr);
        if !self.queue.nid_owned_by(id, &caller) {
            return;
        }
        self.queue.push(DbusToMain::CloseByApp {
            nid: id,
            caller,
        });
        let _ = Self::notification_closed(&emitter, id, 3).await;
    }

    fn inhibit(
        &self,
        #[zbus(header)] hdr: DbusHeader<'_>,
        _desktop_entry: String,
        reason: String,
        _hints: HashMap<String, OwnedValue>,
    ) -> u32 {
        let caller = caller_bus_name(&hdr);
        self.queue.add_inhibit(&caller, &reason)
    }

    fn un_inhibit(&self, #[zbus(header)] hdr: DbusHeader<'_>, cookie: u32) {
        let caller = caller_bus_name(&hdr);
        self.queue.remove_inhibit(&caller, cookie);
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

    fn hold_focus_assist(&self, #[zbus(header)] hdr: DbusHeader<'_>, who: String) -> u32 {
        let caller = caller_bus_name(&hdr);
        self.queue.add_hold(&caller, &who)
    }

    fn release_focus_assist(&self, #[zbus(header)] hdr: DbusHeader<'_>, cookie: u32) {
        let caller = caller_bus_name(&hdr);
        self.queue.remove_hold(&caller, cookie);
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

        // 2. Register io.github.nfuaos.ActionCenter1 (and legacy net.local.ActionCenter) on a
        //    SEPARATE D-Bus connection from org.freedesktop.Notifications so Flatpak sandboxes
        //    granted --talk-name=org.freedesktop.Notifications cannot invoke ActionCenter1.
        let ac_bus = DbusConnection::session().ok();
        if let Some(ref ac) = ac_bus {
            let ok_new = ac
                .object_server()
                .at(
                    AC_NEW_PATH,
                    AcControlService {
                        queue: Arc::clone(&queue),
                    },
                )
                .is_ok()
                && ac.request_name(AC_NEW_SERVICE).is_ok();
            let _ = ac.object_server().at(
                AC_OLD_PATH,
                AcControlService {
                    queue: Arc::clone(&queue),
                },
            );
            let _ = ac.request_name(AC_OLD_SERVICE);
            if ok_new {
                ac_ok_c.store(true, Ordering::SeqCst);
            }
        }

        // 3. Reap Inhibit / FocusAssist cookies automatically when a caller disconnects.
        if let Ok(rule) = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")
            .and_then(|b| b.interface("org.freedesktop.DBus"))
            .and_then(|b| b.member("NameOwnerChanged"))
            .map(|b| b.build())
        {
            let bus_sig = bus.clone();
            let q_sig = Arc::clone(&queue);
            let stop_sig = Arc::clone(&stop);
            thread::spawn(move || {
                let Ok(iter) =
                    zbus::blocking::MessageIterator::for_match_rule(rule, &bus_sig, Some(128))
                else {
                    return;
                };
                for item in iter {
                    if stop_sig.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(msg) = item else {
                        break;
                    };
                    let hdr = msg.header();
                    if hdr.sender().map(|s| s.as_str()) != Some("org.freedesktop.DBus") {
                        continue;
                    }
                    if let Ok((name, _old_owner, new_owner)) =
                        msg.body().deserialize::<(String, String, String)>()
                    {
                        if new_owner.is_empty() && name.starts_with(':') {
                            q_sig.drop_caller(&name);
                        }
                    }
                }
            });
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
                            if let Some(ref ac) = ac_bus {
                                let mut map: HashMap<&str, ZValue<'_>> = HashMap::new();
                                map.insert("Unseen", ZValue::I32(unseen));
                                map.insert("Total", ZValue::I32(total));
                                map.insert("FocusAssist", ZValue::Bool(focus_assist));
                                map.insert("Visible", ZValue::Bool(visible));
                                let empty: Vec<&str> = Vec::new();
                                let _ = ac.emit_signal(
                                    None::<&str>,
                                    AC_NEW_PATH,
                                    "org.freedesktop.DBus.Properties",
                                    "PropertiesChanged",
                                    &(AC_NEW_SERVICE, map, empty),
                                );
                            }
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

    #[test]
    fn read_image_file_bounded_rejects_proc_fifo_empty_oversized_and_png_bombs() {
        // 1. Pseudo-fs paths such as /proc/self/pagemap (st_size == 0, 256 GiB read hazard)
        assert!(read_image_file_bounded(Path::new("/proc/self/pagemap")).is_none());
        assert!(read_image_file_bounded(Path::new("/proc/self/stat")).is_none());
        assert!(read_image_file_bounded(Path::new("relative/img.png")).is_none());

        let dir = std::env::temp_dir().join(format!("nfua-ac-imgbnd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 2. Empty file & random non-PNG file
        let empty = dir.join("empty.png");
        fs::write(&empty, b"").unwrap();
        assert!(read_image_file_bounded(&empty).is_none());
        let non_png = dir.join("text.png");
        fs::write(&non_png, b"not a png image").unwrap();
        assert!(read_image_file_bounded(&non_png).is_none());

        // 3. Oversized > 16 MiB file
        let big = dir.join("big.png");
        fs::write(&big, vec![0u8; (MAX_IMAGE_FILE_BYTES as usize) + 1]).unwrap();
        assert!(read_image_file_bounded(&big).is_none());

        // 4. PNG bomb (> 4096 dims in IHDR)
        let mut bomb = Vec::new();
        bomb.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bomb.extend_from_slice(&13u32.to_be_bytes());
        bomb.extend_from_slice(b"IHDR");
        bomb.extend_from_slice(&5000u32.to_be_bytes());
        bomb.extend_from_slice(&16u32.to_be_bytes());
        bomb.extend_from_slice(&[8, 6, 0, 0, 0]);
        let bomb_p = dir.join("bomb.png");
        fs::write(&bomb_p, &bomb).unwrap();
        assert!(read_image_file_bounded(&bomb_p).is_none());

        // 5. FIFO (must return None immediately via O_NONBLOCK without hanging)
        let fifo = dir.join("pipe.png");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let t0 = std::time::Instant::now();
        assert!(read_image_file_bounded(&fifo).is_none());
        assert!(t0.elapsed() < Duration::from_secs(1));

        // 6. Symlink to /proc/self/pagemap
        let sym = dir.join("sym.png");
        std::os::unix::fs::symlink("/proc/self/pagemap", &sym).unwrap();
        assert!(read_image_file_bounded(&sym).is_none());

        // 7. Valid 2x2 PNG passes cleanly
        let mut good_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut good_png, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[255u8; 2 * 2 * 4]).unwrap();
        }
        let good_p = dir.join("ok.png");
        fs::write(&good_p, &good_png).unwrap();
        assert_eq!(read_image_file_bounded(&good_p).as_deref(), Some(good_png.as_slice()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_queue_caps_events_and_binds_cookies_to_caller() {
        let q = SharedQueue::new(-1);

        // Event queue capped at 512 Notify events
        for i in 0..600u32 {
            let ok = q.push(DbusToMain::Notify(Box::new(IncomingNotification {
                nid: i + 1,
                replaces_id: 0,
                owner: ":1.1".into(),
                app_name: "app".into(),
                app_icon: String::new(),
                desktop_entry: String::new(),
                summary: "s".into(),
                body: "b".into(),
                actions: Vec::new(),
                urgency: 1,
                transient: false,
                resident: false,
                sender_pid: 0,
                value: None,
                image_path: String::new(),
                image_icon: String::new(),
                image_bytes: None,
                image_data: None,
                expire_timeout: 5000,
            })));
            assert_eq!(ok, i < MAX_EVENT_QUEUE as u32);
        }
        assert_eq!(q.drain().len(), MAX_EVENT_QUEUE);

        // Inhibit cookies: max 4 per caller, max 32 total, caller mismatch cannot uninhibit,
        // disconnect drops all caller cookies.
        let mut first_caller_cookies = Vec::new();
        for _ in 0..4 {
            let c = q.add_inhibit(":1.100", "meeting");
            assert_ne!(c, 0);
            first_caller_cookies.push(c);
        }
        assert_eq!(q.add_inhibit(":1.100", "extra"), 0);
        // Mismatched caller cannot release :1.100's cookie
        assert!(!q.remove_inhibit(":1.999", first_caller_cookies[0]));
        assert!(q.inhibited());

        // Fill remaining 28 slots across callers :1.200..:1.206 (4 each = 28 -> total 32)
        for i in 0..7u32 {
            let caller = format!(":1.{}", 200 + i);
            for _ in 0..4 {
                assert_ne!(q.add_inhibit(&caller, "work"), 0);
            }
        }
        assert_eq!(q.add_inhibit(":1.300", "overflow"), 0);
        // Disconnect of :1.100 releases all 4 of its inhibit cookies
        q.drop_caller(":1.100");
        assert_ne!(q.add_inhibit(":1.300", "now-fits"), 0);

        // Focus-assist holds follow the same 4-per-caller / 32-total / disconnect rules
        let mut holds = Vec::new();
        for i in 0..4 {
            let c = q.add_hold(":1.50", &format!("Game {i}"));
            assert_ne!(c, 0);
            holds.push(c);
        }
        assert_eq!(q.add_hold(":1.50", "5th"), 0);
        assert!(!q.remove_hold(":1.51", holds[0]));
        assert_eq!(q.hold_names().len(), 4);
        q.drop_caller(":1.50");
        assert!(q.hold_names().is_empty());
    }

    #[test]
    fn nid_ownership_burst_limit_and_image_budget_enforced() {
        let q = SharedQueue::new(-1);
        q.register_nid_owner(42, ":1.10");
        assert!(q.nid_owned_by(42, ":1.10"));
        assert!(!q.nid_owned_by(42, ":1.20"));
        assert!(!q.nid_owned_by(42, ""));

        // Burst rate cap per sender
        for _ in 0..MAX_BURST_PER_SENDER {
            assert!(q.allow_sender_burst(":1.77"));
        }
        assert!(!q.allow_sender_burst(":1.77"));
        // Different sender is unaffected
        assert!(q.allow_sender_burst(":1.78"));

        // Queued image byte budget (16 MiB cap)
        assert!(q.reserve_image_bytes(10 * 1024 * 1024));
        assert!(!q.reserve_image_bytes(7 * 1024 * 1024));
        assert!(q.reserve_image_bytes(6 * 1024 * 1024));
        q.release_image_bytes(16 * 1024 * 1024);
        assert!(q.reserve_image_bytes(1024));

        // Downscaling PNG larger than 96x96 produces <= 96x96 PNG
        let mut big_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut big_png, 256, 128);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&vec![200u8; 256 * 128 * 4]).unwrap();
        }
        let small = downscale_png_bytes_96(&big_png).expect("downscaled");
        let (sw, sh) = parse_png_dims(&small).expect("dims");
        assert!(sw <= MAX_IMAGE_SIDE && sh <= MAX_IMAGE_SIDE);
    }
}
