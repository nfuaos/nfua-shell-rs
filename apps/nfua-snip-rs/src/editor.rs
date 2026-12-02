//! Marker Editor window (`06_editor_dark.png` / `07_editor_light.png`),
//! Post-Capture floating micro-bar (`08_post_bar_dark.png`), and
//! always-on-top `PinnedWindow`, matching the Python reference 1:1 at 200% HiDPI.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use nfua_common_rs::shm_surface::{create_popup_window, ShmSurface};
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
    Save { open_in_paint: bool },
    CopyText,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorButton {
    Undo,
    Text,
    Save,
    Paint,
}

#[derive(Debug, Clone)]
struct Stroke {
    color: (u8, u8, u8),
    points: Vec<(f32, f32)>,
}

/// Native X11 Marker Editor window following `theme.json` `"apps"` mode live.
pub struct EditorWin {
    pub zfw: ZeroFlickerWindow,
    pub surface: ShmSurface,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub mode: ThemeMode,
    /// Original snipped BGRA image (real physical pixels, DPR 1).
    pub base_bgra: Vec<u8>,
    pub img_w: u32,
    pub img_h: u32,
    /// Rendered base + strokes in image pixel space.
    pub composited: Vec<u8>,
    strokes: Vec<Stroke>,
    drawing: bool,
    pub color_idx: usize,
    pub pen_w_px: f32,
    /// Canvas display geometry inside the window.
    canvas_rect: PxRect,
    toolbar_h: i32,
    swatch_rects: [PxRect; 6],
    btn_rects: [(PxRect, EditorButton, &'static str); 4],
    hovered_btn: Option<EditorButton>,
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

        let min_area_w = (10 * sw_sz).max((520.0 * scale).round() as i32);
        let min_area_h = 4 * sw_sz;
        let win_w = (disp_w + 2 * margin).max(min_area_w).min(scr_w - 20) as u32;
        let win_h = (toolbar_h + disp_h + 2 * margin)
            .max(toolbar_h + min_area_h)
            .min(scr_h - 40) as u32;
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
        window_geom::set_window_title(conn, zfw.window, "Snip");
        window_geom::set_wm_class(conn, zfw.window, "nfua-snip", "Snip");

        let composited = base_bgra.clone();
        let mut ed = Self {
            zfw,
            surface: ShmSurface::new(conn),
            width: win_w,
            height: win_h,
            scale,
            mode,
            base_bgra,
            img_w,
            img_h,
            composited,
            strokes: Vec::new(),
            drawing: false,
            color_idx: marker_color_index(marker_color_name),
            pen_w_px: (marker_width_logical.clamp(1, 20) as f32) * scale,
            canvas_rect: PxRect::default(),
            toolbar_h,
            swatch_rects: [PxRect::default(); 6],
            btn_rects: [
                (PxRect::default(), EditorButton::Undo, "Undo"),
                (PxRect::default(), EditorButton::Text, "Text"),
                (PxRect::default(), EditorButton::Save, "Save"),
                (PxRect::default(), EditorButton::Paint, "Paint"),
            ],
            hovered_btn: None,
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

        // 4 buttons on the right: Undo, Text, Save, Paint (matching 06_editor_dark.png)
        let btn_h = (s - (2.0 * self.scale).round() as i32).max(lh + 8);
        let btn_y = (self.toolbar_h - btn_h) / 2;
        let btn_w = (76.0 * self.scale).round() as i32;
        let btn_gap = (6.0 * self.scale).round() as i32;
        let total_btns_w = 4 * btn_w + 3 * btn_gap;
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
        if w == 0 || h == 0 || (w == self.width && h == self.height) {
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
        let btn_bd = if dark { (0x53, 0x53, 0x53) } else { (0xad, 0xad, 0xad) };
        let btn_bd_hov = if dark { (0x9b, 0x9b, 0x9b) } else { (0x00, 0x78, 0xd7) };
        let div_line = if dark { (0x3c, 0x3c, 0x3c) } else { (0xd7, 0xd7, 0xd7) };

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

        // 4 toolbar buttons: Undo, Text, Save, Paint
        for &(rc, kind, label) in &self.btn_rects {
            let hov = self.hovered_btn == Some(kind);
            let fill = if hov { btn_hov } else { btn_bg };
            let bd = if hov { btn_bd_hov } else { btn_bd };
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
                    fg,
                );
            }
        }

        // Blit composited image into centered canvas_rect
        self.surface.blit_bgra_scaled(
            &self.composited,
            self.img_w,
            self.img_h,
            self.canvas_rect.x,
            self.canvas_rect.y,
            self.canvas_rect.w as u32,
            self.canvas_rect.h as u32,
            false,
        );
    }

    pub fn pick_color(&mut self, idx: usize) {
        if idx < MARKER_COLORS.len() {
            self.color_idx = idx;
        }
    }

    pub fn undo(&mut self) -> bool {
        if self.drawing || self.strokes.is_empty() {
            return false;
        }
        self.strokes.pop();
        self.rebuild_composited();
        self.clip_dirty_at = Some(Instant::now() + Duration::from_millis(500));
        true
    }

    fn rebuild_composited(&mut self) {
        self.composited.copy_from_slice(&self.base_bgra);
        let r = (self.pen_w_px * 0.5).max(1.0);
        for s in &self.strokes {
            if let Some(&first) = s.points.first() {
                draw::draw_segment_bgra_aa(
                    &mut self.composited,
                    self.img_w,
                    self.img_h,
                    first.0,
                    first.1,
                    first.0,
                    first.1,
                    r,
                    s.color,
                );
                for pair in s.points.windows(2) {
                    draw::draw_segment_bgra_aa(
                        &mut self.composited,
                        self.img_w,
                        self.img_h,
                        pair[0].0,
                        pair[0].1,
                        pair[1].0,
                        pair[1].1,
                        r,
                        s.color,
                    );
                }
            }
        }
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
        // Check buttons
        for &(rc, kind, _) in &self.btn_rects {
            if rc.contains(x, y) {
                return match kind {
                    EditorButton::Undo => {
                        if self.undo() {
                            self.render(text);
                            let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                        }
                        EditorAction::None
                    }
                    EditorButton::Text => EditorAction::CopyText,
                    EditorButton::Save => EditorAction::Save { open_in_paint: false },
                    EditorButton::Paint => EditorAction::Save { open_in_paint: true },
                };
            }
        }
        // Check canvas stroke start
        if self.canvas_rect.contains(x, y) {
            let pt = self.to_img(x, y);
            let col = MARKER_COLORS[self.color_idx].1;
            self.drawing = true;
            self.strokes.push(Stroke {
                color: col,
                points: vec![pt],
            });
            draw::draw_segment_bgra_aa(
                &mut self.composited,
                self.img_w,
                self.img_h,
                pt.0,
                pt.1,
                pt.0,
                pt.1,
                (self.pen_w_px * 0.5).max(1.0),
                col,
            );
            self.surface.blit_bgra_scaled(
                &self.composited,
                self.img_w,
                self.img_h,
                self.canvas_rect.x,
                self.canvas_rect.y,
                self.canvas_rect.w as u32,
                self.canvas_rect.h as u32,
                false,
            );
            let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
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
        if self.drawing {
            let pt = self.to_img(x, y);
            if let Some(st) = self.strokes.last_mut() {
                if let Some(&last) = st.points.last() {
                    if (pt.0 - last.0).abs() > 0.25 || (pt.1 - last.1).abs() > 0.25 {
                        let col = st.color;
                        st.points.push(pt);
                        draw::draw_segment_bgra_aa(
                            &mut self.composited,
                            self.img_w,
                            self.img_h,
                            last.0,
                            last.1,
                            pt.0,
                            pt.1,
                            (self.pen_w_px * 0.5).max(1.0),
                            col,
                        );
                        self.surface.blit_bgra_scaled(
                            &self.composited,
                            self.img_w,
                            self.img_h,
                            self.canvas_rect.x,
                            self.canvas_rect.y,
                            self.canvas_rect.w as u32,
                            self.canvas_rect.h as u32,
                            false,
                        );
                        let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                    }
                }
            }
            return;
        }

        // Update hover & HiDPI cursor shape
        let new_btn = self
            .btn_rects
            .iter()
            .find(|(rc, _, _)| rc.contains(x, y))
            .map(|(_, k, _)| *k);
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

    pub fn handle_button_release(&mut self, btn: u8) {
        if btn == 1 && self.drawing {
            self.drawing = false;
            self.clip_dirty_at = Some(Instant::now() + Duration::from_millis(500));
        }
    }

    pub fn handle_key(
        &mut self,
        keysym: u32,
        ctrl: bool,
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
    ) -> EditorAction {
        match keysym {
            0xff1b => EditorAction::Close,                                         // Escape
            0xff0d | 0xff8d => EditorAction::Save { open_in_paint: false },        // Return / KP_Enter
            0x007a | 0x005a if ctrl => {
                if self.undo() {
                    self.render(text);
                    let _ = self.surface.present(conn, self.zfw.window, self.zfw.gc, self.zfw.depth);
                }
                EditorAction::None
            }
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

    pub fn check_clip_timer(&mut self) -> bool {
        if let Some(at) = self.clip_dirty_at {
            if Instant::now() >= at {
                self.clip_dirty_at = None;
                return true;
            }
        }
        false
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

const POST_BAR_ITEMS: &[(&str, PostBarAction)] = &[
    ("Pin on screen", PostBarAction::Pin),
    ("Copy text (OCR)", PostBarAction::Ocr),
    ("Annotate", PostBarAction::Annotate),
    ("Show in folder", PostBarAction::ShowFolder),
    ("×", PostBarAction::Dismiss),
];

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

        let mut btn_rects = Vec::with_capacity(POST_BAR_ITEMS.len());
        let mut x = pad_x;
        for &(label, act) in POST_BAR_ITEMS {
            let tw = text
                .as_mut()
                .map(|e| e.measure_width(label, UI_FONT_PX, scale, FontRole::UiRegular))
                .unwrap_or_else(|| (label.len() as i32) * ((8.0 * scale).round() as i32));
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

    pub fn render(&mut self, text: &mut Option<TextEngine>) {
        let dark = self.mode == ThemeMode::Dark;
        let bg = if dark { (0x26, 0x26, 0x26) } else { (0xf4, 0xf4, 0xf4) };
        let fg = if dark { (0xff, 0xff, 0xff) } else { (0x1a, 0x1a, 0x1a) };
        let bd = if dark { (0x48, 0x48, 0x48) } else { (0xc0, 0xc0, 0xc0) };
        let hv = if dark { (0x3a, 0x3a, 0x3a) } else { (0xe2, 0xe2, 0xe2) };
        let sc = self.scale;
        let b1 = sc.round().max(1.0) as i32;

        self.surface.clear(bg);
        self.surface
            .stroke_rect(0, 0, self.width as i32, self.height as i32, b1, bd);

        for (i, &(rc, _, label)) in self.btn_rects.iter().enumerate() {
            if self.hovered == Some(i) {
                fill_rounded_rect_alpha(&mut self.surface, rc.x, rc.y, rc.w, rc.h, 4.0 * sc, hv, 255);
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

    pub fn handle_click(&self, x: i32, y: i32, btn: u8) -> PostBarAction {
        if btn != 1 {
            return PostBarAction::None;
        }
        self.btn_rects
            .iter()
            .find(|(rc, _, _)| rc.contains(x, y))
            .map(|(_, act, _)| *act)
            .unwrap_or(PostBarAction::None)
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
        let width = img_w.clamp(min_w, max_w.min(scr_w as u32));
        let height = img_h.clamp(min_h, max_h.min(scr_h as u32));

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
        let bg = if self.close_hovered {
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
        x: i32,
        y: i32,
        root_x: i32,
        root_y: i32,
        btn: u8,
        time: u32,
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
    ) -> bool {
        if btn == 3 || (btn == 1 && self.close_rect.contains(x, y)) {
            return true;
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
                self.width = ((self.img_w as f32 * self.zoom).round() as u32).clamp(min_w, max_w);
                self.height = ((self.img_h as f32 * self.zoom).round() as u32).clamp(min_h, max_h);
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

    pub fn handle_button_release(&mut self, btn: u8) {
        if btn == 1 {
            self.drag_offset = None;
        }
    }

    pub fn destroy(mut self, conn: &RustConnection) {
        self.surface.release(conn);
        let _ = conn.destroy_window(self.win);
        let _ = conn.free_gc(self.gc);
        let _ = conn.flush();
    }
}
