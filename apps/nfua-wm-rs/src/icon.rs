//! Client icons (`_NET_WM_ICON`) scaled once to the title bar size.

use crate::ewmh::Ewmh;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, Window};

/// Larger images are ignored: no icon needs them and the size comes from the client.
const MAX_SIDE: u32 = 1024;
/// Most image headers looked at per window.
const MAX_IMAGES: usize = 16;

/// Square BGRA picture with straight alpha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Icon {
    pub side: u32,
    pub bgra: Vec<u8>,
}

impl Icon {
    /// Scale `w` x `h` ARGB words into a `side` x `side` box, keeping the aspect ratio.
    ///
    /// Exact area average on premultiplied colour: no dark fringes, and thin lines survive.
    pub fn from_argb(w: u32, h: u32, argb: &[u32], side: u32) -> Option<Self> {
        let usable = w > 0 && h > 0 && w <= MAX_SIDE && h <= MAX_SIDE && side > 0;
        if !usable || argb.len() < (w * h) as usize {
            return None;
        }
        let long = w.max(h);
        let (dw, dh) = ((side * w / long).max(1), (side * h / long).max(1));
        let (ox, oy) = ((side - dw) / 2, (side - dh) / 2);
        let mut bgra = vec![0u8; (side * side * 4) as usize];
        let mut any = false;
        for dy in 0..dh {
            for dx in 0..dw {
                let mut sum = [0f64; 4]; // premultiplied b, g, r and alpha
                let mut area = 0f64;
                for (sy, wy) in cover(dy, dh, h) {
                    for (sx, wx) in cover(dx, dw, w) {
                        let p = argb[(sy * w + sx) as usize];
                        let weight = wx * wy;
                        let a = weight * f64::from(p >> 24);
                        for (i, s) in sum[..3].iter_mut().enumerate() {
                            *s += a * f64::from((p >> (8 * i)) & 0xff);
                        }
                        sum[3] += a;
                        area += weight;
                    }
                }
                if sum[3] <= 0.0 {
                    continue;
                }
                let at = (((oy + dy) * side + ox + dx) * 4) as usize;
                for i in 0..3 {
                    bgra[at + i] = (sum[i] / sum[3]).round() as u8;
                }
                bgra[at + 3] = (sum[3] / area).round() as u8;
                any = true;
            }
        }
        any.then_some(Self { side, bgra })
    }
}

/// Source cells under destination cell `d` of `dst`, with their covered fraction.
fn cover(d: u32, dst: u32, src: u32) -> impl Iterator<Item = (u32, f64)> {
    let k = f64::from(src) / f64::from(dst);
    let (a, b) = (f64::from(d) * k, f64::from(d + 1) * k);
    (a as u32..src.min(b.ceil() as u32)).filter_map(move |s| {
        let part = b.min(f64::from(s + 1)) - a.max(f64::from(s));
        (part > 1e-9).then_some((s, part))
    })
}

/// Best source for a `side` px icon: the smallest one that is large enough, else the largest.
pub fn pick(sizes: &[(u32, u32)], side: u32) -> Option<usize> {
    let long = |i: usize| sizes[i].0.max(sizes[i].1);
    (0..sizes.len())
        .filter(|&i| long(i) >= side)
        .min_by_key(|&i| long(i))
        .or_else(|| (0..sizes.len()).max_by_key(|&i| long(i)))
}

impl Ewmh {
    /// The client's own icon at `side` px. Only the headers and the chosen image are transferred.
    pub fn read_icon(&self, win: Window, side: u32) -> Option<Icon> {
        let part = |at: u32, n: u32| {
            let r = self.conn.get_property(false, win, self.atoms._NET_WM_ICON, AtomEnum::CARDINAL, at, n);
            let r = r.ok()?.reply().ok()?;
            let words: Vec<u32> = r.value32()?.collect();
            (words.len() == n as usize).then_some(words)
        };
        let (mut sizes, mut starts, mut at) = (Vec::new(), Vec::new(), 0u32);
        while sizes.len() < MAX_IMAGES {
            let Some(head) = part(at, 2) else { break };
            let (w, h) = (head[0], head[1]);
            if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE {
                break;
            }
            sizes.push((w, h));
            starts.push(at + 2);
            at += 2 + w * h;
        }
        let i = pick(&sizes, side)?;
        let (w, h) = sizes[i];
        Icon::from_argb(w, h, &part(starts[i], w * h)?, side)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(i: &Icon, x: u32, y: u32) -> [u8; 4] {
        let o = ((y * i.side + x) * 4) as usize;
        i.bgra[o..o + 4].try_into().unwrap()
    }

    #[test]
    fn best_size_wins() {
        assert_eq!(pick(&[(256, 256), (16, 16), (48, 48), (32, 32)], 32), Some(3));
        assert_eq!(pick(&[(16, 16), (24, 24)], 32), Some(1));
        assert_eq!(pick(&[(256, 256), (48, 48)], 32), Some(1));
        assert_eq!(pick(&[], 32), None);
    }

    #[test]
    fn same_size_is_copied_exactly() {
        let src: Vec<u32> = (0..16).map(|i| 0xff00_0000 | (i * 0x0a0b0c)).collect();
        let icon = Icon::from_argb(4, 4, &src, 4).unwrap();
        for (i, p) in src.iter().enumerate() {
            assert_eq!(at(&icon, i as u32 % 4, i as u32 / 4), p.to_le_bytes());
        }
    }

    #[test]
    fn scaling_averages_without_dark_fringes() {
        // Opaque white beside fully transparent black: the mix stays white, only its alpha drops.
        let icon = Icon::from_argb(2, 2, &[0xffff_ffff, 0, 0xffff_ffff, 0], 1).unwrap();
        assert_eq!(at(&icon, 0, 0), [255, 255, 255, 128]);
        // Fractional downscale keeps a flat colour flat.
        let icon = Icon::from_argb(48, 48, &[0xff12_3456; 48 * 48], 32).unwrap();
        assert!(icon.bgra.chunks(4).all(|p| p == [0x56, 0x34, 0x12, 0xff]));
        // Wide pictures are centred, not stretched.
        let icon = Icon::from_argb(4, 2, &[0xffff_0000; 8], 4).unwrap();
        assert_eq!((at(&icon, 0, 0)[3], at(&icon, 0, 1)[3], at(&icon, 0, 3)[3]), (0, 255, 0));
    }

    #[test]
    fn hostile_sizes_are_refused() {
        assert!(Icon::from_argb(0, 4, &[], 16).is_none());
        assert!(Icon::from_argb(70_000, 70_000, &[0; 4], 16).is_none());
        assert!(Icon::from_argb(4, 4, &[0xff00_0000; 15], 16).is_none());
        assert!(Icon::from_argb(2, 2, &[0; 4], 16).is_none(), "nothing visible");
    }
}
