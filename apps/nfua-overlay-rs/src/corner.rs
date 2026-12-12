//! Click-through corner overlays:
//! 1. `SplashSpec` & `render_splash` — exact 1:1 `SplashCard` matching `nfua_overlay/ui/splash.py`.
//! 2. `CornerHudData` & `render_corner_hud` — exact 1:1 live Performance HUD matching
//!    `nfua_overlay/ui/hudpreview.py` & MangoHud layout.

use std::path::Path;

use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use serde_json::{json, Value};
#[cfg(test)]
use x11rb::protocol::xproto::Rectangle;

use crate::draw;
use crate::gpu::{GpuStats, SysSampler};
use crate::hud::{self, HudModel};
use crate::icons::OverlayIcons;
use crate::settings::{self, OverlaySettings};
use crate::theme::{self, Palette, Rgb};

// =============================================================================
// 1. CORNER SPLASH CARD (`nfua_overlay/ui/splash.py`)
// =============================================================================

#[derive(Debug, Clone)]
pub struct SplashSpec {
    pub kind: String,
    pub title: String,
    pub subtitle: String,
    pub tone: String,
    pub icon: String,
}

impl SplashSpec {
    pub fn from_event(kind: &str, data: &Value, cfg: &OverlaySettings) -> Self {
        let key_rec = cfg.key_for("record");
        let key_mic = cfg.key_for("mic");
        let key_bench = cfg.key_for("bench");
        let game = data.get("game").and_then(Value::as_str).unwrap_or("");
        let path_str = data.get("path").and_then(Value::as_str).unwrap_or("");
        let filename = if !path_str.is_empty() {
            Path::new(path_str)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
        } else {
            data.get("filename").and_then(Value::as_str).unwrap_or("")
        };
        let secs = data.get("seconds").and_then(Value::as_i64);
        let waiting = data.get("waiting").and_then(Value::as_bool).unwrap_or(false);

        let join_non_empty = |items: &[String]| -> String {
            items
                .iter()
                .filter(|s| !s.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" \u{00b7} ")
        };

        let en = i18n::current_locale() == "en";
        match kind {
            "recording_started" => {
                let stop_hint = if key_rec.is_empty() {
                    String::new()
                } else if en {
                    format!("{key_rec} to stop")
                } else {
                    format!("{} ({key_rec})", i18n::tr("Capturing video"))
                };
                let sub = join_non_empty(&[game.to_string(), stop_hint]);
                Self {
                    kind: kind.into(),
                    title: i18n::tr("Recording started").to_string(),
                    subtitle: if sub.is_empty() {
                        i18n::tr("Capturing video").to_string()
                    } else {
                        sub
                    },
                    tone: "rec".into(),
                    icon: "record".into(),
                }
            }
            "recording_saved" => {
                let dur = secs.map(settings::format_mmss).unwrap_or_default();
                let sub = join_non_empty(&[dur, filename.to_string()]);
                Self {
                    kind: kind.into(),
                    title: i18n::tr("Recording saved").to_string(),
                    subtitle: if sub.is_empty() {
                        i18n::tr("Saved to clips folder").to_string()
                    } else {
                        sub
                    },
                    tone: "good".into(),
                    icon: "record".into(),
                }
            }
            "replay_saved" => {
                let dur = secs
                    .map(|s| {
                        format!(
                            "{} {}",
                            i18n::tr("Last"),
                            settings::format_length_text(s)
                        )
                    })
                    .unwrap_or_else(|| i18n::tr("Replay clip").to_string());
                let sub = join_non_empty(&[dur, filename.to_string()]);
                let s_unit = i18n::tr("s");
                Self {
                    kind: kind.into(),
                    title: match secs {
                        Some(s) => format!("{} ({s}{s_unit})", i18n::tr("Replay saved")),
                        None => i18n::tr("Replay saved").to_string(),
                    },
                    subtitle: sub,
                    tone: "good".into(),
                    icon: "replay".into(),
                }
            }
            "replay_saving" => Self {
                kind: kind.into(),
                title: i18n::tr("Saving replay\u{2026}").to_string(),
                subtitle: game.to_string(),
                tone: "good".into(),
                icon: "replay".into(),
            },
            "replay_on" => {
                let sub = if waiting {
                    i18n::tr("Armed \u{00b7} starts when a game is in front").to_string()
                } else {
                    let s = secs.unwrap_or(cfg.replay_seconds);
                    if en {
                        format!("Keeping the last {}", settings::format_length_text(s))
                    } else {
                        format!("{} {}", i18n::tr("Last"), settings::format_length_text(s))
                    }
                };
                Self {
                    kind: kind.into(),
                    title: i18n::tr("Instant Replay ON").to_string(),
                    subtitle: sub,
                    tone: "good".into(),
                    icon: "replay".into(),
                }
            }
            "replay_off" => Self {
                kind: kind.into(),
                title: i18n::tr("Instant Replay OFF").to_string(),
                subtitle: i18n::tr("Instant replay stopped").to_string(),
                tone: "muted".into(),
                icon: "replay".into(),
            },
            "screenshot_saved" => Self {
                kind: kind.into(),
                title: i18n::tr("Screenshot saved").to_string(),
                subtitle: if filename.is_empty() {
                    i18n::tr("Saved to Screenshots").to_string()
                } else {
                    filename.to_string()
                },
                tone: "accent".into(),
                icon: "shot".into(),
            },
            "mic_muted" => Self {
                kind: kind.into(),
                title: i18n::tr("Mic muted").to_string(),
                subtitle: if key_mic.is_empty() {
                    i18n::tr("Microphone muted in clips").to_string()
                } else if en {
                    format!("Press {key_mic} to unmute")
                } else {
                    format!("{} ({key_mic})", i18n::tr("Microphone muted in clips"))
                },
                tone: "warn".into(),
                icon: "mic_off".into(),
            },
            "mic_live" => Self {
                kind: kind.into(),
                title: i18n::tr("Mic live").to_string(),
                subtitle: i18n::tr("Microphone active in clips").to_string(),
                tone: "good".into(),
                icon: "mic".into(),
            },
            "bench_started" => {
                let label = data.get("label").and_then(Value::as_str).unwrap_or("");
                let stop_hint = if key_bench.is_empty() {
                    String::new()
                } else if en {
                    format!("{key_bench} to stop")
                } else {
                    format!("{} ({key_bench})", i18n::tr("Logging frame times"))
                };
                let sub = join_non_empty(&[label.to_string(), stop_hint]);
                Self {
                    kind: kind.into(),
                    title: i18n::tr("Benchmark started").to_string(),
                    subtitle: if sub.is_empty() {
                        i18n::tr("Logging frame times").to_string()
                    } else {
                        sub
                    },
                    tone: "accent".into(),
                    icon: "hud".into(),
                }
            }
            "bench_saved" => {
                let avg = data.get("avg_fps").and_then(Value::as_str);
                let low1 = data.get("low1_fps").and_then(Value::as_str);
                let sub = match (avg, low1) {
                    (Some(a), Some(l)) => {
                        if en {
                            format!("{a} avg \u{00b7} 1% low {l}")
                        } else {
                            format!("{}: {a} \u{00b7} {}: {l}", i18n::tr("Avg FPS"), i18n::tr("1% Low"))
                        }
                    }
                    (Some(a), None) => format!("{a} {}", i18n::tr("Avg FPS")),
                    _ => data
                        .get("subtitle")
                        .and_then(Value::as_str)
                        .map(|s| i18n::tr_dyn(s).into_owned())
                        .unwrap_or_else(|| i18n::tr("Run saved to Benchmarks").to_string()),
                };
                Self {
                    kind: kind.into(),
                    title: i18n::tr("Benchmark saved").to_string(),
                    subtitle: sub,
                    tone: "good".into(),
                    icon: "hud".into(),
                }
            }
            _ => Self {
                kind: kind.into(),
                title: data
                    .get("title")
                    .and_then(Value::as_str)
                    .map(|s| i18n::tr_dyn(s).into_owned())
                    .unwrap_or_else(|| kind.to_string()),
                subtitle: data
                    .get("subtitle")
                    .and_then(Value::as_str)
                    .map(|s| i18n::tr_dyn(s).into_owned())
                    .unwrap_or_default(),
                tone: data
                    .get("tone")
                    .and_then(Value::as_str)
                    .unwrap_or("accent")
                    .to_string(),
                icon: data
                    .get("icon")
                    .and_then(Value::as_str)
                    .unwrap_or("replay")
                    .to_string(),
            },
        }
    }

    pub fn measure(&self, text: &mut TextEngine, scale: f32) -> (u32, u32) {
        let s = |v: f32| (v * scale).round() as i32;
        let tw_t = text.measure_width(&self.title, 12.0, scale, FontRole::UiBold);
        let tw_s = if self.subtitle.is_empty() {
            0
        } else {
            text.measure_width(&self.subtitle, 10.0, scale, FontRole::UiRegular)
        };
        let text_w = tw_t.max(tw_s);
        let raw_w = s(10.0) + s(4.0).max(3) + s(10.0) + s(28.0) + s(10.0) + text_w + s(16.0);
        let w = raw_w.clamp(s(232.0), s(480.0));
        let h = s(50.0);
        (w as u32, h as u32)
    }

    pub fn place(
        &self,
        corner: &str,
        scr: (i32, i32, i32, i32),
        size: (i32, i32),
        scale: f32,
    ) -> (i32, i32) {
        let (scr_x, scr_y, scr_w, scr_h) = scr;
        let (w, h) = size;
        let s = |v: f32| (v * scale).round() as i32;
        let (eff_corner, below) = if corner == "off" {
            ("top-right", s(12.0))
        } else {
            (corner, s(44.0))
        };
        let m = s(12.0);
        let x = if eff_corner.contains("left") {
            scr_x + m
        } else {
            scr_x + scr_w - w - m
        };
        let y = if eff_corner.contains("bottom") {
            scr_y + scr_h - below - h
        } else {
            scr_y + below
        };
        (x, y)
    }

    pub fn render(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut OverlayIcons,
        pal: &Palette,
        scale: f32,
    ) {
        let s = |v: f32| (v * scale).round() as i32;
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let bw = s(1.0).max(1);
        let tok = &pal.tok;
        let tone_col = pal.tone_colour(&self.tone);
        let r_card = ModernTokens::radius_px(tok.r_card, w, h, scale);

        surf.clear(tok.canvas);
        draw::draw_armor_card(
            surf,
            0,
            0,
            w,
            h,
            r_card,
            tok.card,
            tok.border_strong,
            bw,
            true,
            tok.is_light,
        );

        let stripe_w = s(4.0).max(3);
        let stripe_h = s(28.0);
        let mut x = s(10.0);
        fill_rounded_rect(
            surf,
            x,
            (h - stripe_h) / 2,
            stripe_w,
            stripe_h,
            stripe_w / 2,
            tone_col,
        );
        x += stripe_w + s(10.0);

        let ic_box = s(28.0);
        let ic_y = (h - ic_box) / 2;
        let ic_r = ModernTokens::radius_px(8, ic_box, ic_box, scale);
        let well_bg = mix_rgb(tok.card, tone_col, if tok.is_light { 0.14 } else { 0.22 });
        let well_bdr = mix_rgb(tok.border, tone_col, 0.45);
        fill_rounded_rect(surf, x, ic_y, ic_box, ic_box, ic_r, well_bg);
        stroke_rounded_rect(surf, x, ic_y, ic_box, ic_box, ic_r, bw, well_bdr);
        if let Some(ic) = icons.get(&self.icon, s(16.0) as u32, tone_col) {
            surf.blit_icon(x + (ic_box - ic.w as i32) / 2, ic_y + (ic_box - ic.h as i32) / 2, ic);
        }
        x += ic_box + s(10.0);

        let (ta, td, tlh) = text.line_metrics(12.0, scale, FontRole::UiBold);
        let (sa, sd, slh) = text.line_metrics(10.0, scale, FontRole::UiRegular);
        let _ = (td, sd);
        if self.subtitle.is_empty() {
            draw::draw_text_fit(
                surf,
                text,
                x,
                (h - tlh) / 2 + ta,
                w - s(12.0),
                &self.title,
                12.0,
                scale,
                FontRole::UiBold,
                tok.text,
            );
        } else {
            let block_h = tlh + s(1.0) + slh;
            let ty = (h - block_h) / 2;
            draw::draw_text_fit(
                surf,
                text,
                x,
                ty + ta,
                w - s(12.0),
                &self.title,
                12.0,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            draw::draw_text_fit(
                surf,
                text,
                x,
                ty + tlh + s(1.0) + sa,
                w - s(12.0),
                &self.subtitle,
                10.0,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );
        }
    }

    pub fn state_json(&self, visible: bool, shaped: bool, geom: [i32; 4]) -> Value {
        json!({
            "visible": visible,
            "kind": self.kind,
            "title": self.title,
            "subtitle": self.subtitle,
            "x11_shaped": shaped,
            "geometry": geom,
        })
    }
}

// =============================================================================
// 2. CORNER PERFORMANCE HUD (`nfua_overlay/ui/hudpreview.py` / MangoHud 1:1)
// =============================================================================

#[derive(Debug, Clone)]
pub struct CornerHudState {
    pub frames_ms: Vec<f32>,
    pub fps: i32,
    pub avg_fps: i32,
    pub low1_fps: i32,
    pub low01_fps: i32,
    pub tick: u32,
    /// Refresh rate the frame history was seeded for; a different rate in `step` re-seeds it.
    pub base_hz: f32,
}

impl CornerHudState {
    pub fn new(monitor_hz: f32) -> Self {
        let base_ft = 1000.0 / monitor_hz.max(60.0);
        let mut frames = Vec::with_capacity(60);
        for i in 0..60 {
            let wave = ((i as f32) * 0.45).sin() * 0.42 + ((i as f32) * 0.17).cos() * 0.25;
            frames.push((base_ft + wave).max(2.0));
        }
        let mut st = Self {
            frames_ms: frames,
            fps: monitor_hz.round() as i32,
            avg_fps: monitor_hz.round() as i32,
            low1_fps: (monitor_hz * 0.90).round() as i32,
            low01_fps: (monitor_hz * 0.84).round() as i32,
            tick: 0,
            base_hz: monitor_hz,
        };
        st.recalc();
        st
    }

    pub fn step(&mut self, monitor_hz: f32) {
        // A history seeded for another refresh rate (the 160 Hz default before the real screen
        // was known, or a mode switch) would mix two frame-time levels: wrong AVG / 1 % lows and
        // a step in the graph. Start over at the new rate instead.
        if (monitor_hz - self.base_hz).abs() > 0.5 {
            *self = Self::new(monitor_hz);
        }
        self.tick = self.tick.wrapping_add(1);
        let base_ft = 1000.0 / monitor_hz.max(60.0);
        let t = self.tick as f32;
        let spike = if self.tick > 5 && self.tick.is_multiple_of(29) {
            1.8
        } else {
            0.0
        };
        let ft = (base_ft + (t * 0.55).sin() * 0.45 + (t * 0.23).cos() * 0.25 + spike).max(2.0);
        if self.frames_ms.len() >= 60 {
            self.frames_ms.remove(0);
        }
        self.frames_ms.push(ft);
        self.recalc();
    }

    fn recalc(&mut self) {
        if self.frames_ms.is_empty() {
            return;
        }
        let recent_n = self.frames_ms.len().min(10);
        let recent_avg: f32 =
            self.frames_ms[self.frames_ms.len() - recent_n..].iter().sum::<f32>() / recent_n as f32;
        let all_avg: f32 = self.frames_ms.iter().sum::<f32>() / self.frames_ms.len() as f32;
        let mut sorted = self.frames_ms.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p99 = sorted[(sorted.len() * 98 / 100).min(sorted.len() - 1)];
        let p999 = sorted[sorted.len() - 1];
        self.fps = (1000.0 / recent_avg.max(0.5)).round() as i32;
        self.avg_fps = (1000.0 / all_avg.max(0.5)).round() as i32;
        self.low1_fps = (1000.0 / p99.max(0.5)).round() as i32;
        self.low01_fps = (1000.0 / p999.max(0.5)).round() as i32;
    }
}

fn fps_threshold_colour(fps: i32) -> Rgb {
    if fps < 30 {
        theme::hex("#e63946")
    } else if fps < 60 {
        theme::hex("#f59e0b")
    } else {
        theme::hex("#2ecc71")
    }
}

fn hud_label_colour(kind: &str, mode: &str, accent: Rgb, text: Rgb) -> Rgb {
    if kind == "text" {
        return text;
    }
    match mode {
        "accent" => accent,
        "plain" => text,
        _ => match kind {
            "gpu" => theme::hex("#2ecc71"),
            "cpu" => theme::hex("#38bdf8"),
            "vram" => theme::hex("#f59e0b"),
            "ram" => theme::hex("#c084fc"),
            "engine" => theme::hex("#fb7185"),
            "frametime" => theme::hex("#22d3ee"),
            _ => theme::hex("#fb7185"),
        },
    }
}

struct HudRow {
    label: String,
    kind: &'static str,
    vals: Vec<(String, String)>,
}

/// Shown instead of a number when a sensor gives no reading (never a made-up value).
const NO_READING: &str = "\u{2013}";

fn num_or_dash<T: ToString>(v: Option<T>) -> String {
    v.map_or_else(|| NO_READING.to_string(), |n| n.to_string())
}

fn build_hud_rows(
    m: &HudModel,
    on: &[&str],
    gpu: Option<&GpuStats>,
    sys: &SysSampler,
    hud_st: &CornerHudState,
) -> Vec<HudRow> {
    let has = |k: &str| on.contains(&k);
    let mut rows = Vec::new();
    if on == ["fps"] {
        rows.push(HudRow {
            label: String::new(),
            kind: "engine",
            vals: vec![(hud_st.fps.to_string(), String::new())],
        });
        return rows;
    }
    if has("gpu_load") {
        let mut v = Vec::new();
        v.push((num_or_dash(gpu.and_then(|g| g.load)), "%".into()));
        if has("gpu_temp") {
            v.push((num_or_dash(gpu.and_then(|g| g.temp)), "\u{00b0}C".into()));
        }
        if has("gpu_clock") {
            v.push((num_or_dash(gpu.and_then(|g| g.clock_mhz)), i18n::tr("MHz").into()));
        }
        if has("gpu_power") {
            v.push((num_or_dash(gpu.and_then(|g| g.power)), "W".into()));
        }
        rows.push(HudRow {
            label: i18n::tr("GPU").into(),
            kind: "gpu",
            vals: v,
        });
    }
    if has("cpu_load") {
        let mut v = vec![(sys.cpu_load_pct.to_string(), "%".into())];
        if has("cpu_temp") {
            v.push((num_or_dash(sys.cpu_temp_c), "\u{00b0}C".into()));
        }
        rows.push(HudRow {
            label: i18n::tr("CPU").into(),
            kind: "cpu",
            vals: v,
        });
    }
    if has("vram") {
        let used_gib = gpu
            .and_then(|g| g.vram_used_mib)
            .map_or_else(|| NO_READING.to_string(), |m| format!("{:.1}", m / 1024.0));
        rows.push(HudRow {
            label: "VRAM".into(),
            kind: "vram",
            vals: vec![(used_gib, i18n::tr("GiB").into())],
        });
    }
    if has("ram") {
        rows.push(HudRow {
            label: i18n::tr("RAM").into(),
            kind: "ram",
            vals: vec![(format!("{:.1}", sys.ram_used_gib), i18n::tr("GiB").into())],
        });
    }
    if has("fps") || has("frametime") {
        let mut v = Vec::new();
        if has("fps") {
            v.push((hud_st.fps.to_string(), i18n::tr("FPS").into()));
        }
        if has("frametime") {
            let ft = hud_st.frames_ms.last().copied().unwrap_or(6.25);
            v.push((format!("{ft:.1}"), i18n::tr("ms").into()));
        }
        rows.push(HudRow {
            label: if m.hud_compact { "VK" } else { "VULKAN" }.into(),
            kind: "engine",
            vals: v,
        });
    }
    if has("avg") {
        rows.push(HudRow {
            label: "AVG".into(),
            kind: "text",
            vals: vec![(hud_st.avg_fps.to_string(), i18n::tr("FPS").into())],
        });
    }
    if has("low1") {
        rows.push(HudRow {
            label: "1%".into(),
            kind: "text",
            vals: vec![(hud_st.low1_fps.to_string(), i18n::tr("FPS").into())],
        });
    }
    if has("low01") {
        rows.push(HudRow {
            label: "0.1%".into(),
            kind: "text",
            vals: vec![(hud_st.low01_fps.to_string(), i18n::tr("FPS").into())],
        });
    }
    rows
}

pub fn measure_corner_hud(
    cfg: &OverlaySettings,
    scale: f32,
) -> (u32, u32) {
    let m = HudModel::from_settings(cfg);
    let caps = hud::probe_caps();
    let on = hud::shown_items(&m, &caps);
    let fs = (13.5 * (m.hud_scale as f32 / 100.0)).clamp(9.0, 26.0);
    let s = |v: f32| (v * scale).round() as i32;
    let pad = s(fs * 0.65);
    let lh = s(fs * if m.hud_compact { 1.2 } else { 1.4 });
    let has_graph = on.contains(&"frame_graph");
    let row_count = build_hud_rows(&m, &on, None, &SysSampler::new(), &CornerHudState::new(160.0)).len();
    let w = if on == ["fps"] {
        s(66.0)
    } else {
        s(245.0 * (m.hud_scale as f32 / 100.0)).max(s(190.0))
    };
    let graph_h = if has_graph { s(fs * 2.6 + 14.0) } else { 0 };
    let h = pad * 2 + (row_count as i32).max(1) * lh + graph_h;
    (w as u32, h as u32)
}

pub fn place_corner_hud(
    cfg: &OverlaySettings,
    scr: (i32, i32, i32, i32),
    size: (i32, i32),
    scale: f32,
) -> (i32, i32) {
    let (scr_x, scr_y, scr_w, scr_h) = scr;
    let (w, h) = size;
    let s = |v: f32| (v * scale).round() as i32;
    let m = s(12.0);
    let ox = cfg.hud_offset_x as i32;
    let oy = cfg.hud_offset_y as i32;
    let pos = cfg.hud_position.as_str();
    let x = if pos.ends_with("right") {
        scr_x + scr_w - w - m - ox
    } else if pos.ends_with("center") {
        scr_x + (scr_w - w) / 2
    } else {
        scr_x + m + ox
    };
    let y = if pos.starts_with("bottom") {
        scr_y + scr_h - h - m - oy
    } else {
        scr_y + m + oy
    };
    (x, y)
}

/// Convert a dragged HUD screen coordinate `(x, y)` back into `(hud_position, hud_offset_x, hud_offset_y)`
/// so `place_corner_hud` reproduces `(x, y)` cleanly.
pub fn hud_placement_from_coords(
    scr: (i32, i32, i32, i32),
    pos: (i32, i32),
    size: (i32, i32),
    scale: f32,
) -> (String, i64, i64) {
    let (scr_x, scr_y, scr_w, scr_h) = scr;
    let (w, h) = size;
    let (nx, ny) = pos;
    let m = (12.0 * scale).round() as i32;
    let cx = nx + w / 2;
    let cy = ny + h / 2;
    let right = cx >= scr_x + scr_w / 2;
    let bottom = cy >= scr_y + scr_h / 2;
    let corner = match (bottom, right) {
        (false, false) => "top-left",
        (false, true) => "top-right",
        (true, false) => "bottom-left",
        (true, true) => "bottom-right",
    };
    let ox = if right {
        scr_x + scr_w - w - m - nx
    } else {
        nx - scr_x - m
    }
    .clamp(0, 4000) as i64;
    let oy = if bottom {
        scr_y + scr_h - h - m - ny
    } else {
        ny - scr_y - m
    }
    .clamp(0, 4000) as i64;
    (corner.to_string(), ox, oy)
}

/// Alias for [`hud_placement_from_coords`] used by the interactive HUD preview drag-to-place flow.
pub fn coords_to_hud_offset(
    scr: (i32, i32, i32, i32),
    pos: (i32, i32),
    size: (i32, i32),
    scale: f32,
) -> (String, i64, i64) {
    hud_placement_from_coords(scr, pos, size, scale)
}

/// Build an X11 `ClipOrdering::YX_BANDED` run-length-encoded `Vec<Rectangle>` mask
/// from a BGRA32 buffer's alpha channel (`pixels[i * 4 + 3] >= alpha_threshold`).
/// Coalesces horizontal runs per row AND consecutive vertical rows with identical span lists.
#[cfg(test)]
pub fn build_shape_rects_from_alpha(
    pixels: &[u8],
    width: u32,
    height: u32,
    alpha_threshold: u8,
) -> Vec<Rectangle> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || width > i16::MAX as u32 || height > i16::MAX as u32 {
        return Vec::new();
    }
    let needed = match w.checked_mul(h).and_then(|px| px.checked_mul(4)) {
        Some(n) if pixels.len() >= n => n,
        _ => return Vec::new(),
    };
    let pixels = &pixels[..needed];

    let mut out: Vec<Rectangle> = Vec::new();
    let mut prev_spans: Vec<(i16, u16)> = Vec::new();
    let mut row_spans: Vec<(i16, u16)> = Vec::new();
    let mut band_start_idx: usize = 0;

    for y in 0..h {
        row_spans.clear();
        let row_off = y * w * 4;
        let mut x = 0usize;
        while x < w {
            if pixels[row_off + x * 4 + 3] >= alpha_threshold {
                let x0 = x;
                x += 1;
                while x < w && pixels[row_off + x * 4 + 3] >= alpha_threshold {
                    x += 1;
                }
                row_spans.push((x0 as i16, (x - x0) as u16));
            } else {
                x += 1;
            }
        }

        if row_spans.is_empty() {
            prev_spans.clear();
            continue;
        }

        if row_spans == prev_spans {
            for r in &mut out[band_start_idx..] {
                r.height = r.height.saturating_add(1);
            }
        } else {
            band_start_idx = out.len();
            let y_i16 = y as i16;
            for &(sx, sw) in &row_spans {
                out.push(Rectangle {
                    x: sx,
                    y: y_i16,
                    width: sw,
                    height: 1,
                });
            }
            std::mem::swap(&mut prev_spans, &mut row_spans);
        }
    }
    out
}

/// Render the live Performance HUD matching `hudpreview.py` / MangoHud exact colors and layout.
#[allow(clippy::too_many_arguments)]
pub fn render_corner_hud(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    cfg: &OverlaySettings,
    _pal: &Palette,
    gpu: Option<&GpuStats>,
    sys: &SysSampler,
    hud_st: &CornerHudState,
    scale: f32,
) {
    let area_h = surf.height() as i32;
    render_corner_hud_area(surf, text, cfg, _pal, gpu, sys, hud_st, scale, area_h);
}

/// Card height used by the HUD inside a surface that is `area_h` tall: the top `area_h` pixels,
/// so a host (the Live Preview) can draw its own controls below without covering the graph.
pub fn hud_card_height(surf_h: i32, area_h: i32) -> i32 {
    area_h.clamp(1, surf_h.max(1))
}

/// Same as `render_corner_hud`, but the HUD card only fills the top `area_h` pixels.
#[allow(clippy::too_many_arguments)]
pub fn render_corner_hud_area(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    cfg: &OverlaySettings,
    _pal: &Palette,
    gpu: Option<&GpuStats>,
    sys: &SysSampler,
    hud_st: &CornerHudState,
    scale: f32,
    area_h: i32,
) {
    let m = HudModel::from_settings(cfg);
    let caps = hud::probe_caps();
    let on = hud::shown_items(&m, &caps);
    let rows = build_hud_rows(&m, &on, gpu, sys, hud_st);

    let s = |v: f32| (v * scale).round() as i32;
    let sf = |v: f32| v * scale;
    let w = surf.width() as i32;
    let h = hud_card_height(surf.height() as i32, area_h);
    let bw = s(1.0).max(1);

    // Always render the in-game Performance HUD in C6 Titanium Neon dark armor for max contrast.
    let hud_tok = ModernTokens::from_mode_accent(false, &nfua_common_rs::theme::current_theme().accent);
    let eff_opacity = cfg.hud_opacity.clamp(0, 100);
    let transparent = settings::is_transparent_backdrop(&m.hud_backdrop) || eff_opacity <= 0;
    if transparent {
        let stride_bytes = (surf.width() as usize) * 4;
        let clear_bytes = (h as usize).saturating_mul(stride_bytes);
        let buf = surf.pixels_mut();
        let cap = clear_bytes.min(buf.len());
        buf[..cap].fill(0);
    } else {
        let alpha_t = (eff_opacity as f32 / 100.0).clamp(0.0, 1.0);
        let bg_rgb = mix_rgb(hud_tok.card2, hud_tok.canvas, 0.35 + alpha_t * 0.65);
        let r_card = ModernTokens::radius_px(hud_tok.r_card, w, h, scale);
        surf.fill_rect(0, 0, w, h, hud_tok.canvas);
        draw::draw_armor_card(
            surf,
            0,
            0,
            w,
            h,
            r_card,
            bg_rgb,
            hud_tok.border_strong,
            bw,
            true,
            false,
        );
    }

    let fs = (13.5 * (m.hud_scale as f32 / 100.0)).clamp(9.0, 26.0);
    let unit_fs = (fs * 0.62).max(7.5);
    let pad = s(fs * 0.65);
    let lh = s(fs * if m.hud_compact { 1.2 } else { 1.4 });
    let text_col = theme::hex(&m.hud_text_colour);
    let outline = m.hud_outline || transparent;
    let fps_only = on == ["fps"];

    let (ba, _bd, _) = text.line_metrics(fs, scale, FontRole::UiBold);
    let mut cy = pad + ba;

    let col_area_x = pad + s(66.0);
    let col_area_w = (w - pad - col_area_x).max(s(80.0));
    let max_cols = rows.iter().map(|r| r.vals.len()).max().unwrap_or(1).max(1) as i32;
    let cell_w = col_area_w / max_cols;

    for row in &rows {
        if fps_only {
            let c = if m.hud_labels == "classic" {
                fps_threshold_colour(hud_st.fps)
            } else {
                text_col
            };
            draw::draw_text_outlined(
                surf, text, pad, cy, w - pad, &row.vals[0].0, fs, scale, FontRole::UiBold, c, outline,
            );
            cy += lh;
            continue;
        }
        let lcol = hud_label_colour(row.kind, &m.hud_labels, hud_tok.accent, text_col);
        draw::draw_text_outlined(
            surf, text, pad, cy, col_area_x, &row.label, fs, scale, FontRole::UiBold, lcol, outline,
        );

        for (j, (val, unit)) in row.vals.iter().enumerate() {
            let right_edge = col_area_x + ((j + 1) as i32) * cell_w;
            let uw = if unit.is_empty() {
                0
            } else {
                text.measure_width(unit, unit_fs, scale, FontRole::UiRegular) + s(2.0)
            };
            let vw = text.measure_width(val, fs, scale, FontRole::UiBold);
            let vx = (right_edge - uw - vw).max(col_area_x);
            let vcol = if m.hud_labels == "classic" && row.kind == "engine" && unit == "FPS" {
                fps_threshold_colour(hud_st.fps)
            } else {
                text_col
            };
            draw::draw_text_outlined(
                surf, text, vx, cy, right_edge, val, fs, scale, FontRole::UiBold, vcol, outline,
            );
            if !unit.is_empty() {
                draw::draw_text_outlined(
                    surf,
                    text,
                    vx + vw + s(1.5),
                    cy - s(fs * 0.28),
                    right_edge + s(4.0),
                    unit,
                    unit_fs,
                    scale,
                    FontRole::UiRegular,
                    text_col,
                    outline,
                );
            }
        }
        cy += lh;
    }

    // Live Frametime sparkline / histogram
    if on.contains(&"frame_graph") && !hud_st.frames_ms.is_empty() {
        let ft_col = hud_label_colour("frametime", &m.hud_labels, hud_tok.accent, text_col);
        let hdr_y = cy - s(fs * 0.15);
        let min_ft = hud_st
            .frames_ms
            .iter()
            .copied()
            .fold(f32::INFINITY, f32::min);
        let max_ft = hud_st.frames_ms.iter().copied().fold(0.0f32, f32::max);
        let ms_unit = i18n::tr("ms");
        let mm = format!("min: {min_ft:.1}{ms_unit}, max: {max_ft:.1}{ms_unit}");
        let mmw = text.measure_width(&mm, unit_fs, scale, FontRole::UiRegular);
        let ft_lbl = i18n::tr("Frametime");
        let ft_avail = (w - pad - mmw - s(6.0) - pad).max(s(24.0));
        let ft_fit = text.elide_right(ft_lbl, ft_avail, unit_fs, scale, FontRole::UiRegular);
        draw::draw_text_outlined(
            surf, text, pad, hdr_y, w - pad - mmw - s(4.0), &ft_fit, unit_fs, scale, FontRole::UiRegular, ft_col, outline,
        );
        draw::draw_text_outlined(
            surf,
            text,
            (w - pad - mmw).max(pad),
            hdr_y,
            w - pad,
            &mm,
            unit_fs,
            scale,
            FontRole::UiRegular,
            text_col,
            outline,
        );
        let gy = hdr_y + s(4.0);
        let gh = (h - pad - gy).max(s(18.0)).min((h - gy).max(1));
        let gw = (w - pad * 2).max(s(60.0));
        if !transparent {
            // C6 Titanium Neon frametime graph well
            let gr = ModernTokens::radius_px(6, gw, gh, scale);
            fill_rounded_rect(surf, pad, gy, gw, gh, gr, hud_tok.sidebar);
            stroke_rounded_rect(surf, pad, gy, gw, gh, gr, bw, hud_tok.border);
        }
        let n = hud_st.frames_ms.len();
        let hi = 20.0f32.max(max_ft * 1.2);
        let bars = on.contains(&"histogram");
        if bars {
            let bw_f = (gw as f32 / n as f32).max(1.0);
            if transparent {
                let halo = s(1.0).max(1);
                for (i, &v) in hud_st.frames_ms.iter().enumerate() {
                    let bh = ((v / hi).clamp(0.0, 1.0) * (gh - 2) as f32).round() as i32;
                    let bx = pad + (i as f32 * bw_f).round() as i32;
                    let rw = (bw_f - 0.5).max(1.0) as i32;
                    let by = gy + gh - 1 - bh;
                    let hx0 = (bx - halo).max(0);
                    let hy0 = (by - halo).max(0);
                    let hx1 = (bx + rw + halo).min(w);
                    let hy1 = (by + bh + halo).min(h);
                    surf.fill_rect(hx0, hy0, hx1 - hx0, hy1 - hy0, (0, 0, 0));
                }
            }
            for (i, &v) in hud_st.frames_ms.iter().enumerate() {
                let bh = ((v / hi).clamp(0.0, 1.0) * (gh - 2) as f32).round() as i32;
                let bx = pad + (i as f32 * bw_f).round() as i32;
                surf.fill_rect(bx, gy + gh - 1 - bh, (bw_f - 0.5).max(1.0) as i32, bh, ft_col);
            }
        } else if n >= 2 {
            let line_w = if transparent {
                sf(1.35).max(1.4)
            } else {
                sf(1.1).max(1.2)
            };
            if transparent {
                let halo_w = line_w + sf(2.0).max(2.0);
                for i in 1..n {
                    let x0 = pad as f32 + (gw - 2) as f32 * ((i - 1) as f32 / (n - 1) as f32) + 1.0;
                    let y0 = (gy + gh - 1) as f32
                        - (gh - 2) as f32 * (hud_st.frames_ms[i - 1] / hi).clamp(0.0, 1.0);
                    let x1 = pad as f32 + (gw - 2) as f32 * (i as f32 / (n - 1) as f32) + 1.0;
                    let y1 = (gy + gh - 1) as f32
                        - (gh - 2) as f32 * (hud_st.frames_ms[i] / hi).clamp(0.0, 1.0);
                    draw::draw_line(surf, x0, y0, x1, y1, halo_w, (0, 0, 0));
                }
            }
            for i in 1..n {
                let x0 = pad as f32 + (gw - 2) as f32 * ((i - 1) as f32 / (n - 1) as f32) + 1.0;
                let y0 = (gy + gh - 1) as f32
                    - (gh - 2) as f32 * (hud_st.frames_ms[i - 1] / hi).clamp(0.0, 1.0);
                let x1 = pad as f32 + (gw - 2) as f32 * (i as f32 / (n - 1) as f32) + 1.0;
                let y1 = (gy + gh - 1) as f32
                    - (gh - 2) as f32 * (hud_st.frames_ms[i] / hi).clamp(0.0, 1.0);
                draw::draw_line(surf, x0, y0, x1, y1, line_w, ft_col);
            }
        }
    }
}

// =============================================================================
// 3. PERSISTENT CLICK-THROUGH CORNER STATUS PILL (`src/overlayx.c` 1:1)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusPillSpec {
    pub recording: bool,
    pub seconds: i64,
    pub mic_open: bool,
    pub mic_muted: bool,
}

impl StatusPillSpec {
    pub fn from_capture(
        recording: bool,
        replay: bool,
        capturing: bool,
        seconds: i64,
        mic_open: bool,
        mic_muted: bool,
        corner: &str,
    ) -> Option<Self> {
        if corner == "off" {
            return None;
        }
        if recording {
            Some(Self {
                recording: true,
                seconds: seconds.max(0),
                mic_open,
                mic_muted,
            })
        } else if replay && capturing {
            Some(Self {
                recording: false,
                seconds: 0,
                mic_open,
                mic_muted,
            })
        } else {
            None
        }
    }

    pub fn status_text(&self) -> String {
        if self.recording {
            format!("REC {}", settings::format_mmss(self.seconds))
        } else {
            "REPLAY".to_string()
        }
    }

    pub fn full_label(&self) -> String {
        let st = self.status_text();
        if self.mic_open {
            if self.mic_muted {
                format!("{st} \u{00b7} {}", i18n::tr("MIC OFF"))
            } else {
                format!("{st} \u{00b7} MIC")
            }
        } else {
            st
        }
    }

    pub fn mode_str(&self) -> &'static str {
        if self.recording {
            "recording"
        } else {
            "replay"
        }
    }

    pub fn measure(&self, text: &mut TextEngine, scale: f32) -> (u32, u32) {
        let s = |v: f32| (v * scale).round() as i32;
        let h = s(28.0);
        let pad_x = h / 2;
        let dot_d = s(8.0).max(6);
        let st = self.status_text();
        let mut w = pad_x + dot_d + s(7.0) + text.measure_width(&st, 11.0, scale, FontRole::UiBold) + pad_x;
        if self.mic_open {
            let sep = " \u{00b7} ";
            let word = if self.mic_muted {
                i18n::tr("MIC OFF")
            } else {
                "MIC"
            };
            w += text.measure_width(sep, 10.0, scale, FontRole::UiRegular)
                + s(13.0)
                + s(4.0)
                + text.measure_width(word, 10.0, scale, FontRole::UiBold);
        }
        (w.max(s(88.0)) as u32, h as u32)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn place(
        &self,
        corner: &str,
        scr: (i32, i32, i32, i32),
        size: (i32, i32),
        scale: f32,
    ) -> (i32, i32) {
        let (scr_x, scr_y, scr_w, scr_h) = scr;
        let (w, h) = size;
        let m = (12.0 * scale).round() as i32;
        let x = if corner.contains("left") {
            scr_x + m
        } else {
            scr_x + scr_w - w - m
        };
        let y = if corner.contains("bottom") {
            scr_y + scr_h - m - h
        } else {
            scr_y + m
        };
        (x, y)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut OverlayIcons,
        pal: &Palette,
        cfg: &OverlaySettings,
        scale: f32,
    ) {
        let s = |v: f32| (v * scale).round() as i32;
        let sf = |v: f32| v * scale;
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let radius = h / 2;
        let bw = s(1.0).max(1);
        let tok = &pal.tok;

        let bg = if self.recording {
            pal.tile_rec
        } else {
            tok.card
        };
        let bdr = if self.recording {
            tok.danger
        } else {
            tok.accent
        };

        surf.clear(bg);
        fill_rounded_rect(surf, 0, 0, w, h, radius, bg);
        stroke_rounded_rect(surf, 0, 0, w, h, radius, bw, bdr);

        let pad_x = h / 2;
        let dot_r = sf(4.0).max(3.0);
        let dot_col = if self.recording {
            pal.tile_rec_border
        } else {
            pal.good
        };
        draw::fill_circle(
            surf,
            pad_x as f32 + dot_r,
            (h as f32) * 0.5,
            dot_r,
            dot_col,
        );

        let st = self.status_text();
        let st_col = if self.recording {
            pal.rec_badge_fg
        } else {
            pal.heading
        };
        let mut x = pad_x + (dot_r * 2.0).round() as i32 + s(7.0);
        let (ta, td, _) = text.line_metrics(11.0, scale, FontRole::UiBold);
        let base_y = (h - (ta + td)) / 2 + ta;
        let st_w = text.measure_width(&st, 11.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            x,
            base_y,
            w - pad_x,
            &st,
            11.0,
            scale,
            FontRole::UiBold,
            st_col,
        );
        x += st_w;

        if self.mic_open {
            let sep = " \u{00b7} ";
            let sep_w = text.measure_width(sep, 10.0, scale, FontRole::UiRegular);
            let (ma, md, _) = text.line_metrics(10.0, scale, FontRole::UiBold);
            let m_base = (h - (ma + md)) / 2 + ma;
            surf.draw_text(
                text,
                x,
                m_base,
                w - pad_x,
                sep,
                10.0,
                scale,
                FontRole::UiRegular,
                pal.hint,
            );
            x += sep_w;

            let mic_col = if self.mic_muted {
                theme::hex(&cfg.mic_off_colour)
            } else {
                theme::hex(&cfg.mic_on_colour)
            };
            let ic_kind = if self.mic_muted { "mic_off" } else { "mic" };
            let ic_sz = s(13.0).max(10);
            if let Some(ic) = icons.get(ic_kind, ic_sz as u32, mic_col) {
                surf.blit_icon(x, (h - ic.h as i32) / 2, ic);
            }
            x += ic_sz + s(4.0);
            let word = if self.mic_muted {
                i18n::tr("MIC OFF")
            } else {
                "MIC"
            };
            surf.draw_text(
                text,
                x,
                m_base,
                w - pad_x,
                word,
                10.0,
                scale,
                FontRole::UiBold,
                mic_col,
            );
        }
    }

    pub fn state_json(&self, visible: bool, shaped: bool, geom: [i32; 4]) -> Value {
        json!({
            "visible": visible,
            "mode": self.mode_str(),
            "text": self.full_label(),
            "x11_shaped": shaped,
            "geometry": geom,
        })
    }
}

#[cfg(test)]
mod hud_state_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn test_hud_state_rebases_when_refresh_rate_differs_from_seed() {
        // The daemon seeds the history at 160 Hz before it knows the screen; a 60 Hz screen
        // used to mix 6 ms and 17 ms frames (AVG 134 / 1 % 58 / a step in the graph).
        let mut st = CornerHudState::new(160.0);
        st.step(60.0);
        assert_eq!(st.base_hz, 60.0);
        let min = st.frames_ms.iter().copied().fold(f32::INFINITY, f32::min);
        assert!(min > 15.0, "frame history still holds 160 Hz frames: min {min}");
        assert!((55..=65).contains(&st.avg_fps), "avg {}", st.avg_fps);
        assert!(st.low1_fps <= st.avg_fps && st.low1_fps >= 50, "1 % {}", st.low1_fps);
        // Same rate keeps the running history.
        let tick = st.tick;
        st.step(60.2);
        assert_eq!(st.tick, tick + 1);
    }

    #[test]
    fn test_hud_rows_never_invent_sensor_values() {
        let _guard = crate::test_locale_guard("en");
        let cfg = OverlaySettings::from_path(Path::new("/nonexistent/settings.json"));
        let m = HudModel::from_settings(&cfg);
        let on = ["gpu_load", "gpu_temp", "gpu_clock", "gpu_power", "vram", "cpu_load", "cpu_temp"];
        let mut sys = SysSampler::new();
        sys.cpu_temp_c = None;
        let rows = build_hud_rows(&m, &on, None, &sys, &CornerHudState::new(60.0));
        let gpu = rows.iter().find(|r| r.label == "GPU").expect("gpu row");
        assert!(gpu.vals.iter().all(|(v, _)| v == NO_READING), "{:?}", gpu.vals);
        let vram = rows.iter().find(|r| r.label == "VRAM").expect("vram row");
        assert_eq!(vram.vals[0].0, NO_READING);
        let cpu = rows.iter().find(|r| r.label == "CPU").expect("cpu row");
        assert_eq!(cpu.vals[1].0, NO_READING);

        let g = GpuStats {
            load: Some(37),
            temp: Some(61),
            vram_used_mib: Some(2048.0),
            ..Default::default()
        };
        let rows = build_hud_rows(&m, &on, Some(&g), &sys, &CornerHudState::new(60.0));
        let gpu = rows.iter().find(|r| r.label == "GPU").expect("gpu row");
        assert_eq!(gpu.vals[0].0, "37");
        assert_eq!(gpu.vals[1].0, "61");
        let vram = rows.iter().find(|r| r.label == "VRAM").expect("vram row");
        assert_eq!(vram.vals[0].0, "2.0");
    }
}
