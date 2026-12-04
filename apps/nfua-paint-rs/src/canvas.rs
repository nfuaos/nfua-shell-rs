//! Multi-layer RGBA32 raster canvas, fast dirty-rect undo/redo & compositing,
//! smooth/crisp drawing tools, BFS flood fill with tolerance, shapes, text rendering,
//! blur/pixelate, lossless crop (canvas + independent pasted image), auto-crop trim,
//! transforms, atomic PNG/JPEG/BMP/WebP I/O, and X11 clipboard helpers.

use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nfua_common_rs::text::{FontRole, TextEngine, TextMode};

use crate::theme::{ShapeMode, ToolKind};

pub const MAX_UNDO_STEPS: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32, // exclusive
    pub y1: i32, // exclusive
}

impl IRect {
    pub fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    pub fn width(self) -> i32 {
        (self.x1 - self.x0).max(0)
    }

    pub fn height(self) -> i32 {
        (self.y1 - self.y0).max(0)
    }

    pub fn is_empty(self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    pub fn clamp(self, w: i32, h: i32) -> Self {
        Self {
            x0: self.x0.clamp(0, w),
            y0: self.y0.clamp(0, h),
            x1: self.x1.clamp(0, w),
            y1: self.y1.clamp(0, h),
        }
    }

    pub fn clamp_to_rect(self, b: Self) -> Self {
        Self {
            x0: self.x0.clamp(b.x0, b.x1),
            y0: self.y0.clamp(b.y0, b.y1),
            x1: self.x1.clamp(b.x0, b.x1),
            y1: self.y1.clamp(b.y0, b.y1),
        }
    }

    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

/// A single full-canvas RGBA layer in the composited stack.
#[derive(Debug, Clone)]
pub struct Layer {
    pub id: u64,
    pub name: String,
    pub rgba: Vec<u8>, // 4 bytes per pixel: [r, g, b, a]
    pub visible: bool,
    pub opacity: u8, // 0..=255
}

/// Complete snapshot of the multi-layer stack for structural undo/redo.
#[derive(Debug, Clone)]
pub struct LayerSnapshot {
    pub w: u32,
    pub h: u32,
    pub layers: Vec<Layer>,
    pub active_layer: usize,
}

#[derive(Clone)]
pub enum UndoEntry {
    Patch {
        name: String,
        layer_idx: usize,
        rect: IRect,
        before: Vec<u8>,
        after: Vec<u8>,
    },
    FullStack {
        name: String,
        before: LayerSnapshot,
        after: LayerSnapshot,
    },
}

impl UndoEntry {
    pub fn name(&self) -> &str {
        match self {
            Self::Patch { name, .. } | Self::FullStack { name, .. } => name,
        }
    }
}

/// Active continuous freehand stroke (keeps untouched base copy for smooth non-compounding
/// highlighter multiply & clean single-step undo commit).
pub struct ActiveStroke {
    pub name: String,
    pub layer_idx: usize,
    pub tool: ToolKind,
    pub color: (u8, u8, u8),
    pub erase_transparent: bool,
    pub size: i32,
    pub base_rgba: Vec<u8>,
    pub dirty: IRect,
    pub start_pt: (f32, f32),
    pub last_pt: (f32, f32),
}

/// Movable floating pixel region (selection move / paste).
#[derive(Debug, Clone)]
pub struct FloatingPiece {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
    /// Full layer stack snapshot before lifting/pasting so Esc/Ctrl+Z restores cleanly.
    pub before_snapshot: LayerSnapshot,
    pub label: String,
    pub is_pasted: bool,
}

impl FloatingPiece {
    pub fn bounds_rect(&self) -> IRect {
        IRect::new(self.x, self.y, self.x + self.w as i32, self.y + self.h as i32)
    }

    /// Crop ONLY this floating piece to `img_rect` (in canvas image coordinates),
    /// without touching the underlying canvas! Returns `true` if trimmed.
    pub fn crop_local(&mut self, img_rect: IRect) -> bool {
        let b = self.bounds_rect();
        let r = img_rect.clamp_to_rect(b);
        if r.is_empty() || r == b {
            return false;
        }
        let lx0 = (r.x0 - self.x) as usize;
        let ly0 = (r.y0 - self.y) as usize;
        let nw = r.width() as usize;
        let nh = r.height() as usize;
        let sw = self.w as usize;
        let mut out = vec![0u8; nw * nh * 4];
        for row in 0..nh {
            let src_off = ((ly0 + row) * sw + lx0) * 4;
            let dst_off = row * nw * 4;
            out[dst_off..dst_off + nw * 4].copy_from_slice(&self.rgba[src_off..src_off + nw * 4]);
        }
        self.x = r.x0;
        self.y = r.y0;
        self.w = nw as u32;
        self.h = nh as u32;
        self.rgba = out;
        true
    }

    /// Auto-crop uniform borders inside this floating piece, returning canvas-space rect.
    pub fn trim_bounds(&self, tol_percent: i32) -> Option<IRect> {
        let local = trim_bounds_rgba(&self.rgba, self.w, self.h, tol_percent)?;
        Some(IRect::new(
            self.x + local.x0,
            self.y + local.y0,
            self.x + local.x1,
            self.y + local.y1,
        ))
    }
}

/// Porter-Duff Source-Over blend of straight-alpha source pixel `(sr, sg, sb, sa)`
/// over straight-alpha destination pixel `(dr, dg, db, da)`.
#[inline]
pub fn blend_over_rgba(dst: [u8; 4], src: [u8; 4]) -> [u8; 4] {
    let sa = src[3] as u32;
    if sa == 0 {
        return dst;
    }
    if sa == 255 || dst[3] == 0 {
        return src;
    }
    let da = dst[3] as u32;
    let inv_sa = 255 - sa;
    // out_a_255 = sa + da * (255 - sa) / 255
    let da_scaled = (da * inv_sa + 127) / 255;
    let out_a = (sa + da_scaled).min(255);
    if out_a == 0 {
        return [0, 0, 0, 0];
    }
    let r = (src[0] as u32 * sa + dst[0] as u32 * da_scaled + out_a / 2) / out_a;
    let g = (src[1] as u32 * sa + dst[1] as u32 * da_scaled + out_a / 2) / out_a;
    let b = (src[2] as u32 * sa + dst[2] as u32 * da_scaled + out_a / 2) / out_a;
    [r.min(255) as u8, g.min(255) as u8, b.min(255) as u8, out_a as u8]
}

/// Rasterise a closed free-form polygon (image coordinates) into a row-major mask local
/// to `rect`: a pixel is inside when its centre is inside the polygon (even-odd rule).
pub fn polygon_mask(pts: &[(f32, f32)], rect: IRect) -> Vec<bool> {
    let w = rect.width().max(0) as usize;
    let h = rect.height().max(0) as usize;
    let mut mask = vec![false; w * h];
    if pts.len() < 3 {
        return mask;
    }
    let mut xs: Vec<f32> = Vec::new();
    for row in 0..h {
        let cy = rect.y0 as f32 + row as f32 + 0.5;
        xs.clear();
        for i in 0..pts.len() {
            let (x0, y0) = pts[i];
            let (x1, y1) = pts[(i + 1) % pts.len()];
            if (y0 <= cy) != (y1 <= cy) {
                xs.push(x0 + (cy - y0) / (y1 - y0) * (x1 - x0));
            }
        }
        xs.sort_by(|a, b| a.total_cmp(b));
        for pair in xs.chunks_exact(2) {
            // Pixel centres cx = x0 + col + 0.5 with pair[0] <= cx < pair[1].
            let c0 = ((pair[0] - rect.x0 as f32 - 0.5).ceil().max(0.0)) as usize;
            let c1 = ((pair[1] - rect.x0 as f32 - 0.5).ceil().max(0.0) as usize).min(w);
            for col in c0..c1 {
                mask[row * w + col] = true;
            }
        }
    }
    mask
}

/// Look up a free-form mask built for `rect` at canvas pixel `(px, py)`; outside is `false`.
#[inline]
pub fn mask_at(mask: &[bool], rect: IRect, px: i32, py: i32) -> bool {
    if px < rect.x0 || py < rect.y0 || px >= rect.x1 || py >= rect.y1 {
        return false;
    }
    let i = (py - rect.y0) as usize * rect.width() as usize + (px - rect.x0) as usize;
    mask.get(i).copied().unwrap_or(false)
}

/// Make every RGBA pixel of a `rect`-sized buffer outside the free-form `mask` fully transparent.
pub fn apply_mask_alpha(rgba: &mut [u8], mask: &[bool]) {
    for (px, &inside) in rgba.chunks_exact_mut(4).zip(mask) {
        if !inside {
            px.copy_from_slice(&[0, 0, 0, 0]);
        }
    }
}

/// Find tight content bounding box by trimming near-uniform outer borders of an RGBA buffer.
pub fn trim_bounds_rgba(rgba: &[u8], w: u32, h: u32, tol_percent: i32) -> Option<IRect> {
    let wi = w as i32;
    let hi = h as i32;
    if wi < 2 || hi < 2 || rgba.len() < (w as usize) * (h as usize) * 4 {
        return None;
    }
    let tol = ((tol_percent.clamp(0, 100) * 255 + 50) / 100) as i32;
    let get = |x: i32, y: i32| -> [u8; 4] {
        let i = ((y as usize) * (w as usize) + (x as usize)) * 4;
        [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
    };
    let similar = |a: [u8; 4], b: [u8; 4]| -> bool {
        (a[0] as i32 - b[0] as i32).abs() <= tol
            && (a[1] as i32 - b[1] as i32).abs() <= tol
            && (a[2] as i32 - b[2] as i32).abs() <= tol
            && (a[3] as i32 - b[3] as i32).abs() <= tol
    };

    let top_c = get(0, 0);
    let mut y0 = 0;
    while y0 < hi - 1 && (0..wi).all(|x| similar(get(x, y0), top_c)) {
        y0 += 1;
    }
    let bot_c = get(0, hi - 1);
    let mut y1 = hi;
    while y1 > y0 + 1 && (0..wi).all(|x| similar(get(x, y1 - 1), bot_c)) {
        y1 -= 1;
    }
    let left_c = get(0, y0);
    let mut x0 = 0;
    while x0 < wi - 1 && (y0..y1).all(|y| similar(get(x0, y), left_c)) {
        x0 += 1;
    }
    let right_c = get(wi - 1, y0);
    let mut x1 = wi;
    while x1 > x0 + 1 && (y0..y1).all(|y| similar(get(x1 - 1, y), right_c)) {
        x1 -= 1;
    }
    if x0 == 0 && y0 == 0 && x1 == wi && y1 == hi {
        return None;
    }
    Some(IRect::new(x0, y0, x1, y1))
}

pub struct Canvas {
    pub w: u32,
    pub h: u32,
    /// Composited RGBA cache (`w * h * 4`) of all visible layers bottom-to-top.
    pub rgba: Vec<u8>,
    pub layers: Vec<Layer>,
    pub active_layer: usize,
    pub next_layer_id: u64,
    pub undo_stack: Vec<UndoEntry>,
    pub redo_stack: Vec<UndoEntry>,
    pub modified: bool,
    pub untouched: bool,
    pub path: Option<PathBuf>,
    pub file_size: Option<u64>,
    pub active_stroke: Option<ActiveStroke>,
}

impl Canvas {
    pub fn new(w: u32, h: u32) -> Self {
        let w = w.max(1);
        let h = h.max(1);
        let rgba = vec![255u8; (w as usize) * (h as usize) * 4];
        let bg = Layer {
            id: 1,
            name: "Background".into(),
            rgba: rgba.clone(),
            visible: true,
            opacity: 255,
        };
        Self {
            w,
            h,
            rgba,
            layers: vec![bg],
            active_layer: 0,
            next_layer_id: 2,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            modified: false,
            untouched: true,
            path: None,
            file_size: None,
            active_stroke: None,
        }
    }

    pub fn from_rgba(w: u32, h: u32, rgba: Vec<u8>) -> Self {
        let w = w.max(1);
        let h = h.max(1);
        let expected = (w as usize) * (h as usize) * 4;
        let buf = if rgba.len() == expected {
            rgba
        } else {
            vec![255u8; expected]
        };
        let bg = Layer {
            id: 1,
            name: "Background".into(),
            rgba: buf.clone(),
            visible: true,
            opacity: 255,
        };
        Self {
            w,
            h,
            rgba: buf,
            layers: vec![bg],
            active_layer: 0,
            next_layer_id: 2,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            modified: false,
            untouched: false,
            path: None,
            file_size: None,
            active_stroke: None,
        }
    }

    pub fn snapshot(&self) -> LayerSnapshot {
        LayerSnapshot {
            w: self.w,
            h: self.h,
            layers: self.layers.clone(),
            active_layer: self.active_layer,
        }
    }

    pub fn restore_snapshot(&mut self, snap: &LayerSnapshot) {
        self.w = snap.w;
        self.h = snap.h;
        self.layers = snap.layers.clone();
        self.active_layer = snap.active_layer.min(self.layers.len().saturating_sub(1));
        self.recomposite_all();
    }

    pub fn active_layer_ref(&self) -> &Layer {
        let idx = self.active_layer.min(self.layers.len().saturating_sub(1));
        &self.layers[idx]
    }

    pub fn active_layer_visible(&self) -> bool {
        self.active_layer_ref().visible
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn undo_name(&self) -> Option<&str> {
        self.undo_stack.last().map(|u| u.name())
    }

    pub fn redo_name(&self) -> Option<&str> {
        self.redo_stack.last().map(|u| u.name())
    }

    /// Recomposite `rect` from all visible layers (bottom-to-top) into `self.rgba`.
    pub fn recomposite_rect(&mut self, rect: IRect) {
        let r = rect.clamp(self.w as i32, self.h as i32);
        if r.is_empty() {
            return;
        }
        let expected = (self.w as usize) * (self.h as usize) * 4;
        if self.rgba.len() != expected {
            self.rgba.resize(expected, 0);
        }
        let stride = self.w as usize * 4;
        let rw = r.width() as usize;

        // Ultra-fast single-layer opaque path
        if self.layers.len() == 1 && self.layers[0].visible && self.layers[0].opacity == 255 {
            let src = &self.layers[0].rgba;
            for py in r.y0..r.y1 {
                let off = (py as usize) * stride + (r.x0 as usize) * 4;
                self.rgba[off..off + rw * 4].copy_from_slice(&src[off..off + rw * 4]);
            }
            return;
        }

        // Clear dirty rect to transparent first
        for py in r.y0..r.y1 {
            let off = (py as usize) * stride + (r.x0 as usize) * 4;
            self.rgba[off..off + rw * 4].fill(0);
        }

        // Alpha-over composite each visible layer bottom -> top
        for layer in &self.layers {
            if !layer.visible || layer.opacity == 0 {
                continue;
            }
            let op = layer.opacity as u32;
            for py in r.y0..r.y1 {
                let row_off = (py as usize) * stride;
                for px in r.x0..r.x1 {
                    let i = row_off + (px as usize) * 4;
                    let sa_raw = layer.rgba[i + 3] as u32;
                    if sa_raw == 0 {
                        continue;
                    }
                    let sa = if op == 255 {
                        sa_raw
                    } else {
                        (sa_raw * op + 127) / 255
                    };
                    if sa == 0 {
                        continue;
                    }
                    if sa == 255 {
                        self.rgba[i] = layer.rgba[i];
                        self.rgba[i + 1] = layer.rgba[i + 1];
                        self.rgba[i + 2] = layer.rgba[i + 2];
                        self.rgba[i + 3] = 255;
                    } else {
                        let dst = [
                            self.rgba[i],
                            self.rgba[i + 1],
                            self.rgba[i + 2],
                            self.rgba[i + 3],
                        ];
                        let src = [layer.rgba[i], layer.rgba[i + 1], layer.rgba[i + 2], sa as u8];
                        let out = blend_over_rgba(dst, src);
                        self.rgba[i..i + 4].copy_from_slice(&out);
                    }
                }
            }
        }
    }

    pub fn recomposite_all(&mut self) {
        let w = self.w as i32;
        let h = self.h as i32;
        self.recomposite_rect(IRect::new(0, 0, w, h));
    }

    // -----------------------------------------------------------------------
    // Layer Management Operations (All Undoable!)
    // -----------------------------------------------------------------------

    pub fn set_active_layer(&mut self, idx: usize) {
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        if !self.layers.is_empty() {
            self.active_layer = idx.min(self.layers.len() - 1);
        }
    }

    pub fn add_layer(&mut self, custom_name: Option<String>) -> usize {
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        let name = custom_name.unwrap_or_else(|| format!("Layer {}", id - 1));
        let insert_at = (self.active_layer + 1).min(self.layers.len());
        let layer = Layer {
            id,
            name,
            rgba: vec![0u8; (self.w as usize) * (self.h as usize) * 4],
            visible: true,
            opacity: 255,
        };
        self.layers.insert(insert_at, layer);
        self.active_layer = insert_at;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Add layer".into(),
            before,
            after,
        });
        insert_at
    }

    /// Add a new layer above active containing `piece_rgba` placed at `(x, y)`.
    pub fn add_layer_from_rgba(
        &mut self,
        name: String,
        x: i32,
        y: i32,
        pw: u32,
        ph: u32,
        piece_rgba: &[u8],
    ) -> usize {
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        let insert_at = (self.active_layer + 1).min(self.layers.len());
        let mut buf = vec![0u8; (self.w as usize) * (self.h as usize) * 4];
        let cw = self.w as i32;
        let ch = self.h as i32;
        for ry in 0..ph as i32 {
            let dy = y + ry;
            if dy < 0 || dy >= ch {
                continue;
            }
            for rx in 0..pw as i32 {
                let dx = x + rx;
                if dx < 0 || dx >= cw {
                    continue;
                }
                let si = ((ry as usize) * (pw as usize) + (rx as usize)) * 4;
                let di = ((dy as usize) * (self.w as usize) + (dx as usize)) * 4;
                if si + 4 <= piece_rgba.len() {
                    buf[di..di + 4].copy_from_slice(&piece_rgba[si..si + 4]);
                }
            }
        }
        let layer = Layer {
            id,
            name,
            rgba: buf,
            visible: true,
            opacity: 255,
        };
        self.layers.insert(insert_at, layer);
        self.active_layer = insert_at;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Paste as layer".into(),
            before,
            after,
        });
        insert_at
    }

    pub fn delete_layer(&mut self, idx: usize) -> bool {
        if self.layers.len() <= 1 || idx >= self.layers.len() {
            return false;
        }
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        self.layers.remove(idx);
        if self.active_layer >= self.layers.len() {
            self.active_layer = self.layers.len() - 1;
        } else if self.active_layer > idx {
            self.active_layer -= 1;
        }
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Delete layer".into(),
            before,
            after,
        });
        true
    }

    pub fn duplicate_layer(&mut self, idx: usize) -> Option<usize> {
        if idx >= self.layers.len() {
            return None;
        }
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        let mut dup = self.layers[idx].clone();
        dup.id = id;
        dup.name = format!("{} copy", dup.name);
        let insert_at = idx + 1;
        self.layers.insert(insert_at, dup);
        self.active_layer = insert_at;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Duplicate layer".into(),
            before,
            after,
        });
        Some(insert_at)
    }

    pub fn move_layer_up(&mut self, idx: usize) -> bool {
        if idx + 1 >= self.layers.len() {
            return false;
        }
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        self.layers.swap(idx, idx + 1);
        if self.active_layer == idx {
            self.active_layer = idx + 1;
        } else if self.active_layer == idx + 1 {
            self.active_layer = idx;
        }
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Move layer up".into(),
            before,
            after,
        });
        true
    }

    pub fn move_layer_down(&mut self, idx: usize) -> bool {
        if idx == 0 || idx >= self.layers.len() {
            return false;
        }
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        self.layers.swap(idx, idx - 1);
        if self.active_layer == idx {
            self.active_layer = idx - 1;
        } else if self.active_layer == idx - 1 {
            self.active_layer = idx;
        }
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Move layer down".into(),
            before,
            after,
        });
        true
    }

    pub fn merge_down(&mut self, idx: usize) -> bool {
        if idx == 0 || idx >= self.layers.len() {
            return false;
        }
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        let top = self.layers.remove(idx);
        let bot = &mut self.layers[idx - 1];
        if top.visible && top.opacity > 0 {
            let op = top.opacity as u32;
            for (d, s) in bot.rgba.chunks_exact_mut(4).zip(top.rgba.chunks_exact(4)) {
                let sa = if op == 255 {
                    s[3]
                } else {
                    ((s[3] as u32 * op + 127) / 255) as u8
                };
                if sa == 0 {
                    continue;
                }
                let out = blend_over_rgba([d[0], d[1], d[2], d[3]], [s[0], s[1], s[2], sa]);
                d.copy_from_slice(&out);
            }
        }
        self.active_layer = idx - 1;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Merge down".into(),
            before,
            after,
        });
        true
    }

    pub fn flatten_layers(&mut self) -> bool {
        if self.layers.len() <= 1 {
            return false;
        }
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        self.recomposite_all();
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        self.layers = vec![Layer {
            id,
            name: "Background".into(),
            rgba: self.rgba.clone(),
            visible: true,
            opacity: 255,
        }];
        self.active_layer = 0;
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Flatten layers".into(),
            before,
            after,
        });
        true
    }

    pub fn toggle_layer_visible(&mut self, idx: usize) -> bool {
        if idx >= self.layers.len() {
            return false;
        }
        self.layers[idx].visible = !self.layers[idx].visible;
        self.modified = true;
        self.recomposite_all();
        true
    }

    pub fn set_layer_opacity(&mut self, idx: usize, opacity: u8) {
        if idx >= self.layers.len() || self.layers[idx].opacity == opacity {
            return;
        }
        self.layers[idx].opacity = opacity;
        self.modified = true;
        self.recomposite_all();
    }

    // -----------------------------------------------------------------------
    // Pixel & Rect Helpers (Active Layer vs Composited)
    // -----------------------------------------------------------------------

    /// Copy rect from the COMPOSITED image (used by selection copy).
    pub fn copy_rect(&self, rect: IRect) -> Vec<u8> {
        copy_rect_from_buf(&self.rgba, self.w, self.h, rect)
    }

    /// Copy rect from the ACTIVE layer (used by undo patches & lifting selections).
    pub fn copy_active_layer_rect(&self, rect: IRect) -> Vec<u8> {
        let idx = self.active_layer.min(self.layers.len().saturating_sub(1));
        copy_rect_from_buf(&self.layers[idx].rgba, self.w, self.h, rect)
    }

    fn write_layer_rect(&mut self, layer_idx: usize, rect: IRect, src: &[u8]) {
        if layer_idx >= self.layers.len() {
            return;
        }
        write_rect_to_buf(&mut self.layers[layer_idx].rgba, self.w, self.h, rect, src);
        self.recomposite_rect(rect);
    }

    pub fn push_undo(&mut self, entry: UndoEntry) {
        self.undo_stack.push(entry);
        if self.undo_stack.len() > MAX_UNDO_STEPS {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
        self.modified = true;
        self.untouched = false;
    }

    pub fn do_undo(&mut self) -> bool {
        if self.active_stroke.is_some() {
            self.cancel_stroke();
            return true;
        }
        let Some(entry) = self.undo_stack.pop() else {
            return false;
        };
        match &entry {
            UndoEntry::Patch {
                layer_idx,
                rect,
                before,
                ..
            } => {
                self.write_layer_rect(*layer_idx, *rect, before);
            }
            UndoEntry::FullStack { before, .. } => {
                self.restore_snapshot(before);
            }
        }
        self.redo_stack.push(entry);
        self.modified = true;
        true
    }

    pub fn do_redo(&mut self) -> bool {
        let Some(entry) = self.redo_stack.pop() else {
            return false;
        };
        match &entry {
            UndoEntry::Patch {
                layer_idx,
                rect,
                after,
                ..
            } => {
                self.write_layer_rect(*layer_idx, *rect, after);
            }
            UndoEntry::FullStack { after, .. } => {
                self.restore_snapshot(after);
            }
        }
        self.undo_stack.push(entry);
        self.modified = true;
        true
    }

    /// Read pixel from the COMPOSITED image.
    #[inline]
    pub fn get_rgba(&self, x: i32, y: i32) -> [u8; 4] {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h {
            return [255, 255, 255, 255];
        }
        let i = ((y as usize) * (self.w as usize) + (x as usize)) * 4;
        [self.rgba[i], self.rgba[i + 1], self.rgba[i + 2], self.rgba[i + 3]]
    }

    #[inline]
    pub fn get_rgb(&self, x: i32, y: i32) -> (u8, u8, u8) {
        let p = self.get_rgba(x, y);
        (p[0], p[1], p[2])
    }

    /// Read pixel from the ACTIVE layer.
    #[inline]
    pub fn get_layer_rgba(&self, x: i32, y: i32) -> [u8; 4] {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h {
            return [0, 0, 0, 0];
        }
        let layer = self.active_layer_ref();
        let i = ((y as usize) * (self.w as usize) + (x as usize)) * 4;
        [layer.rgba[i], layer.rgba[i + 1], layer.rgba[i + 2], layer.rgba[i + 3]]
    }

    /// Write pixel directly to the ACTIVE layer (caller must call `recomposite_rect`).
    #[inline]
    pub fn set_layer_rgba_raw(&mut self, x: i32, y: i32, c: [u8; 4]) {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h {
            return;
        }
        let idx = self.active_layer.min(self.layers.len().saturating_sub(1));
        let i = ((y as usize) * (self.w as usize) + (x as usize)) * 4;
        self.layers[idx].rgba[i..i + 4].copy_from_slice(&c);
    }

    /// Porter-Duff Source-Over blend onto the ACTIVE layer (caller must call `recomposite_rect`).
    #[inline]
    pub fn blend_layer_pixel_raw(&mut self, x: i32, y: i32, rgb: (u8, u8, u8), alpha: f32) {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h || alpha <= 0.001 {
            return;
        }
        let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
        if a == 0 {
            return;
        }
        let idx = self.active_layer.min(self.layers.len().saturating_sub(1));
        let i = ((y as usize) * (self.w as usize) + (x as usize)) * 4;
        let buf = &mut self.layers[idx].rgba;
        let dst = [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]];
        let out = blend_over_rgba(dst, [rgb.0, rgb.1, rgb.2, a]);
        buf[i..i + 4].copy_from_slice(&out);
    }

    // -----------------------------------------------------------------------
    // Continuous Freehand Strokes (Pencil / Brush / Highlighter / Eraser)
    // -----------------------------------------------------------------------

    pub fn begin_stroke(&mut self, tool: ToolKind, x: f32, y: f32, size: i32, color: (u8, u8, u8)) {
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let layer_idx = self.active_layer.min(self.layers.len().saturating_sub(1));
        // On upper transparent layers, Eraser erases to transparent so underlying layers show through;
        // on Background layer (index 0), Eraser paints white (classic Paint behavior).
        let erase_transparent = tool == ToolKind::Eraser && layer_idx > 0;
        let col = if tool == ToolKind::Eraser {
            (255, 255, 255)
        } else {
            color
        };
        let sz = size.max(1);
        let base_rgba = self.layers[layer_idx].rgba.clone();
        self.active_stroke = Some(ActiveStroke {
            name: tool.label().to_string(),
            layer_idx,
            tool,
            color: col,
            erase_transparent,
            size: sz,
            base_rgba,
            dirty: IRect::new(0, 0, 0, 0),
            start_pt: (x, y),
            last_pt: (x, y),
        });
        self.stroke_segment(x, y, x, y);
    }

    pub fn continue_stroke(&mut self, mut x: f32, mut y: f32, shift: bool) {
        let Some((sx, sy, lx, ly)) = self
            .active_stroke
            .as_ref()
            .map(|s| (s.start_pt.0, s.start_pt.1, s.last_pt.0, s.last_pt.1))
        else {
            return;
        };
        if shift {
            if (x - sx).abs() >= (y - sy).abs() {
                y = sy;
            } else {
                x = sx;
            }
        }
        self.stroke_segment(lx, ly, x, y);
        if let Some(ref mut st) = self.active_stroke {
            st.last_pt = (x, y);
        }
    }

    fn stroke_segment(&mut self, x0: f32, y0: f32, x1: f32, y1: f32) {
        let Some((layer_idx, tool, color, erase_transparent, size)) = self
            .active_stroke
            .as_ref()
            .map(|s| (s.layer_idx, s.tool, s.color, s.erase_transparent, s.size))
        else {
            return;
        };
        let r = (size as f32) * 0.5;
        let pad = (r + 2.0).ceil() as i32;
        let seg_rect = IRect::new(
            (x0.min(x1).floor() as i32) - pad,
            (y0.min(y1).floor() as i32) - pad,
            (x0.max(x1).ceil() as i32) + pad + 1,
            (y0.max(y1).ceil() as i32) + pad + 1,
        )
        .clamp(self.w as i32, self.h as i32);
        if seg_rect.is_empty() {
            return;
        }
        if let Some(ref mut st) = self.active_stroke {
            st.dirty = st.dirty.union(seg_rect);
        }

        match tool {
            ToolKind::Pencil | ToolKind::Eraser => {
                let fill = if erase_transparent {
                    [0, 0, 0, 0]
                } else {
                    [color.0, color.1, color.2, 255]
                };
                let dist = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
                let steps = dist.ceil().max(1.0) as i32;
                let half_lo = (size - 1) / 2;
                let half_hi = size - 1 - half_lo;
                for i in 0..=steps {
                    let t = i as f32 / steps as f32;
                    let cx = (x0 + (x1 - x0) * t).floor() as i32;
                    let cy = (y0 + (y1 - y0) * t).floor() as i32;
                    for py in (cy - half_lo)..=(cy + half_hi) {
                        for px in (cx - half_lo)..=(cx + half_hi) {
                            self.set_layer_rgba_raw(px, py, fill);
                        }
                    }
                }
            }
            ToolKind::Brush => {
                let dx = x1 - x0;
                let dy = y1 - y0;
                let len2 = dx * dx + dy * dy;
                for py in seg_rect.y0..seg_rect.y1 {
                    let fy = py as f32 + 0.5;
                    for px in seg_rect.x0..seg_rect.x1 {
                        let fx = px as f32 + 0.5;
                        let dist = if len2 < 1e-6 {
                            ((fx - x0).powi(2) + (fy - y0).powi(2)).sqrt()
                        } else {
                            let t = (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0);
                            let cx = x0 + t * dx;
                            let cy = y0 + t * dy;
                            ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt()
                        };
                        let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
                        if cov > 0.0 {
                            self.blend_layer_pixel_raw(px, py, color, cov);
                        }
                    }
                }
            }
            ToolKind::Highlighter => {
                let base_ptr = self.active_stroke.as_ref().map(|s| s.base_rgba.as_ptr());
                let Some(base_ptr) = base_ptr else { return };
                let dx = x1 - x0;
                let dy = y1 - y0;
                let len2 = dx * dx + dy * dy;
                let w_usize = self.w as usize;
                let lbuf = &mut self.layers[layer_idx].rgba;
                for py in seg_rect.y0..seg_rect.y1 {
                    let fy = py as f32 + 0.5;
                    for px in seg_rect.x0..seg_rect.x1 {
                        let fx = px as f32 + 0.5;
                        let dist = if len2 < 1e-6 {
                            (fx - x0).abs().max((fy - y0).abs())
                        } else {
                            let t = (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0);
                            let cx = x0 + t * dx;
                            let cy = y0 + t * dy;
                            ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt()
                        };
                        if dist <= r {
                            let idx = ((py as usize) * w_usize + (px as usize)) * 4;
                            // SAFETY: `base_rgba` has the exact same length as `lbuf`.
                            let (br, bg, bb, ba) = unsafe {
                                (
                                    *base_ptr.add(idx) as u32,
                                    *base_ptr.add(idx + 1) as u32,
                                    *base_ptr.add(idx + 2) as u32,
                                    *base_ptr.add(idx + 3),
                                )
                            };
                            if ba == 0 {
                                // Translucent highlight on transparent upper layer
                                lbuf[idx] = color.0;
                                lbuf[idx + 1] = color.1;
                                lbuf[idx + 2] = color.2;
                                lbuf[idx + 3] = 115;
                            } else {
                                lbuf[idx] = ((br * color.0 as u32 + 127) / 255) as u8;
                                lbuf[idx + 1] = ((bg * color.1 as u32 + 127) / 255) as u8;
                                lbuf[idx + 2] = ((bb * color.2 as u32 + 127) / 255) as u8;
                                lbuf[idx + 3] = ba;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        self.recomposite_rect(seg_rect);
    }

    pub fn commit_stroke(&mut self) {
        let Some(st) = self.active_stroke.take() else {
            return;
        };
        let rect = st.dirty.clamp(self.w as i32, self.h as i32);
        if rect.is_empty() || st.layer_idx >= self.layers.len() {
            return;
        }
        let before = copy_rect_from_buf(&st.base_rgba, self.w, self.h, rect);
        let after = copy_rect_from_buf(&self.layers[st.layer_idx].rgba, self.w, self.h, rect);
        self.push_undo(UndoEntry::Patch {
            name: st.name,
            layer_idx: st.layer_idx,
            rect,
            before,
            after,
        });
    }

    pub fn cancel_stroke(&mut self) {
        if let Some(st) = self.active_stroke.take() {
            if st.layer_idx < self.layers.len() {
                self.layers[st.layer_idx].rgba = st.base_rgba;
                self.recomposite_all();
            }
        }
    }

    // -----------------------------------------------------------------------
    // BFS Flood Fill with Channel Tolerance (Active Layer)
    // -----------------------------------------------------------------------

    pub fn flood_fill(&mut self, sx: i32, sy: i32, fill_rgb: (u8, u8, u8), tol_percent: i32) -> bool {
        if sx < 0 || sy < 0 || sx as u32 >= self.w || sy as u32 >= self.h {
            return false;
        }
        let orig = self.get_layer_rgba(sx, sy);
        let target = [fill_rgb.0, fill_rgb.1, fill_rgb.2, 255];
        let tol = ((tol_percent.clamp(0, 100) * 255 + 50) / 100) as i32;
        if tol == 0 && orig == target {
            return false;
        }
        let w = self.w as i32;
        let h = self.h as i32;
        let mut visited = vec![0u8; (w as usize) * (h as usize)];
        let mut mask_pts: Vec<(i32, i32)> = Vec::new();
        let mut q = VecDeque::new();
        q.push_back((sx, sy));
        visited[(sy as usize) * (w as usize) + (sx as usize)] = 1;

        let mut min_x = sx;
        let mut max_x = sx;
        let mut min_y = sy;
        let mut max_y = sy;

        while let Some((x, y)) = q.pop_front() {
            let p = self.get_layer_rgba(x, y);
            let diff = (p[0] as i32 - orig[0] as i32)
                .abs()
                .max((p[1] as i32 - orig[1] as i32).abs())
                .max((p[2] as i32 - orig[2] as i32).abs())
                .max((p[3] as i32 - orig[3] as i32).abs());
            if diff > tol {
                continue;
            }
            mask_pts.push((x, y));
            if x < min_x { min_x = x; }
            if x > max_x { max_x = x; }
            if y < min_y { min_y = y; }
            if y > max_y { max_y = y; }

            for (nx, ny) in [(x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)] {
                if nx >= 0 && ny >= 0 && nx < w && ny < h {
                    let idx = (ny as usize) * (w as usize) + (nx as usize);
                    if visited[idx] == 0 {
                        visited[idx] = 1;
                        q.push_back((nx, ny));
                    }
                }
            }
        }
        if mask_pts.is_empty() {
            return false;
        }
        let rect = IRect::new(min_x, min_y, max_x + 1, max_y + 1);
        let layer_idx = self.active_layer;
        let before = self.copy_active_layer_rect(rect);
        for (x, y) in mask_pts {
            self.set_layer_rgba_raw(x, y, target);
        }
        let after = self.copy_active_layer_rect(rect);
        if before == after {
            return false;
        }
        self.recomposite_rect(rect);
        self.push_undo(UndoEntry::Patch {
            name: "Fill".into(),
            layer_idx,
            rect,
            before,
            after,
        });
        true
    }

    // -----------------------------------------------------------------------
    // Shapes (Line, Arrow, Rect, Ellipse) with Outline / Fill / Both + AA
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn commit_shape(
        &mut self,
        tool: ToolKind,
        a: (f32, f32),
        b: (f32, f32),
        width: i32,
        c1: (u8, u8, u8),
        c2: (u8, u8, u8),
        mode: ShapeMode,
        smooth: bool,
    ) {
        if ((b.0 - a.0).abs() + (b.1 - a.1).abs()) < 1.0 {
            return;
        }
        let w = width.max(1) as f32;
        let margin = (w * 3.5 + 16.0).ceil() as i32;
        let rect = IRect::new(
            a.0.min(b.0).floor() as i32 - margin,
            a.1.min(b.1).floor() as i32 - margin,
            a.0.max(b.0).ceil() as i32 + margin + 1,
            a.1.max(b.1).ceil() as i32 + margin + 1,
        )
        .clamp(self.w as i32, self.h as i32);
        if rect.is_empty() {
            return;
        }
        let layer_idx = self.active_layer;
        let before = self.copy_active_layer_rect(rect);
        self.draw_shape_raw(tool, a, b, w, c1, c2, mode, smooth);
        let after = self.copy_active_layer_rect(rect);
        self.recomposite_rect(rect);
        self.push_undo(UndoEntry::Patch {
            name: tool.label().into(),
            layer_idx,
            rect,
            before,
            after,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_shape_raw(
        &mut self,
        tool: ToolKind,
        a: (f32, f32),
        b: (f32, f32),
        width: f32,
        c1: (u8, u8, u8),
        c2: (u8, u8, u8),
        mode: ShapeMode,
        smooth: bool,
    ) {
        match tool {
            ToolKind::Line => self.draw_line_raw(a.0, a.1, b.0, b.1, width, c1, smooth),
            ToolKind::Arrow => {
                let dx = b.0 - a.0;
                let dy = b.1 - a.1;
                let len = (dx * dx + dy * dy).sqrt();
                if len < 0.5 {
                    return;
                }
                let mut head = (width * 3.2).max(8.0);
                let mut half = (width * 1.9).max(4.0);
                if head > len * 0.9 {
                    let k = len * 0.9 / head;
                    head *= k;
                    half *= k;
                }
                let ux = dx / len;
                let uy = dy / len;
                let base = (b.0 - ux * head, b.1 - uy * head);
                let stem_end = (b.0 - ux * head * 0.8, b.1 - uy * head * 0.8);
                self.draw_line_raw(a.0, a.1, stem_end.0, stem_end.1, width, c1, smooth);
                let tri = [
                    b,
                    (base.0 - uy * half, base.1 + ux * half),
                    (base.0 + uy * half, base.1 - ux * half),
                ];
                self.fill_polygon_raw(&tri, c1, smooth);
            }
            ToolKind::Rect => {
                let x0 = a.0.min(b.0).floor() as i32;
                let y0 = a.1.min(b.1).floor() as i32;
                let x1 = a.0.max(b.0).ceil() as i32;
                let y1 = a.1.max(b.1).ceil() as i32;
                if mode == ShapeMode::Fill || mode == ShapeMode::Both {
                    let fc = if mode == ShapeMode::Fill { c1 } else { c2 };
                    for py in y0..=y1 {
                        for px in x0..=x1 {
                            self.set_layer_rgba_raw(px, py, [fc.0, fc.1, fc.2, 255]);
                        }
                    }
                }
                if mode == ShapeMode::Outline || mode == ShapeMode::Both {
                    let t = width.round().max(1.0) as i32;
                    let half_lo = (t - 1) / 2;
                    let half_hi = t - 1 - half_lo;
                    for py in (y0 - half_lo)..=(y0 + half_hi) {
                        for px in (x0 - half_lo)..=(x1 + half_hi) {
                            self.set_layer_rgba_raw(px, py, [c1.0, c1.1, c1.2, 255]);
                        }
                    }
                    for py in (y1 - half_lo)..=(y1 + half_hi) {
                        for px in (x0 - half_lo)..=(x1 + half_hi) {
                            self.set_layer_rgba_raw(px, py, [c1.0, c1.1, c1.2, 255]);
                        }
                    }
                    for py in (y0 - half_lo)..=(y1 + half_hi) {
                        for px in (x0 - half_lo)..=(x0 + half_hi) {
                            self.set_layer_rgba_raw(px, py, [c1.0, c1.1, c1.2, 255]);
                        }
                        for px in (x1 - half_lo)..=(x1 + half_hi) {
                            self.set_layer_rgba_raw(px, py, [c1.0, c1.1, c1.2, 255]);
                        }
                    }
                }
            }
            ToolKind::Ellipse => {
                let x0 = a.0.min(b.0);
                let y0 = a.1.min(b.1);
                let x1 = a.0.max(b.0);
                let y1 = a.1.max(b.1);
                let cx = (x0 + x1) * 0.5;
                let cy = (y0 + y1) * 0.5;
                let rx = ((x1 - x0) * 0.5).max(0.5);
                let ry = ((y1 - y0) * 0.5).max(0.5);
                let half_w = width * 0.5;
                let pad = (half_w + 2.0).ceil() as i32;
                let ix0 = (x0.floor() as i32 - pad).max(0);
                let iy0 = (y0.floor() as i32 - pad).max(0);
                let ix1 = (x1.ceil() as i32 + pad).min(self.w as i32 - 1);
                let iy1 = (y1.ceil() as i32 + pad).min(self.h as i32 - 1);
                for py in iy0..=iy1 {
                    let dy = py as f32 + 0.5 - cy;
                    for px in ix0..=ix1 {
                        let dx = px as f32 + 0.5 - cx;
                        let nx = dx / rx;
                        let ny = dy / ry;
                        let k0 = (nx * nx + ny * ny).sqrt();
                        let gx = dx / (rx * rx);
                        let gy = dy / (ry * ry);
                        let grad = (gx * gx + gy * gy).sqrt().max(1e-5);
                        let sd = if k0 < 1e-5 {
                            -rx.min(ry)
                        } else {
                            k0 * (k0 - 1.0) / grad
                        };
                        if mode == ShapeMode::Fill || mode == ShapeMode::Both {
                            let fc = if mode == ShapeMode::Fill { c1 } else { c2 };
                            let cov = if smooth { (0.5 - sd).clamp(0.0, 1.0) } else if sd <= 0.0 { 1.0 } else { 0.0 };
                            if cov > 0.0 {
                                self.blend_layer_pixel_raw(px, py, fc, cov);
                            }
                        }
                        if mode == ShapeMode::Outline || mode == ShapeMode::Both {
                            let edge_d = sd.abs() - half_w;
                            let cov = if smooth { (0.5 - edge_d).clamp(0.0, 1.0) } else if edge_d <= 0.0 { 1.0 } else { 0.0 };
                            if cov > 0.0 {
                                self.blend_layer_pixel_raw(px, py, c1, cov);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn draw_line_raw(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, c: (u8, u8, u8), smooth: bool) {
        let r = (width * 0.5).max(0.5);
        let pad = (r + 2.0).ceil() as i32;
        let ix0 = (x0.min(x1).floor() as i32 - pad).max(0);
        let iy0 = (y0.min(y1).floor() as i32 - pad).max(0);
        let ix1 = (x0.max(x1).ceil() as i32 + pad).min(self.w as i32 - 1);
        let iy1 = (y0.max(y1).ceil() as i32 + pad).min(self.h as i32 - 1);
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len2 = dx * dx + dy * dy;
        for py in iy0..=iy1 {
            let fy = py as f32 + 0.5;
            for px in ix0..=ix1 {
                let fx = px as f32 + 0.5;
                let dist = if len2 < 1e-6 {
                    ((fx - x0).powi(2) + (fy - y0).powi(2)).sqrt()
                } else {
                    let t = (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0);
                    let cx = x0 + t * dx;
                    let cy = y0 + t * dy;
                    ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt()
                };
                let cov = if smooth { (r + 0.5 - dist).clamp(0.0, 1.0) } else if dist <= r { 1.0 } else { 0.0 };
                if cov > 0.0 {
                    self.blend_layer_pixel_raw(px, py, c, cov);
                }
            }
        }
    }

    fn fill_polygon_raw(&mut self, pts: &[(f32, f32)], c: (u8, u8, u8), smooth: bool) {
        if pts.len() < 3 {
            return;
        }
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &(x, y) in pts {
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        let x0 = (min_x.floor() as i32).max(0);
        let x1 = (max_x.ceil() as i32).min(self.w as i32 - 1);
        let y0 = (min_y.floor() as i32).max(0);
        let y1 = (max_y.ceil() as i32).min(self.h as i32 - 1);
        let n = pts.len();
        let subs: &[f32] = if smooth { &[0.125, 0.375, 0.625, 0.875] } else { &[0.5] };
        let denom = (subs.len() * subs.len()) as f32;
        for py in y0..=y1 {
            for px in x0..=x1 {
                let mut hits = 0u32;
                for &sy in subs {
                    let fy = py as f32 + sy;
                    for &sx in subs {
                        let fx = px as f32 + sx;
                        let mut inside = false;
                        let mut j = n - 1;
                        for i in 0..n {
                            let (xi, yi) = pts[i];
                            let (xj, yj) = pts[j];
                            if ((yi > fy) != (yj > fy))
                                && (fx < (xj - xi) * (fy - yi) / (yj - yi + 1e-12) + xi)
                            {
                                inside = !inside;
                            }
                            j = i;
                        }
                        if inside {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    self.blend_layer_pixel_raw(px, py, c, hits as f32 / denom);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Text Commit (renders via `TextEngine` cleanly onto opaque OR transparent layer)
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn commit_text(
        &mut self,
        engine: &mut TextEngine,
        x: i32,
        y: i32,
        text_str: &str,
        size_px: i32,
        bold: bool,
        smooth: bool,
        opaque_bg: bool,
        fg: (u8, u8, u8),
        bg: (u8, u8, u8),
    ) {
        if text_str.trim().is_empty() {
            return;
        }
        let prev_mode = engine.mode();
        engine.set_mode(if smooth { TextMode::Smooth } else { TextMode::HardPixel });
        let role = if bold { FontRole::UiBold } else { FontRole::UiRegular };
        let px = (size_px.max(4)) as f32;
        let (asc, _desc, lh) = engine.line_metrics(px, 1.0, role);
        let lines: Vec<&str> = text_str.split('\n').collect();
        let mut max_w = 16i32;
        for ln in &lines {
            let tw = engine.measure_width(ln, px, 1.0, role);
            max_w = max_w.max(tw);
        }
        let pad = (px * 0.15).ceil().max(2.0) as i32;
        let total_w = max_w + pad * 2;
        let total_h = (lh * lines.len() as i32).max(lh) + pad;
        let rect = IRect::new(x - 2, y - 2, x + total_w + 4, y + total_h + 4).clamp(self.w as i32, self.h as i32);
        if rect.is_empty() {
            engine.set_mode(prev_mode);
            return;
        }
        let layer_idx = self.active_layer;
        let before = self.copy_active_layer_rect(rect);

        // Render white glyphs on black scratch buffer to extract exact alpha mask (works on transparent layers!)
        let pw = rect.width() as u32;
        let ph = rect.height() as u32;
        let mut mask_bgra = vec![0u8; (pw as usize) * (ph as usize) * 4];
        let mut baseline = (y - rect.y0) + asc;
        for ln in &lines {
            if !ln.is_empty() {
                engine.draw_line_bgra(
                    &mut mask_bgra,
                    pw,
                    ph,
                    x - rect.x0,
                    baseline,
                    pw as i32,
                    ln,
                    px,
                    1.0,
                    role,
                    (255, 255, 255),
                );
            }
            baseline += lh;
        }
        engine.set_mode(prev_mode);

        for row in 0..ph as i32 {
            let py = rect.y0 + row;
            for col in 0..pw as i32 {
                let px_i = rect.x0 + col;
                if opaque_bg && px_i >= x && px_i < x + total_w && py >= y && py < y + total_h {
                    self.set_layer_rgba_raw(px_i, py, [bg.0, bg.1, bg.2, 255]);
                }
                let si = ((row as usize) * (pw as usize) + (col as usize)) * 4;
                let cov = mask_bgra[si].max(mask_bgra[si + 1]).max(mask_bgra[si + 2]);
                if cov > 0 {
                    self.blend_layer_pixel_raw(px_i, py, fg, cov as f32 / 255.0);
                }
            }
        }
        let after = self.copy_active_layer_rect(rect);
        self.recomposite_rect(rect);
        self.push_undo(UndoEntry::Patch {
            name: "Text".into(),
            layer_idx,
            rect,
            before,
            after,
        });
    }

    // -----------------------------------------------------------------------
    // Blur & Pixelate Region Effects (Active Layer)
    // -----------------------------------------------------------------------

    pub fn apply_blur(&mut self, rect: IRect, radius: i32) {
        let r = rect.clamp(self.w as i32, self.h as i32);
        if r.is_empty() {
            return;
        }
        let rad = radius.clamp(1, 64);
        let layer_idx = self.active_layer;
        let before = self.copy_active_layer_rect(r);
        let rw = r.width() as usize;
        let rh = r.height() as usize;
        let mut buf = before.clone();
        let mut tmp = vec![0u8; buf.len()];
        for _ in 0..2 {
            for y in 0..rh {
                let row = y * rw;
                for x in 0..rw {
                    let x0 = (x as i32 - rad).max(0) as usize;
                    let x1 = (x as i32 + rad).min(rw as i32 - 1) as usize;
                    let mut sr = 0u32;
                    let mut sg = 0u32;
                    let mut sb = 0u32;
                    let mut sa = 0u32;
                    let cnt = (x1 - x0 + 1) as u32;
                    for sx in x0..=x1 {
                        let i = (row + sx) * 4;
                        sr += buf[i] as u32;
                        sg += buf[i + 1] as u32;
                        sb += buf[i + 2] as u32;
                        sa += buf[i + 3] as u32;
                    }
                    let o = (row + x) * 4;
                    tmp[o] = (sr / cnt) as u8;
                    tmp[o + 1] = (sg / cnt) as u8;
                    tmp[o + 2] = (sb / cnt) as u8;
                    tmp[o + 3] = (sa / cnt) as u8;
                }
            }
            for y in 0..rh {
                let y0 = (y as i32 - rad).max(0) as usize;
                let y1 = (y as i32 + rad).min(rh as i32 - 1) as usize;
                let cnt = (y1 - y0 + 1) as u32;
                for x in 0..rw {
                    let mut sr = 0u32;
                    let mut sg = 0u32;
                    let mut sb = 0u32;
                    let mut sa = 0u32;
                    for sy in y0..=y1 {
                        let i = (sy * rw + x) * 4;
                        sr += tmp[i] as u32;
                        sg += tmp[i + 1] as u32;
                        sb += tmp[i + 2] as u32;
                        sa += tmp[i + 3] as u32;
                    }
                    let o = (y * rw + x) * 4;
                    buf[o] = (sr / cnt) as u8;
                    buf[o + 1] = (sg / cnt) as u8;
                    buf[o + 2] = (sb / cnt) as u8;
                    buf[o + 3] = (sa / cnt) as u8;
                }
            }
        }
        self.write_layer_rect(layer_idx, r, &buf);
        self.push_undo(UndoEntry::Patch {
            name: "Blur".into(),
            layer_idx,
            rect: r,
            before,
            after: buf,
        });
    }

    pub fn apply_pixelate(&mut self, rect: IRect, block: i32) {
        let r = rect.clamp(self.w as i32, self.h as i32);
        if r.is_empty() {
            return;
        }
        let b = block.clamp(2, 200);
        let layer_idx = self.active_layer;
        let before = self.copy_active_layer_rect(r);
        let mut after = before.clone();
        let rw = r.width();
        let rh = r.height();
        let gx0 = (r.x0 / b) * b;
        let gy0 = (r.y0 / b) * b;
        let mut by = gy0;
        while by < r.y1 {
            let mut bx = gx0;
            while bx < r.x1 {
                let lx0 = (bx - r.x0).max(0);
                let ly0 = (by - r.y0).max(0);
                let lx1 = (bx + b - r.x0).min(rw);
                let ly1 = (by + b - r.y0).min(rh);
                if lx1 > lx0 && ly1 > ly0 {
                    let mut sr = 0u64;
                    let mut sg = 0u64;
                    let mut sb = 0u64;
                    let mut sa = 0u64;
                    let mut cnt = 0u64;
                    for py in ly0..ly1 {
                        for px in lx0..lx1 {
                            let i = ((py as usize) * (rw as usize) + (px as usize)) * 4;
                            sr += after[i] as u64;
                            sg += after[i + 1] as u64;
                            sb += after[i + 2] as u64;
                            sa += after[i + 3] as u64;
                            cnt += 1;
                        }
                    }
                    let avg = [
                        (sr / cnt) as u8,
                        (sg / cnt) as u8,
                        (sb / cnt) as u8,
                        (sa / cnt) as u8,
                    ];
                    for py in ly0..ly1 {
                        for px in lx0..lx1 {
                            let i = ((py as usize) * (rw as usize) + (px as usize)) * 4;
                            after[i..i + 4].copy_from_slice(&avg);
                        }
                    }
                }
                bx += b;
            }
            by += b;
        }
        self.write_layer_rect(layer_idx, r, &after);
        self.push_undo(UndoEntry::Patch {
            name: "Pixelate".into(),
            layer_idx,
            rect: r,
            before,
            after,
        });
    }

    // -----------------------------------------------------------------------
    // Whole-Image Operations (All Layers: Crop, Rotate, Flip, Resize, Canvas Size)
    // -----------------------------------------------------------------------

    pub fn crop(&mut self, rect: IRect) -> bool {
        let r = rect.clamp(self.w as i32, self.h as i32);
        if r.is_empty() || (r.x0 == 0 && r.y0 == 0 && r.x1 == self.w as i32 && r.y1 == self.h as i32) {
            return false;
        }
        let before = self.snapshot();
        let nw = r.width() as u32;
        let nh = r.height() as u32;
        let old_w = self.w;
        let old_h = self.h;
        for layer in &mut self.layers {
            layer.rgba = copy_rect_from_buf(&layer.rgba, old_w, old_h, r);
        }
        self.w = nw;
        self.h = nh;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Crop".into(),
            before,
            after,
        });
        true
    }

    /// Find tight content bounding box by trimming near-uniform outer borders (auto-crop).
    pub fn trim_bounds(&self, tol_percent: i32) -> Option<IRect> {
        trim_bounds_rgba(&self.rgba, self.w, self.h, tol_percent)
    }

    pub fn rotate(&mut self, deg: i32) {
        let d = deg.rem_euclid(360);
        if d == 0 {
            return;
        }
        let (w, h) = (self.w as usize, self.h as usize);
        let (nw, nh, name) = match d {
            90 => (h, w, "Rotate right"),
            270 => (h, w, "Rotate left"),
            180 => (w, h, "Rotate 180°"),
            _ => return,
        };
        let before = self.snapshot();
        for layer in &mut self.layers {
            let mut out = vec![0u8; nw * nh * 4];
            for y in 0..h {
                for x in 0..w {
                    let (nx, ny) = match d {
                        90 => (h - 1 - y, x),
                        270 => (y, w - 1 - x),
                        180 => (w - 1 - x, h - 1 - y),
                        _ => (x, y),
                    };
                    let si = (y * w + x) * 4;
                    let di = (ny * nw + nx) * 4;
                    out[di..di + 4].copy_from_slice(&layer.rgba[si..si + 4]);
                }
            }
            layer.rgba = out;
        }
        self.w = nw as u32;
        self.h = nh as u32;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: name.into(),
            before,
            after,
        });
    }

    pub fn flip(&mut self, horizontal: bool) {
        let (w, h) = (self.w as usize, self.h as usize);
        let before = self.snapshot();
        for layer in &mut self.layers {
            let mut out = vec![0u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    let (nx, ny) = if horizontal { (w - 1 - x, y) } else { (x, h - 1 - y) };
                    let si = (y * w + x) * 4;
                    let di = (ny * w + nx) * 4;
                    out[di..di + 4].copy_from_slice(&layer.rgba[si..si + 4]);
                }
            }
            layer.rgba = out;
        }
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: if horizontal { "Flip horizontal" } else { "Flip vertical" }.into(),
            before,
            after,
        });
    }

    pub fn invert(&mut self) {
        let before = self.snapshot();
        let idx = self.active_layer.min(self.layers.len().saturating_sub(1));
        for px in self.layers[idx].rgba.chunks_exact_mut(4) {
            if px[3] > 0 {
                px[0] = 255 - px[0];
                px[1] = 255 - px[1];
                px[2] = 255 - px[2];
            }
        }
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Invert colours".into(),
            before,
            after,
        });
    }

    pub fn resize_canvas(&mut self, new_w: u32, new_h: u32, fill: (u8, u8, u8)) {
        self.resize_canvas_anchored(new_w, new_h, 0, 0, fill, false);
    }

    pub fn resize_canvas_anchored(
        &mut self,
        new_w: u32,
        new_h: u32,
        ax: u8,
        ay: u8,
        fill: (u8, u8, u8),
        transparent: bool,
    ) {
        let nw = new_w.clamp(1, 16000);
        let nh = new_h.clamp(1, 16000);
        if nw == self.w && nh == self.h {
            return;
        }
        let before = self.snapshot();
        let old_w = self.w as i32;
        let old_h = self.h as i32;
        let nw_i = nw as i32;
        let nh_i = nh as i32;
        let dx = match ax.min(2) {
            0 => 0,
            1 => (nw_i - old_w) / 2,
            _ => nw_i - old_w,
        };
        let dy = match ay.min(2) {
            0 => 0,
            1 => (nh_i - old_h) / 2,
            _ => nh_i - old_h,
        };
        for (idx, layer) in self.layers.iter_mut().enumerate() {
            let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
            if idx == 0 && !transparent {
                for px in out.chunks_exact_mut(4) {
                    px[0] = fill.0;
                    px[1] = fill.1;
                    px[2] = fill.2;
                    px[3] = 255;
                }
            }
            let src_y0 = (-dy).max(0).min(old_h);
            let src_y1 = (nh_i - dy).max(0).min(old_h);
            let src_x0 = (-dx).max(0).min(old_w);
            let src_x1 = (nw_i - dx).max(0).min(old_w);
            if src_x1 > src_x0 && src_y1 > src_y0 {
                let copy_w = (src_x1 - src_x0) as usize;
                for sy in src_y0..src_y1 {
                    let dst_y = (sy + dy) as usize;
                    let dst_x = (src_x0 + dx) as usize;
                    let si = ((sy as usize) * (old_w as usize) + (src_x0 as usize)) * 4;
                    let di = (dst_y * (nw as usize) + dst_x) * 4;
                    out[di..di + copy_w * 4].copy_from_slice(&layer.rgba[si..si + copy_w * 4]);
                }
            }
            layer.rgba = out;
        }
        self.w = nw;
        self.h = nh;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Canvas size".into(),
            before,
            after,
        });
    }

    #[allow(dead_code)]
    pub fn resize_image(&mut self, new_w: u32, new_h: u32) {
        self.resize_image_ex(new_w, new_h, true, 0, 0, (255, 255, 255));
    }

    pub fn resize_image_ex(
        &mut self,
        new_w: u32,
        new_h: u32,
        smooth: bool,
        skew_h_deg: i32,
        skew_v_deg: i32,
        bg: (u8, u8, u8),
    ) {
        let nw = new_w.clamp(1, 16000);
        let nh = new_h.clamp(1, 16000);
        let kh = skew_h_deg.clamp(-89, 89);
        let kv = skew_v_deg.clamp(-89, 89);
        if nw == self.w && nh == self.h && kh == 0 && kv == 0 {
            return;
        }
        let before = self.snapshot();
        let old_w = self.w;
        let old_h = self.h;
        let filter = if smooth {
            image::imageops::FilterType::CatmullRom
        } else {
            image::imageops::FilterType::Nearest
        };

        let mut final_w = nw;
        let mut final_h = nh;
        for (idx, layer) in self.layers.iter_mut().enumerate() {
            let mut buf = if nw != old_w || nh != old_h {
                if let Some(im) = image::RgbaImage::from_raw(old_w, old_h, layer.rgba.clone()) {
                    image::imageops::resize(&im, nw, nh, filter).into_raw()
                } else {
                    layer.rgba.clone()
                }
            } else {
                layer.rgba.clone()
            };
            if kh != 0 || kv != 0 {
                let fill = if idx == 0 { [bg.0, bg.1, bg.2, 255] } else { [0, 0, 0, 0] };
                let (sw, sh, skewed) = skew_rgba(&buf, nw, nh, kh, kv, smooth, fill);
                buf = skewed;
                final_w = sw;
                final_h = sh;
            }
            layer.rgba = buf;
        }
        self.w = final_w;
        self.h = final_h;
        self.recomposite_all();
        let after = self.snapshot();
        let label = if kh != 0 || kv != 0 { "Resize and skew" } else { "Resize" };
        self.push_undo(UndoEntry::FullStack {
            name: label.into(),
            before,
            after,
        });
    }

    /// Clear `rect` on the active layer (Background: `fill`, upper layers: transparent).
    /// When `mask` is given (one entry per pixel of `rect`, row-major) only the masked
    /// pixels are cleared (free-form selections).
    pub fn clear_rect_masked(&mut self, rect: IRect, mask: Option<&[bool]>, fill: [u8; 4], label: &str) {
        let r = rect.clamp(self.w as i32, self.h as i32);
        if r.is_empty() {
            return;
        }
        let layer_idx = self.active_layer;
        let actual_fill = if layer_idx > 0 { [0, 0, 0, 0] } else { fill };
        let before = self.copy_active_layer_rect(r);
        for py in r.y0..r.y1 {
            for px in r.x0..r.x1 {
                if mask.is_some_and(|m| !mask_at(m, rect, px, py)) {
                    continue;
                }
                self.set_layer_rgba_raw(px, py, actual_fill);
            }
        }
        let after = self.copy_active_layer_rect(r);
        self.recomposite_rect(r);
        self.push_undo(UndoEntry::Patch {
            name: label.into(),
            layer_idx,
            rect: r,
            before,
            after,
        });
    }

    pub fn stamp_floating(&mut self, fp: &FloatingPiece) {
        for ry in 0..fp.h as i32 {
            let dy = fp.y + ry;
            if dy < 0 || dy >= self.h as i32 {
                continue;
            }
            for rx in 0..fp.w as i32 {
                let dx = fp.x + rx;
                if dx < 0 || dx >= self.w as i32 {
                    continue;
                }
                let si = ((ry as usize) * (fp.w as usize) + (rx as usize)) * 4;
                let a = fp.rgba[si + 3];
                if a == 0 {
                    continue;
                }
                if a == 255 {
                    self.set_layer_rgba_raw(dx, dy, [fp.rgba[si], fp.rgba[si + 1], fp.rgba[si + 2], 255]);
                } else {
                    self.blend_layer_pixel_raw(
                        dx,
                        dy,
                        (fp.rgba[si], fp.rgba[si + 1], fp.rgba[si + 2]),
                        a as f32 / 255.0,
                    );
                }
            }
        }
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: fp.label.clone(),
            before: fp.before_snapshot.clone(),
            after,
        });
    }

    // -----------------------------------------------------------------------
    // Atomic File Load / Save (PNG, JPEG, BMP, WebP, GIF, ICO)
    // -----------------------------------------------------------------------

    pub fn load_file(&mut self, path: &Path) -> Result<(), String> {
        let dyn_img = image::open(path).map_err(|e| format!("Could not open {}: {e}", path.display()))?;
        let rgba_im = dyn_img.to_rgba8();
        self.w = rgba_im.width().max(1);
        self.h = rgba_im.height().max(1);
        let raw = rgba_im.into_raw();
        self.rgba = raw.clone();
        self.layers = vec![Layer {
            id: 1,
            name: "Background".into(),
            rgba: raw,
            visible: true,
            opacity: 255,
        }];
        self.active_layer = 0;
        self.next_layer_id = 2;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.modified = false;
        self.untouched = false;
        self.path = Some(path.to_path_buf());
        self.file_size = fs::metadata(path).ok().map(|m| m.len());
        self.active_stroke = None;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn save_file(&mut self, path: &Path) -> Result<u64, String> {
        self.save_file_with_quality(path, 92, 90)
    }

    pub fn save_file_with_quality(&mut self, path: &Path, jpeg_q: u8, webp_q: u8) -> Result<u64, String> {
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        // Guarantee fresh flattened composite of all visible layers
        self.recomposite_all();
        let im = image::RgbaImage::from_raw(self.w, self.h, self.rgba.clone())
            .ok_or_else(|| "invalid canvas buffer".to_string())?;
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("png")
            .to_ascii_lowercase();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        if ext == "jpg" || ext == "jpeg" {
            let mut rgb = Vec::with_capacity((self.w as usize) * (self.h as usize) * 3);
            for px in self.rgba.chunks_exact(4) {
                let a = px[3] as u32;
                let inv = 255 - a;
                rgb.push(((px[0] as u32 * a + 255 * inv + 127) / 255) as u8);
                rgb.push(((px[1] as u32 * a + 255 * inv + 127) / 255) as u8);
                rgb.push(((px[2] as u32 * a + 255 * inv + 127) / 255) as u8);
            }
            let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut f, jpeg_q.clamp(1, 100));
            enc.encode(&rgb, self.w, self.h, image::ExtendedColorType::Rgb8)
                .map_err(|e| e.to_string())?;
        } else if ext == "bmp" {
            im.save_with_format(&tmp, image::ImageFormat::Bmp)
                .map_err(|e| e.to_string())?;
        } else if ext == "webp" {
            let mut encoded_via_cwebp = false;
            if webp_q < 100 {
                let tmp_png = tmp.with_extension("png");
                if im.save_with_format(&tmp_png, image::ImageFormat::Png).is_ok() {
                    if let Ok(st) = Command::new("cwebp")
                        .args(["-quiet", "-q", &webp_q.clamp(1, 100).to_string()])
                        .arg(&tmp_png)
                        .arg("-o")
                        .arg(&tmp)
                        .status()
                    {
                        if st.success() {
                            encoded_via_cwebp = true;
                        }
                    }
                    let _ = fs::remove_file(&tmp_png);
                }
            }
            if !encoded_via_cwebp {
                im.save_with_format(&tmp, image::ImageFormat::WebP)
                    .map_err(|e| e.to_string())?;
            }
        } else {
            im.save_with_format(&tmp, image::ImageFormat::Png)
                .map_err(|e| e.to_string())?;
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            e.to_string()
        })?;
        let sz = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        self.path = Some(path.to_path_buf());
        self.file_size = Some(sz);
        self.modified = false;
        Ok(sz)
    }

    pub fn encode_png_bytes(&self) -> Result<Vec<u8>, String> {
        let mut buf = Vec::new();
        let im = image::RgbaImage::from_raw(self.w, self.h, self.rgba.clone())
            .ok_or_else(|| "invalid buffer".to_string())?;
        let mut cursor = std::io::Cursor::new(&mut buf);
        im.write_to(&mut cursor, image::ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        Ok(buf)
    }
}

/// Compute output dimensions for an affine shear `(deg_h, deg_v)` on a `w × h` image.
pub fn skewed_dimensions(w: u32, h: u32, deg_h: i32, deg_v: i32) -> (u32, u32) {
    if deg_h == 0 && deg_v == 0 {
        return (w, h);
    }
    let shx = (deg_h as f64).to_radians().tan();
    let shy = (deg_v as f64).to_radians().tan();
    let corners = [(0.0, 0.0), (w as f64, 0.0), (0.0, h as f64), (w as f64, h as f64)];
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        let nx = x + shx * y;
        let ny = shy * x + y;
        min_x = min_x.min(nx);
        max_x = max_x.max(nx);
        min_y = min_y.min(ny);
        max_y = max_y.max(ny);
    }
    let out_w = (max_x - min_x).ceil().clamp(1.0, 16000.0) as u32;
    let out_h = (max_y - min_y).ceil().clamp(1.0, 16000.0) as u32;
    (out_w, out_h)
}

fn skew_rgba(
    src: &[u8],
    w: u32,
    h: u32,
    deg_h: i32,
    deg_v: i32,
    smooth: bool,
    fill: [u8; 4],
) -> (u32, u32, Vec<u8>) {
    let shx = (deg_h as f64).to_radians().tan();
    let shy = (deg_v as f64).to_radians().tan();
    let det = 1.0 - shx * shy;
    if det.abs() < 1e-6 {
        return (w, h, src.to_vec());
    }
    let corners = [(0.0, 0.0), (w as f64, 0.0), (0.0, h as f64), (w as f64, h as f64)];
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        let nx = x + shx * y;
        let ny = shy * x + y;
        min_x = min_x.min(nx);
        max_x = max_x.max(nx);
        min_y = min_y.min(ny);
        max_y = max_y.max(ny);
    }
    let out_w = (max_x - min_x).ceil().clamp(1.0, 16000.0) as u32;
    let out_h = (max_y - min_y).ceil().clamp(1.0, 16000.0) as u32;
    let mut out = vec![0u8; (out_w as usize) * (out_h as usize) * 4];
    for px in out.chunks_exact_mut(4) {
        px.copy_from_slice(&fill);
    }
    let wf = w as f64;
    let hf = h as f64;
    let wi = w as i32;
    let hi = h as i32;
    let sample = |ix: i32, iy: i32| -> [u8; 4] {
        if ix < 0 || iy < 0 || ix >= wi || iy >= hi {
            return fill;
        }
        let off = ((iy as usize) * (w as usize) + (ix as usize)) * 4;
        [src[off], src[off + 1], src[off + 2], src[off + 3]]
    };

    for dy in 0..out_h {
        let ty = dy as f64 + 0.5 + min_y;
        for dx in 0..out_w {
            let tx = dx as f64 + 0.5 + min_x;
            let sx = (tx - shx * ty) / det - 0.5;
            let sy = (ty - shy * tx) / det - 0.5;
            if sx < -0.5 || sy < -0.5 || sx >= wf - 0.5 || sy >= hf - 0.5 {
                continue;
            }
            let px = if smooth {
                let x0 = sx.floor() as i32;
                let y0 = sy.floor() as i32;
                let fx = (sx - x0 as f64).clamp(0.0, 1.0);
                let fy = (sy - y0 as f64).clamp(0.0, 1.0);
                let c00 = sample(x0, y0);
                let c10 = sample(x0 + 1, y0);
                let c01 = sample(x0, y0 + 1);
                let c11 = sample(x0 + 1, y0 + 1);
                let mut res = [0u8; 4];
                for k in 0..4 {
                    let top = c00[k] as f64 * (1.0 - fx) + c10[k] as f64 * fx;
                    let bot = c01[k] as f64 * (1.0 - fx) + c11[k] as f64 * fx;
                    res[k] = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
                }
                res
            } else {
                sample(sx.round() as i32, sy.round() as i32)
            };
            let di = ((dy as usize) * (out_w as usize) + (dx as usize)) * 4;
            out[di..di + 4].copy_from_slice(&px);
        }
    }
    (out_w, out_h, out)
}

fn copy_rect_from_buf(src: &[u8], w: u32, h: u32, rect: IRect) -> Vec<u8> {
    let r = rect.clamp(w as i32, h as i32);
    if r.is_empty() {
        return Vec::new();
    }
    let rw = r.width() as usize;
    let rh = r.height() as usize;
    let mut out = vec![0u8; rw * rh * 4];
    let stride = w as usize * 4;
    for row in 0..rh {
        let src_off = ((r.y0 as usize) + row) * stride + (r.x0 as usize) * 4;
        let dst_off = row * rw * 4;
        out[dst_off..dst_off + rw * 4].copy_from_slice(&src[src_off..src_off + rw * 4]);
    }
    out
}

fn write_rect_to_buf(dst: &mut [u8], w: u32, h: u32, rect: IRect, src: &[u8]) {
    let r = rect.clamp(w as i32, h as i32);
    if r.is_empty() {
        return;
    }
    let rw = r.width() as usize;
    let rh = r.height() as usize;
    if src.len() < rw * rh * 4 {
        return;
    }
    let stride = w as usize * 4;
    for row in 0..rh {
        let dst_off = ((r.y0 as usize) + row) * stride + (r.x0 as usize) * 4;
        let src_off = row * rw * 4;
        dst[dst_off..dst_off + rw * 4].copy_from_slice(&src[src_off..src_off + rw * 4]);
    }
}

/// Read an image (PNG/BMP/etc.) from the X11 clipboard via `xclip` (if present).
pub fn read_clipboard_image() -> Option<(u32, u32, Vec<u8>)> {
    let out = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "image/png", "-o"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    let img = image::load_from_memory(&out.stdout).ok()?.to_rgba8();
    Some((img.width(), img.height(), img.into_raw()))
}

/// Write PNG bytes to the X11 clipboard via `xclip`.
pub fn write_clipboard_png(png_bytes: &[u8]) -> bool {
    let Ok(mut child) = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "image/png", "-i"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(png_bytes);
    }
    let _ = child.wait();
    true
}

pub fn human_bytes(n: u64) -> String {
    if n < 1024 {
        format!("{n} bytes")
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else if n < 1024 * 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GB", n as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

pub fn constrain_45(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let step = std::f32::consts::FRAC_PI_4;
    let ang = (dy.atan2(dx) / step).round() * step;
    let len = (dx * dx + dy * dy).sqrt();
    (a.0 + (ang.cos() * len).round(), a.1 + (ang.sin() * len).round())
}

pub fn constrain_square(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let s = dx.abs().max(dy.abs());
    let sx = if dx < 0.0 { -s } else { s };
    let sy = if dy < 0.0 { -s } else { s };
    (a.0 + sx, a.1 + sy)
}
