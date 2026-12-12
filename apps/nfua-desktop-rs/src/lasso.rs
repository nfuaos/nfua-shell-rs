//! The rubber band on a still desktop: each motion repaints only what it changed.
//!
//! [`LassoLayer`] keeps the desktop without the band, in tiles taken the first time the band or a
//! toggled icon reaches them. A frame touches the ring between the old and the new band plus the icons
//! whose selection flipped; the inside of the band, possibly most of a 4K screen, stays as it is.

use std::collections::HashSet;

use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{TextEngine, TextMode};

use crate::icons::{blend_fill, BAND_EDGE, BAND_FILL};
use crate::{draw_desktop_base_icons, CleanTileCache, DesktopState};

/// Half-open rectangle in device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PxRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl PxRect {
    pub fn sized(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x0: x, y0: y, x1: x + w, y1: y + h }
    }

    pub fn is_empty(self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    pub fn intersect(self, o: Self) -> Self {
        Self { x0: self.x0.max(o.x0), y0: self.y0.max(o.y0), x1: self.x1.min(o.x1), y1: self.y1.min(o.y1) }
    }

    pub fn union(self, o: Self) -> Self {
        Self { x0: self.x0.min(o.x0), y0: self.y0.min(o.y0), x1: self.x1.max(o.x1), y1: self.y1.max(o.y1) }
    }

    pub fn clip(self, w: i32, h: i32) -> Self {
        self.intersect(Self::sized(0, 0, w, h))
    }

    fn inset(self, by: i32) -> Self {
        Self { x0: self.x0 + by, y0: self.y0 + by, x1: self.x1 - by, y1: self.y1 - by }
    }

    /// What is left of `self` around `hole`, which must lie inside it.
    fn around(self, hole: Self) -> impl Iterator<Item = Self> {
        [
            Self { y1: hole.y0, ..self },
            Self { y0: hole.y1, ..self },
            Self { x1: hole.x0, y0: hole.y0, y1: hole.y1, ..self },
            Self { x0: hole.x1, y0: hole.y0, y1: hole.y1, ..self },
        ]
        .into_iter()
        .filter(|r| !r.is_empty())
    }
}

/// Draw the part of `band` inside `clip`; `edge` is the width of its border.
pub fn draw_band(surface: &mut ShmSurface, band: PxRect, edge: i32, clip: PxRect) {
    let part = band.intersect(clip);
    if part.is_empty() {
        return;
    }
    let (w, h) = (part.x1 - part.x0, part.y1 - part.y0);
    blend_fill(surface, part.x0, part.y0, w, h, BAND_FILL.0, BAND_FILL.1);
    let inside = band.inset(edge);
    let border = if inside.is_empty() { vec![band] } else { band.around(inside).collect() };
    for r in border {
        let r = r.intersect(clip);
        if !r.is_empty() {
            surface.fill_rect(r.x0, r.y0, r.x1 - r.x0, r.y1 - r.y0, BAND_EDGE);
        }
    }
}

/// Every pixel that differs between two bands, as few rectangles inside their union.
pub fn band_dirty(old: Option<PxRect>, new: Option<PxRect>, edge: i32) -> Vec<PxRect> {
    match (old, new) {
        (Some(a), Some(b)) if a == b => Vec::new(),
        (Some(a), Some(b)) => {
            let same = a.inset(edge).intersect(b.inset(edge));
            if same.is_empty() { vec![a, b] } else { a.union(b).around(same).collect() }
        }
        (a, b) => a.into_iter().chain(b).collect(),
    }
}

/// Items whose selection differs between two frames.
pub fn toggled(old: &HashSet<String>, new: &HashSet<String>) -> Vec<String> {
    old.symmetric_difference(new).cloned().collect()
}

pub struct LassoLayer {
    /// The desktop without the band.
    base: CleanTileCache,
    shown: Option<PxRect>,
    selected: HashSet<String>,
    valid: bool,
    dirty: Vec<PxRect>,
}

impl LassoLayer {
    pub fn new() -> Self {
        Self {
            base: CleanTileCache::new(),
            shown: None,
            selected: HashSet::new(),
            valid: false,
            dirty: Vec::new(),
        }
    }

    /// What the last [`Self::advance`] changed on the surface.
    pub fn dirty(&self) -> &[PxRect] {
        &self.dirty
    }

    /// Start over from a surface that was just painted whole, without the band, and put the band on it.
    /// `still`: the wallpaper does not move, so the next frames may build on this one.
    pub fn restart(&mut self, surface: &mut ShmSurface, st: &DesktopState, still: bool) {
        self.base.clear();
        self.valid = still && st.lasso.is_some();
        self.selected = if self.valid { st.selected.clone() } else { HashSet::new() };
        self.shown = st.lasso_px();
        if let Some(r) = self.shown {
            if self.valid {
                self.base.mark_rect(surface, r.x0, r.y0, r.x1, r.y1);
            }
            draw_band(surface, r, st.band_px(), r);
        }
    }

    /// Bring the surface from the last shown band and selection to the present ones. `false`: there is
    /// nothing to build on, paint the desktop whole. `wallpaper` learns every tile that gets painted.
    pub fn advance(
        &mut self,
        surface: &mut ShmSurface,
        st: &mut DesktopState,
        eng: &mut Option<TextEngine>,
        icon_loader: &mut IconLoader,
        shell_text_mode: TextMode,
        wallpaper: &mut CleanTileCache,
    ) -> bool {
        self.dirty.clear();
        if !self.valid || st.kbd_focus {
            return false;
        }
        let edge = st.band_px();
        let band = st.lasso_px();
        if let Some(r) = band {
            // Tiles seen for the first time: nothing was ever painted there but what they should keep.
            wallpaper.mark_rect(surface, r.x0, r.y0, r.x1, r.y1);
            self.base.mark_rect(surface, r.x0, r.y0, r.x1, r.y1);
        }
        self.dirty = band_dirty(self.shown, band, edge);
        let mut compose = self.dirty.clone();

        let flipped = if st.cfg.show_icons { toggled(&self.selected, &st.selected) } else { Vec::new() };
        if !flipped.is_empty() {
            if let Some(e) = eng.as_mut() {
                e.set_mode(st.label_mode());
            }
            let spots: Vec<PxRect> = flipped
                .iter()
                .map(|id| st.ink_rect(id, true, eng.as_mut()).union(st.ink_rect(id, false, eng.as_mut())))
                .collect();
            // Labels can reach into other cells: repaint every item that touches a spot, keep the spots.
            let mut near = HashSet::new();
            let mut near_rects = Vec::new();
            for id in st.live_order() {
                let r = st.ink_rect(&id, st.selected.contains(&id), eng.as_mut());
                if spots.iter().any(|s| !s.intersect(r).is_empty()) {
                    self.base.mark_rect(surface, r.x0, r.y0, r.x1, r.y1);
                    near_rects.push(r);
                    near.insert(id);
                }
            }
            for r in &spots {
                self.base.mark_rect(surface, r.x0, r.y0, r.x1, r.y1);
            }
            for &r in &spots {
                wallpaper.restore_rect(surface, r);
            }
            draw_desktop_base_icons(surface, st, eng, icon_loader, shell_text_mode, true, Some(&near));
            for &r in &spots {
                self.base.update_rect(surface, r);
            }
            compose.extend(near_rects);
            compose.extend(&spots);
            self.dirty.extend(spots);
            self.selected.clone_from(&st.selected);
        }

        for r in compose {
            self.base.restore_rect(surface, r);
            if let Some(b) = band {
                draw_band(surface, b, edge, r);
            }
        }
        self.shown = band;
        if st.lasso.is_none() {
            self.valid = false;
            self.base.clear();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::Instant;

    fn px(x0: i32, y0: i32, x1: i32, y1: i32) -> PxRect {
        PxRect { x0, y0, x1, y1 }
    }

    fn area(rects: &[PxRect]) -> i64 {
        rects.iter().map(|r| i64::from(r.x1 - r.x0) * i64::from(r.y1 - r.y0)).sum()
    }

    /// What one pixel shows: 0 desktop, 1 fill, 2 border.
    fn look(band: PxRect, edge: i32, x: i32, y: i32) -> u8 {
        let has = |r: PxRect| x >= r.x0 && x < r.x1 && y >= r.y0 && y < r.y1;
        u8::from(has(band)) + u8::from(has(band) && !has(band.inset(edge)))
    }

    #[test]
    fn dirty_rects_cover_every_changed_pixel_and_stay_in_the_union() {
        let old = px(20, 20, 60, 50);
        for new in [
            px(20, 20, 70, 58), // grows
            px(20, 20, 45, 33), // shrinks
            px(20, 20, 75, 30), // wider and lower
            px(5, 4, 20, 20),   // flips over the anchor
            px(20, 20, 61, 50), // one pixel
            px(20, 20, 22, 21), // thinner than its border
        ] {
            let union = old.union(new);
            let dirty = band_dirty(Some(old), Some(new), 2);
            assert!(dirty.iter().all(|r| !r.is_empty() && r.intersect(union) == *r), "{new:?}");
            for y in 0..64 {
                for x in 0..80 {
                    if look(old, 2, x, y) != look(new, 2, x, y) {
                        let hit = dirty.iter().any(|r| x >= r.x0 && x < r.x1 && y >= r.y0 && y < r.y1);
                        assert!(hit, "{new:?}: pixel {x},{y} changed outside {dirty:?}");
                    }
                }
            }
        }
        assert!(band_dirty(Some(old), Some(old), 2).is_empty());
        assert!(band_dirty(None, None, 2).is_empty());
        assert_eq!(band_dirty(None, Some(old), 2), [old], "first frame");
        assert_eq!(band_dirty(Some(old), None, 2), [old], "released");
        // A band over most of a 4K screen that moved 20 pixels costs a thin ring.
        let big = band_dirty(Some(px(10, 10, 3700, 2000)), Some(px(10, 10, 3720, 2020)), 2);
        assert!(area(&big) < 3840 * 2160 / 50, "{}", area(&big));
    }

    #[test]
    fn only_flipped_items_are_repainted() {
        let set = |ids: &[&str]| ids.iter().map(|s| (*s).to_string()).collect::<HashSet<_>>();
        let mut t = toggled(&set(&["a", "b"]), &set(&["b", "c"]));
        t.sort();
        assert_eq!(t, ["a", "c"]);
        assert!(toggled(&set(&["a"]), &set(&["a"])).is_empty());
    }

    struct Desk {
        dir: PathBuf,
        st: DesktopState,
        eng: Option<TextEngine>,
        icons: IconLoader,
        surf: ShmSurface,
        wallpaper: CleanTileCache,
        layer: LassoLayer,
    }

    impl Desk {
        fn new(name: &str, items: usize, w: u32, h: u32) -> Self {
            let dir = std::env::temp_dir().join(format!("nfua-desktop-lasso-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            for i in 0..items {
                let name = ["A long file name that wraps", "WWWWjjjjWWWWWWWWjjjjWWWW", "b"][i % 3];
                fs::write(dir.join(format!("{i:03}-{name}.txt")), "x").unwrap();
            }
            let mut st = crate::tests::make_test_desktop_state(&dir);
            (st.cfg.show_icons, st.cfg.thumbnails) = (true, false);
            (st.cw, st.ch, st.icon_top) = (76.0, 101.0, 3.5);
            st.cfg.icon_size = 48;
            (st.area.w, st.area.h) = (f64::from(w) / 2.0, f64::from(h) / 2.0);
            let (cols, rows) = ((st.area.w / st.cw) as i32, (st.area.h / st.ch) as i32);
            st.layout = st.store.layout("lasso-test", cols, rows);
            st.rescan();
            let mut surf = ShmSurface::new_offscreen(w, h);
            for (i, p) in surf.pixels_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
                p.copy_from_slice(&[(i % 251) as u8, (i / 977 % 241) as u8, 90, 255]);
            }
            let mut d = Self {
                dir,
                st,
                eng: TextEngine::new(None),
                icons: IconLoader::new(),
                surf,
                wallpaper: CleanTileCache::new(),
                layer: LassoLayer::new(),
            };
            d.full();
            d
        }

        /// The daemon's full redraw on a still wallpaper.
        fn full(&mut self) {
            self.wallpaper.restore_dirty(&mut self.surf);
            self.wallpaper.mark_overlay_regions(&self.surf, &mut self.st, &mut self.eng);
            let band = self.st.lasso.take();
            let (st, eng, icons) = (&mut self.st, &mut self.eng, &mut self.icons);
            crate::draw_desktop_overlay(&mut self.surf, st, eng, icons, TextMode::HardPixel);
            self.st.lasso = band;
            self.layer.restart(&mut self.surf, &self.st, true);
        }

        fn fast(&mut self) -> bool {
            let (st, eng, icons) = (&mut self.st, &mut self.eng, &mut self.icons);
            self.layer.advance(&mut self.surf, st, eng, icons, TextMode::HardPixel, &mut self.wallpaper)
        }
    }

    impl Drop for Desk {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn partial_frames_equal_full_redraws_pixel_for_pixel() {
        let mut d = Desk::new("equal", 30, 1200, 1000);
        assert!(!d.fast(), "nothing to build on before a band");
        d.st.lasso = Some((590.0, 480.0, 590.0, 480.0));
        d.full();
        let mut flips = 0;
        // Out over the icons, back, across the anchor and with Ctrl, which toggles.
        for (x, y, ctrl) in [
            (560.0, 450.0, false),
            (300.0, 260.0, false),
            (40.0, 20.0, false),
            (120.0, 130.0, false),
            (420.0, 300.0, true),
            (598.0, 499.0, false),
            (200.0, 490.0, false),
            (200.0, 90.0, false),
        ] {
            let before = d.st.selected.clone();
            d.st.move_lasso(x, y, ctrl, d.eng.as_mut());
            flips += toggled(&before, &d.st.selected).len();
            let prev = d.surf.pixels().to_vec();
            assert!(d.fast());
            let fast = d.surf.pixels().to_vec();
            // Nothing outside the reported rectangles changed: presenting them is enough.
            for (i, (a, b)) in prev.as_chunks::<4>().0.iter().zip(fast.as_chunks::<4>().0.iter()).enumerate() {
                let (px, py) = ((i % 1200) as i32, (i / 1200) as i32);
                let told = |r: &PxRect| px >= r.x0 && px < r.x1 && py >= r.y0 && py < r.y1;
                assert!(a == b || d.layer.dirty().iter().any(told), "{px},{py} at {x},{y}");
            }
            d.full();
            assert!(d.surf.pixels() == fast, "band to {x},{y}: partial frame differs");
        }
        assert!(flips > 20, "the test must flip icons: {flips}");

        d.st.lasso = None;
        assert!(d.fast(), "release");
        let released = d.surf.pixels().to_vec();
        d.full();
        assert!(d.surf.pixels() == released);
        assert!(!d.fast(), "the layer ends with the band");
    }

    #[test]
    fn mark_overlay_regions_marks_lasso_even_when_icons_hidden() {
        let mut d = Desk::new("hidden-icons", 4, 400, 300);
        // Pure-black desktop surface with icons hidden.
        d.st.cfg.show_icons = false;
        d.wallpaper.clear();
        for p in d.surf.pixels_mut().as_chunks_mut::<4>().0.iter_mut() {
            p.copy_from_slice(&[0, 0, 0, 255]);
        }
        // Start a tiny 4x1 px rubber band at 200% scale (2.0 x 0.5 logical).
        d.st.lasso = Some((100.0, 100.0, 102.0, 100.5));
        d.full();

        // Confirm the blue BAND_EDGE pixels were actually drawn.
        let has_blue = |surf: &ShmSurface| {
            surf.pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0] != 0 || p[1] != 0 || p[2] != 0)
        };
        assert!(has_blue(&d.surf), "expected tiny 4x1 band to draw blue pixels");

        // Now cancel / release the lasso and do a full redraw: clean_tiles must restore pure black.
        d.st.lasso = None;
        d.full();
        assert!(
            !has_blue(&d.surf),
            "releasing tiny 4x1 band with icons hidden must leave zero blue pixels on #000000"
        );
    }

    #[test]
    fn tiny_4x1_band_fast_release_leaves_zero_blue_pixels_on_black() {
        let mut d = Desk::new("tiny-4x1", 0, 400, 300);
        d.st.cfg.show_icons = false;
        d.wallpaper.clear();
        for p in d.surf.pixels_mut().as_chunks_mut::<4>().0.iter_mut() {
            p.copy_from_slice(&[0, 0, 0, 255]);
        }
        d.full();

        // Draw a 4x1 device-pixel horizontal rubber-band dash (scale=2.0 -> 2.0 x 0.5 logical).
        d.st.lasso = Some((80.0, 60.0, 82.0, 60.5));
        d.full();
        let band_px = d.st.lasso_px().expect("4x1 band must be non-empty");
        assert_eq!(band_px.x1 - band_px.x0, 4);
        assert_eq!(band_px.y1 - band_px.y0, 1);

        let blue_count = |surf: &ShmSurface| {
            surf.pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[0] != 0 || p[1] != 0 || p[2] != 0)
                .count()
        };
        assert_eq!(blue_count(&d.surf), 4, "4x1 dash should paint 4 blue pixels");

        // Fast-path release (like MotionNotify !left_down or ButtonRelease).
        d.st.lasso = None;
        assert!(d.fast(), "fast path must erase the 4x1 band");
        assert_eq!(
            blue_count(&d.surf),
            0,
            "fast release of tiny 4x1 band must leave zero blue pixels"
        );

        // Subsequent full redraw must also remain pure black (no stale tile!).
        d.full();
        assert_eq!(
            blue_count(&d.surf),
            0,
            "full redraw after tiny 4x1 release must leave zero blue pixels"
        );
    }

    #[test]
    fn fast_fill_equals_the_shared_one() {
        let mut a = ShmSurface::new_offscreen(61, 40);
        for (i, p) in a.pixels_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p.copy_from_slice(&[(i * 7) as u8, (i * 13) as u8, (i * 31) as u8, 255]);
        }
        let mut b = ShmSurface::new_offscreen(61, 40);
        b.pixels_mut().copy_from_slice(a.pixels());
        for (x, y, w, h, alpha) in [(-5, -5, 30, 20, 102), (50, 30, 99, 99, 1), (3, 3, 50, 30, 254), (9, 9, 9, 9, 255), (5, 5, 0, 9, 80), (90, 0, 5, 5, 80), (0, 0, 9, 9, 0)] {
            a.blend_rect(x, y, w, h, (0, 120, 215), alpha);
            blend_fill(&mut b, x, y, w, h, (0, 120, 215), alpha);
            assert!(a.pixels() == b.pixels(), "{x},{y} {w}x{h} alpha {alpha}");
        }
    }

    /// `cargo test --release -p nfua-desktop-rs -- --ignored lasso_frame_time --nocapture`
    #[test]
    #[ignore = "timing, run by hand in release mode"]
    fn lasso_frame_time_at_4k() {
        let mut d = Desk::new("time", 200, 3840, 2160);
        d.st.lasso = Some((1900.0, 1060.0, 1900.0, 1060.0));
        d.full();
        let mut ms = Vec::new();
        for i in 1..=180 {
            d.st.move_lasso(1900.0 - f64::from(i) * 10.0, 1060.0 - f64::from(i) * 5.5, false, d.eng.as_mut());
            let t = Instant::now();
            assert!(d.fast());
            ms.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        let t = Instant::now();
        d.full();
        let full = t.elapsed().as_secs_f64() * 1000.0;
        ms.sort_by(f64::total_cmp);
        println!("partial: median {:.2} ms, p95 {:.2} ms, max {:.2} ms; full {full:.2} ms", ms[90], ms[171], ms[179]);
    }
}
