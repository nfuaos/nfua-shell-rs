//! Opus stream headers.

/// Samples (at 48 kHz) the encoder delays its output by; recorded so players trim them.
pub const DEFAULT_PRE_SKIP: u16 = 312;

/// `OpusHead` (RFC 7845), the Matroska `CodecPrivate` of `A_OPUS`.
pub fn opus_head(channels: u8, pre_skip: u16, input_rate: u32) -> Vec<u8> {
    let mut v = b"OpusHead".to_vec();
    v.push(1);
    v.push(channels);
    v.extend_from_slice(&pre_skip.to_le_bytes());
    v.extend_from_slice(&input_rate.to_le_bytes());
    v.extend_from_slice(&0i16.to_le_bytes());
    v.push(0); // mapping family 0 (mono/stereo)
    v
}

/// Body of the MP4 `dOps` box (big-endian, version 0) for the same stream.
pub fn dops_body(channels: u8, pre_skip: u16, input_rate: u32) -> Vec<u8> {
    let mut v = vec![0u8, channels];
    v.extend_from_slice(&pre_skip.to_be_bytes());
    v.extend_from_slice(&input_rate.to_be_bytes());
    v.extend_from_slice(&0i16.to_be_bytes());
    v.push(0);
    v
}

/// `(channels, pre_skip, input_rate)` from an `OpusHead`.
pub fn parse_opus_head(h: &[u8]) -> Option<(u8, u16, u32)> {
    if h.len() < 19 || &h[..8] != b"OpusHead" {
        return None;
    }
    Some((h[9], u16::from_le_bytes([h[10], h[11]]), u32::from_le_bytes(h[12..16].try_into().ok()?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_and_dops_agree() {
        let h = opus_head(2, DEFAULT_PRE_SKIP, 48_000);
        assert_eq!(h.len(), 19);
        assert_eq!(parse_opus_head(&h), Some((2, 312, 48_000)));
        let d = dops_body(2, 312, 48_000);
        assert_eq!(d.len(), 11);
        assert_eq!(&d[2..4], &312u16.to_be_bytes());
    }
}
