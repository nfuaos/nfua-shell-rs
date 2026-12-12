//! Pixel helpers shared by the window and the card export.

use nfua_probe_core::card::Rgb;

/// `0xXXRRGGBB` of a 32-bit BI_RGB DIB.
pub fn bgrx(c: Rgb) -> u32 {
    0xff00_0000 | (u32::from(c.0) << 16) | (u32::from(c.1) << 8) | u32::from(c.2)
}

pub fn rgb_of(px: u32) -> Rgb {
    ((px >> 16) as u8, (px >> 8) as u8, px as u8)
}

/// Opaque RGBA bytes of DIB pixels (GDI leaves the X byte at 0 under text).
pub fn to_rgba(px: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(px.len() * 4);
    for &p in px {
        let (r, g, b) = rgb_of(p);
        out.extend_from_slice(&[r, g, b, 255]);
    }
    out
}

/// Pixels outside `palette` (blurred text or stray colours).
pub fn off_palette(px: &[u32], palette: &[Rgb]) -> usize {
    px.iter().filter(|&&p| !palette.contains(&rgb_of(p))).count()
}

/// Lossless RGBA PNG.
pub fn encode_png(w: u32, h: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().map_err(|e| e.to_string())?;
        wr.write_image_data(rgba).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_probe_core::card::{CYAN, GOLD, PALETTE};

    #[test]
    fn dib_pixels_become_opaque_rgba_and_png() {
        // GDI text writes X = 0; the card is still opaque.
        let px = [bgrx(CYAN) & 0x00ff_ffff, bgrx(GOLD)];
        assert_eq!(to_rgba(&px), vec![0x38, 0xbd, 0xf8, 255, 0xff, 0xd7, 0x00, 255]);
        assert_eq!(off_palette(&px, &PALETTE), 0);
        assert_eq!(off_palette(&[0x0012_3456], &PALETTE), 1);
        let png = encode_png(2, 1, &to_rgba(&px)).unwrap();
        assert_eq!(&png[1..4], b"PNG");
    }
}
