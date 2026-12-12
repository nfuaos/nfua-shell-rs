//! Pure layout math for the settings window (unit-tested without an X server): responsive
//! stage height, tab bar, scrollable tab body, work-area bounded size hints and `~` paths.

use std::path::Path;

/// Logical (100%) design sizes.
pub const HDR_H: f32 = 46.0;
pub const GAP: f32 = 10.0;
pub const TAB_H: f32 = 30.0;
pub const TAB_GAP_BELOW: f32 = 8.0;
pub const PAD: f32 = 14.0;
pub const STAGE_MAX: f32 = 248.0;
pub const STAGE_MIN: f32 = 150.0;
/// The body keeps at least this much room (the rest scrolls).
pub const BODY_MIN: f32 = 180.0;
pub const TAB_W_MAX: f32 = 150.0;
pub const TAB_SPACING: f32 = 6.0;
pub const N_TABS: i32 = 5;

/// Default / minimum client size in logical px.
pub const DEF_W: f32 = 960.0;
pub const DEF_H: f32 = 700.0;
pub const MIN_W: f32 = 900.0;
pub const MIN_H: f32 = 470.0;

#[inline]
pub fn sc(logical: f32, scale: f32) -> i32 {
    (logical * scale).round() as i32
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct R {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl R {
    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    /// Intersection (`None` if empty).
    pub fn intersect(self, o: R) -> Option<R> {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = (self.x + self.w).min(o.x + o.w);
        let y1 = (self.y + self.h).min(o.y + o.h);
        (x1 > x0 && y1 > y0).then_some(R { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
    }
}

/// Window chrome rectangles for a `w`x`h` physical client at `scale`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub hdr_h: i32,
    pub stage: R,
    pub tab_y: i32,
    pub tab_w: i32,
    pub tab_h: i32,
    pub body: R,
}

pub fn frame(w: i32, h: i32, scale: f32) -> Frame {
    let pad = sc(PAD, scale);
    let hdr_h = sc(HDR_H, scale);
    let fixed = sc(HDR_H + GAP + GAP + TAB_H + TAB_GAP_BELOW + PAD + BODY_MIN, scale);
    let stage_h = (h - fixed).clamp(sc(STAGE_MIN, scale), sc(STAGE_MAX, scale));
    let stage = R { x: pad, y: hdr_h + sc(GAP, scale), w: w - pad * 2, h: stage_h };
    let tab_y = stage.y + stage.h + sc(GAP, scale);
    let tab_h = sc(TAB_H, scale);
    let spacing = sc(TAB_SPACING, scale);
    // The tabs share at most 75% of the row; the (ellipsized) config path label gets the rest.
    let tab_w = (((w - pad * 2) * 3 / 4 - spacing * (N_TABS - 1)) / N_TABS).min(sc(TAB_W_MAX, scale)).max(1);
    let body_y = tab_y + tab_h + sc(TAB_GAP_BELOW, scale);
    let body = R { x: pad, y: body_y, w: w - pad * 2, h: (h - body_y - pad).max(sc(40.0, scale)) };
    Frame { hdr_h, stage, tab_y, tab_w, tab_h, body }
}

/// Largest scroll offset for `content_h` px of content in a `view_h` px viewport.
pub fn max_scroll(content_h: i32, view_h: i32) -> i32 {
    (content_h - view_h).max(0)
}

pub fn clamp_scroll(scroll: i32, content_h: i32, view_h: i32) -> i32 {
    scroll.clamp(0, max_scroll(content_h, view_h))
}

/// Scrollbar thumb `(y, h)` inside a `track_h` px track for content scrolled in a `view_h` px
/// viewport (`None` when nothing scrolls). `max_scroll` comes from `view_h`, the same height the
/// scroll offset is clamped against, so the thumb ends exactly at the track end at max scroll.
pub fn scroll_thumb(scroll: i32, content_h: i32, view_h: i32, track_h: i32, min_thumb: i32) -> Option<(i32, i32)> {
    let ms = max_scroll(content_h, view_h);
    if ms == 0 || view_h <= 0 || track_h <= 0 {
        return None;
    }
    let th = ((track_h as i64 * view_h as i64) / content_h.max(1) as i64) as i32;
    let th = th.clamp(min_thumb.min(track_h), track_h);
    let ty = ((track_h - th) as i64 * scroll.clamp(0, ms) as i64 / ms as i64) as i32;
    Some((ty, th))
}

/// Scroll offset that puts the thumb top at `thumb_y` (track coordinates): the inverse of
/// [`scroll_thumb`], rounded to the nearest pixel and clamped to `[0, max_scroll]`.
pub fn scroll_for_thumb(thumb_y: i32, content_h: i32, view_h: i32, track_h: i32, min_thumb: i32) -> i32 {
    let Some((_, th)) = scroll_thumb(0, content_h, view_h, track_h, min_thumb) else {
        return 0;
    };
    let ms = max_scroll(content_h, view_h);
    let travel = (track_h - th).max(0);
    if travel == 0 {
        return 0;
    }
    let y = thumb_y.clamp(0, travel) as i64;
    ((y * ms as i64 + travel as i64 / 2) / travel as i64) as i32
}

/// One page for the keyboard and a track click: the viewport minus one wheel step, so the
/// last visible row stays on screen.
pub fn page_step(view_h: i32, step: i32) -> i32 {
    (view_h - step).max(step)
}

/// Vertical scrollbar of the tab body (physical px).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollBar {
    /// Hit zone: a generous strip over the body's right edge (also over the window margin).
    pub zone: R,
    /// Track inside the body border.
    pub track: R,
    pub thumb_y: i32,
    pub thumb_h: i32,
}

impl ScrollBar {
    /// Thumb rectangle across the whole hit-zone width (window coordinates).
    pub fn thumb_zone(&self) -> R {
        R { x: self.zone.x, y: self.track.y + self.thumb_y, w: self.zone.w, h: self.thumb_h }
    }
}

/// Logical width of the scrollbar hit zone; `SB_INSIDE` of it lies inside the body (no more
/// than the narrowest tab padding, so it never covers a control).
pub const SB_ZONE: f32 = 14.0;
pub const SB_INSIDE: f32 = 12.0;
pub const SB_MIN_THUMB: f32 = 18.0;

/// The body scrollbar (`None` when the content fits).
pub fn scrollbar(body: R, b1: i32, content_h: i32, scroll: i32, scale: f32) -> Option<ScrollBar> {
    let x0 = body.x + body.w - sc(SB_INSIDE, scale);
    let track = R { x: x0, y: body.y + b1, w: body.x + body.w - b1 - x0, h: body.h - 2 * b1 };
    let (thumb_y, thumb_h) = scroll_thumb(scroll, content_h, body.h, track.h, sc(SB_MIN_THUMB, scale))?;
    let zone = R { x: x0, y: track.y, w: sc(SB_ZONE, scale), h: track.h };
    Some(ScrollBar { zone, track, thumb_y, thumb_h })
}

/// Minimum client size: the design minimum, but never larger than the work area (minus the WM
/// frame), so a 1920x1080 desktop at 200% can still hold the window.
pub fn bounded_min(min_logical: f32, scale: f32, workarea: i32, frame_margin: i32) -> u32 {
    sc(min_logical, scale).min((workarea - frame_margin).max(1)).max(1) as u32
}

/// `path` with the home directory replaced by `~` (never shows `/home/<user>`).
pub fn tilde_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(h) = home.filter(|h| !h.as_os_str().is_empty() && *h != Path::new("/")) {
        if let Ok(rest) = path.strip_prefix(h) {
            return if rest.as_os_str().is_empty() {
                "~".into()
            } else {
                format!("~/{}", rest.display())
            };
        }
    }
    let s = path.display().to_string();
    // Any other user home still never prints the account name.
    if let Some(rest) = s.strip_prefix("/home/") {
        if let Some((_, tail)) = rest.split_once('/') {
            return format!("~/{tail}");
        }
        return "~".into();
    }
    s
}

pub fn tilde(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    tilde_path(path, home.as_deref())
}

/// Longest prefix of `text` (by chars) whose width plus the ellipsis fits `max_w`, as decided by
/// `measure`. Returns `text` unchanged when it fits.
pub fn ellipsize(text: &str, max_w: i32, mut measure: impl FnMut(&str) -> i32) -> String {
    if measure(text) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let cand: String = chars[..mid].iter().collect::<String>() + "…";
        if measure(&cand) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect::<String>().trim_end().to_string();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCALES: [f32; 5] = [1.0, 1.25, 1.5, 1.75, 2.0];

    /// Client area of a framed window on a `sw`x`sh` screen with a 40-logical-px taskbar.
    fn client(sw: i32, sh: i32, s: f32) -> (i32, i32) {
        let wa_h = sh - sc(40.0, s);
        let w = (sc(DEF_W, s)).min(sw - 16);
        let h = (sc(DEF_H, s)).min(wa_h - 36).max(bounded_min(MIN_H, s, wa_h, 36) as i32);
        (w, h)
    }

    #[test]
    fn every_scale_fits_1080p_and_4k_with_reachable_content() {
        for (sw, sh) in [(1920, 1080), (3840, 2160)] {
            for s in SCALES {
                let (w, h) = client(sw, sh, s);
                assert!(w <= sw && h <= sh - sc(40.0, s), "{sw}x{sh}@{s}: window {w}x{h} exceeds work area");
                let f = frame(w, h, s);
                // Chrome is ordered and inside the window.
                assert!(f.stage.y + f.stage.h < f.tab_y && f.tab_y + f.tab_h < f.body.y, "{sw}x{sh}@{s}");
                assert!(f.body.y + f.body.h <= h, "{sw}x{sh}@{s}: body {:?} past {h}", f.body);
                assert!(f.body.h >= sc(BODY_MIN, s) - 1 || f.stage.h == sc(STAGE_MIN, s), "{sw}x{sh}@{s}");
                // Every tab ("FPS Cap & Bench" at 12 px needs ~110 logical px) fits its row.
                assert!(f.tab_w >= sc(120.0, s), "{sw}x{sh}@{s}: tab {} too narrow", f.tab_w);
                let tabs_end = f.body.x + N_TABS * f.tab_w + (N_TABS - 1) * sc(TAB_SPACING, s);
                assert!(tabs_end <= f.body.x + f.body.w);
                // The tallest tab (~340 logical px) is fully reachable by scrolling.
                let content = sc(340.0, s);
                let ms = max_scroll(content, f.body.h);
                assert_eq!(clamp_scroll(i32::MAX, content, f.body.h) + f.body.h, content.max(f.body.h));
                assert_eq!(clamp_scroll(-5, content, f.body.h), 0);
                if ms > 0 {
                    let b1 = sc(1.0, s).max(1);
                    let sb = scrollbar(f.body, b1, content, ms, s).unwrap();
                    assert_eq!(sb.thumb_y + sb.thumb_h, sb.track.h, "thumb reaches the bottom at max scroll");
                    assert_eq!(sb.track.y + sb.track.h, f.body.y + f.body.h - b1, "track ends inside the border");
                    let top = scrollbar(f.body, b1, content, 0, s).unwrap();
                    assert_eq!(top.thumb_y, 0);
                }
            }
        }
    }

    #[test]
    fn thumb_drag_maps_back_to_the_same_scroll() {
        for s in SCALES {
            let body = R { x: sc(14.0, s), y: sc(400.0, s), w: sc(932.0, s), h: sc(260.0, s) };
            let b1 = sc(1.0, s).max(1);
            for content in [sc(270.0, s), sc(600.0, s), sc(2400.0, s)] {
                let ms = max_scroll(content, body.h);
                let sb0 = scrollbar(body, b1, content, 0, s).unwrap();
                let travel = sb0.track.h - sb0.thumb_h;
                // Ends of the track are exactly 0 and max; past them is clamped.
                assert_eq!(scroll_for_thumb(0, content, body.h, sb0.track.h, sc(SB_MIN_THUMB, s)), 0);
                assert_eq!(scroll_for_thumb(travel, content, body.h, sb0.track.h, sc(SB_MIN_THUMB, s)), ms);
                assert_eq!(scroll_for_thumb(-500, content, body.h, sb0.track.h, sc(SB_MIN_THUMB, s)), 0);
                assert_eq!(scroll_for_thumb(travel + 900, content, body.h, sb0.track.h, sc(SB_MIN_THUMB, s)), ms);
                // Every scroll value round-trips through the thumb within one thumb pixel.
                for scroll in (0..=ms).step_by(7) {
                    let sb = scrollbar(body, b1, content, scroll, s).unwrap();
                    let back = scroll_for_thumb(sb.thumb_y, content, body.h, sb.track.h, sc(SB_MIN_THUMB, s));
                    let px = (ms as f32 / travel.max(1) as f32).ceil() as i32;
                    assert!((back - scroll).abs() <= px, "{s} {content}: {scroll} -> {} -> {back}", sb.thumb_y);
                    assert!(sb.thumb_y >= 0 && sb.thumb_y + sb.thumb_h <= sb.track.h);
                }
                // The hit zone is 14 logical px, covers the painted thumb and stays clear of
                // the narrowest tab padding (12 logical px).
                assert_eq!(sb0.zone.w, sc(SB_ZONE, s));
                assert!(sb0.zone.x >= body.x + body.w - sc(12.0, s), "{s}");
                assert!(sb0.track.x >= sb0.zone.x && sb0.track.x + sb0.track.w <= body.x + body.w - b1);
            }
            assert!(scrollbar(body, b1, body.h, 0, s).is_none(), "nothing to scroll, no bar");
        }
        assert_eq!(page_step(260, 48), 212);
        assert_eq!(page_step(40, 48), 48);
    }

    #[test]
    fn min_size_is_bounded_by_the_work_area() {
        // 1080p @ 200% with an 80 px taskbar: 940 px minimum height fits the 964 px left.
        assert_eq!(bounded_min(MIN_H, 2.0, 1080 - 80, 36), 940);
        // A shorter work area (768p laptop @ 200%) caps the minimum to what is really there.
        let wa_h = 768 - 80;
        assert_eq!(bounded_min(MIN_H, 2.0, wa_h, 36), (wa_h - 36) as u32);
        assert_eq!(bounded_min(MIN_W, 2.0, 1920, 16), 1800);
        assert_eq!(bounded_min(MIN_H, 1.0, 2160, 36), 470);
    }

    #[test]
    fn stage_shrinks_before_the_body_does() {
        let big = frame(1920, 1400, 1.0);
        assert_eq!(big.stage.h, 248);
        let small = frame(1800, 800, 2.0);
        assert_eq!(small.stage.h, sc(STAGE_MIN, 2.0));
    }

    #[test]
    fn tilde_paths_never_show_the_user_name() {
        let home = Path::new("/home/someone");
        assert_eq!(tilde_path(Path::new("/home/someone/.config/nfua/hud/config.conf"), Some(home)), "~/.config/nfua/hud/config.conf");
        assert_eq!(tilde_path(Path::new("/home/someone"), Some(home)), "~");
        assert_eq!(tilde_path(Path::new("/home/other/x"), Some(home)), "~/x");
        assert_eq!(tilde_path(Path::new("/srv/logs"), Some(home)), "/srv/logs");
        assert_eq!(tilde_path(Path::new("/srv/logs"), None), "/srv/logs");
    }

    #[test]
    fn ellipsis_fits_and_keeps_short_text() {
        let m = |s: &str| s.chars().count() as i32 * 10;
        assert_eq!(ellipsize("FPS Cap", 100, m), "FPS Cap");
        let e = ellipsize("FPS Cap & Bench", 80, m);
        assert!(e.ends_with('…') && m(&e) <= 80, "{e}");
        assert_eq!(ellipsize("abc", 5, m), "…");
    }
}
