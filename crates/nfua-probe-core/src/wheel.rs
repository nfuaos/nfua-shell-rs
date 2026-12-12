//! How far one wheel notch scrolls: the platform's configured distance in text lines (or a whole
//! page), never a hard-coded step.

/// One text line of the probe's content (logical px).
pub const LINE_LH: f32 = 16.0;
/// Lines per notch when nothing is configured (both platforms' default).
pub const DEFAULT_LINES: u32 = 3;
/// The most lines a notch may scroll (the Linux wheel helper's own ceiling).
pub const MAX_LINES: u32 = 20;

/// The configured distance of one notch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelDistance {
    Lines(u32),
    /// Windows `WHEEL_PAGESCROLL`: one notch is one page.
    Page,
}

impl Default for WheelDistance {
    fn default() -> Self {
        WheelDistance::Lines(DEFAULT_LINES)
    }
}

impl WheelDistance {
    /// Windows `SPI_GETWHEELSCROLLLINES`: `u32::MAX` is a page, `0` turns wheel scrolling off.
    pub fn from_windows(lines: u32) -> Self {
        if lines == u32::MAX {
            WheelDistance::Page
        } else {
            WheelDistance::Lines(lines.min(MAX_LINES))
        }
    }

    /// Physical pixels one notch scrolls at `scale`, for a view `page_px` tall.
    pub fn notch_px(self, scale: f32, page_px: i32) -> i32 {
        match self {
            WheelDistance::Lines(n) => (n as f32 * LINE_LH * scale).round() as i32,
            WheelDistance::Page => page_px.max(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notch_follows_the_configured_lines_or_page() {
        assert_eq!(WheelDistance::default().notch_px(1.0, 500), 48);
        assert_eq!(WheelDistance::Lines(3).notch_px(1.5, 500), 72);
        assert_eq!(WheelDistance::Lines(7).notch_px(2.0, 500), 224);
        assert_eq!(WheelDistance::from_windows(u32::MAX).notch_px(2.0, 812), 812);
        assert_eq!(WheelDistance::from_windows(0).notch_px(1.0, 500), 0, "0 lines: the wheel scrolls nothing");
        assert_eq!(WheelDistance::from_windows(500), WheelDistance::Lines(MAX_LINES));
    }
}
