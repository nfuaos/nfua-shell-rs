//! Shell scale resolution, EDID monitor detection, and resize-zone pixel sizing.
//!
//! Matches `edge-grab.c` v6 + Wave B2 1:1:
//! - Priority: `EDGE_GRAB_SCALE` -> `$NFUA_SHELL_SCALE_FILE` / `$XDG_CONFIG_HOME/nfua/shell/scale.json`
//!   -> `$NFUA_SHELL_SCALE_DEFAULT` -> widest connected monitor EDID under `$NFUA_SYSROOT/sys/class/drm`
//!   -> RandR 1.5 monitors -> X screen geometry.
//! - Sizing formulas (device px):
//!   - `OUTLINE = round(4 * S)`
//!   - `FRAMEPX = round(4 * S) + round(3 + S)` (8 / 11 / 12 / 13 / 16 at 1 / 1.5 / 1.75 / 2 / 2.5)
//!   - `CORNER = round(12 * S)`
//!   - `IN_TOP = FRAMEPX` (overridden by `EDGE_GRAB_IN_TOP >= 0`)
//!   - `OUT_FIXED = EDGE_GRAB_OUT` if `> 0`, else `-1` (uses `FRAMEPX`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::xproto::Window;
use x11rb::rust_connection::RustConnection;

/// Upper bound for every `EDGE_GRAB_FRAME` / `_CORNER` / `_OUT` / `_IN_TOP` override (device px).
/// Keeps hit-test rectangles far from `i32` overflow even with absurd environment values.
pub const MAX_ZONE_PX: i32 = 512;

/// Parse a zone-size override; `Some(v)` only when it is an integer in `min..=MAX_ZONE_PX`.
fn env_zone_px(name: &str, min: i32) -> Option<i32> {
    let v = env::var(name).ok()?.trim().parse::<i64>().ok()?;
    if v < i64::from(min) {
        return None;
    }
    Some(v.min(i64::from(MAX_ZONE_PX)) as i32)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoneSizes {
    pub scale: f64,
    pub frame_px: i32,
    pub corner: i32,
    pub in_top: i32,
    pub out_fixed: i32,
    pub outline: i32,
}

impl Default for ZoneSizes {
    fn default() -> Self {
        Self {
            scale: 2.0,
            frame_px: 13,
            corner: 24,
            in_top: 13,
            out_fixed: -1,
            outline: 8,
        }
    }
}

impl ZoneSizes {
    pub fn from_scale(sc: f64) -> Self {
        let sc = if sc.is_finite() { sc.clamp(0.0, 8.0) } else { 1.0 };
        let outline = (4.0 * sc + 0.5) as i32;
        let frame_px = env_zone_px("EDGE_GRAB_FRAME", 1)
            .unwrap_or((4.0 * sc + 0.5) as i32 + (3.0 + sc + 0.5) as i32);
        let in_top = frame_px;
        let corner = env_zone_px("EDGE_GRAB_CORNER", 1).unwrap_or((12.0 * sc + 0.5) as i32);
        let out_fixed = env_zone_px("EDGE_GRAB_OUT", 1).unwrap_or(-1);
        Self {
            scale: sc,
            frame_px,
            corner,
            in_top,
            out_fixed,
            outline,
        }
    }

    pub fn apply_in_top_env(&mut self) {
        if let Some(v) = env_zone_px("EDGE_GRAB_IN_TOP", 0) {
            self.in_top = v;
        }
    }

    pub fn outside_depth(&self) -> i32 {
        (if self.out_fixed >= 0 {
            self.out_fixed
        } else {
            self.frame_px
        })
        .max(1)
    }

    pub fn log_debug(&self) {
        eprintln!(
            "scale {:.2}: zone {} px, inner top {} px, corner {} px, outline {} px",
            self.scale, self.frame_px, self.in_top, self.corner, self.outline
        );
    }
}

/// Default scale from `$NFUA_SHELL_SCALE_DEFAULT` (rounded to 0.25 steps, clamped 1..=4),
/// or `0.0` meaning "determine from connected screen once display is open".
pub fn scale_default() -> f64 {
    let Ok(e) = env::var("NFUA_SHELL_SCALE_DEFAULT") else {
        return 0.0;
    };
    let Ok(v) = e.trim().parse::<f64>() else {
        return 0.0;
    };
    if !(v > 0.0 && v.is_finite()) {
        return 0.0;
    }
    let rounded = ((v * 4.0 + 0.5) as i32) as f64 / 4.0;
    rounded.clamp(1.0, 4.0)
}

/// Fit scale factor for a monitor of `w x h` px and `wmm x hmm` mm.
/// Matches `nfua_common.scale.fit_scale()` and `edge-grab.c` 1:1.
pub fn fit_scale(w: i32, h: i32, wmm: i32, hmm: i32) -> f64 {
    if w <= 0 || h <= 0 {
        return 1.0;
    }
    let mut d = 0.0;
    if wmm > 0 && hmm > 0 {
        let dh = (w as f64) * 25.4 / (wmm as f64);
        let dv = (h as f64) * 25.4 / (hmm as f64);
        let diff = (dh - dv).abs();
        if (50.0..=600.0).contains(&dh) && diff <= 0.2 * dh {
            d = dh;
        }
    }
    let mut s = if d > 0.0 {
        (((d / 96.0 + 0.05) * 4.0) as i32) as f64 / 4.0
    } else if h >= 2000 {
        2.0
    } else {
        1.0
    };
    s = s.clamp(1.0, 3.0);
    while s > 1.0 && (h as f64) / s < 720.0 {
        s -= 0.25;
    }
    s
}

/// Extract preferred mode `(w, h, wmm, hmm)` from a 128+-byte EDID block.
pub fn edid_size(data: &[u8]) -> Option<(i32, i32, i32, i32)> {
    const HEAD: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
    if data.len() < 128 || data[..8] != HEAD {
        return None;
    }
    let t = &data[54..72];
    if t[0] == 0 && t[1] == 0 {
        return None;
    }
    let w = (t[2] as i32) | (((t[4] & 0xF0) as i32) << 4);
    let h = (t[5] as i32) | (((t[7] & 0xF0) as i32) << 4);
    let mut wmm = (t[12] as i32) | (((t[14] & 0xF0) as i32) << 4);
    let mut hmm = (t[13] as i32) | (((t[14] & 0x0F) as i32) << 8);
    if wmm == 0 || hmm == 0 {
        wmm = (data[21] as i32) * 10;
        hmm = (data[22] as i32) * 10;
    }
    if w > 0 && h > 0 {
        Some((w, h, wmm, hmm))
    } else {
        None
    }
}

/// Scan `$NFUA_SYSROOT/sys/class/drm` for the widest connected monitor's EDID.
pub fn drm_widest(sysroot: Option<&Path>) -> Option<(i32, i32, i32, i32)> {
    let base = match sysroot {
        Some(sr) if !sr.as_os_str().is_empty() => sr.join("sys/class/drm"),
        _ => PathBuf::from("/sys/class/drm"),
    };
    let entries = fs::read_dir(&base).ok()?;
    let mut names: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|d| d.path())).collect();
    names.sort();

    let mut best: Option<(i32, i32, i32, i32)> = None;
    for dir in names {
        let status_path = dir.join("status");
        let Ok(st) = fs::read_to_string(&status_path) else {
            continue;
        };
        let connected = st == "connected"
            || st.starts_with("connected\n")
            || st.starts_with("connected\r");
        if !connected {
            continue;
        }
        let edid_path = dir.join("edid");
        let Ok(bytes) = fs::read(&edid_path) else {
            continue;
        };
        if let Some((w, h, wmm, hmm)) = edid_size(&bytes) {
            if best.map_or(true, |(bw, _, _, _)| w > bw) {
                best = Some((w, h, wmm, hmm));
            }
        }
    }
    best
}

/// Resolve shell scale before opening the X display (`0.0` = defer to `screen_scale`).
pub fn shell_scale() -> f64 {
    if let Ok(e) = env::var("EDGE_GRAB_SCALE") {
        if let Ok(v) = e.trim().parse::<f64>() {
            if (1.0..=4.0).contains(&v) {
                return v;
            }
        }
    }
    let path = match env::var("NFUA_SHELL_SCALE_FILE") {
        Ok(f) if !f.is_empty() => PathBuf::from(f),
        _ => {
            let cfg_base = match env::var("XDG_CONFIG_HOME") {
                Ok(c) if !c.is_empty() => PathBuf::from(c),
                _ => {
                    let home = env::var("HOME").unwrap_or_default();
                    PathBuf::from(home).join(".config")
                }
            };
            cfg_base.join("nfua/shell/scale.json")
        }
    };
    let Ok(content) = fs::read_to_string(&path) else {
        return scale_default();
    };
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
        if let Some(s) = val.get("scale").and_then(|v| v.as_f64()) {
            if (1.0..=4.0).contains(&s) {
                return s;
            }
        }
    }
    scale_default()
}

/// Compute scale from connected monitors once X display is open.
pub fn screen_scale(
    conn: &RustConnection,
    screen_num: usize,
    root: Window,
    rr_ok: bool,
    debug: i32,
) -> f64 {
    let sysroot_env = env::var("NFUA_SYSROOT").ok();
    let sysroot = sysroot_env.as_deref().map(Path::new);
    let mut how = "EDID";
    let mut best: Option<(i32, i32, i32, i32)> = drm_widest(sysroot);

    if best.is_none() && rr_ok {
        how = "RandR monitor";
        if let Ok(cookie) = randr::get_monitors(conn, root, true) {
            if let Ok(reply) = cookie.reply() {
                for m in &reply.monitors {
                    let w = i32::from(m.width);
                    let h = i32::from(m.height);
                    let wmm = m.width_in_millimeters as i32;
                    let hmm = m.height_in_millimeters as i32;
                    if w > 0 && best.map_or(true, |(bw, _, _, _)| w > bw) {
                        best = Some((w, h, wmm, hmm));
                    }
                }
            }
        }
    }

    let (bw, bh, bwmm, bhmm) = match best {
        Some(v) => v,
        None => {
            how = "X screen";
            let scr = &conn.setup().roots[screen_num];
            (
                i32::from(scr.width_in_pixels),
                i32::from(scr.height_in_pixels),
                i32::from(scr.width_in_millimeters),
                i32::from(scr.height_in_millimeters),
            )
        }
    };

    let s = fit_scale(bw, bh, bwmm, bhmm);
    if debug > 0 {
        eprintln!(
            "scale from the screen ({}): {}x{} px, {}x{} mm -> {:.2}",
            how, bw, bh, bwmm, bhmm, s
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_edid(w: i32, h: i32, wmm: i32, hmm: i32) -> Vec<u8> {
        let mut d = vec![0u8; 128];
        d[0..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
        d[21] = (wmm / 10) as u8;
        d[22] = (hmm / 10) as u8;
        d[54] = 0x01;
        d[55] = 0x1d;
        d[56] = (w & 255) as u8;
        d[58] = ((w >> 8) << 4) as u8;
        d[59] = (h & 255) as u8;
        d[61] = ((h >> 8) << 4) as u8;
        d[66] = (wmm & 255) as u8;
        d[67] = (hmm & 255) as u8;
        d[68] = (((wmm >> 8) << 4) | (hmm >> 8)) as u8;
        d
    }

    #[test]
    fn test_fit_scale_standard_panels() {
        // 15.6" 1366x768 -> 1.0
        assert_eq!(fit_scale(1366, 768, 344, 194), 1.0);
        // 15.6" 1080p -> 1.5
        assert_eq!(fit_scale(1920, 1080, 344, 194), 1.5);
        // 27" 4K -> 1.75
        assert_eq!(fit_scale(3840, 2160, 597, 336), 1.75);
        // 32" 4K -> 1.5
        assert_eq!(fit_scale(3840, 2160, 697, 392), 1.5);
        // No physical size, 2160p -> 2.0; 1080p -> 1.0
        assert_eq!(fit_scale(3840, 2160, 0, 0), 2.0);
        assert_eq!(fit_scale(1920, 1080, 0, 0), 1.0);
    }

    #[test]
    fn test_edid_parsing() {
        let ed = make_edid(3840, 2160, 597, 336);
        assert_eq!(edid_size(&ed), Some((3840, 2160, 597, 336)));
        assert_eq!(edid_size(&[0u8; 64]), None);
    }

    #[test]
    fn test_zone_sizes_hostile_scale_is_bounded() {
        for sc in [f64::NAN, f64::INFINITY, -5.0, 1e300] {
            let z = ZoneSizes::from_scale(sc);
            assert!((1..=MAX_ZONE_PX).contains(&z.frame_px), "{sc}: {z:?}");
            assert!((0..=MAX_ZONE_PX).contains(&z.corner), "{sc}: {z:?}");
            assert!(z.outside_depth() >= 1);
        }
    }

    #[test]
    fn test_edid_truncated_and_garbage() {
        let mut ed = make_edid(3840, 2160, 597, 336);
        ed[0] = 0x12;
        assert_eq!(edid_size(&ed), None);
        assert_eq!(edid_size(&[]), None);
        // Valid header but empty detailed timing descriptor
        let mut ed = make_edid(3840, 2160, 597, 336);
        ed[54] = 0;
        ed[55] = 0;
        assert_eq!(edid_size(&ed), None);
        // Zero physical size in the descriptor falls back to the basic block (cm)
        let mut ed = make_edid(1920, 1080, 0, 0);
        ed[21] = 53;
        ed[22] = 30;
        assert_eq!(edid_size(&ed), Some((1920, 1080, 530, 300)));
    }

    #[test]
    fn test_fit_scale_degenerate_inputs() {
        assert_eq!(fit_scale(0, 0, 0, 0), 1.0);
        assert_eq!(fit_scale(-1, 1080, 10, 10), 1.0);
        // Tiny mm values (absurd DPI) are rejected and never exceed 3.0
        let s = fit_scale(7680, 4320, 1, 1);
        assert!((1.0..=3.0).contains(&s));
    }

    #[test]
    fn test_drm_widest_missing_sysroot() {
        let dir = std::env::temp_dir().join(format!("nfua-eg-nosys-{}", std::process::id()));
        assert_eq!(drm_widest(Some(&dir)), None);
    }

    #[test]
    fn test_zone_sizes_formula() {
        let z1 = ZoneSizes::from_scale(1.0);
        assert_eq!((z1.frame_px, z1.corner, z1.outline), (8, 12, 4));
        let z15 = ZoneSizes::from_scale(1.5);
        assert_eq!((z15.frame_px, z15.corner, z15.outline), (11, 18, 6));
        let z175 = ZoneSizes::from_scale(1.75);
        assert_eq!((z175.frame_px, z175.corner, z175.outline), (12, 21, 7));
        let z2 = ZoneSizes::from_scale(2.0);
        assert_eq!((z2.frame_px, z2.corner, z2.outline), (13, 24, 8));
        let z25 = ZoneSizes::from_scale(2.5);
        assert_eq!((z25.frame_px, z25.corner, z25.outline), (16, 30, 10));
    }
}
