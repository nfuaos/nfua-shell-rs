//! Faststart MP4 (ISO BMFF): `ftyp`, `moov` first, then `mdat`, so a clip plays at once in
//! browsers and chat apps. Every sample is its own chunk and samples are interleaved by time.
//!
//! An edit list trims the pre-roll: a replay clip has to start decoding at the previous IDR, but
//! it is presented from exactly `start_ns` on.
//!
//! All times are 64-bit (`mvhd`, `tkhd`, `mdhd` and `elst` version 1), so long sessions never
//! wrap; every value that has to fit a narrower field is saturated or refused, never truncated.

use std::io::{self, Write};

use crate::{Codec, Packet, TrackSpec};

const MOVIE_TS: u64 = 1000;
const VIDEO_TS: u64 = 90_000;

fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 16);
    match u32::try_from(body.len() + 8) {
        Ok(size) => v.extend_from_slice(&size.to_be_bytes()),
        Err(_) => {
            // Too big for a 32-bit size: `size = 1` and a 64-bit `largesize` after the type.
            v.extend_from_slice(&1u32.to_be_bytes());
            v.extend_from_slice(kind);
            v.extend_from_slice(&(body.len() as u64 + 16).to_be_bytes());
            v.extend_from_slice(body);
            return v;
        }
    }
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

/// A count or size for a 32-bit field: refuse rather than write a wrong table.
fn u32_of(n: usize) -> io::Result<u32> {
    u32::try_from(n).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "MP4 table value does not fit 32 bits"))
}

fn sat_u32(n: u64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn sat_u16(n: u32) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(body.len() + 4);
    b.push(version);
    b.extend_from_slice(&flags.to_be_bytes()[1..]);
    b.extend_from_slice(body);
    bx(kind, &b)
}

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn matrix() -> Vec<u8> {
    MATRIX.iter().flat_map(|m| m.to_be_bytes()).collect()
}

/// `v` from timescale `from` to timescale `to`, rounded, saturating at `u64::MAX`.
fn rescale(v: u64, from: u64, to: u64) -> u64 {
    let r = (v as u128 * to as u128 + from as u128 / 2) / from.max(1) as u128;
    u64::try_from(r).unwrap_or(u64::MAX)
}

fn ns_to(ts: u64, ns: u64) -> u64 {
    rescale(ns, 1_000_000_000, ts)
}

/// One track's sample table, in its own timescale.
struct Table {
    ts: u64,
    /// Indices into the clip's packet slice, in decode order.
    samples: Vec<usize>,
    durs: Vec<u32>,
    first_pts: u64,
    media_dur: u64,
    /// Media time the presentation starts at: the pre-roll before the cut, plus the Opus
    /// pre-skip.
    trim: u64,
}

fn build_table(spec: &TrackSpec, pk: &[Packet], track: usize, start_ns: u64) -> Option<Table> {
    let video = spec.codec.is_video();
    let ts = if video { VIDEO_TS } else { spec.sample_rate.max(1) as u64 };
    let mut samples: Vec<usize> = (0..pk.len()).filter(|&i| pk[i].track == track).collect();
    if video {
        // Packets of one track arrive in decode order, and that order is the reference chain:
        // never reorder it, even if timestamps go backwards (DTS is fixed up below instead).
        let k = samples.iter().position(|&i| pk[i].key)?;
        // Decoding must start on a keyframe.
        samples.drain(..k);
    } else {
        // Every audio packet stands alone: time order is safe.
        samples.sort_by_key(|&i| pk[i].pts_ns);
    }
    let first_pts = pk[*samples.first()?].pts_ns;
    let mut dts: Vec<u64> = samples.iter().map(|&i| ns_to(ts, pk[i].pts_ns.saturating_sub(first_pts))).collect();
    for k in 1..dts.len() {
        if dts[k] <= dts[k - 1] {
            dts[k] = dts[k - 1].saturating_add(1);
        }
    }
    let last = ns_to(ts, spec.default_dur_ns).max(1);
    let durs: Vec<u32> = (0..dts.len()).map(|k| sat_u32(dts.get(k + 1).map(|n| n - dts[k]).unwrap_or(last))).collect();
    let media_dur = durs.iter().fold(0u64, |a, &d| a.saturating_add(d as u64));
    let mut trim = if start_ns > first_pts { ns_to(ts, start_ns - first_pts) } else { 0 };
    if spec.codec == Codec::Opus {
        trim = trim.saturating_add(opus_pre_skip(spec));
    }
    Some(Table { ts, samples, durs, first_pts, media_dur, trim })
}

fn sample_entry(spec: &TrackSpec) -> io::Result<Vec<u8>> {
    match spec.codec {
        Codec::H264 | Codec::Hevc | Codec::Av1 => {
            let (kind, cfg_kind): (&[u8; 4], &[u8; 4]) = match spec.codec {
                Codec::H264 => (b"avc1", b"avcC"),
                Codec::Hevc => (b"hvc1", b"hvcC"),
                _ => (b"av01", b"av1C"),
            };
            let mut b = vec![0u8; 6];
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&[0u8; 16]);
            b.extend_from_slice(&sat_u16(spec.width).to_be_bytes());
            b.extend_from_slice(&sat_u16(spec.height).to_be_bytes());
            b.extend_from_slice(&0x0048_0000u32.to_be_bytes());
            b.extend_from_slice(&0x0048_0000u32.to_be_bytes());
            b.extend_from_slice(&0u32.to_be_bytes());
            b.extend_from_slice(&1u16.to_be_bytes());
            let mut name = [0u8; 32];
            let n = b"NFUA";
            name[0] = n.len() as u8;
            name[1..1 + n.len()].copy_from_slice(n);
            b.extend_from_slice(&name);
            b.extend_from_slice(&0x0018u16.to_be_bytes());
            b.extend_from_slice(&0xffffu16.to_be_bytes());
            b.extend_from_slice(&bx(cfg_kind, &spec.config));
            // BT.709 limited range.
            b.extend_from_slice(&bx(b"colr", &cat(&[b"nclx", &1u16.to_be_bytes(), &1u16.to_be_bytes(), &1u16.to_be_bytes(), &[0]])));
            Ok(bx(kind, &b))
        }
        Codec::Opus => {
            let (ch, pre_skip, rate) = crate::opus::parse_opus_head(&spec.config)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Opus track without OpusHead"))?;
            let mut b = vec![0u8; 6];
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&[0u8; 8]);
            b.extend_from_slice(&(ch as u16).to_be_bytes());
            b.extend_from_slice(&16u16.to_be_bytes());
            b.extend_from_slice(&[0u8; 4]);
            b.extend_from_slice(&(48_000u32 << 16).to_be_bytes());
            b.extend_from_slice(&bx(b"dOps", &crate::opus::dops_body(ch, pre_skip, rate)));
            Ok(bx(b"Opus", &b))
        }
        Codec::PcmS16 => Err(io::Error::new(io::ErrorKind::Unsupported, "PCM is written to MKV only")),
    }
}

fn opus_pre_skip(spec: &TrackSpec) -> u64 {
    crate::opus::parse_opus_head(&spec.config).map(|(_, p, _)| p as u64).unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
fn trak(id: u32, spec: &TrackSpec, t: &Table, pk: &[Packet], offsets: &[u64], start_ns: u64, movie_dur: &mut u64) -> io::Result<Vec<u8>> {
    let video = spec.codec.is_video();
    // Edit list: optional empty edit (track starts after the clip), then the media from the
    // trim point (pre-roll, plus the Opus pre-skip) to the end. Tracks with nothing left after
    // the trim never get here.
    let trim = t.trim.min(t.media_dur.saturating_sub(1));
    let shown = t.media_dur - trim;
    let shown_movie = rescale(shown, t.ts, MOVIE_TS).max(1);
    let mut entries: Vec<(u64, i64)> = Vec::new();
    if t.first_pts > start_ns {
        let empty = ns_to(MOVIE_TS, t.first_pts - start_ns);
        if empty > 0 {
            entries.push((empty, -1));
        }
    }
    entries.push((shown_movie, i64::try_from(trim).unwrap_or(i64::MAX)));
    let track_movie_dur = entries.iter().fold(0u64, |a, e| a.saturating_add(e.0));
    *movie_dur = (*movie_dur).max(track_movie_dur);
    let mut elst = u32_of(entries.len())?.to_be_bytes().to_vec();
    for (d, m) in &entries {
        elst.extend_from_slice(&d.to_be_bytes());
        elst.extend_from_slice(&m.to_be_bytes());
        elst.extend_from_slice(&1u16.to_be_bytes());
        elst.extend_from_slice(&0u16.to_be_bytes());
    }
    let edts = bx(b"edts", &full(b"elst", 1, 0, &elst));

    let mut tkhd = Vec::new();
    tkhd.extend_from_slice(&[0u8; 16]); // creation and modification time
    tkhd.extend_from_slice(&id.to_be_bytes());
    tkhd.extend_from_slice(&[0u8; 4]);
    tkhd.extend_from_slice(&track_movie_dur.to_be_bytes());
    tkhd.extend_from_slice(&[0u8; 8]);
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    tkhd.extend_from_slice(&(if video { 0u16 } else { 0x0100 }).to_be_bytes());
    tkhd.extend_from_slice(&[0u8; 2]);
    tkhd.extend_from_slice(&matrix());
    // 16.16 fixed point.
    tkhd.extend_from_slice(&(if video { (sat_u16(spec.width) as u32) << 16 } else { 0 }).to_be_bytes());
    tkhd.extend_from_slice(&(if video { (sat_u16(spec.height) as u32) << 16 } else { 0 }).to_be_bytes());
    let tkhd = full(b"tkhd", 1, 3, &tkhd);

    let mut mdhd = Vec::new();
    mdhd.extend_from_slice(&[0u8; 16]);
    mdhd.extend_from_slice(&sat_u32(t.ts).to_be_bytes());
    mdhd.extend_from_slice(&t.media_dur.to_be_bytes());
    mdhd.extend_from_slice(&0x55c4u16.to_be_bytes()); // "und"
    mdhd.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = full(b"mdhd", 1, 0, &mdhd);

    let mut hdlr = vec![0u8; 4];
    hdlr.extend_from_slice(if video { b"vide" } else { b"soun" });
    hdlr.extend_from_slice(&[0u8; 12]);
    hdlr.extend_from_slice(spec.name.as_bytes());
    hdlr.push(0);
    let hdlr = full(b"hdlr", 0, 0, &hdlr);

    let xmhd = if video { full(b"vmhd", 0, 1, &[0u8; 8]) } else { full(b"smhd", 0, 0, &[0u8; 4]) };
    let dinf = bx(b"dinf", &full(b"dref", 0, 0, &cat(&[&1u32.to_be_bytes(), &full(b"url ", 0, 1, &[])])));

    // Checked first: every per-sample count and index below is then within 32 bits.
    let count = u32_of(t.samples.len())?;
    let stsd = full(b"stsd", 0, 0, &cat(&[&1u32.to_be_bytes(), &sample_entry(spec)?]));
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in &t.durs {
        match runs.last_mut() {
            Some((c, v)) if *v == d => *c += 1,
            _ => runs.push((1, d)),
        }
    }
    let mut stts = u32_of(runs.len())?.to_be_bytes().to_vec();
    for (c, v) in runs {
        stts.extend_from_slice(&c.to_be_bytes());
        stts.extend_from_slice(&v.to_be_bytes());
    }
    let stts = full(b"stts", 0, 0, &stts);
    let stss = if video {
        // Sample numbers are 1-based; `count` fits, so every number below it does too.
        let keys: Vec<u32> = t.samples.iter().enumerate().filter(|(_, &i)| pk[i].key).map(|(n, _)| n as u32 + 1).collect();
        let mut b = u32_of(keys.len())?.to_be_bytes().to_vec();
        for k in keys {
            b.extend_from_slice(&k.to_be_bytes());
        }
        full(b"stss", 0, 0, &b)
    } else {
        Vec::new()
    };
    let stsc = full(b"stsc", 0, 0, &cat(&[&1u32.to_be_bytes(), &1u32.to_be_bytes(), &1u32.to_be_bytes(), &1u32.to_be_bytes()]));
    let mut stsz = 0u32.to_be_bytes().to_vec();
    stsz.extend_from_slice(&count.to_be_bytes());
    for &i in &t.samples {
        stsz.extend_from_slice(&u32_of(pk[i].data.len())?.to_be_bytes());
    }
    let stsz = full(b"stsz", 0, 0, &stsz);
    let mut co64 = count.to_be_bytes().to_vec();
    for &i in &t.samples {
        co64.extend_from_slice(&offsets[i].to_be_bytes());
    }
    let co64 = full(b"co64", 0, 0, &co64);
    let stbl = bx(b"stbl", &cat(&[&stsd, &stts, &stss, &stsc, &stsz, &co64]));
    let minf = bx(b"minf", &cat(&[&xmhd, &dinf, &stbl]));
    let mdia = bx(b"mdia", &cat(&[&mdhd, &hdlr, &minf]));
    Ok(bx(b"trak", &cat(&[&tkhd, &edts, &mdia])))
}

fn ftyp(tracks: &[TrackSpec]) -> Vec<u8> {
    let mut b = b"isom".to_vec();
    b.extend_from_slice(&0x200u32.to_be_bytes());
    b.extend_from_slice(b"isomiso2mp41");
    for t in tracks {
        match t.codec {
            Codec::H264 => b.extend_from_slice(b"avc1"),
            Codec::Av1 => b.extend_from_slice(b"av01"),
            Codec::Opus => b.extend_from_slice(b"Opus"),
            _ => {}
        }
    }
    bx(b"ftyp", &b)
}

fn moov(tracks: &[TrackSpec], tables: &[Option<Table>], pk: &[Packet], offsets: &[u64], start_ns: u64) -> io::Result<Vec<u8>> {
    let mut traks = Vec::new();
    let mut movie_dur = 0u64;
    let mut id = 0u32;
    // Omitted tracks get no `trak` and no ID: IDs stay contiguous.
    for (spec, t) in tracks.iter().zip(tables) {
        if let Some(t) = t {
            id += 1;
            traks.extend(trak(id, spec, t, pk, offsets, start_ns, &mut movie_dur)?);
        }
    }
    let mut mvhd = Vec::new();
    mvhd.extend_from_slice(&[0u8; 16]); // creation and modification time
    mvhd.extend_from_slice(&(MOVIE_TS as u32).to_be_bytes());
    mvhd.extend_from_slice(&movie_dur.to_be_bytes());
    mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes());
    mvhd.extend_from_slice(&[0u8; 10]);
    mvhd.extend_from_slice(&matrix());
    mvhd.extend_from_slice(&[0u8; 24]);
    mvhd.extend_from_slice(&(id + 1).to_be_bytes());
    Ok(bx(b"moov", &cat(&[&full(b"mvhd", 1, 0, &mvhd), &traks])))
}

/// Write `packets` as a faststart MP4 presented from `start_ns`. Returns the number of bytes
/// written.
///
/// Packets of different tracks may come in any order, but each video track's packets must be in
/// decode order (that order is kept as is). Video tracks start at their first keyframe. A track
/// with nothing left to show from `start_ns` on is left out of the file.
///
/// Only the header is built in memory: the payload is streamed to `out` packet by packet, so for
/// a file pass a `BufWriter<File>` (many small writes otherwise).
pub fn write_mp4<W: Write>(out: &mut W, tracks: &[TrackSpec], packets: &[Packet], start_ns: u64) -> io::Result<u64> {
    let tables: Vec<Option<Table>> = tracks
        .iter()
        .enumerate()
        .map(|(i, s)| build_table(s, packets, i, start_ns).filter(|t| t.trim < t.media_dur))
        .collect();
    if tables.iter().all(|t| t.is_none()) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no samples"));
    }
    // mdat order: every kept sample, interleaved by time. The key is the running maximum of the
    // PTS in table order, so each track's samples also lie on disk in their table order.
    let mut keyed: Vec<(u64, usize, usize)> = Vec::new();
    for t in tables.iter().flatten() {
        let mut key = 0u64;
        for (n, &i) in t.samples.iter().enumerate() {
            key = key.max(packets[i].pts_ns);
            keyed.push((key, packets[i].track, n));
        }
    }
    keyed.sort_unstable();
    let order: Vec<usize> = keyed.iter().filter_map(|&(_, track, n)| tables[track].as_ref().map(|t| t.samples[n])).collect();
    let payload = order.iter().fold(0u64, |a, &i| a.saturating_add(packets[i].data.len() as u64));
    let large = payload + 8 > u32::MAX as u64;
    let mdat_hdr = if large { 16 } else { 8 };
    let kept: Vec<TrackSpec> = tracks.iter().zip(&tables).filter(|(_, t)| t.is_some()).map(|(s, _)| s.clone()).collect();
    let ft = ftyp(&kept);
    // Two passes: the moov size does not depend on the offsets (co64 is fixed width).
    let mut offsets = vec![0u64; packets.len()];
    let probe = moov(tracks, &tables, packets, &offsets, start_ns)?;
    let mut pos = (ft.len() + probe.len() + mdat_hdr) as u64;
    for &i in &order {
        offsets[i] = pos;
        pos += packets[i].data.len() as u64;
    }
    let mv = moov(tracks, &tables, packets, &offsets, start_ns)?;
    debug_assert_eq!(mv.len(), probe.len());
    out.write_all(&ft)?;
    out.write_all(&mv)?;
    if large {
        out.write_all(&1u32.to_be_bytes())?;
        out.write_all(b"mdat")?;
        out.write_all(&(payload + 16).to_be_bytes())?;
    } else {
        out.write_all(&((payload + 8) as u32).to_be_bytes())?;
        out.write_all(b"mdat")?;
    }
    for &i in &order {
        out.write_all(&packets[i].data)?;
    }
    Ok(pos)
}

/// Minimal box walker (tests and self-checks): `(kind, offset, size)` of the boxes in `data`.
pub fn walk(data: &[u8]) -> Vec<([u8; 4], usize, usize)> {
    let mut out = Vec::new();
    let mut p = 0;
    while p + 8 <= data.len() {
        let mut size = u32::from_be_bytes(data[p..p + 4].try_into().unwrap()) as usize;
        let kind: [u8; 4] = data[p + 4..p + 8].try_into().unwrap();
        if size == 1 && p + 16 <= data.len() {
            size = u64::from_be_bytes(data[p + 8..p + 16].try_into().unwrap()) as usize;
        }
        if size < 8 || p + size > data.len() {
            break;
        }
        out.push((kind, p, size));
        p += size;
    }
    out
}

/// Find a box by path (e.g. `["moov", "trak", "mdia"]`), first match at each level.
pub fn find<'a>(data: &'a [u8], path: &[&str]) -> Option<&'a [u8]> {
    let (head, rest) = path.split_first()?;
    let (_, off, size) = walk(data).into_iter().find(|(k, _, _)| k == head.as_bytes())?;
    let body = &data[off + 8..off + size];
    if rest.is_empty() {
        Some(body)
    } else {
        // Container boxes with a header of their own before the children.
        let skip = match *head {
            "stsd" => 8,
            "dref" => 8,
            _ => 0,
        };
        find(&body[skip..], rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::SynthH264;
    use std::sync::Arc;

    fn clip(frames: usize, gop: usize) -> (Vec<TrackSpec>, Vec<Packet>) {
        let mut s = SynthH264::new(64, 48);
        let mut pk = Vec::new();
        for i in 0..frames {
            let key = i % gop == 0;
            pk.push(Packet { track: 0, pts_ns: 5_000_000_000 + i as u64 * 33_333_333, key, data: Arc::from(s.frame(key)) });
        }
        let opus_frame = |i: u64| Packet { track: 1, pts_ns: 5_000_000_000 + i * 20_000_000, key: true, data: Arc::from(&[0xfcu8, 0xff, 0xfe][..]) };
        for i in 0..(frames as u64 * 33 / 20) {
            pk.push(opus_frame(i));
        }
        let tracks = vec![
            TrackSpec { codec: Codec::H264, config: s.avcc(), width: 64, height: 48, sample_rate: 0, channels: 0, name: "Video".into(), default_dur_ns: 33_333_333 },
            TrackSpec { codec: Codec::Opus, config: crate::opus::opus_head(2, 312, 48_000), width: 0, height: 0, sample_rate: 48_000, channels: 2, name: "Mix".into(), default_dur_ns: 20_000_000 },
        ];
        (tracks, pk)
    }

    #[test]
    fn faststart_layout_offsets_and_tables() {
        let (tracks, pk) = clip(90, 30);
        let mut out = Vec::new();
        let n = write_mp4(&mut out, &tracks, &pk, 5_000_000_000).unwrap();
        assert_eq!(n as usize, out.len());
        let top: Vec<[u8; 4]> = walk(&out).iter().map(|b| b.0).collect();
        assert_eq!(top, vec![*b"ftyp", *b"moov", *b"mdat"], "moov before mdat");
        let stss = find(&out, &["moov", "trak", "mdia", "minf", "stbl", "stss"]).unwrap();
        assert_eq!(u32::from_be_bytes(stss[4..8].try_into().unwrap()), 3, "3 keyframes");
        // Every co64 offset points at that sample's bytes.
        let co64 = find(&out, &["moov", "trak", "mdia", "minf", "stbl", "co64"]).unwrap();
        let count = u32::from_be_bytes(co64[4..8].try_into().unwrap()) as usize;
        assert_eq!(count, 90);
        let video: Vec<&Packet> = pk.iter().filter(|p| p.track == 0).collect();
        for (k, p) in video.iter().enumerate() {
            let off = u64::from_be_bytes(co64[8 + k * 8..16 + k * 8].try_into().unwrap()) as usize;
            assert_eq!(&out[off..off + p.data.len()], &p.data[..]);
        }
    }

    #[test]
    fn preroll_is_trimmed_by_the_edit_list() {
        let (tracks, pk) = clip(90, 30);
        // Clip asked to start 0.5 s in: decoding starts at the IDR at 0 s.
        let start = 5_000_000_000 + 500_000_000;
        let mut out = Vec::new();
        write_mp4(&mut out, &tracks, &pk, start).unwrap();
        let elst = find(&out, &["moov", "trak", "edts", "elst"]).unwrap();
        assert_eq!(elst[0], 1, "elst version 1");
        let entries = elst_entries(elst);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1, 45_000, "0.5 s at 90 kHz");
        assert_eq!(entries[0].0, 2500, "3 s of media minus the 0.5 s pre-roll, in ms");
    }

    /// `(segment_duration, media_time, rate)` of a version 1 `elst` body.
    fn elst_entries(elst: &[u8]) -> Vec<(u64, i64, u16)> {
        assert_eq!(elst[0], 1);
        let n = u32::from_be_bytes(elst[4..8].try_into().unwrap()) as usize;
        (0..n)
            .map(|k| {
                let e = &elst[8 + k * 20..8 + (k + 1) * 20];
                (
                    u64::from_be_bytes(e[0..8].try_into().unwrap()),
                    i64::from_be_bytes(e[8..16].try_into().unwrap()),
                    u16::from_be_bytes(e[16..18].try_into().unwrap()),
                )
            })
            .collect()
    }

    /// Every `trak` box in the `moov`.
    fn traks(out: &[u8]) -> Vec<&[u8]> {
        let moov = find(out, &["moov"]).unwrap();
        walk(moov).into_iter().filter(|b| &b.0 == b"trak").map(|(_, off, size)| &moov[off + 8..off + size]).collect()
    }

    #[test]
    fn video_keeps_decode_order_when_timestamps_go_backwards() {
        let (tracks, mut pk) = clip(30, 30);
        // Frame 5 arrives with a timestamp before frame 4 (a clock step): it still decodes
        // after frame 4, it references it.
        pk[5].pts_ns = pk[3].pts_ns + 1_000_000;
        let mut out = Vec::new();
        write_mp4(&mut out, &tracks[..1], &pk, 5_000_000_000).unwrap();
        let co64 = find(&out, &["moov", "trak", "mdia", "minf", "stbl", "co64"]).unwrap();
        let video: Vec<&Packet> = pk.iter().filter(|p| p.track == 0).collect();
        let mut last_off = 0;
        for (k, p) in video.iter().enumerate() {
            let off = u64::from_be_bytes(co64[8 + k * 8..16 + k * 8].try_into().unwrap()) as usize;
            assert_eq!(&out[off..off + p.data.len()], &p.data[..], "sample {k} is input packet {k}");
            assert!(off > last_off, "on disk in decode order too");
            last_off = off;
        }
        // Decode times still strictly increase: no zero durations.
        let stts = find(&out, &["moov", "trak", "mdia", "minf", "stbl", "stts"]).unwrap();
        let runs = u32::from_be_bytes(stts[4..8].try_into().unwrap()) as usize;
        for r in 0..runs {
            let d = u32::from_be_bytes(stts[12 + r * 8..16 + r * 8].try_into().unwrap());
            assert!(d > 0, "run {r} has duration 0");
        }
    }

    #[test]
    fn a_track_that_ends_before_the_cut_is_left_out() {
        let (tracks, mut pk) = clip(90, 30);
        // Audio only covers the first 0.5 s, the clip starts 2 s in.
        pk.retain(|p| p.track == 0 || p.pts_ns < 5_500_000_000);
        let video_bytes: u64 = pk.iter().filter(|p| p.track == 0).map(|p| p.data.len() as u64).sum();
        let mut out = Vec::new();
        write_mp4(&mut out, &tracks, &pk, 7_000_000_000).unwrap();
        let t = traks(&out);
        assert_eq!(t.len(), 1, "no trak for the audio track");
        let tkhd = find(t[0], &["tkhd"]).unwrap();
        assert_eq!(u32::from_be_bytes(tkhd[20..24].try_into().unwrap()), 1, "track ID 1");
        let mvhd = find(&out, &["moov", "mvhd"]).unwrap();
        assert_eq!(u32::from_be_bytes(mvhd[108..112].try_into().unwrap()), 2, "next track ID");
        let (_, _, mdat) = *walk(&out).iter().find(|b| &b.0 == b"mdat").unwrap();
        assert_eq!(mdat as u64, video_bytes + 8, "no audio payload in the file");

        // Nothing left of any track: an error, as with no samples at all.
        let audio: Vec<Packet> = pk.iter().filter(|p| p.track == 1).cloned().collect();
        assert!(write_mp4(&mut Vec::new(), &tracks, &audio, 7_000_000_000).is_err());
    }

    #[test]
    fn long_trims_and_durations_are_64_bit() {
        let (tracks, _) = clip(1, 1);
        let h13 = 13 * 3600 * 1_000_000_000u64;
        let t0 = 1_000_000_000u64;
        let opus = |t: u64| Packet { track: 0, pts_ns: t, key: true, data: Arc::from(&[0xfcu8, 0xff, 0xfe][..]) };
        // A sparse audio track that starts 13 h before the cut.
        let mut pk = vec![opus(t0)];
        for i in 0..100 {
            pk.push(opus(t0 + h13 + i * 20_000_000));
        }
        let mut out = Vec::new();
        write_mp4(&mut out, &tracks[1..], &pk, t0 + h13).unwrap();
        let elst = find(&out, &["moov", "trak", "edts", "elst"]).unwrap();
        let e = elst_entries(elst);
        let want = 13 * 3600 * 48_000 + 312;
        assert!(want > i32::MAX as i64, "the case version 0 could not hold");
        assert_eq!(e, vec![(1994, want, 1)], "13 h at 48 kHz plus the pre-skip; 2 s minus the pre-skip shown");
        let tkhd = find(&out, &["moov", "trak", "tkhd"]).unwrap();
        assert_eq!(tkhd[0], 1, "tkhd version 1");
        assert_eq!(u64::from_be_bytes(tkhd[28..36].try_into().unwrap()), 1994);
        let mvhd = find(&out, &["moov", "mvhd"]).unwrap();
        assert_eq!(mvhd[0], 1, "mvhd version 1");
        assert_eq!(u32::from_be_bytes(mvhd[20..24].try_into().unwrap()), 1000);
        assert_eq!(u64::from_be_bytes(mvhd[24..32].try_into().unwrap()), 1994);
        let mdhd = find(&out, &["moov", "trak", "mdia", "mdhd"]).unwrap();
        let media_dur = u64::from_be_bytes(mdhd[24..32].try_into().unwrap());
        assert_eq!(media_dur, want as u64 - 312 + 100 * 960, "13 h + 100 frames, no wrap");
    }

    #[test]
    fn video_before_first_keyframe_is_dropped_and_pcm_refused() {
        let (tracks, mut pk) = clip(10, 5);
        pk[0].key = false;
        let mut out = Vec::new();
        write_mp4(&mut out, &tracks, &pk, 0).unwrap();
        let stsz = find(&out, &["moov", "trak", "mdia", "minf", "stbl", "stsz"]).unwrap();
        assert_eq!(u32::from_be_bytes(stsz[8..12].try_into().unwrap()), 5);
        let mut t2 = tracks.clone();
        t2[1].codec = Codec::PcmS16;
        assert!(write_mp4(&mut Vec::new(), &t2, &pk, 0).is_err());
    }

    #[test]
    fn independent_decoder_accepts_the_file() {
        let Some(probe) = crate::synth::tests_support::ffprobe() else {
            eprintln!("ffprobe not installed: independent check skipped");
            return;
        };
        let (tracks, pk) = clip(60, 30);
        let mut out = Vec::new();
        write_mp4(&mut out, &tracks[..1], &pk, 5_000_000_000).unwrap();
        let path = std::env::temp_dir().join(format!("nfua-mux-mp4-{}.mp4", std::process::id()));
        std::fs::write(&path, &out).unwrap();
        let r = crate::synth::tests_support::probe_frames(&probe, &path);
        let _ = std::fs::remove_file(&path);
        let (codec, w, h, frames) = r.expect("ffprobe read the file");
        assert_eq!((codec.as_str(), w, h, frames), ("h264", 64, 48, 60));

        // Audio too, both tracks trimmed by the version 1 edit lists: still a clean file.
        let (tracks, pk) = clip(90, 30);
        let mut out = Vec::new();
        write_mp4(&mut out, &tracks, &pk, 6_500_000_000).unwrap();
        let path = std::env::temp_dir().join(format!("nfua-mux-mp4-trim-{}.mp4", std::process::id()));
        std::fs::write(&path, &out).unwrap();
        let r = crate::synth::tests_support::probe_frames(&probe, &path);
        let _ = std::fs::remove_file(&path);
        let (codec, w, h, frames) = r.expect("ffprobe read the trimmed file");
        assert_eq!((codec.as_str(), w, h), ("h264", 64, 48));
        assert!(frames > 0);
    }
}
