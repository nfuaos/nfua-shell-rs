//! The live session's monitors (RandR) and the scale the wizard recommends for them.

use crate::plan::{MonitorMode, OOBE_SCALES};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xproto::Window;

/// Diagonal in inches from the physical size, when the size looks real (EDIDs of projectors and
/// some TVs report 0, 1 cm or the aspect ratio instead).
pub fn diagonal_inches(mm_w: u32, mm_h: u32) -> Option<f64> {
    if mm_w < 100 || mm_h < 60 || mm_w > 3000 || mm_h > 2000 {
        return None;
    }
    let ratio = mm_w as f64 / mm_h as f64;
    if !(0.9..=4.0).contains(&ratio) {
        return None;
    }
    Some(((mm_w as f64).powi(2) + (mm_h as f64).powi(2)).sqrt() / 25.4)
}

/// Pixels per inch, when the physical size is known.
pub fn dpi(w: u32, h: u32, mm_w: u32, mm_h: u32) -> Option<f64> {
    let d = diagonal_inches(mm_w, mm_h)?;
    Some(((w as f64).powi(2) + (h as f64).powi(2)).sqrt() / d)
}

/// The scale NFUA OS recommends for a monitor: 4K -> 200 % (150 % on a big TV), 1440p -> 125 %
/// (more on small laptop panels), 1080p -> 100 % (125 % / 150 % on 15" / 14" laptop panels).
pub fn recommended_scale(w: u32, h: u32, mm_w: u32, mm_h: u32) -> f64 {
    let (long, short) = (w.max(h), w.min(h));
    let d = dpi(w, h, mm_w, mm_h);
    if long >= 3800 || short >= 2100 {
        return if d.is_some_and(|d| d < 120.0) { 1.5 } else { 2.0 };
    }
    if short >= 1400 {
        return match d {
            Some(d) if d >= 200.0 => 2.0,
            Some(d) if d >= 160.0 => 1.5,
            _ => 1.25,
        };
    }
    if short >= 1000 {
        return match d {
            Some(d) if d >= 150.0 => 1.5,
            Some(d) if d >= 130.0 => 1.25,
            _ => 1.0,
        };
    }
    1.0
}

/// The offered scale closest to `s`.
pub fn nearest_offered(s: f64) -> f64 {
    OOBE_SCALES.iter().copied().min_by(|a, b| (a - s).abs().total_cmp(&(b - s).abs())).unwrap_or(1.0)
}

/// Refresh rate of a RandR mode (Hz).
pub fn mode_rate(m: &randr::ModeInfo) -> f64 {
    let mut v = f64::from(m.vtotal);
    if m.mode_flags.contains(randr::ModeFlag::DOUBLE_SCAN) {
        v *= 2.0;
    }
    if m.mode_flags.contains(randr::ModeFlag::INTERLACE) {
        v /= 2.0;
    }
    let den = f64::from(m.htotal) * v;
    if den <= 0.0 {
        0.0
    } else {
        f64::from(m.dot_clock) / den
    }
}

/// Connected, active monitors (primary first).
pub fn detect_monitors<C: Connection>(conn: &C, root: Window) -> Vec<MonitorMode> {
    let Ok(Ok(res)) = conn.randr_get_screen_resources_current(root).map(|c| c.reply()) else { return Vec::new() };
    let primary = conn.randr_get_output_primary(root).ok().and_then(|c| c.reply().ok()).map(|r| r.output).unwrap_or(0);
    let mut out = Vec::new();
    for &o in &res.outputs {
        let Ok(Ok(info)) = conn.randr_get_output_info(o, res.config_timestamp).map(|c| c.reply()) else { continue };
        if info.connection != randr::Connection::CONNECTED || info.crtc == 0 {
            continue;
        }
        let Ok(Ok(crtc)) = conn.randr_get_crtc_info(info.crtc, res.config_timestamp).map(|c| c.reply()) else { continue };
        if crtc.width == 0 || crtc.height == 0 {
            continue;
        }
        let rate = res.modes.iter().find(|m| m.id == crtc.mode).map(mode_rate).unwrap_or(60.0);
        out.push(MonitorMode {
            output: String::from_utf8_lossy(&info.name).into_owned(),
            w: u32::from(crtc.width),
            h: u32::from(crtc.height),
            rate: if rate.is_finite() && rate > 1.0 { rate } else { 60.0 },
            x: i32::from(crtc.x),
            y: i32::from(crtc.y),
            primary: o == primary,
            mm_w: info.mm_width,
            mm_h: info.mm_height,
        });
    }
    if !out.iter().any(|m| m.primary) {
        if let Some(m) = out.first_mut() {
            m.primary = true;
        }
    }
    out.sort_by_key(|m| !m.primary);
    out
}

/// A monitor's short description: `2560 × 1440 @ 144 Hz`.
pub fn describe(m: &MonitorMode) -> String {
    format!("{} × {} @ {:.0} Hz", m.w, m.h, m.rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommended_scales() {
        assert_eq!(recommended_scale(3840, 2160, 600, 340), 2.0, "27\" 4K");
        assert_eq!(recommended_scale(3840, 2160, 0, 0), 2.0, "4K, size unknown");
        assert_eq!(recommended_scale(3840, 2160, 1210, 680), 1.5, "55\" 4K TV");
        assert_eq!(recommended_scale(2560, 1440, 597, 336), 1.25, "27\" 1440p");
        assert_eq!(recommended_scale(2560, 1600, 286, 179), 2.0, "13\" 2560x1600");
        assert_eq!(recommended_scale(1920, 1080, 310, 174), 1.5, "14\" 1080p");
        assert_eq!(recommended_scale(1920, 1080, 344, 194), 1.25, "15.6\" 1080p");
        assert_eq!(recommended_scale(1920, 1080, 527, 296), 1.0, "24\" 1080p");
        assert_eq!(recommended_scale(1920, 1080, 16, 9), 1.0, "bogus EDID size");
        assert_eq!(recommended_scale(1366, 768, 344, 194), 1.0);
        assert_eq!(nearest_offered(1.1), 1.0);
        assert_eq!(nearest_offered(1.8), 1.75);
        assert_eq!(nearest_offered(2.6), 2.0);
        assert!(diagonal_inches(16, 9).is_none());
        assert!((diagonal_inches(527, 296).unwrap() - 23.8).abs() < 0.1);
    }

    #[test]
    fn rates() {
        let m = randr::ModeInfo {
            id: 1, width: 1920, height: 1080, dot_clock: 148_500_000, hsync_start: 0, hsync_end: 0,
            htotal: 2200, hskew: 0, vsync_start: 0, vsync_end: 0, vtotal: 1125, name_len: 0,
            mode_flags: randr::ModeFlag::from(0u32),
        };
        assert!((mode_rate(&m) - 60.0).abs() < 0.01);
        let d = MonitorMode { output: "DP-1".into(), w: 2560, h: 1440, rate: 143.97, x: 0, y: 0, primary: true, mm_w: 0, mm_h: 0 };
        assert_eq!(describe(&d), "2560 × 1440 @ 144 Hz");
    }
}
