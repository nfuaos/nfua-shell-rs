//! Miniature 1920×1080 interactive desktop canvas mirroring `nfua_studio/ui/canvas.py`.
//!
//! Renders the wallpaper, desktop icons, inactive & active framed windows, optional
//! Start menu / Notification Center / Toast / Task switcher overlays, taskbar on its
//! chosen edge, dashed selection outline, and interactive square drag handles.

use crate::scene::Scene;
use crate::theme::{hex, Rgb};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

pub const BASE_W: f32 = 1920.0;
pub const BASE_H: f32 = 1080.0;
pub const HANDLE_R: f32 = 14.0;

#[derive(Debug, Clone, Copy)]
pub struct FRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl FRect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(self) -> f32 {
        self.y + self.h
    }
    pub fn cx(self) -> f32 {
        self.x + self.w * 0.5
    }
    pub fn cy(self) -> f32 {
        self.y + self.h * 0.5
    }
    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
    pub fn inset(self, d: f32) -> Self {
        Self::new(self.x + d, self.y + d, (self.w - 2.0 * d).max(0.0), (self.h - 2.0 * d).max(0.0))
    }
}

pub const WIN_RECT: FRect = FRect::new(330.0, 150.0, 980.0, 600.0);
pub const BACK_RECT: FRect = FRect::new(140.0, 90.0, 760.0, 470.0);
const DESKTOP_NAMES: &[&str] = &["My PC", "Recycle Bin", "Documents"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragKind {
    BarSize,
    BarMove,
    Title,
    Gap,
    Thumb,
    MenuW,
    MenuH,
    Corner,
    NotesW,
}

#[derive(Debug, Clone)]
pub struct CanvasState {
    pub selected: String,
    pub show_start: bool,
    pub show_notes: bool,
    pub show_alttab: bool,
    pub eyedropper: bool,
    pub drag: Option<(DragKind, (f32, f32), i64, bool)>,
    pub paints: u64,
    pub cached_wp_path: String,
    pub cached_wp: Option<IconPixmap>,
    pub last_bounds: (i32, i32, i32, i32), // physical x,y,w,h of canvas widget
}

impl Default for CanvasState {
    fn default() -> Self {
        Self {
            selected: "title".to_string(),
            show_start: false,
            show_notes: false,
            show_alttab: false,
            eyedropper: false,
            drag: None,
            paints: 0,
            cached_wp_path: String::new(),
            cached_wp: None,
            last_bounds: (0, 0, 1, 1),
        }
    }
}

impl CanvasState {
    /// Returns `(origin_x, origin_y, scale_k)` mapping 1920×1080 screen coordinates into physical `bounds`.
    pub fn transform(&self, bounds: (i32, i32, i32, i32)) -> (f32, f32, f32) {
        let (bx, by, bw, bh) = bounds;
        let k = (bw.max(1) as f32 / BASE_W).min(bh.max(1) as f32 / BASE_H);
        let ox = bx as f32 + (bw as f32 - BASE_W * k) * 0.5;
        let oy = by as f32 + (bh as f32 - BASE_H * k) * 0.5;
        (ox, oy, k)
    }

    pub fn to_screen(&self, px: i32, py: i32) -> (f32, f32) {
        let (ox, oy, k) = self.transform(self.last_bounds);
        let kk = k.max(0.01);
        ((px as f32 - ox) / kk, (py as f32 - oy) / kk)
    }

    pub fn bar_rect(scene: &Scene) -> FRect {
        let t = scene.taskbar_thickness() as f32;
        match scene.get_str("taskbar", "edge", "bottom").as_str() {
            "top" => FRect::new(0.0, 0.0, BASE_W, t),
            "left" => FRect::new(0.0, 0.0, t.max(60.0), BASE_H),
            "right" => {
                let w = t.max(60.0);
                FRect::new(BASE_W - w, 0.0, w, BASE_H)
            }
            _ => FRect::new(0.0, BASE_H - t, BASE_W, t),
        }
    }

    pub fn vertical(scene: &Scene) -> bool {
        matches!(
            scene.get_str("taskbar", "edge", "bottom").as_str(),
            "left" | "right"
        )
    }

    pub fn title_h(scene: &Scene) -> f32 {
        (scene.get_i64("frames", "title_height", 60) as f32 * 0.5).max(10.0)
    }

    pub fn border_w(scene: &Scene) -> f32 {
        (scene.get_i64("frames", "border", 2) as f32 * 0.5).round().max(1.0)
    }

    pub fn title_rect(scene: &Scene, win: FRect) -> FRect {
        let b = Self::border_w(scene);
        FRect::new(win.x + b, win.y + b, win.w - 2.0 * b, Self::title_h(scene))
    }

    pub fn close_rect(scene: &Scene, win: FRect) -> FRect {
        let tr = Self::title_rect(scene, win);
        let w = (Self::title_h(scene) * 1.53).floor();
        FRect::new(tr.right() - w, tr.y, w, tr.h)
    }

    pub fn start_rect(scene: &Scene) -> FRect {
        let bar = Self::bar_rect(scene);
        if Self::vertical(scene) {
            FRect::new(bar.x, bar.y, bar.w, scene.taskbar_thickness() as f32)
        } else {
            FRect::new(bar.x, bar.y, 48.0, bar.h)
        }
    }

    pub fn task_buttons(scene: &Scene) -> Vec<FRect> {
        let bar = Self::bar_rect(scene);
        let t = scene.taskbar_thickness() as f32;
        let gap = scene.get_i64("taskbar", "tasks.gap", 2) as f32;
        let mut out = Vec::with_capacity(3);
        if Self::vertical(scene) {
            let mut y = bar.y + 2.0 * t;
            for _ in 0..3 {
                out.push(FRect::new(bar.x, y, bar.w, t));
                y += t + gap;
            }
        } else {
            let mut x = bar.x + 96.0;
            for _ in 0..3 {
                out.push(FRect::new(x, bar.y, 54.0, bar.h));
                x += 54.0 + gap;
            }
        }
        out
    }

    pub fn start_menu_rect(scene: &Scene) -> FRect {
        let bar = Self::bar_rect(scene);
        let w = scene.get_i64("startmenu", "width", 407) as f32;
        let h = scene.get_i64("startmenu", "height", 443) as f32;
        match scene.get_str("taskbar", "edge", "bottom").as_str() {
            "top" => FRect::new(0.0, bar.bottom(), w, h),
            "left" => FRect::new(bar.right(), 0.0, w, h),
            "right" => FRect::new(bar.x - w, 0.0, w, h),
            _ => FRect::new(0.0, bar.y - h, w, h),
        }
    }

    pub fn notes_rect(scene: &Scene) -> FRect {
        let bar = Self::bar_rect(scene);
        let w = scene.get_i64("notes", "panel_width", 396) as f32;
        let edge = scene.get_str("taskbar", "edge", "bottom");
        let top = if edge == "top" { bar.bottom() } else { 0.0 };
        let bottom = if edge == "bottom" { bar.y } else { BASE_H };
        let right = if edge == "right" { bar.x } else { BASE_W };
        FRect::new(right - w, top, w, bottom - top)
    }

    pub fn notes_tiles(scene: &Scene) -> Vec<FRect> {
        let r = Self::notes_rect(scene);
        let cols = scene.get_i64("notes", "tile_columns", 4).max(1) as usize;
        let th = scene.get_i64("notes", "tile_height", 58) as f32;
        let pad = 8.0;
        let gap = 2.0;
        let tw = (r.w - 2.0 * pad - (cols as f32 - 1.0) * gap) / cols as f32;
        let top = r.bottom() - pad - 2.0 * th - gap;
        let mut out = Vec::new();
        for row in 0..2 {
            for c in 0..cols {
                out.push(FRect::new(
                    r.x + pad + c as f32 * (tw + gap),
                    top + row as f32 * (th + gap),
                    tw,
                    th,
                ));
            }
        }
        out
    }

    pub fn toast_rect(scene: &Scene) -> FRect {
        let bar = Self::bar_rect(scene);
        let edge = scene.get_str("taskbar", "edge", "bottom");
        let left = if edge == "left" { bar.right() } else { 0.0 };
        let right = if edge == "right" { bar.x } else { BASE_W };
        let top = if edge == "top" { bar.bottom() } else { 0.0 };
        let bottom = if edge == "bottom" { bar.y } else { BASE_H };
        let (w, h, m) = (364.0, 100.0, 12.0);
        let c = scene.toast_corner();
        let x = if c.ends_with("right") {
            right - w - m
        } else {
            left + m
        };
        let y = if c.starts_with("top") {
            top + m
        } else {
            bottom - h - m
        };
        FRect::new(x, y, w, h)
    }

    pub fn alttab_rects(scene: &Scene) -> (FRect, Vec<FRect>) {
        let th = scene.get_i64("alttab", "thumb_height", 180) as f32;
        let tw = (th * 16.0 / 9.0).floor();
        let pad = 16.0;
        let w = 3.0 * tw + 4.0 * pad;
        let h = th + 2.0 * pad + 28.0;
        let panel = FRect::new((BASE_W - w) * 0.5, (BASE_H - h) * 0.5, w, h);
        let thumbs = (0..3)
            .map(|i| {
                FRect::new(
                    panel.x + pad + i as f32 * (tw + pad),
                    panel.y + pad + 24.0,
                    tw,
                    th,
                )
            })
            .collect();
        (panel, thumbs)
    }

    pub fn desktop_icon_rects(scene: &Scene) -> Vec<(FRect, FRect)> {
        let z = scene.get_i64("desktop", "icon_size", 48).max(8) as f32;
        let lines = scene.get_i64("desktop", "label.lines", 2).clamp(1, 2) as f32;
        let cell = (z + 28.0).max(76.0);
        let bar = Self::bar_rect(scene);
        let edge = scene.get_str("taskbar", "edge", "bottom");
        let x0 = if edge == "left" { bar.right() + 13.0 } else { 12.0 };
        let mut y = if edge == "top" { bar.bottom() + 13.0 } else { 12.0 };
        let mut out = Vec::new();
        for _ in DESKTOP_NAMES {
            let icon = FRect::new(x0 + (cell - z) * 0.5, y, z, z);
            let name = FRect::new(x0, y + z + 4.0, cell, 17.0 * lines);
            out.push((icon, name));
            y += z + 4.0 + name.h + 14.0;
        }
        out
    }

    pub fn corner_point(scene: &Scene) -> (f32, f32) {
        let r = scene.get_i64("frames", "corner_radius", 0).max(0) as f32;
        (WIN_RECT.right() - 16.0 - 4.0 * r, WIN_RECT.y - 16.0)
    }

    pub fn menu_edges(scene: &Scene) -> (f32, f32) {
        let r = Self::start_menu_rect(scene);
        let edge = scene.get_str("taskbar", "edge", "bottom");
        let wx = if edge == "right" { r.x } else { r.right() };
        let hy = if matches!(edge.as_str(), "top" | "left" | "right") {
            r.bottom()
        } else {
            r.y
        };
        (wx, hy)
    }

    pub fn handle_points(&self, scene: &Scene) -> Vec<(DragKind, (f32, f32))> {
        let bar = Self::bar_rect(scene);
        let edge = scene.get_str("taskbar", "edge", "bottom");
        let bar_pt = match edge.as_str() {
            "top" => (BASE_W * 0.5, bar.bottom()),
            "left" => (bar.right(), BASE_H * 0.5),
            "right" => (bar.x, BASE_H * 0.5),
            _ => (BASE_W * 0.5, bar.y),
        };
        let mut pts = vec![(DragKind::BarSize, bar_pt)];
        let tb = Self::task_buttons(scene);
        if tb.len() >= 2 {
            let gap_pt = if Self::vertical(scene) {
                (bar.cx(), (tb[0].bottom() + tb[1].y) * 0.5)
            } else {
                ((tb[0].right() + tb[1].x) * 0.5, bar.cy())
            };
            pts.push((DragKind::Gap, gap_pt));
        }
        let tr = Self::title_rect(scene, WIN_RECT);
        pts.push((DragKind::Title, (tr.cx(), tr.bottom())));
        pts.push((DragKind::Corner, Self::corner_point(scene)));
        if self.show_alttab {
            let (_, thumbs) = Self::alttab_rects(scene);
            if thumbs.len() >= 2 {
                pts.push((DragKind::Thumb, (thumbs[1].cx(), thumbs[1].bottom())));
            }
        }
        if self.show_notes {
            let r = Self::notes_rect(scene);
            pts.push((DragKind::NotesW, (r.x, r.y + r.h / 3.0)));
        }
        if self.show_start {
            let r = Self::start_menu_rect(scene);
            let (wx, hy) = Self::menu_edges(scene);
            pts.push((DragKind::MenuW, (wx, r.cy())));
            pts.push((DragKind::MenuH, (r.cx(), hy)));
        }
        pts
    }

    pub fn handle_at(&self, scene: &Scene, sx: f32, sy: f32) -> Option<DragKind> {
        if self.show_start {
            let r = Self::start_menu_rect(scene);
            let (wx, hy) = Self::menu_edges(scene);
            if (sx - wx).abs() <= HANDLE_R && sy >= r.y && sy <= r.bottom() {
                return Some(DragKind::MenuW);
            }
            if (sy - hy).abs() <= HANDLE_R && sx >= r.x && sx <= r.right() {
                return Some(DragKind::MenuH);
            }
        }
        if self.show_notes {
            let r = Self::notes_rect(scene);
            if (sx - r.x).abs() <= HANDLE_R && sy >= r.y && sy <= r.bottom() {
                return Some(DragKind::NotesW);
            }
        }
        if self.show_alttab {
            let (panel, thumbs) = Self::alttab_rects(scene);
            for t in &thumbs {
                if (sy - t.bottom()).abs() <= HANDLE_R && sx >= t.x && sx <= t.right() {
                    return Some(DragKind::Thumb);
                }
            }
            if panel.contains(sx, sy) {
                return None;
            }
        }
        let bar = Self::bar_rect(scene);
        let edge = scene.get_str("taskbar", "edge", "bottom");
        let (inner, across, along, max_along) = match edge.as_str() {
            "top" => (bar.bottom(), sy, sx, BASE_W),
            "left" => (bar.right(), sx, sy, BASE_H),
            "right" => (bar.x, sx, sy, BASE_H),
            _ => (bar.y, sy, sx, BASE_W),
        };
        if (across - inner).abs() <= HANDLE_R && along >= 0.0 && along <= max_along {
            return Some(DragKind::BarSize);
        }
        let tb = Self::task_buttons(scene);
        if tb.len() >= 2 {
            if Self::vertical(scene) {
                let m = (tb[0].bottom() + tb[1].y) * 0.5;
                if (sy - m).abs() <= HANDLE_R && sx >= bar.x && sx <= bar.right() {
                    return Some(DragKind::Gap);
                }
            } else {
                let m = (tb[0].right() + tb[1].x) * 0.5;
                if (sx - m).abs() <= HANDLE_R && sy >= bar.y && sy <= bar.bottom() {
                    return Some(DragKind::Gap);
                }
            }
        }
        if bar.contains(sx, sy) {
            return Some(DragKind::BarMove);
        }
        let (cx, cy) = Self::corner_point(scene);
        if (sx - cx).abs() <= HANDLE_R && (sy - cy).abs() <= HANDLE_R {
            return Some(DragKind::Corner);
        }
        let tr = Self::title_rect(scene, WIN_RECT);
        if (sy - tr.bottom()).abs() <= HANDLE_R * 0.7 && sx >= tr.x && sx <= tr.right() {
            return Some(DragKind::Title);
        }
        None
    }

    pub fn element_at(&self, scene: &Scene, sx: f32, sy: f32) -> &'static str {
        if self.show_alttab {
            let (panel, _) = Self::alttab_rects(scene);
            if panel.contains(sx, sy) {
                return "alttab";
            }
        }
        if self.show_start && Self::start_menu_rect(scene).contains(sx, sy) {
            return "startmenu";
        }
        if self.selected == "notes" && !self.show_notes && Self::toast_rect(scene).contains(sx, sy) {
            return "notes";
        }
        if self.show_notes && Self::notes_rect(scene).contains(sx, sy) {
            return "notes";
        }
        if Self::bar_rect(scene).contains(sx, sy) {
            if Self::task_buttons(scene).iter().any(|r| r.contains(sx, sy)) {
                return "taskbuttons";
            }
            return "taskbar";
        }
        for &(win, is_active) in &[(WIN_RECT, true), (BACK_RECT, false)] {
            if !win.contains(sx, sy) {
                continue;
            }
            if is_active && Self::close_rect(scene, win).contains(sx, sy) {
                return "close";
            }
            let tr = Self::title_rect(scene, win);
            if tr.contains(sx, sy) {
                let bw = (Self::title_h(scene) * 1.53).floor();
                let mut tx = tr.x + 30.0;
                match scene.get_str("frames", "title_alignment", "left").as_str() {
                    "center" => tx = tr.cx() - 130.0,
                    "right" => tx = tr.right() - 3.0 * bw - 270.0,
                    _ => {}
                }
                let text_r = FRect::new(tx, tr.y, 260.0, tr.h);
                return if text_r.contains(sx, sy) {
                    "titletext"
                } else {
                    "title"
                };
            }
            let inner = win.inset(Self::border_w(scene) + 4.0);
            if !inner.contains(sx, sy) {
                return "border";
            }
            return "border";
        }
        if Self::desktop_icon_rects(scene)
            .iter()
            .any(|(i, n)| i.contains(sx, sy) || n.contains(sx, sy))
        {
            return "desktopicons";
        }
        "wallpaper"
    }

    pub fn element_rect(&self, scene: &Scene, el: &str) -> FRect {
        match el {
            "taskbar" => Self::bar_rect(scene),
            "taskbuttons" => {
                let tb = Self::task_buttons(scene);
                let first = tb[0];
                let last = tb[tb.len() - 1];
                FRect::new(
                    first.x.min(last.x),
                    first.y.min(last.y),
                    first.right().max(last.right()) - first.x.min(last.x),
                    first.bottom().max(last.bottom()) - first.y.min(last.y),
                )
            }
            "title" | "titletext" => Self::title_rect(scene, WIN_RECT),
            "close" => Self::close_rect(scene, WIN_RECT),
            "border" => WIN_RECT,
            "startmenu" => {
                if self.show_start {
                    Self::start_menu_rect(scene)
                } else {
                    Self::start_rect(scene)
                }
            }
            "alttab" => Self::alttab_rects(scene).0,
            "notes" => {
                if self.show_notes {
                    Self::notes_rect(scene)
                } else {
                    Self::toast_rect(scene)
                }
            }
            "desktopicons" => {
                let rects = Self::desktop_icon_rects(scene);
                let x0 = rects[0].1.x;
                let y0 = rects[0].0.y;
                let last = rects[rects.len() - 1];
                FRect::new(x0, y0, rects[0].1.w, last.1.bottom() - y0)
            }
            _ => FRect::new(0.0, 0.0, BASE_W, BASE_H),
        }
    }

    /// Render the miniature desktop into `surf` inside physical `bounds = (x, y, w, h)`.
    pub fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        scene: &Scene,
        bounds: (i32, i32, i32, i32),
        canvas_bg: Rgb,
    ) {
        self.last_bounds = bounds;
        let (bx, by, bw, bh) = bounds;
        surf.fill_rect(bx, by, bw, bh, canvas_bg);
        let (ox, oy, k) = self.transform(bounds);
        let map_x = |sx: f32| -> i32 { (ox + sx * k).round() as i32 };
        let map_y = |sy: f32| -> i32 { (oy + sy * k).round() as i32 };
        let map_rect = |r: FRect| -> (i32, i32, i32, i32) {
            let x0 = map_x(r.x);
            let y0 = map_y(r.y);
            let x1 = map_x(r.right());
            let y1 = map_y(r.bottom());
            (x0, y0, (x1 - x0).max(1), (y1 - y0).max(1))
        };

        // Wallpaper background
        let screen_px = map_rect(FRect::new(0.0, 0.0, BASE_W, BASE_H));
        let wp_col = hex(&scene.get_str("wallpaper", "color", "#1b2b44"));
        surf.fill_rect(screen_px.0, screen_px.1, screen_px.2, screen_px.3, wp_col);

        if scene.get_str("wallpaper", "mode", "color") != "color" {
            let img_path = scene.get_str("wallpaper", "image", "");
            if img_path != self.cached_wp_path {
                self.cached_wp_path = img_path.clone();
                self.cached_wp = if !img_path.is_empty() && std::path::Path::new(&img_path).is_file() {
                    nfua_common_rs::icon_loader::decode_icon_file(std::path::Path::new(&img_path), 512)
                } else {
                    None
                };
            }
            if let Some(wp) = &self.cached_wp {
                // Draw scaled wallpaper into screen_px
                let mut bgra = Vec::with_capacity((wp.w * wp.h * 4) as usize);
                for px in wp.rgba.as_chunks::<4>().0 {
                    bgra.push(px[2]);
                    bgra.push(px[1]);
                    bgra.push(px[0]);
                    bgra.push(px[3]);
                }
                surf.blit_bgra_scaled(
                    &bgra,
                    wp.w,
                    wp.h,
                    screen_px.0,
                    screen_px.1,
                    screen_px.2 as u32,
                    screen_px.3 as u32,
                    false,
                );
            }
        }

        // Desktop icons
        let acc = hex(&scene.accent());
        let icon_font_px = (13.0 * k).max(8.0);
        for ((ic_r, nm_r), &raw_label) in Self::desktop_icon_rects(scene)
            .into_iter()
            .zip(DESKTOP_NAMES.iter())
        {
            let label = i18n::tr(raw_label);
            let (ix, iy, iw, ih) = map_rect(ic_r);
            surf.fill_rect(ix, iy, iw, ih, acc);
            surf.fill_rect(
                ix + iw / 5,
                iy + ih / 5,
                (iw * 3 / 5).max(1),
                (ih * 3 / 10).max(1),
                (255, 255, 255),
            );
            let (nx, ny, nw, _) = map_rect(nm_r);
            let el = text.elide_right(label, nw.max(8), icon_font_px, 1.0, FontRole::UiRegular);
            let tw = text.measure_width(&el, icon_font_px, 1.0, FontRole::UiRegular);
            let tx = nx + ((nw - tw) / 2).max(0);
            if scene.get_bool("desktop", "label.shadow", true) {
                crate::theme::draw_txt(surf, text, tx + 1, ny + 1, &el, icon_font_px, 1.0, FontRole::UiRegular, (0, 0, 0));
            }
            crate::theme::draw_txt(surf, text, tx, ny, &el, icon_font_px, 1.0, FontRole::UiRegular, (255, 255, 255));
        }

        // Windows (inactive, then active)
        draw_mini_window(surf, text, scene, BACK_RECT, false, k, &map_rect);
        draw_mini_window(surf, text, scene, WIN_RECT, true, k, &map_rect);

        // Notification Center or Toast
        let shell_light = scene.get_str("mode", "shell", "dark") == "light";
        let shell_win: Rgb = if shell_light { (0xf0, 0xf0, 0xf0) } else { (0x1f, 0x1f, 0x1f) };
        let shell_fg: Rgb = if shell_light { (0x1b, 0x1b, 0x1b) } else { (0xf0, 0xf0, 0xf0) };
        let shell_dim: Rgb = if shell_light { (0x5d, 0x5d, 0x5d) } else { (0xb4, 0xb4, 0xb4) };

        if self.show_notes {
            let nr = map_rect(Self::notes_rect(scene));
            surf.fill_rect(nr.0, nr.1, nr.2, nr.3, shell_win);
            crate::theme::draw_txt(surf,
                text,
                nr.0 + (20.0 * k) as i32,
                nr.1 + (20.0 * k) as i32,
                i18n::tr("Notifications"),
                (15.0 * k).max(9.0),
                1.0,
                FontRole::UiRegular,
                shell_fg,
            );
            let acc_tiles = scene.get_bool("notes", "accent_tiles", true);
            for (i, tr) in Self::notes_tiles(scene).into_iter().enumerate() {
                let lit = matches!(i, 0 | 2 | 5);
                let (bg, fg) = if lit {
                    if acc_tiles {
                        (acc, nfua_common_rs::theme::contrast_ink(acc))
                    } else if shell_light {
                        ((0xc8, 0xc8, 0xc8), shell_fg)
                    } else {
                        ((0x5a, 0x5a, 0x5a), shell_fg)
                    }
                } else if shell_light {
                    ((0xe2, 0xe2, 0xe2), shell_fg)
                } else {
                    ((0x3a, 0x3a, 0x3a), shell_fg)
                };
                let pr = map_rect(tr);
                surf.fill_rect(pr.0, pr.1, pr.2, pr.3, bg);
                let act_lbl = format!("{} {}", i18n::tr("Action"), i + 1);
                let act_el = text.elide_right(&act_lbl, (pr.2 - (8.0 * k) as i32).max(8), (11.0 * k).max(7.0), 1.0, FontRole::UiRegular);
                crate::theme::draw_txt(surf,
                    text,
                    pr.0 + (4.0 * k).max(2.0) as i32,
                    pr.1 + pr.3 - (14.0 * k).max(9.0) as i32,
                    &act_el,
                    (11.0 * k).max(7.0),
                    1.0,
                    FontRole::UiRegular,
                    fg,
                );
            }
        } else if self.selected == "notes" {
            let tr = map_rect(Self::toast_rect(scene));
            surf.fill_rect(tr.0, tr.1, tr.2, tr.3, shell_win);
            surf.stroke_rect(tr.0, tr.1, tr.2, tr.3, 1, shell_dim);
            let toast_el = text.elide_right(
                i18n::tr("A notification pops up here"),
                (tr.2 - (24.0 * k) as i32).max(16),
                (13.0 * k).max(8.0),
                1.0,
                FontRole::UiRegular,
            );
            crate::theme::draw_txt(surf,
                text,
                tr.0 + (14.0 * k) as i32,
                tr.1 + (12.0 * k) as i32,
                &toast_el,
                (13.0 * k).max(8.0),
                1.0,
                FontRole::UiRegular,
                shell_fg,
            );
        }

        // Start Menu overlay
        if self.show_start {
            let sr = Self::start_menu_rect(scene);
            let sr_px = map_rect(sr);
            surf.fill_rect(sr_px.0, sr_px.1, sr_px.2, sr_px.3, shell_win);
            let lt = scene.get_str("startmenu", "left_theme", "follow");
            let left_bg = match lt.as_str() {
                "light" => (0xf2, 0xf2, 0xf2),
                "dark" => (0x1f, 0x1f, 0x1f),
                "black" => (0x00, 0x00, 0x00),
                _ => (0xff, 0xff, 0xff),
            };
            let left_fg = if matches!(lt.as_str(), "follow" | "light") {
                (0, 0, 0)
            } else {
                (255, 255, 255)
            };
            let rw = scene.get_i64("startmenu", "right_width", 151) as f32;
            let lw = (sr.w - rw).max(200.0);
            let lr = FRect::new(sr.x, sr.y, lw, sr.h);
            let lr_px = map_rect(lr);
            surf.fill_rect(lr_px.0, lr_px.1, lr_px.2, lr_px.3, left_bg);

            let rh = scene.get_i64("startmenu", "row_height", 30) as f32;
            let ic = scene.get_i64("startmenu", "icon_size", 24) as f32;
            let fp = (scene.get_i64("startmenu", "font_px", 13) as f32 * k).max(7.0);
            let mut y = sr.y + 8.0;
            let mut n = 0;
            while y + rh <= sr.bottom() - 60.0 && n < 11 {
                let ir = map_rect(FRect::new(lr.x + 8.0, y + (rh - ic) * 0.5, ic, ic));
                surf.fill_rect(ir.0, ir.1, ir.2, ir.3, acc);
                crate::theme::draw_txt(surf,
                    text,
                    map_x(lr.x + 16.0 + ic),
                    map_y(y + rh * 0.2),
                    &format!("{} {}", i18n::tr("Program"), n + 1),
                    fp,
                    1.0,
                    FontRole::UiRegular,
                    left_fg,
                );
                y += rh;
                n += 1;
            }
            for (i, &place) in [
                "Documents",
                "Pictures",
                "Downloads",
                "My PC",
                "Control Panel",
                "Settings",
            ]
            .iter()
            .enumerate()
            {
                let py_s = sr.y + 12.0 + i as f32 * (scene.get_i64("startmenu", "font_px", 13) as f32 + 18.0);
                let place_el = text.elide_right(
                    i18n::tr(place),
                    ((rw - 20.0) * k).round().max(12.0) as i32,
                    fp,
                    1.0,
                    FontRole::UiRegular,
                );
                crate::theme::draw_txt(surf,
                    text,
                    map_x(lr.right() + 12.0),
                    map_y(py_s),
                    &place_el,
                    fp,
                    1.0,
                    FontRole::UiRegular,
                    shell_fg,
                );
            }
        }

        // Taskbar
        let bar = Self::bar_rect(scene);
        let bar_px = map_rect(bar);
        let bar_bg = if scene.get_bool("taskbar", "accent", false) && !shell_light {
            hex(&scene.bar_colour("accent"))
        } else {
            hex(&scene.bar_colour("background"))
        };
        surf.fill_rect(bar_px.0, bar_px.1, bar_px.2, bar_px.3, bar_bg);
        if !scene.get("taskbar", "colors.edge").is_null() {
            let edge_c = hex(&scene.bar_colour("edge"));
            match scene.get_str("taskbar", "edge", "bottom").as_str() {
                "top" => surf.fill_rect(bar_px.0, bar_px.1 + bar_px.3 - 1, bar_px.2, 1, edge_c),
                "left" => surf.fill_rect(bar_px.0 + bar_px.2 - 1, bar_px.1, 1, bar_px.3, edge_c),
                "right" => surf.fill_rect(bar_px.0, bar_px.1, 1, bar_px.3, edge_c),
                _ => surf.fill_rect(bar_px.0, bar_px.1, bar_px.2, 1, edge_c),
            }
        }
        let fg = hex(&scene.bar_colour("text"));
        // Start icon (NFUA 3×3 Logo Rule #1: strict 90° sharp-cornered 3×3 grid)
        let st = Self::start_rect(scene);
        let st_sq = map_rect(FRect::new(st.cx() - 9.0, st.cy() - 9.0, 18.0, 18.0));
        let st_sz = st_sq.2.min(st_sq.3).max(9);
        crate::draw::draw_nfua_3x3_variant(surf, st_sq.0, st_sq.1, st_sz, "esports", fg);

        let looks = [
            ("active", "active_line"),
            ("running", "running_line"),
            ("hover", "running_line"),
        ];
        let vert = Self::vertical(scene);
        for (i, r) in Self::task_buttons(scene).into_iter().enumerate() {
            let pr = map_rect(r);
            if let Some(&(bg_k, ln_k)) = looks.get(i) {
                surf.fill_rect(pr.0, pr.1, pr.2, pr.3, hex(&scene.bar_colour(bg_k)));
                let sq = map_rect(FRect::new(r.cx() - 10.0, r.cy() - 10.0, 20.0, 20.0));
                surf.stroke_rect(sq.0, sq.1, sq.2, sq.3, 1, fg);
                let mark = if vert {
                    map_rect(FRect::new(r.x + 1.0, r.y + 4.0, 3.0, r.h - 8.0))
                } else {
                    map_rect(FRect::new(r.x + 4.0, r.bottom() - 3.0, r.w - 8.0, 3.0))
                };
                surf.fill_rect(mark.0, mark.1, mark.2, mark.3, hex(&scene.bar_colour(ln_k)));
            }
        }
        let clk_px = (13.0 * k).max(8.0);
        let clk_w = text.measure_width("12:00", clk_px, 1.0, FontRole::UiRegular);
        let (_, _, clk_h) = text.line_metrics(clk_px, 1.0, FontRole::UiRegular);
        let (cx, cy) = if vert {
            (bar_px.0 + (bar_px.2 - clk_w) / 2, bar_px.1 + bar_px.3 - clk_h - 6)
        } else {
            (bar_px.0 + bar_px.2 - clk_w - 8, bar_px.1 + (bar_px.3 - clk_h) / 2)
        };
        crate::theme::draw_txt(surf,text, cx, cy, "12:00", clk_px, 1.0, FontRole::UiRegular, fg);

        // Task switcher overlay
        if self.show_alttab {
            let (panel, thumbs) = Self::alttab_rects(scene);
            let pp = map_rect(panel);
            surf.blend_rect(pp.0, pp.1, pp.2, pp.3, (32, 32, 32), 235);
            let apps_light = scene.get_str("mode", "apps", "dark") == "light";
            let win_bg: Rgb = if apps_light { (0xf0, 0xf0, 0xf0) } else { (0x1f, 0x1f, 0x1f) };
            let title_act = hex(&scene.get_str("frames", "title_active", "#000000"));
            for (i, t) in thumbs.into_iter().enumerate() {
                let tp = map_rect(t);
                surf.fill_rect(tp.0, tp.1, tp.2, tp.3, win_bg);
                surf.fill_rect(tp.0, tp.1, tp.2, (tp.3 / 10).max(3), title_act);
                if i == 1 {
                    surf.stroke_rect(tp.0 - 2, tp.1 - 2, tp.2 + 4, tp.3 + 4, 2, (255, 255, 255));
                }
                crate::theme::draw_txt(surf,
                    text,
                    tp.0,
                    tp.1 - (18.0 * k).max(11.0) as i32,
                    &format!("{} {}", i18n::tr("Window"), i + 1),
                    (13.0 * k).max(8.0),
                    1.0,
                    FontRole::UiRegular,
                    (255, 255, 255),
                );
            }
        }

        // Selection dashed outline + square drag handles
        let sel_r = map_rect(self.element_rect(scene, &self.selected));
        draw_dashed_rect(surf, sel_r.0 + 1, sel_r.1 + 1, sel_r.2 - 2, sel_r.3 - 2, 2, (0x00, 0x78, 0xd7));

        let hs = (12.0 * k).round().max(7.0) as i32;
        for (_, (hx, hy)) in self.handle_points(scene) {
            let px = map_x(hx) - hs / 2;
            let py = map_y(hy) - hs / 2;
            surf.fill_rect(px, py, hs, hs, (0x00, 0x78, 0xd7));
            surf.stroke_rect(px, py, hs, hs, 1, (255, 255, 255));
        }

        self.paints += 1;
    }
}

fn draw_mini_window<F>(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scene: &Scene,
    win: FRect,
    active: bool,
    k: f32,
    map_rect: &F,
) where
    F: Fn(FRect) -> (i32, i32, i32, i32),
{
    let apps_light = scene.get_str("mode", "apps", "dark") == "light";
    let win_bg: Rgb = if apps_light { (0xf0, 0xf0, 0xf0) } else { (0x1f, 0x1f, 0x1f) };
    let win_dim: Rgb = if apps_light { (0x5d, 0x5d, 0x5d) } else { (0xb4, 0xb4, 0xb4) };
    let b = CanvasState::border_w(scene);
    let border_col = if active && scene.get_bool("frames", "accent_border", false) {
        hex(&scene.get_str("frames", "accent_color", "#0078d7"))
    } else {
        hex(&scene.get_str("frames", "border_color", "#4c4e51"))
    };
    let wr = map_rect(win);
    surf.fill_rect(wr.0, wr.1, wr.2, wr.3, border_col);
    let inner = map_rect(win.inset(b));
    surf.fill_rect(inner.0, inner.1, inner.2, inner.3, win_bg);

    let tr = CanvasState::title_rect(scene, win);
    let tr_px = map_rect(tr);
    let title_bg = hex(&scene.get_str(
        "frames",
        if active { "title_active" } else { "title_inactive" },
        if active { "#000000" } else { "#2a2a2a" },
    ));
    surf.fill_rect(tr_px.0, tr_px.1, tr_px.2, tr_px.3, title_bg);

    let text_c = hex(&scene.get_str(
        "frames",
        if active { "text_active" } else { "text_inactive" },
        if active { "#ffffff" } else { "#aaaaaa" },
    ));
    let bw = (CanvasState::title_h(scene) * 1.53).floor();
    let title_str = i18n::tr(if active { "Active window" } else { "Inactive window" });
    let font_pt = scene.get_i64("frames", "title_font_size", 9) as f32;
    let role = if scene.get_bool("frames", "title_font_bold", true) {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let fpx = (font_pt * 96.0 / 72.0 * k).max(8.0);
    let pad_l = (30.0 * k) as i32;
    let pad_r = (3.0 * bw * k + 12.0 * k) as i32;
    let avail = (tr_px.2 - pad_l - pad_r).max(1);
    let title_el = text.elide_right(title_str, avail, fpx, 1.0, role);
    let tw = text.measure_width(&title_el, fpx, 1.0, role);
    let (_, _, th) = text.line_metrics(fpx, 1.0, role);
    let tx = match scene.get_str("frames", "title_alignment", "left").as_str() {
        "center" => tr_px.0 + pad_l + ((avail - tw) / 2).max(0),
        "right" => tr_px.0 + pad_l + (avail - tw).max(0),
        _ => tr_px.0 + pad_l,
    };
    let ty = tr_px.1 + ((tr_px.3 - th) / 2).max(0);
    crate::theme::draw_txt(surf, text, tx, ty, &title_el, fpx, 1.0, role, text_c);

    // Close / Max / Min buttons, in the `button_style` nfua-wm uses (classic / modern / dots).
    let style = crate::scene::normalize_button_style(&scene.get_str("frames", "button_style", "classic"));
    let cr = CanvasState::close_rect(scene, win);
    let cr_px = map_rect(cr);
    let close_hover = hex(&scene.get_str("frames", "close_hover", "#c42b1c"));
    let bw_px = (bw * k).round() as i32;
    draw_title_buttons(surf, style, cr_px, bw_px, active, title_bg, text_c, close_hover);

    if active {
        crate::theme::draw_txt(surf,
            text,
            inner.0 + (20.0 * k) as i32,
            tr_px.1 + tr_px.3 + (18.0 * k) as i32,
            i18n::tr("Program window"),
            (14.0 * k).max(8.0),
            1.0,
            FontRole::UiRegular,
            win_dim,
        );
    }
}

/// Modern pills: hover fill on dark / light title bars and the crimson close pill (as in nfua-wm).
const PILL_HOVER_DARK: Rgb = (0x1c, 0x2a, 0x40);
const PILL_HOVER_LIGHT: Rgb = (0xdc, 0xe6, 0xf4);
const PILL_CLOSE: Rgb = (0xe0, 0x3e, 0x4d);
/// Colour dots: close, minimize, maximize and the muted dots of an inactive window.
const DOT_CLOSE: Rgb = (0xff, 0x5f, 0x57);
const DOT_MINIMIZE: Rgb = (0xfe, 0xbc, 0x2e);
const DOT_MAXIMIZE: Rgb = (0x28, 0xc8, 0x40);
const DOT_MUTED_DARK: Rgb = (0x4a, 0x55, 0x68);
const DOT_MUTED_LIGHT: Rgb = (0xc4, 0xc9, 0xd2);

fn is_light(c: Rgb) -> bool {
    0.299 * f32::from(c.0) + 0.587 * f32::from(c.1) + 0.114 * f32::from(c.2) >= 140.0
}

/// Blend `rgb` over `bounds` by the analytic coverage `(0.5 - sdf).clamp(0, 1)` of the shape `sdf`
/// (signed distance at the pixel centre, negative inside): crisp edges at any preview zoom.
fn paint_sdf(surf: &mut ShmSurface, bounds: (i32, i32, i32, i32), rgb: Rgb, sdf: impl Fn(f32, f32) -> f32) {
    let (sw, sh) = (surf.width() as i32, surf.height() as i32);
    let (x0, y0) = (bounds.0.max(0), bounds.1.max(0));
    let (x1, y1) = ((bounds.0 + bounds.2).min(sw), (bounds.1 + bounds.3).min(sh));
    let stride = sw as usize;
    let buf = surf.pixels_mut();
    for y in y0..y1 {
        for x in x0..x1 {
            let cov = (0.5 - sdf(x as f32 + 0.5, y as f32 + 0.5)).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let o = (y as usize * stride + x as usize) * 4;
            let mix = |d: u8, s: u8| (f32::from(d) + (f32::from(s) - f32::from(d)) * cov).round() as u8;
            buf[o] = mix(buf[o], rgb.2);
            buf[o + 1] = mix(buf[o + 1], rgb.1);
            buf[o + 2] = mix(buf[o + 2], rgb.0);
            buf[o + 3] = 255;
        }
    }
}

/// Signed distance to a `2hw` x `2hh` box with squircle (`n = 4`) corners of radius `r`, relative
/// to its centre; the same continuous-curvature pills nfua-wm draws.
fn sdf_squircle(x: f32, y: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let r = r.min(hw).min(hh).max(0.0);
    let (qx, qy) = (x.abs() - (hw - r), y.abs() - (hh - r));
    if r <= 0.0 || qx <= 0.0 || qy <= 0.0 {
        return if r <= 0.0 { qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) } else { qx.max(qy) - r };
    }
    let norm = ((qx * qx).powi(2) + (qy * qy).powi(2)).sqrt().sqrt();
    let (u, v) = (qx / norm, qy / norm);
    let g = (u * u * u).hypot(v * v * v).max(1e-6);
    let w = (norm / r).min(1.0);
    (norm - r) / (1.0 + (g - 1.0) * w)
}

/// The three title bar buttons of the preview window in `style` (`"classic"`, `"modern"` or
/// `"dots"`). `cr_px` is the close cell; the maximize and minimize cells sit `bw_px` apart to its left.
#[allow(clippy::too_many_arguments)]
fn draw_title_buttons(
    surf: &mut ShmSurface,
    style: &str,
    cr_px: (i32, i32, i32, i32),
    bw_px: i32,
    active: bool,
    title_bg: Rgb,
    text_c: Rgb,
    close_hover: Rgb,
) {
    let s = ((cr_px.3 as f32) * 0.22).round().max(3.0) as i32;
    match style {
        "dots" => {
            // Small dots clustered at the bar end: close outermost, then maximize, then minimize.
            let r = (cr_px.3 as f32 * 0.21).max(2.5);
            let cell = (r * 2.0 + cr_px.3 as f32 * 0.3).round();
            let lead = (cr_px.3 as f32 * 0.3).round();
            let cy = cr_px.1 as f32 + cr_px.3 as f32 / 2.0;
            let right = (cr_px.0 + cr_px.2) as f32 - lead;
            for (i, col) in [DOT_CLOSE, DOT_MAXIMIZE, DOT_MINIMIZE].into_iter().enumerate() {
                let col = if active { col } else if is_light(title_bg) { DOT_MUTED_LIGHT } else { DOT_MUTED_DARK };
                let cx = right - cell * i as f32 - cell / 2.0;
                let reach = r.ceil() as i32 + 2;
                let bounds = (cx as i32 - reach, cy as i32 - reach, 2 * reach + 1, 2 * reach + 1);
                paint_sdf(surf, bounds, col, |x, y| (x - cx).hypot(y - cy) - r);
            }
        }
        "modern" => {
            let gap = (cr_px.3 / 10).max(1);
            let ph = ((cr_px.3 as f32) * 0.72).round().max(4.0) as i32;
            let py = cr_px.1 + (cr_px.3 - ph) / 2;
            let radius = (ph as f32 * 0.3).max(2.0);
            for i in 0..3 {
                let x = cr_px.0 - i * bw_px + gap;
                let w = cr_px.2 - 2 * gap;
                let (cx, cy) = (x as f32 + w as f32 / 2.0, py as f32 + ph as f32 / 2.0);
                let mut ink = text_c;
                if i == 0 && active {
                    paint_sdf(surf, (x, py, w, ph), PILL_CLOSE, |px, qy| sdf_squircle(px - cx, qy - cy, w as f32 / 2.0, ph as f32 / 2.0, radius));
                    ink = (0xff, 0xff, 0xff);
                } else if i == 1 && active {
                    // The preview shows maximize under the mouse, as a subtle pill.
                    let hover = if is_light(title_bg) { PILL_HOVER_LIGHT } else { PILL_HOVER_DARK };
                    paint_sdf(surf, (x, py, w, ph), hover, |px, qy| sdf_squircle(px - cx, qy - cy, w as f32 / 2.0, ph as f32 / 2.0, radius));
                }
                let (gx, gy) = (cx as i32, cy as i32);
                match i {
                    0 => surf.draw_x_mark(gx - s, gy - s, s * 2, s * 2, 0, 1, ink),
                    1 => surf.stroke_rect(gx - s, gy - s, s * 2, s * 2, 1, ink),
                    _ => surf.fill_rect(gx - s, gy, s * 2, 1, ink),
                }
            }
        }
        _ => {
            // Classic: full-height square cells, a red close cell on the active window.
            if active {
                surf.fill_rect(cr_px.0, cr_px.1, cr_px.2, cr_px.3, close_hover);
            }
            for i in 0..3 {
                let bx0 = cr_px.0 - i * bw_px;
                let cx = bx0 + cr_px.2 / 2;
                let cy = cr_px.1 + cr_px.3 / 2;
                match i {
                    0 => surf.draw_x_mark(cx - s, cy - s, s * 2, s * 2, 0, 1, text_c),
                    1 => surf.stroke_rect(cx - s, cy - s, s * 2, s * 2, 1, text_c),
                    _ => surf.fill_rect(cx - s, cy, s * 2, 1, text_c),
                }
            }
        }
    }
}

fn draw_dashed_rect(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, thick: i32, col: Rgb) {
    if w <= 0 || h <= 0 {
        return;
    }
    let dash = 8;
    let gap = 5;
    let step = dash + gap;
    let mut cx = x;
    while cx < x + w {
        let len = dash.min(x + w - cx);
        surf.fill_rect(cx, y, len, thick, col);
        surf.fill_rect(cx, y + h - thick, len, thick, col);
        cx += step;
    }
    let mut cy = y;
    while cy < y + h {
        let len = dash.min(y + h - cy);
        surf.fill_rect(x, cy, thick, len, col);
        surf.fill_rect(x + w - thick, cy, thick, len, col);
        cy += step;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &ShmSurface, x: i32, y: i32) -> Rgb {
        let o = ((y as u32 * s.width() + x as u32) * 4) as usize;
        let p = s.pixels();
        (p[o + 2], p[o + 1], p[o])
    }

    fn render(style: &str, active: bool) -> ShmSurface {
        let mut s = ShmSurface::new_offscreen(300, 40);
        s.clear((0, 0, 0));
        draw_title_buttons(&mut s, style, (240, 5, 46, 30), 46, active, (0, 0, 0), (255, 255, 255), (0xc4, 0x2b, 0x1c));
        s
    }

    #[test]
    fn preview_buttons_follow_classic_modern_and_dots() {
        let classic = render("classic", true);
        assert_eq!(at(&classic, 240, 5), (0xc4, 0x2b, 0x1c), "classic: square red close cell");
        assert_eq!(at(&classic, 285, 34), (0xc4, 0x2b, 0x1c));

        let modern = render("modern", true);
        assert_ne!(at(&modern, 244, 9), (0xc4, 0x2b, 0x1c), "modern: no square cell");
        assert_eq!(at(&modern, 250, 20), PILL_CLOSE, "modern: crimson pill body");
        assert_eq!(at(&modern, 243, 9), (0, 0, 0), "modern: inset rounded corner");
        assert_eq!(at(&modern, 200, 20), PILL_HOVER_DARK, "modern: maximize hover pill");

        let dots = render("dots", true);
        let mut reds = 0;
        let mut greens = 0;
        for y in 0..40 {
            for x in 0..300 {
                match at(&dots, x, y) {
                    DOT_CLOSE => reds += 1,
                    DOT_MAXIMIZE => greens += 1,
                    _ => {}
                }
            }
        }
        assert!(reds > 20 && greens > 20, "dots: red {reds}, green {greens}");
        assert_eq!(at(&dots, 240, 5), (0, 0, 0), "dots: no cell fill");
        let muted = render("dots", false);
        for y in 0..40 {
            for x in 0..300 {
                assert_ne!(at(&muted, x, y), DOT_CLOSE, "inactive dots are muted");
            }
        }
    }

    #[test]
    fn legacy_and_unknown_styles_preview_as_classic() {
        let classic = render("classic", true);
        for raw in ["current", "flat", "outline", "anything"] {
            let st = crate::scene::normalize_button_style(raw);
            assert_eq!(st, "classic");
            assert_eq!(render(st, true).pixels(), classic.pixels(), "{raw}");
        }
        // Every value of the picker renders differently.
        let a = render("classic", true);
        let b = render("modern", true);
        let c = render("dots", true);
        assert_ne!(a.pixels(), b.pixels());
        assert_ne!(b.pixels(), c.pixels());
        assert_ne!(a.pixels(), c.pixels());
    }
}
