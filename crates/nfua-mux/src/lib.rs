//! Container writing for NFUA capture, no external libraries:
//!
//! - [`bits`]: bit reader/writer, exp-Golomb, emulation-prevention handling.
//! - [`nal`]: Annex-B splitting, H.264 / H.265 parameter-set parsing, `avcC` / `hvcC`.
//! - [`av1`]: AV1 sequence-header parsing and `av1C`.
//! - [`opus`]: `OpusHead` (MKV) and `dOps` (MP4).
//! - [`mp4`]: faststart MP4 with an edit list that trims the GOP pre-roll.
//! - [`mkv`]: Matroska written cluster by cluster (crash-safe up to the last cluster).
//! - [`interleave`]: bounded PTS interleaver feeding the MKV writer.
//! - [`ring`]: the Instant Replay packet ring with GOP-granular eviction and a hard byte cap.
//! - [`synth`]: a tiny, valid H.264 stream for tests and self-checks.

pub mod av1;
pub mod bits;
pub mod interleave;
pub mod mkv;
pub mod mp4;
pub mod nal;
pub mod opus;
pub mod ring;
pub mod synth;

use std::sync::Arc;

/// Codec of a track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
    Opus,
    /// Signed 16-bit little-endian PCM (MKV only).
    PcmS16,
}

impl Codec {
    pub fn is_video(self) -> bool {
        matches!(self, Codec::H264 | Codec::Hevc | Codec::Av1)
    }
}

/// A track as the writers need it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackSpec {
    pub codec: Codec,
    /// `avcC` / `hvcC` / `av1C` record for video, `OpusHead` for Opus, empty for PCM.
    pub config: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub sample_rate: u32,
    pub channels: u16,
    /// Shown by players (`Mix`, `Game`, `Voice`, `Mic`).
    pub name: String,
    /// Nominal duration of one sample (ns), used for the last sample of a clip.
    pub default_dur_ns: u64,
}

/// One coded sample. Video samples are length-prefixed (4-byte big-endian NAL sizes) for
/// H.264/H.265 and plain OBUs (no temporal delimiter) for AV1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub track: usize,
    /// CLOCK_MONOTONIC ns.
    pub pts_ns: u64,
    pub key: bool,
    pub data: Arc<[u8]>,
}
