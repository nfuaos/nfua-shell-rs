//! One worker thread per capturing game: imports the game's ring on a Vulkan device of the same
//! GPU and driver, waits for the doorbell (its only regular wake-up), encodes frames into the
//! Instant Replay ring and the recording, and takes lossless screenshots. The game's queue never
//! waits on it.
//!
//! A slot the game handed over is used like this: wait (CPU, bounded) for the game's copy, take
//! it over from the game once (queue-family acquire), screenshot and/or convert it, hand it back
//! once (queue-family release), and give it back to the game only after that release really
//! completed on the GPU. Anything that did not complete in time is kept ("quarantined") and
//! checked again later, never handed back early.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nfua_capture_proto::config::{choose_codec, CaptureConfig, CodecPref, Encoders};
use nfua_capture_proto::ctl::{self, CtlMap};
use nfua_capture_proto::msg::RingInfo;
use nfua_capture_proto::sock;
use nfua_mux::interleave::Interleaver;
use nfua_mux::mkv::MkvWriter;
use nfua_mux::ring::PacketRing;
use nfua_mux::{Packet, TrackSpec};

use crate::save;
use crate::shot::{self, PixelLayout};
use crate::stream;
use crate::vk::encoder::{auto_bitrate, EncoderConfig, InputImage, VideoCodec, VkEncoder};
use crate::vk::import::{read_back, CopyState, ImportedRing};
use crate::vk::{DeviceMatch, Gpu};

/// Requests from the server thread.
pub enum Req {
    Ring(RingInfo, Vec<OwnedFd>),
    RingGone(u32),
    Config(Box<CaptureConfig>),
    /// Start / stop Instant Replay.
    Replay(bool),
    /// Start / stop Direct Record.
    Record(bool),
    /// Save the last `secs` of the replay ring.
    Save(u32),
    /// A screenshot was asked for (the layer takes it on the next present once a ring exists).
    Shot,
    Quit,
}

/// What the worker tells the server (shown as toasts, answered to `nfua-capture-ctl`).
#[derive(Debug, Clone)]
pub enum Note {
    Toast(String),
    Saved(PathBuf),
    Shot(PathBuf),
    Error(String),
    /// Encoder availability for the menu (`None` = capture not possible, with the reason).
    Capability(Result<String, String>),
    /// The recording asked for in game `pid` could not start (shown as an error; the daemon
    /// stops asking for it).
    RecordFailed { pid: u32, why: String },
}

pub struct Worker {
    tx: Sender<Req>,
    wake: OwnedFd,
    join: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn send(&self, r: Req) {
        if self.tx.send(r).is_ok() {
            sock::ring(self.wake.as_raw_fd());
        }
    }
}

/// Encode threads told to quit: joined later, never on the daemon's event loop (a worker may
/// be finishing a recording or waiting for a GPU that is recovering).
fn exiting() -> &'static Mutex<Vec<JoinHandle<()>>> {
    static E: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());
    &E
}

/// Join every worker that already finished (never blocks).
pub fn reap_exited() {
    if let Ok(mut v) = exiting().lock() {
        let (done, busy): (Vec<_>, Vec<_>) = std::mem::take(&mut *v).into_iter().partition(|h| h.is_finished());
        *v = busy;
        for h in done {
            let _ = h.join();
        }
    }
}

/// Shutdown: give quitting workers up to `limit` to finish their files, then return.
pub fn join_all(limit: Duration) {
    let t0 = Instant::now();
    loop {
        reap_exited();
        if exiting().lock().map(|v| v.is_empty()).unwrap_or(true) || t0.elapsed() >= limit {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.tx.send(Req::Quit);
        sock::ring(self.wake.as_raw_fd());
        if let Some(j) = self.join.take() {
            reap_exited();
            if let Ok(mut v) = exiting().lock() {
                v.push(j);
            }
        }
    }
}

pub struct Spawn {
    /// The game's process (identifies this worker's notes).
    pub pid: u32,
    pub device: DeviceMatch,
    pub game: String,
    pub ctl: Arc<CtlMap>,
    pub doorbell: OwnedFd,
    pub cfg: CaptureConfig,
    pub home: PathBuf,
    pub notes: Sender<Note>,
    pub notify_fd: i32,
    /// The layer's UI eventfd: rung after a slot is released while capture is off, so the layer
    /// can retire its ring.
    pub layer_ui: OwnedFd,
}

pub fn spawn(s: Spawn) -> std::io::Result<Worker> {
    let (tx, rx) = mpsc::channel();
    let wake = sock::eventfd()?;
    let wake_fd = wake.try_clone()?;
    let join = std::thread::Builder::new().name("nfua-capture-enc".into()).spawn(move || run(s, rx, wake_fd))?;
    Ok(Worker { tx, wake, join: Some(join) })
}

struct Recording {
    tx: SyncSender<Option<Packet>>,
    join: JoinHandle<Result<PathBuf, String>>,
}

/// Audio tracks after the video track (index 0).
const MIX_TRACK: usize = 1;
const MIC_TRACK: usize = 2;
/// The recorder puts audio and video back in time order within this window...
const REC_WINDOW_NS: u64 = 300_000_000;
/// ...holding at most this much (a stalled clock cannot grow it).
const REC_HOLD_BYTES: usize = 64 << 20;
/// A recording is synced to disk this often (a power loss keeps all but the last seconds).
const REC_SYNC: Duration = Duration::from_secs(5);
/// Bounded waits of the encode thread.
const COPY_WAIT_NS: u64 = 100_000_000;
const RELEASE_WAIT_NS: u64 = 2_000_000_000;
/// Encoder errors: a toast at most this often, and the encoder is rebuilt every few in a row;
/// after this many in a row encoding stops for the game.
const ERR_TOAST_NS: u64 = 10_000_000_000;
const ERR_REBUILD_EVERY: u32 = 3;
const ERR_GIVE_UP: u32 = 60;
/// Audio stream rebuilds after a PipeWire failure: at most this many per minute.
const AUDIO_RETRIES: u32 = 5;

fn opus_track(name: &str) -> TrackSpec {
    TrackSpec {
        codec: nfua_mux::Codec::Opus,
        config: nfua_mux::opus::opus_head(2, nfua_mux::opus::DEFAULT_PRE_SKIP, crate::audio::RATE),
        width: 0,
        height: 0,
        sample_rate: crate::audio::RATE,
        channels: 2,
        name: name.into(),
        default_dur_ns: 20_000_000,
    }
}

/// Where audio packets go, shared with the PipeWire thread (which must never block).
#[derive(Clone, Default)]
struct AudioRoute {
    replay: Option<Arc<Mutex<PacketRing>>>,
    replay_on: Arc<std::sync::atomic::AtomicBool>,
    rec: Arc<Mutex<Option<SyncSender<Option<Packet>>>>>,
}

/// Rebuild schedule of failed audio streams.
#[derive(Default)]
struct AudioRetry {
    at: Option<u64>,
    window_start: u64,
    attempts: u32,
}

struct State {
    s: Spawn,
    gpu: Option<Gpu>,
    ring: Option<ImportedRing>,
    enc: Option<VkEncoder>,
    codec: Option<VideoCodec>,
    track: Option<TrackSpec>,
    replay: Arc<Mutex<PacketRing>>,
    replay_on: bool,
    rec: Option<Recording>,
    /// Why encoding cannot work on this GPU (reported once, never retried per frame).
    no_encoder: Option<String>,
    audio: Option<crate::audio::AudioCapture>,
    /// Rung by the PipeWire thread when a stream fails.
    audio_wake: OwnedFd,
    audio_retry: AudioRetry,
    route: AudioRoute,
    mic_muted: Arc<std::sync::atomic::AtomicBool>,
    /// Slots whose copy was not signalled in time: `(slot, generation, desc)`.
    copying: Vec<(usize, u32, ctl::ReadySlot)>,
    /// Slots whose release to the game is not proven complete yet: `(slot, generation)`.
    releasing: Vec<(usize, u32)>,
    enc_errors: u32,
    last_err_note: u64,
}

fn note(s: &Spawn, n: Note) {
    if s.notes.send(n).is_ok() {
        sock::ring(s.notify_fd);
    }
}

fn game_dir(s: &Spawn) -> PathBuf {
    s.cfg.clips_dir(&s.home).join(&s.game)
}

fn bitrate(cfg: &CaptureConfig, w: u32, h: u32, codec: VideoCodec) -> u64 {
    if cfg.bitrate_mbps > 0 {
        cfg.bitrate_mbps as u64 * 1_000_000
    } else {
        auto_bitrate(w, h, cfg.fps, codec)
    }
}

/// The encoder a ring of `w`x`h` needs with these settings (pure). Odd sizes are encoded at the
/// even size below (4:2:0), so comparing this with the running encoder's config is what decides
/// a rebuild: never the raw ring size.
pub fn encoder_config(cfg: &CaptureConfig, codec: VideoCodec, w: u32, h: u32) -> Option<EncoderConfig> {
    let (ew, eh) = (w & !1, h & !1);
    if ew == 0 || eh == 0 {
        return None;
    }
    let fps = cfg.fps.max(1);
    Some(EncoderConfig { codec, width: ew, height: eh, fps, bitrate: bitrate(cfg, ew, eh, codec), gop: fps, full_range: cfg.full_range })
}

fn monotonic_ns() -> u64 {
    crate::server::monotonic_ns()
}

/// How long a capture request made before the game's first ring waits for it.
pub const RING_WAIT_NS: u64 = 3_000_000_000;

/// What the request logic needs from the encode side (the worker's [`State`], fakes in tests).
pub trait Engine {
    fn has_ring(&self) -> bool;
    fn recording(&self) -> bool;
    fn begin_record(&mut self) -> Result<(), String>;
    fn end_record(&mut self);
    fn set_replay(&mut self, on: bool);
    /// Withdraw a screenshot request the game never got to.
    fn cancel_shot(&mut self);
    fn tell(&self, n: Note);
}

/// Requests that need the game's ring. The ring is built by the layer on its next present after
/// capture is armed, so a hotkey pressed in a running game always arrives before it: such a
/// request waits (bounded) and runs the moment the ring is imported, instead of failing.
#[derive(Debug, Default)]
pub struct Control {
    pid: u32,
    /// Recording asked for, waiting for the ring until this time.
    record_wait: Option<u64>,
    /// The recording failed to start: further `Record(true)` are ignored until `Record(false)`
    /// (the daemon re-sends its wishes on every change and must not get a toast each time).
    record_refused: bool,
    replay_on: bool,
    replay_wait: Option<u64>,
    shot_wait: Option<u64>,
}

impl Control {
    pub fn new(pid: u32) -> Self {
        Self { pid, ..Self::default() }
    }

    fn record_failed(&mut self, e: &impl Engine, why: String) {
        self.record_wait = None;
        self.record_refused = true;
        e.tell(Note::RecordFailed { pid: self.pid, why: format!("Recording not started: {why}") });
    }

    fn start_record(&mut self, e: &mut impl Engine) {
        match e.begin_record() {
            Ok(()) => e.tell(Note::Toast("Recording started".into())),
            Err(why) => self.record_failed(e, why),
        }
    }

    pub fn record(&mut self, e: &mut impl Engine, on: bool, now: u64) {
        if !on {
            self.record_wait = None;
            self.record_refused = false;
            e.end_record();
            return;
        }
        if e.recording() || self.record_refused || self.record_wait.is_some() {
            return;
        }
        if e.has_ring() {
            self.start_record(e);
        } else {
            self.record_wait = Some(now + RING_WAIT_NS);
        }
    }

    pub fn replay(&mut self, e: &mut impl Engine, on: bool, now: u64) {
        let was = std::mem::replace(&mut self.replay_on, on);
        e.set_replay(on);
        if !on {
            self.replay_wait = None;
        } else if !was && !e.has_ring() {
            // Armed at once (frames are encoded as soon as they come); only reported if none come.
            self.replay_wait = Some(now + RING_WAIT_NS);
        }
    }

    pub fn shot(&mut self, e: &impl Engine, now: u64) {
        if !e.has_ring() && self.shot_wait.is_none() {
            self.shot_wait = Some(now + RING_WAIT_NS);
        }
    }

    /// The game's ring was imported: run what waited for it.
    pub fn ring_ready(&mut self, e: &mut impl Engine) {
        self.replay_wait = None;
        self.shot_wait = None;
        if self.record_wait.take().is_some() {
            self.start_record(e);
        }
    }

    /// The game's ring could not be imported: what waited for it fails now, with that reason.
    pub fn ring_failed(&mut self, e: &mut impl Engine, why: &str) {
        if self.record_wait.is_some() {
            self.record_failed(e, why.to_string());
        }
        if self.shot_wait.take().is_some() {
            e.cancel_shot();
        }
        self.replay_wait = None;
    }

    /// Requests whose ring never came: a clear error each.
    pub fn expire(&mut self, e: &mut impl Engine, now: u64) {
        let due = |t: Option<u64>| t.is_some_and(|t| now >= t);
        let secs = RING_WAIT_NS / 1_000_000_000;
        if due(self.record_wait) {
            self.record_failed(e, format!("the game sent no frames within {secs} s"));
        }
        if due(self.replay_wait) {
            self.replay_wait = None;
            e.tell(Note::Error(format!("Instant Replay is on, but the game sent no frames within {secs} s")));
        }
        if due(self.shot_wait) {
            self.shot_wait = None;
            e.cancel_shot();
            e.tell(Note::Error(format!("Screenshot not taken: the game sent no frames within {secs} s")));
        }
    }

    /// The next time [`Self::expire`] has something to do.
    pub fn deadline(&self) -> Option<u64> {
        [self.record_wait, self.replay_wait, self.shot_wait].into_iter().flatten().min()
    }
}

impl Engine for State {
    fn has_ring(&self) -> bool {
        self.ring.is_some()
    }
    fn recording(&self) -> bool {
        self.rec.is_some()
    }
    fn begin_record(&mut self) -> Result<(), String> {
        let r = self.start_record();
        self.update_audio();
        r
    }
    fn end_record(&mut self) {
        self.stop_record();
        self.update_audio();
    }
    fn set_replay(&mut self, on: bool) {
        self.replay_on = on;
        self.update_audio();
    }
    fn cancel_shot(&mut self) {
        self.s.ctl.present_work.fetch_and(!ctl::WORK_SHOT, Ordering::AcqRel);
    }
    fn tell(&self, n: Note) {
        note(&self.s, n);
    }
}


impl State {
    fn gpu(&mut self) -> Result<&Gpu, String> {
        if self.gpu.is_none() {
            let g = Gpu::open(Some(self.s.device))?;
            let enc = Encoders { h264: g.encode.h264, hevc: g.encode.h265, av1: false };
            let cap = match choose_codec(self.s.cfg.codec, enc) {
                Ok((c, n)) => Ok(format!("{} on {}{}", c.label(), g.name, n.map(|x| format!(" ({x})")).unwrap_or_default())),
                Err(e) => Err(e.to_string()),
            };
            note(&self.s, Note::Capability(cap));
            self.gpu = Some(g);
        }
        Ok(self.gpu.as_ref().unwrap())
    }

    fn gpu_lost(&self) -> bool {
        self.gpu.as_ref().is_some_and(Gpu::is_lost)
    }

    fn drop_ring(&mut self) {
        // Slots of this ring still out are the old page generation's: nothing to give back.
        self.copying.clear();
        self.releasing.clear();
        if let (Some(g), Some(mut r)) = (self.gpu.as_ref(), self.ring.take()) {
            r.destroy(g);
        }
    }

    fn drop_encoder(&mut self) {
        if let (Some(g), Some(e)) = (self.gpu.as_ref(), self.enc.take()) {
            e.destroy(g);
        }
    }

    /// The device is gone: everything made on it goes too (imports, encoder, the device), the
    /// slots we held go back to the game, and the user is told once. A new ring from the game
    /// opens a fresh device.
    fn device_lost(&mut self) {
        let gen = self.ring.as_ref().map(|r| r.gen).unwrap_or(0);
        let held: Vec<usize> = self.copying.iter().map(|c| c.0).chain(self.releasing.iter().map(|r| r.0)).collect();
        self.drop_encoder();
        self.drop_ring();
        self.gpu = None;
        for s in held {
            self.s.ctl.release(s, gen);
        }
        note(&self.s, Note::Error("Capture stopped: the GPU was reset".into()));
    }

    /// Encoder for the current ring size and settings (created on the first frame that needs
    /// one, rebuilt only when what it encodes really changes).
    fn encoder(&mut self) -> Result<(), String> {
        let (w, h) = match self.ring.as_ref() {
            Some(r) => (r.w, r.h),
            None => return Err("no ring".into()),
        };
        let cfg = self.s.cfg.clone();
        let g = self.gpu()?;
        let enc_set = Encoders { h264: g.encode.h264, hevc: g.encode.h265, av1: false };
        let (pref, _) = choose_codec(cfg.codec, enc_set).map_err(|e| e.to_string())?;
        let codec = if pref == CodecPref::H264 { VideoCodec::H264 } else { VideoCodec::H265 };
        let want = encoder_config(&cfg, codec, w, h).ok_or("picture too small to encode")?;
        if self.enc.as_ref().is_some_and(|e| e.cfg == want && !e.broken) {
            return Ok(());
        }
        self.drop_encoder();
        let g = self.gpu.as_ref().unwrap();
        let e = VkEncoder::new(g, want)?;
        let (rec, cw, ch) = match stream::config_record(codec, &e.header) {
            Some(r) => r,
            None => {
                e.destroy(g);
                return Err("encoder parameter sets did not parse".into());
            }
        };
        let track = stream::video_track(codec, rec, cw, ch, want.fps);
        let changed = self.track.as_ref() != Some(&track);
        self.track = Some(track);
        self.codec = Some(codec);
        self.enc = Some(e);
        if changed {
            // A new stream format: the replay ring cannot mix parameter sets, and an open
            // recording is closed and continued in a new file (its header describes the old one).
            if let Ok(mut r) = self.replay.lock() {
                *r = PacketRing::new(self.s.cfg.replay_secs as u64 * 1_000_000_000, self.s.cfg.replay_max_mb as usize * 1024 * 1024, 0);
            }
            if self.rec.is_some() {
                self.stop_record();
                if let Err(e) = self.start_record() {
                    note(&self.s, Note::Error(format!("Recording not continued: {e}")));
                }
            }
        }
        Ok(())
    }

    fn frame(&mut self, slot: usize, d: ctl::ReadySlot) {
        let Some(ring) = self.ring.as_ref() else { return };
        let gen = ring.gen;
        if slot >= ring.slots.len() {
            self.s.ctl.release(slot, gen);
            return;
        }
        // CPU wait for the game's copy: bounded, so a hung game cannot wedge us.
        match ring.copy_state(self.gpu.as_ref().unwrap(), d.tl_value, COPY_WAIT_NS) {
            CopyState::Done => self.use_slot(slot, d),
            // Not touched yet: kept until the copy is proven done (checked again soon).
            CopyState::Pending => self.copying.push((slot, gen, d)),
            CopyState::Lost => self.device_lost(),
        }
    }

    /// One use of a slot whose copy is complete: acquire once, read, release once.
    fn use_slot(&mut self, slot: usize, d: ctl::ReadySlot) {
        let gen = self.ring.as_ref().map(|r| r.gen).unwrap_or(0);
        let want_shot = d.flags & ctl::SLOT_FLAG_SHOT != 0;
        let want_enc = d.flags & ctl::SLOT_FLAG_ENCODE != 0 && (self.replay_on || self.rec.is_some()) && self.no_encoder.is_none();
        if !want_shot && !want_enc {
            self.give_back(slot, gen);
            return;
        }
        let (Some(g), Some(r)) = (self.gpu.as_ref(), self.ring.as_mut()) else { return };
        if r.acquire(g, slot).is_err() {
            if g.is_lost() {
                self.device_lost();
            } else {
                // Nothing was queued: the slot can go straight back.
                self.give_back(slot, gen);
            }
            return;
        }
        if want_shot {
            self.screenshot(slot);
        }
        if want_enc && !self.gpu_lost() {
            match self.encode(slot, d) {
                Ok(()) => self.enc_errors = 0,
                Err(e) => self.on_encode_error(e),
            }
        }
        if self.gpu_lost() {
            self.device_lost();
            return;
        }
        let (Some(g), Some(r)) = (self.gpu.as_ref(), self.ring.as_mut()) else { return };
        let released = r.release(g, slot).and_then(|_| r.release_done(g, slot, RELEASE_WAIT_NS));
        match released {
            Ok(true) => self.give_back(slot, gen),
            Ok(false) => self.releasing.push((slot, gen)),
            Err(_) if g.is_lost() => self.device_lost(),
            Err(_) => {
                // The release could not even be queued: wait for our queue, then the game may
                // take the slot (its own acquire discards the contents).
                let _ = unsafe { g.device.queue_wait_idle(g.compute_q) };
                self.give_back(slot, gen);
            }
        }
    }

    fn give_back(&self, slot: usize, gen: u32) {
        self.s.ctl.release(slot, gen);
        if self.s.ctl.present_work.load(Ordering::Acquire) & (ctl::WORK_CAPTURE | ctl::WORK_SHOT) == 0 {
            sock::ring(self.s.layer_ui.as_raw_fd());
        }
    }

    /// Quarantined slots: give back what completed, process copies that finished late.
    fn poll_pending(&mut self) {
        let gen = self.ring.as_ref().map(|r| r.gen).unwrap_or(0);
        for (slot, sg) in std::mem::take(&mut self.releasing) {
            let (Some(g), Some(r)) = (self.gpu.as_ref(), self.ring.as_ref()) else { return };
            if sg != gen {
                continue;
            }
            match r.release_done(g, slot, 0) {
                Ok(true) => self.give_back(slot, gen),
                Ok(false) => self.releasing.push((slot, sg)),
                Err(_) => return self.device_lost(),
            }
        }
        for (slot, sg, mut d) in std::mem::take(&mut self.copying) {
            let (Some(g), Some(r)) = (self.gpu.as_ref(), self.ring.as_ref()) else { return };
            if sg != gen {
                continue;
            }
            match r.copy_state(g, d.tl_value, 0) {
                CopyState::Done => {
                    // Too late for the stream (newer frames went on): only a screenshot is kept.
                    d.flags &= ctl::SLOT_FLAG_SHOT;
                    self.use_slot(slot, d);
                }
                CopyState::Pending => self.copying.push((slot, sg, d)),
                CopyState::Lost => return self.device_lost(),
            }
        }
    }

    fn on_encode_error(&mut self, e: String) {
        if self.gpu_lost() {
            return;
        }
        self.enc_errors += 1;
        let broken = self.enc.as_ref().is_some_and(|x| x.broken);
        if broken || self.enc_errors.is_multiple_of(ERR_REBUILD_EVERY) {
            self.drop_encoder();
        }
        if self.track.is_none() {
            // An encoder that cannot even be created stays off for this game (one toast).
            self.no_encoder = Some(e.clone());
            note(&self.s, Note::Error(format!("Encoder error: {e}")));
            return;
        }
        if self.enc_errors >= ERR_GIVE_UP {
            self.drop_encoder();
            self.no_encoder = Some(e.clone());
            note(&self.s, Note::Error(format!("Encoding stopped: {e}")));
            return;
        }
        // A transient error: the replay ring is kept, at most one toast per period.
        let now = monotonic_ns();
        if now.saturating_sub(self.last_err_note) >= ERR_TOAST_NS {
            self.last_err_note = now;
            note(&self.s, Note::Error(format!("Encoder error: {e}")));
        }
    }

    fn encode(&mut self, slot: usize, d: ctl::ReadySlot) -> Result<(), String> {
        self.encoder()?;
        let ring = self.ring.as_ref().ok_or("no ring")?;
        let s = &ring.slots[slot];
        // The whole image, sampled 1:1; the encoder keeps its even-sized top-left part.
        let input = InputImage { image: s.image, view: s.view, content: (ring.w, ring.h) };
        let g = self.gpu.as_ref().unwrap();
        let enc = self.enc.as_mut().unwrap();
        let f = enc.encode(g, &input)?;
        self.s.ctl.stats.encoded.fetch_add(1, Ordering::Relaxed);
        let codec = self.codec.unwrap();
        let p = stream::packet(0, d.pts_ns, f.key, stream::to_sample(codec, &f.data));
        if self.replay_on {
            if let Ok(mut r) = self.replay.lock() {
                r.push(p.clone());
                // The byte cap had to drop the only GOP: start a new one right away.
                if r.take_idr_request() {
                    enc.force_idr();
                }
            }
        }
        if let Some(rec) = self.rec.as_ref() {
            // Blocking: a slow disk holds back the encoder, the game then just finds no free
            // slot (frames are dropped at capture, never encoded packets).
            if rec.tx.send(Some(p)).is_err() {
                // The writer stopped (disk error): finish and report it now.
                self.stop_record();
            }
        }
        Ok(())
    }

    /// Every track of a clip: video, then the audio tracks that are configured.
    fn tracks(&self) -> Option<Vec<TrackSpec>> {
        let mut t = vec![self.track.clone()?];
        if self.s.cfg.audio {
            t.push(opus_track("Mix"));
            if self.s.cfg.mic {
                t.push(opus_track("Mic"));
            }
        }
        Some(t)
    }

    /// Audio streams run exactly while something records (zero wake-ups otherwise).
    fn update_audio(&mut self) {
        let want = (self.replay_on || self.rec.is_some()) && self.s.cfg.audio;
        self.route.replay_on.store(self.replay_on, Ordering::Relaxed);
        if !want {
            self.audio = None;
            self.audio_retry = AudioRetry::default();
            return;
        }
        if self.audio.is_some() {
            return;
        }
        let mk = |track: usize, route: AudioRoute| -> crate::audio::Sink {
            Arc::new(move |pts: u64, data: Vec<u8>| {
                let p = stream::packet(track, pts, true, data);
                if route.replay_on.load(Ordering::Relaxed) {
                    if let Some(r) = route.replay.as_ref() {
                        if let Ok(mut r) = r.lock() {
                            r.push(p.clone());
                        }
                    }
                }
                if let Ok(g) = route.rec.lock() {
                    if let Some(tx) = g.as_ref() {
                        let _ = tx.try_send(Some(p));
                    }
                }
            })
        };
        let mut sources = vec![(crate::audio::Source::Mix, mk(MIX_TRACK, self.route.clone()))];
        if self.s.cfg.mic {
            sources.push((crate::audio::Source::Mic, mk(MIC_TRACK, self.route.clone())));
        }
        match crate::audio::AudioCapture::start(&sources, self.mic_muted.clone(), Some(self.audio_wake.as_raw_fd())) {
            Ok(a) => self.audio = Some(a),
            Err(e) => {
                note(&self.s, Note::Error(format!("No audio: {e}")));
                // Do not retry on every request: audio stays off until the settings change.
                self.s.cfg.audio = false;
            }
        }
    }

    /// A PipeWire stream failed (server restart, relink failure): rebuild with backoff, at most
    /// a few times a minute; the packets keep their monotonic timestamps across the gap.
    fn audio_failed(&mut self, now: u64) {
        if !self.audio.as_ref().is_some_and(|a| a.failed()) {
            return;
        }
        self.audio = None;
        let r = &mut self.audio_retry;
        if now.saturating_sub(r.window_start) > 60_000_000_000 {
            r.window_start = now;
            r.attempts = 0;
        }
        if r.attempts >= AUDIO_RETRIES {
            r.at = None;
            note(&self.s, Note::Error("Audio lost: PipeWire keeps failing".into()));
            return;
        }
        r.at = Some(now + (500_000_000u64 << r.attempts.min(5)));
        r.attempts += 1;
    }

    fn audio_retry_due(&mut self, now: u64) {
        if self.audio_retry.at.is_some_and(|t| now >= t) {
            self.audio_retry.at = None;
            self.update_audio();
        }
    }

    fn screenshot(&mut self, slot: usize) {
        let ring = self.ring.as_ref().unwrap();
        let (w, h, fmt) = (ring.w, ring.h, ring.format.as_raw());
        let img = ring.slots[slot].image;
        let Some(layout) = PixelLayout::from_vk(fmt) else {
            note(&self.s, Note::Error("Screenshot: this HDR format is not supported yet".into()));
            return;
        };
        let px = match read_back(self.gpu.as_ref().unwrap(), img, w, h) {
            Ok(p) => p,
            Err(e) => return note(&self.s, Note::Error(format!("Screenshot failed: {e}"))),
        };
        let job = save::Job {
            what: save::What::Shot { px, w, h, layout, dir: self.s.cfg.shots_dir(&self.s.home), game: self.s.game.clone() },
            notes: self.s.notes.clone(),
            notify_fd: self.s.notify_fd,
        };
        if !save::submit(job) {
            note(&self.s, Note::Error("Screenshot skipped: still saving the previous ones".into()));
        }
    }

    fn save(&mut self, secs: u32) {
        let Some(tracks) = self.tracks() else {
            return note(&self.s, Note::Error("Instant Replay has nothing to save yet".into()));
        };
        let snap = self.replay.lock().ok().and_then(|r| r.snapshot(secs as u64 * 1_000_000_000));
        let Some(snap) = snap else {
            return note(&self.s, Note::Error("Instant Replay has nothing to save yet".into()));
        };
        let job = save::Job {
            what: save::What::Clip { tracks, snap, dir: game_dir(&self.s), game: self.s.game.clone() },
            notes: self.s.notes.clone(),
            notify_fd: self.s.notify_fd,
        };
        if !save::submit(job) {
            note(&self.s, Note::Error("Replay not saved: still saving the previous clips".into()));
        }
    }

    fn start_record(&mut self) -> Result<(), String> {
        self.encoder()?;
        if let Some(e) = self.enc.as_mut() {
            e.force_idr();
        }
        let tracks = self.tracks().ok_or("no encoder")?;
        let stamp = shot::local_stamp().1;
        let game = self.s.game.clone();
        let (path, file) = shot::create_new_in(&game_dir(&self.s), |n| clip_name(&game, "Record", &stamp, n, "mkv")).map_err(|e| e.to_string())?;
        let (tx, rx) = mpsc::sync_channel::<Option<Packet>>(256);
        let join = std::thread::Builder::new()
            .name("nfua-capture-rec".into())
            .spawn(move || record_thread(path, file, tracks, rx))
            .map_err(|e| e.to_string())?;
        if let Ok(mut g) = self.route.rec.lock() {
            *g = Some(tx.clone());
        }
        self.rec = Some(Recording { tx, join });
        Ok(())
    }

    fn stop_record(&mut self) {
        if let Ok(mut g) = self.route.rec.lock() {
            *g = None;
        }
        if let Some(r) = self.rec.take() {
            let _ = r.tx.send(None);
            match r.join.join() {
                Ok(Ok(p)) => note(&self.s, Note::Saved(p)),
                Ok(Err(e)) => note(&self.s, Note::Error(format!("Recording failed: {e}"))),
                Err(_) => note(&self.s, Note::Error("Recording failed".into())),
            }
        }
    }
}

/// The recording's writer thread: audio and video come from different threads and are put back
/// in time order (bounded in time and bytes) before they reach the file.
fn record_thread(path: PathBuf, file: File, tracks: Vec<TrackSpec>, rx: Receiver<Option<Packet>>) -> Result<PathBuf, String> {
    lower_io_priority();
    let mut w = MkvWriter::new(BufWriter::with_capacity(1 << 20, file), tracks, None).map_err(|e| e.to_string())?;
    let n_tracks = w.track_count();
    let mut il = Interleaver::new(REC_WINDOW_NS, REC_HOLD_BYTES);
    let mut last_sync = Instant::now();
    while let Ok(Some(p)) = rx.recv() {
        // A track switched on after the file started (audio, mic) is not in this file.
        if p.track >= n_tracks {
            continue;
        }
        for q in il.push(p) {
            w.push(&q).map_err(|e| e.to_string())?;
        }
        if last_sync.elapsed() >= REC_SYNC {
            last_sync = Instant::now();
            let out = w.get_mut();
            out.flush().map_err(|e| e.to_string())?;
            out.get_ref().sync_data().map_err(|e| e.to_string())?;
        }
    }
    for q in il.finish() {
        w.push(&q).map_err(|e| e.to_string())?;
    }
    let f = w.finish().map_err(|e| e.to_string())?;
    let f = f.into_inner().map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    Ok(path)
}

/// `<Game>_<Kind>_YYYY-MM-DD_HH-MM-SS[_N].<ext>`
pub fn clip_name(game: &str, kind: &str, stamp: &str, n: u32, ext: &str) -> String {
    if n == 0 {
        format!("{game}_{kind}_{stamp}.{ext}")
    } else {
        format!("{game}_{kind}_{stamp}_{n}.{ext}")
    }
}

/// Best-effort idle-class I/O for file writers (never competes with the game's loads).
pub fn lower_io_priority() {
    // ioprio_set(IOPRIO_WHO_PROCESS, 0 = this thread, IOPRIO_CLASS_BE << 13 | 7)
    unsafe {
        libc::syscall(libc::SYS_ioprio_set, 1, 0, (2 << 13) | 7);
    }
}

fn run(s: Spawn, rx: Receiver<Req>, wake: OwnedFd) {
    let audio_wake = match sock::eventfd() {
        Ok(f) => f,
        Err(_) => return,
    };
    let mut st = State {
        replay: Arc::new(Mutex::new(PacketRing::new(s.cfg.replay_secs as u64 * 1_000_000_000, s.cfg.replay_max_mb as usize * 1024 * 1024, 0))),
        s,
        gpu: None,
        ring: None,
        enc: None,
        codec: None,
        track: None,
        replay_on: false,
        rec: None,
        no_encoder: None,
        audio: None,
        audio_wake,
        audio_retry: AudioRetry::default(),
        route: AudioRoute::default(),
        mic_muted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        copying: Vec::new(),
        releasing: Vec::new(),
        enc_errors: 0,
        last_err_note: 0,
    };
    st.route.replay = Some(st.replay.clone());
    st.mic_muted.store(st.s.cfg.mic_muted, Ordering::Relaxed);
    let mut pend = Control::new(st.s.pid);
    let door = st.s.doorbell.as_raw_fd();
    let mut fds = [
        libc::pollfd { fd: door, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: st.audio_wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
    ];
    loop {
        for f in fds.iter_mut() {
            f.revents = 0;
        }
        // No timeout while nothing is pending: the doorbell, requests and audio failures are the
        // only wake-ups. Quarantined slots are looked at again every 10 ms; an audio rebuild
        // wakes us at its time.
        let now = monotonic_ns();
        let mut timeout: i32 = -1;
        if !st.copying.is_empty() || !st.releasing.is_empty() {
            timeout = 10;
        }
        for t in [st.audio_retry.at, pend.deadline()].into_iter().flatten() {
            // Rounded up: waking a little late is fine, waking early only spins.
            let ms = (t.saturating_sub(now).div_ceil(1_000_000)).min(60_000) as i32;
            timeout = if timeout < 0 { ms } else { timeout.min(ms) };
        }
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if fds[1].revents != 0 {
            sock::drain(fds[1].fd);
        }
        let now = monotonic_ns();
        while let Ok(r) = rx.try_recv() {
            match r {
                Req::Quit => {
                    st.audio = None;
                    st.stop_record();
                    st.drop_encoder();
                    st.drop_ring();
                    return;
                }
                Req::Ring(info, fds) => {
                    st.drop_ring();
                    match st.gpu().and_then(|g| ImportedRing::import(g, &info, fds)) {
                        Ok(r) => {
                            st.ring = Some(r);
                            pend.ring_ready(&mut st);
                        }
                        Err(e) => {
                            let why = format!("Capture unavailable: {e}");
                            note(&st.s, Note::Error(why.clone()));
                            pend.ring_failed(&mut st, &why);
                        }
                    }
                }
                Req::RingGone(gen) => {
                    if st.ring.as_ref().is_some_and(|r| r.gen == gen) {
                        st.drop_ring();
                    }
                }
                Req::Config(c) => {
                    let resize = c.replay_secs != st.s.cfg.replay_secs || c.replay_max_mb != st.s.cfg.replay_max_mb;
                    let restart_audio = c.audio != st.s.cfg.audio || c.mic != st.s.cfg.mic;
                    st.mic_muted.store(c.mic_muted, Ordering::Relaxed);
                    // Codec, bitrate, fps and range changes reach the encoder on the next frame:
                    // `encoder()` compares what is wanted with what runs.
                    st.s.cfg = *c;
                    if restart_audio {
                        st.audio = None;
                        st.audio_retry = AudioRetry::default();
                        st.update_audio();
                    }
                    if resize {
                        if let Ok(mut r) = st.replay.lock() {
                            r.set_keep(st.s.cfg.replay_secs as u64 * 1_000_000_000, st.s.cfg.replay_max_mb as usize * 1024 * 1024);
                        }
                    }
                }
                Req::Replay(on) => pend.replay(&mut st, on, now),
                Req::Record(on) => pend.record(&mut st, on, now),
                Req::Shot => pend.shot(&st, now),
                Req::Save(secs) => st.save(secs),
            }
        }
        let now = monotonic_ns();
        pend.expire(&mut st, now);
        if fds[2].revents != 0 {
            sock::drain(fds[2].fd);
            st.audio_failed(now);
        }
        st.audio_retry_due(now);
        if fds[0].revents != 0 {
            sock::drain(door);
        }
        st.poll_pending();
        let (gen, n) = st.ring.as_ref().map(|r| (r.gen, r.slots.len())).unwrap_or((0, 0));
        if gen != 0 {
            while let Some((slot, d)) = st.s.ctl.take_ready(gen, n) {
                st.frame(slot, d);
                if st.ring.is_none() {
                    break;
                }
            }
        }
    }
}

/// Where a clip of `game` goes (for status output).
pub fn clips_for(cfg: &CaptureConfig, home: &Path, game: &str) -> PathBuf {
    cfg.clips_dir(home).join(game)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_names_are_distinct_per_kind() {
        assert_eq!(clip_name("CS2", "Replay", "2026-12-10_12-00-00", 0, "mp4"), "CS2_Replay_2026-12-10_12-00-00.mp4");
        assert_eq!(clip_name("CS2", "Record", "2026-12-10_12-00-00", 2, "mkv"), "CS2_Record_2026-12-10_12-00-00_2.mkv");
    }

    #[test]
    fn odd_window_sizes_reuse_the_running_encoder() {
        let cfg = CaptureConfig::default();
        // A 1367x769 window is encoded at 1366x768, and the next frame of the same window asks
        // for exactly that config again: no per-frame rebuild.
        let first = encoder_config(&cfg, VideoCodec::H264, 1367, 769).unwrap();
        assert_eq!((first.width, first.height), (1366, 768));
        assert_eq!(encoder_config(&cfg, VideoCodec::H264, 1367, 769), Some(first), "same frame size: same encoder");
        assert_eq!(encoder_config(&cfg, VideoCodec::H264, 1366, 768), Some(first), "the even size below: same encoder");
        assert_ne!(encoder_config(&cfg, VideoCodec::H264, 1369, 769), Some(first), "a real resize rebuilds");
        assert_ne!(encoder_config(&cfg, VideoCodec::H265, 1367, 769), Some(first), "a codec change rebuilds");
        let faster = CaptureConfig { fps: cfg.fps * 2, ..cfg.clone() };
        assert_ne!(encoder_config(&faster, VideoCodec::H264, 1367, 769), Some(first), "a live fps change reaches the encoder");
        let rate = CaptureConfig { bitrate_mbps: 77, ..cfg.clone() };
        assert_eq!(encoder_config(&rate, VideoCodec::H264, 1367, 769).unwrap().bitrate, 77_000_000, "and a bitrate change");
        assert_eq!(encoder_config(&cfg, VideoCodec::H264, 1, 1), None, "nothing to encode");
    }

    /// The encode side, minus the GPU.
    #[derive(Default)]
    struct FakeEngine {
        ring: bool,
        rec: bool,
        replay: bool,
        starts: u32,
        fail_start: Option<String>,
        shot_cancelled: bool,
        notes: std::cell::RefCell<Vec<Note>>,
    }

    impl Engine for FakeEngine {
        fn has_ring(&self) -> bool {
            self.ring
        }
        fn recording(&self) -> bool {
            self.rec
        }
        fn begin_record(&mut self) -> Result<(), String> {
            if !self.ring {
                return Err("no ring".into());
            }
            self.starts += 1;
            if let Some(e) = self.fail_start.clone() {
                return Err(e);
            }
            self.rec = true;
            Ok(())
        }
        fn end_record(&mut self) {
            self.rec = false;
        }
        fn set_replay(&mut self, on: bool) {
            self.replay = on;
        }
        fn cancel_shot(&mut self) {
            self.shot_cancelled = true;
        }
        fn tell(&self, n: Note) {
            self.notes.borrow_mut().push(n);
        }
    }

    fn texts(e: &FakeEngine) -> Vec<String> {
        e.notes
            .borrow_mut()
            .drain(..)
            .map(|n| match n {
                Note::Toast(t) => format!("toast: {t}"),
                Note::Error(t) => format!("error: {t}"),
                Note::RecordFailed { pid, why } => format!("record failed {pid}: {why}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn record_before_the_ring_starts_once_the_ring_arrives() {
        let (mut e, mut c) = (FakeEngine::default(), Control::new(42));
        // Alt+F9 in a running game: the ring is built on the layer's next present.
        c.record(&mut e, true, 1_000);
        assert!(!e.rec && e.starts == 0, "no ring yet: waiting, not failing");
        assert!(texts(&e).is_empty(), "no 'no ring' error");
        assert_eq!(c.deadline(), Some(1_000 + RING_WAIT_NS));
        // The daemon re-sends its wishes on every change: still one start.
        c.record(&mut e, true, 2_000);
        c.expire(&mut e, 1_000 + RING_WAIT_NS - 1);
        assert!(texts(&e).is_empty());
        // The ring arrives: the recording starts right away, with the usual toast.
        e.ring = true;
        c.ring_ready(&mut e);
        assert!(e.rec);
        assert_eq!(e.starts, 1);
        assert_eq!(texts(&e), vec!["toast: Recording started"]);
        assert_eq!(c.deadline(), None, "nothing left waiting");
        c.expire(&mut e, u64::MAX);
        c.record(&mut e, true, 5_000);
        assert_eq!(e.starts, 1, "already recording");
        assert!(texts(&e).is_empty());
        // With the ring up a press starts at once.
        c.record(&mut e, false, 6_000);
        assert!(!e.rec);
        c.record(&mut e, true, 7_000);
        assert!(e.rec && e.starts == 2);
        assert_eq!(texts(&e), vec!["toast: Recording started"]);
    }

    #[test]
    fn record_with_no_ring_in_time_fails_once_clearly() {
        let (mut e, mut c) = (FakeEngine::default(), Control::new(7));
        c.record(&mut e, true, 0);
        c.expire(&mut e, RING_WAIT_NS);
        assert_eq!(texts(&e), vec!["record failed 7: Recording not started: the game sent no frames within 3 s"]);
        // Wishes re-sent before the daemon took note: ignored, no toast storm, no late start.
        c.record(&mut e, true, RING_WAIT_NS + 1);
        e.ring = true;
        c.ring_ready(&mut e);
        assert!(!e.rec && e.starts == 0, "a request that timed out never starts later");
        assert!(texts(&e).is_empty());
        // The daemon clears it (Record(false)); the next press works.
        c.record(&mut e, false, RING_WAIT_NS + 2);
        c.record(&mut e, true, RING_WAIT_NS + 3);
        assert!(e.rec);
        // A ring that cannot be imported fails a waiting request with the reason.
        let (mut e, mut c) = (FakeEngine::default(), Control::new(8));
        c.record(&mut e, true, 0);
        c.shot(&e, 0);
        c.ring_failed(&mut e, "Capture unavailable: bad modifier");
        assert_eq!(texts(&e), vec!["record failed 8: Recording not started: Capture unavailable: bad modifier"]);
        assert!(e.shot_cancelled);
        assert_eq!(c.deadline(), None);
        // An encoder that will not start: reported once, not on every re-sent wish.
        let (mut e, mut c) = (FakeEngine { ring: true, fail_start: Some("no encoder".into()), ..FakeEngine::default() }, Control::new(9));
        c.record(&mut e, true, 0);
        c.record(&mut e, true, 1);
        assert_eq!(e.starts, 1);
        assert_eq!(texts(&e), vec!["record failed 9: Recording not started: no encoder"]);
    }

    #[test]
    fn replay_and_screenshot_wait_for_the_ring() {
        let (mut e, mut c) = (FakeEngine::default(), Control::new(1));
        c.replay(&mut e, true, 0);
        assert!(e.replay, "armed at once: frames are encoded as soon as they come");
        c.shot(&e, 10);
        c.replay(&mut e, true, 20); // re-sent wish: no new deadline
        assert_eq!(c.deadline(), Some(RING_WAIT_NS));
        e.ring = true;
        c.ring_ready(&mut e);
        c.expire(&mut e, u64::MAX);
        assert!(texts(&e).is_empty() && !e.shot_cancelled, "the layer takes the shot on the ring it just built");
        // No ring ever: one clear error each, and the shot request is withdrawn (no surprise
        // screenshot minutes later).
        let (mut e, mut c) = (FakeEngine::default(), Control::new(1));
        c.replay(&mut e, true, 0);
        c.shot(&e, 0);
        c.expire(&mut e, RING_WAIT_NS);
        assert_eq!(
            texts(&e),
            vec!["error: Instant Replay is on, but the game sent no frames within 3 s", "error: Screenshot not taken: the game sent no frames within 3 s"]
        );
        assert!(e.shot_cancelled && e.replay, "replay stays armed");
        // Turned off while waiting: nothing to report.
        let (mut e, mut c) = (FakeEngine::default(), Control::new(1));
        c.replay(&mut e, true, 0);
        c.replay(&mut e, false, 1);
        c.expire(&mut e, u64::MAX);
        assert!(texts(&e).is_empty());
        // Shots with a ring up need nothing from here.
        let (e, mut c) = (FakeEngine { ring: true, ..FakeEngine::default() }, Control::new(1));
        c.shot(&e, 0);
        assert_eq!(c.deadline(), None);
    }

    #[test]
    fn exiting_workers_never_block_the_caller() {
        // A worker thread that takes long to quit (finishing a file, GPU recovering).
        let (tx, rx) = mpsc::channel::<Req>();
        let wake = sock::eventfd().unwrap();
        let join = std::thread::spawn(move || {
            let _ = rx.recv();
            std::thread::sleep(Duration::from_millis(300));
        });
        let w = Worker { tx, wake, join: Some(join) };
        let t0 = Instant::now();
        drop(w);
        assert!(t0.elapsed() < Duration::from_millis(100), "drop returned at once");
        join_all(Duration::from_secs(5));
        assert!(exiting().lock().unwrap().is_empty(), "joined later");
    }
}
