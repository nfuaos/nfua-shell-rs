//! Encoder self-check: a moving test pattern rendered on the CPU, uploaded, converted and
//! encoded on the GPU, muxed to MP4. Proves the whole video path on this machine's GPU.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use crate::stream;
use crate::vk::encoder::{auto_bitrate, EncoderConfig, InputImage, VideoCodec, VkEncoder};
use crate::vk::import::OwnImage;
use crate::vk::Gpu;

/// BGRA test pattern for frame `i`: gradient plus a moving bright square.
pub fn pattern(w: u32, h: u32, i: u32) -> Vec<u8> {
    let mut v = vec![0u8; (w * h * 4) as usize];
    let sq = (w / 8).max(4);
    let sx = (i * 7) % (w - sq);
    let sy = (i * 3) % (h - sq);
    for y in 0..h {
        for x in 0..w {
            let o = ((y * w + x) * 4) as usize;
            let inside = x >= sx && x < sx + sq && y >= sy && y < sy + sq;
            let (b, g, r) = if inside { (40, 220, 250) } else { ((x * 255 / w) as u8, (y * 255 / h) as u8, ((i * 4) % 256) as u8) };
            v[o] = b;
            v[o + 1] = g;
            v[o + 2] = r;
            v[o + 3] = 255;
        }
    }
    v
}

#[derive(Debug)]
pub struct SelfTestReport {
    pub gpu: String,
    pub codec: VideoCodec,
    pub frames: u32,
    pub bytes: u64,
    pub avg_encode_us: u64,
    pub max_encode_us: u64,
}

pub fn run(out: &Path, codec: VideoCodec, w: u32, h: u32, frames: u32, fps: u32) -> Result<SelfTestReport, String> {
    let gpu = Gpu::open(None)?;
    let cfg = EncoderConfig { codec, width: w, height: h, fps, bitrate: auto_bitrate(w, h, fps, codec), gop: fps, full_range: false };
    let mut enc = VkEncoder::new(&gpu, cfg)?;
    let mut img = OwnImage::new(&gpu, w, h)?;
    let mut packets = Vec::new();
    let (mut total, mut worst) = (0u64, 0u64);
    let mut result = Ok(());
    for i in 0..frames {
        if let Err(e) = img.upload(&gpu, &pattern(w, h, i)) {
            result = Err(e);
            break;
        }
        let t0 = std::time::Instant::now();
        match enc.encode(&gpu, &InputImage { image: img.image, view: img.view, content: (w, h) }) {
            Ok(f) => {
                let us = t0.elapsed().as_micros() as u64;
                total += us;
                worst = worst.max(us);
                packets.push((f.key, f.data));
            }
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    let header = enc.header.clone();
    img.destroy(&gpu);
    enc.destroy(&gpu);
    result?;
    let (config, _, _) = stream::config_record(codec, &header).ok_or("encoder parameter sets did not parse")?;
    let track = stream::video_track(codec, config, w, h, fps);
    let frame_ns = 1_000_000_000 / fps as u64;
    let pk: Vec<_> = packets
        .into_iter()
        .enumerate()
        .map(|(i, (key, d))| stream::packet(0, i as u64 * frame_ns, key, stream::to_sample(codec, &d)))
        .collect();
    let mut f = BufWriter::new(File::create(out).map_err(|e| e.to_string())?);
    let bytes = nfua_mux::mp4::write_mp4(&mut f, &[track], &pk, 0).map_err(|e| e.to_string())?;
    Ok(SelfTestReport { gpu: gpu.name.clone(), codec, frames, bytes, avg_encode_us: total / frames.max(1) as u64, max_encode_us: worst })
}
