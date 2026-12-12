//! Edge-snapped geometry for fractional scales (125 %, 150 %, 175 %).
//!
//! Rectangles are laid out in logical pixels and turned into physical ones by rounding each
//! *edge*, never the width on its own: two rectangles that touch in logical space then touch in
//! physical space too, with no 1-px seam or overlap, and borders stay uniform.

/// Physical `[x, y, w, h]` of the logical rectangle `lx, ly, lw, lh` at scale `s`.
pub fn snap_rect(lx: f32, ly: f32, lw: f32, lh: f32, s: f32) -> [i32; 4] {
    let x0 = (lx * s).round() as i32;
    let x1 = ((lx + lw) * s).round() as i32;
    let y0 = (ly * s).round() as i32;
    let y1 = ((ly + lh) * s).round() as i32;
    [x0, y0, (x1 - x0).max(0), (y1 - y0).max(0)]
}

/// Physical position of a logical coordinate.
pub fn snap(l: f32, s: f32) -> i32 {
    (l * s).round() as i32
}

/// Physical border width: at least one pixel, the same on every side.
pub fn snap_border(b: f32, s: f32) -> i32 {
    ((b * s).round() as i32).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbours_never_leave_a_seam() {
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let mut x = 0.0;
            let mut last_end = 0;
            for w in [7.0, 13.5, 22.0, 3.25, 8.0] {
                let r = snap_rect(x, 0.0, w, 10.0, s);
                assert_eq!(r[0], last_end, "scale {s}");
                last_end = r[0] + r[2];
                x += w;
            }
            assert_eq!(last_end, snap(x, s));
        }
    }

    #[test]
    fn borders_are_uniform_and_visible() {
        assert_eq!(snap_border(1.0, 1.25), 1);
        assert_eq!(snap_border(1.0, 1.75), 2);
        assert_eq!(snap_border(0.2, 1.0), 1);
        assert_eq!(snap_border(1.0, 2.0), 2);
    }
}
