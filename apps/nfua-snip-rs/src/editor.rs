//! Marker Editor window (`06_editor_dark.png` / `07_editor_light.png`),
//! Post-Capture floating micro-bar (`08_post_bar_dark.png`), and
//! always-on-top `PinnedWindow`, matching the Python reference 1:1 at 200% HiDPI.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use nfua_common_rs::i18n;
use nfua_common_rs::shm_surface::{create_popup_window, ShmSurface};
use nfua_common_rs::scrollbar::clamp_len;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::ThemeMode;
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, ZeroFlickerWindow};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, EventMask, StackMode, Window,
};
use x11rb::rust_connection::RustConnection;

use crate::draw::{
    self, fill_circle_aa, fill_rounded_rect_alpha, stroke_circle_aa, stroke_rounded_rect_alpha,
    PxRect, COL_QUICK, UI_FONT_PX,
};

/// The 6 marker swatches in exact order (keys `1`..`6`).
pub const MARKER_COLORS: &[(&str, (u8, u8, u8))] = &[
    ("red", (0xe8, 0x11, 0x23)),    // #e81123
    ("yellow", (0xff, 0xd8, 0x00)), // #ffd800
    ("green", (0x16, 0xc6, 0x0c)),  // #16c60c
    ("blue", (0x00, 0x63, 0xe1)),   // #0063e1
    ("black", (0x00, 0x00, 0x00)),  // #000000
    ("white", (0xff, 0xff, 0xff)),  // #ffffff
];

pub fn marker_color_index(name: &str) -> usize {
    MARKER_COLORS
        .iter()
        .position(|(n, _)| n.eq_ignore_ascii_case(name))
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorAction {
    None,
    CopyImage,
    Pin,
    Save { open_in_paint: bool },
    CopyText,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorButton {
    Undo,
    Redo,
    Copy,
    Pin,
    Text,
    Save,
    Paint,
}

impl EditorButton {
    fn label(self) -> &'static str {
        match self {
            Self::Undo => i18n::tr("Undo"),
            Self::Redo => i18n::tr("Redo"),
            Self::Copy => i18n::tr("Copy"),
            Self::Pin => i18n::tr("Pin"),
            Self::Text => i18n::tr("Text"),
            Self::Save => i18n::tr("Save"),
            Self::Paint => i18n::tr("Paint"),
        }
    }
}

const EDITOR_BUTTONS: [EditorButton; 7] = [
    EditorButton::Undo,
    EditorButton::Redo,
    EditorButton::Copy,
    EditorButton::Pin,
    EditorButton::Text,
    EditorButton::Save,
    EditorButton::Paint,
];

#[derive(Debug, Clone)]
struct Stroke {
    color: (u8, u8, u8),
    points: Vec<(f32, f32)>,
}

/// `true` for the editor's Redo chords: Ctrl+Y, Ctrl+Shift+Z (keysym of the
/// unshifted key, Ctrl already checked by the caller).
pub fn is_redo_key(keysym: u32, shift: bool) -> bool {
    matches!(keysym, 0x0079 | 0x0059) || (shift && matches!(keysym, 0x007a | 0x005a))
}

/// Smallest editor width (physical px) at which the 6 swatches and the 7 toolbar
/// buttons fit side by side without the buttons running off the right edge.
/// Mirrors the geometry in [`EditorWin::relayout`] (`s` = swatch size).
pub fn editor_toolbar_min_width(s: i32, scale: f32) -> i32 {
    let pad_x = (s / 3).max(6);
    let gap = (s / 5).max(4);
    let btn_w = (64.0 * scale).round() as i32;
    let btn_gap = (6.0 * scale).round() as i32;
    let n = EDITOR_BUTTONS.len() as i32;
    pad_x + 6 * (s + gap) + gap + n * btn_w + (n - 1) * btn_gap + pad_x
}

/// Pinned-window size for an `img_w x img_h` snip at `zoom`: one uniform factor so the
/// picture is never squashed, shrunk to fit `max_w x max_h` (screen / 1800x1200 logical),
/// and at least `min_w x min_h` so the close button stays usable. Never panics, even when
/// the screen is smaller than the minimum.
pub fn fit_pinned_size(img_w: u32, img_h: u32, zoom: f32, min_w: u32, min_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let iw = img_w.max(1) as f32;
    let ih = img_h.max(1) as f32;
    let max_w = max_w.max(1);
    let max_h = max_h.max(1);
    let z = if zoom.is_finite() && zoom > 0.0 { zoom } else { 1.0 };
    let k = z.min(max_w as f32 / iw).min(max_h as f32 / ih);
    let w = (iw * k).round().max(1.0) as i32;
    let h = (ih * k).round().max(1.0) as i32;
    (
        clamp_len(w, min_w as i32, max_w as i32) as u32,
        clamp_len(h, min_h as i32, max_h as i32) as u32,
    )
}

/// Marker strokes over the snipped image, in image pixel space.
///
/// Pure pixel state (no X11), so stroke, undo and redo behaviour is unit-testable.
#[derive(Debug, Clone)]
pub struct StrokeCanvas {
    /// Original snipped BGRA image (real physical pixels, DPR 1).
    pub base: Vec<u8>,
    /// `base` with every finished and in-progress stroke painted on it.
    pub composited: Vec<u8>,
    pub w: u32,
    pub h: u32,
    /// Marker radius in image pixels.
    pub radius: f32,
    strokes: Vec<Stroke>,
    redo_stack: Vec<Stroke>,
    drawing: bool,
}

impl StrokeCanvas {
    pub fn new(base: Vec<u8>, w: u32, h: u32, pen_w_px: f32) -> Self {
        Self {
            composited: base.clone(),
            base,
            w,
            h,
            radius: (pen_w_px * 0.5).max(1.0),
            strokes: Vec::new(),
            redo_stack: Vec::new(),
            drawing: false,
        }
    }

    pub fn is_drawing(&self) -> bool {
        self.drawing
    }

    pub fn stroke_count(&self) -> usize {
        self.strokes.len()
    }

    pub fn can_redo(&self) -> bool {
        !self.drawing && !self.redo_stack.is_empty()
    }

    fn paint_seg(&mut self, a: (f32, f32), b: (f32, f32), color: (u8, u8, u8)) {
        draw::draw_segment_bgra_aa(
            &mut self.composited,
            self.w,
            self.h,
            a.0,
            a.1,
            b.0,
            b.1,
            self.radius,
            color,
        );
    }

    /// Start a stroke at image point `pt`. A new stroke ends the redo history.
    pub fn begin(&mut self, pt: (f32, f32), color: (u8, u8, u8)) {
        self.drawing = true;
        self.redo_stack.clear();
        self.strokes.push(Stroke {
            color,
            points: vec![pt],
        });
        self.paint_seg(pt, pt, color);
    }

    /// Extend the active stroke to `pt`. Returns `true` when pixels changed.
    pub fn extend(&mut self, pt: (f32, f32)) -> bool {
        if !self.drawing {
            return false;
        }
        let Some(st) = self.strokes.last_mut() else {
            return false;
        };
        let Some(&last) = st.points.last() else {
            return false;
        };
        if (pt.0 - last.0).abs() <= 0.25 && (pt.1 - last.1).abs() <= 0.25 {
            return false;
        }
        let color = st.color;
        st.points.push(pt);
        self.paint_seg(last, pt, color);
        true
    }

    /// Finish the active stroke at `pt` (the release position), so a quick flick
    /// whose motion events were not processed yet still keeps its whole tail.
    /// Returns `true` when pixels changed.
    pub fn end(&mut self, pt: (f32, f32)) -> bool {
        if !self.drawing {
            return false;
        }
        let changed = self.extend(pt);
        self.drawing = false;
        changed
    }

    pub fn undo(&mut self) -> bool {
        if self.drawing {
            return false;
        }
        let Some(st) = self.strokes.pop() else {
            return false;
        };
        self.redo_stack.push(st);
        self.rebuild();
        true
    }

    pub fn redo(&mut self) -> bool {
        if self.drawing {
            return false;
        }
        let Some(st) = self.redo_stack.pop() else {
            return false;
        };
        self.strokes.push(st);
        self.rebuild();
        true
    }

    fn rebuild(&mut self) {
        self.composited.copy_from_slice(&self.base);
        let strokes = std::mem::take(&mut self.strokes);
        for s in &strokes {
            if let Some(&first) = s.points.first() {
                self.paint_seg(first, first, s.color);
                for pair in s.points.windows(2) {
                    self.paint_seg(pair[0], pair[1], s.color);
                }
            }
        }
        self.strokes = strokes;
    }
}

pub const MAX_EDITOR_DIM: u32 = 8192;

/// Clamp incoming X11 resize dimensions to valid bounds so an extreme `ConfigureNotify`
/// cannot trigger multi-gigabyte SHM/pixel allocations.
pub fn clamp_editor_dims(w: u32, h: u32, max_w: u32, max_h: u32) -> Option<(u32, u32)> {
    if w == 0 || h == 0 {
        return None;
    }
    let mw = max_w.clamp(1, MAX_EDITOR_DIM);
    let mh = max_h.clamp(1, MAX_EDITOR_DIM);
    Some((w.min(mw), h.min(mh)))
}

/// Native X11 Marker Editor window following `theme.json` `"apps"` mode live.
pub struct EditorWin {
    pub zfw: ZeroFlickerWindow,
    pub surface: ShmSurface,
    pub width: u32,
    pub height: u32,
    max_w: u32,
    max_h: u32,
    pub scale: f32,
    pub mode: ThemeMode,
    pub img_w: u32,
    pub img_h: u32,
    /// Snipped image + marker strokes (image pixel space).
    pub canvas: StrokeCanvas,
    pub color_idx: usize,
    /// Canvas display geometry inside the window.
    canvas_rect: PxRect,
    toolbar_h: i32,
    swatch_rects: [PxRect; 6],
    btn_rects: [(PxRect, EditorButton, &'static str); 7],
    hovered_btn: Option<EditorButton>,
    pressed_btn: Option<EditorButton>,
    hovered_swatch: Option<usize>,
    pub clip_dirty_at: Option<Instant>,
}

impl EditorWin {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        conn: &RustConnection,
        screen_num: usize,
        text: &mut Option<TextEngine>,
        base_bgra: Vec<u8>,
        img_w: u32,
        img_h: u32,
        scale: f32,
        mode: ThemeMode,
        marker_width_logical: i64,
        marker_color_name: &str,
    ) -> Result<Self, String> {
        let scr = &conn.setup().roots[screen_num];
        let scr_w = scr.width_in_pixels as i32;
        let scr_h = scr.height_in_pixels as i32;

        let lh = text
            .as_mut()
            .map(|e| e.line_metrics(UI_FONT_PX, scale, FontRole::UiRegular).2)
            .unwrap_or_else(|| (16.0 * scale).round() as i32)
            .max(16);
        let sw_sz = ((lh as f32) * 1.7).round() as i32;
        let tb_pad_y = (sw_sz / 4).max(4);
        let toolbar_h = sw_sz + 2 * tb_pad_y;
        let margin = (sw_sz / 2).max(8);

        let max_canvas_w = (scr_w - 2 * margin - lh * 2).max(200);
        let max_canvas_h = (scr_h - toolbar_h - 2 * margin - lh * 4).max(160);
        let k = (1.0f32)
            .min(max_canvas_w as f32 / img_w.max(1) as f32)
            .min(max_canvas_h as f32 / img_h.max(1) as f32);
        let disp_w = ((img_w as f32 * k).ceil() as i32).max(1);
        let disp_h = ((img_h as f32 * k).ceil() as i32).max(1);

        let min_btn_w = editor_button_width(text, scale);
        let pad_x = (sw_sz / 3).max(6);
        let gap = (sw_sz / 5).max(4);
        let btn_gap = (6.0 * scale).round() as i32;
        let btn_cnt = EDITOR_BUTTONS.len() as i32;
        let dyn_toolbar_min =
            pad_x + 6 * (sw_sz + gap) + gap + btn_cnt * min_btn_w + (btn_cnt - 1) * btn_gap + pad_x;
        let min_area_w = (10 * sw_sz)
            .max((520.0 * scale).round() as i32)
            .max(editor_toolbar_min_width(sw_sz, scale))
            .max(dyn_toolbar_min);
        let min_area_h = 4 * sw_sz;
        // `clamp_len`: a screen smaller than the minimum shrinks the window instead of
        // wrapping a negative width into a 4-billion-pixel u32.
        let win_w = clamp_len(disp_w + 2 * margin, min_area_w, scr_w - 20) as u32;
        let win_h = clamp_len(
            toolbar_h + disp_h + 2 * margin,
            toolbar_h + min_area_h,
            scr_h - 40,
        ) as u32;
        let wx = ((scr_w - win_w as i32) / 2).max(0);
        let wy = ((scr_h - win_h as i32) / 2).max(0);

        let mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW;
        let zfw = window_geom::create_zero_flicker_window(
            conn,
            screen_num,
            wx,
            wy,
            win_w,
            win_h,
            min_area_w as u32,
            (toolbar_h + min_area_h) as u32,
            None,
            mask,
        )?;
        window_geom::set_window_title(conn, zfw.window, i18n::tr("Snip"));
        window_geom::set_wm_class(conn, zfw.window, "nfua-snip", "Snip");

        let canvas = StrokeCanvas::new(
            base_bgra,
            img_w,
            img_h,
            (marker_width_logical.clamp(1, 20) as f32) * scale,
        );
        let mut ed = Self {
            zfw,
            surface: ShmSurface::new(conn),
            width: win_w,
            height: win_h,
            max_w: (scr_w.max(1920) as u32).min(MAX_EDITOR_DIM),
            max_h: (scr_h.max(1080) as u32).min(MAX_EDITOR_DIM),
            scale,
            mode,
            img_w,
            img_h,
            canvas,
            color_idx: marker_color_index(marker_color_name),
            canvas_rect: PxRect::default(),
            toolbar_h,
            swatch_rects: [PxRect::default(); 6],
            btn_rects: [
                (PxRect::default(), EditorButton::Undo, EditorButton::Undo.label()),
                (PxRect::default(), EditorButton::Redo, EditorButton::Redo.label()),
                (PxRect::default(), EditorButton::Copy, EditorButton::Copy.label()),
                (PxRect::default(), EditorButton::Pin, EditorButton::Pin.label()),
                (PxRect::default(), EditorButton::Text, EditorButton::Text.label()),
                (PxRect::default(), EditorButton::Save, EditorButton::Save.label()),
                (PxRect::default(), EditorButton::Paint, EditorButton::Paint.label()),
            ],
            hovered_btn: None,
            pressed_btn: None,
            hovered_swatch: None,
            clip_dirty_at: None,
        };
        ed.relayout(text);
        ed.surface.ensure_size(conn, ed.width, ed.height);
        ed.render(text);
        let _ = conn.map_window(ed.zfw.window);
        let _ = ed.surface.present(conn, ed.zfw.window, ed.zfw.gc, ed.zfw.depth);
        window_geom::raise_and_activate(conn, ed.zfw.root, ed.zfw.window);
        let _ = conn.flush();
        Ok(ed)
    }

    pub fn relayout(&mut self, text: &mut Option<TextEngine>) {
        let lh = text
            .as_mut()
            .map(|e| e.line_metrics(UI_FONT_PX, self.scale, FontRole::UiRegular).2)
            .unwrap_or_else(|| (16.0 * self.scale).round() as i32)
            .max(16);
        let s = ((lh as f32) * 1.7).round() as i32;
        let pad_x = (s / 3).max(6);
        let pad_y = (s / 4).max(4);
        let gap = (s / 5).max(4);
        self.toolbar_h = s + 2 * pad_y;

        // Swatches on the left
        let mut sx = pad_x;
        for rc in &mut self.swatch_rects {
            *rc = PxRect::new(sx, pad_y, s, s);
            sx += s + gap;
        }

        // 7 buttons on the right: Undo, Redo, Copy, Pin, Text, Save, Paint
        for (_, kind, lbl) in &mut self.btn_rects {
            *lbl = kind.label();
        }
        let btn_h = (s - (2.0 * self.scale).round() as i32).max(lh + 8);
        let btn_y = (self.toolbar_h - btn_h) / 2;
        let btn_w = editor_button_width(text, self.scale);
        let btn_gap = (6.0 * self.scale).round() as i32;
        let btn_cnt = self.btn_rects.len() as i32;
        let total_btns_w = btn_cnt * btn_w + (btn_cnt - 1) * btn_gap;
        let mut bx = (self.width as i32 - pad_x - total_btns_w).max(sx + gap);
        for (rc, _, _) in &mut self.btn_rects {
            *rc = PxRect::new(bx, btn_y, btn_w, btn_h);
            bx += btn_w + btn_gap;
        }

        // Centered canvas area below toolbar
        let margin = (s / 2).max(8);
        let area_x = margin;
        let area_y = self.toolbar_h + margin;
        let area_w = (self.width as i32 - 2 * margin).max(1);
        let area_h = (self.height as i32 - self.toolbar_h - 2 * margin).max(1);
        let k = (1.0f32)
            .min(area_w as f32 / self.img_w.max(1) as f32)
            .min(area_h as f32 / self.img_h.max(1) as f32);
        let cw = ((self.img_w as f32 * k).round() as i32).max(1);
        let ch = ((self.img_h as f32 * k).round() as i32).max(1);
        let cx = area_x + (area_w - cw) / 2;
        let cy = area_y + (area_h - ch) / 2;
        self.canvas_rect = PxRect::new(cx, cy, cw, ch);
    }

    pub fn refresh_locale(&mut self, conn: &RustConnection, text: &mut Option<TextEngine>) {
        window_geom::set_window_title(conn, self.zfw.window, i18n::tr("Snip"));
        self.relayout(text);
        self.render(text);
        let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
        let _ = conn.flush();
    }

    pub fn set_theme(&mut self, mode: ThemeMode, conn: &RustConnection, text: &mut Option<TextEngine>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.render(text);
        let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
        let _ = conn.flush();
    }

    pub fn resize(&mut self, w: u32, h: u32, conn: &RustConnection, text: &mut Option<TextEngine>) {
        let Some((w, h)) = clamp_editor_dims(w, h, self.max_w, self.max_h) else {
            return;
        };
        if w == self.width && h == self.height {
            return;
        }
        self.width = w;
        self.height = h;
        self.relayout(text);
        self.surface.ensure_size(conn, w, h);
        self.render(text);
        let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
        let _ = conn.flush();
    }

    /// `--status` `editor_theme` JSON payload matching Python `Editor.theme_info()` 1:1.
    pub fn theme_info(&self) -> Value {
        match self.mode {
            ThemeMode::Dark => json!({
                "mode": "dark",
                "window": "#202020",
                "text": "#ffffff",
                "button": "#333333",
                "button_text": "#ffffff",
                "canvas": "#505050",
            }),
            ThemeMode::Light => json!({
                "mode": "light",
                "window": "#f0f0f0",
                "text": "#000000",
                "button": "#e1e1e1",
                "button_text": "#000000",
                "canvas": "#d4d4d4",
            }),
        }
    }

    pub fn render(&mut self, text: &mut Option<TextEngine>) {
        let dark = self.mode == ThemeMode::Dark;
        let bar_bg = if dark { (0x20, 0x20, 0x20) } else { (0xf0, 0xf0, 0xf0) };
        let canvas_bg = if dark { (0x50, 0x50, 0x50) } else { (0xd4, 0xd4, 0xd4) };
        let fg = if dark { (0xff, 0xff, 0xff) } else { (0x00, 0x00, 0x00) };
        let btn_bg = if dark { (0x33, 0x33, 0x33) } else { (0xe1, 0xe1, 0xe1) };
        let btn_hov = if dark { (0x3d, 0x3d, 0x3d) } else { (0xe5, 0xf1, 0xfb) };
        let btn_prs = if dark { (0x29, 0x29, 0x29) } else { (0xcc, 0xe4, 0xf7) };
        let btn_bd = if dark { (0x53, 0x53, 0x53) } else { (0xad, 0xad, 0xad) };
        let btn_bd_hov = if dark { (0x9b, 0x9b, 0x9b) } else { (0x00, 0x78, 0xd7) };
        let div_line = if dark { (0x3c, 0x3c, 0x3c) } else { (0xd7, 0xd7, 0xd7) };
        // Disabled label (Undo with nothing to undo): readable but clearly greyed out.
        let fg_disabled = if dark { (0x7a, 0x7a, 0x7a) } else { (0x83, 0x83, 0x83) };

        let w = self.width as i32;
        let h = self.height as i32;
        let sc = self.scale;

        // Top toolbar + canvas surround
        self.surface.fill_rect(0, 0, w, self.toolbar_h, bar_bg);
        self.surface
            .fill_rect(0, self.toolbar_h, w, (h - self.toolbar_h).max(0), canvas_bg);
        self.surface
            .fill_rect(0, self.toolbar_h - 1, w, 1, div_line);

        // 6 circular swatches (matching Swatch::paintEvent in Python)
        for (i, &rc) in self.swatch_rects.iter().enumerate() {
            let cx = rc.x as f32 + rc.w as f32 * 0.5;
            let cy = rc.y as f32 + rc.h as f32 * 0.5;
            let ring = (2.0 * sc).max(rc.w as f32 / 12.0);
            if i == self.color_idx {
                let outer_r = (rc.w as f32 * 0.5) - ring * 0.5;
                stroke_circle_aa(&mut self.surface, cx, cy, outer_r, ring, fg);
            } else if self.hovered_swatch == Some(i) {
                let outer_r = (rc.w as f32 * 0.5) - ring * 0.5;
                stroke_circle_aa(&mut self.surface, cx, cy, outer_r, ring * 0.7, btn_bd);
            }
            let g = ring * 2.2;
            let inner_r = ((rc.w as f32 * 0.5) - g).max(4.0);
            fill_circle_aa(&mut self.surface, cx, cy, inner_r, MARKER_COLORS[i].1);
            stroke_circle_aa(&mut self.surface, cx, cy, inner_r, sc.max(1.0), (128, 128, 128));
        }

        // 7 toolbar buttons: Undo, Redo, Copy, Pin, Text, Save, Paint
        for &(rc, kind, label) in &self.btn_rects {
            let enabled = self.button_enabled(kind);
            let hov = enabled && self.hovered_btn == Some(kind);
            let prs = enabled && self.pressed_btn == Some(kind) && hov;
            let fill = if prs {
                btn_prs
            } else if hov {
                btn_hov
            } else {
                btn_bg
            };
            let label_fg = if enabled { fg } else { fg_disabled };
            let bd = if hov || prs { btn_bd_hov } else { btn_bd };
            fill_rounded_rect_alpha(&mut self.surface, rc.x, rc.y, rc.w, rc.h, 3.0 * sc, fill, 255);
            stroke_rounded_rect_alpha(
                &mut self.surface,
                rc.x,
                rc.y,
                rc.w,
                rc.h,
                3.0 * sc,
                sc.max(1.0),
                bd,
                255,
            );
            if let Some(eng) = text.as_mut() {
                let tw = eng.measure_width(label, UI_FONT_PX, sc, FontRole::UiRegular);
                let (asc, _d, lh) = eng.line_metrics(UI_FONT_PX, sc, FontRole::UiRegular);
                self.surface.draw_text(
                    eng,
                    rc.x + ((rc.w - tw) / 2).max(2),
                    rc.y + (rc.h - lh) / 2 + asc,
                    rc.right() - 2,
                    label,
                    UI_FONT_PX,
                    sc,
                    FontRole::UiRegular,
                    label_fg,
                );
            }
        }

        // Blit composited image into centered canvas_rect
        self.blit_canvas();
    }

    fn blit_canvas(&mut self) {
        self.surface.blit_bgra_scaled(
            &self.canvas.composited,
            self.img_w,
            self.img_h,
            self.canvas_rect.x,
            self.canvas_rect.y,
            self.canvas_rect.w as u32,
            self.canvas_rect.h as u32,
            false,
        );
    }

    /// Repaint only the image area and push it to the window.
    pub fn present_canvas(&mut self, conn: &RustConnection) {
        self.blit_canvas();
        let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
    }

    pub fn is_drawing(&self) -> bool {
        self.canvas.is_drawing()
    }

    /// `true` when the Undo button has something to undo (drawn normally, not greyed).
    pub fn undo_enabled(&self) -> bool {
        self.canvas.stroke_count() > 0
    }

    /// `true` when the Redo button has something to redo (drawn normally, not greyed).
    pub fn redo_enabled(&self) -> bool {
        self.canvas.can_redo()
    }

    fn button_enabled(&self, kind: EditorButton) -> bool {
        match kind {
            EditorButton::Undo => self.undo_enabled(),
            EditorButton::Redo => self.redo_enabled(),
            _ => true,
        }
    }

    /// Add one pointer position (window coords) to the active stroke without
    /// presenting. Returns `true` when the canvas changed and needs a present.
    pub fn extend_stroke(&mut self, x: i32, y: i32) -> bool {
        let pt = self.to_img(x, y);
        self.canvas.extend(pt)
    }

    pub fn pick_color(&mut self, idx: usize) {
        if idx < MARKER_COLORS.len() {
            self.color_idx = idx;
        }
    }

    pub fn undo(&mut self) -> bool {
        if !self.canvas.undo() {
            return false;
        }
        self.clip_dirty_at = Some(Instant::now() + Duration::from_millis(500));
        true
    }

    pub fn redo(&mut self) -> bool {
        if !self.canvas.redo() {
            return false;
        }
        self.clip_dirty_at = Some(Instant::now() + Duration::from_millis(500));
        true
    }

    fn to_img(&self, x: i32, y: i32) -> (f32, f32) {
        let kx = self.img_w as f32 / self.canvas_rect.w.max(1) as f32;
        let ky = self.img_h as f32 / self.canvas_rect.h.max(1) as f32;
        (
            ((x - self.canvas_rect.x) as f32 * kx).clamp(0.0, (self.img_w.saturating_sub(1)) as f32),
            ((y - self.canvas_rect.y) as f32 * ky).clamp(0.0, (self.img_h.saturating_sub(1)) as f32),
        )
    }

    pub fn handle_button_press(
        &mut self,
        x: i32,
        y: i32,
        btn: u8,
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
    ) -> EditorAction {
        if btn != 1 {
            return EditorAction::None;
        }
        // Check swatches
        for (i, &rc) in self.swatch_rects.iter().enumerate() {
            if rc.contains(x, y) {
                self.pick_color(i);
                self.render(text);
                let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                return EditorAction::None;
            }
        }
        // Arm toolbar button on press; action dispatches on matching ButtonRelease.
        for &(rc, kind, _) in &self.btn_rects {
            if rc.contains(x, y) {
                if self.button_enabled(kind) {
                    self.pressed_btn = Some(kind);
                    self.hovered_btn = Some(kind);
                    self.render(text);
                    let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                }
                return EditorAction::None;
            }
        }
        // Check canvas stroke start
        if self.canvas_rect.contains(x, y) {
            let was_undo = self.undo_enabled();
            let was_redo = self.redo_enabled();
            let pt = self.to_img(x, y);
            self.canvas.begin(pt, MARKER_COLORS[self.color_idx].1);
            if was_undo && !was_redo {
                self.present_canvas(conn);
            } else {
                // First stroke activates Undo, or starting a new stroke clears Redo.
                self.render(text);
                let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
            }
        }
        EditorAction::None
    }

    pub fn handle_motion(
        &mut self,
        x: i32,
        y: i32,
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
        cursors: &mut CursorManager,
    ) {
        if self.canvas.is_drawing() {
            if self.extend_stroke(x, y) {
                self.present_canvas(conn);
            }
            return;
        }

        // Update hover & HiDPI cursor shape
        let new_btn = self
            .btn_rects
            .iter()
            .find(|(rc, _, _)| rc.contains(x, y))
            .map(|(_, k, _)| *k)
            .filter(|k| self.button_enabled(*k));
        let new_sw = self
            .swatch_rects
            .iter()
            .position(|rc| rc.contains(x, y));

        let kind = if self.canvas_rect.contains(x, y) {
            CursorKind::Crosshair
        } else if new_btn.is_some() || new_sw.is_some() {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        };
        cursors.set(conn, self.zfw.window, kind);

        if new_btn != self.hovered_btn || new_sw != self.hovered_swatch {
            self.hovered_btn = new_btn;
            self.hovered_swatch = new_sw;
            self.render(text);
            let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
        }
    }

    /// Finish an active stroke or dispatch an armed toolbar button on matching release.
    pub fn handle_button_release(
        &mut self,
        btn: u8,
        x: i32,
        y: i32,
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
    ) -> EditorAction {
        if btn == 1 {
            if let Some(armed) = self.pressed_btn.take() {
                let hit = self
                    .btn_rects
                    .iter()
                    .find(|(rc, _, _)| rc.contains(x, y))
                    .map(|(_, k, _)| *k);
                self.hovered_btn = hit.filter(|k| self.button_enabled(*k));
                if hit == Some(armed) && self.button_enabled(armed) {
                    return match armed {
                        EditorButton::Undo => {
                            let _ = self.undo();
                            self.render(text);
                            let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                            EditorAction::None
                        }
                        EditorButton::Redo => {
                            let _ = self.redo();
                            self.render(text);
                            let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                            EditorAction::None
                        }
                        EditorButton::Copy => {
                            self.render(text);
                            let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                            EditorAction::CopyImage
                        }
                        EditorButton::Pin => {
                            self.render(text);
                            let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                            EditorAction::Pin
                        }
                        EditorButton::Text => {
                            self.render(text);
                            let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                            EditorAction::CopyText
                        }
                        EditorButton::Save => EditorAction::Save { open_in_paint: false },
                        EditorButton::Paint => EditorAction::Save { open_in_paint: true },
                    };
                }
                self.render(text);
                let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                return EditorAction::None;
            }
            if self.canvas.is_drawing() {
                let pt = self.to_img(x, y);
                if self.canvas.end(pt) {
                    self.present_canvas(conn);
                }
                self.clip_dirty_at = Some(Instant::now() + Duration::from_millis(500));
            }
        }
        EditorAction::None
    }

    pub fn handle_key(
        &mut self,
        keysym: u32,
        ctrl: bool,
        shift: bool,
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
    ) -> EditorAction {
        match keysym {
            0xff1b => EditorAction::Close,                                         // Escape
            0xff0d | 0xff8d => EditorAction::Save { open_in_paint: false },        // Return / KP_Enter
            // Ctrl+Z = Undo, Ctrl+Shift+Z / Ctrl+Y = Redo
            0x007a | 0x005a | 0x0079 | 0x0059 if ctrl => {
                if self.undo_or_redo(keysym, shift) {
                    self.render(text);
                    let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                }
                EditorAction::None
            }
            0x0063 | 0x0043 if ctrl => EditorAction::CopyImage,                     // Ctrl+C
            0x0073 | 0x0053 if ctrl => EditorAction::Save { open_in_paint: false }, // Ctrl+S
            0x0065 | 0x0045 if ctrl => EditorAction::Save { open_in_paint: true },  // Ctrl+E
            0x0074 | 0x0054 if ctrl => EditorAction::CopyText,                      // Ctrl+T
            0x0031..=0x0036 if !ctrl => {
                self.pick_color((keysym - 0x0031) as usize);
                self.render(text);
                let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                EditorAction::None
            }
            _ => EditorAction::None,
        }
    }

    /// Ctrl+Z undoes; Ctrl+Shift+Z and Ctrl+Y redo. Returns `true` when pixels changed.
    fn undo_or_redo(&mut self, keysym: u32, shift: bool) -> bool {
        if is_redo_key(keysym, shift) {
            self.redo()
        } else {
            self.undo()
        }
    }

    pub fn check_clip_timer(&mut self) -> bool {
        if let Some(at) = self.clip_dirty_at {
            if Instant::now() >= at {
                self.clip_dirty_at = None;
                return true;
            }
        }
        false
    }

    /// The window was already destroyed by someone else (`DestroyNotify`): free only
    /// our own server resources (SHM segment, GC), never the dead window id.
    pub fn forget(mut self, conn: &RustConnection) {
        self.surface.release(conn);
        let _ = conn.free_gc(self.zfw.gc);
        let _ = conn.flush();
    }

    pub fn destroy(mut self, conn: &RustConnection) {
        self.surface.release(conn);
        let _ = conn.destroy_window(self.zfw.window);
        let _ = conn.free_gc(self.zfw.gc);
        let _ = conn.flush();
    }
}

// ---------------------------------------------------------------------------
// Post-Capture Floating Micro-Bar (`08_post_bar_dark.png`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostBarAction {
    None,
    Pin,
    Ocr,
    Annotate,
    ShowFolder,
    Dismiss,
}

impl PostBarAction {
    fn label(self) -> &'static str {
        match self {
            Self::Pin => i18n::tr("Pin on screen"),
            Self::Ocr => i18n::tr("Copy text (OCR)"),
            Self::Annotate => i18n::tr("Annotate"),
            Self::ShowFolder => i18n::tr("Show in folder"),
            Self::Dismiss => "×",
            Self::None => "",
        }
    }
}

const POST_BAR_ACTIONS: &[PostBarAction] = &[
    PostBarAction::Pin,
    PostBarAction::Ocr,
    PostBarAction::Annotate,
    PostBarAction::ShowFolder,
    PostBarAction::Dismiss,
];

fn editor_button_width(text: &mut Option<TextEngine>, scale: f32) -> i32 {
    let base = (64.0 * scale).round() as i32;
    let pad = (16.0 * scale).round() as i32;
    let Some(eng) = text.as_mut() else {
        return base;
    };
    let mut best = base;
    for kind in EDITOR_BUTTONS {
        let w = eng.measure_width(kind.label(), UI_FONT_PX, scale, FontRole::UiRegular) + pad;
        if w > best {
            best = w;
        }
    }
    best
}

pub struct PostBarWin {
    pub win: Window,
    pub gc: u32,
    pub depth: u8,
    pub surface: ShmSurface,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub mode: ThemeMode,
    pub img_bgra: Vec<u8>,
    pub img_w: u32,
    pub img_h: u32,
    pub saved_path: Option<PathBuf>,
    pub src_rect: Option<PxRect>,
    btn_rects: Vec<(PxRect, PostBarAction, &'static str)>,
    hovered: Option<usize>,
    pressed: Option<usize>,
    pub expires_at: Option<Instant>,
}

impl PostBarWin {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        conn: &RustConnection,
        screen_num: usize,
        text: &mut Option<TextEngine>,
        img_bgra: Vec<u8>,
        img_w: u32,
        img_h: u32,
        saved_path: Option<PathBuf>,
        src_rect: Option<PxRect>,
        scale: f32,
        mode: ThemeMode,
    ) -> Result<Self, String> {
        let scr = &conn.setup().roots[screen_num];
        let scr_w = scr.width_in_pixels as i32;
        let scr_h = scr.height_in_pixels as i32;
        let depth = scr.root_depth;

        let lh = text
            .as_mut()
            .map(|e| e.line_metrics(UI_FONT_PX, scale, FontRole::UiRegular).2)
            .unwrap_or_else(|| (16.0 * scale).round() as i32)
            .max(16);
        let pad_x = (8.0 * scale).round() as i32;
        let pad_y = (6.0 * scale).round() as i32;
        let gap = (6.0 * scale).round() as i32;
        let b_pad_x = (8.0 * scale).round() as i32;
        let b_pad_y = (4.0 * scale).round() as i32;
        let btn_h = lh + 2 * b_pad_y;

        let mut btn_rects = Vec::with_capacity(POST_BAR_ACTIONS.len());
        let mut x = pad_x;
        for &act in POST_BAR_ACTIONS {
            let label = act.label();
            let tw = text
                .as_mut()
                .map(|e| e.measure_width(label, UI_FONT_PX, scale, FontRole::UiRegular))
                .unwrap_or_else(|| (label.chars().count() as i32) * ((8.0 * scale).round() as i32));
            let bw = tw + 2 * b_pad_x;
            btn_rects.push((PxRect::new(x, pad_y, bw, btn_h), act, label));
            x += bw + gap;
        }
        let width = (x - gap + pad_x).max(120) as u32;
        let height = (btn_h + 2 * pad_y).max(32) as u32;

        let margin8 = (8.0 * scale).round() as i32;
        let (lx, ly) = if let Some(rc) = src_rect {
            (rc.right() - width as i32, rc.bottom() + margin8)
        } else {
            (
                scr_w - width as i32 - (16.0 * scale).round() as i32,
                scr_h - height as i32 - (16.0 * scale).round() as i32,
            )
        };
        let wx = lx.clamp(margin8, (scr_w - width as i32 - margin8).max(margin8));
        let wy = ly.clamp(margin8, (scr_h - height as i32 - margin8).max(margin8));

        let (win, gc) = create_popup_window(
            conn,
            screen_num,
            wx as i16,
            wy as i16,
            width as u16,
            height as u16,
            EventMask::EXPOSURE
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::ENTER_WINDOW
                | EventMask::LEAVE_WINDOW,
        )?;
        let mut bar = Self {
            win,
            gc,
            depth,
            surface: ShmSurface::new(conn),
            width,
            height,
            scale,
            mode,
            img_bgra,
            img_w,
            img_h,
            saved_path,
            src_rect,
            btn_rects,
            hovered: None,
            pressed: None,
            expires_at: Some(Instant::now() + Duration::from_secs(8)),
        };
        bar.surface.ensure_size(conn, width, height);
        bar.render(text);
        let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        let _ = conn.map_window(win);
        let _ = bar.surface.present(conn, win, gc, depth);
        let _ = conn.flush();
        Ok(bar)
    }

    pub fn refresh_locale(&mut self, conn: &RustConnection, text: &mut Option<TextEngine>) {
        let lh = text
            .as_mut()
            .map(|e| e.line_metrics(UI_FONT_PX, self.scale, FontRole::UiRegular).2)
            .unwrap_or_else(|| (16.0 * self.scale).round() as i32)
            .max(16);
        let pad_x = (8.0 * self.scale).round() as i32;
        let pad_y = (6.0 * self.scale).round() as i32;
        let gap = (6.0 * self.scale).round() as i32;
        let b_pad_x = (8.0 * self.scale).round() as i32;
        let b_pad_y = (4.0 * self.scale).round() as i32;
        let btn_h = lh + 2 * b_pad_y;

        self.btn_rects.clear();
        let mut x = pad_x;
        for &act in POST_BAR_ACTIONS {
            let label = act.label();
            let tw = text
                .as_mut()
                .map(|e| e.measure_width(label, UI_FONT_PX, self.scale, FontRole::UiRegular))
                .unwrap_or_else(|| (label.chars().count() as i32) * ((8.0 * self.scale).round() as i32));
            let bw = tw + 2 * b_pad_x;
            self.btn_rects.push((PxRect::new(x, pad_y, bw, btn_h), act, label));
            x += bw + gap;
        }
        self.width = (x - gap + pad_x).max(120) as u32;
        self.height = (btn_h + 2 * pad_y).max(32) as u32;
        let _ = conn.configure_window(
            self.win,
            &ConfigureWindowAux::new().width(self.width).height(self.height),
        );
        self.surface.ensure_size(conn, self.width, self.height);
        self.render(text);
        let _ = self.surface.present(conn, self.win, self.gc, self.depth);
        let _ = conn.flush();
    }

    pub fn render(&mut self, text: &mut Option<TextEngine>) {
        let dark = self.mode == ThemeMode::Dark;
        let bg = if dark { (0x26, 0x26, 0x26) } else { (0xf4, 0xf4, 0xf4) };
        let fg = if dark { (0xff, 0xff, 0xff) } else { (0x1a, 0x1a, 0x1a) };
        let bd = if dark { (0x48, 0x48, 0x48) } else { (0xc0, 0xc0, 0xc0) };
        let hv = if dark { (0x3a, 0x3a, 0x3a) } else { (0xe2, 0xe2, 0xe2) };
        let prs = if dark { (0x2f, 0x2f, 0x2f) } else { (0xd2, 0xe4, 0xf5) };
        let sc = self.scale;
        let b1 = sc.round().max(1.0) as i32;

        self.surface.clear(bg);
        self.surface
            .stroke_rect(0, 0, self.width as i32, self.height as i32, b1, bd);

        for (i, &(rc, _, label)) in self.btn_rects.iter().enumerate() {
            if self.hovered == Some(i) {
                let fill = if self.pressed == Some(i) { prs } else { hv };
                fill_rounded_rect_alpha(&mut self.surface, rc.x, rc.y, rc.w, rc.h, 4.0 * sc, fill, 255);
                stroke_rounded_rect_alpha(
                    &mut self.surface,
                    rc.x,
                    rc.y,
                    rc.w,
                    rc.h,
                    4.0 * sc,
                    sc.max(1.0),
                    bd,
                    255,
                );
            }
            if let Some(eng) = text.as_mut() {
                let tw = eng.measure_width(label, UI_FONT_PX, sc, FontRole::UiRegular);
                let (asc, _d, lh) = eng.line_metrics(UI_FONT_PX, sc, FontRole::UiRegular);
                self.surface.draw_text(
                    eng,
                    rc.x + ((rc.w - tw) / 2).max(2),
                    rc.y + (rc.h - lh) / 2 + asc,
                    rc.right() - 2,
                    label,
                    UI_FONT_PX,
                    sc,
                    FontRole::UiRegular,
                    fg,
                );
            }
        }
    }

    pub fn handle_motion(
        &mut self,
        x: i32,
        y: i32,
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
        cursors: &mut CursorManager,
    ) {
        let idx = self.btn_rects.iter().position(|(rc, _, _)| rc.contains(x, y));
        cursors.set(
            conn,
            self.win,
            if idx.is_some() {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            },
        );
        if idx != self.hovered {
            self.hovered = idx;
            self.render(text);
            let _ = self.surface.present(conn, self.win, self.gc, self.depth);
        }
    }

    pub fn handle_button_press(
        &mut self,
        x: i32,
        y: i32,
        btn: u8,
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
    ) {
        if btn != 1 {
            return;
        }
        let idx = self.btn_rects.iter().position(|(rc, _, _)| rc.contains(x, y));
        self.pressed = idx;
        self.hovered = idx;
        self.render(text);
        let _ = self.surface.present(conn, self.win, self.gc, self.depth);
    }

    pub fn handle_button_release(
        &mut self,
        x: i32,
        y: i32,
        btn: u8,
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
    ) -> PostBarAction {
        if btn != 1 {
            return PostBarAction::None;
        }
        let armed = self.pressed.take();
        let hit = self.btn_rects.iter().position(|(rc, _, _)| rc.contains(x, y));
        self.hovered = hit;
        if let (Some(a), Some(h)) = (armed, hit) {
            if a == h {
                return self.btn_rects[h].1;
            }
        }
        self.render(text);
        let _ = self.surface.present(conn, self.win, self.gc, self.depth);
        PostBarAction::None
    }

    pub fn destroy(mut self, conn: &RustConnection) {
        self.surface.release(conn);
        let _ = conn.destroy_window(self.win);
        let _ = conn.free_gc(self.gc);
        let _ = conn.flush();
    }
}

// ---------------------------------------------------------------------------
// Always-on-Top Pinned Reference Window (`PinnedWindow`)
// ---------------------------------------------------------------------------

pub struct PinnedWin {
    pub win: Window,
    pub gc: u32,
    pub depth: u8,
    pub surface: ShmSurface,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    img_bgra: Vec<u8>,
    img_w: u32,
    img_h: u32,
    zoom: f32,
    close_rect: PxRect,
    close_hovered: bool,
    close_pressed: bool,
    rclose_pressed: bool,
    drag_offset: Option<(i32, i32)>,
    wheel: WheelCoalescer,
}

impl PinnedWin {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        conn: &RustConnection,
        screen_num: usize,
        text: &mut Option<TextEngine>,
        img_bgra: Vec<u8>,
        img_w: u32,
        img_h: u32,
        src_rect: Option<PxRect>,
        scale: f32,
    ) -> Result<Self, String> {
        let scr = &conn.setup().roots[screen_num];
        let scr_w = scr.width_in_pixels as i32;
        let scr_h = scr.height_in_pixels as i32;
        let depth = scr.root_depth;

        let max_w = (1800.0 * scale).round() as u32;
        let max_h = (1200.0 * scale).round() as u32;
        let min_w = (48.0 * scale).round() as u32;
        let min_h = (36.0 * scale).round() as u32;
        let (width, height) = fit_pinned_size(
            img_w,
            img_h,
            1.0,
            min_w,
            min_h,
            max_w.min(scr_w.max(1) as u32),
            max_h.min(scr_h.max(1) as u32),
        );

        let (wx, wy) = if let Some(rc) = src_rect {
            (
                rc.x.clamp(0, (scr_w - width as i32).max(0)),
                rc.y.clamp(0, (scr_h - height as i32).max(0)),
            )
        } else {
            (((scr_w - width as i32) / 2).max(0), ((scr_h - height as i32) / 2).max(0))
        };

        let (win, gc) = create_popup_window(
            conn,
            screen_num,
            wx as i16,
            wy as i16,
            width as u16,
            height as u16,
            EventMask::EXPOSURE
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::KEY_PRESS
                | EventMask::LEAVE_WINDOW,
        )?;
        window_geom::set_always_on_top(conn, scr.root, win, true);

        let mut p = Self {
            win,
            gc,
            depth,
            surface: ShmSurface::new(conn),
            x: wx,
            y: wy,
            width,
            height,
            scale,
            img_bgra,
            img_w,
            img_h,
            zoom: 1.0,
            close_rect: PxRect::default(),
            close_hovered: false,
            close_pressed: false,
            rclose_pressed: false,
            drag_offset: None,
            wheel: WheelCoalescer::new(),
        };
        p.update_close_rect();
        p.surface.ensure_size(conn, width, height);
        p.render(text);
        let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        let _ = conn.map_window(win);
        let _ = p.surface.present(conn, win, gc, depth);
        let _ = conn.flush();
        Ok(p)
    }

    fn update_close_rect(&mut self) {
        let btn = (22.0 * self.scale).round() as i32;
        let pad = (4.0 * self.scale).round() as i32;
        self.close_rect = PxRect::new(self.width as i32 - btn - pad, pad, btn, btn);
    }

    pub fn render(&mut self, text: &mut Option<TextEngine>) {
        self.surface.blit_bgra_scaled(
            &self.img_bgra,
            self.img_w,
            self.img_h,
            0,
            0,
            self.width,
            self.height,
            false,
        );
        let b2 = (2.0 * self.scale).round().max(2.0) as i32;
        self.surface
            .stroke_rect(0, 0, self.width as i32, self.height as i32, b2, COL_QUICK);

        // Circular close button (top-right)
        let rc = self.close_rect;
        let cx = rc.x as f32 + rc.w as f32 * 0.5;
        let cy = rc.y as f32 + rc.h as f32 * 0.5;
        let r = rc.w as f32 * 0.5;
        let bg = if self.close_pressed && self.close_hovered {
            (0x9e, 0x22, 0x16)
        } else if self.close_hovered {
            (0xc4, 0x2b, 0x1c)
        } else {
            (24, 24, 24)
        };
        fill_circle_aa(&mut self.surface, cx, cy, r, bg);
        stroke_circle_aa(&mut self.surface, cx, cy, r, self.scale.max(1.0), (180, 180, 180));
        if let Some(eng) = text.as_mut() {
            let tw = eng.measure_width("×", UI_FONT_PX, self.scale, FontRole::UiBold);
            let (asc, _d, lh) = eng.line_metrics(UI_FONT_PX, self.scale, FontRole::UiBold);
            self.surface.draw_text(
                eng,
                rc.x + (rc.w - tw) / 2,
                rc.y + (rc.h - lh) / 2 + asc,
                rc.right(),
                "×",
                UI_FONT_PX,
                self.scale,
                FontRole::UiBold,
                (255, 255, 255),
            );
        }
    }

    /// Returns `true` if the pinned window should be closed.
    pub fn handle_button_press(
        &mut self,
        pos: (i32, i32),
        root_pos: (i32, i32),
        btn: u8,
        time: u32,
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
    ) -> bool {
        let (x, y) = pos;
        let (root_x, root_y) = root_pos;
        if btn == 3 {
            // Arm on right-button press; close only fires on matching right-button release inside.
            self.rclose_pressed = true;
            return false;
        }
        if btn == 1 && self.close_rect.contains(x, y) {
            // Arm on mousedown; close only fires on mouseup inside the close button.
            self.close_pressed = true;
            self.close_hovered = true;
            self.render(text);
            let _ = self.surface.present(conn, self.win, self.gc, self.depth);
            let _ = conn.flush();
            return false;
        }
        if btn == 1 {
            self.drag_offset = Some((root_x - self.x, root_y - self.y));
            return false;
        }
        if let Some(dir) = WheelCoalescer::dir_from_button(btn) {
            if self.wheel.accept(dir, time) {
                if dir > 0 {
                    self.zoom = (self.zoom * 1.1).min(4.0);
                } else {
                    self.zoom = (self.zoom / 1.1).max(0.25);
                }
                let min_w = (48.0 * self.scale).round() as u32;
                let min_h = (36.0 * self.scale).round() as u32;
                let max_w = (1800.0 * self.scale).round() as u32;
                let max_h = (1200.0 * self.scale).round() as u32;
                let (w, h) = fit_pinned_size(self.img_w, self.img_h, self.zoom, min_w, min_h, max_w, max_h);
                self.width = w;
                self.height = h;
                self.update_close_rect();
                let _ = conn.configure_window(
                    self.win,
                    &ConfigureWindowAux::new().width(self.width).height(self.height),
                );
                self.surface.ensure_size(conn, self.width, self.height);
                self.render(text);
                let _ = self.surface.present(conn, self.win, self.gc, self.depth);
                let _ = conn.flush();
            }
        }
        false
    }

    pub fn handle_motion(
        &mut self,
        x: i32,
        y: i32,
        root_x: i32,
        root_y: i32,
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
    ) {
        if let Some((ox, oy)) = self.drag_offset {
            self.x = root_x - ox;
            self.y = root_y - oy;
            let _ = conn.configure_window(self.win, &ConfigureWindowAux::new().x(self.x).y(self.y));
            let _ = conn.flush();
            return;
        }
        let hov = self.close_rect.contains(x, y);
        if hov != self.close_hovered {
            self.close_hovered = hov;
            self.render(text);
            let _ = self.surface.present(conn, self.win, self.gc, self.depth);
        }
    }

    /// End a drag or complete an armed close-button click on release.
    /// Returns `true` if the pinned window should be closed.
    pub fn handle_button_release(
        &mut self,
        btn: u8,
        pos: (i32, i32),
        root_pos: (i32, i32),
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
    ) -> bool {
        let (x, y) = pos;
        let (root_x, root_y) = root_pos;
        if btn == 3 {
            let was_armed = std::mem::take(&mut self.rclose_pressed);
            let inside = x >= 0 && y >= 0 && x < self.width as i32 && y < self.height as i32;
            return was_armed && inside;
        }
        if btn == 1 {
            let was_armed = std::mem::take(&mut self.close_pressed);
            if pinned_close_should_fire(was_armed, btn, self.close_rect, x, y) {
                return true;
            }
            if was_armed {
                self.close_hovered = self.close_rect.contains(x, y);
                self.render(text);
                let _ = self.surface.present(conn, self.win, self.gc, self.depth);
                let _ = conn.flush();
            }
            if let Some((ox, oy)) = self.drag_offset.take() {
                let (nx, ny) = (root_x - ox, root_y - oy);
                if (nx, ny) != (self.x, self.y) {
                    self.x = nx;
                    self.y = ny;
                    let _ = conn.configure_window(self.win, &ConfigureWindowAux::new().x(nx).y(ny));
                    let _ = conn.flush();
                }
            }
        }
        false
    }

    pub fn destroy(mut self, conn: &RustConnection) {
        self.surface.release(conn);
        let _ = conn.destroy_window(self.win);
        let _ = conn.free_gc(self.gc);
        let _ = conn.flush();
    }
}

fn pinned_close_should_fire(armed: bool, btn: u8, close_rect: PxRect, x: i32, y: i32) -> bool {
    armed && btn == 1 && close_rect.contains(x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLUE: (u8, u8, u8) = (0x00, 0x63, 0xe1);
    const RED: (u8, u8, u8) = (0xe8, 0x11, 0x23);

    /// 120x40 grey BGRA test image.
    fn grey_canvas() -> StrokeCanvas {
        let (w, h) = (120u32, 40u32);
        let base = [0x80u8, 0x80, 0x80, 0xff].repeat((w * h) as usize);
        StrokeCanvas::new(base, w, h, 8.0)
    }

    fn px(c: &StrokeCanvas, x: u32, y: u32) -> (u8, u8, u8) {
        let i = ((y * c.w + x) * 4) as usize;
        (c.composited[i + 2], c.composited[i + 1], c.composited[i])
    }

    #[test]
    fn test_release_point_keeps_stroke_tail_without_motion() {
        // A quick flick: press at x=10, release at x=100, no motion processed in between
        // (they were coalesced into the same batch as the release). The whole line must exist.
        let mut c = grey_canvas();
        c.begin((10.0, 20.0), BLUE);
        assert!(c.end((100.0, 20.0)), "release point must extend the stroke");
        assert!(!c.is_drawing());
        assert_eq!(px(&c, 55, 20), BLUE, "middle of the flick");
        assert_eq!(px(&c, 98, 20), BLUE, "tail of the flick");
        assert_eq!(c.stroke_count(), 1);
        // A release on the same spot as the last point paints nothing new.
        c.begin((10.0, 5.0), RED);
        assert!(!c.end((10.0, 5.0)));
        assert_eq!(c.stroke_count(), 2);
    }

    #[test]
    fn test_undo_redo_restore_exact_pixels() {
        let mut c = grey_canvas();
        let blank = c.composited.clone();
        c.begin((10.0, 10.0), BLUE);
        c.extend((60.0, 30.0));
        c.end((110.0, 10.0));
        let one = c.composited.clone();
        c.begin((5.0, 35.0), RED);
        c.end((115.0, 35.0));
        let two = c.composited.clone();
        assert_ne!(one, two);

        assert!(c.undo());
        assert_eq!(c.composited, one, "undo #1 restores the 1-stroke pixels exactly");
        assert!(c.undo());
        assert_eq!(c.composited, blank, "undo #2 restores the original image exactly");
        assert!(!c.undo(), "nothing left to undo");
        assert!(c.can_redo());
        assert!(c.redo());
        assert_eq!(c.composited, one, "redo #1");
        assert!(c.redo());
        assert_eq!(c.composited, two, "redo #2");
        assert!(!c.redo(), "nothing left to redo");
    }

    #[test]
    fn test_new_stroke_clears_redo_and_undo_waits_for_release() {
        let mut c = grey_canvas();
        c.begin((10.0, 10.0), BLUE);
        c.end((50.0, 10.0));
        assert!(c.undo());
        assert!(c.can_redo());
        c.begin((10.0, 30.0), RED);
        assert!(!c.can_redo(), "a new stroke ends the redo history");
        assert!(!c.undo(), "no undo in the middle of a stroke");
        assert!(!c.redo(), "no redo in the middle of a stroke");
        c.end((60.0, 30.0));
        assert!(!c.redo());
        assert_eq!(c.stroke_count(), 1);
        assert!(!c.extend((70.0, 30.0)), "extend after release must not paint");
    }

    #[test]
    fn test_fit_pinned_size_keeps_aspect_and_never_panics() {
        // 4K full-screen snip at 200 %: max 3600x2400 -> must stay 16:9, not 3600x2160.
        let (w, h) = fit_pinned_size(3840, 2160, 1.0, 96, 72, 3600, 2400);
        assert_eq!((w, h), (3600, 2025));
        // Small snips stay 1:1, tiny ones grow to the minimum.
        assert_eq!(fit_pinned_size(400, 300, 1.0, 96, 72, 3600, 2400), (400, 300));
        assert_eq!(fit_pinned_size(10, 10, 1.0, 96, 72, 3600, 2400), (96, 72));
        // Zoom 4x is capped by the max box with one factor (still 2:1).
        assert_eq!(fit_pinned_size(1000, 500, 4.0, 96, 72, 3600, 2400), (3600, 1800));
        // Screen smaller than the minimum, zero / NaN inputs: no panic, never 0.
        assert_eq!(fit_pinned_size(500, 500, 1.0, 96, 72, 50, 40), (50, 40));
        let (w, h) = fit_pinned_size(0, 0, f32::NAN, 96, 72, 0, 0);
        assert!(w >= 1 && h >= 1);
    }

    #[test]
    fn test_toolbar_min_width_fits_swatches_and_buttons() {
        let n = EDITOR_BUTTONS.len() as i32;
        for &(s, scale) in &[(58, 2.0f32), (29, 1.0), (16, 1.0), (90, 3.0)] {
            let min_w = editor_toolbar_min_width(s, scale);
            let pad_x = (s / 3).max(6);
            let gap = (s / 5).max(4);
            let swatches_end = pad_x + 6 * (s + gap);
            let btn_w = (64.0 * scale).round() as i32;
            let btn_gap = (6.0 * scale).round() as i32;
            let total_btns = n * btn_w + (n - 1) * btn_gap;
            let bx = (min_w - pad_x - total_btns).max(swatches_end + gap);
            assert!(bx >= swatches_end + gap, "buttons must not overlap the swatches");
            assert!(bx + total_btns <= min_w, "Paint button clipped at s={s}");
        }
    }

    #[test]
    fn test_undo_enabled_tracks_strokes() {
        let mut c = grey_canvas();
        assert_eq!(c.stroke_count(), 0, "fresh editor: Undo greyed");
        c.begin((10.0, 10.0), BLUE);
        c.end((40.0, 10.0));
        assert_eq!(c.stroke_count(), 1);
        assert!(c.undo());
        assert_eq!(c.stroke_count(), 0, "after the last undo Undo is greyed again");
    }

    #[test]
    fn test_redo_key_chords() {
        assert!(!is_redo_key(0x007a, false)); // Ctrl+Z = undo
        assert!(!is_redo_key(0x005a, false));
        assert!(is_redo_key(0x007a, true)); // Ctrl+Shift+Z
        assert!(is_redo_key(0x005a, true));
        assert!(is_redo_key(0x0079, false)); // Ctrl+Y
        assert!(is_redo_key(0x0059, true));
    }

    #[test]
    fn test_pinned_close_fires_only_on_matching_mouseup() {
        let rc = PxRect::new(170, 4, 22, 22);
        assert!(pinned_close_should_fire(true, 1, rc, 180, 14));
        assert!(!pinned_close_should_fire(true, 1, rc, 20, 14));
        assert!(!pinned_close_should_fire(false, 1, rc, 180, 14));
        assert!(!pinned_close_should_fire(true, 3, rc, 180, 14));
    }
}
