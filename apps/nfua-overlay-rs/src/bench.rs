//! Benchmark CSV analysis & Native C6 — Titanium Neon Benchmarks Viewer Window
//! (`nfua_overlay/bench.py` + `nfua_overlay/ui/benchwin.py` parity).
//!
//! Reads MangoHud / NFUA overlay CSV frame logs, computes:
//!   - Avg FPS, 1% Low FPS, 0.1% Low FPS, Min FPS, Max FPS
//!   - Avg Frametime (ms), P99 Frametime (ms), Worst Frametime (ms), Stutters
//!
//! Renders a native C6 Titanium Neon desktop window with KPI summary cards,
//! toggleable Frametime / FPS chart, run comparison overlay, and run deletion.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeTarget};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::draw;
use crate::settings;

#[derive(Debug, Clone)]
pub struct BenchMetrics {
    pub frames: usize,
    pub seconds: f64,
    pub avg_fps: f64,
    pub low1_fps: f64,
    pub low01_fps: f64,
    pub min_fps: f64,
    pub max_fps: f64,
    pub avg_ft_ms: f64,
    pub median_ft_ms: f64,
    pub p99_ft_ms: f64,
    pub worst_ft_ms: f64,
    pub stutters: usize,
}

#[derive(Debug, Clone)]
pub struct BenchRun {
    pub id: String,
    pub path: PathBuf,
    pub game: String,
    pub label: String,
    pub timestamp: f64,
    pub metrics: BenchMetrics,
    pub frametimes: Vec<f64>,
}

/// Read positive frametime values (ms) from a MangoHud or NFUA overlay CSV log.
pub fn read_csv_frametimes(path: &Path) -> Vec<f64> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_csv_frametimes(&text)
}

pub fn parse_csv_frametimes(text: &str) -> Vec<f64> {
    let mut out = Vec::new();
    let mut ft_col: Option<usize> = None;
    let mut fps_col: Option<usize> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if ft_col.is_none() && fps_col.is_none() {
            if let Some(i) = cols
                .iter()
                .position(|c| c.eq_ignore_ascii_case("frametime") || c.eq_ignore_ascii_case("frametime_ms"))
            {
                ft_col = Some(i);
            }
            if let Some(i) = cols.iter().position(|c| c.eq_ignore_ascii_case("fps")) {
                fps_col = Some(i);
            }
            if ft_col.is_some() || fps_col.is_some() {
                continue;
            }
            // Also accept single-column numeric frametime CSVs if first row parses as float? No, skip metadata headers.
            continue;
        }
        let val = ft_col
            .and_then(|i| cols.get(i))
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .or_else(|| {
                fps_col
                    .and_then(|i| cols.get(i))
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .map(|fps| 1000.0 / fps)
            });
        if let Some(ft) = val {
            out.push(ft);
        }
    }
    out
}

/// Compute comprehensive benchmark metrics from frametime samples (ms).
pub fn compute_metrics(frames: &[f64]) -> Option<BenchMetrics> {
    if frames.len() < 10 {
        return None;
    }
    let mut sorted = frames.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = sorted.len();
    let total_ms: f64 = sorted.iter().sum();
    if total_ms <= 0.0 {
        return None;
    }
    let avg_ft_ms = total_ms / n as f64;
    let avg_fps = 1000.0 / avg_ft_ms;

    let low_fps = |share: f64| -> f64 {
        let k = ((n as f64 * share).round() as usize).max(1).min(n);
        let tail_sum: f64 = sorted[n - k..].iter().sum();
        if tail_sum > 0.0 {
            1000.0 * k as f64 / tail_sum
        } else {
            0.0
        }
    };

    let median_ft_ms = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
    };
    let p99_idx = (((n as f64 * 0.99).ceil() as usize).saturating_sub(1)).min(n - 1);
    let p99_ft_ms = sorted[p99_idx];
    let best_ft = sorted[0];
    let worst_ft_ms = sorted[n - 1];
    let max_fps = if best_ft > 0.0 { 1000.0 / best_ft } else { 0.0 };
    let min_fps = if worst_ft_ms > 0.0 {
        1000.0 / worst_ft_ms
    } else {
        0.0
    };
    let stutters = sorted.iter().filter(|&&v| v > 2.0 * median_ft_ms).count();

    let r1 = |v: f64| (v * 10.0).round() / 10.0;
    let r2 = |v: f64| (v * 100.0).round() / 100.0;
    Some(BenchMetrics {
        frames: n,
        seconds: r1(total_ms / 1000.0),
        avg_fps: r1(avg_fps),
        low1_fps: r1(low_fps(0.01)),
        low01_fps: r1(low_fps(0.001)),
        min_fps: r1(min_fps),
        max_fps: r1(max_fps),
        avg_ft_ms: r2(avg_ft_ms),
        median_ft_ms: r2(median_ft_ms),
        p99_ft_ms: r2(p99_ft_ms),
        worst_ft_ms: r1(worst_ft_ms),
        stutters,
    })
}

pub fn bench_log_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(over) = env::var("NFUA_OVERLAY_BENCH_LOGS") {
        if !over.is_empty() {
            dirs.push(PathBuf::from(over));
        }
    }
    let root = settings::bench_root();
    if !dirs.contains(&root) {
        dirs.push(root);
    }
    let gm_logs = paths::xdg_base(XdgKind::Data)
        .join("nfua")
        .join("gamemode")
        .join("logs");
    if !dirs.contains(&gm_logs) {
        dirs.push(gm_logs);
    }
    dirs
}

fn runs_meta_path() -> PathBuf {
    settings::bench_root().join("runs.json")
}

fn read_runs_meta() -> Map<String, Value> {
    config::read(&runs_meta_path())
}

fn game_from_filename(fname: &str) -> String {
    let stem = fname.strip_suffix(".csv").unwrap_or(fname);
    if let Some((head, _)) = stem.split_once("_20") {
        if !head.is_empty() {
            return head.replace('_', " ");
        }
    }
    stem.replace('_', " ")
}

/// Discover and analyze all benchmark CSV logs, newest first.
pub fn load_runs() -> Vec<BenchRun> {
    let meta = read_runs_meta();
    let hidden: BTreeSet<String> = meta
        .get("_deleted")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default();

    let mut seen_ids = BTreeSet::new();
    let mut runs = Vec::new();

    for dir in bench_log_dirs() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let path = ent.path();
            if !path.is_file() {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !fname.ends_with(".csv") || fname.ends_with("_summary.csv") {
                continue;
            }
            if hidden.contains(fname) || !seen_ids.insert(fname.to_string()) {
                continue;
            }
            let frametimes = read_csv_frametimes(&path);
            let Some(metrics) = compute_metrics(&frametimes) else {
                continue;
            };
            let mtime = fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or_else(|| {
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0)
                });
            let note = meta.get(fname).and_then(Value::as_object);
            let game = note
                .and_then(|n| n.get("game"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| game_from_filename(fname));
            let label = note
                .and_then(|n| n.get("label"))
                .and_then(Value::as_str)
                .unwrap_or("Recorded run")
                .to_string();

            runs.push(BenchRun {
                id: fname.to_string(),
                path,
                game,
                label,
                timestamp: mtime,
                metrics,
                frametimes,
            });
        }
    }

    runs.sort_by(|a, b| {
        b.timestamp
            .partial_cmp(&a.timestamp)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    runs
}

/// Remove a run from the Benchmarks Viewer (deletes overlay-owned CSVs or records hidden in runs.json).
pub fn delete_run(run: &BenchRun, readonly: bool) -> Result<(), String> {
    if readonly {
        return Err(i18n::tr("Read-only inside agent session").to_string());
    }
    let root = settings::bench_root();
    if run.path.starts_with(&root) {
        let _ = fs::remove_file(&run.path);
    }
    let mut meta = read_runs_meta();
    meta.remove(&run.id);
    let mut del: Vec<String> = meta
        .get("_deleted")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default();
    if !del.contains(&run.id) {
        del.push(run.id.clone());
    }
    meta.insert("_deleted".into(), json!(del));
    config::atomic_write_json(&runs_meta_path(), &meta).map_err(|e| e.to_string())
}

/// Serialize all runs as JSON matching `nfua-overlay --results`.
pub fn results_json() -> Value {
    let runs = load_runs();
    let arr: Vec<Value> = runs
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "game": r.game,
                "label": r.label,
                "t": r.timestamp,
                "frames": r.metrics.frames,
                "seconds": r.metrics.seconds,
                "avg_fps": r.metrics.avg_fps,
                "low1_fps": r.metrics.low1_fps,
                "low01_fps": r.metrics.low01_fps,
                "min_fps": r.metrics.min_fps,
                "max_fps": r.metrics.max_fps,
                "avg_ft_ms": r.metrics.avg_ft_ms,
                "median_ms": r.metrics.median_ft_ms,
                "p99_ft_ms": r.metrics.p99_ft_ms,
                "worst_ms": r.metrics.worst_ft_ms,
                "stutters": r.metrics.stutters,
            })
        })
        .collect();
    Value::Array(arr)
}

// ---------------------------------------------------------------- C6 Benchmarks Viewer Window

#[derive(Debug, Clone, Copy, Default)]
struct HitRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl HitRect {
    fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BenchAction {
    SelectRun(usize),
    ToggleCompare(usize),
    DeleteRun(usize),
    ToggleChartMode,
    Refresh,
}

pub struct BenchViewerState {
    pub runs: Vec<BenchRun>,
    pub selected: usize,
    pub compare_idx: Option<usize>,
    pub show_fps_chart: bool,
    pub scroll_y: i32,
    pub max_scroll: i32,
    pub vscroll: Option<VScrollbar>,
    pub sb_drag_grab: Option<i32>,
    pub sb_hovered: bool,
    pub readonly: bool,
    pub status_msg: String,
    hovered: Option<BenchAction>,
    hits: Vec<(HitRect, BenchAction)>,
}

impl BenchViewerState {
    pub fn new(readonly: bool) -> Self {
        Self {
            runs: load_runs(),
            selected: 0,
            compare_idx: None,
            show_fps_chart: false,
            scroll_y: 0,
            max_scroll: 0,
            vscroll: None,
            sb_drag_grab: None,
            sb_hovered: false,
            readonly,
            status_msg: String::new(),
            hovered: None,
            hits: Vec::new(),
        }
    }

    fn hit_test(&self, px: i32, py: i32) -> Option<BenchAction> {
        for (r, a) in self.hits.iter().rev() {
            if r.contains(px, py) {
                return Some(a.clone());
            }
        }
        None
    }

    fn handle(&mut self, act: BenchAction) {
        match act {
            BenchAction::SelectRun(i) => {
                if i < self.runs.len() {
                    self.selected = i;
                    if self.compare_idx == Some(i) {
                        self.compare_idx = None;
                    }
                }
            }
            BenchAction::ToggleCompare(i) => {
                if i < self.runs.len() && i != self.selected {
                    self.compare_idx = if self.compare_idx == Some(i) {
                        None
                    } else {
                        Some(i)
                    };
                }
            }
            BenchAction::DeleteRun(i) => {
                if let Some(run) = self.runs.get(i).cloned() {
                    match delete_run(&run, self.readonly) {
                        Ok(()) => {
                            self.runs = load_runs();
                            if self.selected >= self.runs.len() && !self.runs.is_empty() {
                                self.selected = self.runs.len() - 1;
                            }
                            self.compare_idx = None;
                            self.status_msg = format!("{}: {}", i18n::tr("Removed"), run.game);
                        }
                        Err(e) => self.status_msg = e,
                    }
                }
            }
            BenchAction::ToggleChartMode => {
                self.show_fps_chart = !self.show_fps_chart;
            }
            BenchAction::Refresh => {
                self.runs = load_runs();
                if self.selected >= self.runs.len() {
                    self.selected = 0;
                }
                self.compare_idx = None;
                self.status_msg = format!("{} ({})", i18n::tr("Refresh"), self.runs.len());
            }
        }
    }
}

fn draw_pill_btn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: HitRect,
    label: &str,
    flags: (bool, bool, bool),
    tok: &ModernTokens,
    scale: f32,
) {
    let (accent, danger, hovered) = flags;
    let rad = ModernTokens::radius_px(tok.r_input, r.w, r.h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let bg = if accent {
        if hovered {
            mix_rgb(tok.accent, (255, 255, 255), 0.14)
        } else {
            tok.accent
        }
    } else if danger {
        mix_rgb(tok.card2, tok.danger, if hovered { 0.32 } else { 0.18 })
    } else if hovered {
        tok.hover
    } else {
        tok.card2
    };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if !accent {
        stroke_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            bw,
            if danger {
                tok.danger
            } else if hovered {
                tok.accent
            } else {
                tok.border_strong
            },
        );
    }
    let fg = if accent {
        tok.accent_ink
    } else if danger {
        tok.danger
    } else {
        tok.text
    };
    draw::draw_text_centered_fit(
        surf,
        text,
        r.x + 4,
        r.y,
        (r.w - 8).max(2),
        r.h,
        label,
        11.5,
        8.0,
        scale,
        FontRole::UiBold,
        fg,
    );
}

pub fn render_bench_viewer(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut BenchViewerState,
    tok: &ModernTokens,
    scale: f32,
) {
    let s = |v: f32| (v * scale).round() as i32;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let bw = s(1.0).max(1);
    st.hits.clear();

    surf.clear(tok.canvas);
    let pad = s(22.0);
    let cw = (w - pad * 2).max(s(300.0));
    let mut y = s(20.0) - st.scroll_y;

    let (a_h1, _, lh_h1) = text.line_metrics(19.0, scale, FontRole::UiBold);
    let (a_h2, _, lh_h2) = text.line_metrics(13.5, scale, FontRole::UiBold);
    let (a_body, d_body, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let (a_dim, _, _) = text.line_metrics(10.5, scale, FontRole::UiRegular);

    // Header Row
    let ref_lbl = i18n::tr("Refresh");
    let ref_w = (text.measure_width(ref_lbl, 11.5, scale, FontRole::UiBold) + s(24.0)).max(s(92.0));
    let mode_lbl = i18n::tr(if st.show_fps_chart {
        "Chart: FPS"
    } else {
        "Chart: Frametime"
    });
    let mode_w = (text.measure_width(mode_lbl, 11.5, scale, FontRole::UiBold) + s(24.0)).max(s(132.0));
    let ref_r = HitRect {
        x: pad + cw - ref_w,
        y,
        w: ref_w,
        h: s(30.0),
    };
    let mode_r = HitRect {
        x: ref_r.x - s(8.0) - mode_w,
        y,
        w: mode_w,
        h: s(30.0),
    };
    let title_lbl = i18n::tr("NFUA Overlay — Benchmarks");
    draw::draw_text_fit(
        surf,
        text,
        pad,
        y + a_h1,
        mode_r.x - s(10.0),
        title_lbl,
        19.0,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    draw_pill_btn(
        surf,
        text,
        mode_r,
        mode_lbl,
        (false, false, st.hovered == Some(BenchAction::ToggleChartMode)),
        tok,
        scale,
    );
    st.hits.push((mode_r, BenchAction::ToggleChartMode));

    draw_pill_btn(
        surf,
        text,
        ref_r,
        ref_lbl,
        (true, false, st.hovered == Some(BenchAction::Refresh)),
        tok,
        scale,
    );
    st.hits.push((ref_r, BenchAction::Refresh));
    y += lh_h1 + s(16.0);

    if st.runs.is_empty() {
        let eh = s(100.0);
        draw_card(surf, pad, y, cw, eh, scale, tok);
        let empty_title = i18n::tr("No benchmark CSV runs found");
        draw::draw_text_fit(
            surf,
            text,
            pad + s(18.0),
            y + s(20.0) + a_h2,
            pad + cw - s(18.0),
            empty_title,
            14.5,
            scale,
            FontRole::UiBold,
            tok.text,
        );
        let empty_hint = if i18n::current_locale() == "en" {
            format!(
                "Press Alt+Shift+F2 in-game or drop MangoHud CSVs in {}",
                settings::bench_root().display()
            )
        } else {
            format!(
                "{} (Alt+Shift+F2): {}",
                i18n::tr("Benchmarks & Frame Logs"),
                settings::bench_root().display()
            )
        };
        draw::draw_text_fit(
            surf,
            text,
            pad + s(18.0),
            y + s(50.0) + a_body,
            pad + cw - s(18.0),
            &empty_hint,
            12.0,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );
        st.max_scroll = 0;
        return;
    }

    let run = &st.runs[st.selected.min(st.runs.len() - 1)];
    let cmp = st.compare_idx.and_then(|i| st.runs.get(i));
    let m = &run.metrics;

    // 6 KPI Cards (3 cols x 2 rows)
    let gap = s(10.0);
    let kw = (cw - gap * 2) / 3;
    let kh = s(64.0);
    let ms_unit = i18n::tr("ms");
    let kpis = [
        (i18n::tr("Avg FPS"), format!("{:.1}", m.avg_fps), tok.accent),
        (i18n::tr("1% Low FPS"), format!("{:.1}", m.low1_fps), tok.success),
        (i18n::tr("0.1% Low FPS"), format!("{:.1}", m.low01_fps), tok.warning),
        (
            i18n::tr("Min / Max FPS"),
            format!("{:.0} / {:.0}", m.min_fps, m.max_fps),
            tok.text,
        ),
        (i18n::tr("Avg Frametime"), format!("{:.2} {ms_unit}", m.avg_ft_ms), tok.accent),
        (i18n::tr("P99 Frametime"), format!("{:.2} {ms_unit}", m.p99_ft_ms), tok.danger),
    ];
    for (idx, (lbl, val, col)) in kpis.iter().enumerate() {
        let col_i = (idx % 3) as i32;
        let row_i = (idx / 3) as i32;
        let kx = pad + col_i * (kw + gap);
        let ky = y + row_i * (kh + gap);
        draw_card(surf, kx, ky, kw, kh, scale, tok);
        draw::draw_text_fit(
            surf,
            text,
            kx + s(12.0),
            ky + s(10.0) + a_dim,
            kx + kw - s(8.0),
            lbl,
            10.5,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );
        surf.draw_text(
            text,
            kx + s(12.0),
            ky + s(30.0) + a_h2,
            kx + kw - s(8.0),
            val,
            15.0,
            scale,
            FontRole::UiBold,
            *col,
        );
    }
    y += 2 * (kh + gap) + s(4.0);

    // Chart Card
    let chart_h = s(196.0);
    draw_card(surf, pad, y, cw, chart_h, scale, tok);
    let header = if let Some(cr) = cmp {
        let dfps = m.avg_fps - cr.metrics.avg_fps;
        format!(
            "{} vs {}   |   {} {:+.1}   |   {}: {:+.1}",
            run.game,
            cr.game,
            i18n::tr("Avg FPS"),
            dfps,
            i18n::tr("1% Low"),
            m.low1_fps - cr.metrics.low1_fps
        )
    } else {
        let lbl_tr = i18n::tr_dyn(&run.label);
        let s_unit = i18n::tr("s");
        format!(
            "{}  ({})  •  {}  •  {:.1}{s_unit}  •  {} {} ({})",
            run.game,
            lbl_tr,
            m.frames,
            m.seconds,
            m.stutters,
            i18n::tr("Frame time (ms)"),
            m.worst_ft_ms
        )
    };
    draw::draw_text_fit(
        surf,
        text,
        pad + s(14.0),
        y + s(12.0) + a_body,
        pad + cw - s(14.0),
        &header,
        12.0,
        scale,
        FontRole::UiBold,
        tok.text,
    );

    let px = pad + s(14.0);
    let py = y + s(38.0);
    let pw = (cw - s(28.0)).max(20);
    let ph = (chart_h - s(52.0)).max(20);
    fill_rounded_rect(surf, px, py, pw, ph, s(6.0), tok.canvas);

    // Draw primary series (bars for frametime or FPS)
    let draw_series = |surf: &mut ShmSurface, fts: &[f64], col_base: (u8, u8, u8), is_overlay: bool| {
        if fts.is_empty() {
            return;
        }
        let max_val = if st.show_fps_chart {
            fts.iter()
                .map(|&ft| if ft > 0.0 { 1000.0 / ft } else { 0.0 })
                .fold(60.0f64, f64::max)
                .min(1000.0)
        } else {
            fts.iter().copied().fold(16.7f64, f64::max).min(80.0)
        };
        let cols_n = (pw / s(3.0).max(2)).max(1) as usize;
        let step = (fts.len() as f64 / cols_n as f64).max(1.0);
        let bar_w = (pw / cols_n as i32).max(1);
        for bi in 0..cols_n {
            let start = (bi as f64 * step) as usize;
            let end = (((bi + 1) as f64 * step) as usize)
                .max(start + 1)
                .min(fts.len());
            if start >= fts.len() {
                break;
            }
            let avg_ft = fts[start..end].iter().sum::<f64>() / (end - start) as f64;
            let val = if st.show_fps_chart {
                if avg_ft > 0.0 { 1000.0 / avg_ft } else { 0.0 }
            } else {
                avg_ft
            };
            let frac = (val / max_val).clamp(0.03, 1.0);
            let bh = ((ph as f64) * frac).round() as i32;
            let bx = px + (bi as i32) * bar_w;
            if is_overlay {
                // Draw crisp 2px marker line for compared run
                surf.fill_rect(bx, py + ph - bh, bar_w.max(2), s(2.0).max(2), col_base);
            } else {
                let c = if !st.show_fps_chart && avg_ft > 25.0 {
                    tok.danger
                } else {
                    col_base
                };
                surf.fill_rect(bx, py + ph - bh, (bar_w - 1).max(1), bh, c);
            }
        }
    };
    draw_series(surf, &run.frametimes, tok.accent, false);
    if let Some(cr) = cmp {
        draw_series(surf, &cr.frametimes, tok.warning, true);
    }
    y += chart_h + s(16.0);

    // Runs List
    let runs_hdr = format!("{} ({})", i18n::tr("Benchmarks"), st.runs.len());
    surf.draw_text(
        text,
        pad,
        y + a_h2,
        pad + cw,
        &runs_hdr,
        13.5,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    y += lh_h2 + s(8.0);

    let del_lbl = i18n::tr("Delete");
    let del_w = (text.measure_width(del_lbl, 11.5, scale, FontRole::UiBold) + s(20.0)).max(s(70.0));
    let cmp_lbl_on = i18n::tr("Comparing");
    let cmp_lbl_off = i18n::tr("Compare");
    let cmp_w_max = text
        .measure_width(cmp_lbl_on, 11.5, scale, FontRole::UiBold)
        .max(text.measure_width(cmp_lbl_off, 11.5, scale, FontRole::UiBold));
    let cmp_w = (cmp_w_max + s(20.0)).max(s(84.0));
    let right_reserved = del_w + cmp_w + s(26.0);

    let row_h = s(48.0);
    for (idx, r) in st.runs.iter().enumerate() {
        let is_sel = idx == st.selected;
        let is_cmp = st.compare_idx == Some(idx);
        let rad = ModernTokens::radius_px(tok.r_input, cw, row_h, scale);
        fill_rounded_rect(
            surf,
            pad,
            y,
            cw,
            row_h,
            rad,
            if is_sel {
                tok.accent_soft
            } else if is_cmp {
                mix_rgb(tok.card, tok.warning, 0.16)
            } else {
                tok.card
            },
        );
        stroke_rounded_rect(
            surf,
            pad,
            y,
            cw,
            row_h,
            rad,
            bw,
            if is_sel {
                tok.accent
            } else if is_cmp {
                tok.warning
            } else {
                tok.border
            },
        );

        let ms_unit = i18n::tr("ms");
        let fps_unit = i18n::tr("FPS");
        let line = format!(
            "{}  •  {}: {:.1} {fps_unit}  •  1% {:.1}  •  P99 {:.1} {ms_unit}",
            r.game,
            i18n::tr("Avg FPS"),
            r.metrics.avg_fps,
            r.metrics.low1_fps,
            r.metrics.p99_ft_ms
        );
        draw::draw_text_fit(
            surf,
            text,
            pad + s(14.0),
            y + (row_h + a_body - d_body) / 2,
            pad + cw - right_reserved,
            &line,
            12.0,
            scale,
            if is_sel { FontRole::UiBold } else { FontRole::UiRegular },
            tok.text,
        );
        st.hits.push((
            HitRect {
                x: pad,
                y,
                w: (cw - right_reserved + s(6.0)).max(s(80.0)),
                h: row_h,
            },
            BenchAction::SelectRun(idx),
        ));

        let del_r = HitRect {
            x: pad + cw - s(12.0) - del_w,
            y: y + (row_h - s(28.0)) / 2,
            w: del_w,
            h: s(28.0),
        };
        if !is_sel {
            let cmp_r = HitRect {
                x: del_r.x - s(8.0) - cmp_w,
                y: y + (row_h - s(28.0)) / 2,
                w: cmp_w,
                h: s(28.0),
            };
            let cmp_lbl = if is_cmp { cmp_lbl_on } else { cmp_lbl_off };
            draw_pill_btn(
                surf,
                text,
                cmp_r,
                cmp_lbl,
                (is_cmp, false, st.hovered == Some(BenchAction::ToggleCompare(idx))),
                tok,
                scale,
            );
            st.hits.push((cmp_r, BenchAction::ToggleCompare(idx)));
        }

        draw_pill_btn(
            surf,
            text,
            del_r,
            del_lbl,
            (false, true, st.hovered == Some(BenchAction::DeleteRun(idx))),
            tok,
            scale,
        );
        st.hits.push((del_r, BenchAction::DeleteRun(idx)));
        y += row_h + s(8.0);
    }

    if !st.status_msg.is_empty() {
        surf.draw_text(
            text,
            pad,
            y + s(4.0) + a_dim,
            pad + cw,
            &st.status_msg,
            11.0,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );
        y += s(24.0);
    }

    let content_end = y + st.scroll_y + s(20.0);
    st.max_scroll = (content_end - h).max(0);
    st.scroll_y = st.scroll_y.clamp(0, st.max_scroll);
    let sb_w = s(6.0).max(4);
    let sb_pad = s(6.0);
    st.vscroll = VScrollbar::compute(
        w - sb_w - s(4.0),
        sb_pad,
        sb_w,
        (h - sb_pad * 2).max(1),
        h,
        content_end,
        st.scroll_y,
        s(28.0).max(16),
        (14.0 * scale).round() as i32,
    );
    if let Some(sb) = st.vscroll {
        let dragging = st.sb_drag_grab.is_some();
        if dragging || st.sb_hovered {
            let tr_col = mix_rgb(tok.canvas, tok.border_strong, 0.25);
            fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, sb.track_w / 2, tr_col);
        }
        let col = if dragging {
            tok.accent
        } else if st.sb_hovered {
            mix_rgb(tok.border_strong, tok.accent, 0.5)
        } else {
            tok.border_strong
        };
        fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, sb.track_w / 2, col);
    }
}

/// Open the native C6 — Titanium Neon Benchmarks Viewer window.
pub fn open_benchmarks_window(dry_run: bool) -> i32 {
    i18n::reload_active_locale();
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-overlay --benchmarks: X11 connect failed: {e}");
            return 1;
        }
    };
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let Some(mut text_eng) = TextEngine::new(None) else {
        return 1;
    };
    let th = theme::current_theme();
    text_eng.set_mode(match th.font_smoothing {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });
    let tok = ModernTokens::current(ThemeTarget::Apps);

    let min_w = (720.0 * scale).round() as u32;
    let min_h = (520.0 * scale).round() as u32;
    let def_w = (920.0 * scale).round() as u32;
    let def_h = (640.0 * scale).round() as u32;

    let geom_store = WindowGeomStore::for_app("nfua-overlay-benchmarks").ok();
    let saved = geom_store
        .as_ref()
        .and_then(|gs| gs.load("main", scale))
        .unwrap_or(SavedGeom {
            x: 140,
            y: 90,
            w: def_w,
            h: def_h,
            maximized: false,
            scale,
        });
    let (wx, wy, ww, wh) = window_geom::clamp_client_to_workarea(
        &conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h,
    );

    let Ok(win) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) else {
        return 1;
    };
    window_geom::set_window_title(&conn, win.window, i18n::tr("NFUA Overlay — Benchmarks"));
    window_geom::set_wm_class(&conn, win.window, "nfua-overlay-benchmarks", "nfua-overlay-benchmarks");

    let wm_delete = conn
        .intern_atom(false, b"WM_DELETE_WINDOW")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    let wm_protocols = conn
        .intern_atom(false, b"WM_PROTOCOLS")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    if wm_delete != 0 && wm_protocols != 0 {
        let bytes = wm_delete.to_ne_bytes();
        let _ = conn.change_property(
            x11rb::protocol::xproto::PropMode::REPLACE,
            win.window,
            wm_protocols,
            x11rb::protocol::xproto::AtomEnum::ATOM,
            32,
            1,
            &bytes,
        );
    }

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let mut state = BenchViewerState::new(settings::readonly_reason(dry_run).is_some());
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(&conn);

    render_bench_viewer(&mut surf, &mut text_eng, &mut state, &tok, scale);
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut cur_x = wx;
    let mut cur_y = wy;
    let mut pressed: Option<BenchAction> = None;
    let mut locale_watch = FileWatcher::new(&[i18n::locale_file()]).ok();
    let xfd = conn.stream().as_raw_fd();

    'evloop: loop {
        let mut dirty = false;
        if let Some(ref mut fw) = locale_watch {
            let prev = i18n::current_locale();
            if !fw.drain_changes().is_empty() && i18n::reload_active_locale() != prev {
                window_geom::set_window_title(
                    &conn,
                    win.window,
                    i18n::tr("NFUA Overlay — Benchmarks"),
                );
                dirty = true;
            }
        }
        while let Some(ev) = crate::next_x_event(&conn) {
            match ev {
                Event::Expose(_) => {
                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                }
                Event::ConfigureNotify(cfg) => {
                    let nw = (cfg.width as u32).max(1);
                    let nh = (cfg.height as u32).max(1);
                    cur_x = i32::from(cfg.x);
                    cur_y = i32::from(cfg.y);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        surf.ensure_size(&conn, cur_w, cur_h);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == wm_protocols && cm.data.as_data32()[0] == wm_delete {
                        break 'evloop;
                    }
                }
                Event::MotionNotify(m) => {
                    let (mx, my) = (i32::from(m.event_x), i32::from(m.event_y));
                    if let Some(grab) = state.sb_drag_grab {
                        if let Some(sb) = state.vscroll {
                            let ns = sb.drag_scroll(my, grab);
                            if ns != state.scroll_y {
                                state.scroll_y = ns;
                                dirty = true;
                            }
                        }
                    } else {
                        let nsb = state.vscroll.is_some_and(|sb| sb.hit_track(mx, my));
                        let nh = if nsb { None } else { state.hit_test(mx, my) };
                        if nh != state.hovered || nsb != state.sb_hovered {
                            state.hovered = nh;
                            state.sb_hovered = nsb;
                            cursors.set(
                                &conn,
                                win.window,
                                if state.hovered.is_some() {
                                    CursorKind::Pointer
                                } else {
                                    CursorKind::Arrow
                                },
                            );
                            dirty = true;
                        }
                    }
                }
                Event::LeaveNotify(_) => {
                    cursors.set(&conn, win.window, CursorKind::Arrow);
                    if state.sb_drag_grab.is_none() && (state.hovered.is_some() || state.sb_hovered) {
                        state.hovered = None;
                        state.sb_hovered = false;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    if bp.detail == 4 || bp.detail == 5 {
                        let step = (48.0 * scale).round() as i32;
                        if bp.detail == 4 {
                            state.scroll_y = (state.scroll_y - step).max(0);
                        } else {
                            state.scroll_y = (state.scroll_y + step).min(state.max_scroll);
                        }
                        dirty = true;
                    } else if bp.detail == 1 {
                        let (mx, my) = (i32::from(bp.event_x), i32::from(bp.event_y));
                        if let Some(sb) = state.vscroll {
                            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                                state.sb_drag_grab = Some(grab);
                                state.sb_hovered = true;
                                if let Some(ns) = jumped {
                                    state.scroll_y = ns;
                                }
                                dirty = true;
                                continue;
                            }
                        }
                        pressed = state.hit_test(mx, my);
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    if state.sb_drag_grab.take().is_some() {
                        dirty = true;
                        pressed = None;
                        continue;
                    }
                    let rel = state.hit_test(i32::from(br.event_x), i32::from(br.event_y));
                    if rel.is_some() && rel == pressed {
                        if let Some(a) = rel {
                            state.handle(a);
                            dirty = true;
                        }
                    }
                    pressed = None;
                }
                Event::KeyPress(kp) if pkeys.group0_keysym(kp.detail) == XK_ESCAPE => {
                    break 'evloop;
                }
                _ => {}
            }
        }
        if dirty {
            render_bench_viewer(&mut surf, &mut text_eng, &mut state, &tok, scale);
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        if crate::stop_requested() {
            break 'evloop;
        }
        let mut pfds = [
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: locale_watch.as_ref().map_or(-1, FileWatcher::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds = if pfds[1].fd >= 0 { 2 } else { 1 };
        unsafe {
            libc::poll(pfds.as_mut_ptr(), nfds, 200);
        }
    }

    if let Some(gs) = geom_store {
        let _ = gs.save(
            "main",
            SavedGeom {
                x: cur_x,
                y: cur_y,
                w: cur_w,
                h: cur_h,
                maximized: false,
                scale,
            },
        );
    }
    surf.release(&conn);
    cursors.release(&conn);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_csv_analysis_metrics_and_offscreen_viewer() {
        let _guard = crate::test_locale_guard("en");
        let mut csv = String::from(
            "os,cpu,gpu,ram,kernel,driver\nLinux,CPU,GPU,64GB,6.12,595\n\
             fps,frametime,cpu_load,gpu_load\n",
        );
        for i in 0..100 {
            let ft = if i == 99 { 25.0 } else { 5.0 };
            csv.push_str(&format!("{:.1},{:.3},25,95\n", 1000.0 / ft, ft));
        }
        let fts = parse_csv_frametimes(&csv);
        assert_eq!(fts.len(), 100);
        let m = compute_metrics(&fts).expect("metrics");
        assert_eq!(m.frames, 100);
        assert!((m.avg_fps - 192.3).abs() < 0.2);
        assert_eq!(m.low1_fps, 40.0);
        assert_eq!(m.low01_fps, 40.0);
        assert_eq!(m.min_fps, 40.0);
        assert_eq!(m.max_fps, 200.0);
        assert_eq!(m.p99_ft_ms, 5.0);
        assert_eq!(m.worst_ft_ms, 25.0);
        assert_eq!(m.stutters, 1);

        let mut surf = ShmSurface::new_offscreen(1840, 1280);
        let mut eng = TextEngine::new(None).expect("text engine");
        let tok = ModernTokens::from_mode_accent(false, "#3898ff");
        let mut st = BenchViewerState {
            runs: vec![BenchRun {
                id: "game_2026-12-01.csv".into(),
                path: PathBuf::from("/tmp/game_2026-12-01.csv"),
                game: "Arena Shooter".into(),
                label: "cap 160".into(),
                timestamp: 1000.0,
                metrics: m,
                frametimes: fts,
            }],
            selected: 0,
            compare_idx: None,
            show_fps_chart: false,
            scroll_y: 0,
            max_scroll: 0,
            vscroll: None,
            sb_drag_grab: None,
            sb_hovered: false,
            readonly: true,
            status_msg: String::new(),
            hovered: None,
            hits: Vec::new(),
        };
        render_bench_viewer(&mut surf, &mut eng, &mut st, &tok, 2.0);
        assert!(!st.hits.is_empty());
    }
}
