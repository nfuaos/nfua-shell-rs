//! **Esports Pro** tab of Mouse Properties (`nfua-settings --mouse-properties --tab esports`).
//!
//! Three live tools for competitive mouse setups:
//!
//! 1. **Polling rate & jitter tester** (125 Hz up to 8000 Hz): a background thread with its own
//!    X11 connection subscribes to XInput2 `RawMotion` on the root window *only while this tab is
//!    shown* and stamps every packet with a monotonic `Instant`. [`PollingTracker`] turns the stamps
//!    into live / peak rate, the detected tier, the average interval and the P99 worst spike.
//! 2. **Flatness verifier** (1:1 acceleration spotter): the same thread also receives XInput2
//!    `Motion` for the dialog window, so unaccelerated raw deltas and real on-screen pointer deltas
//!    arrive in order on one connection. [`FlatnessTracker`] buckets them into slow sweeps and fast
//!    flicks and compares the two gains: equal gains mean no acceleration curve.
//! 3. **Hardware & kernel checklist**: pure sysfs / xinput readers for the USB bus speed of the
//!    mouse or receiver, the libinput acceleration profile and speed, USB autosuspend, raw HID
//!    (`/dev/hidraw*`) access for browser / compatibility-layer configurators, and the wheel /
//!    middle-click paste state.
//!
//! This file is a child module of `mouseprops`, so it reuses the dialog's palette and widgets.

use std::collections::VecDeque;
use std::env;
use std::ffi::CString;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Instant;

use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use tiny_skia::{Color, LineCap, Paint, PathBuilder, Pixmap, Stroke, Transform};
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as _, XIEventMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use super::{
    draw_button, draw_group_box, is_apply_blocked, sc, MousePropsModel, MpLayout,
    MpPalette, MpUiState,
};
use crate::assets::blit_skia_pixmap;
use crate::sys_backends::{self, MOUSE_NOTCHES, PROFILE_PROP, SPEED_PROP};

// ---------------------------------------------------------------------------
// Polling-rate math
// ---------------------------------------------------------------------------

pub use nfua_common_rs::input_timing::{
    classify_interval, raw_xy_from_mask, detect_tier, IntervalClass, PollingTracker, FADE_START_NS, IDLE_NS, INTERVAL_RING,
    PAUSE_NS, PEAK_MIN_PACKETS, PEAK_MIN_SPAN_NS, POLL_TIERS, RATE_WINDOW_NS,
};

// ---------------------------------------------------------------------------
// Flatness (1:1) math
// ---------------------------------------------------------------------------

/// Raw speed (counts per millisecond) at or below which a segment is a slow sweep.
pub const SLOW_MAX_CPMS: f64 = 2.0;
/// Raw speed at or above which a segment is a fast flick.
pub const FAST_MIN_CPMS: f64 = 8.0;
/// Samples needed in each bucket before a verdict.
pub const FLAT_MIN_SAMPLES: u32 = 15;
/// Fast / slow gain tolerance for "flat".
pub const FLAT_TOLERANCE: f64 = 0.04;
/// A segment closes once it spans this long (delivery bursts make shorter spans unreliable).
pub const SEG_MIN_NS: u64 = 5_000_000;
/// A segment longer than this is a pause and is thrown away.
pub const SEG_MAX_NS: u64 = 60_000_000;

/// Summed raw and on-screen movement of one speed bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GainBucket {
    pub n: u32,
    pub sum_raw: f64,
    pub sum_ptr: f64,
}

impl GainBucket {
    fn add(&mut self, raw: f64, ptr: f64) {
        self.n += 1;
        self.sum_raw += raw;
        self.sum_ptr += ptr;
    }

    /// `sum(|ptr|) / sum(|raw|)`.
    pub fn gain(&self) -> Option<f64> {
        (self.n > 0 && self.sum_raw > 0.0).then(|| self.sum_ptr / self.sum_raw)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeedBucket {
    Slow,
    Fast,
    Middle,
}

/// Result of the flatness test.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FlatVerdict {
    Collecting { slow: u32, fast: u32 },
    Verified { ratio: f64, gain: f64 },
    Accel { ratio: f64 },
    Scaled { gain: f64 },
}

impl FlatVerdict {
    pub fn label(&self) -> String {
        match *self {
            FlatVerdict::Collecting { .. } => "Sweep slowly, then flick fast inside the pad...".into(),
            FlatVerdict::Verified { .. } => "VERIFIED 1:1 FLAT \u{2014} ZERO ACCEL".into(),
            FlatVerdict::Accel { ratio } => format!("ACCELERATION DETECTED (Fast/Slow = {ratio:.2}x)"),
            FlatVerdict::Scaled { gain } => format!("SPEED SCALED (Gain = {gain:.2}x)"),
        }
    }
}

/// Compares unaccelerated hardware deltas with real pointer movement.
///
/// Within a segment of at least [`SEG_MIN_NS`] it sums the path length of every raw delta
/// (`|raw|`) and of every pointer step (`|ptr|`), so direction changes inside a flick do not
/// cancel out; the segment's raw speed decides its bucket.
#[derive(Debug, Clone, Default)]
pub struct FlatnessTracker {
    /// Segment start time and last pointer position, `None` until the first pointer event.
    seg: Option<(u64, f64, f64)>,
    seg_raw: f64,
    seg_ptr: f64,
    /// Raw delta summed since the last pointer event (pairs with that pointer step).
    step_raw: (f64, f64),
    pub slow: GainBucket,
    pub fast: GainBucket,
    pub last_raw: (f64, f64),
    pub last_ptr: (f64, f64),
    pub last_speed_cpms: f64,
}

impl FlatnessTracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Add one raw (unaccelerated) motion delta.
    pub fn on_raw(&mut self, dx: f64, dy: f64) {
        if self.seg.is_some() {
            self.seg_raw += dx.hypot(dy);
            self.step_raw.0 += dx;
            self.step_raw.1 += dy;
        }
    }

    /// Pointer moved to `(x, y)` (sub-pixel window coordinates) at `t_ns`.
    pub fn on_pointer(&mut self, t_ns: u64, x: f64, y: f64) -> Option<SpeedBucket> {
        let Some((t0, lx, ly)) = self.seg else {
            self.start_segment(t_ns, x, y);
            return None;
        };
        let step = (x - lx, y - ly);
        self.seg_ptr += step.0.hypot(step.1);
        if self.step_raw != (0.0, 0.0) {
            self.last_raw = std::mem::take(&mut self.step_raw);
            self.last_ptr = step;
        }
        self.seg = Some((t0, x, y));
        let dt = t_ns.saturating_sub(t0);
        if dt < SEG_MIN_NS {
            return None;
        }
        let (raw_d, ptr_d) = (self.seg_raw, self.seg_ptr);
        self.start_segment(t_ns, x, y);
        if dt > SEG_MAX_NS || raw_d <= 0.0 {
            return None;
        }
        let speed = raw_d / (dt as f64 / 1e6);
        self.last_speed_cpms = speed;
        let bucket = if speed <= SLOW_MAX_CPMS {
            self.slow.add(raw_d, ptr_d);
            SpeedBucket::Slow
        } else if speed >= FAST_MIN_CPMS {
            self.fast.add(raw_d, ptr_d);
            SpeedBucket::Fast
        } else {
            SpeedBucket::Middle
        };
        Some(bucket)
    }

    fn start_segment(&mut self, t_ns: u64, x: f64, y: f64) {
        self.seg = Some((t_ns, x, y));
        self.seg_raw = 0.0;
        self.seg_ptr = 0.0;
        self.step_raw = (0.0, 0.0);
    }

    /// The pointer left the pad or a grab hid events: start a fresh segment.
    pub fn break_segment(&mut self) {
        self.seg = None;
        self.seg_raw = 0.0;
        self.seg_ptr = 0.0;
        self.step_raw = (0.0, 0.0);
    }

    pub fn ratio(&self) -> Option<f64> {
        Some(self.fast.gain()? / self.slow.gain()?)
    }

    /// Overall pointer / raw gain over both buckets.
    pub fn gain(&self) -> Option<f64> {
        let raw = self.slow.sum_raw + self.fast.sum_raw;
        (raw > 0.0).then(|| (self.slow.sum_ptr + self.fast.sum_ptr) / raw)
    }

    pub fn ready(&self) -> bool {
        self.slow.n >= FLAT_MIN_SAMPLES && self.fast.n >= FLAT_MIN_SAMPLES
    }

    /// Verdict given the live libinput profile (`profile_flat`) and speed.
    pub fn verdict(&self, profile_flat: bool, speed: f64) -> FlatVerdict {
        if !self.ready() {
            return FlatVerdict::Collecting {
                slow: self.slow.n,
                fast: self.fast.n,
            };
        }
        let ratio = self.ratio().unwrap_or(1.0);
        let gain = self.gain().unwrap_or(1.0);
        if (ratio - 1.0).abs() > FLAT_TOLERANCE || !profile_flat {
            FlatVerdict::Accel { ratio }
        } else if speed.abs() > 0.005 || (gain - 1.0).abs() > FLAT_TOLERANCE {
            FlatVerdict::Scaled { gain }
        } else {
            FlatVerdict::Verified { ratio, gain }
        }
    }
}

fn fp3232(v: &xinput::Fp3232) -> f64 {
    nfua_common_rs::input_timing::fp3232(v.integral, v.frac)
}

fn fp1616(v: i32) -> f64 {
    v as f64 / 65_536.0
}

// ---------------------------------------------------------------------------
// Hardware & kernel readers (pure, rooted for tests)
// ---------------------------------------------------------------------------

/// USB bus speed class of the mouse / receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusClass {
    Super,
    High,
    Full,
    Low,
    Unknown,
}

/// Classify the sysfs `speed` value (Mbps) and give its label.
pub fn classify_usb_speed(raw: &str) -> (BusClass, String) {
    let t = raw.trim();
    let mbps = t.parse::<f64>().unwrap_or(0.0);
    if mbps >= 5000.0 {
        (BusClass::Super, format!("{t} Mbps (USB 3 SuperSpeed)"))
    } else if mbps >= 480.0 {
        (BusClass::High, "480 Mbps (USB 2.0 High-Speed)".into())
    } else if mbps >= 12.0 {
        (BusClass::Full, "12 Mbps (USB 1.1 Full-Speed) \u{2014} capped at 1000 Hz".into())
    } else if mbps > 0.0 {
        (BusClass::Low, "1.5 Mbps (USB Low-Speed) \u{2014} capped at 125 Hz".into())
    } else {
        (BusClass::Unknown, "Unknown bus speed".into())
    }
}

/// A USB mouse or receiver found under `/sys/bus/usb/devices`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbMouse {
    pub sysname: String,
    pub manufacturer: String,
    pub product: String,
    pub vid: String,
    pub pid: String,
    pub speed: String,
    pub power_control: Option<String>,
    pub hidraw: Vec<String>,
}

impl UsbMouse {
    pub fn display_name(&self) -> String {
        let p = self.product.trim();
        let m = self.manufacturer.trim();
        if p.is_empty() && m.is_empty() {
            "USB mouse".into()
        } else if p.is_empty() {
            m.to_string()
        } else if m.is_empty() || p.contains(m) {
            p.to_string()
        } else {
            format!("{m} {p}")
        }
    }

    pub fn vid_pid(&self) -> String {
        format!("{}:{}", self.vid, self.pid)
    }

    pub fn bus(&self) -> (BusClass, String) {
        classify_usb_speed(&self.speed)
    }
}

fn read_trim(p: &Path) -> String {
    fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn sorted_dir(p: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(p)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// True when a `capabilities/rel` bitmap (space separated hex words, last word = lowest bits)
/// has both REL_X and REL_Y.
pub fn rel_caps_have_xy(raw: &str) -> bool {
    raw.split_whitespace()
        .last()
        .and_then(|w| u64::from_str_radix(w, 16).ok())
        .is_some_and(|v| v & 0b11 == 0b11)
}

/// Does this USB interface directory describe a pointing device?
pub(crate) fn interface_is_mouse(intf: &Path) -> bool {
    let class = read_trim(&intf.join("bInterfaceClass"));
    if class != "03" {
        return false;
    }
    if read_trim(&intf.join("bInterfaceProtocol")) == "02" {
        return true;
    }
    // Report-protocol devices (many high-rate receivers): look for an input node with REL_X/Y.
    for hid in sorted_dir(intf) {
        for inp in sorted_dir(&hid.join("input")) {
            if rel_caps_have_xy(&read_trim(&inp.join("capabilities/rel"))) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn hidraw_nodes(intf: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for hid in sorted_dir(intf) {
        for node in sorted_dir(&hid.join("hidraw")) {
            if let Some(n) = node.file_name().and_then(|s| s.to_str()) {
                if n.starts_with("hidraw") {
                    out.push(n.to_string());
                }
            }
        }
    }
    out
}

/// Scan `<root>/sys/bus/usb/devices` for HID mice / receivers (all their hidraw nodes included).
pub fn scan_usb_mice(root: &Path) -> Vec<UsbMouse> {
    let base = root.join("sys/bus/usb/devices");
    let mut out = Vec::new();
    for dev in sorted_dir(&base) {
        let Some(name) = dev.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
            continue;
        };
        if name.contains(':') || !dev.join("idVendor").exists() {
            continue;
        }
        let intfs: Vec<PathBuf> = sorted_dir(&dev)
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.starts_with(&format!("{name}:")))
            })
            .collect();
        if !intfs.iter().any(|i| interface_is_mouse(i)) {
            continue;
        }
        let mut hidraw = Vec::new();
        for i in &intfs {
            hidraw.extend(hidraw_nodes(i));
        }
        let pc = read_trim(&dev.join("power/control"));
        out.push(UsbMouse {
            sysname: name,
            manufacturer: read_trim(&dev.join("manufacturer")),
            product: read_trim(&dev.join("product")),
            vid: read_trim(&dev.join("idVendor")),
            pid: read_trim(&dev.join("idProduct")),
            speed: read_trim(&dev.join("speed")),
            power_control: (!pc.is_empty()).then_some(pc),
            hidraw,
        });
    }
    // Fastest bus first: the high-rate receiver is the interesting one.
    out.sort_by(|a, b| {
        let sa = a.speed.parse::<f64>().unwrap_or(0.0);
        let sb = b.speed.parse::<f64>().unwrap_or(0.0);
        sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

/// Read/write access of the current user to `<root>/dev/<node>`.
pub fn node_rw_access(root: &Path, node: &str) -> bool {
    let p = root.join("dev").join(node);
    let Ok(c) = CString::new(p.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    unsafe { libc::access(c.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
}

/// Raw HID access summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidrawAccess {
    NoNodes,
    Ready,
    Partial { ok: usize, total: usize },
    Denied,
}

pub fn hidraw_access(root: &Path, nodes: &[String]) -> HidrawAccess {
    if nodes.is_empty() {
        return HidrawAccess::NoNodes;
    }
    let ok = nodes.iter().filter(|n| node_rw_access(root, n)).count();
    if ok == nodes.len() {
        HidrawAccess::Ready
    } else if ok == 0 {
        HidrawAccess::Denied
    } else {
        HidrawAccess::Partial {
            ok,
            total: nodes.len(),
        }
    }
}

/// libinput `Accel Profile Enabled` value means flat (`0, 1[, 0]`).
pub fn profile_is_flat(raw: &str) -> bool {
    let v: Vec<i64> = raw
        .replace(',', " ")
        .split_whitespace()
        .filter_map(|t| t.parse::<f64>().ok().map(|f| f.round() as i64))
        .collect();
    v.len() >= 2 && v[0] == 0 && v[1] == 1
}

/// Acceleration state over every libinput mouse.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AccelStatus {
    pub devices: usize,
    pub flat: usize,
    pub max_abs_speed: f64,
}

impl AccelStatus {
    /// Build from `(profile, speed)` property strings of each pointer with libinput accel.
    pub fn from_props(list: &[(Option<String>, Option<String>)]) -> Self {
        let mut st = AccelStatus::default();
        for (prof, spd) in list {
            st.devices += 1;
            if prof.as_deref().is_some_and(profile_is_flat) {
                st.flat += 1;
            }
            let s = spd
                .as_deref()
                .and_then(|s| s.replace(',', " ").split_whitespace().next().and_then(|t| t.parse::<f64>().ok()))
                .unwrap_or(0.0);
            st.max_abs_speed = st.max_abs_speed.max(s.abs());
        }
        st
    }

    pub fn all_flat(&self) -> bool {
        self.devices > 0 && self.flat == self.devices
    }

    pub fn is_pure_flat(&self) -> bool {
        self.all_flat() && self.max_abs_speed < 0.005
    }
}

/// Everything the checklist shows.
#[derive(Debug, Clone)]
pub struct EsportsHw {
    pub mice: Vec<UsbMouse>,
    pub accel: AccelStatus,
    pub hidraw: HidrawAccess,
    pub scroll_ok: bool,
    /// The wheel helper is running and scaling the wheel (green row).
    pub scroll_active: bool,
    pub scroll_status: String,
    pub middle_paste: bool,
}

impl EsportsHw {
    /// Read the live system (sysfs, `/dev`, `xinput`); `NFUA_SETTINGS_ROOT` prefixes the paths.
    pub fn load_live(model: &MousePropsModel) -> Self {
        let root = env::var("NFUA_SETTINGS_ROOT")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let mice = scan_usb_mice(&root);
        let props: Vec<(Option<String>, Option<String>)> = sys_backends::list_xinput_pointers()
            .into_iter()
            .filter(|d| !d.floating && d.props.contains_key(SPEED_PROP))
            .map(|d| (d.props.get(PROFILE_PROP).cloned(), d.props.get(SPEED_PROP).cloned()))
            .collect();
        let accel = AccelStatus::from_props(&props);
        let hidraw = mice
            .first()
            .map(|m| hidraw_access(&root, &m.hidraw))
            .unwrap_or(HidrawAccess::NoNodes);
        Self::from_parts(mice, accel, hidraw, model)
    }

    pub fn from_parts(
        mice: Vec<UsbMouse>,
        accel: AccelStatus,
        hidraw: HidrawAccess,
        model: &MousePropsModel,
    ) -> Self {
        Self {
            mice,
            accel,
            hidraw,
            scroll_ok: model.caps.scroll_ok,
            scroll_active: model.caps.scroll_active,
            scroll_status: model.caps.scroll_status.clone(),
            middle_paste: model.applied.middle_paste,
        }
    }
}

/// Apply the flat profile with speed 0.00 to every real mouse and keep it for the next sign-in
/// (`pointer_speed` = 6 in the session settings). Dry-run in automation / sandboxes.
pub fn force_pure_flat() -> Result<String, String> {
    if is_apply_blocked() {
        return Ok(
            "Dry-run: would set flat profile + 0.00 speed on every mouse and save it to the session settings."
                .into(),
        );
    }
    let notch = (MOUSE_NOTCHES + 1) / 2;
    sys_backends::set_mouse_speed_notch(notch, false)
        .map(|m| format!("Pure flat 1:1 applied. {m}"))
}

// ---------------------------------------------------------------------------
// Live probe (own X11 connection on a background thread)
// ---------------------------------------------------------------------------

/// Trail points kept for the pad (window coordinates, timestamp).
const TRAIL_MAX: usize = 1024;
/// Trail segments fade out over this long.
const TRAIL_FADE_NS: u64 = 700_000_000;

/// Data shared between the probe thread and the renderer.
pub struct LiveData {
    pub epoch: Instant,
    pub poll: PollingTracker,
    pub flat: FlatnessTracker,
    pub trail: VecDeque<(f32, f32, u64)>,
    /// Flick pad in window pixels (set by the renderer).
    pub pad: Option<(i32, i32, i32, i32)>,
    pub generation: u64,
    pub probe_error: Option<String>,
}

impl Default for LiveData {
    fn default() -> Self {
        Self {
            epoch: Instant::now(),
            poll: PollingTracker::new(),
            flat: FlatnessTracker::default(),
            trail: VecDeque::with_capacity(TRAIL_MAX),
            pad: None,
            generation: 0,
            probe_error: None,
        }
    }
}

impl LiveData {
    pub fn now_ns(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }

    pub fn reset_tests(&mut self) {
        self.poll.reset();
        self.flat.reset();
        self.trail.clear();
        self.generation += 1;
    }

    fn in_pad(&self, x: f64, y: f64) -> bool {
        self.pad.is_some_and(|(px, py, pw, ph)| {
            x >= px as f64 && y >= py as f64 && x < (px + pw) as f64 && y < (py + ph) as f64
        })
    }

    /// One raw packet.
    pub fn on_raw(&mut self, t_ns: u64, dx: f64, dy: f64) {
        self.poll.on_packet(t_ns);
        self.flat.on_raw(dx, dy);
        self.generation += 1;
    }

    /// One pointer motion in window coordinates.
    pub fn on_pointer(&mut self, t_ns: u64, x: f64, y: f64) {
        if self.in_pad(x, y) {
            self.flat.on_pointer(t_ns, x, y);
            if self.trail.len() >= TRAIL_MAX {
                self.trail.pop_front();
            }
            self.trail.push_back((x as f32, y as f32, t_ns));
            self.generation += 1;
        } else {
            self.flat.break_segment();
        }
    }
}

fn lock(m: &Mutex<LiveData>) -> MutexGuard<'_, LiveData> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Background XInput2 reader; dropping it closes its connection (and so its selections).
pub struct EsportsProbe {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl EsportsProbe {
    pub fn start(win: u32, live: Arc<Mutex<LiveData>>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("esports-probe".into())
            .spawn(move || {
                if let Err(e) = probe_loop(win, &live, &stop_t) {
                    lock(&live).probe_error = Some(e);
                }
            })
            .ok();
        Self { stop, handle }
    }
}

impl Drop for EsportsProbe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn probe_loop(win: u32, live: &Mutex<LiveData>, stop: &AtomicBool) -> Result<(), String> {
    let (conn, screen_num) =
        RustConnection::connect(None).map_err(|e| format!("X11 connection failed: {e}"))?;
    let root = conn.setup().roots[screen_num].root;
    let ver = conn
        .xinput_xi_query_version(2, 2)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|_| "XInput2 is not available".to_string())?;
    if (ver.major_version, ver.minor_version) < (2, 1) {
        return Err("XInput 2.1 or newer is needed for raw motion".into());
    }
    let all_masters: u16 = 1;
    conn.xinput_xi_select_events(
        root,
        &[xinput::EventMask {
            deviceid: all_masters,
            mask: vec![XIEventMask::RAW_MOTION],
        }],
    )
    .map_err(|e| e.to_string())?;
    conn.xinput_xi_select_events(
        win,
        &[xinput::EventMask {
            deviceid: all_masters,
            mask: vec![XIEventMask::MOTION | XIEventMask::LEAVE],
        }],
    )
    .map_err(|e| e.to_string())?;
    conn.flush().map_err(|e| e.to_string())?;

    let fd = conn.stream().as_raw_fd();
    let mut vals: Vec<f64> = Vec::with_capacity(8);
    while !stop.load(Ordering::SeqCst) {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut pfd, 1, 100);
        }
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(e) => return Err(format!("X11 connection lost: {e}")),
            };
            let at = Instant::now();
            match ev {
                Event::XinputRawMotion(rm) => {
                    vals.clear();
                    vals.extend(rm.axisvalues_raw.iter().map(fp3232));
                    let (dx, dy) = raw_xy_from_mask(&rm.valuator_mask, &vals);
                    let mut g = lock(live);
                    let t = at.saturating_duration_since(g.epoch).as_nanos() as u64;
                    g.on_raw(t, dx, dy);
                }
                Event::XinputMotion(m) if m.event == win => {
                    let mut g = lock(live);
                    let t = at.saturating_duration_since(g.epoch).as_nanos() as u64;
                    g.on_pointer(t, fp1616(m.event_x), fp1616(m.event_y));
                }
                Event::XinputLeave(_) => lock(live).flat.break_segment(),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Live counters for `--status` (automation can check the probe without a screenshot).
pub fn status_json(ui: &EsportsUi) -> serde_json::Value {
    let g = lock(&ui.live);
    serde_json::json!({
        "probe_running": ui.probe.is_some(),
        "probe_error": g.probe_error,
        "packets": g.poll.packets(),
        "live_hz": (g.poll.live_hz(g.now_ns()) * 10.0).round() / 10.0,
        "peak_hz": (g.poll.peak_hz() * 10.0).round() / 10.0,
        "tier": g.poll.tier(),
        "avg_interval_ms": g.poll.avg_interval_ms(),
        "p99_ms": g.poll.p99_ms(),
        "slow_samples": g.flat.slow.n,
        "fast_samples": g.flat.fast.n,
        "fast_slow_ratio": g.flat.ratio(),
        "gain": g.flat.gain(),
    })
}

/// Esports tab state kept in `MpUiState`.
pub struct EsportsUi {
    pub live: Arc<Mutex<LiveData>>,
    pub probe: Option<EsportsProbe>,
    pub hw: Option<EsportsHw>,
    /// Read the live system when the tab opens (off in unit tests).
    pub autoload: bool,
    last_generation: u64,
    last_paint: Option<Instant>,
}

impl Default for EsportsUi {
    fn default() -> Self {
        Self {
            live: Arc::new(Mutex::new(LiveData::default())),
            probe: None,
            hw: None,
            autoload: false,
            last_generation: 0,
            last_paint: None,
        }
    }
}

/// Frame interval for live updates (about 60 fps).
const FRAME_NS: u128 = 16_000_000;

impl EsportsUi {
    pub fn refresh_hw(&mut self, model: &MousePropsModel) {
        if self.autoload {
            self.hw = Some(EsportsHw::load_live(model));
        }
    }

    /// Run the probe only while the tab is shown.
    pub fn sync_probe(&mut self, active: bool, win: u32) {
        if active && self.probe.is_none() && lock(&self.live).probe_error.is_none() {
            self.probe = Some(EsportsProbe::start(win, Arc::clone(&self.live)));
        } else if !active && self.probe.is_some() {
            self.probe = None;
        }
    }

    fn animating(&self) -> bool {
        let g = lock(&self.live);
        let now = g.now_ns();
        let poll_busy = g
            .poll
            .last_packet_ns()
            .is_some_and(|t| now.saturating_sub(t) < IDLE_NS + 50_000_000);
        let trail_busy = g
            .trail
            .back()
            .is_some_and(|&(_, _, t)| now.saturating_sub(t) < TRAIL_FADE_NS + 50_000_000);
        poll_busy || trail_busy || g.generation != self.last_generation || g.probe_error.is_some() && self.last_paint.is_none()
    }

    /// True when a new live frame is due.
    pub fn frame_due(&mut self) -> bool {
        if self.probe.is_none() || !self.animating() {
            return false;
        }
        self.last_paint
            .is_none_or(|p| p.elapsed().as_nanos() >= FRAME_NS)
    }

    pub fn mark_painted(&mut self) {
        self.last_paint = Some(Instant::now());
        self.last_generation = lock(&self.live).generation;
    }

    /// Poll timeout for the event loop while the tab is shown.
    pub fn poll_timeout_ms(&self) -> i32 {
        if self.probe.is_none() {
            crate::IDLE_HEARTBEAT_MS
        } else if self.animating() {
            16
        } else {
            250
        }
    }

    pub fn reset_tests(&mut self) {
        lock(&self.live).reset_tests();
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

struct EspColors {
    good: (u8, u8, u8),
    warn: (u8, u8, u8),
    bad: (u8, u8, u8),
    pad_bg: (u8, u8, u8),
    grid: (u8, u8, u8),
    grid_major: (u8, u8, u8),
}

impl EspColors {
    fn new(light: bool) -> Self {
        if light {
            Self {
                good: (0x10, 0x7c, 0x10),
                warn: (0xb3, 0x6b, 0x00),
                bad: (0xc5, 0x0f, 0x1f),
                pad_bg: (0xfd, 0xfd, 0xfd),
                grid: (0xec, 0xec, 0xec),
                grid_major: (0xd6, 0xd6, 0xd6),
            }
        } else {
            Self {
                good: (0x4c, 0xd9, 0x64),
                warn: (0xff, 0xb3, 0x2b),
                bad: (0xff, 0x4d, 0x5e),
                pad_bg: (0x12, 0x12, 0x12),
                grid: (0x22, 0x22, 0x22),
                grid_major: (0x33, 0x33, 0x33),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn text_at(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y_top: i32,
    max_x: i32,
    s: &str,
    px: f32,
    role: FontRole,
    rgb: (u8, u8, u8),
    scale: f32,
) -> i32 {
    let (asc, _, lh) = text.line_metrics(px, scale, role);
    let el = text.elide_right(s, (max_x - x).max(0), px, scale, role);
    surf.draw_text(text, x, y_top + asc, max_x, &el, px, scale, role, rgb);
    lh
}

#[allow(clippy::too_many_arguments)]
fn draw_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    rgb: (u8, u8, u8),
    scale: f32,
) {
    let b = sc(1, scale).max(1);
    surf.blend_rect(x, y, w, h, rgb, 40);
    surf.stroke_rect(x, y, w, h, b, rgb);
    let px = 11.5;
    let (asc, _, lh) = text.line_metrics(px, scale, FontRole::UiBold);
    let el = text.elide_right(label, w - sc(12, scale), px, scale, FontRole::UiBold);
    let tw = text.measure_width(&el, px, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        x + ((w - tw) / 2).max(sc(6, scale)),
        y + (h - lh) / 2 + asc,
        x + w - sc(4, scale),
        &el,
        px,
        scale,
        FontRole::UiBold,
        rgb,
    );
}

/// A rectangle in window pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EspRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl EspRect {
    pub fn right(&self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }

    pub fn overlaps(&self, o: &EspRect) -> bool {
        self.x < o.right() && o.x < self.right() && self.y < o.bottom() && o.y < self.bottom()
    }

    pub fn contains(&self, o: &EspRect) -> bool {
        o.x >= self.x && o.y >= self.y && o.right() <= self.right() && o.bottom() <= self.bottom()
    }
}

/// Readout rows beside the flick pad (Raw, Screen, Gain, Slow, Fast, Fast/Slow).
pub const ESP_READOUT_ROWS: i32 = 6;

/// Text sizes the tab layout depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EspMetrics {
    /// Line height of the 11.5 pt readout rows.
    pub row_lh: i32,
    /// Whole `Reset Test` label plus button padding.
    pub reset_need: i32,
    /// Whole `Full proof tool...` label plus button padding.
    pub probe_need: i32,
}

impl EspMetrics {
    pub fn measure(text: &mut TextEngine, loc: &str, scale: f32) -> Self {
        let (_, _, row_lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let pad = sc(16, scale);
        let reset_lbl = crate::l10n::tr_for(loc, "Reset Test");
        let probe_lbl = crate::l10n::tr_for(loc, "Full proof tool...");
        Self {
            row_lh,
            reset_need: text.measure_width(reset_lbl, 12.0, scale, FontRole::UiRegular) + pad,
            probe_need: text.measure_width(probe_lbl, 12.0, scale, FontRole::UiRegular) + pad,
        }
    }
}

/// Where everything on the Esports Pro tab goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EspGeom {
    /// The content box the tab was given.
    pub content: EspRect,
    /// A. Polling Rate & Jitter.
    pub poll_box: EspRect,
    /// B. Raw / Flatness Verifier.
    pub verifier_box: EspRect,
    /// C. Hardware & Kernel Esports Spotter.
    pub spotter_box: EspRect,
    pub pad: EspRect,
    /// The readout column right of the pad (its rows start at `readouts.y`).
    pub readouts: EspRect,
    pub reset: EspRect,
    /// `None` when even its own row is too narrow for the button.
    pub probe: Option<EspRect>,
    pub verdict: EspRect,
    /// Reset and the proof tool share one row (else the proof tool sits under Reset).
    pub one_row: bool,
}

/// Lay out the tab in the content box `(x, y, w, h)`. The verifier box fills the height left
/// by the other two boxes, and grows (pushing the spotter down) when the readouts and the
/// `[ Reset Test ] [ Full proof tool... ]` buttons need more: the verdict badge always sits
/// under both the pad and the buttons.
pub fn esports_geom(x: i32, y: i32, w: i32, h: i32, scale: f32, m: EspMetrics) -> EspGeom {
    let gap = sc(6, scale);
    let a_h = sc(104, scale);
    let c_h = sc(126, scale);
    let badge_h = sc(22, scale);
    let ix = x + sc(10, scale);

    let by = y + a_h + gap;
    let b_fill = (h - a_h - c_h - gap * 2).max(sc(140, scale));
    let pad_x = ix;
    let pad_y = by + sc(20, scale);
    let pad_w = (w * 49 / 100).max(sc(144, scale));

    // Readout column and the buttons at its foot.
    let rx = pad_x + pad_w + sc(10, scale);
    let rmax = x + w - sc(10, scale);
    let btn_h = sc(22, scale);
    let btn_gap = sc(6, scale);
    let row_gap = sc(4, scale);
    let avail = (rmax - rx).max(0);
    let one_row = m.reset_need + btn_gap + m.probe_need <= avail;
    let (reset_w, probe_w) = if one_row {
        (m.reset_need.max(sc(96, scale)).min(avail - btn_gap - m.probe_need), m.probe_need)
    } else {
        (m.reset_need.max(sc(96, scale)).min(avail), m.probe_need.min(avail))
    };
    let rows_h = if one_row { btn_h } else { 2 * btn_h + row_gap };
    let readouts_h = ESP_READOUT_ROWS * m.row_lh;
    let column_h = readouts_h + sc(4, scale) + rows_h;

    // The pad fills the box, and is never shorter than the column beside it. Same parts as the
    // verdict placement below, so fractional scales round to the same total.
    let (verdict_gap, foot) = (sc(6, scale), sc(10, scale));
    let pad_fill = (b_fill - sc(20, scale) - verdict_gap - badge_h - foot).max(sc(60, scale));
    let pad_h = pad_fill.max(column_h);
    let pad = EspRect { x: pad_x, y: pad_y, w: pad_w, h: pad_h };

    let btn_y = pad_y + pad_h - rows_h;
    let reset = EspRect { x: rx, y: btn_y, w: reset_w, h: btn_h };
    let probe = (probe_w >= sc(60, scale)).then(|| {
        let (px, py) = if one_row { (rx + reset_w + btn_gap, btn_y) } else { (rx, btn_y + btn_h + row_gap) };
        EspRect { x: px, y: py, w: probe_w, h: btn_h }
    });

    let stack_bottom = pad
        .bottom()
        .max(reset.bottom())
        .max(probe.map(|p| p.bottom()).unwrap_or(0));
    let verdict = EspRect { x: pad_x, y: stack_bottom + verdict_gap, w: w - sc(20, scale), h: badge_h };
    let b_h = b_fill.max(verdict.bottom() + foot - by);
    let cy = by + b_h + gap;

    EspGeom {
        content: EspRect { x, y, w, h },
        poll_box: EspRect { x, y, w, h: a_h },
        verifier_box: EspRect { x, y: by, w, h: b_h },
        spotter_box: EspRect { x, y: cy, w, h: c_h },
        pad,
        readouts: EspRect { x: rx, y: pad_y, w: (rmax - rx).max(0), h: readouts_h },
        reset,
        probe,
        verdict,
        one_row,
    }
}

/// Render the Esports Pro tab into the content box `(x, y, w, h)`.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_tab_esports(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &MpPalette,
    st: &MpUiState,
    lay: &mut MpLayout,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
) {
    let loc = crate::l10n::view_locale(&st.active_locale);
    let col = EspColors::new(st.light);
    let geom = esports_geom(x, y, w, h, scale, EspMetrics::measure(text, loc, scale));
    let a_h = geom.poll_box.h;
    let mut live = lock(&st.esp.live);
    let now = live.now_ns();
    let hw = st.esp.hw.as_ref();
    let profile_flat = hw.map(|h| h.accel.all_flat()).unwrap_or(!st.model.applied.adaptive_profile);
    let speed = hw
        .map(|h| h.accel.max_abs_speed)
        .unwrap_or_else(|| sys_backends::notch_to_speed(st.model.applied.speed_notch).abs());

    // ---- A. Polling rate & jitter -------------------------------------------------------
    draw_group_box(
        surf,
        text,
        pal,
        x,
        y,
        w,
        a_h,
        crate::l10n::tr_for(loc, "Polling Rate & Jitter (125 \u{2013} 8000 Hz)"),
        scale,
    );
    let ix = x + sc(10, scale);
    let iy = y + sc(20, scale);
    let left_w = sc(162, scale);
    let live_hz = live.poll.live_hz(now);
    let tier = live.poll.tier();
    let target = live.poll.target_ns();
    let big_c = if live_hz > 0.0 { pal.text } else { pal.dim };
    let lh_big = text_at(
        surf,
        text,
        ix,
        iy - sc(2, scale),
        ix + left_w,
        &crate::l10n::tr_esports_hz(loc, live_hz),
        22.0,
        FontRole::UiBold,
        big_c,
        scale,
    );
    let mut ry = iy - sc(2, scale) + lh_big;
    let rows: [(&str, String, (u8, u8, u8)); 4] = [
        (
            crate::l10n::tr_for(loc, "Peak"),
            if live.poll.peak_hz() > 0.0 {
                crate::l10n::tr_esports_hz(loc, live.poll.peak_hz())
            } else {
                "\u{2014}".into()
            },
            pal.text,
        ),
        (
            crate::l10n::tr_for(loc, "Tier"),
            tier.map(|t| crate::l10n::tr_esports_hz_u32(loc, t))
                .unwrap_or_else(|| "\u{2014}".into()),
            if tier.is_some_and(|t| t >= 1000) {
                col.good
            } else if tier.is_some() {
                col.warn
            } else {
                pal.text
            },
        ),
        (
            crate::l10n::tr_for(loc, "Avg interval"),
            live.poll
                .avg_interval_ms()
                .map(|v| crate::l10n::tr_esports_ms(loc, v))
                .unwrap_or_else(|| "\u{2014}".into()),
            pal.text,
        ),
        (
            crate::l10n::tr_for(loc, "P99 spike"),
            live.poll
                .p99_ms()
                .map(|v| crate::l10n::tr_esports_ms(loc, v))
                .unwrap_or_else(|| "\u{2014}".into()),
            match (live.poll.p99_ms(), target) {
                (Some(p), Some(t)) => match classify_interval((p * 1e6) as u64, t) {
                    IntervalClass::Tight => col.good,
                    IntervalClass::Jitter => col.warn,
                    IntervalClass::Drop => col.bad,
                },
                _ => pal.text,
            },
        ),
    ];
    let (_, _, row_lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let poll_k_w = rows
        .iter()
        .map(|(l, _, _)| text.measure_width(l, 11.5, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0)
        .clamp(sc(66, scale), left_w - sc(64, scale));
    for (label, value, vc) in rows.iter() {
        text_at(surf, text, ix, ry, ix + poll_k_w, label, 11.5, FontRole::UiRegular, pal.dim, scale);
        text_at(surf, text, ix + poll_k_w + sc(6, scale), ry, ix + left_w, value, 11.5, FontRole::UiRegular, *vc, scale);
        ry += row_lh;
    }

    // Sparkline
    let sx = ix + left_w + sc(6, scale);
    let sy = iy;
    let sw = x + w - sc(10, scale) - sx;
    let sh = y + a_h - sc(10, scale) - sy;
    let b = sc(1, scale).max(1);
    surf.fill_rect(sx, sy, sw, sh, col.pad_bg);
    surf.stroke_rect(sx, sy, sw, sh, b, pal.field_border);
    let bar_w = sc(2, scale).max(1);
    let inner_w = sw - b * 2;
    let inner_h = sh - b * 2;
    let n_bars = (inner_w / bar_w).max(1) as usize;
    let data = live.poll.recent(n_bars);
    let tgt = target.or_else(|| {
        (!data.is_empty()).then(|| {
            let mut v = data.clone();
            v.sort_unstable();
            v[v.len() / 2].max(1)
        })
    });
    if let Some(t) = tgt {
        // Target interval sits at one third of the height; 3x target and above fills it.
        let line_y = sy + b + inner_h - inner_h / 3;
        let base_x = sx + b + inner_w - data.len() as i32 * bar_w;
        for (i, &iv) in data.iter().enumerate() {
            let frac = (iv as f64 / (t as f64 * 3.0)).clamp(0.02, 1.0);
            let bh = ((inner_h as f64) * frac).round().max(1.0) as i32;
            let c = match classify_interval(iv, t) {
                IntervalClass::Tight => col.good,
                IntervalClass::Jitter => col.warn,
                IntervalClass::Drop => col.bad,
            };
            let bx = base_x + i as i32 * bar_w;
            surf.fill_rect(bx, sy + b + inner_h - bh, (bar_w - if bar_w > 2 { 1 } else { 0 }).max(1), bh, c);
        }
        let dash = sc(4, scale);
        let mut dx = sx + b;
        while dx < sx + b + inner_w {
            surf.fill_rect(dx, line_y, dash.min(sx + b + inner_w - dx), b, pal.accent);
            dx += dash * 2;
        }
        let lbl = match tier {
            Some(t) => crate::l10n::tr_esports_target_ms(loc, t),
            None => crate::l10n::tr_for(loc, "median interval").into(),
        };
        text_at(surf, text, sx + sc(5, scale), sy + sc(3, scale), sx + sw - sc(4, scale), &lbl, 10.5, FontRole::UiRegular, pal.dim, scale);
    } else {
        let msg = if let Some(ref e) = live.probe_error {
            crate::l10n::format_esports_probe_error(loc, e)
        } else {
            crate::l10n::tr_for(loc, "Move the mouse in fast circles").to_string()
        };
        let (asc, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let el = text.elide_right(&msg, sw - sc(12, scale), 11.5, scale, FontRole::UiRegular);
        let tw = text.measure_width(&el, 11.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            sx + (sw - tw) / 2,
            sy + (sh - lh) / 2 + asc,
            sx + sw,
            &el,
            11.5,
            scale,
            FontRole::UiRegular,
            if live.probe_error.is_some() { col.warn } else { pal.dim },
        );
    }

    // ---- B. Flatness verifier --------------------------------------------------------------
    let vb = geom.verifier_box;
    draw_group_box(
        surf,
        text,
        pal,
        vb.x,
        vb.y,
        vb.w,
        vb.h,
        crate::l10n::tr_for(loc, "Raw / Flatness Verifier (1:1 Accel Spotter)"),
        scale,
    );
    let EspRect { x: pad_x, y: pad_y, w: pad_w, h: pad_h } = geom.pad;
    surf.fill_rect(pad_x, pad_y, pad_w, pad_h, col.pad_bg);
    let cell = sc(16, scale).max(4);
    let mut gx = pad_x + cell;
    let mut k = 1;
    while gx < pad_x + pad_w {
        surf.fill_rect(gx, pad_y, b, pad_h, if k % 4 == 0 { col.grid_major } else { col.grid });
        gx += cell;
        k += 1;
    }
    let mut gy = pad_y + cell;
    k = 1;
    while gy < pad_y + pad_h {
        surf.fill_rect(pad_x, gy, pad_w, b, if k % 4 == 0 { col.grid_major } else { col.grid });
        gy += cell;
        k += 1;
    }
    surf.stroke_rect(pad_x, pad_y, pad_w, pad_h, b, pal.field_border);
    live.pad = Some((pad_x, pad_y, pad_w, pad_h));

    // Fading cursor trail
    let fresh: Vec<(f32, f32, u64)> = live
        .trail
        .iter()
        .copied()
        .filter(|&(_, _, t)| now.saturating_sub(t) < TRAIL_FADE_NS)
        .collect();
    if fresh.len() >= 2 {
        if let Some(mut pm) = Pixmap::new(pad_w.max(1) as u32, pad_h.max(1) as u32) {
            let stroke = Stroke {
                width: (2.0 * scale).max(1.5),
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            for pair in fresh.windows(2) {
                let (x0, y0, _) = pair[0];
                let (x1, y1, t1) = pair[1];
                let age = now.saturating_sub(t1) as f32 / TRAIL_FADE_NS as f32;
                let alpha = ((1.0 - age).clamp(0.0, 1.0) * 255.0) as u8;
                if alpha == 0 {
                    continue;
                }
                let mut pb = PathBuilder::new();
                pb.move_to(x0 - pad_x as f32, y0 - pad_y as f32);
                pb.line_to(x1 - pad_x as f32, y1 - pad_y as f32);
                if let Some(path) = pb.finish() {
                    let mut paint = Paint {
                        anti_alias: true,
                        ..Paint::default()
                    };
                    paint.set_color(Color::from_rgba8(pal.accent.0, pal.accent.1, pal.accent.2, alpha));
                    pm.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                }
            }
            blit_skia_pixmap(surf, pad_x, pad_y, &pm);
        }
    } else {
        let hint = crate::l10n::tr_for(loc, "Sweep slowly, then flick fast");
        let (asc, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let max_hw = (pad_w - sc(12, scale)).max(sc(40, scale));
        let tw = text.measure_width(hint, 11.5, scale, FontRole::UiRegular);
        if tw <= max_hw {
            surf.draw_text(
                text,
                pad_x + (pad_w - tw) / 2,
                pad_y + (pad_h - lh) / 2 + asc,
                pad_x + pad_w - sc(4, scale),
                hint,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
        } else {
            let lines = crate::render::wrap_lines(text, hint, max_hw, 11.5, scale, FontRole::UiRegular, 3);
            let shown = &lines[..lines.len().min(2)];
            let total_h = lh * shown.len() as i32;
            let start_y = pad_y + (pad_h - total_h) / 2 + asc;
            for (i, line) in shown.iter().enumerate() {
                let line_s = if i + 1 == shown.len() && lines.len() > 2 {
                    text.elide_right(line, max_hw, 11.5, scale, FontRole::UiRegular)
                } else {
                    line.clone()
                };
                let lw = text.measure_width(&line_s, 11.5, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    pad_x + ((pad_w - lw) / 2).max(sc(4, scale)),
                    start_y + i as i32 * lh,
                    pad_x + pad_w - sc(4, scale),
                    &line_s,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
            }
        }
    }

    // Readouts
    let fl = &live.flat;
    let rx = geom.readouts.x;
    let rmax = geom.readouts.right();
    let mut yy = geom.readouts.y;
    let gain_s = |g: Option<f64>| g.map(|v| format!("{v:.2}x")).unwrap_or_else(|| "\u{2014}".into());
    let sampled = fl.slow.n + fl.fast.n > 0 || fl.last_speed_cpms > 0.0;
    let delta = |d: (f64, f64), prec: usize| {
        if sampled {
            format!("{:+.*}, {:+.*}", prec, d.0, prec, d.1)
        } else {
            "\u{2014}".to_string()
        }
    };
    let readouts: [(&str, String); ESP_READOUT_ROWS as usize] = [
        (crate::l10n::tr_for(loc, "Raw \u{0394}"), delta(fl.last_raw, 0)),
        (crate::l10n::tr_for(loc, "Screen \u{0394}"), delta(fl.last_ptr, 1)),
        (crate::l10n::tr_for(loc, "Gain"), gain_s(fl.gain())),
        (
            crate::l10n::tr_for(loc, "Slow"),
            format!("{} \u{00b7} {}/{}", gain_s(fl.slow.gain()), fl.slow.n.min(999), FLAT_MIN_SAMPLES),
        ),
        (
            crate::l10n::tr_for(loc, "Fast"),
            format!("{} \u{00b7} {}/{}", gain_s(fl.fast.gain()), fl.fast.n.min(999), FLAT_MIN_SAMPLES),
        ),
        (crate::l10n::tr_for(loc, "Fast/Slow"), gain_s(fl.ratio())),
    ];
    let avail_ro = (rmax - rx).max(sc(100, scale));
    let measured_ro = readouts
        .iter()
        .map(|(l, _)| text.measure_width(l, 11.5, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let lbl_w = (measured_ro + sc(6, scale)).clamp(sc(60, scale), (avail_ro - sc(70, scale)).max(sc(60, scale)));
    for (label, value) in readouts.iter() {
        text_at(surf, text, rx, yy, rx + lbl_w - sc(4, scale), label, 11.5, FontRole::UiRegular, pal.dim, scale);
        text_at(surf, text, rx + lbl_w, yy, rmax, value, 11.5, FontRole::UiRegular, pal.text, scale);
        yy += row_lh;
    }
    // `[ Reset Test ] [ Full proof tool... ]` at the foot of the pad. When both whole labels do not
    // fit on one row (long translations, narrow windows), the proof tool goes on its own row under
    // Reset instead of being cut; `esports_geom` keeps the verdict badge under both rows.
    let reset_lbl = crate::l10n::tr_for(loc, "Reset Test");
    let probe_lbl = crate::l10n::tr_for(loc, "Full proof tool...");
    let r = geom.reset;
    draw_button(
        surf,
        text,
        &mut lay.hits,
        pal,
        "btn:esp_reset",
        reset_lbl,
        r.x,
        r.y,
        r.w,
        r.h,
        true,
        false,
        st.hover_id.as_deref() == Some("btn:esp_reset"),
        scale,
    );
    // Proof tool: kernel µs stamps, delivery latency, VBlank proof.
    if let Some(p) = geom.probe {
        draw_button(
            surf,
            text,
            &mut lay.hits,
            pal,
            PROBE_BTN,
            probe_lbl,
            p.x,
            p.y,
            p.w,
            p.h,
            true,
            false,
            st.hover_id.as_deref() == Some(PROBE_BTN),
            scale,
        );
    }

    let verdict = fl.verdict(profile_flat, speed);
    let badge_c = match verdict {
        FlatVerdict::Collecting { .. } => pal.dim,
        FlatVerdict::Verified { .. } => col.good,
        FlatVerdict::Accel { .. } => col.bad,
        FlatVerdict::Scaled { .. } => col.warn,
    };
    let vr = geom.verdict;
    draw_badge(
        surf,
        text,
        vr.x,
        vr.y,
        vr.w,
        vr.h,
        &crate::l10n::tr_esports_verdict(loc, &verdict),
        badge_c,
        scale,
    );
    drop(live);

    // ---- C. Hardware & kernel checklist -------------------------------------------------------
    let EspRect { y: cy, h: c_h, .. } = geom.spotter_box;
    draw_group_box(
        surf,
        text,
        pal,
        x,
        cy,
        w,
        c_h,
        crate::l10n::tr_for(loc, "Hardware & Kernel Esports Spotter"),
        scale,
    );
    let row_h = sc(15, scale);
    let mut ry = cy + sc(18, scale);
    let dot = sc(7, scale).max(3);
    let l_dev = crate::l10n::tr_for(loc, "Device");
    let l_bus = crate::l10n::tr_for(loc, "USB bus");
    let l_acc = crate::l10n::tr_for(loc, "Accel");
    let l_pwr = crate::l10n::tr_for(loc, "USB power");
    let l_hid = crate::l10n::tr_for(loc, "HID access");
    let l_scr = crate::l10n::tr_for(loc, "Scroll / paste");
    let lbl_tw = [l_dev, l_bus, l_acc, l_pwr, l_hid, l_scr]
        .iter()
        .map(|s| text.measure_width(s, 11.5, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let label_w = (dot + sc(6, scale) + lbl_tw + sc(6, scale)).clamp(sc(78, scale), w * 38 / 100);
    let row = |surf: &mut ShmSurface, text: &mut TextEngine, ry: i32, label: &str, value: &str, c: (u8, u8, u8), max_x: i32| {
        surf.fill_rect(ix, ry + (row_h - dot) / 2, dot, dot, c);
        text_at(surf, text, ix + dot + sc(6, scale), ry, ix + label_w, label, 11.5, FontRole::UiRegular, pal.dim, scale);
        text_at(surf, text, ix + label_w + sc(4, scale), ry, max_x, value, 11.5, FontRole::UiRegular, pal.text, scale);
    };
    let vmax = x + w - sc(10, scale);
    let mouse = hw.and_then(|h| h.mice.first());
    // Device
    let (dev_s, dev_c) = match (hw, mouse) {
        (None, _) => (crate::l10n::tr_for(loc, "Not scanned").to_string(), pal.dim),
        (Some(_), None) => (crate::l10n::tr_for(loc, "No USB mouse or receiver found").to_string(), col.warn),
        (Some(h), Some(m)) => (
            crate::l10n::format_esports_device(loc, &m.display_name(), &m.vid_pid(), h.mice.len().saturating_sub(1)),
            col.good,
        ),
    };
    row(surf, text, ry, l_dev, &dev_s, dev_c, vmax);
    ry += row_h;
    // Bus speed
    let (bus_s, bus_c) = match mouse {
        None => ("\u{2014}".to_string(), pal.dim),
        Some(m) => {
            let (cls, lbl) = m.bus();
            let c = match cls {
                BusClass::Super | BusClass::High => col.good,
                BusClass::Full | BusClass::Low => col.warn,
                BusClass::Unknown => pal.dim,
            };
            (crate::l10n::tr_esports_bus_label(loc, &lbl), c)
        }
    };
    // Match widths of [USB Ports] and [Force Pure Flat 1:1] and space rows >= fbh + 4px apart.
    let usb_lbl = crate::l10n::tr_for(loc, "USB Ports");
    let flat_lbl = crate::l10n::tr_for(loc, "Force Pure Flat 1:1");
    let max_btn_w = (vmax - ix - label_w - sc(44, scale)).max(sc(68, scale));
    let shared_bw = (text
        .measure_width(flat_lbl, 12.0, scale, FontRole::UiRegular)
        .max(text.measure_width(usb_lbl, 12.0, scale, FontRole::UiRegular))
        + sc(16, scale))
    .clamp(sc(110, scale), max_btn_w);
    let fbw = shared_bw;
    let ubw = shared_bw;
    let fbh = sc(18, scale);
    let btn_step = (fbh + sc(4, scale)).max(row_h);
    row(surf, text, ry, l_bus, &bus_s, bus_c, vmax - ubw - sc(6, scale));
    draw_button(
        surf,
        text,
        &mut lay.hits,
        pal,
        USB_PORTS_BTN,
        usb_lbl,
        vmax - ubw,
        ry + (row_h - fbh) / 2,
        ubw,
        fbh,
        true,
        false,
        st.hover_id.as_deref() == Some(USB_PORTS_BTN),
        scale,
    );
    ry += btn_step;
    // Acceleration
    let (acc_s, acc_c) = match hw {
        None => ("\u{2014}".to_string(), pal.dim),
        Some(h) if h.accel.devices == 0 => (crate::l10n::tr_for(loc, "No libinput mouse").to_string(), pal.dim),
        Some(h) if h.accel.is_pure_flat() => (crate::l10n::tr_for(loc, "Pure Flat (0.00)").to_string(), col.good),
        Some(h) => (
            crate::l10n::format_esports_accel_scaled(loc, h.accel.flat, h.accel.devices, h.accel.max_abs_speed),
            col.bad,
        ),
    };
    row(surf, text, ry, l_acc, &acc_s, acc_c, vmax - fbw - sc(6, scale));
    draw_button(
        surf,
        text,
        &mut lay.hits,
        pal,
        "btn:esp_flat",
        flat_lbl,
        vmax - fbw,
        ry + (row_h - fbh) / 2,
        fbw,
        fbh,
        true,
        false,
        st.hover_id.as_deref() == Some("btn:esp_flat"),
        scale,
    );
    ry += btn_step;
    // USB power
    let (pw_s, pw_c) = match mouse.and_then(|m| m.power_control.as_deref()) {
        None => ("\u{2014}".to_string(), pal.dim),
        Some("on") => (crate::l10n::tr_for(loc, "Always Awake (on)").to_string(), col.good),
        Some(other) => (crate::l10n::format_esports_autosuspend(loc, other), col.warn),
    };
    row(surf, text, ry, l_pwr, &pw_s, pw_c, vmax);
    ry += row_h;
    // Raw HID access
    let (hid_s, hid_c) = match hw.map(|h| h.hidraw) {
        None => ("\u{2014}".to_string(), pal.dim),
        Some(access) => {
            let c = match access {
                HidrawAccess::Ready => col.good,
                HidrawAccess::NoNodes => pal.dim,
                HidrawAccess::Partial { .. } | HidrawAccess::Denied => col.warn,
            };
            (crate::l10n::format_esports_hidraw_string(loc, access), c)
        }
    };
    row(surf, text, ry, l_hid, &hid_s, hid_c, vmax);
    ry += row_h;
    // Scroll & middle paste
    let (sp_s, sp_c) = match hw {
        None => ("\u{2014}".to_string(), pal.dim),
        Some(h) => {
            let (s, good) = scroll_paste_row(loc, h);
            (s, if good { col.good } else { col.warn })
        }
    };
    row(surf, text, ry, l_scr, &sp_s, sp_c, vmax);
    lay.esports = Some(geom);
}

/// The `Scroll / paste` spotter row: its text and whether it is green (the wheel helper is
/// scaling the wheel and middle-click paste is off).
pub fn scroll_paste_row(loc: &str, h: &EsportsHw) -> (String, bool) {
    let paste = crate::l10n::tr_for(loc, if h.middle_paste { "paste on" } else { "paste off" });
    // Translate the whole status first (its pieces are not phrases of their own), then keep the
    // first part: "Helper running · 3 lines/notch · driver patched" -> "Helper running".
    let full = crate::l10n::tr_scroll_status(loc, h.scroll_status.trim());
    let scroll = full.split(" \u{00b7} ").next().unwrap_or("").trim();
    let scroll = if scroll.is_empty() {
        crate::l10n::tr_for(loc, "Wheel helper unknown").to_string()
    } else {
        scroll.to_string()
    };
    (format!("{scroll} \u{00b7} {paste}"), h.scroll_active && !h.middle_paste)
}

/// `[ USB Ports ]` next to the USB bus row: opens Settings > Devices > USB.
pub const USB_PORTS_BTN: &str = "btn:esp_usb";
/// What the USB Ports button runs.
pub const USB_PORTS_ARGS: &[&str] = &["--page", "usb"];

/// `[ Full proof tool... ]` next to Reset Test: opens `nfua-latency-probe` on its Input tab.
pub const PROBE_BTN: &str = "btn:esp_probe";
/// What the proof tool button runs.
pub const PROBE_ARGS: &[&str] = &["--tab", "input"];

/// Hit ids handled by this tab; returns `(repaint, close)` when the id was ours.
pub(super) fn activate(st: &mut MpUiState, id: &str) -> Option<(bool, bool)> {
    match id {
        PROBE_BTN => {
            // The tester here stops with the tab; the probe has its own reader.
            st.message = crate::backends::spawn_external("nfua-latency-probe", PROBE_ARGS);
            st.message_err = false;
            Some((true, false))
        }
        USB_PORTS_BTN => {
            st.message = crate::backends::spawn_external("nfua-settings", USB_PORTS_ARGS);
            st.message_err = false;
            Some((true, false))
        }
        "btn:esp_reset" => {
            st.esp.reset_tests();
            st.message = "Polling and flatness tests reset.".into();
            st.message_err = false;
            Some((true, false))
        }
        "btn:esp_flat" => {
            match force_pure_flat() {
                Ok(msg) => {
                    let dry = msg.starts_with("Dry-run");
                    st.message = msg;
                    st.message_err = false;
                    if !dry {
                        let notch = (MOUSE_NOTCHES + 1) / 2;
                        for v in [&mut st.model.applied, &mut st.model.draft] {
                            v.speed_notch = notch;
                            v.adaptive_profile = false;
                        }
                        let model = &st.model;
                        st.esp.refresh_hw(model);
                    }
                }
                Err(e) => {
                    st.message = format!("Could not force flat: {e}");
                    st.message_err = true;
                }
            }
            Some((true, false))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// Simulate a stroke at `speed` counts/ms with pointer gain `gain(speed)`.
    fn stroke(f: &mut FlatnessTracker, t0: u64, speed: f64, ms: u64, gain: f64) -> u64 {
        let mut t = t0;
        let (mut x, mut y) = (100.0, 100.0);
        f.on_pointer(t, x, y);
        for _ in 0..ms {
            t += MS;
            let d = speed; // counts this millisecond, diagonal 3:4
            let (dx, dy) = (d * 0.6, d * 0.8);
            f.on_raw(dx, dy);
            x += dx * gain;
            y += dy * gain;
            f.on_pointer(t, x, y);
        }
        f.break_segment();
        t
    }

    #[test]
    fn flat_pointer_is_verified_and_accel_is_caught() {
        let mut f = FlatnessTracker::default();
        assert!(matches!(f.verdict(true, 0.0), FlatVerdict::Collecting { slow: 0, fast: 0 }));
        assert_eq!(f.verdict(true, 0.0).label(), "Sweep slowly, then flick fast inside the pad...");
        let t = stroke(&mut f, 0, 1.0, 100, 1.0);
        stroke(&mut f, t + 500 * MS, 20.0, 100, 1.0);
        assert!(f.slow.n >= FLAT_MIN_SAMPLES && f.fast.n >= FLAT_MIN_SAMPLES);
        let v = f.verdict(true, 0.0);
        assert!(matches!(v, FlatVerdict::Verified { .. }), "{v:?}");
        assert_eq!(v.label(), "VERIFIED 1:1 FLAT \u{2014} ZERO ACCEL");
        // Same samples but libinput says the speed is scaled.
        assert!(matches!(f.verdict(true, 0.4), FlatVerdict::Scaled { .. }));
        // Profile adaptive is never "verified".
        assert!(matches!(f.verdict(false, 0.0), FlatVerdict::Accel { .. }));

        // Accelerated: fast strokes move the pointer 1.6x further.
        let mut a = FlatnessTracker::default();
        let t = stroke(&mut a, 0, 1.0, 100, 0.9);
        stroke(&mut a, t + 500 * MS, 20.0, 100, 1.6);
        match a.verdict(true, 0.0) {
            FlatVerdict::Accel { ratio } => assert!((ratio - 1.6 / 0.9).abs() < 0.02, "{ratio}"),
            v => panic!("expected accel, got {v:?}"),
        }
        assert!(a.verdict(true, 0.0).label().starts_with("ACCELERATION DETECTED (Fast/Slow = 1.78x)"));

        // Flat but scaled by a constant (speed slider moved): ratio 1, gain 0.5.
        let mut s = FlatnessTracker::default();
        let t = stroke(&mut s, 0, 1.0, 100, 0.5);
        stroke(&mut s, t + 500 * MS, 20.0, 100, 0.5);
        assert_eq!(s.verdict(true, 0.0).label(), "SPEED SCALED (Gain = 0.50x)");

        f.reset();
        assert_eq!(f.slow, GainBucket::default());
    }

    #[test]
    fn flatness_segments_ignore_pauses_and_middle_speeds() {
        let mut f = FlatnessTracker::default();
        f.on_raw(5.0, 5.0); // before any pointer event: ignored
        assert!(f.on_pointer(0, 0.0, 0.0).is_none());
        f.on_raw(1.0, 0.0);
        assert!(f.on_pointer(2 * MS, 1.0, 0.0).is_none(), "segment too short");
        f.on_raw(4.0, 0.0);
        assert_eq!(f.on_pointer(6 * MS, 5.0, 0.0), Some(SpeedBucket::Slow));
        f.on_raw(100.0, 0.0);
        assert!(f.on_pointer(200 * MS, 105.0, 0.0).is_none(), "pause");
        f.on_raw(25.0, 0.0);
        assert_eq!(f.on_pointer(205 * MS, 130.0, 0.0), Some(SpeedBucket::Middle));
        assert_eq!(f.slow.n, 1);
        assert_eq!(f.fast.n, 0);
    }

    #[test]
    fn back_and_forth_flicks_still_count_as_fast() {
        let mut f = FlatnessTracker::default();
        let mut t = 0;
        let mut x = 500.0;
        f.on_pointer(t, x, 100.0);
        for i in 0..120 {
            let d = if (i / 3) % 2 == 0 { 25.0 } else { -25.0 };
            t += MS;
            f.on_raw(d, 0.0);
            x += d;
            f.on_pointer(t, x, 100.0);
        }
        assert!(f.fast.n >= 20, "fast samples {}", f.fast.n);
        assert!((f.fast.gain().unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(f.last_raw, (-25.0, 0.0));
        assert_eq!(f.last_ptr, (-25.0, 0.0));
    }

    #[test]
    fn raw_valuators_follow_the_mask() {
        assert_eq!(raw_xy_from_mask(&[0b11], &[3.0, -4.0]), (3.0, -4.0));
        assert_eq!(raw_xy_from_mask(&[0b10], &[-7.0]), (0.0, -7.0));
        assert_eq!(raw_xy_from_mask(&[0b01], &[2.5]), (2.5, 0.0));
        assert_eq!(raw_xy_from_mask(&[0b1111], &[1.0, 2.0, 9.0, 9.0]), (1.0, 2.0));
        assert_eq!(raw_xy_from_mask(&[0b1100], &[9.0, 9.0]), (0.0, 0.0));
        assert_eq!(raw_xy_from_mask(&[], &[]), (0.0, 0.0));
        let v = xinput::Fp3232 { integral: -2, frac: 1 << 31 };
        assert_eq!(fp3232(&v), -1.5);
        assert_eq!(fp1616(3 << 16 | 0x8000), 3.5);
    }

    fn tmp(tag: &str) -> PathBuf {
        let p = env::temp_dir().join(format!("nfua-esports-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    #[test]
    fn usb_scan_finds_mice_receivers_and_hidraw() {
        let root = tmp("usb");
        let devs = root.join("sys/bus/usb/devices");
        // 1-2: boot-protocol mouse on a full-speed bus, autosuspend on.
        let d = devs.join("1-2");
        write(&d.join("idVendor"), "1234\n");
        write(&d.join("idProduct"), "0001\n");
        write(&d.join("manufacturer"), "Example\n");
        write(&d.join("product"), "Example Optical Mouse\n");
        write(&d.join("speed"), "12\n");
        write(&d.join("power/control"), "auto\n");
        write(&d.join("1-2:1.0/bInterfaceClass"), "03\n");
        write(&d.join("1-2:1.0/bInterfaceProtocol"), "02\n");
        write(&d.join("1-2:1.0/0003:1234:0001.0001/hidraw/hidraw3/dev"), "241:3\n");
        // 3-1: report-protocol high-rate receiver, found via REL_X/REL_Y.
        let r = devs.join("3-1");
        write(&r.join("idVendor"), "abcd\n");
        write(&r.join("idProduct"), "8000\n");
        write(&r.join("product"), "Wireless Receiver\n");
        write(&r.join("speed"), "480\n");
        write(&r.join("power/control"), "on\n");
        write(&r.join("3-1:1.0/bInterfaceClass"), "03\n");
        write(&r.join("3-1:1.0/bInterfaceProtocol"), "00\n");
        write(&r.join("3-1:1.0/0003:ABCD:8000.0002/input/input9/capabilities/rel"), "1943\n");
        write(&r.join("3-1:1.0/0003:ABCD:8000.0002/hidraw/hidraw5/dev"), "241:5\n");
        write(&r.join("3-1:1.1/bInterfaceClass"), "03\n");
        write(&r.join("3-1:1.1/0003:ABCD:8000.0003/hidraw/hidraw6/dev"), "241:6\n");
        // 2-1: keyboard only (no REL_X/REL_Y), and a hub.
        let k = devs.join("2-1");
        write(&k.join("idVendor"), "5555\n");
        write(&k.join("idProduct"), "0002\n");
        write(&k.join("speed"), "12\n");
        write(&k.join("2-1:1.0/bInterfaceClass"), "03\n");
        write(&k.join("2-1:1.0/bInterfaceProtocol"), "01\n");
        write(&k.join("2-1:1.0/0003:5555:0002.0004/input/input2/capabilities/rel"), "1040\n");
        write(&devs.join("usb1/idVendor"), "1d6b\n");
        write(&devs.join("usb1/1-0:1.0/bInterfaceClass"), "09\n");

        let mice = scan_usb_mice(&root);
        assert_eq!(mice.len(), 2, "{mice:?}");
        assert_eq!(mice[0].sysname, "3-1", "fastest bus first");
        assert_eq!(mice[0].vid_pid(), "abcd:8000");
        assert_eq!(mice[0].display_name(), "Wireless Receiver");
        assert_eq!(mice[0].hidraw, vec!["hidraw5".to_string(), "hidraw6".to_string()]);
        assert_eq!(mice[0].bus().0, BusClass::High);
        assert_eq!(mice[0].bus().1, "480 Mbps (USB 2.0 High-Speed)");
        assert_eq!(mice[0].power_control.as_deref(), Some("on"));
        assert_eq!(mice[1].display_name(), "Example Optical Mouse");
        assert_eq!(mice[1].bus().0, BusClass::Full);
        assert!(mice[1].bus().1.contains("capped at 1000 Hz"));
        assert_eq!(mice[1].power_control.as_deref(), Some("auto"));

        // hidraw access through <root>/dev
        write(&root.join("dev/hidraw5"), "");
        write(&root.join("dev/hidraw6"), "");
        assert_eq!(hidraw_access(&root, &mice[0].hidraw), HidrawAccess::Ready);
        assert_eq!(
            hidraw_access(&root, &["hidraw5".into(), "hidraw99".into()]),
            HidrawAccess::Partial { ok: 1, total: 2 }
        );
        assert_eq!(hidraw_access(&root, &mice[1].hidraw), HidrawAccess::Denied);
        assert_eq!(hidraw_access(&root, &[]), HidrawAccess::NoNodes);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bus_speed_and_rel_caps() {
        assert_eq!(classify_usb_speed("5000").0, BusClass::Super);
        assert_eq!(classify_usb_speed("480").0, BusClass::High);
        assert_eq!(classify_usb_speed("12").0, BusClass::Full);
        assert_eq!(classify_usb_speed("1.5").0, BusClass::Low);
        assert!(classify_usb_speed("1.5").1.contains("125 Hz"));
        assert_eq!(classify_usb_speed("").0, BusClass::Unknown);
        assert!(rel_caps_have_xy("103"));
        assert!(rel_caps_have_xy("0 1943"));
        assert!(!rel_caps_have_xy("1040"));
        assert!(!rel_caps_have_xy(""));
    }

    #[test]
    fn accel_status_from_libinput_props() {
        assert!(profile_is_flat("0, 1, 0"));
        assert!(profile_is_flat("0, 1"));
        assert!(!profile_is_flat("1, 0, 0"));
        assert!(!profile_is_flat("0, 0, 1"));
        let flat = AccelStatus::from_props(&[
            (Some("0, 1, 0".into()), Some("0.000000".into())),
            (Some("0, 1".into()), Some("-0.000000".into())),
        ]);
        assert!(flat.is_pure_flat());
        let mixed = AccelStatus::from_props(&[
            (Some("0, 1, 0".into()), Some("0.000000".into())),
            (Some("1, 0, 0".into()), Some("0.400000".into())),
        ]);
        assert_eq!(mixed.flat, 1);
        assert!(!mixed.all_flat());
        assert!((mixed.max_abs_speed - 0.4).abs() < 1e-9);
        let scaled = AccelStatus::from_props(&[(Some("0, 1, 0".into()), Some("-0.2".into()))]);
        assert!(scaled.all_flat() && !scaled.is_pure_flat());
        assert!(!AccelStatus::default().is_pure_flat());
    }

    #[test]
    fn force_pure_flat_is_a_dry_run_in_tests() {
        env::set_var("NFUA_SETTINGS_DRY_RUN", "1");
        let msg = force_pure_flat().unwrap();
        assert!(msg.starts_with("Dry-run"), "{msg}");
    }

    #[test]
    fn live_data_only_counts_pointer_inside_the_pad() {
        let mut d = LiveData {
            pad: Some((100, 100, 200, 100)),
            ..LiveData::default()
        };
        d.on_pointer(0, 10.0, 10.0);
        assert!(d.trail.is_empty());
        d.on_pointer(MS, 150.0, 150.0);
        d.on_raw(2 * MS, 3.0, 0.0);
        d.on_pointer(7 * MS, 153.0, 150.0);
        assert_eq!(d.trail.len(), 2);
        assert_eq!(d.flat.slow.n, 1);
        assert_eq!(d.poll.packets(), 1);
        d.reset_tests();
        assert!(d.trail.is_empty());
        assert_eq!(d.poll.packets(), 0);
    }

    #[test]
    fn spotter_scroll_row_is_green_only_while_the_wheel_helper_works() {
        let hw = |active: bool, status: &str, paste: bool| EsportsHw {
            mice: Vec::new(),
            accel: AccelStatus::default(),
            hidraw: HidrawAccess::NoNodes,
            scroll_ok: active,
            scroll_active: active,
            scroll_status: status.into(),
            middle_paste: paste,
        };
        let running = hw(true, "Helper running \u{00b7} 3 lines/notch \u{00b7} driver patched", false);
        assert_eq!(scroll_paste_row("en", &running), ("Helper running \u{00b7} paste off".to_string(), true));
        let (uk, good) = scroll_paste_row("uk", &running);
        assert!(good && uk.starts_with("Помічник працює"), "{uk}");
        assert!(!scroll_paste_row("en", &hw(true, "Helper running \u{00b7} 3 lines/notch", true)).1, "paste on warns");
        let (txt, good) = scroll_paste_row("en", &hw(false, "Wheel helper (nfua-scroll-watch) is not installed", false));
        assert!(!good && txt.starts_with("Wheel helper (nfua-scroll-watch) is not installed"), "{txt}");
        let (uk, _) = scroll_paste_row("uk", &hw(false, "Wheel helper (nfua-scroll-watch) is not installed", false));
        assert!(uk.contains("не встановлено"), "{uk}");
        assert!(!scroll_paste_row("en", &hw(false, "Wheel scaling is off (1 step per notch)", false)).1);
    }

    /// Every rule the verifier box keeps, whatever the scale, width and labels.
    fn assert_verifier_geom(g: &EspGeom, scale: f32, tag: &str) {
        let gap = sc(6, scale);
        let vb = g.verifier_box;
        let probe = g.probe.unwrap_or_else(|| panic!("{tag}: Full proof tool hidden"));
        let v = g.verdict;
        // The verdict sits strictly under the pad and both buttons, a gap below the lowest one.
        let stack = g.pad.bottom().max(g.reset.bottom()).max(probe.bottom());
        assert!(v.y >= stack + gap, "{tag}: verdict {v:?} not below the stack (bottom {stack})");
        for (name, r) in [("Reset Test", g.reset), ("Full proof tool", probe), ("pad", g.pad)] {
            assert!(!v.overlaps(&r), "{tag}: verdict {v:?} overlaps {name} {r:?}");
        }
        assert!(!g.reset.overlaps(&probe), "{tag}: buttons overlap {:?} {probe:?}", g.reset);
        if g.one_row {
            assert!(probe.y == g.reset.y && probe.x >= g.reset.right(), "{tag}: one row {:?} {probe:?}", g.reset);
        } else {
            assert!(probe.x == g.reset.x && probe.y >= g.reset.bottom(), "{tag}: stacked {:?} {probe:?}", g.reset);
        }
        // Readouts end above the buttons; the buttons stay right of the pad.
        assert!(g.readouts.bottom() <= g.reset.y, "{tag}: readouts {:?} reach the buttons {:?}", g.readouts, g.reset);
        assert!(g.reset.x >= g.pad.right(), "{tag}: Reset {:?} on the pad {:?}", g.reset, g.pad);
        // Everything lives inside the group box, under its title.
        for (name, r) in [("pad", g.pad), ("Reset Test", g.reset), ("Full proof tool", probe), ("verdict", v)] {
            assert!(vb.contains(&r), "{tag}: {name} {r:?} outside the verifier box {vb:?}");
        }
        assert!(g.pad.y >= vb.y + sc(18, scale), "{tag}: pad under the group title");
        assert!(v.bottom() < vb.bottom(), "{tag}: verdict {v:?} on the box border {vb:?}");
        // The boxes stack top to bottom with a gap and never overlap.
        assert!(g.poll_box.bottom() + gap <= vb.y, "{tag}: polling box {:?} into verifier {vb:?}", g.poll_box);
        assert!(vb.bottom() + gap <= g.spotter_box.y, "{tag}: verifier {vb:?} into spotter {:?}", g.spotter_box);
        assert!(!vb.overlaps(&g.spotter_box) && !vb.overlaps(&g.poll_box), "{tag}: boxes overlap");
        // The spotter only leaves the content box when the verifier could not be any smaller.
        if g.spotter_box.bottom() > g.content.bottom() {
            assert_eq!(v.bottom() + sc(10, scale), vb.bottom(), "{tag}: verifier grew more than needed");
        }
    }

    #[test]
    fn verifier_verdict_never_covers_the_reset_and_proof_buttons() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        for loc in ["en", "uk"] {
            let (mut one_row, mut stacked) = (0, 0);
            for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
                let m = EspMetrics::measure(&mut text, loc, scale);
                if loc == "uk" {
                    assert_ne!(crate::l10n::tr_for(loc, "Full proof tool..."), "Full proof tool...");
                }
                // Content widths from narrower than the smallest window up to a wide one, and
                // heights from cramped to tall (logical pixels).
                for lw in [300, 340, 384, 404, 444, 520, 640, 900] {
                    for lh in [260, 380, 410, 436, 520, 760] {
                        let (x, y) = (sc(18, scale), sc(42, scale));
                        let g = esports_geom(x, y, sc(lw, scale), sc(lh, scale), scale, m);
                        let tag = format!("{loc} {scale}x {lw}x{lh}");
                        assert_verifier_geom(&g, scale, &tag);
                        if g.one_row {
                            one_row += 1;
                        } else {
                            stacked += 1;
                        }
                        // Tall enough: the three boxes fill the content box exactly.
                        let need = g.verdict.bottom() + sc(10, scale) - g.verifier_box.y;
                        if sc(lh, scale) - g.poll_box.h - g.spotter_box.h - 2 * sc(6, scale) >= need {
                            assert_eq!(g.spotter_box.bottom(), g.content.bottom(), "{tag}: boxes fill the tab");
                        }
                    }
                }
            }
            assert!(one_row > 0 && stacked > 0, "{loc}: one-row {one_row}, stacked {stacked}");
        }
    }

    #[test]
    fn verifier_geom_grows_the_box_for_stacked_buttons() {
        let scale = 2.0;
        let m = EspMetrics { row_lh: sc(14, scale), reset_need: sc(90, scale), probe_need: sc(150, scale) };
        let (w, h) = (sc(384, scale), sc(410, scale));
        let g = esports_geom(0, 0, w, h, scale, m);
        assert!(!g.one_row, "labels this long stack");
        assert_verifier_geom(&g, scale, "stacked 2x");
        // The same box with short labels fits on one row and keeps the old height.
        let short = EspMetrics { reset_need: sc(70, scale), probe_need: sc(80, scale), ..m };
        let g1 = esports_geom(0, 0, w, h, scale, short);
        assert!(g1.one_row);
        assert_verifier_geom(&g1, scale, "one row 2x");
        assert_eq!(g1.verifier_box.h, h - sc(104, scale) - sc(126, scale) - 2 * sc(6, scale));
        // Stacking pushes the spotter down by exactly the extra the verifier box needed.
        assert_eq!(g.spotter_box.y - g1.spotter_box.y, g.verifier_box.h - g1.verifier_box.h);
        assert!(g.verifier_box.h >= g1.verifier_box.h);
    }
}
