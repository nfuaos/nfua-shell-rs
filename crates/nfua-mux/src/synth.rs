//! A tiny but fully valid H.264 Constrained Baseline stream: IDR frames made of I_PCM macroblocks
//! (raw samples, no prediction) and P frames that skip every macroblock. Used to test the
//! containers end to end with an independent decoder, and by the daemon's self-check.

use crate::bits::{to_ebsp, BitWriter};
use crate::nal;

pub struct SynthH264 {
    mbs_w: u32,
    mbs_h: u32,
    frame_num: u32,
    idr_id: u32,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

fn nal_unit(ref_idc: u8, ty: u8, rbsp: Vec<u8>) -> Vec<u8> {
    let mut v = vec![(ref_idc << 5) | ty];
    v.extend(to_ebsp(&rbsp));
    v
}

impl SynthH264 {
    /// `w` and `h` must be multiples of 16.
    pub fn new(w: u32, h: u32) -> Self {
        assert!(w.is_multiple_of(16) && h.is_multiple_of(16) && w > 0 && h > 0);
        let (mbs_w, mbs_h) = (w / 16, h / 16);
        let mut s = BitWriter::new();
        s.bits(8, 66); // Baseline
        s.bits(8, 0b1100_0000); // constraint_set0/1 (Constrained Baseline)
        s.bits(8, 30);
        s.ue(0);
        s.ue(0); // log2_max_frame_num - 4
        s.ue(2); // POC type 2 (no reordering)
        s.ue(1); // one reference frame
        s.bit(0);
        s.ue(mbs_w - 1);
        s.ue(mbs_h - 1);
        s.bit(1); // frame_mbs_only
        s.bit(1); // direct_8x8_inference
        s.bit(0); // no cropping
        s.bit(0); // no VUI
        s.trailing();
        let mut p = BitWriter::new();
        p.ue(0);
        p.ue(0);
        p.bit(0); // CAVLC
        p.bit(0);
        p.ue(0);
        p.ue(0);
        p.ue(0);
        p.bit(0);
        p.bits(2, 0);
        p.se(0);
        p.se(0);
        p.se(0);
        p.bit(1); // deblocking filter control present
        p.bit(0);
        p.bit(0);
        p.trailing();
        Self {
            mbs_w,
            mbs_h,
            frame_num: 0,
            idr_id: 0,
            sps: nal_unit(3, nal::H264_SPS, s.finish()),
            pps: nal_unit(3, nal::H264_PPS, p.finish()),
        }
    }

    pub fn sps(&self) -> &[u8] {
        &self.sps
    }

    pub fn pps(&self) -> &[u8] {
        &self.pps
    }

    pub fn avcc(&self) -> Vec<u8> {
        nal::avcc(&[&self.sps], &[&self.pps]).expect("own SPS parses").0
    }

    /// Next frame as Annex-B NAL units (an IDR also carries SPS and PPS).
    pub fn frame_nals(&mut self, idr: bool) -> Vec<Vec<u8>> {
        let mbs = self.mbs_w * self.mbs_h;
        let mut w = BitWriter::new();
        if idr {
            self.frame_num = 0;
            w.ue(0);
            w.ue(7); // I, all slices
            w.ue(0);
            w.bits(4, 0);
            w.ue(self.idr_id % 65_536);
            w.bit(0); // no_output_of_prior_pics
            w.bit(0); // long_term_reference
            w.se(0);
            w.ue(1); // deblocking off
            let shade = (16 + (self.idr_id * 37) % 200) as u8;
            for m in 0..mbs {
                w.ue(25); // I_PCM
                w.align_zero();
                let y: Vec<u8> = (0..256u32).map(|i| shade.wrapping_add(((i + m) % 32) as u8).max(1)).collect();
                w.bytes(&y);
                w.bytes(&[128u8; 128]);
            }
            w.trailing();
            self.idr_id += 1;
            let slice = nal_unit(3, nal::H264_IDR, w.finish());
            self.frame_num = 1;
            vec![self.sps.clone(), self.pps.clone(), slice]
        } else {
            w.ue(0);
            w.ue(5); // P, all slices
            w.ue(0);
            w.bits(4, (self.frame_num % 16) as u64);
            w.bit(0); // num_ref_idx_active_override
            w.bit(0); // ref_pic_list_modification
            w.bit(0); // adaptive_ref_pic_marking
            w.se(0);
            w.ue(1);
            w.ue(mbs); // skip every macroblock
            w.trailing();
            self.frame_num += 1;
            vec![nal_unit(2, 1, w.finish())]
        }
    }

    /// Next frame, length-prefixed (MP4/MKV sample form).
    pub fn frame(&mut self, idr: bool) -> Vec<u8> {
        let nals = self.frame_nals(idr);
        nal::to_length_prefixed(nals.iter().map(|n| n.as_slice()))
    }

    /// Next frame as an Annex-B access unit.
    pub fn frame_annexb(&mut self, idr: bool) -> Vec<u8> {
        let mut out = Vec::new();
        for n in self.frame_nals(idr) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&n);
        }
        out
    }
}

#[cfg(test)]
pub mod tests_support {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// `ffprobe` if installed (used only as an independent checker in tests).
    pub fn ffprobe() -> Option<PathBuf> {
        ["/usr/bin/ffprobe", "/usr/local/bin/ffprobe"].iter().map(PathBuf::from).find(|p| p.is_file())
    }

    /// `(codec, width, height, decoded frames)` of the first video stream.
    pub fn probe_frames(probe: &Path, file: &Path) -> Option<(String, u32, u32, u64)> {
        let out = Command::new(probe)
            .args(["-v", "error", "-select_streams", "v:0", "-count_frames", "-show_entries", "stream=codec_name,width,height,nb_read_frames", "-of", "csv=p=0"])
            .arg(file)
            .output()
            .ok()?;
        if !out.status.success() || !out.stderr.is_empty() {
            eprintln!("ffprobe: {}", String::from_utf8_lossy(&out.stderr));
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout);
        let f: Vec<&str> = s.trim().split(',').collect();
        Some((f.first()?.to_string(), f.get(1)?.parse().ok()?, f.get(2)?.parse().ok()?, f.get(3)?.parse().ok()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_parses_with_our_own_sps_reader() {
        let s = SynthH264::new(64, 48);
        let sps = nal::parse_h264_sps(s.sps()).unwrap();
        assert_eq!((sps.width, sps.height, sps.profile_idc), (64, 48, 66));
    }

    #[test]
    fn annexb_stream_decodes_in_an_independent_decoder() {
        let Some(probe) = tests_support::ffprobe() else {
            eprintln!("ffprobe not installed: independent check skipped");
            return;
        };
        let mut s = SynthH264::new(32, 32);
        let mut es = Vec::new();
        for i in 0..20 {
            es.extend(s.frame_annexb(i % 10 == 0));
        }
        let path = std::env::temp_dir().join(format!("nfua-mux-synth-{}.h264", std::process::id()));
        std::fs::write(&path, &es).unwrap();
        let r = tests_support::probe_frames(&probe, &path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(r, Some(("h264".into(), 32, 32, 20)));
    }
}
