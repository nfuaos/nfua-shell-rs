//! AV1: OBU walking, sequence-header parsing and the `av1C` configuration record.

use crate::bits::BitReader;

pub const OBU_SEQUENCE_HEADER: u8 = 1;
pub const OBU_TEMPORAL_DELIMITER: u8 = 2;

/// `(obu_type, whole OBU bytes)` of every OBU in a low-overhead bitstream sample.
pub fn split_obus(mut data: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let h = data[0];
        let ty = (h >> 3) & 0xf;
        let ext = (h >> 2) & 1 == 1;
        let has_size = (h >> 1) & 1 == 1;
        let mut off = 1 + ext as usize;
        let size = if has_size {
            let mut v: u64 = 0;
            let mut i = 0;
            loop {
                let Some(&b) = data.get(off) else { return out };
                v |= ((b & 0x7f) as u64) << (7 * i);
                off += 1;
                i += 1;
                if b & 0x80 == 0 || i == 8 {
                    break;
                }
            }
            v as usize
        } else {
            data.len().saturating_sub(off)
        };
        let end = off.saturating_add(size);
        if end > data.len() {
            return out;
        }
        out.push((ty, &data[..end]));
        data = &data[end..];
    }
    out
}

/// The sample without temporal delimiters (MP4/MKV store AV1 without them).
pub fn strip_temporal_delimiters(data: &[u8]) -> Vec<u8> {
    split_obus(data)
        .into_iter()
        .filter(|(t, _)| *t != OBU_TEMPORAL_DELIMITER)
        .flat_map(|(_, b)| b.iter().copied())
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1Seq {
    pub profile: u8,
    pub level_idx: u8,
    pub tier: u8,
    pub high_bitdepth: bool,
    pub twelve_bit: bool,
    pub monochrome: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub chroma_sample_position: u8,
    pub max_width: u32,
    pub max_height: u32,
}

/// Parse a sequence header OBU payload (after the OBU header and size).
pub fn parse_sequence_header(payload: &[u8]) -> Option<Av1Seq> {
    let mut r = BitReader::new(payload);
    let profile = r.bits(3)? as u8;
    r.bit()?; // still_picture
    let reduced = r.flag()?;
    let (mut level_idx, mut tier) = (0u8, 0u8);
    let mut decoder_model_info = false;
    let mut buffer_delay_len = 0;
    if reduced {
        level_idx = r.bits(5)? as u8;
    } else {
        if r.flag()? {
            r.bits(32)?;
            r.bits(32)?;
            if r.flag()? {
                r.uvlc()?;
            }
            decoder_model_info = r.flag()?;
            if decoder_model_info {
                buffer_delay_len = r.bits(5)? + 1;
                r.bits(32)?;
                r.bits(5)?;
                r.bits(5)?;
            }
        }
        let initial_display_delay = r.flag()?;
        let n_ops = r.bits(5)? + 1;
        for i in 0..n_ops {
            r.bits(12)?;
            let lvl = r.bits(5)? as u8;
            let t = if lvl > 7 { r.bits(1)? as u8 } else { 0 };
            if i == 0 {
                level_idx = lvl;
                tier = t;
            }
            if decoder_model_info && r.flag()? {
                r.bits(buffer_delay_len)?;
                r.bits(buffer_delay_len)?;
                r.bit()?;
            }
            if initial_display_delay && r.flag()? {
                r.bits(4)?;
            }
        }
    }
    let wb = r.bits(4)? + 1;
    let hb = r.bits(4)? + 1;
    let max_width = r.bits(wb)? + 1;
    let max_height = r.bits(hb)? + 1;
    if !reduced && r.flag()? {
        r.bits(4)?;
        r.bits(3)?;
    }
    r.bits(3)?; // use_128x128, filter_intra, intra_edge
    if !reduced {
        r.bits(4)?; // interintra, masked, warped, dual_filter
        let order_hint = r.flag()?;
        if order_hint {
            r.bits(2)?;
        }
        let force_sct = if r.flag()? { 2 } else { r.bits(1)? };
        if force_sct > 0 && !r.flag()? {
            r.bit()?;
        }
        if order_hint {
            r.bits(3)?;
        }
    }
    r.bits(3)?; // superres, cdef, restoration
    // color_config()
    let high_bitdepth = r.flag()?;
    let twelve_bit = profile == 2 && high_bitdepth && r.flag()?;
    let monochrome = profile != 1 && r.flag()?;
    let (mut cp, mut tc, mut mc) = (2, 2, 2);
    if r.flag()? {
        cp = r.bits(8)?;
        tc = r.bits(8)?;
        mc = r.bits(8)?;
    }
    let (sx, sy, mut csp) = if monochrome {
        r.bit()?;
        (true, true, 0)
    } else if cp == 1 && tc == 13 && mc == 0 {
        (false, false, 0)
    } else {
        r.bit()?; // color_range
        let (sx, sy) = match profile {
            0 => (true, true),
            1 => (false, false),
            _ if twelve_bit => {
                let sx = r.flag()?;
                (sx, sx && r.flag()?)
            }
            _ => (true, false),
        };
        (sx, sy, 0)
    };
    if !monochrome && sx && sy {
        csp = r.bits(2)? as u8;
    }
    Some(Av1Seq {
        profile,
        level_idx,
        tier,
        high_bitdepth,
        twelve_bit,
        monochrome,
        subsampling_x: sx,
        subsampling_y: sy,
        chroma_sample_position: csp,
        max_width,
        max_height,
    })
}

/// `AV1CodecConfigurationRecord` from a sample that contains the sequence header OBU.
pub fn av1c(sample: &[u8]) -> Option<(Vec<u8>, Av1Seq)> {
    let (_, obu) = split_obus(sample).into_iter().find(|(t, _)| *t == OBU_SEQUENCE_HEADER)?;
    let h = obu[0];
    let mut off = 1 + ((h >> 2) & 1) as usize;
    if (h >> 1) & 1 == 1 {
        while obu.get(off)? & 0x80 != 0 {
            off += 1;
        }
        off += 1;
    }
    let s = parse_sequence_header(&obu[off..])?;
    let mut v = vec![
        0x81,
        (s.profile << 5) | s.level_idx,
        (s.tier << 7)
            | ((s.high_bitdepth as u8) << 6)
            | ((s.twelve_bit as u8) << 5)
            | ((s.monochrome as u8) << 4)
            | ((s.subsampling_x as u8) << 3)
            | ((s.subsampling_y as u8) << 2)
            | s.chroma_sample_position,
        0,
    ];
    v.extend_from_slice(obu);
    Some((v, s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits::BitWriter;

    /// A reduced-still-picture-free 1920x1080 Main profile sequence header.
    fn seq_payload() -> Vec<u8> {
        let mut w = BitWriter::new();
        w.bits(3, 0); // profile 0
        w.bit(0);
        w.bit(0); // not reduced
        w.bit(0); // no timing info
        w.bit(0); // no initial display delay
        w.bits(5, 0); // 1 operating point
        w.bits(12, 0);
        w.bits(5, 8); // level 4.0 (idx 8) -> tier bit follows
        w.bit(0);
        w.bits(4, 10); // width bits - 1 = 10 -> 11 bits
        w.bits(4, 10);
        w.bits(11, 1919);
        w.bits(11, 1079);
        w.bit(0); // frame ids
        w.bits(3, 0b011);
        w.bits(4, 0);
        w.bit(1); // order hint
        w.bits(2, 0);
        w.bit(1); // choose screen content tools -> force = 2
        w.bit(1); // choose integer mv
        w.bits(3, 6);
        w.bits(3, 0b011);
        w.bit(0); // 8-bit
        w.bit(0); // not mono
        w.bit(1); // colour description
        w.bits(8, 1);
        w.bits(8, 1);
        w.bits(8, 1);
        w.bit(0); // limited range
        w.bits(2, 0); // chroma sample position
        w.trailing();
        w.finish()
    }

    #[test]
    fn sequence_header_and_av1c() {
        let p = seq_payload();
        let s = parse_sequence_header(&p).unwrap();
        assert_eq!((s.profile, s.level_idx, s.max_width, s.max_height), (0, 8, 1920, 1080));
        assert!(s.subsampling_x && s.subsampling_y && !s.high_bitdepth);
        let mut obu = vec![(OBU_SEQUENCE_HEADER << 3) | 2, p.len() as u8];
        obu.extend_from_slice(&p);
        let mut sample = vec![(OBU_TEMPORAL_DELIMITER << 3) | 2, 0];
        sample.extend_from_slice(&obu);
        assert_eq!(strip_temporal_delimiters(&sample), obu);
        let (rec, _) = av1c(&sample).unwrap();
        assert_eq!(rec[0], 0x81);
        assert_eq!(rec[1], 8);
        assert_eq!(rec[2], 0b0000_1100, "4:2:0, 8-bit, tier 0");
        assert_eq!(&rec[4..], &obu[..]);
    }

    #[test]
    fn truncated_obus_are_not_returned() {
        assert!(split_obus(&[(1 << 3) | 2, 50, 1, 2]).is_empty());
    }
}
