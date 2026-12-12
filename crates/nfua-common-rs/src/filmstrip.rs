//! Widescreen filmstrip video previews shared by the desktop and Explorer icon views.
//!
//! A video preview is a wide 16:9 frame between two narrow, crisp sprocket bars, sized to the
//! full width of the icon cell (minus a hair of padding) and vertically centered in the icon
//! area. Earlier previews were center-cropped to a square the size of the icon, which cut a
//! 16:9 frame down to its middle and left wide empty margins left and right of it.
//!
//! The strip height is derived from its width alone, so a single number (the strip width)
//! identifies a preview size in caches and thumbnail requests.

use crate::icon_loader::IconPixmap;

/// Width : height of the video frame inside the strip (4:3 fills both full cell width and
/// full icon height — e.g. 128x96 inside a 146x96 strip on a 152x96 200% desktop cell — with
/// only a light horizontal crop on 16:9 videos and zero wasted top/bottom space).
pub const FRAME_ASPECT_W: u32 = 4;
pub const FRAME_ASPECT_H: u32 = 3;

/// Smallest strip width that still gets sprocket bars and a recognisable frame.
pub const MIN_STRIP_W: u32 = 24;
/// Largest strip width ever generated (matches the thumbnail decoders' upper limit).
pub const MAX_STRIP_W: u32 = 512;

/// Sprocket bar color (opaque, near black) and sprocket hole color.
pub const BAR_RGB: (u8, u8, u8) = (22, 24, 28);
pub const HOLE_RGB: (u8, u8, u8) = (225, 228, 234);

/// Pixel geometry of one filmstrip preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilmstripGeom {
    /// Total strip size in physical px (frame plus both bars).
    pub w: u32,
    pub h: u32,
    /// Width of each sprocket bar (left and right).
    pub bar_w: u32,
    /// Video frame size between the bars.
    pub frame_w: u32,
}

/// Sprocket bar width for a strip `w` px wide: narrow (about 6 %), never thinner than 3 px.
pub fn bar_width_for(w: u32) -> u32 {
    ((w * 6 + 50) / 100).clamp(3, 16)
}

/// Geometry of a strip exactly `w` px wide (clamped to `MIN_STRIP_W..=MAX_STRIP_W`).
pub fn geometry_for_width(w: u32) -> FilmstripGeom {
    let w = w.clamp(MIN_STRIP_W, MAX_STRIP_W);
    let bar_w = bar_width_for(w);
    let frame_w = w - 2 * bar_w;
    let h = ((frame_w * FRAME_ASPECT_H + FRAME_ASPECT_W / 2) / FRAME_ASPECT_W).max(1);
    FilmstripGeom { w, h, bar_w, frame_w }
}

/// Widest strip that fits `avail_w` x `max_h` px (the icon cell width minus padding, and the
/// icon area height). Wide cells use their whole width; a short icon area narrows the strip just
/// enough to keep the 16:9 frame inside it.
pub fn geometry_fitting(avail_w: u32, max_h: u32) -> FilmstripGeom {
    let mut w = avail_w.clamp(MIN_STRIP_W, MAX_STRIP_W);
    loop {
        let g = geometry_for_width(w);
        if g.h <= max_h || w <= MIN_STRIP_W {
            return g;
        }
        w -= 1;
    }
}

/// Horizontal padding (each side) between the strip and the icon cell edge: 1.5 logical px,
/// at least 2 physical px (3 px at 200 %).
pub fn cell_pad_px(scale: f32) -> u32 {
    ((1.5 * scale).round() as u32).max(2)
}

/// Strip width for an icon cell `cell_w_px` wide with an icon area `icon_h_px` tall.
pub fn strip_width_for_cell(cell_w_px: u32, icon_h_px: u32, scale: f32) -> u32 {
    let avail = cell_w_px.saturating_sub(2 * cell_pad_px(scale));
    geometry_fitting(avail, icon_h_px).w
}

/// ffmpeg filter producing the video frame of `g`: aspect-fill to the 16:9 frame, then a
/// center crop (16:9 sources pass uncropped; 4:3 or ultrawide lose only their overhang).
pub fn ffmpeg_frame_vf(g: &FilmstripGeom) -> String {
    let (fw, fh) = (g.frame_w, g.h);
    format!("scale={fw}:{fh}:force_original_aspect_ratio=increase,crop={fw}:{fh}:(iw-{fw})/2:(ih-{fh})/2")
}

/// Sprocket hole layout inside one bar: `(inset_x, hole_w, hole_h, step, first_y)`.
fn hole_layout(g: &FilmstripGeom) -> (u32, u32, u32, u32, u32) {
    let inset = (g.bar_w / 4).max(1);
    let hole_w = g.bar_w.saturating_sub(2 * inset).max(1);
    let hole_h = (hole_w * 3 / 4).max(1);
    let step = (hole_h * 2 + 1).max(3);
    let n = (g.h / step).max(1);
    // Center the column of holes vertically so both ends look the same.
    let used = n * step - (step - hole_h);
    let first_y = g.h.saturating_sub(used) / 2;
    (inset, hole_w, hole_h, step, first_y)
}

/// Whether pixel `(x, y)` of a bar (x counted from the strip's outer edge) is a sprocket hole.
fn is_hole(g: &FilmstripGeom, x: u32, y: u32) -> bool {
    let (inset, hole_w, hole_h, step, first_y) = hole_layout(g);
    if x < inset || x >= inset + hole_w || y < first_y {
        return false;
    }
    (y - first_y) % step < hole_h
}

/// Compose the strip: the video `frame` (any size; aspect-filled and center-cropped to the
/// frame area) between two opaque sprocket bars. Returns a `g.w` x `g.h` pixmap.
pub fn compose(frame: &IconPixmap, g: &FilmstripGeom) -> IconPixmap {
    let (w, h) = (g.w as usize, g.h as usize);
    let mut rgba = vec![0u8; w * h * 4];
    let fw = g.frame_w as usize;
    let fx0 = g.bar_w as usize;
    let src_ok = frame.w > 0 && frame.h > 0 && frame.rgba.len() >= frame.w as usize * frame.h as usize * 4;

    // Aspect-fill mapping from frame area to source (nearest sample; the decoder already
    // delivers the frame at exactly frame_w x h, so this is a 1:1 copy in practice).
    let (sw, sh) = (frame.w as f64, frame.h as f64);
    let s = if src_ok { (fw as f64 / sw).max(h as f64 / sh) } else { 1.0 };
    let (ox, oy) = ((sw * s - fw as f64) / 2.0, (sh * s - h as f64) / 2.0);

    for y in 0..h {
        for x in 0..w {
            let o = (y * w + x) * 4;
            let px = if x < fx0 || x >= fx0 + fw {
                let bx = if x < fx0 { x } else { w - 1 - x } as u32;
                let (r, gg, b) = if is_hole(g, bx, y as u32) { HOLE_RGB } else { BAR_RGB };
                [r, gg, b, 255]
            } else if src_ok {
                let sx = (((x - fx0) as f64 + 0.5 + ox) / s).floor().clamp(0.0, sw - 1.0) as usize;
                let sy = ((y as f64 + 0.5 + oy) / s).floor().clamp(0.0, sh - 1.0) as usize;
                let so = (sy * frame.w as usize + sx) * 4;
                // Video frames are opaque; never let a stray alpha punch through the preview.
                [frame.rgba[so], frame.rgba[so + 1], frame.rgba[so + 2], 255]
            } else {
                [0, 0, 0, 255]
            };
            rgba[o..o + 4].copy_from_slice(&px);
        }
    }
    IconPixmap { w: g.w, h: g.h, rgba }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, rgb: (u8, u8, u8)) -> IconPixmap {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            rgba.extend_from_slice(&[rgb.0, rgb.1, rgb.2, 255]);
        }
        IconPixmap { w, h, rgba }
    }

    fn at(p: &IconPixmap, x: u32, y: u32) -> [u8; 4] {
        let o = ((y * p.w + x) * 4) as usize;
        [p.rgba[o], p.rgba[o + 1], p.rgba[o + 2], p.rgba[o + 3]]
    }

    #[test]
    fn frame_is_full_height_4_3() {
        for w in [48u32, 70, 96, 140, 152, 200, 300, 512] {
            let g = geometry_for_width(w);
            assert_eq!(g.w, w);
            assert_eq!(g.frame_w + 2 * g.bar_w, g.w);
            let ratio = g.frame_w as f64 / g.h as f64;
            assert!((ratio - 4.0 / 3.0).abs() < 0.06, "w={w}: frame {}x{} ratio {ratio}", g.frame_w, g.h);
            assert!(g.h < g.w, "strip must be landscape");
        }
    }

    #[test]
    fn sprocket_bars_stay_narrow() {
        for w in [48u32, 96, 152, 300, 512] {
            let g = geometry_for_width(w);
            assert!(g.bar_w >= 3);
            assert!(g.bar_w * 100 <= g.w * 8, "w={w}: bar {} too wide", g.bar_w);
            // The video frame fills almost the entire width.
            assert!(g.frame_w * 100 >= g.w * 84, "w={w}: frame {} too narrow", g.frame_w);
        }
    }

    #[test]
    fn desktop_cell_at_200_percent_uses_full_width() {
        // 76 logical px cell, 48 logical px icon, 200 % HiDPI.
        let (cell, icon, scale) = (152u32, 96u32, 2.0f32);
        let w = strip_width_for_cell(cell, icon, scale);
        assert_eq!(cell_pad_px(scale), 3);
        assert_eq!(w, cell - 6, "strip spans the cell minus 3 px each side");
        let g = geometry_for_width(w);
        assert_eq!(g.h, icon, "uses 100% of vertical icon height at 200%");
        assert!(w > icon, "wider than the old square preview");
    }

    #[test]
    fn short_icon_area_narrows_strip_to_fit() {
        let g = geometry_fitting(400, 90);
        assert!(g.h <= 90);
        assert!(g.h >= 86, "uses nearly all of the available height");
        assert!(g.w < 400);
    }

    #[test]
    fn compose_fills_frame_and_draws_crisp_bars() {
        let g = geometry_for_width(146);
        let frame = solid(g.frame_w, g.h, (10, 200, 30));
        let p = compose(&frame, &g);
        assert_eq!((p.w, p.h), (g.w, g.h));
        // Every pixel is opaque: no see-through letterbox anywhere.
        assert!(p.rgba.as_chunks::<4>().0.iter().all(|c| c[3] == 255));
        // Outer columns are bar color (top-left corner is above the first hole).
        assert_eq!(at(&p, 0, 0), [22, 24, 28, 255]);
        assert_eq!(at(&p, g.w - 1, 0), [22, 24, 28, 255]);
        // Frame spans from just after the left bar to just before the right bar, top to bottom.
        for (x, y) in [(g.bar_w, 0), (g.w - g.bar_w - 1, 0), (g.w / 2, g.h / 2), (g.bar_w, g.h - 1)] {
            assert_eq!(at(&p, x, y), [10, 200, 30, 255], "frame pixel at {x},{y}");
        }
        // Holes exist on both bars, mirrored.
        let holes_l = (0..g.h).filter(|&y| at(&p, g.bar_w / 2, y)[0] == HOLE_RGB.0).count();
        let holes_r = (0..g.h).filter(|&y| at(&p, g.w - 1 - g.bar_w / 2, y)[0] == HOLE_RGB.0).count();
        assert!(holes_l > 0);
        assert_eq!(holes_l, holes_r);
    }

    #[test]
    fn compose_aspect_fills_a_square_source() {
        // A 4:3-ish or square source is center-cropped, never letterboxed.
        let g = geometry_for_width(100);
        let mut src = solid(60, 60, (200, 0, 0));
        // Mark the middle band blue; the crop keeps the middle.
        for y in 20..40 {
            for x in 0..60 {
                let o = ((y * 60 + x) * 4) as usize;
                src.rgba[o..o + 3].copy_from_slice(&[0, 0, 220]);
            }
        }
        let p = compose(&src, &g);
        assert_eq!(at(&p, g.w / 2, g.h / 2), [0, 0, 220, 255]);
        assert!(p.rgba.as_chunks::<4>().0.iter().all(|c| c[3] == 255));
    }

    #[test]
    fn ffmpeg_filter_targets_frame_area() {
        let g = geometry_for_width(146);
        let vf = ffmpeg_frame_vf(&g);
        assert!(vf.starts_with(&format!("scale={}:{}:force_original_aspect_ratio=increase", g.frame_w, g.h)));
        assert!(vf.contains(&format!("crop={}:{}", g.frame_w, g.h)));
    }
}
