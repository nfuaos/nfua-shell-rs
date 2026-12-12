//! H.264 / H.265 NAL units: Annex-B splitting, length-prefixed conversion, parameter-set parsing
//! and the `avcC` / `hvcC` decoder configuration records.

use crate::bits::{to_rbsp, BitReader};

/// Split an Annex-B byte stream into NAL units (start codes removed).
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map(|&n| n - 3).unwrap_or(data.len());
        // Trailing zero of a 4-byte start code / trailing_zero_8bits.
        while end > s && data[end - 1] == 0 {
            end -= 1;
        }
        if end > s {
            out.push(&data[s..end]);
        }
    }
    out
}

/// 4-byte big-endian length-prefixed form of `nals`.
pub fn to_length_prefixed<'a>(nals: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut out = Vec::new();
    for n in nals {
        out.extend_from_slice(&(n.len() as u32).to_be_bytes());
        out.extend_from_slice(n);
    }
    out
}

/// Iterate a length-prefixed sample.
pub fn iter_length_prefixed(mut data: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        if data.len() < 4 {
            return None;
        }
        let n = u32::from_be_bytes(data[..4].try_into().ok()?) as usize;
        if data.len() < 4 + n {
            return None;
        }
        let (nal, rest) = data[4..].split_at(n);
        data = rest;
        Some(nal)
    })
}

pub fn h264_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| b & 0x1f).unwrap_or(0)
}

pub fn h265_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| (b >> 1) & 0x3f).unwrap_or(0)
}

pub const H264_IDR: u8 = 5;
pub const H264_SPS: u8 = 7;
pub const H264_PPS: u8 = 8;
pub const H264_AUD: u8 = 9;
pub const H265_VPS: u8 = 32;
pub const H265_SPS: u8 = 33;
pub const H265_PPS: u8 = 34;
pub const H265_AUD: u8 = 35;

pub fn h264_is_key(nals: &[&[u8]]) -> bool {
    nals.iter().any(|n| h264_type(n) == H264_IDR)
}

pub fn h265_is_key(nals: &[&[u8]]) -> bool {
    nals.iter().any(|n| (16..=21).contains(&h265_type(n)))
}

// ---------------------------------------------------------------------------------------------
// H.264
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct H264Sps {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub chroma_format_idc: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub width: u32,
    pub height: u32,
}

fn skip_scaling_list(r: &mut BitReader, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            let delta = r.se()?;
            next = (last + delta + 256) % 256;
        }
        last = if next == 0 { last } else { next };
    }
    Some(())
}

/// Parse an H.264 SPS NAL (with its 1-byte header).
pub fn parse_h264_sps(nal: &[u8]) -> Option<H264Sps> {
    if h264_type(nal) != H264_SPS || nal.len() < 4 {
        return None;
    }
    let rbsp = to_rbsp(&nal[1..]);
    let mut r = BitReader::new(&rbsp);
    let profile_idc = r.bits(8)? as u8;
    let constraint_flags = r.bits(8)? as u8;
    let level_idc = r.bits(8)? as u8;
    r.ue()?;
    let (mut chroma, mut bdl, mut bdc) = (1, 8, 8);
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma = r.ue()?;
        if chroma == 3 {
            r.bit()?;
        }
        bdl = r.ue()? + 8;
        bdc = r.ue()? + 8;
        r.bit()?;
        if r.flag()? {
            for i in 0..if chroma != 3 { 8 } else { 12 } {
                if r.flag()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()? {
                r.se()?;
            }
        }
        _ => {}
    }
    r.ue()?; // max_num_ref_frames
    r.bit()?;
    let w_mbs = r.ue()? + 1;
    let h_units = r.ue()? + 1;
    let frame_mbs_only = r.bit()?;
    if frame_mbs_only == 0 {
        r.bit()?;
    }
    r.bit()?;
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if r.flag()? {
        cl = r.ue()?;
        cr = r.ue()?;
        ct = r.ue()?;
        cb = r.ue()?;
    }
    let (sub_w, sub_h) = match chroma {
        0 | 3 => (1, 1),
        2 => (2, 1),
        _ => (2, 2),
    };
    let crop_x = if chroma == 0 { 1 } else { sub_w };
    let crop_y = (if chroma == 0 { 1 } else { sub_h }) * (2 - frame_mbs_only);
    Some(H264Sps {
        profile_idc,
        constraint_flags,
        level_idc,
        chroma_format_idc: chroma,
        bit_depth_luma: bdl,
        bit_depth_chroma: bdc,
        width: (w_mbs * 16).checked_sub(crop_x * (cl + cr))?,
        height: ((2 - frame_mbs_only) * h_units * 16).checked_sub(crop_y * (ct + cb))?,
    })
}

/// `AVCDecoderConfigurationRecord` from the SPS/PPS NALs.
pub fn avcc(sps: &[&[u8]], pps: &[&[u8]]) -> Option<(Vec<u8>, H264Sps)> {
    let info = parse_h264_sps(sps.first()?)?;
    let mut v = vec![1, info.profile_idc, info.constraint_flags, info.level_idc, 0xff, 0xe0 | sps.len() as u8];
    for s in sps {
        v.extend_from_slice(&(s.len() as u16).to_be_bytes());
        v.extend_from_slice(s);
    }
    v.push(pps.len() as u8);
    for p in pps {
        v.extend_from_slice(&(p.len() as u16).to_be_bytes());
        v.extend_from_slice(p);
    }
    if matches!(info.profile_idc, 100 | 110 | 122 | 144) {
        v.push(0xfc | info.chroma_format_idc as u8);
        v.push(0xf8 | (info.bit_depth_luma - 8) as u8);
        v.push(0xf8 | (info.bit_depth_chroma - 8) as u8);
        v.push(0);
    }
    Some((v, info))
}

// ---------------------------------------------------------------------------------------------
// H.265
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct H265Sps {
    pub profile_space: u8,
    pub tier: u8,
    pub profile_idc: u8,
    pub compat_flags: u32,
    pub constraint_flags: u64,
    pub level_idc: u8,
    pub chroma_format_idc: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub width: u32,
    pub height: u32,
    pub max_sub_layers: u8,
    pub temporal_id_nested: bool,
}

/// Parse an H.265 SPS NAL (with its 2-byte header).
pub fn parse_h265_sps(nal: &[u8]) -> Option<H265Sps> {
    if h265_type(nal) != H265_SPS || nal.len() < 4 {
        return None;
    }
    let rbsp = to_rbsp(&nal[2..]);
    let mut r = BitReader::new(&rbsp);
    r.bits(4)?;
    let max_sub_layers_minus1 = r.bits(3)?;
    let temporal_id_nested = r.flag()?;
    let profile_space = r.bits(2)? as u8;
    let tier = r.bits(1)? as u8;
    let profile_idc = r.bits(5)? as u8;
    let compat_flags = r.bits(32)?;
    let constraint_flags = r.bits64(48)?;
    let level_idc = r.bits(8)? as u8;
    let mut prof_present = [false; 8];
    let mut lvl_present = [false; 8];
    for i in 0..max_sub_layers_minus1 as usize {
        prof_present[i] = r.flag()?;
        lvl_present[i] = r.flag()?;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.bits(2)?;
        }
    }
    for i in 0..max_sub_layers_minus1 as usize {
        if prof_present[i] {
            r.skip(88)?;
        }
        if lvl_present[i] {
            r.skip(8)?;
        }
    }
    r.ue()?; // sps_seq_parameter_set_id
    let chroma = r.ue()?;
    if chroma == 3 {
        r.bit()?;
    }
    let w = r.ue()?;
    let h = r.ue()?;
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if r.flag()? {
        cl = r.ue()?;
        cr = r.ue()?;
        ct = r.ue()?;
        cb = r.ue()?;
    }
    let bdl = r.ue()? + 8;
    let bdc = r.ue()? + 8;
    let (sw, shh) = match chroma {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    Some(H265Sps {
        profile_space,
        tier,
        profile_idc,
        compat_flags,
        constraint_flags,
        level_idc,
        chroma_format_idc: chroma,
        bit_depth_luma: bdl,
        bit_depth_chroma: bdc,
        width: w.checked_sub(sw * (cl + cr))?,
        height: h.checked_sub(shh * (ct + cb))?,
        max_sub_layers: max_sub_layers_minus1 as u8 + 1,
        temporal_id_nested,
    })
}

/// `HEVCDecoderConfigurationRecord` from VPS/SPS/PPS NALs.
pub fn hvcc(vps: &[&[u8]], sps: &[&[u8]], pps: &[&[u8]]) -> Option<(Vec<u8>, H265Sps)> {
    let s = parse_h265_sps(sps.first()?)?;
    let mut v = vec![1u8, (s.profile_space << 6) | (s.tier << 5) | s.profile_idc];
    v.extend_from_slice(&s.compat_flags.to_be_bytes());
    v.extend_from_slice(&s.constraint_flags.to_be_bytes()[2..]);
    v.push(s.level_idc);
    v.extend_from_slice(&0xf000u16.to_be_bytes()); // min_spatial_segmentation_idc = 0
    v.push(0xfc); // parallelismType = 0
    v.push(0xfc | s.chroma_format_idc as u8);
    v.push(0xf8 | (s.bit_depth_luma - 8) as u8);
    v.push(0xf8 | (s.bit_depth_chroma - 8) as u8);
    v.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate unspecified
    // constantFrameRate 0, numTemporalLayers, temporalIdNested, lengthSizeMinusOne 3.
    v.push((s.max_sub_layers << 3) | ((s.temporal_id_nested as u8) << 2) | 3);
    let arrays: [(u8, &[&[u8]]); 3] = [(H265_VPS, vps), (H265_SPS, sps), (H265_PPS, pps)];
    v.push(arrays.iter().filter(|(_, l)| !l.is_empty()).count() as u8);
    for (t, list) in arrays {
        if list.is_empty() {
            continue;
        }
        v.push(0x80 | t); // array_completeness = 1
        v.extend_from_slice(&(list.len() as u16).to_be_bytes());
        for n in list {
            v.extend_from_slice(&(n.len() as u16).to_be_bytes());
            v.extend_from_slice(n);
        }
    }
    Some((v, s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits::{to_ebsp, BitWriter};

    #[test]
    fn annexb_split_handles_3_and_4_byte_start_codes() {
        let s = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9, 0];
        let n = split_annexb(&s);
        assert_eq!(n, vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 9, 9][..]]);
        let lp = to_length_prefixed(n.iter().copied());
        assert_eq!(iter_length_prefixed(&lp).collect::<Vec<_>>(), n);
        assert!(h264_is_key(&n));
    }

    #[test]
    fn h264_sps_dimensions_with_cropping() {
        // 1920x1080: 120x68 MBs cropped by 8 lines (crop_bottom = 4 in 4:2:0 units).
        let mut w = BitWriter::new();
        w.bits(8, 100);
        w.bits(8, 0);
        w.bits(8, 42);
        w.ue(0);
        w.ue(1); // chroma 4:2:0
        w.ue(0);
        w.ue(0);
        w.bit(0);
        w.bit(0);
        w.ue(0);
        w.ue(2);
        w.ue(1);
        w.bit(0);
        w.ue(119);
        w.ue(67);
        w.bit(1);
        w.bit(1);
        w.bit(1);
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(4);
        w.bit(0);
        w.trailing();
        let mut nal = vec![0x67];
        nal.extend(to_ebsp(&w.finish()));
        let sps = parse_h264_sps(&nal).unwrap();
        assert_eq!((sps.width, sps.height, sps.profile_idc, sps.level_idc), (1920, 1080, 100, 42));
        let pps = [0x68u8, 0xce, 0x3c, 0x80];
        let (rec, _) = avcc(&[&nal], &[&pps]).unwrap();
        assert_eq!(&rec[..4], &[1, 100, 0, 42]);
        assert_eq!(rec[4], 0xff, "4-byte NAL lengths");
        assert_eq!(rec[5], 0xe1, "one SPS");
        assert_eq!(rec.len(), 6 + 2 + nal.len() + 1 + 2 + pps.len() + 4, "High profile extension");
    }

    #[test]
    fn h265_sps_profile_tier_level_and_size() {
        let mut w = BitWriter::new();
        w.bits(4, 0); // vps id
        w.bits(3, 0); // max_sub_layers_minus1
        w.bit(1);
        w.bits(2, 0);
        w.bit(0);
        w.bits(5, 1); // Main
        w.bits(32, 0x6000_0000);
        w.bits(48, 0x9000_0000_0000);
        w.bits(8, 153); // level 5.1
        w.ue(0);
        w.ue(1); // 4:2:0
        w.ue(3840);
        w.ue(2160);
        w.bit(0);
        w.ue(0);
        w.ue(0);
        w.trailing();
        let mut nal = vec![0x42, 0x01];
        nal.extend(to_ebsp(&w.finish()));
        let s = parse_h265_sps(&nal).unwrap();
        assert_eq!((s.width, s.height, s.profile_idc, s.level_idc, s.tier), (3840, 2160, 1, 153, 0));
        let vps = [0x40u8, 0x01, 0x0c];
        let pps = [0x44u8, 0x01, 0xc1];
        let (rec, _) = hvcc(&[&vps], &[&nal], &[&pps]).unwrap();
        assert_eq!(rec[0], 1);
        assert_eq!(rec[1], 1, "profile space 0, tier 0, Main");
        assert_eq!(&rec[2..6], &0x6000_0000u32.to_be_bytes());
        assert_eq!(rec[12], 153);
        assert_eq!(rec[21] & 3, 3, "4-byte lengths");
        assert_eq!(rec[22], 3, "three arrays");
        assert_eq!(rec[23], 0x80 | H265_VPS);
    }
}
