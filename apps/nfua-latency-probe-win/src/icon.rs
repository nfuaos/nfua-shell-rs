//! The `.exe` icon: the NFUA 3×3 grid (eight cyan cells around a gold centre, strict 90° corners)
//! at 16, 24, 32, 48, 64 and 256 px, each drawn on whole pixels with `card::logo_cells` and
//! stored as a PNG inside one `.ico`.
//!
//! `res/nfua-probe.ico` is generated, never hand-edited: a test checks the committed file is
//! byte-for-byte what [`ico`] makes. To write it again:
//!
//! ```text
//! NFUA_WRITE_ICON=1 cargo test --manifest-path apps/nfua-latency-probe-win/Cargo.toml icon
//! ```

use nfua_probe_core::card::{logo_cells, Rgb};

/// The sizes Windows picks from (taskbar, title bar, Alt+Tab, Explorer at 100–200 %).
pub const SIZES: [u32; 6] = [16, 24, 32, 48, 64, 256];

/// RGBA of the logo on a transparent `size × size` square.
pub fn rgba(size: u32) -> Vec<u8> {
    let n = size as usize;
    let mut px = vec![0u8; n * n * 4];
    for (x, y, side, c) in logo_cells(0, 0, size as i32) {
        let (r, g, b): Rgb = c;
        for yy in y..y + side {
            for xx in x..x + side {
                let i = (yy as usize * n + xx as usize) * 4;
                px[i..i + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
    }
    px
}

/// The whole `.ico`: an `ICONDIR`, one 16-byte entry per size, then the PNGs.
pub fn ico() -> Result<Vec<u8>, String> {
    let pngs: Vec<Vec<u8>> = SIZES.iter().map(|&s| crate::pixels::encode_png(s, s, &rgba(s))).collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(SIZES.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * SIZES.len();
    for (&s, png) in SIZES.iter().zip(&pngs) {
        let dim = if s >= 256 { 0u8 } else { s as u8 };
        out.extend_from_slice(&[dim, dim, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += png.len();
    }
    for png in &pngs {
        out.extend_from_slice(png);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_probe_core::card::{CYAN, GOLD};

    fn at(px: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2], px[i + 3]]
    }

    #[test]
    fn every_size_is_a_strict_3x3_grid_of_whole_square_cells() {
        for &s in &SIZES {
            let px = rgba(s);
            let cells = logo_cells(0, 0, s as i32);
            assert_eq!(cells.len(), 9, "{s}");
            let side = cells[0].2;
            assert!(side >= 4, "{s}: cells of {side} px");
            for (i, &(x, y, w, c)) in cells.iter().enumerate() {
                assert_eq!(w, side, "{s}: every cell the same square");
                assert_eq!(c, if i == 4 { GOLD } else { CYAN });
                let want = [c.0, c.1, c.2, 255];
                // Every pixel of the cell, corners included (90°: nothing rounded off)…
                for yy in y..y + w {
                    for xx in x..x + w {
                        assert_eq!(at(&px, s, xx as u32, yy as u32), want, "{s}: cell {i} at {xx},{yy}");
                    }
                }
                // …and nothing outside it is that colour on its edges.
                if x > 0 {
                    assert_eq!(at(&px, s, (x - 1) as u32, y as u32)[3], 0, "{s}: gap left of cell {i}");
                }
            }
            // Only the two logo colours and transparency.
            for p in px.chunks(4) {
                assert!(p[3] == 0 && p[..3] == [0, 0, 0] || p == [CYAN.0, CYAN.1, CYAN.2, 255] || p == [GOLD.0, GOLD.1, GOLD.2, 255], "{s}: {p:?}");
            }
        }
    }

    #[test]
    fn the_ico_directory_lists_six_png_images() {
        let ico = ico().unwrap();
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 6, 0]);
        for (n, &s) in SIZES.iter().enumerate() {
            let e = &ico[6 + 16 * n..6 + 16 * (n + 1)];
            assert_eq!(u32::from(e[0]), if s == 256 { 0 } else { s });
            assert_eq!(u16::from_le_bytes([e[6], e[7]]), 32);
            let len = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as usize;
            let off = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;
            let png = &ico[off..off + len];
            assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
            assert_eq!(u32::from_be_bytes([png[16], png[17], png[18], png[19]]), s, "IHDR width");
            assert_eq!(u32::from_be_bytes([png[20], png[21], png[22], png[23]]), s, "IHDR height");
        }
    }

    #[test]
    fn the_committed_icon_is_the_generated_one() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/res/nfua-probe.ico");
        let ico = ico().unwrap();
        if std::env::var_os("NFUA_WRITE_ICON").is_some() {
            std::fs::write(path, &ico).unwrap();
        }
        assert!(std::fs::read(path).unwrap() == ico, "res/nfua-probe.ico is stale: regenerate it (see the module docs)");
    }
}
