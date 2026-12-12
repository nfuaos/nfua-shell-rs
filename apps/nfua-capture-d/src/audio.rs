//! Audio for captures: PipeWire streams (desktop/game mix from the default output's monitor, and
//! the microphone on its own track), Opus 48 kHz stereo in 20 ms packets.
//!
//! `libpipewire-0.3` and `libopus` are opened at run time (no build-time link). The streams exist
//! only while Instant Replay or a recording is armed, so an idle daemon has no audio wake-ups.
//! Mic mute is a gain of zero with a short ramp: the stream never restarts and the replay buffer
//! is never lost.
//!
//! A stream that dies (PipeWire restarted, the node vanished, a failed relink) is reported through
//! [`AudioCapture::failed`] and an optional wake fd, so the owner can build a new capture.

use std::ffi::{c_char, c_int, c_void, CStr};
use std::os::fd::RawFd;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// 20 ms at 48 kHz.
pub const FRAME: usize = 960;

// ---------------------------------------------------------------------------------------------
// SPA POD (the format negotiation blob), built and read by hand: libspa is header-only.
// ---------------------------------------------------------------------------------------------

const SPA_TYPE_ID: u32 = 3;
const SPA_TYPE_INT: u32 = 4;
const SPA_TYPE_ARRAY: u32 = 13;
const SPA_TYPE_OBJECT: u32 = 15;
const SPA_TYPE_CHOICE: u32 = 19;
const SPA_TYPE_OBJECT_FORMAT: u32 = 0x40003;
const SPA_PARAM_ENUM_FORMAT: u32 = 3;
const SPA_PARAM_FORMAT: u32 = 4;
const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
const SPA_FORMAT_AUDIO_FORMAT: u32 = 0x10001;
const SPA_FORMAT_AUDIO_RATE: u32 = 0x10003;
const SPA_FORMAT_AUDIO_CHANNELS: u32 = 0x10004;
const SPA_FORMAT_AUDIO_POSITION: u32 = 0x10005;
const SPA_MEDIA_TYPE_AUDIO: u32 = 1;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;
const SPA_AUDIO_FORMAT_F32_LE: u32 = 0x11b;
const SPA_AUDIO_CHANNEL_FL: u32 = 3;
const SPA_AUDIO_CHANNEL_FR: u32 = 4;

/// A format pod larger than this is not one we asked for.
const MAX_FORMAT_POD: usize = 64 * 1024;

fn pad8(v: &mut Vec<u8>) {
    while !v.len().is_multiple_of(8) {
        v.push(0);
    }
}

fn pod_u32(ty: u32, val: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(16);
    v.extend_from_slice(&4u32.to_ne_bytes());
    v.extend_from_slice(&ty.to_ne_bytes());
    v.extend_from_slice(&val.to_ne_bytes());
    pad8(&mut v);
    v
}

fn pod_id_array(ids: &[u32]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&((8 + 4 * ids.len()) as u32).to_ne_bytes());
    v.extend_from_slice(&SPA_TYPE_ARRAY.to_ne_bytes());
    v.extend_from_slice(&4u32.to_ne_bytes()); // child size
    v.extend_from_slice(&SPA_TYPE_ID.to_ne_bytes()); // child type
    for id in ids {
        v.extend_from_slice(&id.to_ne_bytes());
    }
    pad8(&mut v);
    v
}

/// `EnumFormat`: raw F32LE, 48 kHz, stereo FL/FR.
pub fn enum_format_pod() -> Vec<u8> {
    let props: [(u32, Vec<u8>); 6] = [
        (SPA_FORMAT_MEDIA_TYPE, pod_u32(SPA_TYPE_ID, SPA_MEDIA_TYPE_AUDIO)),
        (SPA_FORMAT_MEDIA_SUBTYPE, pod_u32(SPA_TYPE_ID, SPA_MEDIA_SUBTYPE_RAW)),
        (SPA_FORMAT_AUDIO_FORMAT, pod_u32(SPA_TYPE_ID, SPA_AUDIO_FORMAT_F32_LE)),
        (SPA_FORMAT_AUDIO_RATE, pod_u32(SPA_TYPE_INT, RATE)),
        (SPA_FORMAT_AUDIO_CHANNELS, pod_u32(SPA_TYPE_INT, CHANNELS as u32)),
        (SPA_FORMAT_AUDIO_POSITION, pod_id_array(&[SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR])),
    ];
    let mut body = Vec::new();
    body.extend_from_slice(&SPA_TYPE_OBJECT_FORMAT.to_ne_bytes());
    body.extend_from_slice(&SPA_PARAM_ENUM_FORMAT.to_ne_bytes());
    for (key, val) in props {
        body.extend_from_slice(&key.to_ne_bytes());
        body.extend_from_slice(&0u32.to_ne_bytes()); // flags
        body.extend_from_slice(&val);
    }
    let mut v = Vec::new();
    v.extend_from_slice(&(body.len() as u32).to_ne_bytes());
    v.extend_from_slice(&SPA_TYPE_OBJECT.to_ne_bytes());
    v.extend_from_slice(&body);
    v
}

fn read_u32(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_ne_bytes([s[0], s[1], s[2], s[3]]))
}

/// The pod at the start of `b`: its type and body (without padding).
fn pod_at(b: &[u8]) -> Option<(u32, &[u8])> {
    let size = read_u32(b, 0)? as usize;
    let ty = read_u32(b, 4)?;
    Some((ty, b.get(8..8usize.checked_add(size)?)?))
}

/// The value of a format property: a plain `Id`/`Int`, or the default (first) value of a `Choice`.
fn pod_scalar(pod: &[u8]) -> Option<(u32, u32)> {
    let (ty, body) = pod_at(pod)?;
    match ty {
        SPA_TYPE_ID | SPA_TYPE_INT => Some((ty, read_u32(body, 0)?)),
        SPA_TYPE_CHOICE => {
            // Choice body: choice type, flags, the child pod header (value size, value type),
            // then the values; the first one is the default.
            let child_size = read_u32(body, 8)? as usize;
            let child_ty = read_u32(body, 12)?;
            if child_size < 4 || !matches!(child_ty, SPA_TYPE_ID | SPA_TYPE_INT) {
                return None;
            }
            Some((child_ty, read_u32(body.get(16..16usize.checked_add(child_size)?)?, 0)?))
        }
        _ => None,
    }
}

/// The parts of a negotiated `Format` we care about (`None`: not in the pod).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AudioFormat {
    media_type: Option<u32>,
    media_subtype: Option<u32>,
    format: Option<u32>,
    rate: Option<u32>,
    channels: Option<u32>,
}

/// Parse a `Format` object pod, every read bounds-checked. `None` when it is not one or is
/// malformed (truncated, sizes running past the end).
fn parse_format(pod: &[u8]) -> Option<AudioFormat> {
    let (ty, body) = pod_at(pod)?;
    if ty != SPA_TYPE_OBJECT || read_u32(body, 0)? != SPA_TYPE_OBJECT_FORMAT {
        return None;
    }
    let mut f = AudioFormat::default();
    // Object body: object type, param id, then properties (key, flags, value pod padded to 8).
    let mut at = 8;
    while body.len().saturating_sub(at) >= 16 {
        let key = read_u32(body, at)?;
        let val = body.get(at + 8..)?;
        let (_, vbody) = pod_at(val)?;
        if let Some((ty, v)) = pod_scalar(val) {
            match (key, ty) {
                (SPA_FORMAT_MEDIA_TYPE, SPA_TYPE_ID) => f.media_type = Some(v),
                (SPA_FORMAT_MEDIA_SUBTYPE, SPA_TYPE_ID) => f.media_subtype = Some(v),
                (SPA_FORMAT_AUDIO_FORMAT, SPA_TYPE_ID) => f.format = Some(v),
                (SPA_FORMAT_AUDIO_RATE, SPA_TYPE_INT) => f.rate = Some(v),
                (SPA_FORMAT_AUDIO_CHANNELS, SPA_TYPE_INT) => f.channels = Some(v),
                _ => {}
            }
        }
        at += 8 + (8 + vbody.len()).next_multiple_of(8);
    }
    Some(f)
}

/// Only what we decode: raw F32LE, 48 kHz, stereo.
fn format_is_ours(pod: &[u8]) -> bool {
    parse_format(pod).is_some_and(|f| {
        f.media_type.is_none_or(|t| t == SPA_MEDIA_TYPE_AUDIO)
            && f.media_subtype.is_none_or(|t| t == SPA_MEDIA_SUBTYPE_RAW)
            && f.format == Some(SPA_AUDIO_FORMAT_F32_LE)
            && f.rate == Some(RATE)
            && f.channels == Some(CHANNELS as u32)
    })
}

// ---------------------------------------------------------------------------------------------
// Samples from a mapped buffer, and the audio clock
// ---------------------------------------------------------------------------------------------

const FRAME_BYTES: usize = 4 * CHANNELS;

/// Interleaved F32LE stereo samples from a mapped buffer region (`maxsize` bytes long). The valid
/// span starts at `offset % maxsize`, is at most `maxsize` long and wraps to the start of the
/// region. Read from bytes, so neither the mapping nor the offset needs any alignment; a sample
/// split by the wrap is joined, a trailing partial frame is dropped. Returns the samples added.
fn decode_f32le(region: &[u8], offset: u32, size: u32, out: &mut Vec<f32>) -> usize {
    let max = region.len();
    if max == 0 {
        return 0;
    }
    let off = offset as usize % max;
    let mut size = (size as usize).min(max);
    size -= size % FRAME_BYTES;
    let first = &region[off..(off + size).min(max)];
    let mut second = &region[..size - first.len()];
    let before = out.len();
    out.reserve(size / 4);
    let (whole, rest) = first.as_chunks::<4>();
    out.extend(whole.iter().map(|b| f32::from_le_bytes(*b)));
    if !rest.is_empty() {
        // `size` is a multiple of 4, so the wrapped part starts with the rest of this sample.
        let need = 4 - rest.len();
        let Some(tail) = second.get(..need) else { return out.len() - before };
        let mut b = [0u8; 4];
        b[..rest.len()].copy_from_slice(rest);
        b[rest.len()..].copy_from_slice(tail);
        out.push(f32::from_le_bytes(b));
        second = &second[need..];
    }
    out.extend(second.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
    out.len() - before
}

/// 20 ms in ns (exact at 48 kHz).
const FRAME_NS: u64 = FRAME as u64 * 1_000_000_000 / RATE as u64;
/// The audio clock may wander this far from CLOCK_MONOTONIC before it is pulled back.
const DRIFT_NS: i64 = 40_000_000;
/// Drift is judged on the best (least delayed) delivery within this window, so one late
/// callback never moves the clock.
const DRIFT_WINDOW_NS: u64 = 1_000_000_000;

fn frames_ns(frames: usize) -> u64 {
    frames as u64 * 1_000_000_000 / RATE as u64
}

/// Timestamps for one track. They follow the sample count (smooth 20 ms steps) and stay anchored
/// to CLOCK_MONOTONIC: a sound card clock runs a little fast or slow, which over an hour adds up
/// to seconds against the video. Past `DRIFT_NS` the clock is pulled back, forward by leaving a
/// gap or, when audio ran ahead, by dropping that much audio. Timestamps never go backwards.
#[derive(Debug, Default)]
struct AudioClock {
    /// Timestamp of the next 20 ms frame to encode.
    next_pts: Option<u64>,
    win_start: u64,
    /// Highest (newest-sample time - now) seen in this window.
    win_max: i64,
    /// Frames still to drop (audio ran ahead).
    skip: usize,
}

impl AudioClock {
    /// New samples arrived: `buffered` frames wait to be encoded, the newest captured just now.
    /// Returns how many frames to drop from the front of the buffer.
    fn observe(&mut self, now: u64, buffered: usize) -> usize {
        let Some(next) = self.next_pts else {
            self.next_pts = Some(now.saturating_sub(frames_ns(buffered)));
            self.win_start = now;
            self.win_max = i64::MIN;
            return 0;
        };
        let mut drop = self.skip.min(buffered);
        self.skip -= drop;
        let newest = next.saturating_add(frames_ns(buffered - drop));
        let err = (newest as i128 - now as i128).clamp(-(i64::MAX as i128), i64::MAX as i128) as i64;
        self.win_max = self.win_max.max(err);
        if now.saturating_sub(self.win_start) >= DRIFT_WINDOW_NS {
            if self.win_max < -DRIFT_NS {
                self.next_pts = Some(next.saturating_add(self.win_max.unsigned_abs()));
            } else if self.win_max > DRIFT_NS {
                self.skip += (self.win_max as u64 * RATE as u64 / 1_000_000_000) as usize;
                let more = self.skip.min(buffered - drop);
                self.skip -= more;
                drop += more;
            }
            self.win_start = now;
            self.win_max = i64::MIN;
        }
        drop
    }

    /// Timestamp for the next encoded frame.
    fn take_pts(&mut self) -> u64 {
        let p = self.next_pts.unwrap_or(0);
        self.next_pts = Some(p.saturating_add(FRAME_NS));
        p
    }
}

// ---------------------------------------------------------------------------------------------
// Run-time loaded libraries
// ---------------------------------------------------------------------------------------------

unsafe fn sym<T>(lib: *mut c_void, name: &CStr) -> Option<T> {
    let p = libc::dlsym(lib, name.as_ptr());
    (!p.is_null()).then(|| std::mem::transmute_copy(&p))
}

fn open_lib(names: &[&CStr]) -> Option<*mut c_void> {
    names.iter().map(|n| unsafe { libc::dlopen(n.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) }).find(|p| !p.is_null())
}

struct OpusLib {
    create: unsafe extern "C" fn(i32, c_int, c_int, *mut c_int) -> *mut c_void,
    ctl: unsafe extern "C" fn(*mut c_void, c_int, ...) -> c_int,
    encode: unsafe extern "C" fn(*mut c_void, *const f32, c_int, *mut u8, i32) -> i32,
    destroy: unsafe extern "C" fn(*mut c_void),
}

/// libopus, opened once per process: every encoder shares the one loader reference.
fn opus_lib() -> Option<&'static OpusLib> {
    static LIB: OnceLock<Option<OpusLib>> = OnceLock::new();
    LIB.get_or_init(|| unsafe {
        let lib = open_lib(&[c"libopus.so.0", c"libopus.so"])?;
        let l = (|| {
            Some(OpusLib {
                create: sym(lib, c"opus_encoder_create")?,
                ctl: sym(lib, c"opus_encoder_ctl")?,
                encode: sym(lib, c"opus_encode_float")?,
                destroy: sym(lib, c"opus_encoder_destroy")?,
            })
        })();
        if l.is_none() {
            libc::dlclose(lib);
        }
        l
    })
    .as_ref()
}

/// libopus encoder.
pub struct Opus {
    enc: *mut c_void,
    lib: &'static OpusLib,
}

unsafe impl Send for Opus {}

const OPUS_APPLICATION_AUDIO: c_int = 2049;
const OPUS_SET_BITRATE_REQUEST: c_int = 4002;

impl Opus {
    pub fn new(bitrate: i32) -> Result<Opus, String> {
        let lib = opus_lib().ok_or("libopus not found")?;
        unsafe {
            let mut err: c_int = 0;
            let enc = (lib.create)(RATE as i32, CHANNELS as c_int, OPUS_APPLICATION_AUDIO, &mut err);
            if enc.is_null() || err != 0 {
                return Err(format!("opus_encoder_create failed ({err})"));
            }
            let o = Opus { enc, lib };
            let r = (lib.ctl)(enc, OPUS_SET_BITRATE_REQUEST, bitrate);
            if r != 0 {
                return Err(format!("opus bitrate {bitrate} refused ({r})")); // `o` drops: encoder freed
            }
            Ok(o)
        }
    }

    /// Encode one 20 ms frame of interleaved stereo samples.
    pub fn encode(&mut self, pcm: &[f32]) -> Option<Vec<u8>> {
        if pcm.len() < FRAME * CHANNELS {
            return None;
        }
        let mut out = vec![0u8; 1500];
        let n = unsafe { (self.lib.encode)(self.enc, pcm.as_ptr(), FRAME as c_int, out.as_mut_ptr(), out.len() as i32) };
        (n > 0).then(|| {
            out.truncate(n as usize);
            out
        })
    }
}

impl Drop for Opus {
    fn drop(&mut self) {
        unsafe { (self.lib.destroy)(self.enc) };
    }
}

// PipeWire ABI (checked against the installed headers: pw_stream_events v2 is 96 bytes,
// `process` at offset 64; pw_buffer.buffer at 0; spa_buffer.datas at 16; spa_data.data at 24,
// .chunk at 32; spa_chunk.offset at 0, .size at 4).
#[repr(C)]
struct PwStreamEvents {
    version: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<unsafe extern "C" fn(*mut c_void)>,
    command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct SpaData {
    ty: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut c_void,
    datas: *mut SpaData,
}

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
}

struct Pw {
    init: unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char),
    loop_new: unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void,
    loop_start: unsafe extern "C" fn(*mut c_void) -> c_int,
    loop_stop: unsafe extern "C" fn(*mut c_void),
    loop_destroy: unsafe extern "C" fn(*mut c_void),
    loop_lock: unsafe extern "C" fn(*mut c_void),
    loop_unlock: unsafe extern "C" fn(*mut c_void),
    loop_get_loop: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    props_new: unsafe extern "C" fn(*const c_char, ...) -> *mut c_void,
    stream_new_simple: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void, *const PwStreamEvents, *mut c_void) -> *mut c_void,
    stream_connect: unsafe extern "C" fn(*mut c_void, c_int, u32, c_int, *mut *const c_void, u32) -> c_int,
    dequeue: unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer,
    queue: unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int,
    stream_destroy: unsafe extern "C" fn(*mut c_void),
}

fn pw() -> Option<&'static Pw> {
    static PW: OnceLock<Option<Pw>> = OnceLock::new();
    PW.get_or_init(|| unsafe {
        let lib = open_lib(&[c"libpipewire-0.3.so.0"])?;
        let p = Pw {
            init: sym(lib, c"pw_init")?,
            loop_new: sym(lib, c"pw_thread_loop_new")?,
            loop_start: sym(lib, c"pw_thread_loop_start")?,
            loop_stop: sym(lib, c"pw_thread_loop_stop")?,
            loop_destroy: sym(lib, c"pw_thread_loop_destroy")?,
            loop_lock: sym(lib, c"pw_thread_loop_lock")?,
            loop_unlock: sym(lib, c"pw_thread_loop_unlock")?,
            loop_get_loop: sym(lib, c"pw_thread_loop_get_loop")?,
            props_new: sym(lib, c"pw_properties_new")?,
            stream_new_simple: sym(lib, c"pw_stream_new_simple")?,
            stream_connect: sym(lib, c"pw_stream_connect")?,
            dequeue: sym(lib, c"pw_stream_dequeue_buffer")?,
            queue: sym(lib, c"pw_stream_queue_buffer")?,
            stream_destroy: sym(lib, c"pw_stream_destroy")?,
        };
        (p.init)(ptr::null_mut(), ptr::null_mut());
        Some(p)
    })
    .as_ref()
}

const PW_DIRECTION_INPUT: c_int = 0;
const PW_ID_ANY: u32 = u32::MAX;
const PW_STREAM_FLAG_AUTOCONNECT: c_int = 0x1;
const PW_STREAM_FLAG_MAP_BUFFERS: c_int = 0x4;

// `enum pw_stream_state`
const PW_STREAM_STATE_ERROR: c_int = -1;
const PW_STREAM_STATE_UNCONNECTED: c_int = 0;

/// Where encoded packets go (`pts` in CLOCK_MONOTONIC ns).
pub type Sink = Arc<dyn Fn(u64, Vec<u8>) + Send + Sync>;

/// Per-stream state, owned by the stream's callbacks (they all run on the PipeWire thread).
struct Track {
    stream: *mut c_void,
    opus: Opus,
    pcm: Vec<f32>,
    clock: AudioClock,
    gain: f32,
    muted: Arc<AtomicBool>,
    sink: Sink,
    samples: Arc<AtomicU64>,
    /// The negotiated format is one we can read; until then buffers go back unread.
    format_ok: bool,
    /// The stream got past "unconnected" once: going back there now means it was lost.
    connected: bool,
    /// This stream is finished (lost or a callback panicked): buffers go back unread.
    dead: bool,
    /// Set while we tear the stream down ourselves: that is not a failure.
    closing: bool,
    failed: Arc<AtomicBool>,
    wake_fd: Option<RawFd>,
}

fn now_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// The stream is gone for good: tell the owner once, so it can build a new capture.
fn mark_failed(t: &mut Track) {
    t.dead = true;
    if t.closing {
        return;
    }
    if !t.failed.swap(true, Ordering::AcqRel) {
        if let Some(fd) = t.wake_fd {
            nfua_capture_proto::sock::ring(fd);
        }
    }
}

/// Copy the samples of one dequeued buffer into the track.
unsafe fn take_buffer(t: &mut Track, b: *mut PwBuffer) {
    let sb = (*b).buffer;
    if sb.is_null() || (*sb).n_datas == 0 || (*sb).datas.is_null() {
        return;
    }
    let d = &*(*sb).datas;
    if d.data.is_null() || d.chunk.is_null() || d.maxsize == 0 {
        return;
    }
    let c = &*d.chunk;
    // A byte view of the whole mapping: no alignment is assumed anywhere.
    let region = std::slice::from_raw_parts(d.data as *const u8, d.maxsize as usize);
    let n = decode_f32le(region, c.offset, c.size, &mut t.pcm);
    if n == 0 {
        return;
    }
    t.samples.fetch_add((n / CHANNELS) as u64, Ordering::Relaxed);
    let drop = t.clock.observe(now_ns(), t.pcm.len() / CHANNELS);
    t.pcm.drain(..(drop * CHANNELS).min(t.pcm.len()));
}

/// Encode complete 20 ms frames.
fn encode_ready(t: &mut Track) {
    while t.pcm.len() >= FRAME * CHANNELS {
        let target = if t.muted.load(Ordering::Relaxed) { 0.0 } else { 1.0 };
        let mut out: Vec<f32> = t.pcm.drain(..FRAME * CHANNELS).collect();
        // ~5 ms linear ramp per frame boundary avoids clicks on mute/unmute.
        let step = (target - t.gain) / (240.0 * CHANNELS as f32);
        for (i, s) in out.iter_mut().enumerate() {
            if t.gain != target && i < 240 * CHANNELS {
                t.gain += step;
            }
            *s *= t.gain;
        }
        t.gain = target;
        let pts = t.clock.take_pts();
        if let Some(pkt) = t.opus.encode(&out) {
            (t.sink)(pts, pkt);
        }
    }
}

// Every callback body runs inside `catch_unwind`: a panic must never unwind into C.

unsafe extern "C" fn on_process(data: *mut c_void) {
    let Some(p) = pw() else { return };
    let t = data as *mut Track;
    let mut b: *mut PwBuffer = ptr::null_mut();
    let read = catch_unwind(AssertUnwindSafe(|| {
        b = (p.dequeue)((*t).stream);
        if !b.is_null() && !(*t).dead && (*t).format_ok {
            take_buffer(&mut *t, b);
        }
    }));
    // The buffer always goes back, whatever happened while reading it.
    if !b.is_null() {
        (p.queue)((*t).stream, b);
    }
    let encoded = read.is_ok()
        && catch_unwind(AssertUnwindSafe(|| {
            if !(*t).dead {
                encode_ready(&mut *t);
            }
        }))
        .is_ok();
    if !encoded {
        mark_failed(&mut *t);
    }
}

unsafe extern "C" fn on_state_changed(data: *mut c_void, _old: c_int, state: c_int, error: *const c_char) {
    let t = data as *mut Track;
    let r = catch_unwind(AssertUnwindSafe(|| {
        let t = &mut *t;
        match state {
            PW_STREAM_STATE_ERROR => {
                if !t.closing && !t.dead {
                    let why = if error.is_null() { "unknown".into() } else { CStr::from_ptr(error).to_string_lossy() };
                    eprintln!("nfua-capture-d: audio stream failed: {why}");
                }
                mark_failed(t);
            }
            PW_STREAM_STATE_UNCONNECTED => {
                if t.connected {
                    mark_failed(t);
                }
            }
            _ => t.connected = true,
        }
    }));
    if r.is_err() {
        mark_failed(&mut *t);
    }
}

unsafe extern "C" fn on_param_changed(data: *mut c_void, id: u32, param: *const c_void) {
    if id != SPA_PARAM_FORMAT {
        return;
    }
    let t = data as *mut Track;
    let r = catch_unwind(AssertUnwindSafe(|| {
        let t = &mut *t;
        if param.is_null() {
            // Format cleared (renegotiation, unlink): read nothing until a new one is set.
            t.format_ok = false;
            return;
        }
        let size = std::ptr::read_unaligned(param as *const u32) as usize;
        t.format_ok = size <= MAX_FORMAT_POD && format_is_ours(std::slice::from_raw_parts(param as *const u8, 8 + size));
        if !t.format_ok {
            eprintln!("nfua-capture-d: audio stream negotiated a format other than F32LE 48 kHz stereo: ignored");
        }
    }));
    if r.is_err() {
        mark_failed(&mut *t);
    }
}

static EVENTS: PwStreamEvents = PwStreamEvents {
    version: 2,
    destroy: None,
    state_changed: Some(on_state_changed),
    control_info: None,
    io_changed: None,
    param_changed: Some(on_param_changed),
    add_buffer: None,
    remove_buffer: None,
    process: Some(on_process),
    drained: None,
    command: None,
    trigger_done: None,
};

/// Which source a track records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Everything that plays on the default output (game, desktop).
    Mix,
    /// The default input.
    Mic,
}

/// Running capture streams on their own PipeWire thread.
pub struct AudioCapture {
    tloop: *mut c_void,
    tracks: Vec<*mut Track>,
    pub samples: Vec<Arc<AtomicU64>>,
    failed: Arc<AtomicBool>,
}

unsafe impl Send for AudioCapture {}

impl AudioCapture {
    /// Start one stream per `(source, sink)`. When any stream is lost later, [`Self::failed`]
    /// turns true and `wake_fd` (an eventfd owned by the caller that outlives this capture) is
    /// rung once.
    pub fn start(sources: &[(Source, Sink)], mic_muted: Arc<AtomicBool>, wake_fd: Option<RawFd>) -> Result<AudioCapture, String> {
        let p = pw().ok_or("PipeWire not available")?;
        unsafe {
            let tloop = (p.loop_new)(c"nfua-capture-audio".as_ptr(), ptr::null());
            if tloop.is_null() {
                return Err("pw_thread_loop_new failed".into());
            }
            let failed = Arc::new(AtomicBool::new(false));
            let mut cap = AudioCapture { tloop, tracks: Vec::new(), samples: Vec::new(), failed: failed.clone() };
            if (p.loop_start)(tloop) != 0 {
                (p.loop_destroy)(tloop);
                cap.tloop = ptr::null_mut();
                return Err("pw_thread_loop_start failed".into());
            }
            (p.loop_lock)(tloop);
            let mut err = None;
            for (src, sink) in sources {
                // The encoder first: nothing can fail between the properties and the stream,
                // which takes them over (on failure too).
                let opus = match Opus::new(160_000) {
                    Ok(o) => o,
                    Err(e) => {
                        err = Some(e);
                        break;
                    }
                };
                let props = match src {
                    Source::Mix => (p.props_new)(
                        c"media.type".as_ptr(),
                        c"Audio".as_ptr(),
                        c"media.category".as_ptr(),
                        c"Capture".as_ptr(),
                        c"stream.capture.sink".as_ptr(),
                        c"true".as_ptr(),
                        c"node.name".as_ptr(),
                        c"nfua-capture-mix".as_ptr(),
                        ptr::null::<c_char>(),
                    ),
                    Source::Mic => (p.props_new)(
                        c"media.type".as_ptr(),
                        c"Audio".as_ptr(),
                        c"media.category".as_ptr(),
                        c"Capture".as_ptr(),
                        c"node.name".as_ptr(),
                        c"nfua-capture-mic".as_ptr(),
                        ptr::null::<c_char>(),
                    ),
                };
                if props.is_null() {
                    err = Some("pw_properties_new failed".into());
                    break;
                }
                let samples = Arc::new(AtomicU64::new(0));
                let t = Box::into_raw(Box::new(Track {
                    stream: ptr::null_mut(),
                    opus,
                    pcm: Vec::with_capacity(FRAME * CHANNELS * 8),
                    clock: AudioClock::default(),
                    gain: 1.0,
                    muted: if *src == Source::Mic { mic_muted.clone() } else { Arc::new(AtomicBool::new(false)) },
                    sink: sink.clone(),
                    samples: samples.clone(),
                    format_ok: false,
                    connected: false,
                    dead: false,
                    closing: false,
                    failed: failed.clone(),
                    wake_fd,
                }));
                let name = if *src == Source::Mix { c"nfua-capture-mix" } else { c"nfua-capture-mic" };
                let stream = (p.stream_new_simple)((p.loop_get_loop)(tloop), name.as_ptr(), props, &EVENTS, t as *mut c_void);
                if stream.is_null() {
                    drop(Box::from_raw(t));
                    err = Some("pw_stream_new_simple failed".into());
                    break;
                }
                (*t).stream = stream;
                let pod = enum_format_pod();
                let mut params = [pod.as_ptr() as *const c_void];
                let r = (p.stream_connect)(stream, PW_DIRECTION_INPUT, PW_ID_ANY, PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS, params.as_mut_ptr(), 1);
                cap.tracks.push(t);
                cap.samples.push(samples);
                if r < 0 {
                    err = Some(format!("pw_stream_connect failed ({r})"));
                    break;
                }
            }
            (p.loop_unlock)(tloop);
            match err {
                Some(e) => Err(e), // `cap` drops: streams and loop are torn down
                None => Ok(cap),
            }
        }
    }

    /// A stream was lost (PipeWire restarted, its node went away, a relink failed) or its
    /// callback failed: this capture records nothing more and should be rebuilt.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        let Some(p) = pw() else { return };
        unsafe {
            if self.tloop.is_null() {
                return;
            }
            // Stop the loop first: no callback runs while the streams are destroyed.
            (p.loop_stop)(self.tloop);
            for &t in &self.tracks {
                // Destroying disconnects, which reports "unconnected": not a failure.
                (*t).closing = true;
                if !(*t).stream.is_null() {
                    (p.stream_destroy)((*t).stream);
                }
                drop(Box::from_raw(t));
            }
            (p.loop_destroy)(self.tloop);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn format_pod_layout() {
        let pod = enum_format_pod();
        assert_eq!(pod.len() % 8, 0);
        let u = |i: usize| u32::from_ne_bytes(pod[i..i + 4].try_into().unwrap());
        assert_eq!(u(0) as usize, pod.len() - 8, "object size excludes its header");
        assert_eq!(u(4), SPA_TYPE_OBJECT);
        assert_eq!((u(8), u(12)), (SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT));
        // First property: mediaType = Id audio.
        assert_eq!((u(16), u(20), u(24), u(28), u(32)), (SPA_FORMAT_MEDIA_TYPE, 0, 4, SPA_TYPE_ID, SPA_MEDIA_TYPE_AUDIO));
        // Every property is 8 bytes of key/flags + a padded 16-byte pod, except the 24-byte array.
        assert_eq!(pod.len(), 8 + 8 + 5 * (8 + 16) + (8 + 24));
    }

    /// Our `EnumFormat` as the negotiated `Format` a server would hand back.
    fn format_fixture() -> Vec<u8> {
        let mut pod = enum_format_pod();
        pod[12..16].copy_from_slice(&SPA_PARAM_FORMAT.to_ne_bytes());
        pod
    }

    /// Byte offset of the value of property `key` in a pod built like `enum_format_pod`.
    fn value_at(pod: &[u8], key: u32) -> usize {
        let mut at = 16;
        loop {
            let k = read_u32(pod, at).unwrap();
            if k == key {
                return at + 8 + 8;
            }
            at += 8 + (8 + read_u32(pod, at + 8).unwrap() as usize).next_multiple_of(8);
        }
    }

    #[test]
    fn negotiated_format_is_checked() {
        let pod = format_fixture();
        assert_eq!(
            parse_format(&pod),
            Some(AudioFormat { media_type: Some(1), media_subtype: Some(1), format: Some(SPA_AUDIO_FORMAT_F32_LE), rate: Some(48_000), channels: Some(2) })
        );
        assert!(format_is_ours(&pod));
        for (key, bad) in [(SPA_FORMAT_AUDIO_RATE, 44_100), (SPA_FORMAT_AUDIO_CHANNELS, 6), (SPA_FORMAT_AUDIO_FORMAT, 0x103), (SPA_FORMAT_MEDIA_TYPE, 2)] {
            let mut p = pod.clone();
            let at = value_at(&p, key);
            p[at..at + 4].copy_from_slice(&u32::to_ne_bytes(bad));
            assert!(!format_is_ours(&p), "{key:#x} = {bad} refused");
        }
    }

    #[test]
    fn malformed_format_pods_are_refused_without_panic() {
        let pod = format_fixture();
        for n in 0..pod.len() {
            // Truncated anywhere: the declared sizes run past the end.
            assert!(!format_is_ours(&pod[..n]), "truncated to {n}");
        }
        let mut huge = pod.clone();
        huge[0..4].copy_from_slice(&u32::MAX.to_ne_bytes());
        assert_eq!(parse_format(&huge), None);
        let mut prop_too_big = pod.clone();
        prop_too_big[24..28].copy_from_slice(&0x7fff_fff0u32.to_ne_bytes());
        assert_eq!(parse_format(&prop_too_big), None);
        let mut not_object = pod.clone();
        not_object[4..8].copy_from_slice(&SPA_TYPE_INT.to_ne_bytes());
        assert_eq!(parse_format(&not_object), None);
        let mut not_format = pod.clone();
        not_format[8..12].copy_from_slice(&0x40001u32.to_ne_bytes());
        assert_eq!(parse_format(&not_format), None);
        // A format without a rate is not ours.
        let mut no_rate = pod.clone();
        let at = value_at(&no_rate, SPA_FORMAT_AUDIO_RATE) - 16;
        no_rate[at..at + 4].copy_from_slice(&0x7777u32.to_ne_bytes());
        assert!(!format_is_ours(&no_rate));
    }

    /// A rate given as a `Choice` (enum: default, then alternatives).
    fn with_rate_choice(values: &[u32]) -> Vec<u8> {
        let pod = format_fixture();
        let at = value_at(&pod, SPA_FORMAT_AUDIO_RATE) - 8; // the rate value pod header
        let mut choice = Vec::new();
        choice.extend_from_slice(&((16 + 4 * values.len()) as u32).to_ne_bytes());
        choice.extend_from_slice(&SPA_TYPE_CHOICE.to_ne_bytes());
        choice.extend_from_slice(&3u32.to_ne_bytes()); // enum
        choice.extend_from_slice(&0u32.to_ne_bytes()); // flags
        choice.extend_from_slice(&4u32.to_ne_bytes()); // child size
        choice.extend_from_slice(&SPA_TYPE_INT.to_ne_bytes());
        for v in values {
            choice.extend_from_slice(&v.to_ne_bytes());
        }
        pad8(&mut choice);
        let mut out = pod[..at].to_vec();
        out.extend_from_slice(&choice);
        out.extend_from_slice(&pod[at + 16..]);
        let body = (out.len() - 8) as u32;
        out[0..4].copy_from_slice(&body.to_ne_bytes());
        out
    }

    #[test]
    fn choice_values_use_the_default() {
        assert!(format_is_ours(&with_rate_choice(&[48_000, 44_100, 96_000])));
        assert!(!format_is_ours(&with_rate_choice(&[44_100, 48_000])));
        let mut empty = with_rate_choice(&[]);
        assert!(!format_is_ours(&empty), "a choice with no values has no rate");
        // A choice whose child claims more bytes than it has.
        let at = value_at(&empty, SPA_FORMAT_AUDIO_RATE) - 8;
        empty[at + 16..at + 20].copy_from_slice(&1000u32.to_ne_bytes());
        assert!(!format_is_ours(&empty));
    }

    fn le_bytes(samples: &[f32]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn decode_reads_unaligned_and_wrapped_spans() {
        // Unaligned offset inside a larger mapping.
        let mut region = vec![0xAAu8; 3];
        region.extend(le_bytes(&[1.0, 2.0, 3.0, 4.0]));
        region.extend([0xAA; 5]);
        let mut out = Vec::new();
        assert_eq!(decode_f32le(&region, 3, 16, &mut out), 4);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);

        // Span wrapping at a sample boundary: the last 8 bytes, then the first 8.
        let mut region = le_bytes(&[5.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        region.extend(le_bytes(&[3.0, 4.0]));
        out.clear();
        assert_eq!(decode_f32le(&region, 24, 16, &mut out), 4);
        assert_eq!(out, [3.0, 4.0, 5.0, 6.0]);

        // Span wrapping in the middle of a sample (mapping of 30 bytes, span from byte 26).
        let all = le_bytes(&[7.0, 8.0, 9.0, 10.0]); // 16 bytes in span order
        let mut region = vec![0u8; 30];
        for (i, b) in all.iter().enumerate() {
            region[(26 + i) % 30] = *b;
        }
        out.clear();
        assert_eq!(decode_f32le(&region, 26, 16, &mut out), 4);
        assert_eq!(out, [7.0, 8.0, 9.0, 10.0]);
        out.clear();
        assert_eq!(decode_f32le(&region, 26 + 30 * 7, 16, &mut out), 4, "offset is taken modulo maxsize");
        assert_eq!(out, [7.0, 8.0, 9.0, 10.0]);
    }

    #[test]
    fn decode_edge_sizes() {
        let region = le_bytes(&[1.0, 2.0, 3.0, 4.0]);
        let mut out = Vec::new();
        assert_eq!(decode_f32le(&region, 0, 0, &mut out), 0, "empty chunk");
        assert_eq!(decode_f32le(&[], 5, 100, &mut out), 0, "empty mapping");
        assert_eq!(decode_f32le(&region, 0, 13, &mut out), 2, "odd byte count: whole frames only");
        assert_eq!(out, [1.0, 2.0]);
        out.clear();
        assert_eq!(decode_f32le(&region, 16, 8, &mut out), 2, "offset == maxsize wraps to 0");
        assert_eq!(out, [1.0, 2.0]);
        out.clear();
        assert_eq!(decode_f32le(&region, 8, 1000, &mut out), 4, "size is capped at maxsize");
        assert_eq!(out, [3.0, 4.0, 1.0, 2.0]);
        out.clear();
        assert_eq!(decode_f32le(&region[..15], 0, 15, &mut out), 2, "never reads past the mapping");
    }

    /// Run a track's clock on a simulated device: `rate_ppm` off from nominal, delivering
    /// `quantum` frames per callback. `late = (i, ns)`: callback `i` runs `ns` late and the
    /// buffers queued meanwhile follow back to back (a scheduling hiccup).
    fn simulate(rate_ppm: i64, quantum: usize, secs: u64, late: Option<(usize, u64)>) -> (Vec<u64>, i64) {
        let mut c = AudioClock::default();
        let start = 1_000_000_000_000u64;
        let real_rate = RATE as f64 * (1.0 + rate_ppm as f64 / 1e6);
        let period = quantum as f64 / real_rate * 1e9;
        let mut buffered = 0usize;
        let mut pts = Vec::new();
        let mut worst = 0i64;
        let mut i = 0usize;
        loop {
            let ideal = start + (period * (i + 1) as f64) as u64;
            if ideal > start + secs * 1_000_000_000 {
                break;
            }
            let now = match late {
                Some((at, ns)) if i >= at => ideal.max(start + (period * (at + 1) as f64) as u64 + ns),
                _ => ideal,
            };
            buffered += quantum;
            buffered -= c.observe(now, buffered);
            if i > 0 && now == ideal {
                // How far the newest sample's timestamp is from when it was captured.
                let newest = c.next_pts.unwrap() + frames_ns(buffered);
                worst = worst.max((newest as i64 - now as i64).abs());
            }
            while buffered >= FRAME {
                pts.push(c.take_pts());
                buffered -= FRAME;
            }
            i += 1;
        }
        (pts, worst)
    }

    fn assert_monotonic(pts: &[u64]) {
        for w in pts.windows(2) {
            assert!(w[1] >= w[0] + FRAME_NS, "never backwards, never overlapping: {} -> {}", w[0], w[1]);
        }
    }

    #[test]
    fn audio_clock_is_smooth_when_nothing_drifts() {
        let (pts, worst) = simulate(0, 1024, 10, None);
        assert!(pts.windows(2).all(|w| w[1] - w[0] == FRAME_NS), "exact 20 ms steps");
        assert!(worst < 2_000_000, "{worst}");
    }

    #[test]
    fn audio_clock_follows_a_slow_and_a_fast_card() {
        for ppm in [-2000, 2000] {
            // 0.2 % over 60 s is 120 ms of drift: held within the bound, steps never go back.
            let (pts, worst) = simulate(ppm, 1024, 60, None);
            assert_monotonic(&pts);
            assert!(worst <= DRIFT_NS + 5_000_000, "{ppm} ppm: {worst}");
        }
    }

    #[test]
    fn one_late_callback_does_not_move_the_clock() {
        let (pts, _) = simulate(0, 1024, 5, Some((100, 80_000_000)));
        assert!(pts.windows(2).all(|w| w[1] - w[0] == FRAME_NS), "a scheduling hiccup is not drift");
    }

    #[test]
    fn opus_encodes_20ms_frames_when_available() {
        let Ok(mut o) = Opus::new(160_000) else {
            eprintln!("libopus not installed: skipped");
            return;
        };
        let tone: Vec<f32> = (0..FRAME).flat_map(|i| {
            let s = (i as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.3;
            [s, s]
        }).collect();
        let pkt = o.encode(&tone).expect("one packet");
        assert!(pkt.len() > 10 && pkt.len() < 1500);
        assert!(o.encode(&tone[..10]).is_none(), "short input is refused, never read past the end");
        // The library is loaded once: more encoders share it.
        let again = Opus::new(96_000).expect("second encoder");
        assert!(std::ptr::eq(o.lib, again.lib));
    }

    /// Live check against the running PipeWire (reads the default output's monitor for 1 s;
    /// nothing is stored): `cargo test -p nfua-capture-d -- --ignored pipewire_live --nocapture`
    #[test]
    #[ignore]
    fn pipewire_live() {
        let packets = Arc::new(AtomicU64::new(0));
        let pc = packets.clone();
        let last = Arc::new(AtomicU64::new(0));
        let lc = last.clone();
        let sink: Sink = Arc::new(move |pts, _p| {
            assert!(pts >= lc.swap(pts, Ordering::Relaxed), "timestamps never go backwards");
            pc.fetch_add(1, Ordering::Relaxed);
        });
        let wake = nfua_capture_proto::sock::eventfd().unwrap();
        let cap = AudioCapture::start(&[(Source::Mix, sink)], Arc::new(AtomicBool::new(false)), Some(wake.as_raw_fd())).expect("streams");
        std::thread::sleep(std::time::Duration::from_millis(1200));
        let s = cap.samples[0].load(Ordering::Relaxed);
        assert!(!cap.failed(), "stream healthy");
        drop(cap);
        assert_eq!(nfua_capture_proto::sock::drain(wake.as_raw_fd()), 0, "our own teardown is not a failure");
        let n = packets.load(Ordering::Relaxed);
        println!("samples={s} packets={n}");
        assert!(s > RATE as u64 / 2, "at least half a second of audio arrived");
        assert!(n >= 25, "20 ms packets: {n}");
        let ts = now_ns();
        let l = last.load(Ordering::Relaxed);
        assert!(l.abs_diff(ts) < 1_000_000_000, "timestamps are on CLOCK_MONOTONIC: {l} vs {ts}");
    }
}

#[cfg(test)]
mod mkv_opus_tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::Arc as A;

    /// Real Opus packets in our MKV writer, decoded by an independent decoder when installed.
    #[test]
    fn opus_in_mkv_decodes_cleanly() {
        let (Ok(mut o), true) = (Opus::new(160_000), std::path::Path::new("/usr/bin/ffmpeg").is_file()) else {
            eprintln!("libopus or ffmpeg missing: skipped");
            return;
        };
        let track = nfua_mux::TrackSpec {
            codec: nfua_mux::Codec::Opus,
            config: nfua_mux::opus::opus_head(2, nfua_mux::opus::DEFAULT_PRE_SKIP, RATE),
            width: 0,
            height: 0,
            sample_rate: RATE,
            channels: 2,
            name: "Mix".into(),
            default_dur_ns: 20_000_000,
        };
        let mut w = nfua_mux::mkv::MkvWriter::new(Cursor::new(Vec::new()), vec![track], None).unwrap();
        for i in 0..100u64 {
            let tone: Vec<f32> = (0..FRAME).flat_map(|k| {
                let s = ((i as usize * FRAME + k) as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.3;
                [s, s]
            }).collect();
            let pkt = o.encode(&tone).unwrap();
            w.push(&nfua_mux::Packet { track: 0, pts_ns: 1_000_000_000 + i * 20_000_000, key: true, data: A::from(pkt) }).unwrap();
        }
        let f = w.finish().unwrap().into_inner();
        let path = std::env::temp_dir().join(format!("nfua-opus-{}.mkv", std::process::id()));
        std::fs::write(&path, &f).unwrap();
        let out = std::process::Command::new("/usr/bin/ffmpeg").args(["-v", "error", "-i"]).arg(&path).args(["-f", "null", "-"]).output().unwrap();
        let frames = std::process::Command::new("/usr/bin/ffprobe")
            .args(["-v", "quiet", "-count_frames", "-show_entries", "stream=nb_read_frames", "-of", "csv=p=0"])
            .arg(&path)
            .output()
            .unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&frames.stdout).trim(), "100", "every Opus frame decodes");
        // This decoder prints "Error parsing Opus packet header" for every Opus-in-Matroska file,
        // including files it writes itself from its own Opus encoder (same in MP4: silent). That
        // one line is not about our data; anything else is.
        let err = String::from_utf8_lossy(&out.stderr);
        let other: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty() && !l.contains("Error parsing Opus packet header")).collect();
        assert!(other.is_empty(), "decoder complained: {other:?}");
    }
}
