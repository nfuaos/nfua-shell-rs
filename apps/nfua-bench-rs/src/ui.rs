//! Native HiDPI zero-flicker MIT-SHM X11 GUI for NFUA Performance Index (`nfua-bench`).
//!
//! Styled with the official NFUA OS **C6 — Titanium Neon** Modern Design Code
//! (`nfua_common_rs::modern_ui::{ModernTokens, fill_rounded_rect, stroke_rounded_rect, draw_card, mix_rgb}`):
//! - Plush Code C geometry: `12 lpx` elevated hero & subsystem cards with crisp 12% dark-mode
//!   top specular rims, `10 lpx` inputs/combos/wells, full-pill (`999 lpx`) CTAs & badges,
//!   and glowing gradient progress bars.
//! - Responsive across `1366x768@100%`, `1920x1080@150%`, and `3840x2160@200%`.
//! - 100% parity for all 6 hardware channels, 7-tier scoring, Flex Card PNG copy/save,
//!   sanitized JSON export, opt-in leaderboard preview/upload, History & Compare,
//!   Tiers & Guide, Quick Actions, safety gates, CLI hooks, and Unix socket IPC.

use crate::assets::{self, AssetCache};
use crate::settings::{APP, DISPLAY_NAME, INDEX_VERSION, SEASON};
use crate::{
    benchmarks, card, history, privacy, proof_card, safety, scoring, settings, sysinfo, textinput,
    upload,
};
use nfua_common_rs::cli;
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, LineServer};
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, fill_rounded_rect_alpha, mix_rgb, stroke_rounded_rect,
    ModernTokens,
};
use nfua_common_rs::paths;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xkb::{self, CoreKeymap};
use serde_json::{json, Map, Value};
use std::env;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, ModMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const QUICK_ACTIONS: [(&str, &str, &[&str]); 8] = [
    ("Power Plan", "nfua-power", &[]),
    ("Game Mode", "nfua-gamemode", &[]),
    ("Disk Cleanup", "nfua-cleanup", &[]),
    ("Security", "nfua-security", &[]),
    ("Resource Monitor", "nfua-resmon", &[]),
    ("System Info", "nfua-msinfo", &[]),
    ("Task Manager", "nfua-taskmgr", &[]),
    ("System Settings", "nfua-settings", &["--page", "system"]),
];

static SIG_STOP: AtomicBool = AtomicBool::new(false);
/// Write end of the signal self-pipe (-1 until created): wakes the blocking `poll(2)` so
/// SIGTERM / SIGINT / SIGHUP exit at once even with an infinite idle timeout.
static SIG_PIPE_W: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_sig_stop(_sig: libc::c_int) {
    SIG_STOP.store(true, Ordering::Relaxed);
    let fd = SIG_PIPE_W.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: `write(2)` is async-signal-safe; the pipe is non-blocking.
        unsafe {
            libc::write(fd, b"x".as_ptr().cast(), 1);
        }
    }
}

/// Non-blocking close-on-exec self-pipe `(read, write)` for signal wakeups.
fn signal_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [-1; 2];
    // SAFETY: `pipe2` fills two new fds on success.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return None;
    }
    // SAFETY: both fds are freshly created and owned here.
    Some(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Fallback re-check period for theme / font changes when inotify is unavailable.
const THEME_POLL_MS: u64 = 500;

#[derive(Clone, Copy)]
struct Palette {
    tok: ModernTokens,
    light: bool,
    accent_hover: (u8, u8, u8),
    good: (u8, u8, u8),
    warn: (u8, u8, u8),
    bad: (u8, u8, u8),
    warn_bg: (u8, u8, u8),
    warn_border: (u8, u8, u8),
    gate_bg: (u8, u8, u8),
    gate_border: (u8, u8, u8),
    text_disabled: (u8, u8, u8),
}

fn hex(s: &str) -> (u8, u8, u8) {
    theme::hex_to_rgb(s).unwrap_or((255, 255, 255))
}

fn palette(light: bool, accent_hex: &str) -> Palette {
    let tok = ModernTokens::from_mode_accent(light, accent_hex);
    if light {
        Palette {
            tok,
            light: true,
            accent_hover: mix_rgb(tok.accent, (0, 0, 0), 0.14),
            good: mix_rgb(tok.success, (0, 0, 0), 0.28),
            warn: mix_rgb(tok.warning, (0, 0, 0), 0.34),
            bad: mix_rgb(tok.danger, (0, 0, 0), 0.12),
            warn_bg: mix_rgb(tok.card, tok.warning, 0.13),
            warn_border: mix_rgb(tok.border, tok.warning, 0.55),
            gate_bg: mix_rgb(tok.card, tok.warning, 0.17),
            gate_border: mix_rgb(tok.border, tok.warning, 0.62),
            text_disabled: mix_rgb(tok.muted, tok.card, 0.42),
        }
    } else {
        Palette {
            tok,
            light: false,
            accent_hover: mix_rgb(tok.accent, (255, 255, 255), 0.16),
            good: (0x38, 0xf2, 0xaf),
            warn: (0xff, 0xc8, 0x57),
            bad: (0xff, 0x6b, 0x6b),
            warn_bg: mix_rgb(tok.card, tok.warning, 0.16),
            warn_border: mix_rgb(tok.border, tok.warning, 0.58),
            gate_bg: mix_rgb(tok.card, tok.warning, 0.20),
            gate_border: mix_rgb(tok.border, tok.warning, 0.64),
            text_disabled: mix_rgb(tok.muted, tok.card, 0.48),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BtnStyle {
    Primary,
    Secondary,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WidgetId {
    NavTab(usize),
    QuickAction(usize),
    ThemeCombo,
    QuickBtn,
    RunBtn,
    StopBtn,
    MountCombo,
    CopyCardBtn,
    SaveCardBtn,
    SubmitBtn,
    ShareUrlLink,
    ExportJsonBtn,
    ExportProofCardBtn,
    BaseCombo,
    HistoryRow(usize),
    ExportSelectedBtn,
    ClearHistoryBtn,
    // Modal overlays
    ModalClose,
    ModalConfirm,
    ModalHandleInput,
    ModalFormFactor,
    ModalPathInput,
}

#[derive(Clone)]
struct HitRect {
    id: WidgetId,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    enabled: bool,
    cursor: CursorKind,
}

impl HitRect {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

enum BenchMsg {
    Stage(usize, usize, String),
    Done(Value),
    Failed(String),
}

enum ModalState {
    None,
    Notice {
        title: String,
        body: String,
    },
    SavePath {
        title: String,
        path: String,
        kind: SaveKind,
    },
    Submit {
        handle: String,
        form_factor_idx: usize,
        preview: String,
        size_label: String,
        scroll_lines: usize,
        uploading: bool,
        error: Option<String>,
    },
}

#[derive(Clone, Copy)]
enum SaveKind {
    FlexCard,
    SelectedCard,
    SanitizedJson,
}

const FORM_FACTORS: [(&str, &str); 4] = [
    ("Desktop", "desktop"),
    ("Laptop", "laptop"),
    ("Handheld", "handheld"),
    ("Server / VM", "server"),
];

// ---------------------------------------------------------------------------
// Modern ShmSurface + TextEngine + Mini-Pixmap Vector Drawing Helpers
// ---------------------------------------------------------------------------

fn col_rgb(c: (u8, u8, u8)) -> Color {
    Color::from_rgba8(c.0, c.1, c.2, 255)
}

fn rrect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

/// Alpha-composite a premultiplied RGBA `tiny_skia::Pixmap` onto opaque BGRA `ShmSurface`.
fn blit_pixmap_to_shm_at(surf: &mut ShmSurface, pm: &Pixmap, dst_x: i32, dst_y: i32) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let pw = pm.width() as i32;
    let ph = pm.height() as i32;
    let x0 = dst_x.max(0);
    let y0 = dst_y.max(0);
    let x1 = (dst_x + pw).min(sw);
    let y1 = (dst_y + ph).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let src = pm.data();
    let dst = surf.pixels_mut();
    for py in y0..y1 {
        let sy = (py - dst_y) as usize;
        let d_row = (py as usize) * (sw as usize) * 4;
        let s_row = sy * (pw as usize) * 4;
        for px in x0..x1 {
            let sx = (px - dst_x) as usize;
            let si = s_row + sx * 4;
            let sa = src[si + 3];
            if sa == 0 {
                continue;
            }
            let di = d_row + (px as usize) * 4;
            if sa == 255 {
                dst[di] = src[si + 2];
                dst[di + 1] = src[si + 1];
                dst[di + 2] = src[si];
                dst[di + 3] = 255;
            } else {
                let inv = 255 - (sa as u32);
                dst[di] =
                    (src[si + 2] as u32 + (dst[di] as u32 * inv + 127) / 255).min(255) as u8;
                dst[di + 1] =
                    (src[si + 1] as u32 + (dst[di + 1] as u32 * inv + 127) / 255).min(255) as u8;
                dst[di + 2] =
                    (src[si] as u32 + (dst[di + 2] as u32 * inv + 127) / 255).min(255) as u8;
                dst[di + 3] = 255;
            }
        }
    }
}

/// Bicubic-scale a cached `tiny_skia::Pixmap` and alpha-composite it onto `ShmSurface`.
fn draw_image_on_shm(surf: &mut ShmSurface, src: &Pixmap, x: i32, y: i32, w: i32, h: i32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let Some(mut tmp) = Pixmap::new(w as u32, h as u32) else {
        return;
    };
    assets::draw_image_scaled(&mut tmp, src, 0.0, 0.0, w as f32, h as f32);
    blit_pixmap_to_shm_at(surf, &tmp, x, y);
}

/// Anti-aliased horizontal linear-gradient full-pill bar on `ShmSurface` with optional neon halo.
#[allow(clippy::too_many_arguments)]
fn fill_gradient_pill(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    c0: (u8, u8, u8),
    c1: (u8, u8, u8),
    glow: bool,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = (h / 2).min(w / 2).max(0);
    if glow {
        let pad = (h / 3).clamp(1, 3);
        fill_rounded_rect_alpha(
            surf,
            x - pad,
            y - pad,
            w + pad * 2,
            h + pad * 2,
            r + pad,
            mix_rgb(c0, c1, 0.5),
            0.20,
        );
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(sw);
    let y1 = (y + h).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let rf = r as f32;
    let cx_l = x as f32 + rf;
    let cx_r = (x + w) as f32 - rf;
    let cy_t = y as f32 + rf;
    let cy_b = (y + h) as f32 - rf;
    let wf = w.max(1) as f32;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let dy = if fy < cy_t {
            cy_t - fy
        } else if fy > cy_b {
            fy - cy_b
        } else {
            0.0
        };
        let row_off = (py as usize) * (sw as usize) * 4;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let dx = if fx < cx_l {
                cx_l - fx
            } else if fx > cx_r {
                fx - cx_r
            } else {
                0.0
            };
            let cov = if dx == 0.0 || dy == 0.0 {
                1.0
            } else {
                let d = (dx * dx + dy * dy).sqrt();
                (rf + 0.5 - d).clamp(0.0, 1.0)
            };
            if cov <= 0.001 {
                continue;
            }
            let t = ((fx - x as f32) / wf).clamp(0.0, 1.0);
            let col = mix_rgb(c0, c1, t);
            let i = row_off + (px as usize) * 4;
            if cov >= 0.999 {
                buf[i] = col.2;
                buf[i + 1] = col.1;
                buf[i + 2] = col.0;
                buf[i + 3] = 255;
            } else {
                let inv = 1.0 - cov;
                buf[i] = ((buf[i] as f32) * inv + (col.2 as f32) * cov)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                buf[i + 1] = ((buf[i + 1] as f32) * inv + (col.1 as f32) * cov)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                buf[i + 2] = ((buf[i + 2] as f32) * inv + (col.0 as f32) * cov)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                buf[i + 3] = 255;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    surf: &mut ShmSurface,
    te: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
    align_h: i8, // -1 left, 0 center, 1 right
) -> i32 {
    if w <= 0 || text.is_empty() {
        return 0;
    }
    let elided = te.elide_right(text, w, logical_px, scale, role);
    let (asc, desc, _lh) = te.line_metrics(logical_px, scale, role);
    let tw = te.measure_width(&elided, logical_px, scale, role);
    let ox = match align_h {
        0 => x + (w - tw) / 2,
        1 => x + w - tw,
        _ => x,
    };
    let baseline = y + (h + asc - desc) / 2;
    surf.draw_text(te, ox, baseline, x + w, &elided, logical_px, scale, role, color)
}

#[allow(clippy::too_many_arguments)]
fn draw_text_fit(
    surf: &mut ShmSurface,
    te: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    text: &str,
    logical_px: f32,
    min_px: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
    align_h: i8,
) -> i32 {
    if w <= 0 || text.is_empty() {
        return 0;
    }
    let sz = textinput::fit_font_size(logical_px, min_px, |candidate| {
        te.measure_width(text, candidate, scale, role) <= w
    });
    draw_text(surf, te, x, y, w, h, text, sz, scale, role, color, align_h)
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped(
    surf: &mut ShmSurface,
    te: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    max_lines: usize,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
    align_h: i8,
) -> i32 {
    if w <= 0 || text.is_empty() || max_lines == 0 {
        return 0;
    }
    let mut lines: Vec<String> = Vec::new();
    for para in text.split('\n') {
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if te.measure_width(&cand, logical_px, scale, role) <= w || cur.is_empty() {
                cur = cand;
            } else {
                lines.push(cur);
                cur = word.to_string();
            }
        }
        lines.push(cur);
    }
    let (_asc, _desc, lh) = te.line_metrics(logical_px, scale, role);
    let step = lh + ((2.0 * scale).round() as i32);
    let mut drawn = 0i32;
    for (i, line) in lines.into_iter().take(max_lines).enumerate() {
        let ly = y + (i as i32) * step;
        draw_text(surf, te, x, ly, w, step, &line, logical_px, scale, role, color, align_h);
        drawn = (i as i32 + 1) * step;
    }
    drawn
}

/// Draw a bold lead-in heading followed by wrapped regular body text.
#[allow(clippy::too_many_arguments)]
fn draw_rich_bullet(
    surf: &mut ShmSurface,
    te: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    head: &str,
    body: &str,
    logical_px: f32,
    scale: f32,
    head_color: (u8, u8, u8),
    body_color: (u8, u8, u8),
) -> i32 {
    let (_asc, _desc, lh) = te.line_metrics(logical_px, scale, FontRole::UiRegular);
    let step = lh + ((2.0 * scale).round() as i32);
    let head_prefix = format!("{head} ");
    let head_w = te.measure_width(&head_prefix, logical_px, scale, FontRole::UiBold);
    draw_text(
        surf,
        te,
        x,
        y,
        head_w.min(w),
        step,
        &head_prefix,
        logical_px,
        scale,
        FontRole::UiBold,
        head_color,
        -1,
    );

    let first_rem = (w - head_w).max(0);
    let words: Vec<&str> = body.split_whitespace().collect();
    let mut wi = 0usize;
    let mut first_line = String::new();
    while wi < words.len() {
        let cand = if first_line.is_empty() {
            words[wi].to_string()
        } else {
            format!("{first_line} {}", words[wi])
        };
        if te.measure_width(&cand, logical_px, scale, FontRole::UiRegular) <= first_rem {
            first_line = cand;
            wi += 1;
        } else {
            break;
        }
    }
    if !first_line.is_empty() {
        draw_text(
            surf,
            te,
            x + head_w,
            y,
            first_rem,
            step,
            &first_line,
            logical_px,
            scale,
            FontRole::UiRegular,
            body_color,
            -1,
        );
    }
    if wi >= words.len() {
        return step;
    }
    let rest = words[wi..].join(" ");
    let rest_h = draw_wrapped(
        surf,
        te,
        x,
        y + step,
        w,
        3,
        &rest,
        logical_px,
        scale,
        FontRole::UiRegular,
        body_color,
        -1,
    );
    step + rest_h
}

/// Draw crisp 16x16-coordinate vector glyph for Quick Actions onto `ShmSurface`.
fn draw_qa_icon(surf: &mut ShmSurface, cmd: &str, x: i32, y: i32, size: i32, color: (u8, u8, u8)) {
    if size <= 0 {
        return;
    }
    let Some(mut pm) = Pixmap::new(size as u32, size as u32) else {
        return;
    };
    let s = (size as f32) / 16.0;
    let tx = Transform::from_row(s, 0.0, 0.0, s, 0.0, 0.0);
    let mut paint = Paint::default();
    paint.set_color(col_rgb(color));
    paint.anti_alias = true;
    let stroke = Stroke {
        width: 1.5,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };

    let mut pb = PathBuilder::new();
    match cmd {
        "nfua-power" => {
            pb.move_to(9.5, 1.8);
            pb.line_to(4.2, 8.8);
            pb.line_to(8.2, 8.8);
            pb.line_to(6.5, 14.2);
            pb.line_to(11.8, 7.2);
            pb.line_to(7.8, 7.2);
            pb.close();
        }
        "nfua-gamemode" => {
            if let Some(p) = rrect_path(2.0, 4.5, 12.0, 7.0, 3.0) {
                pm.stroke_path(&p, &paint, &stroke, tx, None);
            }
            pb.move_to(4.8, 8.0);
            pb.line_to(7.2, 8.0);
            pb.move_to(6.0, 6.8);
            pb.line_to(6.0, 9.2);
            pb.push_circle(10.5, 7.2, 0.6);
            pb.push_circle(11.6, 8.6, 0.6);
        }
        "nfua-cleanup" => {
            if let Some(p) = rrect_path(2.5, 8.5, 11.0, 4.8, 1.5) {
                pm.stroke_path(&p, &paint, &stroke, tx, None);
            }
            pb.move_to(4.5, 8.5);
            pb.line_to(6.0, 3.2);
            pb.line_to(10.0, 3.2);
            pb.line_to(11.5, 8.5);
        }
        "nfua-security" => {
            pb.move_to(8.0, 2.0);
            pb.line_to(13.0, 4.0);
            pb.line_to(12.2, 9.5);
            pb.line_to(8.0, 14.0);
            pb.line_to(3.8, 9.5);
            pb.line_to(3.0, 4.0);
            pb.close();
        }
        "nfua-resmon" => {
            pb.move_to(1.8, 8.5);
            pb.line_to(4.5, 8.5);
            pb.line_to(6.3, 3.5);
            pb.line_to(9.4, 12.5);
            pb.line_to(11.4, 7.2);
            pb.line_to(14.2, 7.2);
        }
        "nfua-msinfo" => {
            pb.push_circle(8.0, 8.0, 5.6);
            pb.move_to(8.0, 7.2);
            pb.line_to(8.0, 11.2);
            pb.push_circle(8.0, 4.8, 0.55);
        }
        "nfua-taskmgr" => {
            if let Some(r) = Rect::from_xywh(2.2, 2.6, 11.6, 10.8) {
                pb.push_rect(r);
            }
            pb.move_to(4.8, 11.2);
            pb.line_to(4.8, 7.6);
            pb.move_to(8.0, 11.2);
            pb.line_to(8.0, 5.0);
            pb.move_to(11.2, 11.2);
            pb.line_to(11.2, 6.4);
        }
        _ => {
            pb.push_circle(8.0, 8.0, 2.4);
            pb.push_circle(8.0, 8.0, 5.3);
        }
    }
    if let Some(path) = pb.finish() {
        pm.stroke_path(&path, &paint, &stroke, tx, None);
    }
    blit_pixmap_to_shm_at(surf, &pm, x, y);
}

fn draw_down_chevron(surf: &mut ShmSurface, cx: i32, cy: i32, half_w: f32, color: (u8, u8, u8)) {
    let box_sz = ((half_w * 2.6).ceil() as i32).max(8);
    let Some(mut pm) = Pixmap::new(box_sz as u32, box_sz as u32) else {
        return;
    };
    let mid = (box_sz as f32) * 0.5;
    let h = half_w * 0.55;
    let mut pb = PathBuilder::new();
    pb.move_to(mid - half_w, mid - h * 0.6);
    pb.line_to(mid + half_w, mid - h * 0.6);
    pb.line_to(mid, mid + h);
    pb.close();
    if let Some(p) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(col_rgb(color));
        paint.anti_alias = true;
        pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
    }
    blit_pixmap_to_shm_at(surf, &pm, cx - box_sz / 2, cy - box_sz / 2);
}

/// Draw a Code C full-pill badge with tinted background, crisp border, and centered bold text.
#[allow(clippy::too_many_arguments)]
fn draw_pill_badge(
    surf: &mut ShmSurface,
    te: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    font_lpx: f32,
    scale: f32,
    bg: (u8, u8, u8),
    border: Option<(u8, u8, u8)>,
    fg: (u8, u8, u8),
) {
    let r = ModernTokens::radius_px(999, w, h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    fill_rounded_rect(surf, x, y, w, h, r, bg);
    if let Some(bc) = border {
        stroke_rounded_rect(surf, x, y, w, h, r, bw, bc);
    }
    let pad = (8.0 * scale).round() as i32;
    draw_text_fit(
        surf,
        te,
        x + pad / 2,
        y,
        (w - pad).max(1),
        h,
        label,
        font_lpx,
        (font_lpx - 2.5).max(8.0),
        scale,
        FontRole::UiBold,
        fg,
        0,
    );
}

// ---------------------------------------------------------------------------
// Application State
// ---------------------------------------------------------------------------

struct BenchApp {
    scale: f32,
    width: u32,
    height: u32,
    active_tab: usize, // 0=Benchmark, 1=History & Compare, 2=Tiers & Guide
    theme_pin: String, // "follow" | "dark" | "light"
    theme_mode: ThemeMode,
    accent: String,

    mounts: Vec<(String, PathBuf)>,
    mount_idx: usize,
    specs_map: Map<String, Value>,
    specs_text: String,

    runs: Vec<Value>, // newest -> oldest
    current_result: Option<Value>,
    compat_baselines: Vec<(String, String)>, // (label, run_id)
    base_idx: usize,
    active_delta: Option<Value>,
    selected_hist_row: Option<usize>,
    hist_scroll: usize,
    /// History rows that fit in the table at the last render (keyboard auto-scroll).
    hist_vis_rows: usize,
    hist_sb: Option<VScrollbar>,
    modal_sb: Option<VScrollbar>,
    sb_drag: Option<(bool, i32)>,
    sb_hover: Option<bool>,

    running: bool,
    prog_step: usize,
    prog_total: usize,
    prog_label: String,
    prog_hide_at: Option<Instant>,
    cancel_flag: Arc<AtomicBool>,
    bench_rx: Option<mpsc::Receiver<BenchMsg>>,

    copy_ack_until: Option<Instant>,
    export_ack_until: Option<Instant>,
    proof_ack_until: Option<Instant>,
    gate_why: Option<String>,
    hover: Option<WidgetId>,
    hits: Vec<HitRect>,
    modal: ModalState,
    dirty: bool,
}

impl BenchApp {
    fn new(scale: f32) -> Self {
        let theme_pin = settings::load_theme();
        let snap = theme::current_theme();
        let theme_mode = resolve_theme_mode(&theme_pin, snap.mode(ThemeTarget::Apps));
        let mounts = sysinfo::storage_mounts();
        let mount_path = mounts.first().map(|(_, p)| p.as_path());
        let specs = sysinfo::collect(mount_path, None);
        let unk = i18n::tr("Unknown");
        let specs_text = format!(
            "{} · {} · {}",
            specs.get("cpu").and_then(Value::as_str).unwrap_or(unk),
            specs.get("gpu").and_then(Value::as_str).unwrap_or(unk),
            specs.get("ram").and_then(Value::as_str).unwrap_or(unk),
        );

        let mut app = Self {
            scale,
            width: (1160.0 * scale).round() as u32,
            height: (740.0 * scale).round() as u32,
            active_tab: 0,
            theme_pin,
            theme_mode,
            accent: snap.accent,
            mounts,
            mount_idx: 0,
            specs_map: specs,
            specs_text,
            runs: Vec::new(),
            current_result: history::latest(),
            compat_baselines: Vec::new(),
            base_idx: 0,
            active_delta: None,
            selected_hist_row: None,
            hist_scroll: 0,
            hist_vis_rows: 1,
            hist_sb: None,
            modal_sb: None,
            sb_drag: None,
            sb_hover: None,
            running: false,
            prog_step: 0,
            prog_total: 6,
            prog_label: i18n::tr("Idle").to_string(),
            prog_hide_at: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            bench_rx: None,
            copy_ack_until: None,
            export_ack_until: None,
            proof_ack_until: None,
            gate_why: safety::gate(),
            hover: None,
            hits: Vec::new(),
            modal: ModalState::None,
            dirty: true,
        };
        app.refresh_history();
        if let Some(res) = app.current_result.clone() {
            app.update_specs_from_result(&res);
        }
        app
    }

    fn px(&self, logical: f32) -> i32 {
        (logical * self.scale).round().max(1.0) as i32
    }

    fn pal(&self) -> Palette {
        palette(self.theme_mode == ThemeMode::Light, &self.accent)
    }

    fn refresh_localized_fields(&mut self) {
        self.gate_why = safety::gate();
        if let Some(res) = self.current_result.clone() {
            self.update_specs_from_result(&res);
        } else {
            let unk = i18n::tr("Unknown");
            self.specs_text = format!(
                "{} · {} · {}",
                self.specs_map.get("cpu").and_then(Value::as_str).unwrap_or(unk),
                self.specs_map.get("gpu").and_then(Value::as_str).unwrap_or(unk),
                self.specs_map.get("ram").and_then(Value::as_str).unwrap_or(unk),
            );
        }
        if !self.running {
            self.prog_label = i18n::tr("Idle").to_string();
        }
        self.refresh_history();
        self.dirty = true;
    }

    fn reload_theme(&mut self) {
        let snap = theme::current_theme();
        let next = resolve_theme_mode(&self.theme_pin, snap.mode(ThemeTarget::Apps));
        if next != self.theme_mode || snap.accent != self.accent {
            self.theme_mode = next;
            self.accent = snap.accent;
            self.dirty = true;
        }
    }

    fn set_theme_pin(&mut self, pin: &str) {
        self.theme_pin = pin.to_string();
        let snap = theme::current_theme();
        self.theme_mode = resolve_theme_mode(&self.theme_pin, snap.mode(ThemeTarget::Apps));
        self.accent = snap.accent;
        self.dirty = true;
    }

    fn update_specs_from_result(&mut self, res: &Value) {
        if let Some(sp) = res.get("specs").and_then(Value::as_object) {
            self.specs_map = sp.clone();
            self.specs_text = format!(
                "{} · {} · {} · {}",
                sp.get("cpu").and_then(Value::as_str).unwrap_or(""),
                sp.get("gpu").and_then(Value::as_str).unwrap_or(""),
                sp.get("ram").and_then(Value::as_str).unwrap_or(""),
                sp.get("storage").and_then(Value::as_str).unwrap_or(""),
            );
        }
    }

    fn hardware_label_for(&self, channel_key: &str) -> &str {
        match channel_key {
            "cpu_single" | "cpu_multi" => self
                .specs_map
                .get("cpu")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| i18n::tr("Processor")),
            "memory" => self
                .specs_map
                .get("ram")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| i18n::tr("System RAM")),
            "graphics_3d" => self
                .specs_map
                .get("gpu")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| i18n::tr("Graphics Adapter")),
            "storage" => self
                .specs_map
                .get("storage")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| i18n::tr("Primary Drive")),
            "desktop_media" => self
                .specs_map
                .get("display")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| i18n::tr("Display & Media")),
            _ => "",
        }
    }

    fn refresh_history(&mut self) {
        let mut all = history::load();
        all.reverse();
        self.runs = all;
        self.compat_baselines.clear();
        let ref_run = self.current_result.as_ref().or_else(|| self.runs.first());
        if let Some(cur) = ref_run {
            let cur_id = cur.get("id").and_then(Value::as_str);
            for (idx, r) in self.runs.iter().enumerate() {
                if idx == 0 && cur_id == r.get("id").and_then(Value::as_str) {
                    continue;
                }
                if history::is_compatible(cur, r) {
                    let mode_tag = if r.get("quick").and_then(Value::as_bool).unwrap_or(false) {
                        i18n::tr("Quick")
                    } else {
                        i18n::tr("Full")
                    };
                    let lbl = format!(
                        "{} [{}] ({} ELO)",
                        r.get("iso_time").and_then(Value::as_str).unwrap_or(""),
                        mode_tag,
                        scoring::format_commas(history::run_elo(r))
                    );
                    let rid = r
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.compat_baselines.push((lbl, rid));
                }
            }
        }
        if self.base_idx >= self.compat_baselines.len() {
            self.base_idx = 0;
        }
        if self.selected_hist_row.is_none() && !self.runs.is_empty() {
            self.selected_hist_row = Some(0);
        } else if let Some(sel) = self.selected_hist_row {
            if sel >= self.runs.len() {
                self.selected_hist_row = if self.runs.is_empty() { None } else { Some(0) };
            }
        }
        self.recompute_active_delta();
        self.dirty = true;
    }

    fn recompute_active_delta(&mut self) {
        let Some(ref cur) = self.current_result else {
            self.active_delta = None;
            return;
        };
        if let Some((_, ref base_id)) = self.compat_baselines.get(self.base_idx) {
            if let Some(base) = history::find_run(base_id) {
                self.active_delta = history::compare_runs(cur, &base);
                return;
            }
        }
        self.active_delta = history::compare_latest(cur.get("id").and_then(Value::as_str));
    }

    fn start_benchmark(&mut self, quick: bool) {
        if self.running {
            return;
        }
        self.running = true;
        self.prog_step = 0;
        self.prog_total = 6;
        self.prog_label = i18n::tr("Starting benchmark...").to_string();
        self.prog_hide_at = None;
        self.cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&self.cancel_flag);
        let mount_path = self.mounts.get(self.mount_idx).map(|(_, p)| p.clone());
        let (tx, rx) = mpsc::channel::<BenchMsg>();
        self.bench_rx = Some(rx);
        self.dirty = true;

        thread::spawn(move || {
            let res =
                benchmarks::run_all(quick, mount_path.as_deref(), &cancel, |idx, tot, _k, lbl| {
                    let _ = tx.send(BenchMsg::Stage(idx, tot, lbl.to_string()));
                });
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            match res {
                Ok(val) => {
                    let _ = tx.send(BenchMsg::Done(val));
                }
                Err(e) => {
                    let _ = tx.send(BenchMsg::Failed(e));
                }
            }
        });
    }

    fn cancel_active(&mut self) {
        self.cancel_flag.store(true, Ordering::Relaxed);
        self.running = false;
        self.bench_rx = None;
    }

    fn poll_benchmark(&mut self) -> bool {
        let mut changed = false;
        let mut finish_val: Option<Value> = None;
        let mut fail_msg: Option<String> = None;

        if let Some(ref rx) = self.bench_rx {
            while let Ok(msg) = rx.try_recv() {
                changed = true;
                match msg {
                    BenchMsg::Stage(idx, tot, lbl) => {
                        self.prog_step = idx.saturating_sub(1);
                        self.prog_total = tot;
                        self.prog_label = format!("{idx}/{tot}: {lbl}...");
                    }
                    BenchMsg::Done(v) => {
                        finish_val = Some(v);
                    }
                    BenchMsg::Failed(e) => {
                        fail_msg = Some(e);
                    }
                }
            }
        }

        if let Some(full) = finish_val {
            self.running = false;
            self.bench_rx = None;
            let saved = if safety::can_save_history(&history::path()) {
                history::save_run(&full).unwrap_or(full)
            } else {
                full
            };
            self.update_specs_from_result(&saved);
            self.current_result = Some(saved);
            self.prog_step = 6;
            self.prog_label = i18n::tr("Completed!").to_string();
            self.prog_hide_at = Some(Instant::now() + Duration::from_millis(1400));
            self.refresh_history();
            self.dirty = true;
            return true;
        }

        if let Some(err) = fail_msg {
            self.running = false;
            self.bench_rx = None;
            self.prog_hide_at = None;
            self.modal = ModalState::Notice {
                title: i18n::tr(DISPLAY_NAME).to_string(),
                body: format!("{}\n{err}", i18n::tr("Error")),
            };
            self.dirty = true;
            return true;
        }

        let now = Instant::now();
        if let Some(t) = self.prog_hide_at {
            if now >= t {
                self.prog_hide_at = None;
                self.dirty = true;
                changed = true;
            }
        }
        if let Some(t) = self.copy_ack_until {
            if now >= t {
                self.copy_ack_until = None;
                self.dirty = true;
                changed = true;
            }
        }
        if let Some(t) = self.export_ack_until {
            if now >= t {
                self.export_ack_until = None;
                self.dirty = true;
                changed = true;
            }
        }
        if let Some(t) = self.proof_ack_until {
            if now >= t {
                self.proof_ack_until = None;
                self.dirty = true;
                changed = true;
            }
        }
        changed
    }

    fn show_progress_row(&self) -> bool {
        self.running || self.prog_hide_at.is_some()
    }

    fn status_json(&self) -> String {
        let snap = theme::current_theme();
        let latest = self.current_result.as_ref();
        let score = latest.map(history::run_elo);
        let tier = latest.and_then(|r| r.get("tier")).and_then(Value::as_str);
        let wp = latest
            .and_then(|r| r.get("world_percentile"))
            .and_then(Value::as_i64);
        let mut st = Map::new();
        st.insert("running".into(), json!(true));
        st.insert("pid".into(), json!(std::process::id()));
        st.insert("visible".into(), json!(true));
        st.insert("index_version".into(), json!(INDEX_VERSION));
        st.insert("season".into(), json!(SEASON));
        st.insert("history_count".into(), json!(self.runs.len()));
        st.insert("latest_score".into(), json!(score));
        st.insert("latest_tier".into(), json!(tier));
        st.insert("world_percentile".into(), json!(wp));
        st.insert("theme_mode".into(), json!(self.theme_mode.as_str()));
        st.insert("theme_setting".into(), json!(self.theme_pin));
        st.insert(
            "theme_source".into(),
            json!(if self.theme_pin == "follow" {
                "shell"
            } else {
                "app"
            }),
        );
        st.insert("theme_has_light".into(), json!(true));
        st.insert("accent".into(), json!(snap.accent));
        st.insert("settings".into(), Value::Object(settings::load()));
        serde_json::to_string(&Value::Object(st)).unwrap_or_else(|_| "{}".into())
    }

    // -----------------------------------------------------------------------
    // Full Frame Renderer (Direct Modern C6 Titanium Neon on ShmSurface)
    // -----------------------------------------------------------------------

    fn render(&mut self, te: &mut TextEngine, cache: &mut AssetCache, surf: &mut ShmSurface) {
        let w = self.width.max(1) as i32;
        let h = self.height.max(1) as i32;
        let pal = self.pal();
        let tok = pal.tok;
        let s = self.scale;
        let px = |v: f32| -> i32 { (v * s).round().max(1.0) as i32 };
        let bw = px(1.0);
        self.hits.clear();
        self.hist_sb = None;
        self.modal_sb = None;
        surf.clear(tok.canvas);

        // 1. Left Sidebar (224 lpx)
        let side_w = px(224.0);
        surf.fill_rect(0, 0, side_w, h, tok.sidebar);
        surf.fill_rect(side_w - bw, 0, bw, h, tok.border);

        let pad_x = px(12.0);
        let inner_w = side_w - pad_x * 2;
        let mut sy = px(14.0);

        // Brand Header Row (brand PNG without rounded squircle wrapper)
        let brand_sz = px(28.0);
        if let Some(brand_pm) = cache.brand() {
            draw_image_on_shm(surf, brand_pm, pad_x, sy, brand_sz, brand_sz);
        }
        draw_text_fit(
            surf,
            te,
            pad_x + brand_sz + px(10.0),
            sy - px(2.0),
            inner_w - brand_sz - px(10.0),
            px(18.0),
            i18n::tr("NFUA Index"),
            15.5,
            11.5,
            s,
            FontRole::UiBold,
            tok.text,
            -1,
        );
        draw_text(
            surf,
            te,
            pad_x + brand_sz + px(10.0),
            sy + px(16.0),
            inner_w - brand_sz - px(10.0),
            px(14.0),
            i18n::tr(SEASON),
            10.0,
            s,
            FontRole::UiRegular,
            tok.muted,
            -1,
        );
        sy += brand_sz + px(16.0);

        // 3 Navigation Tabs (Code C rounded tiles + 4 lpx left neon accent bar)
        let nav_labels = [
            i18n::tr("Benchmark"),
            i18n::tr("History & Compare"),
            i18n::tr("Tiers & Guide"),
        ];
        let nav_h = px(36.0);
        let nav_gap = px(4.0);
        let nav_r = ModernTokens::radius_px(tok.r_tile, inner_w, nav_h, s);
        let bar_w = px(tok.accent_bar_w as f32);

        for (idx, lbl) in nav_labels.iter().enumerate() {
            let is_sel = self.active_tab == idx;
            let is_hov = self.hover == Some(WidgetId::NavTab(idx));
            if is_sel {
                fill_rounded_rect(surf, pad_x, sy, inner_w, nav_h, nav_r, tok.accent_soft);
                stroke_rounded_rect(
                    surf,
                    pad_x,
                    sy,
                    inner_w,
                    nav_h,
                    nav_r,
                    bw,
                    mix_rgb(tok.border, tok.accent, 0.45),
                );
                let bar_h = nav_h - px(12.0);
                let bar_r = (bar_w / 2).max(1);
                fill_rounded_rect(
                    surf,
                    pad_x + px(3.0),
                    sy + (nav_h - bar_h) / 2,
                    bar_w,
                    bar_h,
                    bar_r,
                    tok.accent,
                );
            } else if is_hov {
                fill_rounded_rect(surf, pad_x, sy, inner_w, nav_h, nav_r, tok.hover);
            }
            let fg = if is_sel {
                if pal.light {
                    mix_rgb(tok.accent, (0, 0, 0), 0.24)
                } else {
                    tok.text
                }
            } else {
                tok.text
            };
            let role = if is_sel {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            draw_text_fit(
                surf,
                te,
                pad_x + px(14.0),
                sy,
                inner_w - px(22.0),
                nav_h,
                lbl,
                12.5,
                10.0,
                s,
                role,
                fg,
                -1,
            );
            self.hits.push(HitRect {
                id: WidgetId::NavTab(idx),
                x: pad_x,
                y: sy,
                w: inner_w,
                h: nav_h,
                enabled: true,
                cursor: CursorKind::Pointer,
            });
            sy += nav_h + nav_gap;
        }

        // Subtle sidebar divider
        sy += px(8.0);
        surf.fill_rect(pad_x, sy, inner_w, bw, tok.border);
        sy += px(10.0);

        // QUICK ACTIONS
        draw_text_fit(
            surf,
            te,
            pad_x + px(6.0),
            sy,
            inner_w - px(6.0),
            px(16.0),
            i18n::tr("QUICK ACTIONS"),
            10.0,
            8.5,
            s,
            FontRole::UiBold,
            tok.muted,
            -1,
        );
        sy += px(20.0);

        // Bottom Theme Selector reserved height (so Quick Actions never collide on short screens)
        let th_h = px(32.0);
        let th_y = h - px(12.0) - th_h;
        let avail_qa = (th_y - px(10.0) - sy).max(px(160.0));
        let qa_gap = px(3.0);
        let qa_h = ((avail_qa - qa_gap * 7) / 8).clamp(px(24.0), px(31.0));
        let qa_ic = px(15.0);
        let qa_r = ModernTokens::radius_px(tok.r_tile, inner_w, qa_h, s);

        for (idx, (lbl, cmd, _args)) in QUICK_ACTIONS.iter().enumerate() {
            if sy + qa_h > th_y - px(6.0) {
                break;
            }
            let is_hov = self.hover == Some(WidgetId::QuickAction(idx));
            if is_hov {
                fill_rounded_rect(surf, pad_x, sy, inner_w, qa_h, qa_r, tok.hover);
            }
            let ic_col = if is_hov { tok.accent } else { tok.muted };
            draw_qa_icon(
                surf,
                cmd,
                pad_x + px(9.0),
                sy + (qa_h - qa_ic) / 2,
                qa_ic,
                ic_col,
            );
            draw_text_fit(
                surf,
                te,
                pad_x + px(9.0) + qa_ic + px(8.0),
                sy,
                inner_w - px(24.0) - qa_ic,
                qa_h,
                i18n::tr(lbl),
                12.0,
                9.5,
                s,
                FontRole::UiRegular,
                tok.text,
                -1,
            );
            self.hits.push(HitRect {
                id: WidgetId::QuickAction(idx),
                x: pad_x,
                y: sy,
                w: inner_w,
                h: qa_h,
                enabled: true,
                cursor: CursorKind::Pointer,
            });
            sy += qa_h + qa_gap;
        }

        // Bottom Theme Selector
        let th_lbl_txt = i18n::tr("Theme");
        let th_lbl_w = (te.measure_width(th_lbl_txt, 11.0, s, FontRole::UiRegular) + px(6.0))
            .clamp(px(44.0), px(74.0));
        draw_text(
            surf,
            te,
            pad_x,
            th_y,
            th_lbl_w,
            th_h,
            th_lbl_txt,
            11.0,
            s,
            FontRole::UiRegular,
            tok.muted,
            -1,
        );
        let cb_x = pad_x + th_lbl_w + px(4.0);
        let cb_w = inner_w - th_lbl_w - px(4.0);
        let theme_label = match self.theme_pin.as_str() {
            "dark" => i18n::tr("Dark"),
            "light" => i18n::tr("Light"),
            _ => i18n::tr("Follow Shell"),
        };
        self.draw_combo(
            surf,
            te,
            cb_x,
            th_y,
            cb_w,
            th_h,
            theme_label,
            WidgetId::ThemeCombo,
            pal,
        );

        // 2. Right Panel
        let rx = side_w + px(18.0);
        let rw = w - side_w - px(36.0);
        let mut ry = px(14.0);

        // Optional Agent Gate Banner
        if let Some(ref why) = self.gate_why {
            let gh = px(30.0);
            let gr = ModernTokens::radius_px(tok.r_input, rw, gh, s);
            fill_rounded_rect(surf, rx, ry, rw, gh, gr, pal.gate_bg);
            stroke_rounded_rect(surf, rx, ry, rw, gh, gr, bw, pal.gate_border);
            draw_text(
                surf,
                te,
                rx + px(12.0),
                ry,
                rw - px(24.0),
                gh,
                why,
                11.5,
                s,
                FontRole::UiBold,
                pal.warn,
                -1,
            );
            ry += gh + px(10.0);
        }

        // Header Row 1: Title + Version Pill + Quick Run / Run / Stop Pill CTAs
        let hdr_h = px(36.0);
        let btn_h = px(32.0);
        let btn_y = ry + (hdr_h - btn_h) / 2;

        let disp_name = i18n::tr(DISPLAY_NAME);
        let quick_lbl = i18n::tr("Quick Run (~2 s)");
        let primary_lbl = if self.running {
            i18n::tr("Stop Benchmark")
        } else {
            i18n::tr("Run Full Benchmark")
        };
        let run_w = (te.measure_width(primary_lbl, 12.0, s, FontRole::UiBold) + px(30.0))
            .min(rw * 38 / 100);
        let quick_w = (te.measure_width(quick_lbl, 12.0, s, FontRole::UiRegular) + px(26.0))
            .min(rw * 28 / 100);
        let run_x = rx + rw - run_w;
        let quick_x = run_x - px(8.0) - quick_w;

        let ver_w = te.measure_width(INDEX_VERSION, 10.5, s, FontRole::UiBold) + px(22.0);
        let ver_h = px(24.0);
        let ver_y = ry + (hdr_h - ver_h) / 2;
        let avail_hdr_left = (quick_x - rx - px(12.0)).max(px(140.0));
        let title_sz = textinput::fit_font_size(20.5, 14.5, |sz| {
            te.measure_width(disp_name, sz, s, FontRole::UiBold) + px(4.0) <= avail_hdr_left
        });
        let raw_title_w = te.measure_width(disp_name, title_sz, s, FontRole::UiBold) + px(4.0);
        let show_ver_pill = avail_hdr_left >= raw_title_w + ver_w + px(10.0);
        let title_draw_w = if show_ver_pill {
            raw_title_w
        } else {
            avail_hdr_left
        };

        draw_text(
            surf,
            te,
            rx,
            ry,
            title_draw_w,
            hdr_h,
            disp_name,
            title_sz,
            s,
            FontRole::UiBold,
            tok.text,
            -1,
        );

        if show_ver_pill {
            let ver_x = rx + raw_title_w + px(10.0);
            let ver_fg = if pal.light {
                mix_rgb(tok.accent, (0, 0, 0), 0.20)
            } else {
                tok.accent
            };
            draw_pill_badge(
                surf,
                te,
                ver_x,
                ver_y,
                ver_w,
                ver_h,
                INDEX_VERSION,
                10.5,
                s,
                tok.accent_soft,
                Some(mix_rgb(tok.border, tok.accent, 0.65)),
                ver_fg,
            );
        }

        self.draw_button(
            surf,
            te,
            quick_x,
            btn_y,
            quick_w,
            btn_h,
            quick_lbl,
            BtnStyle::Secondary,
            !self.running,
            WidgetId::QuickBtn,
            pal,
        );
        if self.running {
            self.draw_button(
                surf,
                te,
                run_x,
                btn_y,
                run_w,
                btn_h,
                primary_lbl,
                BtnStyle::Danger,
                true,
                WidgetId::StopBtn,
                pal,
            );
        } else {
            self.draw_button(
                surf,
                te,
                run_x,
                btn_y,
                run_w,
                btn_h,
                primary_lbl,
                BtnStyle::Primary,
                true,
                WidgetId::RunBtn,
                pal,
            );
        }
        ry += hdr_h + px(8.0);

        // Header Row 2: Hardware Subtitle + Storage Mount ComboBox
        let sub_h = px(30.0);
        let mount_lbl = self
            .mounts
            .get(self.mount_idx)
            .map(|(l, _)| i18n::tr_dyn(l).into_owned())
            .unwrap_or_else(|| i18n::tr("System (/)").to_string());
        let mount_w = (te.measure_width(&mount_lbl, 11.5, s, FontRole::UiRegular) + px(40.0))
            .max(px(210.0))
            .min(px(330.0));
        let mount_x = rx + rw - mount_w;
        draw_text(
            surf,
            te,
            rx,
            ry,
            (mount_x - rx - px(12.0)).max(100),
            sub_h,
            &self.specs_text,
            11.5,
            s,
            FontRole::UiRegular,
            tok.muted,
            -1,
        );
        self.draw_combo(
            surf,
            te,
            mount_x,
            ry,
            mount_w,
            sub_h,
            &mount_lbl,
            WidgetId::MountCombo,
            pal,
        );
        ry += sub_h + px(10.0);

        // Optional CPU Load Warning Banner
        if let Some(warn_txt) = self
            .current_result
            .as_ref()
            .and_then(|r| r.get("load_warning"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let wh = px(30.0);
            let wr = ModernTokens::radius_px(tok.r_input, rw, wh, s);
            fill_rounded_rect(surf, rx, ry, rw, wh, wr, pal.warn_bg);
            stroke_rounded_rect(surf, rx, ry, rw, wh, wr, bw, pal.warn_border);
            draw_text(
                surf,
                te,
                rx + px(12.0),
                ry,
                rw - px(24.0),
                wh,
                warn_txt,
                11.5,
                s,
                FontRole::UiBold,
                pal.warn,
                -1,
            );
            ry += wh + px(10.0);
        }

        // Optional Live Progress Card with glowing gradient progress bar
        if self.show_progress_row() {
            let ph = px(38.0);
            draw_card(surf, rx, ry, rw, ph, s, &tok);
            let lbl_w = (rw * 38 / 100).max(px(180.0));
            draw_text(
                surf,
                te,
                rx + px(14.0),
                ry,
                lbl_w - px(14.0),
                ph,
                &self.prog_label,
                12.0,
                s,
                FontRole::UiBold,
                tok.text,
                -1,
            );
            let step_txt = format!("{} / {}", self.prog_step, self.prog_total.max(1));
            let step_w = te.measure_width(&step_txt, 10.5, s, FontRole::UiBold) + px(18.0);
            let step_h = px(22.0);
            let step_x = rx + rw - px(12.0) - step_w;
            draw_pill_badge(
                surf,
                te,
                step_x,
                ry + (ph - step_h) / 2,
                step_w,
                step_h,
                &step_txt,
                10.5,
                s,
                tok.accent_soft,
                Some(mix_rgb(tok.border, tok.accent, 0.55)),
                if pal.light {
                    mix_rgb(tok.accent, (0, 0, 0), 0.20)
                } else {
                    tok.accent
                },
            );

            let bx = rx + lbl_w + px(10.0);
            let bar_w_px = (step_x - bx - px(12.0)).max(px(60.0));
            let bh = px(9.0);
            let by = ry + (ph - bh) / 2;
            let br = ModernTokens::radius_px(tok.r_pill, bar_w_px, bh, s);
            fill_rounded_rect(surf, bx, by, bar_w_px, bh, br, tok.card2);
            let frac = (self.prog_step as f32 / self.prog_total.max(1) as f32).clamp(0.0, 1.0);
            if frac > 0.0 {
                let fw = ((bar_w_px as f32 * frac).round() as i32).max(bh);
                fill_gradient_pill(surf, bx, by, fw, bh, tok.accent, pal.good, !pal.light);
            }
            ry += ph + px(10.0);
        }

        // 3. Active Page Content
        let content_h = (h - ry - px(14.0)).max(px(200.0));
        match self.active_tab {
            0 => self.render_overview_page(surf, te, cache, rx, ry, rw, content_h, pal),
            1 => self.render_history_page(surf, te, rx, ry, rw, content_h, pal),
            _ => self.render_tiers_page(surf, te, cache, rx, ry, rw, content_h, pal),
        }

        // 4. Optional Modal Dialog Overlay (takes precedence over background hits)
        if !matches!(self.modal, ModalState::None) {
            self.render_modal(surf, te, w, h, pal);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_overview_page(
        &mut self,
        surf: &mut ShmSurface,
        te: &mut TextEngine,
        cache: &mut AssetCache,
        rx: i32,
        ry: i32,
        rw: i32,
        rh: i32,
        pal: Palette,
    ) {
        let tok = pal.tok;
        let s = self.scale;
        let px = |v: f32| -> i32 { (v * s).round().max(1.0) as i32 };
        let bw = px(1.0);
        let gap = px(14.0);
        let hero_w = ((rw - gap) * 37 / 100).clamp(px(306.0), px(420.0)).min(rw / 2);
        let left_w = rw - gap - hero_w;
        let hero_x = rx + left_w + gap;

        let empty = Map::new();
        let cats = self
            .current_result
            .as_ref()
            .and_then(|r| r.get("categories"))
            .and_then(Value::as_object);
        let d_cats = self
            .active_delta
            .as_ref()
            .and_then(|d| d.get("categories"))
            .and_then(Value::as_object);
        let weak_obj = self
            .current_result
            .as_ref()
            .and_then(|r| r.get("weakest"))
            .and_then(Value::as_object);
        let weak_balanced = weak_obj
            .and_then(|w| w.get("balanced"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let weak_key = if weak_balanced {
            None
        } else {
            weak_obj.and_then(|w| w.get("key")).and_then(Value::as_str)
        };

        // Left: Responsive 2x3 Subsystem Metric Cards (auto-fallback to 1x6 on narrow/very short viewports)
        let use_grid = left_w >= px(460.0) && rh >= px(390.0);
        if use_grid {
            let g_gap = px(10.0);
            let col_w = (left_w - g_gap) / 2;
            let row_h = ((rh - g_gap * 2) / 3).min(px(230.0));
            let icon_well_sz = if row_h >= px(155.0) {
                px(36.0)
            } else {
                px(30.0)
            };
            let icon_sz = (icon_well_sz - px(8.0)).max(px(18.0));

            for (idx, key) in scoring::CATEGORY_ORDER.iter().enumerate() {
                let col = (idx % 2) as i32;
                let row_i = (idx / 2) as i32;
                let cx = rx + col * (col_w + g_gap);
                let cy = ry + row_i * (row_h + g_gap);
                let cw = if col == 1 { rx + left_w - cx } else { col_w };

                let st = scoring::part_style(key);
                let gs = hex(st.grad_start);
                let ge = hex(st.grad_end);
                let score_col = if pal.light {
                    mix_rgb(gs, (0, 0, 0), 0.12)
                } else {
                    hex(st.text_hex)
                };
                let is_weak = weak_key == Some(*key);

                // Code C elevated card
                draw_card(surf, cx, cy, cw, row_h, s, &tok);
                if is_weak {
                    let r_c = ModernTokens::radius_px(tok.r_card, cw, row_h, s);
                    stroke_rounded_rect(
                        surf,
                        cx,
                        cy,
                        cw,
                        row_h,
                        r_c,
                        bw,
                        mix_rgb(tok.border, pal.warn, 0.55),
                    );
                }

                // Crisp left channel accent bar (4 lpx)
                let strip_w = px(tok.accent_bar_w as f32);
                let strip_h = row_h - px(24.0);
                fill_rounded_rect(
                    surf,
                    cx + px(6.0),
                    cy + px(12.0),
                    strip_w,
                    strip_h,
                    (strip_w / 2).max(1),
                    gs,
                );

                let in_x = cx + px(6.0) + strip_w + px(10.0);
                let in_w = (cx + cw - px(12.0)) - in_x;
                let pad_top = px(12.0);

                // Tinted icon well + bicubic part icon
                let well_r = ModernTokens::radius_px(tok.r_tile, icon_well_sz, icon_well_sz, s);
                let well_bg = mix_rgb(tok.card, gs, if pal.light { 0.12 } else { 0.18 });
                fill_rounded_rect(surf, in_x, cy + pad_top, icon_well_sz, icon_well_sz, well_r, well_bg);
                stroke_rounded_rect(
                    surf,
                    in_x,
                    cy + pad_top,
                    icon_well_sz,
                    icon_well_sz,
                    well_r,
                    bw,
                    mix_rgb(tok.border, gs, 0.35),
                );
                if let Some(ipm) = cache.part(st.icon, icon_sz as u32) {
                    draw_image_on_shm(
                        surf,
                        ipm,
                        in_x + (icon_well_sz - icon_sz) / 2,
                        cy + pad_top + (icon_well_sz - icon_sz) / 2,
                        icon_sz,
                        icon_sz,
                    );
                }

                // Title + Hardware Label
                let hdr_x = in_x + icon_well_sz + px(10.0);
                let hdr_w = (in_x + in_w - hdr_x).max(40);
                draw_text_fit(
                    surf,
                    te,
                    hdr_x,
                    cy + pad_top,
                    hdr_w,
                    px(18.0),
                    i18n::tr(st.title),
                    13.0,
                    10.0,
                    s,
                    FontRole::UiBold,
                    tok.text,
                    -1,
                );
                let hw_lbl = self.hardware_label_for(key).to_string();
                draw_text(
                    surf,
                    te,
                    hdr_x,
                    cy + pad_top + px(18.0),
                    hdr_w,
                    px(15.0),
                    &hw_lbl,
                    10.5,
                    s,
                    FontRole::UiRegular,
                    tok.muted,
                    -1,
                );

                // Score Readout Row (big bold tabular ELO + delta/limiting pill)
                let row = cats.and_then(|c| c.get(*key)).and_then(Value::as_object);
                let elo = row
                    .and_then(|r| r.get("elo").or_else(|| r.get("points")))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let summary = row
                    .and_then(|r| r.get("summary"))
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| i18n::tr("Ready to benchmark"));

                let bar_h = px(8.0);
                let bar_y = cy + row_h - px(12.0) - bar_h;
                let sum_h = px(16.0);
                let sum_y = bar_y - px(6.0) - sum_h;
                let score_h = px(28.0);
                let score_y = (cy + pad_top + icon_well_sz + ((sum_y - (cy + pad_top + icon_well_sz) - score_h) / 2))
                    .max(cy + pad_top + icon_well_sz + px(4.0));

                if row.is_some() {
                    let num_txt = scoring::format_commas(elo);
                    let num_w = te.measure_width(&num_txt, 21.0, s, FontRole::UiBold) + px(2.0);
                    draw_text(
                        surf,
                        te,
                        in_x,
                        score_y,
                        num_w,
                        score_h,
                        &num_txt,
                        21.0,
                        s,
                        FontRole::UiBold,
                        score_col,
                        -1,
                    );
                    let elo_w = te.measure_width("ELO", 10.5, s, FontRole::UiBold) + px(4.0);
                    draw_text(
                        surf,
                        te,
                        in_x + num_w + px(4.0),
                        score_y + px(6.0),
                        elo_w,
                        score_h - px(6.0),
                        "ELO",
                        10.5,
                        s,
                        FontRole::UiBold,
                        tok.muted,
                        -1,
                    );
                } else {
                    draw_text(
                        surf,
                        te,
                        in_x,
                        score_y,
                        px(60.0),
                        score_h,
                        "—",
                        21.0,
                        s,
                        FontRole::UiBold,
                        tok.muted,
                        -1,
                    );
                }

                // Right-aligned Delta Pill (or Limiting pill if no delta)
                let mut badge_drawn = false;
                if let Some(drow) = d_cats.and_then(|d| d.get(*key)).and_then(Value::as_object) {
                    let d_elo = drow.get("delta_elo").and_then(Value::as_i64).unwrap_or(0);
                    if d_elo != 0 {
                        if let Some(dp) = drow.get("delta_pct").and_then(Value::as_f64) {
                            let sign = if dp > 0.0 { "+" } else { "" };
                            let arrow = if dp >= 0.0 { "▲" } else { "▼" };
                            let d_txt = format!("{arrow} {sign}{dp:.1}%");
                            let dw = te.measure_width(&d_txt, 10.0, s, FontRole::UiBold) + px(14.0);
                            let dh = px(20.0);
                            let dc = if dp >= 0.0 { pal.good } else { pal.bad };
                            let dbg = mix_rgb(tok.card, dc, if pal.light { 0.14 } else { 0.18 });
                            draw_pill_badge(
                                surf,
                                te,
                                in_x + in_w - dw,
                                score_y + (score_h - dh) / 2,
                                dw,
                                dh,
                                &d_txt,
                                10.0,
                                s,
                                dbg,
                                Some(mix_rgb(tok.border, dc, 0.50)),
                                dc,
                            );
                            badge_drawn = true;
                        }
                    }
                }
                if !badge_drawn && is_weak {
                    let w_txt = i18n::tr("Limiting");
                    let ww = te.measure_width(w_txt, 9.5, s, FontRole::UiBold) + px(14.0);
                    let wh = px(19.0);
                    draw_pill_badge(
                        surf,
                        te,
                        in_x + in_w - ww,
                        score_y + (score_h - wh) / 2,
                        ww,
                        wh,
                        w_txt,
                        9.5,
                        s,
                        pal.warn_bg,
                        Some(pal.warn_border),
                        pal.warn,
                    );
                }

                // Raw metric summary line
                draw_text(
                    surf,
                    te,
                    in_x,
                    sum_y,
                    in_w,
                    sum_h,
                    summary,
                    11.0,
                    s,
                    FontRole::UiRegular,
                    tok.muted,
                    -1,
                );

                // Rounded gradient progress bar
                let track_r = ModernTokens::radius_px(tok.r_pill, in_w, bar_h, s);
                fill_rounded_rect(surf, in_x, bar_y, in_w, bar_h, track_r, tok.card2);
                if elo > 0 {
                    let frac = (elo as f32 / scoring::ELO_BAR_MAX as f32).clamp(0.03, 1.0);
                    let fw = ((in_w as f32 * frac).round() as i32).max(bar_h);
                    fill_gradient_pill(surf, in_x, bar_y, fw, bar_h, gs, ge, !pal.light);
                }
            }
        } else {
            // Compact 1x6 stack fallback for narrow/short viewports
            let card_gap = px(7.0);
            let card_h = ((rh - card_gap * 5) / 6).clamp(px(58.0), px(88.0));
            let mut cy = ry;
            for key in scoring::CATEGORY_ORDER {
                let st = scoring::part_style(key);
                let gs = hex(st.grad_start);
                let ge = hex(st.grad_end);
                let score_col = if pal.light {
                    mix_rgb(gs, (0, 0, 0), 0.12)
                } else {
                    hex(st.text_hex)
                };

                draw_card(surf, rx, cy, left_w, card_h, s, &tok);
                let strip_w = px(tok.accent_bar_w as f32);
                fill_rounded_rect(
                    surf,
                    rx + px(6.0),
                    cy + px(8.0),
                    strip_w,
                    card_h - px(16.0),
                    (strip_w / 2).max(1),
                    gs,
                );

                let icon_sz = px(32.0).min(card_h - px(16.0));
                let icon_x = rx + px(6.0) + strip_w + px(8.0);
                let icon_y = cy + (card_h - icon_sz) / 2;
                if let Some(ipm) = cache.part(st.icon, icon_sz as u32) {
                    draw_image_on_shm(surf, ipm, icon_x, icon_y, icon_sz, icon_sz);
                }

                let tx = icon_x + icon_sz + px(10.0);
                let tw = (rx + left_w - px(12.0)) - tx;
                let row = cats.and_then(|c| c.get(key)).and_then(Value::as_object);
                let elo = row
                    .and_then(|r| r.get("elo").or_else(|| r.get("points")))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let pts_txt = if row.is_some() {
                    format!("{} ELO", scoring::format_commas(elo))
                } else {
                    "—".to_string()
                };
                let summary = row
                    .and_then(|r| r.get("summary"))
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| i18n::tr("Ready to benchmark"));

                let top_y = cy + px(6.0);
                let top_h = px(18.0);
                let pts_w = te.measure_width(&pts_txt, 14.0, s, FontRole::UiBold) + px(4.0);
                draw_text(
                    surf,
                    te,
                    tx + tw - pts_w,
                    top_y,
                    pts_w,
                    top_h,
                    &pts_txt,
                    14.0,
                    s,
                    FontRole::UiBold,
                    score_col,
                    1,
                );
                draw_text_fit(
                    surf,
                    te,
                    tx,
                    top_y,
                    (tw - pts_w - px(8.0)).max(60),
                    top_h,
                    i18n::tr(st.title),
                    13.0,
                    10.0,
                    s,
                    FontRole::UiBold,
                    tok.text,
                    -1,
                );
                draw_text(
                    surf,
                    te,
                    tx,
                    top_y + top_h + px(1.0),
                    tw,
                    px(15.0),
                    summary,
                    10.5,
                    s,
                    FontRole::UiRegular,
                    tok.muted,
                    -1,
                );

                let bar_h = px(7.0);
                let bar_y = cy + card_h - px(8.0) - bar_h;
                let track_r = ModernTokens::radius_px(tok.r_pill, tw, bar_h, s);
                fill_rounded_rect(surf, tx, bar_y, tw, bar_h, track_r, tok.card2);
                if elo > 0 {
                    let frac = (elo as f32 / scoring::ELO_BAR_MAX as f32).clamp(0.03, 1.0);
                    let fw = ((tw as f32 * frac).round() as i32).max(bar_h);
                    fill_gradient_pill(surf, tx, bar_y, fw, bar_h, gs, ge, !pal.light);
                }

                cy += card_h + card_gap;
            }
        }

        // Right: Dramatic Hero Index Score Card
        draw_card(surf, hero_x, ry, hero_w, rh, s, &tok);

        let has_res = self.current_result.is_some();
        let total_elo = self
            .current_result
            .as_ref()
            .map(history::run_elo)
            .unwrap_or(0);
        let tier_name = self
            .current_result
            .as_ref()
            .and_then(|r| r.get("tier"))
            .and_then(Value::as_str)
            .unwrap_or("Office PC")
            .to_string();
        let t_info = scoring::tier_info(&tier_name);
        let t_col = hex(t_info.color);
        let t_hi = hex(t_info.highlight);
        let hero_accent = if has_res { t_col } else { tok.accent };

        // Subtle tier-colored outer accent rim on dark C6 Titanium Neon Hero Card
        let hero_r = ModernTokens::radius_px(tok.r_card, hero_w, rh, s);
        if has_res {
            stroke_rounded_rect(
                surf,
                hero_x,
                ry,
                hero_w,
                rh,
                hero_r,
                bw,
                mix_rgb(tok.border, hero_accent, if pal.light { 0.35 } else { 0.45 }),
            );
        }

        let hpad = px(16.0);
        let h_in_x = hero_x + hpad;
        let h_in_w = hero_w - hpad * 2;

        // Precompute bottom action button stack height so upper hero elements NEVER collide!
        let ab_h = px(31.0);
        let ab_gap = px(7.0);
        let share_url = self
            .current_result
            .as_ref()
            .and_then(|r| r.get("share_url"))
            .and_then(Value::as_str)
            .map(|u| upload::sanitize_share_url(Some(u)))
            .filter(|u| !u.is_empty());

        let mut btn_y = ry + rh - px(14.0) - ab_h;
        let proof_lbl = if self.proof_ack_until.is_some() {
            i18n::tr("Proof Card Saved ✓")
        } else {
            i18n::tr("Export Proof Card PNG")
        };
        self.draw_button(
            surf,
            te,
            h_in_x,
            btn_y,
            h_in_w,
            ab_h,
            proof_lbl,
            BtnStyle::Secondary,
            true,
            WidgetId::ExportProofCardBtn,
            pal,
        );

        btn_y -= ab_h + ab_gap;
        let exp_lbl = if self.export_ack_until.is_some() {
            i18n::tr("Exported JSON ✓")
        } else {
            i18n::tr("Export Sanitized JSON…")
        };
        self.draw_button(
            surf,
            te,
            h_in_x,
            btn_y,
            h_in_w,
            ab_h,
            exp_lbl,
            BtnStyle::Secondary,
            has_res,
            WidgetId::ExportJsonBtn,
            pal,
        );

        if let Some(ref url) = share_url {
            btn_y -= px(19.0) + px(4.0);
            draw_text(
                surf,
                te,
                h_in_x,
                btn_y,
                h_in_w,
                px(19.0),
                url,
                10.5,
                s,
                FontRole::UiRegular,
                tok.accent,
                0,
            );
            self.hits.push(HitRect {
                id: WidgetId::ShareUrlLink,
                x: h_in_x,
                y: btn_y,
                w: h_in_w,
                h: px(19.0),
                enabled: true,
                cursor: CursorKind::Pointer,
            });
        }

        btn_y -= ab_h + ab_gap;
        let (can_sub, _why) = self
            .current_result
            .as_ref()
            .map(upload::can_submit)
            .unwrap_or((false, String::new()));
        let sub_lbl = if self
            .current_result
            .as_ref()
            .and_then(|r| r.get("quick"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            i18n::tr("Submit (Full Run Only)")
        } else {
            i18n::tr("Submit to Leaderboard")
        };
        self.draw_button(
            surf,
            te,
            h_in_x,
            btn_y,
            h_in_w,
            ab_h,
            sub_lbl,
            BtnStyle::Primary,
            can_sub,
            WidgetId::SubmitBtn,
            pal,
        );

        btn_y -= ab_h + ab_gap;
        let save_btn_lbl = i18n::tr("Save PNG…");
        let save_w = (te.measure_width(save_btn_lbl, 12.0, s, FontRole::UiRegular) + px(24.0))
            .min(h_in_w * 42 / 100);
        let copy_w = h_in_w - ab_gap - save_w;
        let copy_lbl = if self.copy_ack_until.is_some() {
            i18n::tr("Copied ✓")
        } else {
            i18n::tr("Copy Flex Card")
        };
        self.draw_button(
            surf,
            te,
            h_in_x,
            btn_y,
            copy_w,
            ab_h,
            copy_lbl,
            BtnStyle::Secondary,
            has_res,
            WidgetId::CopyCardBtn,
            pal,
        );
        self.draw_button(
            surf,
            te,
            h_in_x + copy_w + ab_gap,
            btn_y,
            save_w,
            ab_h,
            save_btn_lbl,
            BtnStyle::Secondary,
            has_res,
            WidgetId::SaveCardBtn,
            pal,
        );

        // Limiting Factor / System Balance nested card anchored cleanly above action buttons
        let weak = self
            .current_result
            .as_ref()
            .and_then(|r| r.get("weakest"))
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let (weak_hdr_txt, weak_tip_txt, is_balanced) = if !has_res {
            (
                i18n::tr("Limiting Factor: —").to_string(),
                i18n::tr("Run a benchmark to identify the lowest-scoring hardware channel.")
                    .to_string(),
                false,
            )
        } else if weak.get("balanced").and_then(Value::as_bool).unwrap_or(false)
            || (weak.get("key").map(Value::is_null).unwrap_or(true)
                && weak.get("label").and_then(Value::as_str).is_some())
        {
            (
                i18n::tr("System Balance: Well Balanced").to_string(),
                i18n::tr_dyn(weak.get("tip").and_then(Value::as_str).unwrap_or("")).into_owned(),
                true,
            )
        } else {
            let w_elo = weak
                .get("elo")
                .or_else(|| weak.get("points"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let w_lbl_disp = weak
                .get("label")
                .and_then(Value::as_str)
                .map(|s| i18n::tr_dyn(s).into_owned())
                .unwrap_or_else(|| "—".to_string());
            (
                format!(
                    "{}: {} ({} ELO)",
                    i18n::tr("Limiting"),
                    w_lbl_disp,
                    scoring::format_commas(w_elo)
                ),
                i18n::tr_dyn(weak.get("tip").and_then(Value::as_str).unwrap_or("")).into_owned(),
                false,
            )
        };

        let weak_box_h = if rh >= px(580.0) { px(72.0) } else { px(62.0) };
        let weak_y = btn_y - px(10.0) - weak_box_h;
        let weak_r = ModernTokens::radius_px(tok.r_input, h_in_w, weak_box_h, s);
        let weak_tint = if is_balanced { pal.good } else { pal.warn };
        fill_rounded_rect(surf, h_in_x, weak_y, h_in_w, weak_box_h, weak_r, tok.card2);
        stroke_rounded_rect(
            surf,
            h_in_x,
            weak_y,
            h_in_w,
            weak_box_h,
            weak_r,
            bw,
            mix_rgb(tok.border, weak_tint, 0.35),
        );
        draw_text(
            surf,
            te,
            h_in_x + px(11.0),
            weak_y + px(7.0),
            h_in_w - px(22.0),
            px(17.0),
            &weak_hdr_txt,
            12.0,
            s,
            FontRole::UiBold,
            weak_tint,
            -1,
        );
        draw_wrapped(
            surf,
            te,
            h_in_x + px(11.0),
            weak_y + px(25.0),
            h_in_w - px(22.0),
            if rh >= px(580.0) { 3 } else { 2 },
            &weak_tip_txt,
            10.5,
            s,
            FontRole::UiRegular,
            tok.muted,
            -1,
        );

        // Top section of Hero Card: Emblem + Dramatic Score + Tier Pill + World % + Delta + Flex Badges
        let top_budget = (weak_y - ry - px(14.0)).max(px(180.0));
        let emb_sz = if top_budget >= px(320.0) {
            px(98.0)
        } else if top_budget >= px(260.0) {
            px(78.0)
        } else {
            px(58.0)
        };
        let mut hy = ry + px(14.0);

        // Soft glowing circular halo behind the tier emblem
        let halo_sz = emb_sz + px(16.0);
        let halo_x = hero_x + (hero_w - halo_sz) / 2;
        fill_rounded_rect_alpha(
            surf,
            halo_x,
            hy - px(4.0),
            halo_sz,
            halo_sz,
            halo_sz / 2,
            hero_accent,
            if pal.light { 0.12 } else { 0.16 },
        );
        let emb_icon = if has_res { t_info.icon } else { "office-pc.png" };
        if let Some(tpm) = cache.tier(emb_icon) {
            draw_image_on_shm(
                surf,
                tpm,
                hero_x + (hero_w - emb_sz) / 2,
                hy + px(4.0),
                emb_sz,
                emb_sz,
            );
        }
        hy += emb_sz + px(12.0);

        // Big Bold Tabular Composite ELO Score
        let hero_txt = if has_res && total_elo > 0 {
            format!("{} ELO", scoring::format_commas(total_elo))
        } else {
            "—".to_string()
        };
        let hero_h = px(40.0);
        draw_text(
            surf,
            te,
            h_in_x,
            hy,
            h_in_w,
            hero_h,
            &hero_txt,
            32.0,
            s,
            FontRole::UiBold,
            tok.text,
            0,
        );
        hy += hero_h + px(6.0);

        // Prominent Full-Pill Tier Badge
        let pill_txt = if has_res {
            i18n::tr_dyn(&tier_name).to_uppercase()
        } else {
            i18n::tr("Ready").to_uppercase()
        };
        let pill_w = (te.measure_width(&pill_txt, 12.0, s, FontRole::UiBold) + px(30.0))
            .min(h_in_w);
        let pill_h = px(26.0);
        let pill_x = hero_x + (hero_w - pill_w) / 2;
        let pill_bg = hero_accent;
        let pill_fg = theme::contrast_ink(pill_bg);
        if !pal.light {
            fill_rounded_rect_alpha(
                surf,
                pill_x - px(3.0),
                hy - px(2.0),
                pill_w + px(6.0),
                pill_h + px(4.0),
                (pill_h + px(4.0)) / 2,
                pill_bg,
                0.22,
            );
        }
        draw_pill_badge(
            surf,
            te,
            pill_x,
            hy,
            pill_w,
            pill_h,
            &pill_txt,
            12.0,
            s,
            pill_bg,
            None,
            pill_fg,
        );
        hy += pill_h + px(8.0);

        // World Percentile
        let (world_txt, world_col) = if has_res {
            let wp = self
                .current_result
                .as_ref()
                .and_then(|r| r.get("world_percentile"))
                .and_then(Value::as_i64)
                .unwrap_or_else(|| scoring::world_percentile(total_elo));
            (
                {
                    let tmpl = i18n::tr("Top 0.1% in the world");
                    if tmpl.contains("0.1") {
                        tmpl.replacen("0.1", &wp.to_string(), 1)
                    } else if tmpl.contains("0,1") {
                        tmpl.replacen("0,1", &wp.to_string(), 1)
                    } else {
                        format!("Top {wp}% in the world")
                    }
                },
                if pal.light {
                    mix_rgb(t_col, (0, 0, 0), 0.16)
                } else {
                    t_hi
                },
            )
        } else {
            (
                format!(
                    "{}: {}",
                    i18n::tr(SEASON),
                    i18n::tr("Ready to benchmark")
                ),
                tok.muted,
            )
        };
        draw_text_fit(
            surf,
            te,
            h_in_x,
            hy,
            h_in_w,
            px(19.0),
            &world_txt,
            12.5,
            10.0,
            s,
            FontRole::UiBold,
            world_col,
            0,
        );
        hy += px(22.0);

        // Optional Clickable Hero Compare Delta Pill (jumps to History & Compare tab)
        if let Some(d_elo) = self
            .active_delta
            .as_ref()
            .and_then(|d| d.get("delta_elo"))
            .and_then(Value::as_i64)
        {
            if d_elo != 0 && hy + px(22.0) <= weak_y - px(4.0) {
                let d_txt = self
                    .active_delta
                    .as_ref()
                    .and_then(|d| d.get("delta_text"))
                    .and_then(Value::as_str)
                    .map(String::from)
                    .unwrap_or_else(|| scoring::format_elo_delta(d_elo as f64, None, None));
                let dc = if d_elo >= 0 { pal.good } else { pal.bad };
                let dp_w = (te.measure_width(&d_txt, 10.5, s, FontRole::UiBold) + px(20.0))
                    .min(h_in_w);
                let dp_h = px(21.0);
                let dp_x = hero_x + (hero_w - dp_w) / 2;
                let dp_bg = mix_rgb(tok.card, dc, if pal.light { 0.14 } else { 0.18 });
                draw_pill_badge(
                    surf,
                    te,
                    dp_x,
                    hy,
                    dp_w,
                    dp_h,
                    &d_txt,
                    10.5,
                    s,
                    dp_bg,
                    Some(mix_rgb(tok.border, dc, 0.55)),
                    dc,
                );
                self.hits.push(HitRect {
                    id: WidgetId::NavTab(1),
                    x: dp_x,
                    y: hy,
                    w: dp_w,
                    h: dp_h,
                    enabled: true,
                    cursor: CursorKind::Pointer,
                });
                hy += dp_h + px(6.0);
            }
        }

        // Auto Flex / Roast Full-Pill Badges (2 per row, dynamically clamped to available height)
        let tags: Vec<(String, String)> = self
            .current_result
            .as_ref()
            .and_then(|r| r.get("flex_tags"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| {
                        let lbl = t.get("label")?.as_str()?;
                        let tone = t.get("tone").and_then(Value::as_str).unwrap_or("flex");
                        Some((i18n::tr_dyn(lbl).into_owned(), tone.to_string()))
                    })
                    .take(6)
                    .collect()
            })
            .unwrap_or_default();

        if !tags.is_empty() {
            hy += px(2.0);
            let badge_h = px(20.0);
            let badge_gap = px(6.0);
            for chunk in tags.chunks(2) {
                if hy + badge_h > weak_y - px(6.0) {
                    break;
                }
                let widths: Vec<i32> = chunk
                    .iter()
                    .map(|(lbl, _)| {
                        (te.measure_width(lbl, 10.0, s, FontRole::UiBold) + px(16.0))
                            .min((h_in_w - badge_gap) / 2)
                    })
                    .collect();
                let tot_w: i32 = widths.iter().sum::<i32>()
                    + (chunk.len().saturating_sub(1) as i32) * badge_gap;
                let mut bx = hero_x + (hero_w - tot_w) / 2;
                for ((lbl, tone), bw_px) in chunk.iter().zip(widths.iter()) {
                    let bc = match tone.as_str() {
                        "roast" => pal.warn,
                        "warn" => pal.bad,
                        _ => t_col,
                    };
                    let b_bg = mix_rgb(tok.card, bc, if pal.light { 0.13 } else { 0.18 });
                    let b_fg = if pal.light { tok.text } else { (0xec, 0xf2, 0xfa) };
                    draw_pill_badge(
                        surf,
                        te,
                        bx,
                        hy,
                        *bw_px,
                        badge_h,
                        lbl,
                        10.0,
                        s,
                        b_bg,
                        Some(mix_rgb(tok.border, bc, 0.60)),
                        b_fg,
                    );
                    bx += bw_px + badge_gap;
                }
                hy += badge_h + px(5.0);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_history_page(
        &mut self,
        surf: &mut ShmSurface,
        te: &mut TextEngine,
        rx: i32,
        ry: i32,
        rw: i32,
        rh: i32,
        pal: Palette,
    ) {
        let tok = pal.tok;
        let s = self.scale;
        let px = |v: f32| -> i32 { (v * s).round().max(1.0) as i32 };
        let bw = px(1.0);

        // Top Comparison Summary Card (12 lpx elevated card)
        let cmp_card_h = px(56.0);
        draw_card(surf, rx, ry, rw, cmp_card_h, s, &tok);

        let bar_h = px(32.0);
        let bar_y = ry + (cmp_card_h - bar_h) / 2;
        let cmp_lbl = i18n::tr("Compare Baseline:");
        let lbl_w = te.measure_width(cmp_lbl, 13.0, s, FontRole::UiBold) + px(6.0);
        draw_text(
            surf,
            te,
            rx + px(14.0),
            bar_y,
            lbl_w,
            bar_h,
            cmp_lbl,
            13.0,
            s,
            FontRole::UiBold,
            tok.text,
            -1,
        );

        let base_lbl = self
            .compat_baselines
            .get(self.base_idx)
            .map(|(l, _)| l.clone())
            .unwrap_or_else(|| i18n::tr("No compatible baseline").to_string());
        let cb_x = rx + px(14.0) + lbl_w + px(8.0);
        let cb_w = (te.measure_width(&base_lbl, 11.5, s, FontRole::UiRegular) + px(40.0))
            .clamp(px(180.0), px(320.0));
        self.draw_combo(
            surf,
            te,
            cb_x,
            bar_y,
            cb_w,
            bar_h,
            &base_lbl,
            WidgetId::BaseCombo,
            pal,
        );

        let sum_x = cb_x + cb_w + px(14.0);
        let sum_w = (rx + rw - px(14.0) - sum_x).max(60);
        if let Some(ref d) = self.active_delta {
            let d_elo = d.get("delta_elo").and_then(Value::as_i64).unwrap_or(0);
            let d_txt = d
                .get("delta_text")
                .and_then(Value::as_str)
                .unwrap_or("0 ELO");
            let dc = if d_elo > 0 {
                pal.good
            } else if d_elo < 0 {
                pal.bad
            } else {
                tok.muted
            };
            let arrow = if d_elo > 0 {
                "▲ "
            } else if d_elo < 0 {
                "▼ "
            } else {
                ""
            };
            let pill_str = format!("{arrow}{d_txt}");
            let pw = (te.measure_width(&pill_str, 11.5, s, FontRole::UiBold) + px(22.0)).min(sum_w);
            let ph = px(26.0);
            let py = ry + (cmp_card_h - ph) / 2;
            draw_pill_badge(
                surf,
                te,
                sum_x,
                py,
                pw,
                ph,
                &pill_str,
                11.5,
                s,
                mix_rgb(tok.card, dc, if pal.light { 0.14 } else { 0.18 }),
                Some(mix_rgb(tok.border, dc, 0.55)),
                dc,
            );
            if let Some(notes) = d.get("notes").and_then(Value::as_array) {
                let ns: Vec<&str> = notes.iter().filter_map(Value::as_str).collect();
                if !ns.is_empty() && sum_w > pw + px(60.0) {
                    let note_txt = format!("Note: {}", ns.join("; "));
                    draw_text(
                        surf,
                        te,
                        sum_x + pw + px(10.0),
                        bar_y,
                        sum_w - pw - px(10.0),
                        bar_h,
                        &note_txt,
                        11.0,
                        s,
                        FontRole::UiRegular,
                        pal.warn,
                        -1,
                    );
                }
            }
        } else {
            let empty_cmp = if self.current_result.is_some() && self.runs.len() >= 2 {
                i18n::tr("Quick vs Full runs cannot be compared.")
            } else {
                i18n::tr("Need at least 2 runs in history to compare.")
            };
            draw_text(
                surf,
                te,
                sum_x,
                bar_y,
                sum_w,
                bar_h,
                empty_cmp,
                11.5,
                s,
                FontRole::UiRegular,
                tok.muted,
                -1,
            );
        }

        // Main 8-column Run History Table Card
        let tbl_y = ry + cmp_card_h + px(12.0);
        let foot_h = px(32.0);
        let tbl_h = (rh - cmp_card_h - foot_h - px(24.0)).max(px(120.0));
        draw_card(surf, rx, tbl_y, rw, tbl_h, s, &tok);

        let hdr_h = px(32.0);
        let tbl_r = ModernTokens::radius_px(tok.r_card, rw, tbl_h, s);
        fill_rounded_rect(
            surf,
            rx + bw,
            tbl_y + bw,
            rw - bw * 2,
            hdr_h,
            (tbl_r - bw).max(0),
            tok.card2,
        );
        // Square off bottom corners of header band cleanly
        surf.fill_rect(
            rx + bw,
            tbl_y + hdr_h / 2,
            rw - bw * 2,
            hdr_h - hdr_h / 2 + bw,
            tok.card2,
        );
        surf.fill_rect(rx + bw, tbl_y + hdr_h, rw - bw * 2, bw, tok.border);

        let headers = [
            i18n::tr("Date"),
            i18n::tr("Total Elo"),
            i18n::tr("Tier"),
            i18n::tr("CPU 1T"),
            i18n::tr("CPU MT"),
            i18n::tr("Memory"),
            i18n::tr("GPU"),
            i18n::tr("Storage"),
        ];
        let col_fracs = [0.23f32, 0.125, 0.145, 0.10, 0.10, 0.10, 0.10, 0.10];
        let mut col_xs = [0i32; 8];
        let mut col_ws = [0i32; 8];
        let mut cx = rx + px(12.0);
        let usable_w = rw - px(28.0);
        for i in 0..8 {
            col_xs[i] = cx;
            col_ws[i] = if i == 7 {
                (rx + rw - px(16.0)) - cx
            } else {
                (usable_w as f32 * col_fracs[i]).round() as i32
            };
            let h_align = if i == 0 {
                -1
            } else if i == 2 {
                0
            } else {
                1
            };
            draw_text_fit(
                surf,
                te,
                col_xs[i] + px(4.0),
                tbl_y,
                col_ws[i] - px(8.0),
                hdr_h,
                headers[i],
                11.0,
                9.0,
                s,
                FontRole::UiBold,
                tok.muted,
                h_align,
            );
            cx += col_ws[i];
        }

        let row_h = px(32.0);
        let body_top = tbl_y + hdr_h + px(2.0);
        let body_h = (tbl_h - hdr_h - px(8.0)).max(row_h);
        let max_vis = (body_h / row_h).max(1) as usize;
        self.hist_vis_rows = max_vis;
        if self.hist_scroll > self.runs.len().saturating_sub(max_vis) {
            self.hist_scroll = self.runs.len().saturating_sub(max_vis);
        }

        if self.runs.is_empty() {
            draw_text_fit(
                surf,
                te,
                rx + px(20.0),
                body_top,
                rw - px(40.0),
                body_h,
                i18n::tr("No benchmark runs recorded yet. Click Run Full Benchmark or Quick Run to begin."),
                12.5,
                10.0,
                s,
                FontRole::UiRegular,
                tok.muted,
                0,
            );
        } else {
            for (vis_i, r_idx) in (self.hist_scroll..self.runs.len())
                .take(max_vis)
                .enumerate()
            {
                let r = &self.runs[r_idx];
                let y = body_top + (vis_i as i32) * row_h;
                let is_sel = self.selected_hist_row == Some(r_idx);
                let is_hov = self.hover == Some(WidgetId::HistoryRow(r_idx));
                if is_sel {
                    surf.fill_rect(rx + bw, y, rw - bw * 2, row_h, tok.accent_soft);
                    let ind_w = px(3.0);
                    surf.fill_rect(rx + bw, y + px(4.0), ind_w, row_h - px(8.0), tok.accent);
                } else if is_hov {
                    surf.fill_rect(rx + bw, y, rw - bw * 2, row_h, tok.hover);
                }
                if vis_i + 1 < max_vis && r_idx + 1 < self.runs.len() {
                    surf.fill_rect(
                        rx + px(12.0),
                        y + row_h - bw,
                        rw - px(24.0),
                        bw,
                        mix_rgb(tok.card, tok.border, 0.55),
                    );
                }

                let mode_tag = if r.get("quick").and_then(Value::as_bool).unwrap_or(false) {
                    i18n::tr("Quick")
                } else {
                    i18n::tr("Full")
                };
                let cats = r.get("categories").and_then(Value::as_object);
                let ce = |k: &str| -> String {
                    cats.and_then(|c| c.get(k))
                        .and_then(|row| row.get("elo").or_else(|| row.get("points")))
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .to_string()
                };
                let tier_str = r
                    .get("tier")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let tier_disp = i18n::tr_dyn(&tier_str).into_owned();
                let vals = [
                    format!(
                        "{} [{mode_tag}]",
                        r.get("iso_time").and_then(Value::as_str).unwrap_or("")
                    ),
                    format!("{} ELO", scoring::format_commas(history::run_elo(r))),
                    tier_disp.clone(),
                    ce("cpu_single"),
                    ce("cpu_multi"),
                    ce("memory"),
                    ce("graphics_3d"),
                    ce("storage"),
                ];

                for c_idx in 0..8 {
                    if c_idx == 2 && !tier_str.is_empty() {
                        let t_inf = scoring::tier_info(&tier_str);
                        let tc = hex(t_inf.color);
                        let pw = (te.measure_width(&tier_disp, 10.0, s, FontRole::UiBold)
                            + px(14.0))
                        .min(col_ws[2] - px(6.0));
                        let ph = px(20.0);
                        let px_pos = col_xs[2] + (col_ws[2] - pw) / 2;
                        let py_pos = y + (row_h - ph) / 2;
                        let fg = if pal.light {
                            mix_rgb(tc, (0, 0, 0), 0.18)
                        } else {
                            hex(t_inf.highlight)
                        };
                        draw_pill_badge(
                            surf,
                            te,
                            px_pos,
                            py_pos,
                            pw,
                            ph,
                            &tier_disp,
                            10.0,
                            s,
                            mix_rgb(tok.card, tc, if pal.light { 0.14 } else { 0.18 }),
                            Some(mix_rgb(tok.border, tc, 0.50)),
                            fg,
                        );
                        continue;
                    }
                    let align = if c_idx == 0 { -1 } else { 1 };
                    let role = if c_idx == 1 {
                        FontRole::UiBold
                    } else {
                        FontRole::UiRegular
                    };
                    let fg = if c_idx == 1 { tok.text } else if c_idx >= 3 { tok.muted } else { tok.text };
                    draw_text(
                        surf,
                        te,
                        col_xs[c_idx] + px(4.0),
                        y,
                        col_ws[c_idx] - px(8.0),
                        row_h,
                        &vals[c_idx],
                        11.5,
                        s,
                        role,
                        fg,
                        align,
                    );
                }

                self.hits.push(HitRect {
                    id: WidgetId::HistoryRow(r_idx),
                    x: rx,
                    y,
                    w: rw,
                    h: row_h,
                    enabled: true,
                    cursor: CursorKind::Pointer,
                });
            }

            // Interactive scrollbar on right edge if table overflows
            let sb_w = px(6.0);
            let sb_x = rx + rw - px(9.0);
            let track_h = body_h - px(6.0);
            let min_hit_w = (14.0 * s).round() as i32;
            self.hist_sb = VScrollbar::from_counts(
                sb_x,
                body_top + px(3.0),
                sb_w,
                track_h,
                max_vis as i32,
                self.runs.len() as i32,
                self.hist_scroll as i32,
                px(22.0),
                min_hit_w,
            );
            if let Some(sb) = self.hist_sb {
                fill_rounded_rect(
                    surf,
                    sb.track_x,
                    sb.track_y,
                    sb.track_w,
                    sb.track_h,
                    sb.track_w / 2,
                    tok.card2,
                );
                let thumb_col = if matches!(self.sb_drag, Some((false, _))) {
                    tok.accent
                } else if self.sb_hover == Some(false) {
                    mix_rgb(tok.border_strong, tok.text, 0.35)
                } else {
                    tok.border_strong
                };
                fill_rounded_rect(
                    surf,
                    sb.track_x,
                    sb.thumb_y,
                    sb.track_w,
                    sb.thumb_h,
                    sb.track_w / 2,
                    thumb_col,
                );
            }
        }

        // Bottom full-pill footer buttons
        let foot_y = tbl_y + tbl_h + px(12.0);
        let exp_sel_lbl = i18n::tr("Export Selected Card…");
        let clr_lbl = i18n::tr("Clear History");
        let exp_sel_w = (te.measure_width(exp_sel_lbl, 12.0, s, FontRole::UiRegular) + px(32.0))
            .min(rw * 55 / 100);
        let clr_w = (te.measure_width(clr_lbl, 12.0, s, FontRole::UiBold) + px(32.0))
            .min(rw * 40 / 100);
        self.draw_button(
            surf,
            te,
            rx,
            foot_y,
            exp_sel_w,
            foot_h,
            exp_sel_lbl,
            BtnStyle::Secondary,
            self.selected_hist_row.is_some() && !self.runs.is_empty(),
            WidgetId::ExportSelectedBtn,
            pal,
        );
        self.draw_button(
            surf,
            te,
            rx + rw - clr_w,
            foot_y,
            clr_w,
            foot_h,
            clr_lbl,
            BtnStyle::Danger,
            !self.runs.is_empty() || self.gate_why.is_some(),
            WidgetId::ClearHistoryBtn,
            pal,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_tiers_page(
        &mut self,
        surf: &mut ShmSurface,
        te: &mut TextEngine,
        cache: &mut AssetCache,
        rx: i32,
        ry: i32,
        rw: i32,
        rh: i32,
        pal: Palette,
    ) {
        let tok = pal.tok;
        let s = self.scale;
        let px = |v: f32| -> i32 { (v * s).round().max(1.0) as i32 };
        let bw = px(1.0);
        let mut ty = ry + px(2.0);

        let title = format!("{INDEX_VERSION} — {}", i18n::tr("Tiers & Guide"));
        draw_text_fit(
            surf,
            te,
            rx,
            ty,
            rw,
            px(28.0),
            &title,
            20.0,
            14.5,
            s,
            FontRole::UiBold,
            tok.text,
            -1,
        );
        ty += px(32.0);

        let sub = i18n::tr(
            "At-a-glance hardware ladder · +400 composite ELO ≈ 2× balanced system speed · Zero resets for future GPUs & CPUs",
        );
        let sub_h = draw_wrapped(
            surf,
            te,
            rx,
            ty,
            rw,
            2,
            sub,
            11.5,
            s,
            FontRole::UiRegular,
            tok.muted,
            -1,
        );
        ty += sub_h.max(px(18.0)) + px(8.0);

        let active_tier = self
            .current_result
            .as_ref()
            .and_then(|r| r.get("tier"))
            .and_then(Value::as_str);

        // Unified horizontal 7-tier ladder card
        let ladder_h = px(188.0);
        draw_card(surf, rx, ty, rw, ladder_h, s, &tok);

        let lpad = px(12.0);
        let chev_w = px(12.0);
        let col_w = (rw - lpad * 2 - chev_w * 6) / 7;
        let icon_sz = px(70.0).min(col_w - px(16.0));
        let mut lx = rx + lpad;

        for (idx, t_def) in scoring::TIER_DEFS.iter().enumerate() {
            if idx > 0 {
                draw_text(
                    surf,
                    te,
                    lx,
                    ty + ladder_h / 2 - px(10.0),
                    chev_w,
                    px(20.0),
                    "›",
                    14.0,
                    s,
                    FontRole::UiBold,
                    tok.muted,
                    0,
                );
                lx += chev_w;
            }
            let c = hex(t_def.color);
            let is_cur = active_tier == Some(t_def.name);
            if is_cur {
                let tile_r = ModernTokens::radius_px(tok.r_tile, col_w, ladder_h - px(20.0), s);
                fill_rounded_rect(
                    surf,
                    lx,
                    ty + px(10.0),
                    col_w,
                    ladder_h - px(20.0),
                    tile_r,
                    mix_rgb(tok.card, c, if pal.light { 0.12 } else { 0.18 }),
                );
                stroke_rounded_rect(
                    surf,
                    lx,
                    ty + px(10.0),
                    col_w,
                    ladder_h - px(20.0),
                    tile_r,
                    bw,
                    c,
                );
            }

            let name_col = if pal.light {
                mix_rgb(c, (0, 0, 0), 0.16)
            } else {
                hex(t_def.highlight)
            };
            let iy = ty + px(22.0);
            if let Some(tpm) = cache.tier(t_def.icon) {
                draw_image_on_shm(
                    surf,
                    tpm,
                    lx + (col_w - icon_sz) / 2,
                    iy,
                    icon_sz,
                    icon_sz,
                );
            }

            let ny = iy + icon_sz + px(12.0);
            // Long names ("SUPERCOMPUTER") shrink to fit the column instead of being elided.
            let tier_upper = i18n::tr_dyn(t_def.name).to_uppercase();
            let name_sz = textinput::fit_font_size(10.5, 7.5, |sz| {
                te.measure_width(&tier_upper, sz, s, FontRole::UiBold) <= col_w - px(4.0)
            });
            draw_text(
                surf,
                te,
                lx + px(2.0),
                ny,
                col_w - px(4.0),
                px(18.0),
                &tier_upper,
                name_sz,
                s,
                FontRole::UiBold,
                name_col,
                0,
            );

            let py = ny + px(24.0);
            let pill_txt = if t_def.elo_max.is_none() {
                i18n::tr("3,000+ ELO")
            } else {
                t_def.range
            };
            let pill_w = (te.measure_width(pill_txt, 9.5, s, FontRole::UiBold) + px(16.0))
                .min(col_w - px(6.0));
            let pill_h = px(22.0);
            let pill_x = lx + (col_w - pill_w) / 2;
            let pill_bg = if is_cur {
                c
            } else {
                mix_rgb(tok.card, c, if pal.light { 0.13 } else { 0.18 })
            };
            let pill_fg = if is_cur {
                theme::contrast_ink(c)
            } else if pal.light {
                tok.text
            } else {
                (0xf8, 0xfa, 0xfc)
            };
            draw_pill_badge(
                surf,
                te,
                pill_x,
                py,
                pill_w,
                pill_h,
                pill_txt,
                9.5,
                s,
                pill_bg,
                Some(c),
                pill_fg,
            );

            lx += col_w;
        }
        ty += ladder_h + px(14.0);

        // 3-bullet scoring footer card
        let bullets = [
            (
                i18n::tr("Logarithmic Elo Scale (Composite K ≈ 400):"),
                i18n::tr("Every +400 composite ELO corresponds to ~2× balanced overall hardware speed; Compare mode computes per-channel % deltas directly from raw measured metrics (no flat-slope distortion)."),
            ),
            (
                i18n::tr("6 Hardware Channels & Bottlenecks:"),
                i18n::tr("Weighted average across CPU Single, CPU Multi, Memory (RAM), GPU, Primary Storage (QD1 + QD32 4K IOPS + sequential), and Desktop & Media — exposes exact Elo drag."),
            ),
            (
                i18n::tr("World Percentile & Hardware Tags:"),
                i18n::tr("Every run shows your global standing (Top X% in the world), real % deltas in Compare mode, and auto Flex Card badges (RAM Millionaire, Sold a Kidney, Zero Load Screens)."),
            ),
        ];

        let foot_h = (ry + rh - ty).max(px(156.0));
        draw_card(surf, rx, ty, rw, foot_h, s, &tok);

        let mut by = ty + px(16.0);
        for (head, body) in bullets {
            if by + px(24.0) > ty + foot_h - px(8.0) {
                break;
            }
            draw_text(
                surf,
                te,
                rx + px(16.0),
                by,
                px(16.0),
                px(18.0),
                "◆",
                11.0,
                s,
                FontRole::UiBold,
                tok.accent,
                -1,
            );
            let used = draw_rich_bullet(
                surf,
                te,
                rx + px(34.0),
                by,
                rw - px(52.0),
                head,
                body,
                12.0,
                s,
                tok.text,
                tok.muted,
            );
            by += used.max(px(36.0)) + px(10.0);
        }
    }

    fn render_modal(
        &mut self,
        surf: &mut ShmSurface,
        te: &mut TextEngine,
        w: i32,
        h: i32,
        pal: Palette,
    ) {
        // Modal intercepts all background clicks
        self.hits.clear();
        let tok = pal.tok;
        let s = self.scale;
        let px = |v: f32| -> i32 { (v * s).round().max(1.0) as i32 };
        let bw = px(1.0);
        surf.dim_all(95);

        match &self.modal {
            ModalState::None => {}
            ModalState::Notice { title, body } => {
                let title = title.clone();
                let body = body.clone();
                let dw = px(480.0).min(w - px(40.0));
                let dh = px(204.0);
                let dx = (w - dw) / 2;
                let dy = (h - dh) / 2;
                let dr = ModernTokens::radius_px(tok.r_card, dw, dh, s);
                draw_card(surf, dx, dy, dw, dh, s, &tok);
                stroke_rounded_rect(surf, dx, dy, dw, dh, dr, bw, tok.border_strong);
                draw_text(
                    surf,
                    te,
                    dx + px(20.0),
                    dy + px(16.0),
                    dw - px(40.0),
                    px(24.0),
                    &title,
                    15.0,
                    s,
                    FontRole::UiBold,
                    tok.text,
                    -1,
                );
                draw_wrapped(
                    surf,
                    te,
                    dx + px(20.0),
                    dy + px(50.0),
                    dw - px(40.0),
                    5,
                    &body,
                    12.0,
                    s,
                    FontRole::UiRegular,
                    tok.muted,
                    -1,
                );
                let ok_lbl = i18n::tr("OK");
                let btn_w = (te.measure_width(ok_lbl, 12.0, s, FontRole::UiBold) + px(30.0)).max(px(96.0));
                let btn_h = px(32.0);
                self.draw_button(
                    surf,
                    te,
                    dx + dw - px(20.0) - btn_w,
                    dy + dh - px(16.0) - btn_h,
                    btn_w,
                    btn_h,
                    ok_lbl,
                    BtnStyle::Primary,
                    true,
                    WidgetId::ModalClose,
                    pal,
                );
            }
            ModalState::SavePath { title, path, .. } => {
                let title = title.clone();
                let path = path.clone();
                let dw = px(560.0).min(w - px(40.0));
                let dh = px(192.0);
                let dx = (w - dw) / 2;
                let dy = (h - dh) / 2;
                let dr = ModernTokens::radius_px(tok.r_card, dw, dh, s);
                draw_card(surf, dx, dy, dw, dh, s, &tok);
                stroke_rounded_rect(surf, dx, dy, dw, dh, dr, bw, tok.border_strong);
                draw_text_fit(
                    surf,
                    te,
                    dx + px(20.0),
                    dy + px(16.0),
                    dw - px(40.0),
                    px(24.0),
                    &title,
                    15.0,
                    12.0,
                    s,
                    FontRole::UiBold,
                    tok.text,
                    -1,
                );
                draw_text_fit(
                    surf,
                    te,
                    dx + px(20.0),
                    dy + px(46.0),
                    dw - px(40.0),
                    px(18.0),
                    i18n::tr("Output file path (type to edit, Enter to save):"),
                    11.0,
                    9.5,
                    s,
                    FontRole::UiRegular,
                    tok.muted,
                    -1,
                );

                let ix = dx + px(20.0);
                let iy = dy + px(70.0);
                let iw = dw - px(40.0);
                let ih = px(36.0);
                let ir = ModernTokens::radius_px(tok.r_input, iw, ih, s);
                fill_rounded_rect(surf, ix, iy, iw, ih, ir, tok.card2);
                stroke_rounded_rect(surf, ix, iy, iw, ih, ir, px(1.5), tok.accent);
                draw_text(
                    surf,
                    te,
                    ix + px(12.0),
                    iy,
                    iw - px(24.0),
                    ih,
                    &format!("{path}|"),
                    12.0,
                    s,
                    FontRole::UiRegular,
                    tok.text,
                    -1,
                );
                self.hits.push(HitRect {
                    id: WidgetId::ModalPathInput,
                    x: ix,
                    y: iy,
                    w: iw,
                    h: ih,
                    enabled: true,
                    cursor: CursorKind::Text,
                });

                let bh = px(32.0);
                let by = dy + dh - px(16.0) - bh;
                let save_lbl = i18n::tr("Save");
                let can_lbl = i18n::tr("Cancel");
                let save_w = (te.measure_width(save_lbl, 12.0, s, FontRole::UiBold) + px(28.0)).max(px(100.0));
                let can_w = (te.measure_width(can_lbl, 12.0, s, FontRole::UiRegular) + px(28.0)).max(px(100.0));
                self.draw_button(
                    surf,
                    te,
                    dx + dw - px(20.0) - save_w,
                    by,
                    save_w,
                    bh,
                    save_lbl,
                    BtnStyle::Primary,
                    !path.trim().is_empty(),
                    WidgetId::ModalConfirm,
                    pal,
                );
                self.draw_button(
                    surf,
                    te,
                    dx + dw - px(30.0) - save_w - can_w,
                    by,
                    can_w,
                    bh,
                    can_lbl,
                    BtnStyle::Secondary,
                    true,
                    WidgetId::ModalClose,
                    pal,
                );
            }
            ModalState::Submit {
                handle,
                form_factor_idx,
                preview,
                size_label,
                scroll_lines,
                uploading,
                error,
            } => {
                let handle = handle.clone();
                let form_factor_idx = *form_factor_idx;
                let preview = preview.clone();
                let size_label = size_label.clone();
                let scroll_lines = *scroll_lines;
                let uploading = *uploading;
                let error = error.clone();

                let dw = px(610.0).min(w - px(40.0));
                let dh = px(530.0).min(h - px(40.0));
                let dx = (w - dw) / 2;
                let dy = (h - dh) / 2;
                let dr = ModernTokens::radius_px(tok.r_card, dw, dh, s);
                draw_card(surf, dx, dy, dw, dh, s, &tok);
                stroke_rounded_rect(surf, dx, dy, dw, dh, dr, bw, tok.border_strong);

                let mut my = dy + px(16.0);
                let mx = dx + px(20.0);
                let mw = dw - px(40.0);
                draw_text_fit(
                    surf,
                    te,
                    mx,
                    my,
                    mw,
                    px(24.0),
                    i18n::tr("Opt-In Leaderboard Submission Preview"),
                    16.0,
                    12.5,
                    s,
                    FontRole::UiBold,
                    tok.text,
                    -1,
                );
                my += px(28.0);
                let sub_used = draw_wrapped(
                    surf,
                    te,
                    mx,
                    my,
                    mw,
                    3,
                    i18n::tr("Only sanitized hardware telemetry and an anonymous salted rig_hash are uploaded. Zero hostnames, usernames, mount paths, serials, or IP addresses are sent."),
                    11.0,
                    s,
                    FontRole::UiRegular,
                    tok.muted,
                    -1,
                );
                my += sub_used + px(10.0);

                // Display Handle + Form Factor row
                let ff_w = px(190.0);
                let h_w = mw - ff_w - px(12.0);
                draw_text_fit(
                    surf,
                    te,
                    mx,
                    my,
                    h_w,
                    px(16.0),
                    i18n::tr("Display Handle (optional)"),
                    11.0,
                    9.0,
                    s,
                    FontRole::UiRegular,
                    tok.muted,
                    -1,
                );
                draw_text_fit(
                    surf,
                    te,
                    mx + h_w + px(12.0),
                    my,
                    ff_w,
                    px(16.0),
                    i18n::tr("Form Factor (click to cycle)"),
                    11.0,
                    9.0,
                    s,
                    FontRole::UiRegular,
                    tok.muted,
                    -1,
                );
                my += px(20.0);

                let ih = px(34.0);
                let ir = ModernTokens::radius_px(tok.r_input, h_w, ih, s);
                fill_rounded_rect(surf, mx, my, h_w, ih, ir, tok.card2);
                stroke_rounded_rect(surf, mx, my, h_w, ih, ir, px(1.5), tok.accent);
                let disp_h = if handle.is_empty() {
                    format!("{}|", i18n::tr("Anonymous"))
                } else {
                    format!("{handle}|")
                };
                let disp_col = if handle.is_empty() {
                    tok.muted
                } else {
                    tok.text
                };
                draw_text(
                    surf,
                    te,
                    mx + px(12.0),
                    my,
                    h_w - px(24.0),
                    ih,
                    &disp_h,
                    12.0,
                    s,
                    FontRole::UiRegular,
                    disp_col,
                    -1,
                );
                self.hits.push(HitRect {
                    id: WidgetId::ModalHandleInput,
                    x: mx,
                    y: my,
                    w: h_w,
                    h: ih,
                    enabled: true,
                    cursor: CursorKind::Text,
                });

                let ff_lbl = i18n::tr(
                    FORM_FACTORS
                        .get(form_factor_idx)
                        .map(|(l, _)| *l)
                        .unwrap_or("Desktop"),
                );
                self.draw_combo(
                    surf,
                    te,
                    mx + h_w + px(12.0),
                    my,
                    ff_w,
                    ih,
                    ff_lbl,
                    WidgetId::ModalFormFactor,
                    pal,
                );
                my += ih + px(10.0);

                draw_text(
                    surf,
                    te,
                    mx,
                    my,
                    mw,
                    px(16.0),
                    &size_label,
                    11.0,
                    s,
                    FontRole::UiRegular,
                    tok.muted,
                    -1,
                );
                my += px(20.0);

                let bh = px(32.0);
                let by = dy + dh - px(16.0) - bh;
                let err_h = if error.is_some() { px(22.0) } else { 0 };
                let box_h = (by - my - px(12.0) - err_h).max(px(80.0));
                let box_r = ModernTokens::radius_px(tok.r_input, mw, box_h, s);
                fill_rounded_rect(surf, mx, my, mw, box_h, box_r, tok.sidebar);
                stroke_rounded_rect(surf, mx, my, mw, box_h, box_r, bw, tok.border);

                let line_h = px(15.0);
                let max_l = ((box_h - px(12.0)) / line_h).max(1) as usize;
                let total_lines = preview.lines().count();
                let sb_w = px(6.0);
                let min_hit_w = (14.0 * s).round() as i32;
                self.modal_sb = VScrollbar::from_counts(
                    mx + mw - sb_w - px(4.0),
                    my + px(4.0),
                    sb_w,
                    (box_h - px(8.0)).max(1),
                    max_l as i32,
                    total_lines as i32,
                    scroll_lines as i32,
                    px(22.0),
                    min_hit_w,
                );
                let text_w = if self.modal_sb.is_some() {
                    mw - px(32.0)
                } else {
                    mw - px(24.0)
                };
                for (i, line) in preview.lines().skip(scroll_lines).take(max_l).enumerate() {
                    draw_text(
                        surf,
                        te,
                        mx + px(12.0),
                        my + px(6.0) + (i as i32) * line_h,
                        text_w,
                        line_h,
                        line,
                        10.5,
                        s,
                        FontRole::Mono,
                        tok.text,
                        -1,
                    );
                }
                if let Some(sb) = self.modal_sb {
                    fill_rounded_rect(
                        surf,
                        sb.track_x,
                        sb.track_y,
                        sb.track_w,
                        sb.track_h,
                        sb.track_w / 2,
                        tok.card2,
                    );
                    let thumb_col = if matches!(self.sb_drag, Some((true, _))) {
                        tok.accent
                    } else if self.sb_hover == Some(true) {
                        mix_rgb(tok.border_strong, tok.text, 0.35)
                    } else {
                        tok.border_strong
                    };
                    fill_rounded_rect(
                        surf,
                        sb.track_x,
                        sb.thumb_y,
                        sb.track_w,
                        sb.thumb_h,
                        sb.track_w / 2,
                        thumb_col,
                    );
                }

                if let Some(ref e) = error {
                    draw_text(
                        surf,
                        te,
                        mx,
                        by - px(24.0),
                        mw,
                        px(18.0),
                        e,
                        11.0,
                        s,
                        FontRole::UiBold,
                        pal.bad,
                        -1,
                    );
                }

                let up_lbl = if uploading {
                    i18n::tr("Uploading...")
                } else {
                    i18n::tr("Upload Result")
                };
                let can_lbl = i18n::tr("Cancel");
                let up_w = te.measure_width(up_lbl, 12.0, s, FontRole::UiBold) + px(34.0);
                let can_w = (te.measure_width(can_lbl, 12.0, s, FontRole::UiRegular) + px(28.0)).max(px(96.0));
                self.draw_button(
                    surf,
                    te,
                    dx + dw - px(20.0) - up_w,
                    by,
                    up_w,
                    bh,
                    up_lbl,
                    BtnStyle::Primary,
                    !uploading,
                    WidgetId::ModalConfirm,
                    pal,
                );
                self.draw_button(
                    surf,
                    te,
                    dx + dw - px(30.0) - up_w - can_w,
                    by,
                    can_w,
                    bh,
                    can_lbl,
                    BtnStyle::Secondary,
                    !uploading,
                    WidgetId::ModalClose,
                    pal,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_button(
        &mut self,
        surf: &mut ShmSurface,
        te: &mut TextEngine,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        label: &str,
        style: BtnStyle,
        enabled: bool,
        id: WidgetId,
        pal: Palette,
    ) {
        let tok = pal.tok;
        let s = self.scale;
        let r = ModernTokens::radius_px(tok.r_pill, w, h, s);
        let bw = self.px(1.0);
        let is_hov = enabled && self.hover.as_ref() == Some(&id);

        let (bg, border, fg, role, glow_col) = match style {
            BtnStyle::Primary => {
                if !enabled {
                    (
                        tok.card2,
                        Some(tok.border),
                        pal.text_disabled,
                        FontRole::UiBold,
                        None,
                    )
                } else if is_hov {
                    (
                        pal.accent_hover,
                        None,
                        theme::contrast_ink(pal.accent_hover),
                        FontRole::UiBold,
                        if !pal.light { Some(tok.accent) } else { None },
                    )
                } else {
                    (
                        tok.accent,
                        None,
                        tok.accent_ink,
                        FontRole::UiBold,
                        if !pal.light { Some(tok.accent) } else { None },
                    )
                }
            }
            BtnStyle::Secondary => {
                if !enabled {
                    (
                        tok.card,
                        Some(tok.border),
                        pal.text_disabled,
                        FontRole::UiRegular,
                        None,
                    )
                } else if is_hov {
                    (
                        tok.hover,
                        Some(tok.border_strong),
                        tok.text,
                        FontRole::UiRegular,
                        None,
                    )
                } else {
                    (
                        tok.card2,
                        Some(tok.border),
                        tok.text,
                        FontRole::UiRegular,
                        None,
                    )
                }
            }
            BtnStyle::Danger => {
                if !enabled {
                    (
                        tok.card,
                        Some(tok.border),
                        pal.text_disabled,
                        FontRole::UiBold,
                        None,
                    )
                } else if is_hov {
                    (
                        tok.danger,
                        Some(tok.danger),
                        theme::contrast_ink(tok.danger),
                        FontRole::UiBold,
                        if !pal.light { Some(tok.danger) } else { None },
                    )
                } else {
                    (
                        mix_rgb(tok.card, tok.danger, if pal.light { 0.12 } else { 0.20 }),
                        Some(mix_rgb(tok.border, tok.danger, 0.65)),
                        pal.bad,
                        FontRole::UiBold,
                        None,
                    )
                }
            }
        };

        if let Some(gc) = glow_col {
            let pad = self.px(2.0);
            fill_rounded_rect_alpha(
                surf,
                x - pad,
                y - pad,
                w + pad * 2,
                h + pad * 2,
                r + pad,
                gc,
                0.20,
            );
        }
        fill_rounded_rect(surf, x, y, w, h, r, bg);
        if let Some(bc) = border {
            stroke_rounded_rect(surf, x, y, w, h, r, bw, bc);
        }
        draw_text_fit(
            surf,
            te,
            x + self.px(8.0),
            y,
            w - self.px(16.0),
            h,
            label,
            12.0,
            9.5,
            s,
            role,
            fg,
            0,
        );
        self.hits.push(HitRect {
            id,
            x,
            y,
            w,
            h,
            enabled,
            cursor: if enabled {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            },
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_combo(
        &mut self,
        surf: &mut ShmSurface,
        te: &mut TextEngine,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        label: &str,
        id: WidgetId,
        pal: Palette,
    ) {
        let tok = pal.tok;
        let s = self.scale;
        let r = ModernTokens::radius_px(tok.r_input, w, h, s);
        let bw = self.px(1.0);
        let is_hov = self.hover.as_ref() == Some(&id);
        let bg = if is_hov { tok.hover } else { tok.card2 };
        let bc = if is_hov { tok.accent } else { tok.border };
        fill_rounded_rect(surf, x, y, w, h, r, bg);
        stroke_rounded_rect(surf, x, y, w, h, r, bw, bc);
        let dd_w = self.px(24.0);
        draw_text_fit(
            surf,
            te,
            x + self.px(10.0),
            y,
            (w - dd_w - self.px(10.0)).max(20),
            h,
            label,
            11.5,
            9.0,
            s,
            FontRole::UiRegular,
            tok.text,
            -1,
        );
        draw_down_chevron(
            surf,
            x + w - dd_w / 2,
            y + h / 2,
            (4.2 * s).max(4.0),
            if is_hov { tok.accent } else { tok.muted },
        );
        self.hits.push(HitRect {
            id,
            x,
            y,
            w,
            h,
            enabled: true,
            cursor: CursorKind::Pointer,
        });
    }

    // -----------------------------------------------------------------------
    // Actions & Dialog Helpers
    // -----------------------------------------------------------------------

    fn open_submit_modal(&mut self) {
        let Some(ref res) = self.current_result else {
            return;
        };
        let (allowed, reason) = upload::can_submit(res);
        if !allowed {
            self.modal = ModalState::Notice {
                title: i18n::tr(DISPLAY_NAME).to_string(),
                body: reason,
            };
            self.dirty = true;
            return;
        }
        let handle = settings::load_display_handle();
        let specs = res.get("specs").and_then(Value::as_object);
        let is_vm = specs
            .and_then(|s| s.get("is_vm"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let det_ff = specs
            .and_then(|s| s.get("form_factor"))
            .and_then(Value::as_str)
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| sysinfo::detect_form_factor(is_vm).to_ascii_lowercase());
        let ff_key = if is_vm || det_ff == "vm" {
            "server"
        } else {
            det_ff.as_str()
        };
        let ff_idx = FORM_FACTORS
            .iter()
            .position(|(_, k)| *k == ff_key)
            .unwrap_or(0);
        self.modal = ModalState::Submit {
            handle,
            form_factor_idx: ff_idx,
            preview: String::new(),
            size_label: i18n::tr("Payload Preview").to_string(),
            scroll_lines: 0,
            uploading: false,
            error: None,
        };
        self.refresh_submit_preview();
        self.dirty = true;
    }

    fn refresh_submit_preview(&mut self) {
        let Some(ref res) = self.current_result else {
            return;
        };
        if let ModalState::Submit {
            ref handle,
            form_factor_idx,
            ref mut preview,
            ref mut size_label,
            ..
        } = self.modal
        {
            let ff = FORM_FACTORS.get(form_factor_idx).map(|(_, k)| *k);
            match upload::build_submit_payload(res, handle.trim(), ff, "<server-nonce>", None, &[])
            {
                Ok(payload) => {
                    let compact = serde_json::to_string(&payload).unwrap_or_default();
                    let sz_kb = compact.len() as f64 / 1024.0;
                    *size_label = format!(
                        "{} ({sz_kb:.1} KB / 15.0 KB · {})",
                        i18n::tr("Payload Preview"),
                        upload::DEFAULT_BASE_URL
                    );
                    *preview = serde_json::to_string_pretty(&payload).unwrap_or_default();
                }
                Err(e) => {
                    *preview = format!("Preview error: {e}");
                }
            }
        }
    }

    fn export_sanitized_json_action(&mut self) {
        let Some(ref res) = self.current_result else {
            return;
        };
        // Respect NFUA_BENCH_EXPORT_JSON_PATH in test harness
        if paths::in_test() {
            if let Ok(over) = env::var("NFUA_BENCH_EXPORT_JSON_PATH") {
                if !over.is_empty() {
                    let mut p = PathBuf::from(over);
                    if !p.to_string_lossy().to_ascii_lowercase().ends_with(".json") {
                        p = PathBuf::from(format!("{}.json", p.display()));
                    }
                    match privacy::save_export_json(res, &p, &[]) {
                        Ok(_) => {
                            self.export_ack_until =
                                Some(Instant::now() + Duration::from_millis(1800));
                        }
                        Err(e) => {
                            self.modal = ModalState::Notice {
                                title: DISPLAY_NAME.to_string(),
                                body: format!("Could not export JSON:\n{e}"),
                            };
                        }
                    }
                    self.dirty = true;
                    return;
                }
            }
        }
        let desk = paths::home_dir().join("Desktop");
        let base_dir = if desk.is_dir() {
            desk
        } else {
            paths::home_dir()
        };
        let date_str = {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            history::format_local_iso(now)
                .split_whitespace()
                .next()
                .unwrap_or("today")
                .to_string()
        };
        let default_path = base_dir.join(format!("nfua-bench-{date_str}.json"));
        self.modal = ModalState::SavePath {
            title: i18n::tr("Export Sanitized Leaderboard JSON").to_string(),
            path: default_path.to_string_lossy().into_owned(),
            kind: SaveKind::SanitizedJson,
        };
        self.dirty = true;
    }

    fn launch_quick_action(&mut self, idx: usize) {
        let Some(&(label, cmd, extra)) = QUICK_ACTIONS.get(idx) else {
            return;
        };
        let disp_lbl = i18n::tr(label);
        if safety::gate().is_some() {
            self.modal = ModalState::Notice {
                title: i18n::tr(DISPLAY_NAME).to_string(),
                body: safety::dry_run_message(disp_lbl, cmd),
            };
            self.dirty = true;
            return;
        }
        let exe = find_executable(cmd);
        let Some(exe_path) = exe else {
            self.modal = ModalState::Notice {
                title: i18n::tr(DISPLAY_NAME).to_string(),
                body: format!("{disp_lbl} ({cmd}) — {}", i18n::tr("Not installed")),
            };
            self.dirty = true;
            return;
        };
        let _ = paths::spawn_reaped(
            Command::new(exe_path)
                .args(extra)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        );
    }
}

fn find_executable(cmd: &str) -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join(cmd);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let local = paths::home_dir().join(".local/bin").join(cmd);
    if local.is_file() {
        return Some(local);
    }
    None
}

fn resolve_theme_mode(pin: &str, shell_mode: ThemeMode) -> ThemeMode {
    match pin {
        "light" => ThemeMode::Light,
        "dark" => ThemeMode::Dark,
        _ => shell_mode,
    }
}

fn set_window_icon(conn: &RustConnection, win: Window) {
    if let Some(img) = assets::load_brand_icon() {
        let data = img.to_net_wm_icon();
        if let Ok(cookie) = conn.intern_atom(false, b"_NET_WM_ICON") {
            if let Ok(rep) = cookie.reply() {
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    win,
                    rep.atom,
                    AtomEnum::CARDINAL,
                    &data,
                );
            }
        }
    }
}

fn open_url(url: &str) {
    if safety::gate().is_some() {
        return;
    }
    let clean = upload::sanitize_share_url(Some(url));
    if clean.is_empty() {
        return;
    }
    let _ = paths::spawn_reaped(
        Command::new("xdg-open")
            .arg(&clean)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
}

// ---------------------------------------------------------------------------
// Main X11 Event Loop Entry Point
// ---------------------------------------------------------------------------

pub fn run_gui(quick_mode: bool) -> i32 {
    i18n::reload_active_locale();
    // Install clean signal handlers (self-pipe first so no signal is missed while idle)
    let sig_pipe = signal_pipe();
    if let Some((_, ref w)) = sig_pipe {
        SIG_PIPE_W.store(w.as_raw_fd(), Ordering::Relaxed);
    }
    unsafe {
        let handler = on_sig_stop as *const () as usize;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGHUP, handler);
    }

    let sock_path = ipc::socket_path(APP, false);
    let mut server = match LineServer::bind(&sock_path) {
        Ok(Some(s)) => Some(s),
        Ok(None) => {
            // Another instance grabbed it concurrently
            let _ = ipc::ask(&sock_path, "SHOW", Duration::from_secs(3));
            return 0;
        }
        Err(_) => None,
    };

    let (conn, screen_num) = match x11rb::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: cannot open X11 display: {e}");
            return 1;
        }
    };

    // Scale detection (honors NFUA_SCALE_FACTOR, NFUA_SHELL_SCALE, QT_SCREEN_SCALE_FACTORS, XSETTINGS)
    let scale = env::var("NFUA_SHELL_SCALE")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|&v| v.is_finite() && (0.5..=4.0).contains(&v))
        .unwrap_or_else(|| shm_surface::detect_scale_strict(Some(&conn), screen_num));

    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("{APP}: libfreetype / libfontconfig unavailable");
        return 1;
    };
    let mut cache = AssetCache::default();
    let mut icons = IconLoader::new();

    let mut app = BenchApp::new(scale);
    let min_w = (1000.0 * scale).round() as u32;
    let min_h = (640.0 * scale).round() as u32;
    let def_w = (1160.0 * scale).round() as u32;
    let def_h = (740.0 * scale).round() as u32;

    let store = WindowGeomStore::for_app(APP).ok();
    let saved_g = store
        .as_ref()
        .and_then(|st| st.load("main", scale))
        .unwrap_or_else(|| SavedGeom::new(120, 80, def_w, def_h, false, scale));
    let (init_x, init_y, init_w, init_h) = window_geom::clamp_to_workarea(
        &conn,
        screen_num,
        saved_g.x,
        saved_g.y,
        saved_g.w.max(min_w),
        saved_g.h.max(min_h),
        min_w,
        min_h,
    );
    app.width = init_w;
    app.height = init_h;

    let win_info = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        init_x,
        init_y,
        init_w,
        init_h,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW
            | EventMask::PROPERTY_CHANGE,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{APP}: window creation failed: {e}");
            return 1;
        }
    };
    let win = win_info.window;
    let gc = win_info.gc;
    let depth = win_info.depth;
    let root = win_info.root;

    window_geom::set_window_title(&conn, win, i18n::tr(DISPLAY_NAME));
    window_geom::set_wm_class(&conn, win, APP, APP);
    set_window_icon(&conn, win);

    let wm_protocols = conn
        .intern_atom(false, b"WM_PROTOCOLS")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    let wm_delete = conn
        .intern_atom(false, b"WM_DELETE_WINDOW")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    if wm_protocols != 0 && wm_delete != 0 {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            wm_protocols,
            AtomEnum::ATOM,
            &[wm_delete],
        );
    }

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, init_w, init_h);
    app.dirty = false;
    app.render(&mut text, &mut cache, &mut surf);

    // Map AFTER initial frame is rendered into SHM -> zero flash!
    let _ = conn.map_window(win);
    let _ = conn.sync();
    let _ = surf.present(&conn, win, gc, depth);
    let _ = conn.flush();

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clipboard = ClipboardManager::new(&conn).ok();
    // XKB-aware connection: the active layout group arrives in state bits 13-14, and keymap
    // changes arrive as XKB events (re-read below).
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut keys = PhysicalKeys::from_connection(&conn);
    let mut text_keys = CoreKeymap::from_connection(&conn);
    let mut l3_mask = xkb::level3_mask(&conn, &text_keys);
    // Live theme / font / locale changes: inotify-driven (zero idle wakeups); a timed re-check only
    // when inotify is unavailable.
    let mut theme_watch = FileWatcher::new(&[
        theme::theme_file(),
        theme::fonts_file(),
        i18n::locale_file(),
    ])
    .ok();
    let mut last_theme_poll = Instant::now();

    if quick_mode {
        app.start_benchmark(true);
    }

    let x_fd = conn.stream().as_raw_fd();
    let mut should_quit = false;

    while !should_quit && !SIG_STOP.load(Ordering::Relaxed) {
        // 1. Poll IPC LineServer
        if let Some(ref mut srv) = server {
            let mut want_raise = false;
            let mut want_quit = false;
            let mut new_theme_pin: Option<String> = None;

            srv.poll_once(|line, caller_pid| {
                let cmd = line.trim();
                if cmd == "SHOW" {
                    want_raise = true;
                    return Some("OK".into());
                }
                if cmd == "QUIT" {
                    want_quit = true;
                    return Some("OK".into());
                }
                if cmd == "STATUS" {
                    return Some(app.status_json());
                }
                let kt = settings::keys();
                cli::serve_hook(
                    cmd,
                    &kt,
                    settings::load,
                    |k, v| {
                        if let Some(why) = safety::gate_pid(caller_pid) {
                            return Err(why);
                        }
                        let mut m = Map::new();
                        m.insert(k.to_string(), v.clone());
                        settings::save(&m)?;
                        if k == "theme" {
                            if let Some(s) = v.as_str() {
                                new_theme_pin = Some(s.to_string());
                            }
                        }
                        Ok(())
                    },
                    || {
                        let mut m = Map::new();
                        m.insert("visible".into(), json!(true));
                        m.insert("index_version".into(), json!(INDEX_VERSION));
                        m.insert("season".into(), json!(SEASON));
                        m
                    },
                )
            });

            if want_raise {
                window_geom::raise_and_activate(&conn, root, win);
            }
            if let Some(pin) = new_theme_pin {
                app.set_theme_pin(&pin);
            }
            if want_quit {
                app.cancel_active();
                break;
            }
        }

        // 2. Poll background benchmark progress & timers
        if app.poll_benchmark() {
            app.dirty = true;
        }

        // Shell theme/font reload (inotify, or every THEME_POLL_MS without it)
        let theme_due = match theme_watch.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => last_theme_poll.elapsed() >= Duration::from_millis(THEME_POLL_MS),
        };
        if theme_due {
            last_theme_poll = Instant::now();
            let prev_locale = i18n::current_locale();
            if i18n::reload_active_locale() != prev_locale {
                window_geom::set_window_title(&conn, win, i18n::tr(DISPLAY_NAME));
                app.refresh_localized_fields();
            }
            app.reload_theme();
            text.reload_smoothing();
        }

        // 3. Drain all pending X11 events (coalescing MotionNotify & ConfigureNotify!)
        let mut latest_motion: Option<(i32, i32)> = None;
        let mut latest_size: Option<(u32, u32)> = None;
        let mut need_present = false;

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.count == 0 {
                        need_present = true;
                    }
                }
                Event::ConfigureNotify(cfg) => {
                    let nw = (cfg.width as u32).max(1);
                    let nh = (cfg.height as u32).max(1);
                    if nw != app.width || nh != app.height {
                        latest_size = Some((nw, nh));
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == wm_protocols && cm.data.as_data32()[0] == wm_delete {
                        should_quit = true;
                        break;
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref clip) = clipboard {
                        clip.handle_selection_request(&conn, &req);
                    }
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    keys = PhysicalKeys::from_connection(&conn);
                    text_keys = CoreKeymap::from_connection(&conn);
                    l3_mask = xkb::level3_mask(&conn, &text_keys);
                }
                Event::MappingNotify(_) => {
                    keys = PhysicalKeys::from_connection(&conn);
                    text_keys = CoreKeymap::from_connection(&conn);
                    l3_mask = xkb::level3_mask(&conn, &text_keys);
                }
                Event::SelectionClear(ev) => {
                    if let Some(ref mut clip) = clipboard {
                        clip.handle_selection_clear(&ev);
                    }
                }
                Event::MotionNotify(m) => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if let Some((is_modal, grab)) = app.sb_drag {
                        if is_modal {
                            if let (Some(sb), ModalState::Submit { scroll_lines, .. }) =
                                (app.modal_sb, &mut app.modal)
                            {
                                let ns = sb.drag_scroll(my, grab).max(0) as usize;
                                if ns != *scroll_lines {
                                    *scroll_lines = ns;
                                    app.dirty = true;
                                }
                            }
                        } else if let Some(sb) = app.hist_sb {
                            let ns = sb.drag_scroll(my, grab).max(0) as usize;
                            if ns != app.hist_scroll {
                                app.hist_scroll = ns;
                                app.dirty = true;
                            }
                        }
                    } else {
                        latest_motion = Some((mx, my));
                    }
                }
                Event::LeaveNotify(_) => {
                    let mut ch = false;
                    if app.hover.is_some() {
                        app.hover = None;
                        cursors.set(&conn, win, CursorKind::Arrow);
                        ch = true;
                    }
                    if app.sb_drag.is_none() && app.sb_hover.take().is_some() {
                        ch = true;
                    }
                    if ch {
                        app.dirty = true;
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    if app.sb_drag.take().is_some() {
                        let (mx, my) = (br.event_x as i32, br.event_y as i32);
                        app.sb_hover = if app.modal_sb.is_some_and(|sb| sb.hit_track(mx, my)) {
                            Some(true)
                        } else if app.hist_sb.is_some_and(|sb| sb.hit_track(mx, my)) {
                            Some(false)
                        } else {
                            None
                        };
                        app.dirty = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        match &mut app.modal {
                            ModalState::Submit { scroll_lines, .. } => {
                                let max_sc = app.modal_sb.map(|sb| sb.max_scroll as usize);
                                if dir < 0 {
                                    let next = scroll_lines.saturating_add(1);
                                    *scroll_lines = max_sc.map_or(next, |m| next.min(m));
                                } else {
                                    *scroll_lines = scroll_lines.saturating_sub(1);
                                }
                                app.dirty = true;
                            }
                            ModalState::None if app.active_tab == 1 => {
                                if dir < 0 {
                                    app.hist_scroll = app.hist_scroll.saturating_add(1);
                                } else {
                                    app.hist_scroll = app.hist_scroll.saturating_sub(1);
                                }
                                app.dirty = true;
                            }
                            _ => {}
                        }
                    } else if bp.detail == 1 {
                        let cx = bp.event_x as i32;
                        let cy = bp.event_y as i32;
                        if let (Some(sb), ModalState::Submit { scroll_lines, .. }) =
                            (app.modal_sb, &mut app.modal)
                        {
                            if let Some((grab, jump)) = sb.on_press(cx, cy) {
                                app.sb_drag = Some((true, grab));
                                app.sb_hover = Some(true);
                                if let Some(ns) = jump {
                                    *scroll_lines = ns.max(0) as usize;
                                }
                                app.dirty = true;
                                continue;
                            }
                        } else if matches!(app.modal, ModalState::None) && app.active_tab == 1 {
                            if let Some(sb) = app.hist_sb {
                                if let Some((grab, jump)) = sb.on_press(cx, cy) {
                                    app.sb_drag = Some((false, grab));
                                    app.sb_hover = Some(false);
                                    if let Some(ns) = jump {
                                        app.hist_scroll = ns.max(0) as usize;
                                    }
                                    app.dirty = true;
                                    continue;
                                }
                            }
                        }
                        let clicked = app
                            .hits
                            .iter()
                            .rev()
                            .find(|h| h.enabled && h.contains(cx, cy))
                            .cloned();
                        if let Some(hit) = clicked {
                            handle_click(
                                &conn,
                                screen_num,
                                win,
                                root,
                                gc,
                                depth,
                                &mut app,
                                &mut text,
                                &mut cache,
                                &mut icons,
                                &mut surf,
                                clipboard.as_mut(),
                                hit,
                            );
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    let sym = keys.shifted_keysym(kp.detail, kp.state.contains(ModMask::SHIFT));
                    let ctrl = kp.state.contains(ModMask::CONTROL);
                    // Text fields need the character of the active layout (e.g. Ukrainian),
                    // decoded from the cached multi-group keymap (no round trip per key).
                    let typed = if matches!(app.modal, ModalState::SavePath { .. } | ModalState::Submit { .. }) {
                        textinput::typed_char(&text_keys, kp.detail, u16::from(kp.state), l3_mask)
                    } else {
                        None
                    };
                    if handle_keypress(&mut app, sym, ctrl, typed) {
                        should_quit = true;
                        break;
                    }
                }
                _ => {}
            }
        }

        if should_quit {
            break;
        }

        if let Some((nw, nh)) = latest_size {
            app.width = nw;
            app.height = nh;
            surf.ensure_size(&conn, nw, nh);
            app.dirty = true;
        }

        if let Some((mx, my)) = latest_motion {
            let next_sb_hov = if matches!(app.modal, ModalState::Submit { .. }) {
                app.modal_sb.and_then(|sb| sb.hit_track(mx, my).then_some(true))
            } else if matches!(app.modal, ModalState::None) && app.active_tab == 1 {
                app.hist_sb.and_then(|sb| sb.hit_track(mx, my).then_some(false))
            } else {
                None
            };
            if next_sb_hov != app.sb_hover {
                app.sb_hover = next_sb_hov;
                app.dirty = true;
            }
            let hit = if next_sb_hov.is_some() {
                None
            } else {
                app.hits.iter().rev().find(|h| h.contains(mx, my))
            };
            let next_hov = hit.filter(|h| h.enabled).map(|h| h.id.clone());
            let next_cur = hit.map(|h| h.cursor).unwrap_or(CursorKind::Arrow);
            cursors.set(&conn, win, next_cur);
            if next_hov != app.hover {
                app.hover = next_hov;
                app.dirty = true;
            }
        }

        if should_quit || SIG_STOP.load(Ordering::Relaxed) {
            break;
        }

        if app.dirty {
            app.dirty = false;
            app.render(&mut text, &mut cache, &mut surf);
            let _ = surf.present(&conn, win, gc, depth);
        } else if need_present {
            let _ = surf.present(&conn, win, gc, depth);
        }

        if should_quit || SIG_STOP.load(Ordering::Relaxed) {
            break;
        }

        // 4. Wait efficiently via poll(2) (zero busy spin, zero idle wakeups)
        let mut fds = Vec::with_capacity(6);
        fds.push(libc::pollfd {
            fd: x_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        for fd in [
            theme_watch.as_ref().map(FileWatcher::as_raw_fd),
            sig_pipe.as_ref().map(|(r, _)| r.as_raw_fd()),
        ]
        .into_iter()
        .flatten()
        {
            fds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = server {
            fds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                fds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        let timeout_ms = if app.running
            || app.prog_hide_at.is_some()
            || app.copy_ack_until.is_some()
            || app.export_ack_until.is_some()
        {
            33
        } else if theme_watch.is_some() && sig_pipe.is_some() {
            -1
        } else {
            THEME_POLL_MS.saturating_sub(last_theme_poll.elapsed().as_millis() as u64).max(1) as i32
        };
        // SAFETY: `fds` is a live, correctly sized pollfd array.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc > 0 && fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            eprintln!("{APP}: X11 connection closed");
            break;
        }
    }
    SIG_PIPE_W.store(-1, Ordering::Relaxed);

    app.cancel_active();
    if let Some(ref st) = store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, root, win) {
            let _ = st.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
        }
    }
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    drop(server);
    0
}

#[allow(clippy::too_many_arguments)]
fn show_dropdown(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    root: Window,
    gc: u32,
    depth: u8,
    app: &mut BenchApp,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    surf: &mut ShmSurface,
    items: &[MenuItem],
    hit: &HitRect,
) -> Option<String> {
    let (rx, ry) = conn
        .translate_coordinates(win, root, hit.x as i16, (hit.y + hit.h) as i16)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((hit.x, hit.y + hit.h));
    let light = app.theme_mode == ThemeMode::Light;
    let mut repaint = || {
        let _ = surf.present(conn, win, gc, depth);
    };
    context_menu::show_context_menu_with_expose(
        conn,
        screen_num,
        text,
        icons,
        items,
        rx,
        ry,
        app.scale,
        None,
        Some(light),
        Some(&mut repaint),
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_click(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    root: Window,
    gc: u32,
    depth: u8,
    app: &mut BenchApp,
    text: &mut TextEngine,
    _cache: &mut AssetCache,
    icons: &mut IconLoader,
    surf: &mut ShmSurface,
    clipboard: Option<&mut ClipboardManager>,
    hit: HitRect,
) {
    match hit.id {
        WidgetId::NavTab(idx) => {
            if app.active_tab != idx {
                app.active_tab = idx;
                app.dirty = true;
            }
        }
        WidgetId::QuickAction(idx) => {
            app.launch_quick_action(idx);
        }
        WidgetId::ThemeCombo => {
            let items = vec![
                MenuItem::action("follow", i18n::tr("Follow Shell")),
                MenuItem::action("dark", i18n::tr("Dark")),
                MenuItem::action("light", i18n::tr("Light")),
            ];
            if let Some(picked) = show_dropdown(
                conn, screen_num, win, root, gc, depth, app, text, icons, surf, &items, &hit,
            ) {
                if safety::gate().is_none() {
                    let mut m = Map::new();
                    m.insert("theme".into(), json!(picked));
                    let _ = settings::save(&m);
                    app.set_theme_pin(&picked);
                }
            }
        }
        WidgetId::MountCombo => {
            let items: Vec<MenuItem> = app
                .mounts
                .iter()
                .enumerate()
                .map(|(i, (lbl, _))| MenuItem::action(i.to_string(), lbl))
                .collect();
            if let Some(picked) = show_dropdown(
                conn, screen_num, win, root, gc, depth, app, text, icons, surf, &items, &hit,
            ) {
                if let Ok(idx) = picked.parse::<usize>() {
                    if idx < app.mounts.len() {
                        app.mount_idx = idx;
                        app.dirty = true;
                    }
                }
            }
        }
        WidgetId::BaseCombo => {
            if app.compat_baselines.is_empty() {
                return;
            }
            let items: Vec<MenuItem> = app
                .compat_baselines
                .iter()
                .enumerate()
                .map(|(i, (lbl, _))| MenuItem::action(i.to_string(), lbl))
                .collect();
            if let Some(picked) = show_dropdown(
                conn, screen_num, win, root, gc, depth, app, text, icons, surf, &items, &hit,
            ) {
                if let Ok(idx) = picked.parse::<usize>() {
                    if idx < app.compat_baselines.len() {
                        app.base_idx = idx;
                        app.recompute_active_delta();
                        app.dirty = true;
                    }
                }
            }
        }
        WidgetId::QuickBtn => app.start_benchmark(true),
        WidgetId::RunBtn => app.start_benchmark(false),
        WidgetId::StopBtn => {
            app.cancel_active();
            app.prog_label = i18n::tr("Benchmark cancelled.").to_string();
            app.prog_hide_at = Some(Instant::now() + Duration::from_millis(1200));
            app.dirty = true;
        }
        WidgetId::CopyCardBtn => {
            if let Some(ref res) = app.current_result {
                if let Ok(bytes) = card::png_bytes(res, app.active_delta.as_ref(), &[]) {
                    if let Some(clip) = clipboard {
                        clip.set_png(conn, win, bytes);
                    }
                    app.copy_ack_until = Some(Instant::now() + Duration::from_millis(1800));
                    app.dirty = true;
                }
            }
        }
        WidgetId::SaveCardBtn => {
            if app.current_result.is_some() {
                let default_p = paths::home_dir()
                    .join("Desktop")
                    .join("nfua-performance-card.png");
                app.modal = ModalState::SavePath {
                    title: i18n::tr("Save Flex Card PNG").to_string(),
                    path: default_p.to_string_lossy().into_owned(),
                    kind: SaveKind::FlexCard,
                };
                app.dirty = true;
            }
        }
        WidgetId::SubmitBtn => app.open_submit_modal(),
        WidgetId::ShareUrlLink => {
            if let Some(url) = app
                .current_result
                .as_ref()
                .and_then(|r| r.get("share_url"))
                .and_then(Value::as_str)
            {
                open_url(url);
            }
        }
        WidgetId::ExportJsonBtn => app.export_sanitized_json_action(),
        WidgetId::ExportProofCardBtn => {
            let out_path = if paths::in_test() {
                env::var("NFUA_BENCH_EXPORT_PROOF_PATH")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            } else {
                None
            }
            .unwrap_or_else(|| {
                let desk = paths::home_dir().join("Desktop");
                if desk.is_dir() {
                    desk.join("nfua-proof-card.png")
                } else {
                    paths::home_dir().join("nfua-proof-card.png")
                }
            });

            if !safety::can_save_history(&out_path) {
                app.modal = ModalState::Notice {
                    title: i18n::tr(DISPLAY_NAME).to_string(),
                    body: safety::gate_message(&[]),
                };
                app.dirty = true;
                return;
            }

            let data = proof_card::collect_proof_data(app.current_result.as_ref(), &[]);
            match proof_card::save_proof_png_with_bytes(&data, &out_path, &[]) {
                Ok((saved, bytes)) => {
                    if let Some(clip) = clipboard {
                        clip.set_png(conn, win, bytes);
                    }
                    app.proof_ack_until = Some(Instant::now() + Duration::from_millis(2200));
                    app.prog_step = 6;
                    app.prog_total = 6;
                    app.prog_label = format!(
                        "{}: {} ({} {}/100)",
                        i18n::tr("Saved"),
                        saved.display(),
                        data.grade.as_str(),
                        data.score,
                    );
                    app.prog_hide_at = Some(Instant::now() + Duration::from_millis(3800));
                }
                Err(e) => {
                    app.modal = ModalState::Notice {
                        title: i18n::tr(DISPLAY_NAME).to_string(),
                        body: format!("{}\n{e}", i18n::tr("Error")),
                    };
                }
            }
            app.dirty = true;
        }
        WidgetId::HistoryRow(idx) => {
            app.selected_hist_row = Some(idx);
            app.dirty = true;
        }
        WidgetId::ExportSelectedBtn => {
            if app.selected_hist_row.is_some() && !app.runs.is_empty() {
                let default_p = paths::home_dir()
                    .join("Desktop")
                    .join("nfua-performance-card.png");
                app.modal = ModalState::SavePath {
                    title: i18n::tr("Export Flex Card PNG").to_string(),
                    path: default_p.to_string_lossy().into_owned(),
                    kind: SaveKind::SelectedCard,
                };
                app.dirty = true;
            }
        }
        WidgetId::ClearHistoryBtn => {
            if !safety::can_save_history(&history::path()) {
                app.modal = ModalState::Notice {
                    title: i18n::tr(DISPLAY_NAME).to_string(),
                    body: safety::gate_message(&[]),
                };
                app.dirty = true;
                return;
            }
            let _ = history::clear();
            app.current_result = None;
            app.active_delta = None;
            app.refresh_history();
            app.dirty = true;
        }
        WidgetId::ModalClose => {
            app.modal = ModalState::None;
            app.dirty = true;
        }
        WidgetId::ModalFormFactor => {
            if let ModalState::Submit {
                ref mut form_factor_idx,
                ..
            } = app.modal
            {
                *form_factor_idx = (*form_factor_idx + 1) % FORM_FACTORS.len();
            }
            app.refresh_submit_preview();
            app.dirty = true;
        }
        WidgetId::ModalConfirm => confirm_modal(app),
        WidgetId::ModalHandleInput | WidgetId::ModalPathInput => {}
    }
}

fn confirm_modal(app: &mut BenchApp) {
    let taken = std::mem::replace(&mut app.modal, ModalState::None);
    match taken {
        ModalState::SavePath { path, kind, .. } => {
            let mut p = path.trim().to_string();
            if p.is_empty() {
                app.dirty = true;
                return;
            }
            match kind {
                SaveKind::FlexCard => {
                    if !p.to_ascii_lowercase().ends_with(".png") {
                        p.push_str(".png");
                    }
                    if let Some(ref res) = app.current_result {
                        if let Err(e) =
                            card::save_png(res, Path::new(&p), app.active_delta.as_ref(), &[])
                        {
                            app.modal = ModalState::Notice {
                                title: DISPLAY_NAME.to_string(),
                                body: format!("Could not save Flex Card:\n{e}"),
                            };
                        }
                    }
                }
                SaveKind::SelectedCard => {
                    if !p.to_ascii_lowercase().ends_with(".png") {
                        p.push_str(".png");
                    }
                    if let Some(sel) = app.selected_hist_row.and_then(|i| app.runs.get(i)) {
                        if let Err(e) = card::save_png(sel, Path::new(&p), None, &[]) {
                            app.modal = ModalState::Notice {
                                title: DISPLAY_NAME.to_string(),
                                body: format!("Could not save Flex Card:\n{e}"),
                            };
                        }
                    }
                }
                SaveKind::SanitizedJson => {
                    if !p.to_ascii_lowercase().ends_with(".json") {
                        p.push_str(".json");
                    }
                    if let Some(ref res) = app.current_result {
                        match privacy::save_export_json(res, Path::new(&p), &[]) {
                            Ok(_) => {
                                app.export_ack_until =
                                    Some(Instant::now() + Duration::from_millis(1800));
                            }
                            Err(e) => {
                                app.modal = ModalState::Notice {
                                    title: DISPLAY_NAME.to_string(),
                                    body: format!("Could not export JSON:\n{e}"),
                                };
                            }
                        }
                    }
                }
            }
            app.dirty = true;
        }
        ModalState::Submit {
            handle,
            form_factor_idx,
            preview,
            size_label,
            scroll_lines,
            ..
        } => {
            let Some(ref cur) = app.current_result else {
                return;
            };
            let ff = FORM_FACTORS.get(form_factor_idx).map(|(_, k)| *k);
            if safety::gate().is_none() {
                let mut m = Map::new();
                m.insert("display_handle".into(), json!(handle.trim()));
                let _ = settings::save(&m);
            }
            match upload::submit(cur, handle.trim(), ff, upload::DEFAULT_BASE_URL, 8, None, &[]) {
                Ok(resp) => {
                    let wp = resp
                        .get("world_percentile")
                        .and_then(Value::as_i64)
                        .unwrap_or(50);
                    let share = upload::sanitize_share_url(
                        resp.get("share_url").and_then(Value::as_str),
                    );
                    if let Some(ref mut cur_mut) = app.current_result {
                        if let Some(obj) = cur_mut.as_object_mut() {
                            obj.insert("world_percentile".into(), json!(wp));
                            obj.insert(
                                "world_label".into(),
                                json!(format!("Top {wp}% in the world")),
                            );
                            if !share.is_empty() {
                                obj.insert("share_url".into(), json!(share));
                            }
                        }
                    }
                    app.refresh_history();
                    let standing = {
                        let tmpl = i18n::tr("Top 0.1% in the world");
                        if tmpl.contains("0.1") {
                            tmpl.replacen("0.1", &wp.to_string(), 1)
                        } else if tmpl.contains("0,1") {
                            tmpl.replacen("0,1", &wp.to_string(), 1)
                        } else {
                            format!("Top {wp}% in the world")
                        }
                    };
                    let mut msg = standing;
                    if !share.is_empty() {
                        msg.push_str(&format!("\n{share}"));
                    }
                    app.modal = ModalState::Notice {
                        title: i18n::tr(DISPLAY_NAME).to_string(),
                        body: msg,
                    };
                }
                Err(e) => {
                    app.modal = ModalState::Submit {
                        handle,
                        form_factor_idx,
                        preview,
                        size_label,
                        scroll_lines,
                        uploading: false,
                        error: Some(format!("Leaderboard upload failed: {e}")),
                    };
                }
            }
            app.dirty = true;
        }
        other => {
            app.modal = other;
            app.dirty = true;
        }
    }
}

fn handle_keypress(app: &mut BenchApp, sym: u32, ctrl: bool, typed: Option<char>) -> bool {
    const XK_ESCAPE: u32 = 0xff1b;
    const XK_RETURN: u32 = 0xff0d;
    const XK_BACKSPACE: u32 = 0xff08;
    const XK_UP: u32 = 0xff52;
    const XK_DOWN: u32 = 0xff54;
    const XK_TAB: u32 = 0xff09;

    if ctrl && (sym == b'q' as u32 || sym == b'Q' as u32) {
        return true;
    }

    match &mut app.modal {
        ModalState::None => match sym {
            s if s == b'1' as u32 => {
                app.active_tab = 0;
                app.dirty = true;
            }
            s if s == b'2' as u32 => {
                app.active_tab = 1;
                app.dirty = true;
            }
            s if s == b'3' as u32 => {
                app.active_tab = 2;
                app.dirty = true;
            }
            XK_TAB => {
                app.active_tab = (app.active_tab + 1) % 3;
                app.dirty = true;
            }
            XK_UP if app.active_tab == 1 => {
                if let Some(sel) = app.selected_hist_row {
                    if sel > 0 {
                        app.selected_hist_row = Some(sel - 1);
                        app.hist_scroll =
                            textinput::scroll_to_show(app.hist_scroll, sel - 1, app.hist_vis_rows);
                        app.dirty = true;
                    }
                }
            }
            XK_DOWN if app.active_tab == 1 => {
                if let Some(sel) = app.selected_hist_row {
                    if sel + 1 < app.runs.len() {
                        app.selected_hist_row = Some(sel + 1);
                        app.hist_scroll =
                            textinput::scroll_to_show(app.hist_scroll, sel + 1, app.hist_vis_rows);
                        app.dirty = true;
                    }
                }
            }
            _ => {}
        },
        ModalState::Notice { .. } => {
            if sym == XK_ESCAPE || sym == XK_RETURN {
                app.modal = ModalState::None;
                app.dirty = true;
            }
        }
        ModalState::SavePath { ref mut path, .. } => {
            if sym == XK_ESCAPE {
                app.modal = ModalState::None;
                app.dirty = true;
            } else if sym == XK_RETURN {
                confirm_modal(app);
            } else if sym == XK_BACKSPACE {
                path.pop();
                app.dirty = true;
            } else if let Some(ch) = typed.filter(|_| !ctrl) {
                path.push(ch);
                app.dirty = true;
            }
        }
        ModalState::Submit {
            ref mut handle,
            ref mut scroll_lines,
            ..
        } => {
            if sym == XK_ESCAPE {
                app.modal = ModalState::None;
                app.dirty = true;
            } else if sym == XK_RETURN {
                confirm_modal(app);
            } else if sym == XK_UP {
                *scroll_lines = scroll_lines.saturating_sub(2);
                app.dirty = true;
            } else if sym == XK_DOWN {
                *scroll_lines = scroll_lines.saturating_add(2);
                app.dirty = true;
            } else if sym == XK_BACKSPACE {
                handle.pop();
                app.refresh_submit_preview();
                app.dirty = true;
            } else if let Some(ch) = typed.filter(|_| !ctrl && handle.chars().count() < 32) {
                handle.push(ch);
                app.refresh_submit_preview();
                app.dirty = true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_export_proof_card_button_renders_and_enabled_without_bench_run() {
        let Some(mut te) = TextEngine::new(None) else {
            return;
        };
        let mut cache = AssetCache::default();
        let mut app = BenchApp::new(2.0);
        app.current_result = None;
        app.width = 2320;
        app.height = 1480;
        let mut surf = ShmSurface::new_offscreen(app.width, app.height);
        app.render(&mut te, &mut cache, &mut surf);

        let hit = app
            .hits
            .iter()
            .find(|h| h.id == WidgetId::ExportProofCardBtn)
            .expect("ExportProofCardBtn hit box missing");
        assert!(hit.enabled);
        assert!(hit.w > 100 && hit.h > 20);
    }
}
