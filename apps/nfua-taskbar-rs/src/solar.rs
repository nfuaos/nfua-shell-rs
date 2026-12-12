//! 1:1 Pure-Rust Port of Python `nfua-taskbar/solar.py`:
//! - NOAA solar ephemeris (declination, equation of time, sunrise, sunset, solar noon, elevation).
//! - Astronomical moon phase & illumination.
//! - Automatic location from `solarclock.lat`/`lon` or `/usr/share/zoneinfo/zone1970.tab`.
//! - Crisp HiDPI `tiny-skia` compact taskbar horizon arc + sun/moon disc + dark atmospheric flyout sky.

use std::env;
use std::f64::consts::PI;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::i18n;
use nfua_common_rs::shm_surface::ShmSurface;

use crate::glyphs::{blit_premul_pixmap, Rgb};

const RAD: f64 = PI / 180.0;
pub const ZONE_TAB: &str = "/usr/share/zoneinfo/zone1970.tab";

// ---------------------------------------------------------------------------
// Timezone & ISO 6709 Coordinate Resolution
// ---------------------------------------------------------------------------

pub fn detect_timezone_name() -> Option<String> {
    if let Ok(tz) = env::var("TZ") {
        let t = tz.trim().trim_start_matches(':');
        if t.contains('/') && !t.starts_with('/') {
            return Some(t.to_string());
        }
    }
    if let Ok(name) = fs::read_to_string("/etc/timezone") {
        let t = name.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if let Ok(link) = fs::read_link("/etc/localtime") {
        let s = link.to_string_lossy();
        if let Some((_, rest)) = s.split_once("zoneinfo/") {
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
    }
    None
}

fn parse_iso6709_coord(text: &str, deg_digits: usize) -> Option<f64> {
    let bytes = text.as_bytes();
    if bytes.len() < 1 + deg_digits + 2 {
        return None;
    }
    let sign = match bytes[0] {
        b'-' => -1.0,
        b'+' => 1.0,
        _ => return None,
    };
    let d = &text[1..];
    let deg: f64 = d.get(..deg_digits)?.parse().ok()?;
    let rest = d.get(deg_digits..)?;
    let mins: f64 = rest.get(..2)?.parse().ok()?;
    let secs: f64 = if rest.len() >= 4 {
        rest.get(2..4)?.parse().ok().unwrap_or(0.0)
    } else {
        0.0
    };
    Some(sign * (deg + mins / 60.0 + secs / 3600.0))
}

pub fn zone_coords(name: &str, tab_path: &str) -> Option<(f64, f64)> {
    if name.is_empty() {
        return None;
    }
    let content = fs::read_to_string(tab_path).ok()?;
    for line in content.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let mut parts = line.split('\t');
        let _cc = parts.next()?;
        let coords = parts.next()?;
        let tz = parts.next()?;
        if tz == name {
            let cut = coords
                .rfind('+')
                .into_iter()
                .chain(coords.rfind('-'))
                .max()?;
            if cut == 0 {
                return None;
            }
            let lat = parse_iso6709_coord(&coords[..cut], 2)?;
            let lon = parse_iso6709_coord(&coords[cut..], 3)?;
            return Some((lat, lon));
        }
    }
    None
}

pub fn resolve_location(cfg_lat: Option<f64>, cfg_lon: Option<f64>) -> (f64, f64, String) {
    if let (Some(lat), Some(lon)) = (cfg_lat, cfg_lon) {
        if lat.is_finite() && lon.is_finite() {
            return (lat.clamp(-90.0, 90.0), lon.clamp(-180.0, 180.0), "settings".into());
        }
    }
    if let Some(tz) = detect_timezone_name() {
        if let Some((lat, lon)) = zone_coords(&tz, ZONE_TAB) {
            return (lat, lon, format!("time zone {tz}"));
        }
    }
    // Fallback: equator at local UTC offset (15 deg per hour)
    let off_sec = local_utc_offset_secs();
    (0.0, (off_sec as f64) / 240.0, "time zone offset".into())
}

fn local_utc_offset_secs() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&now, &mut tm);
    }
    tm.tm_gmtoff
}

// ---------------------------------------------------------------------------
// NOAA Solar Ephemeris & Moon Phase
// ---------------------------------------------------------------------------

pub fn solar_params(jd: f64) -> (f64, f64) {
    let t = (jd - 2451545.0) / 36525.0;
    let l0 = (280.46646 + t * (36000.76983 + t * 0.0003032)).rem_euclid(360.0);
    let m = 357.52911 + t * (35999.05029 - 0.0001537 * t);
    let e = 0.016708634 - t * (0.000042037 + 0.0000001267 * t);
    let c = (m * RAD).sin() * (1.914602 - t * (0.004817 + 0.000014 * t))
        + (2.0 * m * RAD).sin() * (0.019993 - 0.000101 * t)
        + (3.0 * m * RAD).sin() * 0.000289;
    let om = 125.04 - 1934.136 * t;
    let lam = l0 + c - 0.00569 - 0.00478 * (om * RAD).sin();
    let eps = 23.0
        + (26.0 + (21.448 - t * (46.815 + t * (0.00059 - t * 0.001813))) / 60.0) / 60.0
        + 0.00256 * (om * RAD).cos();
    let dec = ((eps * RAD).sin() * (lam * RAD).sin()).asin();
    let y = (eps * RAD / 2.0).tan().powi(2);
    let eot = (4.0 / RAD)
        * (y * (2.0 * l0 * RAD).sin()
            - 2.0 * e * (m * RAD).sin()
            + 4.0 * e * y * (m * RAD).sin() * (2.0 * l0 * RAD).cos()
            - 0.5 * y * y * (4.0 * l0 * RAD).sin()
            - 1.25 * e * e * (2.0 * m * RAD).sin());
    (dec, eot)
}

pub fn sun_event(utc0: f64, rise: bool, lat: f64, lon: f64) -> Option<f64> {
    let jd0 = utc0 / 86400.0 + 2440587.5;
    let mut mins = 720.0 - 4.0 * lon;
    for _ in 0..4 {
        let (dec, eot) = solar_params(jd0 + mins / 1440.0);
        let denom = (lat * RAD).cos() * dec.cos();
        if denom.abs() < 1e-12 {
            return None;
        }
        let cos_h = (90.833 * RAD).cos() / denom - (lat * RAD).tan() * dec.tan();
        if !(-1.0..=1.0).contains(&cos_h) {
            return None;
        }
        let ha = cos_h.acos() / RAD;
        mins = 720.0 - 4.0 * (lon + if rise { ha } else { -ha }) - eot;
    }
    Some(utc0 + mins * 60.0)
}

fn utc_midnight_for_local_day(now_epoch: f64, day_offset: i64) -> f64 {
    let secs = now_epoch.floor() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    let mut utc_tm: libc::tm = unsafe { std::mem::zeroed() };
    utc_tm.tm_year = tm.tm_year;
    utc_tm.tm_mon = tm.tm_mon;
    utc_tm.tm_mday = tm.tm_mday;
    let base_utc0 = unsafe { libc::timegm(&mut utc_tm) } as f64;
    base_utc0 + (day_offset as f64) * 86400.0
}

pub fn sun_times_utc0(utc0: f64, lat: f64, lon: f64) -> Option<(f64, f64)> {
    let r = sun_event(utc0, true, lat, lon)?;
    let s = sun_event(utc0, false, lat, lon)?;
    Some((r, s))
}

pub fn format_hhmm(epoch_opt: Option<f64>) -> String {
    let Some(t) = epoch_opt else {
        return "--".into();
    };
    let secs = t.round() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

pub fn format_span(sec_opt: Option<f64>) -> String {
    let Some(sec) = sec_opt else {
        return "--".into();
    };
    let mins = (sec / 60.0).round().max(0.0) as i64;
    format!("{}h {:02}m", mins / 60, mins % 60)
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SolarState {
    pub now: f64,
    pub lat: f64,
    pub lon: f64,
    pub next_rise: Option<f64>,
    pub next_set: Option<f64>,
    pub rise_next: bool,
    pub today_rise: Option<f64>,
    pub today_set: Option<f64>,
    pub solar_noon: f64,
    pub elevation: f64,
    pub day: bool,
    pub phase: f64,
    pub twilight: f64,
    pub daylight_sec: Option<f64>,
    pub moon_phase: f64,
    pub moon_lit: u32,
}

impl SolarState {
    pub fn compute(lat: f64, lon: f64, now_epoch: f64) -> Self {
        let mut next_rise: Option<f64> = None;
        let mut next_set: Option<f64> = None;
        for k in -1..=2 {
            let utc0 = utc_midnight_for_local_day(now_epoch, k);
            if let Some((r, s)) = sun_times_utc0(utc0, lat, lon) {
                if next_rise.is_none() && r > now_epoch {
                    next_rise = Some(r);
                }
                if next_set.is_none() && s > now_epoch {
                    next_set = Some(s);
                }
                if next_rise.is_some() && next_set.is_some() {
                    break;
                }
            }
        }
        let rise_next = match (next_rise, next_set) {
            (Some(r), Some(s)) => r < s,
            (Some(_), None) => true,
            _ => false,
        };

        let utc0 = utc_midnight_for_local_day(now_epoch, 0);
        let jd = now_epoch / 86400.0 + 2440587.5;
        let (dec, eot) = solar_params(jd);
        let noon_jd = utc0 / 86400.0 + 2440587.5 + (720.0 - 4.0 * lon) / 1440.0;
        let (_, noon_eot) = solar_params(noon_jd);
        let solar_noon = utc0 + (720.0 - 4.0 * lon - noon_eot) * 60.0;

        let tst_min = ((now_epoch - utc0) / 60.0 + eot + 4.0 * lon).rem_euclid(1440.0);
        let ha_deg = tst_min / 4.0 - 180.0;
        let sin_alt = (lat * RAD).sin() * dec.sin()
            + (lat * RAD).cos() * dec.cos() * (ha_deg * RAD).cos();
        let elevation = sin_alt.clamp(-1.0, 1.0).asin() / RAD;

        let today_t = sun_times_utc0(utc0, lat, lon);
        let (today_rise, today_set, day, phase, twilight) = if let Some((tr, ts)) = today_t {
            if tr < ts && now_epoch >= tr && now_epoch < ts {
                let ph = ((now_epoch - tr) / (ts - tr)).clamp(0.0, 1.0);
                let k = (1.0 - (now_epoch - tr).min(ts - now_epoch) / (45.0 * 60.0)).max(0.0);
                let tw = k * k * (3.0 - 2.0 * k);
                (Some(tr), Some(ts), true, ph, tw)
            } else {
                let is_day = if (tr - ts).abs() < 1e-6 {
                    elevation >= -0.833
                } else {
                    false
                };
                let (prev, nxt) = if now_epoch < tr {
                    let y_utc0 = utc_midnight_for_local_day(now_epoch, -1);
                    let prev = match sun_times_utc0(y_utc0, lat, lon) {
                        Some((_, ys)) if ys < tr => ys,
                        _ => tr - 43200.0,
                    };
                    (prev, Some(tr))
                } else {
                    let nxt = next_rise.filter(|&nr| nr > ts);
                    (ts, nxt)
                };
                if let Some(nx) = nxt.filter(|&nx| nx > prev) {
                    let ph = ((now_epoch - prev) / (nx - prev)).clamp(0.0, 1.0);
                    let k = (1.0 - (now_epoch - prev).min(nx - now_epoch) / (45.0 * 60.0)).max(0.0);
                    let tw = k * k * (3.0 - 2.0 * k);
                    (Some(tr), Some(ts), is_day, ph, tw)
                } else {
                    (Some(tr), Some(ts), is_day, 0.5, 0.0)
                }
            }
        } else {
            (None, None, elevation >= -0.833, 0.5, 0.0)
        };

        let daylight_sec = match (today_rise, today_set) {
            (Some(r), Some(s)) => Some((s - r).max(0.0)),
            _ => None,
        };

        let d = (now_epoch / 86400.0 + 2440587.5 - 2451550.26) / 29.530588853;
        let moon_phase = d - d.floor();
        let moon_lit = ((1.0 - (2.0 * PI * moon_phase).cos()) * 50.0).round().clamp(0.0, 100.0) as u32;

        Self {
            now: now_epoch,
            lat,
            lon,
            next_rise,
            next_set,
            rise_next,
            today_rise,
            today_set,
            solar_noon,
            elevation,
            day,
            phase,
            twilight,
            daylight_sec,
            moon_phase,
            moon_lit,
        }
    }

    pub fn now(lat: f64, lon: f64) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        Self::compute(lat, lon, now)
    }

    pub fn next_event_epoch(&self) -> Option<f64> {
        if self.rise_next {
            self.next_rise
        } else {
            self.next_set
        }
    }

    pub fn countdown_hm(&self) -> String {
        let Some(t) = self.next_event_epoch() else {
            return "--".into();
        };
        let mins = ((t - self.now) / 60.0).floor().max(0.0) as i64;
        format!("{}:{:02}", mins / 60, mins % 60)
    }

    pub fn until_nice(&self, t_opt: Option<f64>) -> String {
        let Some(t) = t_opt else {
            return "--".into();
        };
        let mins = ((t - self.now) / 60.0).floor().max(0.0) as i64;
        let h = mins / 60;
        let m = mins % 60;
        if h > 0 {
            format!("{h}h {m:02}m")
        } else {
            format!("{m}m")
        }
    }

    pub fn event_text(&self) -> String {
        let Some(nxt) = self.next_event_epoch() else {
            return if self.day {
                i18n::tr("Polar day").into()
            } else {
                i18n::tr("Polar night").into()
            };
        };
        let label = if self.rise_next {
            i18n::tr("Sunrise")
        } else {
            i18n::tr("Sunset")
        };
        format!("{label} {}", format_hhmm(Some(nxt)))
    }

    pub fn moon_name(&self) -> &'static str {
        let f = self.moon_phase;
        let raw = if !(0.03..=0.97).contains(&f) {
            "New moon"
        } else if f < 0.22 {
            "Waxing crescent"
        } else if f < 0.28 {
            "First quarter"
        } else if f < 0.47 {
            "Waxing gibbous"
        } else if f < 0.53 {
            "Full moon"
        } else if f < 0.72 {
            "Waning gibbous"
        } else if f < 0.78 {
            "Last quarter"
        } else {
            "Waning crescent"
        };
        i18n::tr(raw)
    }
}

// ---------------------------------------------------------------------------
// Compact Taskbar Solar Horizon Arc Renderer (tiny-skia)
// ---------------------------------------------------------------------------

fn mix_rgb_f(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    (
        (a.0 as f64 + (b.0 as f64 - a.0 as f64) * t).round().clamp(0.0, 255.0) as u8,
        (a.1 as f64 + (b.1 as f64 - a.1 as f64) * t).round().clamp(0.0, 255.0) as u8,
        (a.2 as f64 + (b.2 as f64 - a.2 as f64) * t).round().clamp(0.0, 255.0) as u8,
    )
}

pub fn draw_compact_solar_sky(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    st: &SolarState,
    light: bool,
) {
    if w < 6 || h < 6 {
        return;
    }
    let Some(mut pm) = tiny_skia::Pixmap::new(w as u32, h as u32) else {
        return;
    };
    let wf = w as f32;
    let hf = h as f32;
    let tw = st.twilight.clamp(0.0, 1.0);
    let ph = st.phase.clamp(0.0, 1.0) as f32;
    let hy = (hf * 0.81).round();
    let hl = (hf * 0.06).round().max(1.0);
    let br = (wf * 0.11).min(hf * 0.14).max(2.0);
    let pad = br * 1.25;
    let cx = wf * 0.5;
    let rx = (wf * 0.5 - pad).max(4.0);
    let ry = (hy - pad).min(rx * 1.05).max(4.0);

    let px = |t: f32| cx - rx * (std::f32::consts::PI * t).cos();
    let py = |t: f32| hy - ry * (std::f32::consts::PI * t).sin();

    // 1. Remaining path arc (ph -> 1.0)
    if ph < 0.99 {
        let mut pb = tiny_skia::PathBuilder::new();
        for k in 0..=24 {
            let t = ph + (1.0 - ph) * (k as f32) / 24.0;
            if k == 0 {
                pb.move_to(px(t), py(t));
            } else {
                pb.line_to(px(t), py(t));
            }
        }
        if let Some(path) = pb.finish() {
            let mut paint = tiny_skia::Paint {
                anti_alias: true,
                ..Default::default()
            };
            if light {
                paint.set_color_rgba8(26, 26, 26, 122);
            } else {
                paint.set_color_rgba8(255, 255, 255, 64);
            }
            let stroke = tiny_skia::Stroke {
                width: (hf / 22.0).max(1.2),
                line_cap: tiny_skia::LineCap::Round,
                ..Default::default()
            };
            pm.stroke_path(&path, &paint, &stroke, tiny_skia::Transform::identity(), None);
        }
    }

    // 2. Travelled path arc (0.0 -> ph)
    if ph > 0.01 {
        let mut pb = tiny_skia::PathBuilder::new();
        for k in 0..=24 {
            let t = ph * (k as f32) / 24.0;
            if k == 0 {
                pb.move_to(px(t), py(t));
            } else {
                pb.line_to(px(t), py(t));
            }
        }
        if let Some(path) = pb.finish() {
            let col = if light {
                if st.day {
                    (172, 86, 0)
                } else {
                    (46, 70, 140)
                }
            } else if st.day {
                mix_rgb_f((255, 214, 110), (255, 166, 92), tw)
            } else {
                (196, 222, 255)
            };
            let mut paint = tiny_skia::Paint {
                anti_alias: true,
                ..Default::default()
            };
            paint.set_color_rgba8(col.0, col.1, col.2, 255);
            let stroke = tiny_skia::Stroke {
                width: (hf / 16.0).max(1.5),
                line_cap: tiny_skia::LineCap::Round,
                ..Default::default()
            };
            pm.stroke_path(&path, &paint, &stroke, tiny_skia::Transform::identity(), None);
        }
    }

    // 3. Sun or Moon disc at (px(ph), py(ph))
    let bx = px(ph);
    let by = py(ph);
    if st.day {
        let edge_c = if light {
            mix_rgb_f((235, 140, 14), (224, 108, 28), tw)
        } else {
            mix_rgb_f((255, 188, 56), (255, 134, 58), tw)
        };
        let core_c = if light {
            mix_rgb_f((255, 218, 86), (255, 186, 86), tw)
        } else {
            mix_rgb_f((255, 248, 216), (255, 224, 162), tw)
        };
        if !light {
            // Subtle tight halo in dark mode
            if let Some(halo) = tiny_skia::PathBuilder::from_circle(bx, by, br * 1.48) {
                let mut p = tiny_skia::Paint {
                    anti_alias: true,
                    ..Default::default()
                };
                p.set_color_rgba8(edge_c.0, edge_c.1, edge_c.2, 75);
                pm.fill_path(&halo, &p, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
            }
        }
        if let Some(disc) = tiny_skia::PathBuilder::from_circle(bx, by, br) {
            let mut p = tiny_skia::Paint {
                anti_alias: true,
                ..Default::default()
            };
            p.set_color_rgba8(core_c.0, core_c.1, core_c.2, 255);
            pm.fill_path(&disc, &p, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
            let mut rim = tiny_skia::Paint {
                anti_alias: true,
                ..Default::default()
            };
            if light {
                rim.set_color_rgba8(110, 52, 0, 255);
            } else {
                rim.set_color_rgba8(edge_c.0, edge_c.1, edge_c.2, 220);
            }
            let st_w = tiny_skia::Stroke {
                width: (br * 0.25).max(0.8),
                ..Default::default()
            };
            pm.stroke_path(&disc, &rim, &st_w, tiny_skia::Transform::identity(), None);
        }
    } else {
        // Moon disc with phase terminator
        if let Some(disc) = tiny_skia::PathBuilder::from_circle(bx, by, br) {
            let mut dark_p = tiny_skia::Paint {
                anti_alias: true,
                ..Default::default()
            };
            if light {
                dark_p.set_color_rgba8(34, 48, 92, 255);
            } else {
                dark_p.set_color_rgba8(120, 145, 195, 90);
            }
            pm.fill_path(&disc, &dark_p, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
        }
        let f = st.moon_phase - st.moon_phase.floor();
        if (0.02..=0.98).contains(&f) {
            let mut lit_p = tiny_skia::Paint {
                anti_alias: true,
                ..Default::default()
            };
            lit_p.set_color_rgba8(242, 246, 255, 255);
            if (0.48..=0.52).contains(&f) {
                if let Some(full) = tiny_skia::PathBuilder::from_circle(bx, by, br) {
                    pm.fill_path(&full, &lit_p, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
                }
            } else {
                let s = if f < 0.5 { 1.0f32 } else { -1.0f32 };
                let q = (2.0 * PI * f).cos() as f32;
                let mut pb = tiny_skia::PathBuilder::new();
                for n in 0..=16 {
                    let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * (n as f32) / 16.0;
                    let mx = bx + s * br * a.cos();
                    let my = by + br * a.sin();
                    if n == 0 {
                        pb.move_to(mx, my);
                    } else {
                        pb.line_to(mx, my);
                    }
                }
                for n in 0..=16 {
                    let a = std::f32::consts::FRAC_PI_2 - std::f32::consts::PI * (n as f32) / 16.0;
                    pb.line_to(bx + s * br * q * a.cos(), by + br * a.sin());
                }
                pb.close();
                if let Some(path) = pb.finish() {
                    pm.fill_path(&path, &lit_p, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
                }
            }
        }
    }

    // 4. Crisp horizon baseline
    if let Some(rect) = tiny_skia::Rect::from_xywh(wf * 0.08, hy, wf * 0.84, hl) {
        let mut hp = tiny_skia::Paint::default();
        if light {
            hp.set_color_rgba8(26, 26, 26, 185);
        } else {
            hp.set_color_rgba8(255, 255, 255, 115);
        }
        pm.fill_rect(rect, &hp, tiny_skia::Transform::identity(), None);
    }

    blit_premul_pixmap(surf, x, y, &pm);
}
