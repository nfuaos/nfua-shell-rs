//! Encoder output -> container samples.

use std::sync::Arc;

use nfua_mux::{nal, Codec, Packet, TrackSpec};

use crate::vk::encoder::VideoCodec;

/// Decoder configuration record (`avcC` / `hvcC`) from the encoder's parameter sets.
pub fn config_record(codec: VideoCodec, header_annexb: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let nals = nal::split_annexb(header_annexb);
    match codec {
        VideoCodec::H264 => {
            let sps: Vec<&[u8]> = nals.iter().copied().filter(|n| nal::h264_type(n) == nal::H264_SPS).collect();
            let pps: Vec<&[u8]> = nals.iter().copied().filter(|n| nal::h264_type(n) == nal::H264_PPS).collect();
            nal::avcc(&sps, &pps).map(|(r, s)| (r, s.width, s.height))
        }
        VideoCodec::H265 => {
            let by = |t: u8| -> Vec<&[u8]> { nals.iter().copied().filter(|n| nal::h265_type(n) == t).collect() };
            nal::hvcc(&by(nal::H265_VPS), &by(nal::H265_SPS), &by(nal::H265_PPS)).map(|(r, s)| (r, s.width, s.height))
        }
    }
}

/// Container sample from one encoded access unit: parameter sets and delimiters are dropped
/// (they live in the sample entry), the rest is length-prefixed.
pub fn to_sample(codec: VideoCodec, annexb: &[u8]) -> Vec<u8> {
    let keep = |n: &&&[u8]| match codec {
        VideoCodec::H264 => !matches!(nal::h264_type(n), nal::H264_SPS | nal::H264_PPS | nal::H264_AUD),
        VideoCodec::H265 => !matches!(nal::h265_type(n), nal::H265_VPS | nal::H265_SPS | nal::H265_PPS | nal::H265_AUD),
    };
    nal::to_length_prefixed(nal::split_annexb(annexb).iter().filter(keep).copied())
}

pub fn video_track(codec: VideoCodec, config: Vec<u8>, w: u32, h: u32, fps: u32) -> TrackSpec {
    TrackSpec {
        codec: match codec {
            VideoCodec::H264 => Codec::H264,
            VideoCodec::H265 => Codec::Hevc,
        },
        config,
        width: w,
        height: h,
        sample_rate: 0,
        channels: 0,
        name: "Video".into(),
        default_dur_ns: 1_000_000_000 / fps.max(1) as u64,
    }
}

pub fn packet(track: usize, pts_ns: u64, key: bool, data: Vec<u8>) -> Packet {
    Packet { track, pts_ns, key, data: Arc::from(data) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_mux::synth::SynthH264;

    #[test]
    fn parameter_sets_leave_the_samples_and_form_the_record() {
        let mut s = SynthH264::new(32, 32);
        let idr = s.frame_annexb(true);
        let (rec, w, h) = config_record(VideoCodec::H264, &idr).unwrap();
        assert_eq!((w, h), (32, 32));
        assert_eq!(rec[0], 1);
        let sample = to_sample(VideoCodec::H264, &idr);
        let types: Vec<u8> = nal::iter_length_prefixed(&sample).map(nal::h264_type).collect();
        assert_eq!(types, vec![nal::H264_IDR]);
    }
}
