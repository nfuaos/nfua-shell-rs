//! Compact storage for one clean-desktop tile (the pixels under icons, labels and the rubber band).
//!
//! A 4K desktop keeps hundreds of these tiles, so how each one is stored decides most of the
//! daemon's heap: a solid-colour wallpaper needs one pixel per tile, an opaque picture three bytes
//! per pixel, and only a tile that really holds non-opaque pixels keeps the full BGRA copy. Every
//! form gives back exactly the bytes it took.

/// How a tile's pixels are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TilePx {
    /// Every pixel is this BGRA value.
    Solid([u8; 4]),
    /// Every pixel has alpha 255: B, G, R per pixel.
    Bgr(Vec<u8>),
    /// Anything else: the exact BGRA bytes.
    Bgra(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanTile {
    w: u32,
    h: u32,
    px: TilePx,
}

/// The pixel `(x, y)` of a BGRA surface `stride_px` pixels wide.
#[inline]
fn at(stride_px: usize, x: usize, y: usize) -> usize {
    (y * stride_px + x) * 4
}

impl CleanTile {
    /// Take the `w × h` rectangle at `(x0, y0)` of a BGRA surface `stride_px` pixels wide.
    pub fn capture(src: &[u8], stride_px: usize, x0: usize, y0: usize, w: u32, h: u32) -> Self {
        let (wu, hu) = (w as usize, h as usize);
        if wu == 0 || hu == 0 {
            return Self { w, h, px: TilePx::Bgra(Vec::new()) };
        }
        let first: [u8; 4] = src[at(stride_px, x0, y0)..at(stride_px, x0, y0) + 4]
            .try_into()
            .unwrap_or([0; 4]);
        let mut solid = true;
        let mut opaque = true;
        for y in y0..y0 + hu {
            let row = &src[at(stride_px, x0, y)..at(stride_px, x0, y) + wu * 4];
            for p in row.as_chunks::<4>().0.iter() {
                solid &= *p == first;
                opaque &= p[3] == 255;
            }
            if !solid && !opaque {
                break;
            }
        }
        let px = if solid {
            TilePx::Solid(first)
        } else if opaque {
            let mut v = Vec::with_capacity(wu * hu * 3);
            for y in y0..y0 + hu {
                let row = &src[at(stride_px, x0, y)..at(stride_px, x0, y) + wu * 4];
                for p in row.as_chunks::<4>().0.iter() {
                    v.extend_from_slice(&p[..3]);
                }
            }
            TilePx::Bgr(v)
        } else {
            let mut v = Vec::with_capacity(wu * hu * 4);
            for y in y0..y0 + hu {
                v.extend_from_slice(&src[at(stride_px, x0, y)..at(stride_px, x0, y) + wu * 4]);
            }
            TilePx::Bgra(v)
        };
        Self { w, h, px }
    }

    pub fn width(&self) -> u32 {
        self.w
    }

    pub fn height(&self) -> u32 {
        self.h
    }

    /// Bytes of pixel data this tile keeps on the heap.
    pub fn heap_bytes(&self) -> usize {
        match &self.px {
            TilePx::Solid(_) => 0,
            TilePx::Bgr(v) | TilePx::Bgra(v) => v.capacity(),
        }
    }

    /// Write row `row`, pixels `col..col + dst.len() / 4`, into `dst` (BGRA).
    pub fn read_span(&self, row: usize, col: usize, dst: &mut [u8]) {
        let n = dst.len() / 4;
        let i = row * self.w as usize + col;
        match &self.px {
            TilePx::Solid(c) => {
                for d in dst.as_chunks_mut::<4>().0.iter_mut() {
                    d.copy_from_slice(c);
                }
            }
            TilePx::Bgr(v) => {
                for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(v[i * 3..(i + n) * 3].as_chunks::<3>().0.iter()) {
                    d[..3].copy_from_slice(s);
                    d[3] = 255;
                }
            }
            TilePx::Bgra(v) => dst.copy_from_slice(&v[i * 4..(i + n) * 4]),
        }
    }

    /// Store `src` (BGRA) as row `row`, pixels `col..col + src.len() / 4`. A solid tile that gets a
    /// different pixel, or an opaque one that gets a non-opaque pixel, widens to the next form.
    pub fn write_span(&mut self, row: usize, col: usize, src: &[u8]) {
        let n = src.len() / 4;
        let i = row * self.w as usize + col;
        let src_opaque = || src.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
        if let TilePx::Solid(c) = self.px {
            if src.as_chunks::<4>().0.iter().all(|p| *p == c) {
                return;
            }
            let count = self.w as usize * self.h as usize;
            self.px = if c[3] == 255 && src_opaque() {
                TilePx::Bgr(c[..3].repeat(count))
            } else {
                TilePx::Bgra(c.repeat(count))
            };
        }
        if let TilePx::Bgr(v) = &self.px {
            if !src_opaque() {
                let mut full = Vec::with_capacity(v.len() / 3 * 4);
                for s in v.as_chunks::<3>().0.iter() {
                    full.extend_from_slice(s);
                    full.push(255);
                }
                self.px = TilePx::Bgra(full);
            }
        }
        match &mut self.px {
            TilePx::Solid(_) => {}
            TilePx::Bgr(v) => {
                for (d, s) in v[i * 3..(i + n) * 3].as_chunks_mut::<3>().0.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
                    d.copy_from_slice(&s[..3]);
                }
            }
            TilePx::Bgra(v) => v[i * 4..(i + n) * 4].copy_from_slice(src),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `w × h` BGRA surface where `f(x, y)` gives each pixel.
    fn surface(w: usize, h: usize, f: impl Fn(usize, usize) -> [u8; 4]) -> Vec<u8> {
        let mut v = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                v.extend_from_slice(&f(x, y));
            }
        }
        v
    }

    /// Read the whole tile back as BGRA.
    fn read_all(t: &CleanTile) -> Vec<u8> {
        let mut out = vec![0u8; t.w as usize * t.h as usize * 4];
        for (r, row) in out.chunks_exact_mut(t.w as usize * 4).enumerate() {
            t.read_span(r, 0, row);
        }
        out
    }

    fn rect(src: &[u8], stride: usize, x0: usize, y0: usize, w: usize, h: usize) -> Vec<u8> {
        (y0..y0 + h).flat_map(|y| src[at(stride, x0, y)..at(stride, x0, y) + w * 4].to_vec()).collect()
    }

    #[test]
    fn solid_wallpaper_tiles_keep_no_pixel_heap() {
        let s = surface(300, 200, |_, _| [12, 34, 56, 255]);
        let t = CleanTile::capture(&s, 300, 128, 0, 128, 128);
        assert_eq!(t.px, TilePx::Solid([12, 34, 56, 255]));
        assert_eq!(t.heap_bytes(), 0, "a solid 128×128 tile used to cost 64 KiB");
        assert_eq!(read_all(&t), rect(&s, 300, 128, 0, 128, 128));
    }

    #[test]
    fn opaque_picture_tiles_are_rgb24_and_bit_exact() {
        let s = surface(256, 160, |x, y| [(x * 7) as u8, (y * 3) as u8, (x ^ y) as u8, 255]);
        let t = CleanTile::capture(&s, 256, 128, 32, 128, 128);
        assert!(matches!(t.px, TilePx::Bgr(_)));
        assert_eq!(t.heap_bytes(), 128 * 128 * 3, "3/4 of the old BGRA tile");
        assert_eq!(read_all(&t), rect(&s, 256, 128, 32, 128, 128));
    }

    #[test]
    fn non_opaque_pixels_keep_exact_bgra() {
        let s = surface(64, 64, |x, y| [x as u8, y as u8, 9, if x == 5 && y == 7 { 0 } else { 255 }]);
        let t = CleanTile::capture(&s, 64, 0, 0, 64, 64);
        assert!(matches!(t.px, TilePx::Bgra(_)));
        assert_eq!(read_all(&t), s);
    }

    #[test]
    fn edge_tiles_and_partial_spans_round_trip() {
        // A 50×30 edge tile at (100, 90) of a 150×120 surface, read back in odd spans.
        let s = surface(150, 120, |x, y| [x as u8, y as u8, (x + y) as u8, 255]);
        let t = CleanTile::capture(&s, 150, 100, 90, 50, 30);
        assert_eq!((t.width(), t.height()), (50, 30));
        let mut span = vec![0u8; 13 * 4];
        t.read_span(17, 21, &mut span);
        assert_eq!(span, s[at(150, 121, 107)..at(150, 134, 107)]);
    }

    #[test]
    fn writes_widen_solid_then_opaque_and_stay_exact() {
        let s = surface(16, 16, |_, _| [1, 2, 3, 255]);
        let mut t = CleanTile::capture(&s, 16, 0, 0, 16, 16);
        // The same colour: still solid.
        t.write_span(3, 2, &[1, 2, 3, 255].repeat(4));
        assert_eq!(t.px, TilePx::Solid([1, 2, 3, 255]));
        // A different opaque colour: RGB24.
        let mut expect = s.clone();
        let red = [0u8, 0, 255, 255].repeat(5);
        t.write_span(4, 6, &red);
        expect[at(16, 6, 4)..at(16, 11, 4)].copy_from_slice(&red);
        assert!(matches!(t.px, TilePx::Bgr(_)));
        assert_eq!(read_all(&t), expect);
        // A non-opaque pixel: exact BGRA, nothing lost on the way.
        let ghost = [9u8, 9, 9, 128];
        t.write_span(15, 15, &ghost);
        expect[at(16, 15, 15)..at(16, 16, 15)].copy_from_slice(&ghost);
        assert!(matches!(t.px, TilePx::Bgra(_)));
        assert_eq!(read_all(&t), expect);
    }

    #[test]
    fn a_4k_icon_column_on_a_solid_wallpaper_costs_nothing() {
        // 30 × 17 tiles of 128 px cover a 3840×2160 desktop: the old cache kept 64 KiB per tile.
        let s = surface(3840, 256, |_, _| [0, 0, 0, 255]);
        let bytes: usize = (0..30)
            .map(|tx| CleanTile::capture(&s, 3840, tx * 128, 0, 128, 128).heap_bytes())
            .sum();
        assert_eq!(bytes, 0);
    }
}
