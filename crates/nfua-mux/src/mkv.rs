//! Matroska for Direct Record, written cluster by cluster: every cluster is complete on disk
//! (known size) before the next starts, so a crash keeps everything up to the last cluster. To
//! survive a power loss as well, the caller syncs the file now and then through
//! [`MkvWriter::get_mut`]. The segment is written with an unknown size; `finish` patches size and
//! duration when the output is seekable.

use std::io::{self, Seek, SeekFrom, Write};

use crate::{Codec, Packet, TrackSpec};

const ID_EBML: u32 = 0x1A45_DFA3;
const ID_SEGMENT: u32 = 0x1853_8067;
const ID_INFO: u32 = 0x1549_A966;
const ID_TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const ID_MUXING_APP: u32 = 0x4D80;
const ID_WRITING_APP: u32 = 0x5741;
const ID_DURATION: u32 = 0x4489;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_UID: u32 = 0x73C5;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_FLAG_LACING: u32 = 0x9C;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_CODEC_DELAY: u32 = 0x56AA;
const ID_SEEK_PREROLL: u32 = 0x56BB;
const ID_NAME: u32 = 0x536E;
const ID_LANGUAGE: u32 = 0x22_B59C;
const ID_VIDEO: u32 = 0xE0;
const ID_PIXEL_W: u32 = 0xB0;
const ID_PIXEL_H: u32 = 0xBA;
const ID_COLOUR: u32 = 0x55B0;
const ID_MATRIX: u32 = 0x55B1;
const ID_RANGE: u32 = 0x55B9;
const ID_TRANSFER: u32 = 0x55BA;
const ID_PRIMARIES: u32 = 0x55BB;
const ID_AUDIO: u32 = 0xE1;
const ID_SAMPLING_FREQ: u32 = 0xB5;
const ID_CHANNELS: u32 = 0x9F;
const ID_BIT_DEPTH: u32 = 0x6264;
pub const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_CLUSTER_TS: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;

/// 1 ms timestamps (the Matroska default; ±0.5 ms on a 60 fps grid).
const TS_SCALE_NS: u64 = 1_000_000;
/// A cluster never spans more than this (block timestamps are i16 ms).
const MAX_CLUSTER_MS: u64 = 30_000;

fn id_bytes(id: u32) -> Vec<u8> {
    let b = id.to_be_bytes();
    let skip = b.iter().position(|&x| x != 0).unwrap_or(3);
    b[skip..].to_vec()
}

fn vint(n: u64) -> Vec<u8> {
    for len in 1..=8u32 {
        if n < (1u64 << (7 * len)) - 1 {
            let v = n | (1u64 << (7 * len));
            return v.to_be_bytes()[8 - len as usize..].to_vec();
        }
    }
    panic!("element too large");
}

pub fn el(id: u32, body: &[u8]) -> Vec<u8> {
    let mut v = id_bytes(id);
    v.extend(vint(body.len() as u64));
    v.extend_from_slice(body);
    v
}

fn uint(id: u32, x: u64) -> Vec<u8> {
    let b = x.to_be_bytes();
    let skip = b.iter().position(|&x| x != 0).unwrap_or(7);
    el(id, &b[skip..])
}

fn float(id: u32, x: f64) -> Vec<u8> {
    el(id, &x.to_be_bytes())
}

fn s(id: u32, x: &str) -> Vec<u8> {
    el(id, x.as_bytes())
}

fn codec_id(c: Codec) -> &'static str {
    match c {
        Codec::H264 => "V_MPEG4/ISO/AVC",
        Codec::Hevc => "V_MPEGH/ISO/HEVC",
        Codec::Av1 => "V_AV1",
        Codec::Opus => "A_OPUS",
        Codec::PcmS16 => "A_PCM/INT/LIT",
    }
}

fn track_entry(n: usize, t: &TrackSpec) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(uint(ID_TRACK_NUMBER, n as u64));
    b.extend(uint(ID_TRACK_UID, 0x4E46_0000 + n as u64));
    b.extend(uint(ID_TRACK_TYPE, if t.codec.is_video() { 1 } else { 2 }));
    b.extend(uint(ID_FLAG_LACING, 0));
    b.extend(s(ID_LANGUAGE, "und"));
    b.extend(s(ID_NAME, &t.name));
    b.extend(s(ID_CODEC_ID, codec_id(t.codec)));
    if !t.config.is_empty() {
        b.extend(el(ID_CODEC_PRIVATE, &t.config));
    }
    if t.codec == Codec::Opus {
        let pre_skip = crate::opus::parse_opus_head(&t.config).map(|(_, p, _)| p as u64).unwrap_or(0);
        b.extend(uint(ID_CODEC_DELAY, pre_skip * 1_000_000_000 / 48_000));
        b.extend(uint(ID_SEEK_PREROLL, 80_000_000));
    }
    if t.codec.is_video() {
        let colour = [uint(ID_MATRIX, 1), uint(ID_RANGE, 1), uint(ID_TRANSFER, 1), uint(ID_PRIMARIES, 1)].concat();
        let v = [uint(ID_PIXEL_W, t.width as u64), uint(ID_PIXEL_H, t.height as u64), el(ID_COLOUR, &colour)].concat();
        b.extend(el(ID_VIDEO, &v));
    } else {
        let mut a = [float(ID_SAMPLING_FREQ, t.sample_rate as f64), uint(ID_CHANNELS, t.channels as u64)].concat();
        if t.codec == Codec::PcmS16 {
            a.extend(uint(ID_BIT_DEPTH, 16));
        }
        b.extend(el(ID_AUDIO, &a));
    }
    el(ID_TRACK_ENTRY, &b)
}

/// Streaming Matroska writer.
pub struct MkvWriter<W: Write + Seek> {
    out: W,
    tracks: Vec<TrackSpec>,
    origin_ns: Option<u64>,
    segment_data_pos: u64,
    duration_pos: u64,
    cluster: Vec<u8>,
    cluster_ts: u64,
    has_video: bool,
    last_ms: u64,
    pub bytes: u64,
}

impl<W: Write + Seek> MkvWriter<W> {
    /// Write the headers. `origin_ns` = timestamp 0 (first packet when `None`).
    pub fn new(mut out: W, tracks: Vec<TrackSpec>, origin_ns: Option<u64>) -> io::Result<Self> {
        let hdr = [
            uint(0x4286, 1),
            uint(0x42F7, 1),
            uint(0x42F2, 4),
            uint(0x42F3, 8),
            s(0x4282, "matroska"),
            uint(0x4287, 4),
            uint(0x4285, 2),
        ]
        .concat();
        let start = out.stream_position()?;
        out.write_all(&el(ID_EBML, &hdr))?;
        out.write_all(&id_bytes(ID_SEGMENT))?;
        out.write_all(&[0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff])?; // unknown size
        let segment_data_pos = out.stream_position()?;
        let info_body_head = [uint(ID_TIMESTAMP_SCALE, TS_SCALE_NS), s(ID_MUXING_APP, "nfua-mux"), s(ID_WRITING_APP, "nfua-capture-d")].concat();
        let dur = float(ID_DURATION, 0.0);
        let info = el(ID_INFO, &[info_body_head.clone(), dur.clone()].concat());
        let info_hdr_len = info.len() - info_body_head.len() - dur.len();
        let duration_pos = segment_data_pos + (info_hdr_len + info_body_head.len() + dur.len() - 8) as u64;
        out.write_all(&info)?;
        let tr: Vec<u8> = tracks.iter().enumerate().flat_map(|(i, t)| track_entry(i + 1, t)).collect();
        out.write_all(&el(ID_TRACKS, &tr))?;
        let has_video = tracks.iter().any(|t| t.codec.is_video());
        let bytes = out.stream_position()? - start;
        Ok(Self {
            out,
            tracks,
            origin_ns,
            segment_data_pos,
            duration_pos,
            cluster: Vec::new(),
            cluster_ts: 0,
            has_video,
            last_ms: 0,
            bytes,
        })
    }

    /// The underlying output, e.g. to `sync_data()` the file now and then: every cluster written
    /// so far survives a power loss then, not only a crash.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.out
    }

    /// Number of tracks in the header; `push` refuses any other track index.
    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    fn flush_cluster(&mut self) -> io::Result<()> {
        if self.cluster.is_empty() {
            return Ok(());
        }
        let body = [uint(ID_CLUSTER_TS, self.cluster_ts), std::mem::take(&mut self.cluster)].concat();
        let c = el(ID_CLUSTER, &body);
        self.out.write_all(&c)?;
        self.out.flush()?;
        self.bytes += c.len() as u64;
        Ok(())
    }

    /// Append one packet (in presentation order across tracks, see [`crate::interleave`]). A
    /// packet older than the current cluster is stamped with the cluster's timestamp. A track
    /// index outside the header's tracks is refused with `InvalidInput`.
    pub fn push(&mut self, p: &Packet) -> io::Result<()> {
        if p.track >= self.tracks.len() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let origin = *self.origin_ns.get_or_insert(p.pts_ns);
        // `cluster_ts` is the open cluster's timestamp, or the last written one's: a late block
        // is clamped to it, so cluster timestamps never go backwards and the relative block
        // timestamp is never negative.
        let ms = (p.pts_ns.saturating_sub(origin) / TS_SCALE_NS).max(self.cluster_ts);
        let video = self.tracks[p.track].codec.is_video();
        let new_gop = video && p.key;
        let fresh = self.cluster.is_empty();
        if !fresh && ((new_gop && self.has_video) || ms - self.cluster_ts > MAX_CLUSTER_MS || (!self.has_video && ms - self.cluster_ts >= 1000)) {
            self.flush_cluster()?;
        }
        if self.cluster.is_empty() {
            self.cluster_ts = ms;
        }
        let rel = (ms - self.cluster_ts) as i16;
        let mut blk = vint(p.track as u64 + 1);
        blk.extend_from_slice(&rel.to_be_bytes());
        blk.push(if p.key { 0x80 } else { 0 });
        blk.extend_from_slice(&p.data);
        self.cluster.extend(el(ID_SIMPLE_BLOCK, &blk));
        self.last_ms = self.last_ms.max(ms);
        Ok(())
    }

    /// Flush the last cluster and patch the segment size and duration (when seekable).
    pub fn finish(mut self) -> io::Result<W> {
        self.flush_cluster()?;
        let end = self.out.stream_position()?;
        let last_dur = self.tracks.iter().map(|t| t.default_dur_ns).max().unwrap_or(0) / TS_SCALE_NS;
        if self.out.seek(SeekFrom::Start(self.segment_data_pos - 8)).is_ok() {
            let size = end - self.segment_data_pos;
            self.out.write_all(&(size | (1u64 << 56)).to_be_bytes())?;
            self.out.seek(SeekFrom::Start(self.duration_pos))?;
            self.out.write_all(&((self.last_ms + last_dur) as f64).to_be_bytes())?;
            self.out.seek(SeekFrom::Start(end))?;
        }
        self.out.flush()?;
        Ok(self.out)
    }
}

/// Walk EBML elements: `(id, header_len, body_len)` at the top level of `data`.
pub fn walk(data: &[u8]) -> Vec<(u32, usize, usize, usize)> {
    let mut out = Vec::new();
    let mut p = 0;
    while p < data.len() {
        let first = data[p];
        let id_len = first.leading_zeros() as usize + 1;
        if id_len > 4 || p + id_len > data.len() {
            break;
        }
        let id = data[p..p + id_len].iter().fold(0u32, |a, &b| (a << 8) | b as u32);
        let q = p + id_len;
        let Some(&s0) = data.get(q) else { break };
        let sl = s0.leading_zeros() as usize + 1;
        if sl > 8 || q + sl > data.len() {
            break;
        }
        let mut size = (s0 as u64) & ((1u64 << (8 - sl)) - 1);
        for &b in &data[q + 1..q + sl] {
            size = (size << 8) | b as u64;
        }
        let unknown = size == (1u64 << (7 * sl)) - 1;
        let body = if unknown { data.len() - (q + sl) } else { size as usize };
        if q + sl + body > data.len() {
            break;
        }
        out.push((id, p, id_len + sl, body));
        p = q + sl + body;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::SynthH264;
    use std::io::Cursor;
    use std::sync::Arc;

    fn record(frames: usize, cut: Option<usize>) -> Vec<u8> {
        let mut s = SynthH264::new(48, 32);
        let tracks = vec![
            TrackSpec { codec: Codec::H264, config: s.avcc(), width: 48, height: 32, sample_rate: 0, channels: 0, name: "Video".into(), default_dur_ns: 16_666_667 },
            TrackSpec { codec: Codec::PcmS16, config: vec![], width: 0, height: 0, sample_rate: 48_000, channels: 2, name: "Mic".into(), default_dur_ns: 10_000_000 },
        ];
        let mut w = MkvWriter::new(Cursor::new(Vec::new()), tracks, None).unwrap();
        for i in 0..frames {
            let t = 1_000_000_000 + i as u64 * 16_666_667;
            w.push(&Packet { track: 0, pts_ns: t, key: i % 60 == 0, data: Arc::from(s.frame(i % 60 == 0)) }).unwrap();
            w.push(&Packet { track: 1, pts_ns: t, key: true, data: Arc::from(vec![0u8; 3200]) }).unwrap();
            if cut == Some(i) {
                // Simulated crash: whatever reached the file so far.
                return w.out.get_ref().clone();
            }
        }
        w.finish().unwrap().into_inner()
    }

    #[test]
    fn structure_and_clusters_per_gop() {
        let f = record(180, None);
        let top = walk(&f);
        assert_eq!(top[0].0, ID_EBML);
        assert_eq!(top[1].0, ID_SEGMENT);
        let (_, off, hl, len) = top[1];
        assert_eq!(off + hl + len, f.len(), "segment size patched");
        let seg = walk(&f[off + hl..]);
        let ids: Vec<u32> = seg.iter().map(|e| e.0).collect();
        assert_eq!(ids[0], ID_INFO);
        assert_eq!(ids[1], ID_TRACKS);
        assert_eq!(ids.iter().filter(|&&i| i == ID_CLUSTER).count(), 3, "one cluster per 1 s GOP");
    }

    #[test]
    fn a_crash_keeps_every_finished_cluster() {
        let f = record(180, Some(130));
        let top = walk(&f);
        let (_, off, hl, _) = top[1];
        let seg = walk(&f[off + hl..]);
        assert_eq!(seg.iter().filter(|e| e.0 == ID_CLUSTER).count(), 2, "two complete GOPs on disk");
    }

    /// `(cluster timestamp, [(track number, relative block timestamp)])` of every cluster.
    fn clusters(f: &[u8]) -> Vec<(u64, Vec<(u8, i16)>)> {
        let top = walk(f);
        let (_, off, hl, _) = top[1];
        let seg = &f[off + hl..];
        walk(seg)
            .into_iter()
            .filter(|e| e.0 == ID_CLUSTER)
            .map(|(_, o, h, l)| {
                let body = &seg[o + h..o + h + l];
                let mut ts = 0;
                let mut blocks = Vec::new();
                for (id, eo, eh, el) in walk(body) {
                    let b = &body[eo + eh..eo + eh + el];
                    if id == ID_CLUSTER_TS {
                        ts = b.iter().fold(0u64, |a, &x| (a << 8) | x as u64);
                    } else if id == ID_SIMPLE_BLOCK {
                        blocks.push((b[0] & 0x7f, i16::from_be_bytes([b[1], b[2]])));
                    }
                }
                (ts, blocks)
            })
            .collect()
    }

    #[test]
    fn late_packets_never_move_cluster_timestamps_backwards() {
        let mut s = SynthH264::new(48, 32);
        let tracks = vec![
            TrackSpec { codec: Codec::H264, config: s.avcc(), width: 48, height: 32, sample_rate: 0, channels: 0, name: "Video".into(), default_dur_ns: 16_666_667 },
            TrackSpec { codec: Codec::Opus, config: crate::opus::opus_head(2, 312, 48_000), width: 0, height: 0, sample_rate: 48_000, channels: 2, name: "Mix".into(), default_dur_ns: 20_000_000 },
        ];
        let mut w = MkvWriter::new(Cursor::new(Vec::new()), tracks, Some(0)).unwrap();
        assert_eq!(w.track_count(), 2);
        let ms = 1_000_000u64;
        let vid = |s: &mut SynthH264, t: u64, key: bool| Packet { track: 0, pts_ns: t * ms, key, data: Arc::from(s.frame(key)) };
        let aud = |t: u64| Packet { track: 1, pts_ns: t * ms, key: true, data: Arc::from(&[0xfcu8, 0xff, 0xfe][..]) };
        w.push(&vid(&mut s, 0, true)).unwrap();
        w.push(&aud(10)).unwrap();
        w.push(&vid(&mut s, 1000, true)).unwrap(); // new cluster at 1000
        w.push(&aud(990)).unwrap(); // late: used to open a cluster at 990
        w.push(&vid(&mut s, 1016, false)).unwrap();
        w.push(&vid(&mut s, 2000, true)).unwrap(); // new cluster at 2000
        w.push(&aud(500)).unwrap(); // very late
        w.push(&aud(2010)).unwrap();
        // Unknown track: refused, nothing written for it.
        let e = w.push(&Packet { track: 2, pts_ns: 2020 * ms, key: true, data: Arc::from(&[0u8][..]) }).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        w.get_mut().flush().unwrap();
        let f = w.finish().unwrap().into_inner();
        let c = clusters(&f);
        let ts: Vec<u64> = c.iter().map(|c| c.0).collect();
        assert_eq!(ts, vec![0, 1000, 2000], "one cluster per GOP, never backwards");
        assert_eq!(c[1].1, vec![(1, 0), (2, 0), (1, 16)], "the late block is stamped with its cluster's time");
        assert_eq!(c[2].1, vec![(1, 0), (2, 0), (2, 10)]);
        assert!(c.iter().all(|c| c.1.iter().all(|b| b.1 >= 0 && b.0 <= 2)));
    }

    #[test]
    fn audio_only_late_packets_stay_in_the_open_cluster() {
        let tracks = vec![TrackSpec { codec: Codec::PcmS16, config: vec![], width: 0, height: 0, sample_rate: 48_000, channels: 2, name: "Mic".into(), default_dur_ns: 10_000_000 }];
        let mut w = MkvWriter::new(Cursor::new(Vec::new()), tracks, Some(0)).unwrap();
        let pcm = |t: u64| Packet { track: 0, pts_ns: t * 1_000_000, key: true, data: Arc::from(vec![0u8; 16]) };
        for t in [0, 500, 1200, 1100, 1300, 2500, 100] {
            w.push(&pcm(t)).unwrap();
        }
        let f = w.finish().unwrap().into_inner();
        let c = clusters(&f);
        let ts: Vec<u64> = c.iter().map(|c| c.0).collect();
        assert_eq!(ts, vec![0, 1200, 2500]);
        assert_eq!(c[1].1, vec![(1, 0), (1, 0), (1, 100)]);
        assert_eq!(c[2].1, vec![(1, 0), (1, 0)]);
    }

    #[test]
    fn element_encoding() {
        assert_eq!(vint(0), vec![0x80]);
        assert_eq!(vint(126), vec![0xfe]);
        assert_eq!(vint(127), vec![0x40, 0x7f], "all-ones is reserved for unknown size");
        assert_eq!(id_bytes(ID_CLUSTER), vec![0x1f, 0x43, 0xb6, 0x75]);
        assert_eq!(uint(ID_TRACK_NUMBER, 1), vec![0xd7, 0x81, 0x01]);
    }

    #[test]
    fn independent_decoder_accepts_the_file() {
        let Some(probe) = crate::synth::tests_support::ffprobe() else {
            eprintln!("ffprobe not installed: independent check skipped");
            return;
        };
        let f = record(120, None);
        let path = std::env::temp_dir().join(format!("nfua-mux-mkv-{}.mkv", std::process::id()));
        std::fs::write(&path, &f).unwrap();
        let r = crate::synth::tests_support::probe_frames(&probe, &path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(r, Some(("h264".into(), 48, 32, 120)));
    }
}
