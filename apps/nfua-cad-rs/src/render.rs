//! Pixel-perfect 200% HiDPI CPU renderer matching `nfua_cad/page.py` 1:1.
//!
//! Supports both:
//! - Full-surface rendering onto `ShmSurface` (`--standalone --shot` / `SHOT`)
//! - Ultra-fast `< 5 ms` zero-flicker **tiled MIT-SHM rendering** (`TileCanvas`) for the
//!   4K fullscreen Ctrl+Alt+Del page, touching only the active UI bounding tiles (~1–3 MB
//!   instead of 33 MB of solid background pixels!).

use nfua_common_rs::i18n;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;
use x11rb::connection::Connection;
use x11rb::protocol::shm;
use x11rb::protocol::xproto::{
    ChangeGCAux, ChangeWindowAttributesAux, ConnectionExt, ImageFormat, Rectangle, Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::hang::row_detail;
use crate::model::{Item, Model};

pub const FOOTER: &str =
    "Screen frozen? Ctrl+Alt+F3 opens a text console, or use SSH from the other PC.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn tuple(self) -> (u8, u8, u8) {
        (self.r, self.g, self.b)
    }

    /// Blend `self` over opaque background `bg` (for text colors that use alpha in Qt).
    pub fn over(self, bg: (u8, u8, u8)) -> (u8, u8, u8) {
        if self.a == 255 {
            return (self.r, self.g, self.b);
        }
        let a = self.a as u32;
        let inv = 255 - a;
        (
            ((self.r as u32 * a + bg.0 as u32 * inv + 127) / 255) as u8,
            ((self.g as u32 * a + bg.1 as u32 * inv + 127) / 255) as u8,
            ((self.b as u32 * a + bg.2 as u32 * inv + 127) / 255) as u8,
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CadLook {
    pub bg: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub dim: Rgba,
    pub hover: Rgba,
    pub disabled: Rgba,
    pub panel: Rgba,
    pub panel_border: Rgba,
    pub warn_bg: Rgba,
    pub warn_text: (u8, u8, u8),
    pub warn_icon: (u8, u8, u8),
    pub menu: (u8, u8, u8),
    pub menu_hover: (u8, u8, u8),
    pub menu_border: (u8, u8, u8),
    pub menu_text: (u8, u8, u8),
    pub banner: (u8, u8, u8),
    pub banner_text: (u8, u8, u8),
    pub banner_border: (u8, u8, u8),
    pub light: bool,
    /// Solid action tile / button face, its 1 px border, and the `[Key]` badge colours.
    pub tile: (u8, u8, u8),
    pub tile_bdr: (u8, u8, u8),
    pub key_bg: (u8, u8, u8),
    pub key_bdr: (u8, u8, u8),
}

/// Strict 90-degree 3x3 emblem colours (8 cyan + 1 gold centre).
pub const LOGO_OUTER: (u8, u8, u8) = (0x29, 0xb6, 0xf6);
pub const LOGO_CENTER: (u8, u8, u8) = (0xf5, 0xc5, 0x18);
pub const HEADER_TITLE: &str = "NFUA OS";
pub const HEADER_SUB: &str = "Security Screen";
pub const HEADER_HINT: &str = "Press a key or click";

/// Action colour family; the exact shade per theme comes from [`tint`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tint {
    Cyan,
    Indigo,
    Amber,
    Green,
    Violet,
    Crimson,
    Neutral,
}

/// Colour family of an item by id: session actions cool, restarts amber, kills crimson.
pub fn tint_for(id: &str) -> Tint {
    match id {
        "lock" => Tint::Cyan,
        "switch" => Tint::Indigo,
        "signout" => Tint::Amber,
        "password" => Tint::Violet,
        "taskmgr" => Tint::Green,
        "ts:display" => Tint::Indigo,
        "pick" | "power" => Tint::Crimson,
        "troubleshoot" => Tint::Amber,
        "confirm:end" | "confirm:signout" => Tint::Amber,
        "confirm:force" | "confirm:game" | "confirm:shutdown" | "confirm:restart" => Tint::Crimson,
        _ if id.starts_with("ts:") => Tint::Amber,
        _ if id.starts_with("end:") => Tint::Amber,
        _ if id.starts_with("force:") || id.starts_with("game:") => Tint::Crimson,
        _ => Tint::Neutral,
    }
}

/// Theme shade of `t`, kept at >= 3:1 contrast on the tile face.
pub fn tint(c: &CadLook, t: Tint) -> (u8, u8, u8) {
    let raw = match (t, c.light) {
        (Tint::Cyan, false) => LOGO_OUTER,
        (Tint::Cyan, true) => (0, 122, 184),
        (Tint::Indigo, false) => (140, 150, 255),
        (Tint::Indigo, true) => (79, 70, 229),
        (Tint::Amber, false) => (245, 166, 35),
        (Tint::Amber, true) => (176, 96, 0),
        (Tint::Green, false) => (92, 214, 120),
        (Tint::Green, true) => (16, 124, 16),
        (Tint::Violet, false) => (186, 140, 255),
        (Tint::Violet, true) => (126, 58, 200),
        (Tint::Crimson, false) => (240, 72, 88),
        (Tint::Crimson, true) => (200, 30, 48),
        (Tint::Neutral, _) => c.dim.over(c.tile),
    };
    theme::ensure_visible_on_bg(raw, c.tile, 3.0)
}

pub fn mix(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let m = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round().clamp(0.0, 255.0) as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

pub fn parse_hex(hex: &str) -> (u8, u8, u8) {
    let h = hex.trim().trim_start_matches('#');
    if h.len() == 6 && h.is_ascii() {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&h[0..2], 16),
            u8::from_str_radix(&h[2..4], 16),
            u8::from_str_radix(&h[4..6], 16),
        ) {
            return (r, g, b);
        }
    }
    (0, 120, 215)
}

pub fn page_bg(accent_hex: &str) -> (u8, u8, u8) {
    if accent_hex.trim().eq_ignore_ascii_case("#0078d7") {
        return (0, 99, 177); // #0063b1
    }
    let (r, g, b) = parse_hex(accent_hex);
    (
        ((r as f32) * 0.82).round() as u8,
        ((g as f32) * 0.82).round() as u8,
        ((b as f32) * 0.82).round() as u8,
    )
}

pub fn look(light: bool, accent_hex: &str) -> CadLook {
    if light {
        CadLook {
            bg: (242, 242, 242),
            text: (0, 0, 0),
            dim: Rgba::rgb(76, 76, 76),
            hover: Rgba::new(0, 0, 0, 20),
            disabled: Rgba::rgb(154, 154, 154),
            panel: Rgba::rgb(255, 255, 255),
            panel_border: Rgba::rgb(196, 196, 196),
            warn_bg: Rgba::rgb(255, 244, 206),
            warn_text: (0, 0, 0),
            warn_icon: (157, 93, 0),
            menu: (242, 242, 242),
            menu_hover: (218, 218, 218),
            menu_border: (196, 196, 196),
            menu_text: (0, 0, 0),
            banner: (242, 242, 242),
            banner_text: (0, 0, 0),
            banner_border: (196, 196, 196),
            light: true,
            tile: (255, 255, 255),
            tile_bdr: (200, 200, 200),
            key_bg: (240, 240, 240),
            key_bdr: (186, 186, 186),
        }
    } else {
        // Near-black esport page with a faint tint of the accent page colour.
        let bg = mix(page_bg(accent_hex), (16, 16, 18), 0.86);
        let ink = theme::contrast_ink(bg);
        CadLook {
            bg,
            text: ink,
            dim: Rgba::new(ink.0, ink.1, ink.2, 190),
            hover: Rgba::new(ink.0, ink.1, ink.2, 30),
            disabled: Rgba::new(ink.0, ink.1, ink.2, 110),
            panel: Rgba::new(ink.0, ink.1, ink.2, 12),
            panel_border: Rgba::new(ink.0, ink.1, ink.2, 40),
            warn_bg: Rgba::new(245, 166, 35, 30),
            warn_text: (255, 241, 168),
            warn_icon: (255, 208, 74),
            menu: (43, 43, 43),
            menu_hover: (65, 65, 65),
            menu_border: (63, 63, 63),
            menu_text: (255, 255, 255),
            banner: (43, 43, 43),
            banner_text: (255, 255, 255),
            banner_border: (63, 63, 63),
            light: false,
            tile: mix(bg, (255, 255, 255), 0.09),
            tile_bdr: mix(bg, (255, 255, 255), 0.22),
            key_bg: mix(bg, (0, 0, 0), 0.25),
            key_bdr: mix(bg, (255, 255, 255), 0.34),
        }
    }
}

pub fn rgb_to_pixel(rgb: (u8, u8, u8)) -> u32 {
    ((rgb.0 as u32) << 16) | ((rgb.1 as u32) << 8) | (rgb.2 as u32)
}

// ---------------------------------------------------------------------------
// Canvas view with origin offset (works over BOTH TileShm and ShmSurface!)
// ---------------------------------------------------------------------------

struct CanvasView<'a> {
    buf: &'a mut [u8],
    w: i32,
    h: i32,
    ox: i32,
    oy: i32,
}

impl<'a> CanvasView<'a> {
    fn new(buf: &'a mut [u8], w: i32, h: i32, ox: i32, oy: i32) -> Self {
        Self { buf, w, h, ox, oy }
    }

    fn clear(&mut self, rgb: (u8, u8, u8)) {
        let len = ((self.w.max(0) as usize) * (self.h.max(0) as usize) * 4).min(self.buf.len());
        if len < 4 {
            return;
        }
        let pat = [rgb.2, rgb.1, rgb.0, 255u8];
        self.buf[0..4].copy_from_slice(&pat);
        let mut filled = 4usize;
        while filled < len {
            let take = filled.min(len - filled);
            self.buf.copy_within(0..take, filled);
            filled += take;
        }
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: (u8, u8, u8)) {
        let lx = x - self.ox;
        let ly = y - self.oy;
        let x0 = lx.max(0).min(self.w);
        let y0 = ly.max(0).min(self.h);
        let x1 = (lx + w).max(0).min(self.w);
        let y1 = (ly + h).max(0).min(self.h);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let pat = [rgb.2, rgb.1, rgb.0, 255u8];
        let stride = self.w as usize;
        let row_bytes = (x1 - x0) as usize * 4;
        let first_off = ((y0 as usize) * stride + x0 as usize) * 4;
        if first_off + row_bytes > self.buf.len() {
            return;
        }
        self.buf[first_off..first_off + 4].copy_from_slice(&pat);
        let mut filled = 4usize;
        while filled < row_bytes {
            let take = filled.min(row_bytes - filled);
            self.buf
                .copy_within(first_off..first_off + take, first_off + filled);
            filled += take;
        }
        for py in (y0 + 1)..y1 {
            let dst_off = ((py as usize) * stride + x0 as usize) * 4;
            if dst_off + row_bytes <= self.buf.len() {
                self.buf
                    .copy_within(first_off..first_off + row_bytes, dst_off);
            }
        }
    }

    fn blend_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: (u8, u8, u8), alpha: u8) {
        if alpha == 0 {
            return;
        }
        if alpha == 255 {
            self.fill_rect(x, y, w, h, rgb);
            return;
        }
        let lx = x - self.ox;
        let ly = y - self.oy;
        let x0 = lx.max(0).min(self.w);
        let y0 = ly.max(0).min(self.h);
        let x1 = (lx + w).max(0).min(self.w);
        let y1 = (ly + h).max(0).min(self.h);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let au = alpha as u32;
        let inv = 255 - au;
        let sb = rgb.2 as u32 * au;
        let sg = rgb.1 as u32 * au;
        let sr = rgb.0 as u32 * au;
        let stride = self.w as usize;
        for py in y0..y1 {
            let row_off = (py as usize) * stride;
            for px in x0..x1 {
                let off = (row_off + px as usize) * 4;
                if off + 3 < self.buf.len() {
                    self.buf[off] = ((sb + self.buf[off] as u32 * inv + 127) / 255) as u8;
                    self.buf[off + 1] =
                        ((sg + self.buf[off + 1] as u32 * inv + 127) / 255) as u8;
                    self.buf[off + 2] =
                        ((sr + self.buf[off + 2] as u32 * inv + 127) / 255) as u8;
                    self.buf[off + 3] = 255;
                }
            }
        }
    }

    fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, thickness: i32, rgb: (u8, u8, u8)) {
        let t = thickness.max(1);
        self.fill_rect(x, y, w, t, rgb);
        self.fill_rect(x, y + h - t, w, t, rgb);
        self.fill_rect(x, y, t, h, rgb);
        self.fill_rect(x + w - t, y, t, h, rgb);
    }

    fn blend_pixel(&mut self, x: i32, y: i32, rgb: (u8, u8, u8), alpha: u8) {
        let lx = x - self.ox;
        let ly = y - self.oy;
        if lx < 0 || ly < 0 || lx >= self.w || ly >= self.h || alpha == 0 {
            return;
        }
        let off = ((ly as usize) * (self.w as usize) + lx as usize) * 4;
        if off + 3 >= self.buf.len() {
            return;
        }
        if alpha == 255 {
            self.buf[off] = rgb.2;
            self.buf[off + 1] = rgb.1;
            self.buf[off + 2] = rgb.0;
            self.buf[off + 3] = 255;
        } else {
            let a = alpha as u32;
            let inv = 255 - a;
            self.buf[off] = ((rgb.2 as u32 * a + self.buf[off] as u32 * inv + 127) / 255) as u8;
            self.buf[off + 1] =
                ((rgb.1 as u32 * a + self.buf[off + 1] as u32 * inv + 127) / 255) as u8;
            self.buf[off + 2] =
                ((rgb.0 as u32 * a + self.buf[off + 2] as u32 * inv + 127) / 255) as u8;
            self.buf[off + 3] = 255;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &mut self,
        eng: &mut TextEngine,
        origin_x: i32,
        baseline_y: i32,
        clip_max_x: i32,
        text: &str,
        logical_px: f32,
        scale: f32,
        role: FontRole,
        color_rgb: (u8, u8, u8),
    ) {
        let lx = origin_x - self.ox;
        let ly = baseline_y - self.oy;
        let lclip = clip_max_x - self.ox;
        if lclip <= 0 || lx >= self.w || ly < -64 || ly > self.h + 128 {
            return;
        }
        eng.draw_line_bgra(
            self.buf,
            self.w.max(0) as u32,
            self.h.max(0) as u32,
            lx,
            ly,
            lclip.min(self.w),
            text,
            logical_px,
            scale,
            role,
            color_rgb,
        );
    }

    fn intersects(&self, r: (i32, i32, i32, i32)) -> bool {
        r.0 < self.ox + self.w
            && r.0 + r.2 > self.ox
            && r.1 < self.oy + self.h
            && r.1 + r.3 > self.oy
    }
}

// ---------------------------------------------------------------------------
// Compact MIT-SHM Tile Blitter (sub-5ms SHOW, < 6MB peak tile, 0B hidden!)
// ---------------------------------------------------------------------------

struct ShmSegBacking {
    ptr: *mut u8,
    cap: usize,
    seg: u32,
}

pub struct TileBlitter {
    shm_ok: bool,
    shm: Option<ShmSegBacking>,
    fallback: Vec<u8>,
    last_bg: Option<(u8, u8, u8)>,
    last_tiles: Vec<(i32, i32, i32, i32)>,
}

impl TileBlitter {
    pub fn new(conn: &RustConnection) -> Self {
        let shm_ok = shm::query_version(conn)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        Self {
            shm_ok,
            shm: None,
            fallback: Vec::new(),
            last_bg: None,
            last_tiles: Vec::new(),
        }
    }

    pub fn release(&mut self, conn: &RustConnection) {
        if let Some(b) = self.shm.take() {
            let _ = shm::detach(conn, b.seg);
            let _ = conn.flush();
            unsafe {
                libc::shmdt(b.ptr.cast());
            }
        }
        if !self.fallback.is_empty() {
            self.fallback = Vec::new();
        }
        self.last_bg = None;
        self.last_tiles.clear();
    }

    fn ensure_cap(&mut self, conn: &RustConnection, need: usize) {
        if need == 0 {
            return;
        }
        if self.shm_ok {
            if self.shm.as_ref().is_some_and(|b| b.cap >= need) {
                return;
            }
            if let Some(old) = self.shm.take() {
                let _ = shm::detach(conn, old.seg);
                unsafe {
                    libc::shmdt(old.ptr.cast());
                }
            }
            // Round up slightly so slight band changes don't reallocate
            let alloc_len = need.next_multiple_of(65_536);
            let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, alloc_len, libc::IPC_CREAT | 0o600) };
            if shmid >= 0 {
                let ptr = unsafe { libc::shmat(shmid, std::ptr::null(), 0) };
                unsafe {
                    libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
                }
                if ptr != usize::MAX as *mut libc::c_void && !ptr.is_null() {
                    if let Ok(seg) = conn.generate_id() {
                        if shm::attach(conn, seg, shmid as u32, false).is_ok() {
                            self.shm = Some(ShmSegBacking {
                                ptr: ptr.cast::<u8>(),
                                cap: alloc_len,
                                seg,
                            });
                            return;
                        }
                    }
                    unsafe {
                        libc::shmdt(ptr);
                    }
                }
            }
            self.shm_ok = false;
        }
        if self.fallback.len() < need {
            self.fallback.resize(need, 0);
        }
    }

    fn slice_mut(&mut self, len: usize) -> &mut [u8] {
        if let Some(ref b) = self.shm {
            let n = len.min(b.cap);
            unsafe { std::slice::from_raw_parts_mut(b.ptr, n) }
        } else {
            let n = len.min(self.fallback.len());
            &mut self.fallback[..n]
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn blit_tile(
        &self,
        conn: &RustConnection,
        win: Window,
        gc: u32,
        depth: u8,
        dx: i32,
        dy: i32,
        w: i32,
        h: i32,
    ) {
        if w <= 0 || h <= 0 {
            return;
        }
        if let Some(ref b) = self.shm {
            let _ = shm::put_image(
                conn,
                win,
                gc,
                w as u16,
                h as u16,
                0,
                0,
                w as u16,
                h as u16,
                dx as i16,
                dy as i16,
                depth,
                ImageFormat::Z_PIXMAP.into(),
                false,
                b.seg,
                0,
            );
            // Sync before reusing the single SHM segment for the next tile!
            let _ = conn.sync();
        } else {
            let row_bytes = (w as usize) * 4;
            let max_chunk_rows = (196_608 / row_bytes.max(1)).max(1);
            let mut y = 0usize;
            let hu = h as usize;
            while y < hu {
                let rows = max_chunk_rows.min(hu - y);
                let start = y * row_bytes;
                let end = (y + rows) * row_bytes;
                if end <= self.fallback.len() {
                    let _ = conn.put_image(
                        ImageFormat::Z_PIXMAP,
                        win,
                        gc,
                        w as u16,
                        rows as u16,
                        dx as i16,
                        (dy + y as i32) as i16,
                        0,
                        depth,
                        &self.fallback[start..end],
                    );
                }
                y += rows;
            }
            let _ = conn.flush();
        }
    }

    /// Compute the compact UI tile rectangles covering every drawn element on `m`.
    fn compute_tiles(m: &Model, pointer: Option<(i32, i32)>) -> Vec<(i32, i32, i32, i32)> {
        let mut tiles: Vec<(i32, i32, i32, i32)> = Vec::new();
        let (mx, my, mw, mh) = m.mon;
        let clamp = |(x, y, w, h): (i32, i32, i32, i32)| -> Option<(i32, i32, i32, i32)> {
            let x0 = x.max(0).min(m.w);
            let y0 = y.max(0).min(m.h);
            let x1 = (x + w).max(0).min(m.w);
            let y1 = (y + h).max(0).min(m.h);
            if x1 > x0 && y1 > y0 {
                Some((x0, y0, x1 - x0, y1 - y0))
            } else {
                None
            }
        };

        // 0. Header: emblem + title on the left, key hint on the right.
        if let Some((hx, hy, hw, hh)) = m.header_rect() {
            if let Some(r) = clamp((hx, hy - 2, m.px(680).min(hw), hh + 4)) {
                tiles.push(r);
            }
            let rw = m.px(440).min(hw);
            if let Some(r) = clamp((hx + hw - rw, hy - 2, rw, hh + 4)) {
                tiles.push(r);
            }
        }

        if m.page == "confirm" && m.confirm.is_some() {
            let cw = m.px(920).min(mw);
            let ch = m.px(320).min(mh);
            if let Some(r) = clamp((mx + (mw - cw) / 2, my + mh / 2 - m.px(176), cw, ch)) {
                tiles.push(r);
            }
        } else {
            // 1. Top panel OR checking banner
            if let Some(pr) = m.panel_rect() {
                if let Some(r) = clamp((pr.0 - 2, pr.1 - 2, pr.2 + 4, pr.3 + 4)) {
                    tiles.push(r);
                }
            } else if m.page == "main" && ((m.checking_n > 0 && !m.checking) || (m.checking && m.raw()))
            {
                let tw = m.px(980).min(mw);
                if let Some(r) = clamp((mx + (mw - tw) / 2, my + m.px(86), tw, m.px(40))) {
                    tiles.push(r);
                }
            }

            // 2. Center link column (plus Troubleshoot title if on troubleshoot page)
            let items = m.layout();
            let mut l_x0 = i32::MAX;
            let mut l_y0 = i32::MAX;
            let mut l_x1 = i32::MIN;
            let mut l_y1 = i32::MIN;
            for it in &items {
                if it.kind == "link" {
                    l_x0 = l_x0.min(it.rect.0);
                    l_y0 = l_y0.min(it.rect.1);
                    l_x1 = l_x1.max(it.rect.0 + it.rect.2);
                    l_y1 = l_y1.max(it.rect.1 + it.rect.3);
                }
            }
            if l_x0 < l_x1 {
                if m.page == "troubleshoot" {
                    l_y0 -= m.px(64);
                    l_x1 = l_x1.max(l_x0 + m.px(600));
                }
                if let Some(r) = clamp((l_x0 - 4, l_y0 - 4, l_x1 - l_x0 + 8, l_y1 - l_y0 + 8)) {
                    tiles.push(r);
                }
            }

            // 3. Raw warning box
            if let Some(wr) = m.warning_rect() {
                if let Some(r) = clamp((wr.0 - 2, wr.1 - 2, wr.2 + 4, wr.3 + 4)) {
                    tiles.push(r);
                }
            }

            // 4. Cancel button
            if let Some(cancel) = items.iter().find(|it| it.id == "cancel") {
                if let Some(r) = clamp((
                    cancel.rect.0 - 4,
                    cancel.rect.1 - 4,
                    cancel.rect.2 + 8,
                    cancel.rect.3 + 8,
                )) {
                    tiles.push(r);
                }
            }

            // 5. Bottom-left Troubleshoot corner
            if let Some(ts) = items.iter().find(|it| it.kind == "corner") {
                if let Some(r) = clamp((ts.rect.0 - 4, ts.rect.1 - 4, ts.rect.2 + 8, ts.rect.3 + 8)) {
                    tiles.push(r);
                }
            }

            // 6. Bottom-right Power icon (plus open Power menu if visible)
            if let Some(pw) = items.iter().find(|it| it.kind == "icon") {
                let mut rx0 = pw.rect.0 - m.px(34);
                let mut ry0 = pw.rect.1 - 4;
                let mut rx1 = pw.rect.0 + pw.rect.2 + 4;
                let mut ry1 = pw.rect.1 + pw.rect.3 + 4;
                if let Some(mr) = m.power_menu_rect() {
                    rx0 = rx0.min(mr.0 - 4);
                    ry0 = ry0.min(mr.1 - 4);
                    rx1 = rx1.max(mr.0 + mr.2 + 4);
                    ry1 = ry1.max(mr.1 + mr.3 + 4);
                }
                if let Some(r) = clamp((rx0, ry0, rx1 - rx0, ry1 - ry0)) {
                    tiles.push(r);
                }
            }
        }

        // 7. Status line
        if !m.status.is_empty() {
            let sr = m.status_rect();
            let sw = m.px(1100).min(sr.2);
            if let Some(r) = clamp((mx + (mw - sw) / 2, sr.1 - 4, sw, sr.3 + 8)) {
                tiles.push(r);
            }
        }

        // 8. Footer limits line
        if m.footer && matches!(m.page, "main" | "troubleshoot") {
            let fw = m.px(1100).min(mw);
            if let Some(r) = clamp((mx + (mw - fw) / 2, my + mh - m.px(34), fw, m.px(28))) {
                tiles.push(r);
            }
        }

        // 9. Software pointer cursor in raw_ptr mode
        if m.raw_ptr {
            if let Some((px, py)) = pointer {
                let pw = m.px(18).max(16);
                let ph = m.px(26).max(24);
                if let Some(r) = clamp((px - 4, py - 4, pw + 8, ph + 8)) {
                    tiles.push(r);
                }
            }
        }

        tiles
    }

    /// Paint & present the fullscreen page using compact MIT-SHM tiles!
    /// - `initial_map == true`: sets `background_pixel` BEFORE `map_window`, maps `win`, then blits tiles!
    /// - `full_bg_clear == true` (Expose or theme switch): fills full background then blits tiles.
    /// - Normal updates (hover / focus / row arrival): clears ONLY stale tiles from previous frame, then blits active tiles atomically (ZERO flicker!).
    #[allow(clippy::too_many_arguments)]
    pub fn present_page(
        &mut self,
        conn: &RustConnection,
        win: Window,
        gc: u32,
        depth: u8,
        text: &mut Option<TextEngine>,
        m: &Model,
        c: &CadLook,
        pointer: Option<(i32, i32)>,
        initial_map: bool,
        full_bg_clear: bool,
    ) {
        let bg_pix = rgb_to_pixel(c.bg);
        let bg_changed = self.last_bg != Some(c.bg);
        if initial_map || bg_changed {
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().background_pixel(bg_pix),
            );
            let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(bg_pix));
            self.last_bg = Some(c.bg);
        }

        let tiles = Self::compute_tiles(m, pointer);

        if initial_map {
            let _ = conn.map_window(win);
        } else if full_bg_clear || bg_changed {
            let _ = conn.poly_fill_rectangle(
                win,
                gc,
                &[Rectangle {
                    x: 0,
                    y: 0,
                    width: m.w.max(0) as u16,
                    height: m.h.max(0) as u16,
                }],
            );
        } else {
            // Erase ONLY old tile areas that are not completely covered by a new tile
            let mut clear_rects: Vec<Rectangle> = Vec::new();
            for &old in &self.last_tiles {
                let covered = tiles.iter().any(|&nt| {
                    nt.0 <= old.0
                        && nt.1 <= old.1
                        && nt.0 + nt.2 >= old.0 + old.2
                        && nt.1 + nt.3 >= old.1 + old.3
                });
                if !covered {
                    clear_rects.push(Rectangle {
                        x: old.0 as i16,
                        y: old.1 as i16,
                        width: old.2.max(0) as u16,
                        height: old.3.max(0) as u16,
                    });
                }
            }
            if !clear_rects.is_empty() {
                let _ = conn.poly_fill_rectangle(win, gc, &clear_rects);
            }
        }

        let max_bytes = tiles
            .iter()
            .map(|&(_, _, w, h)| (w.max(0) as usize) * (h.max(0) as usize) * 4)
            .max()
            .unwrap_or(0);
        self.ensure_cap(conn, max_bytes);

        let items = m.layout();
        for &(tx, ty, tw, th) in &tiles {
            let bytes = (tw.max(0) as usize) * (th.max(0) as usize) * 4;
            if bytes == 0 {
                continue;
            }
            {
                let slice = self.slice_mut(bytes);
                let mut cv = CanvasView::new(slice, tw, th, tx, ty);
                render_page_into(&mut cv, text, m, c, &items, pointer);
            }
            self.blit_tile(conn, win, gc, depth, tx, ty, tw, th);
        }

        self.last_tiles = tiles;
        let _ = conn.flush();
    }
}

impl Drop for TileBlitter {
    fn drop(&mut self) {
        if let Some(b) = self.shm.take() {
            unsafe {
                libc::shmdt(b.ptr.cast());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Shared drawing primitives (exact 1:1 with nfua_cad/page.py)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Align {
    Left,
    Center,
    Right,
}

#[allow(clippy::too_many_arguments)]
fn draw_text_rect(
    cv: &mut CanvasView<'_>,
    text: &mut Option<TextEngine>,
    rect: (i32, i32, i32, i32),
    align: Align,
    s: &str,
    rgb: (u8, u8, u8),
    size: f32,
    bold: bool,
    scale: f32,
) {
    if !cv.intersects(rect) || s.is_empty() {
        return;
    }
    let Some(eng) = text.as_mut() else {
        return;
    };
    let role = if bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let (x, y, w, h) = rect;
    let (asc, desc, _lh) = eng.line_metrics(size, scale, role);
    let glyph_h = asc + desc;
    let by = y + (h - glyph_h) / 2 + asc;
    let tx = match align {
        Align::Left => x,
        Align::Center => {
            let tw = eng.measure_width(s, size, scale, role);
            x + (w - tw) / 2
        }
        Align::Right => {
            let tw = eng.measure_width(s, size, scale, role);
            x + w - tw
        }
    };
    cv.draw_text(eng, tx, by, x + w, s, size, scale, role, rgb);
}

#[allow(clippy::too_many_arguments)]
fn draw_text_rect_fit(
    cv: &mut CanvasView<'_>,
    text: &mut Option<TextEngine>,
    rect: (i32, i32, i32, i32),
    align: Align,
    s: &str,
    rgb: (u8, u8, u8),
    size: f32,
    bold: bool,
    scale: f32,
) {
    if !cv.intersects(rect) || s.is_empty() {
        return;
    }
    let Some(eng) = text.as_mut() else {
        return;
    };
    let role = if bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let w = rect.2.max(1);
    let mut chosen = size;
    for cand in [size, (size - 1.5).max(9.5), (size - 3.0).max(9.5), (size - 4.5).max(9.5)] {
        chosen = cand;
        if eng.measure_width(s, cand, scale, role) <= w {
            break;
        }
    }
    let fitted = if eng.measure_width(s, chosen, scale, role) > w {
        eng.elide_right(s, w, chosen, scale, role)
    } else {
        s.to_string()
    };
    draw_text_rect(cv, text, rect, align, &fitted, rgb, chosen, bold, scale);
}

fn fill_rgba(cv: &mut CanvasView<'_>, rect: (i32, i32, i32, i32), col: Rgba) {
    cv.blend_rect(rect.0, rect.1, rect.2, rect.3, col.tuple(), col.a);
}

fn stroke_rgba(cv: &mut CanvasView<'_>, rect: (i32, i32, i32, i32), width: i32, col: Rgba) {
    let t = width.max(1);
    let (x, y, w, h) = rect;
    cv.blend_rect(x, y, w, t, col.tuple(), col.a);
    cv.blend_rect(x, y + h - t, w, t, col.tuple(), col.a);
    cv.blend_rect(x, y + t, t, (h - 2 * t).max(0), col.tuple(), col.a);
    cv.blend_rect(x + w - t, y + t, t, (h - 2 * t).max(0), col.tuple(), col.a);
}

fn focused(m: &Model, it: &Item) -> bool {
    m.focus_visible && m.focus == it.id
}

fn fill_polygon(cv: &mut CanvasView<'_>, pts: &[(f32, f32)], rgb: (u8, u8, u8)) {
    if pts.len() < 3 {
        return;
    }
    let mut min_y = f32::MAX;
    let mut max_y = f32::MIN;
    for &(_, y) in pts {
        if y < min_y {
            min_y = y;
        }
        if y > max_y {
            max_y = y;
        }
    }
    let y0 = (min_y.floor() as i32).max(cv.oy);
    let y1 = (max_y.ceil() as i32).min(cv.oy + cv.h - 1);
    let mut xs: Vec<f32> = Vec::with_capacity(pts.len());
    for py in y0..=y1 {
        let sy = py as f32 + 0.5;
        xs.clear();
        let n = pts.len();
        for i in 0..n {
            let (x1, y1_) = pts[i];
            let (x2, y2_) = pts[(i + 1) % n];
            if (y1_ <= sy && y2_ > sy) || (y2_ <= sy && y1_ > sy) {
                let t = (sy - y1_) / (y2_ - y1_);
                xs.push(x1 + t * (x2 - x1));
            }
        }
        xs.sort_by(|a, b| a.total_cmp(b));
        for pair in xs.as_chunks::<2>().0 {
            let xa = (pair[0].floor() as i32).max(cv.ox);
            let xb = (pair[1].ceil() as i32).min(cv.ox + cv.w - 1);
            for px in xa..=xb {
                cv.blend_pixel(px, py, rgb, 255);
            }
        }
    }
}

fn draw_line(cv: &mut CanvasView<'_>, p0: (f32, f32), p1: (f32, f32), thickness: f32, rgb: (u8, u8, u8)) {
    let dx = p1.0 - p0.0;
    let dy = p1.1 - p0.1;
    let len2 = dx * dx + dy * dy;
    let half = (thickness * 0.5).max(0.5);
    let x0 = ((p0.0.min(p1.0) - half - 1.0).floor() as i32).max(cv.ox);
    let x1 = ((p0.0.max(p1.0) + half + 1.0).ceil() as i32).min(cv.ox + cv.w - 1);
    let y0 = ((p0.1.min(p1.1) - half - 1.0).floor() as i32).max(cv.oy);
    let y1 = ((p0.1.max(p1.1) + half + 1.0).ceil() as i32).min(cv.oy + cv.h - 1);
    for py in y0..=y1 {
        for px in x0..=x1 {
            let cx = px as f32 + 0.5;
            let cy = py as f32 + 0.5;
            let t = if len2 > 1e-6 {
                (((cx - p0.0) * dx + (cy - p0.1) * dy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let nx = p0.0 + t * dx;
            let ny = p0.1 + t * dy;
            let dist = ((cx - nx).powi(2) + (cy - ny).powi(2)).sqrt();
            if dist <= half + 0.5 {
                let cov = (half + 0.5 - dist).clamp(0.0, 1.0);
                cv.blend_pixel(px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Text of the `[Key]` badge for `it`, if one applies right now.
fn key_label(m: &Model, it: &Item) -> Option<String> {
    match it.id.as_str() {
        "back" | "cancel" | "confirm:cancel" => return Some("Esc".into()),
        _ => {}
    }
    if let Some((verb, idx)) = it.id.split_once(':') {
        if matches!(verb, "end" | "force" | "game") {
            // E / F / G act on one row only: badge that row's buttons.
            let row = idx.parse::<usize>().ok()?;
            if m.page != "main" || m.power_open || m.row_of_focus() != Some(row) {
                return None;
            }
            return Some(verb[..1].to_ascii_uppercase());
        }
    }
    it.accel.map(|ch| ch.to_ascii_uppercase().to_string())
}

/// Sharp `[Key]` badge at `(x, y)`, `h` tall; returns its width.
#[allow(clippy::too_many_arguments)]
fn paint_badge(
    cv: &mut CanvasView<'_>,
    text: &mut Option<TextEngine>,
    m: &Model,
    c: &CadLook,
    x: i32,
    y: i32,
    h: i32,
    label: &str,
    hot: Option<(u8, u8, u8)>,
) -> i32 {
    let size = 11.0;
    let tw = text
        .as_mut()
        .map_or(h, |e| e.measure_width(label, size, m.s, FontRole::UiBold));
    let w = (tw + m.px(8)).max(h);
    cv.fill_rect(x, y, w, h, c.key_bg);
    cv.stroke_rect(x, y, w, h, m.px(1).max(1), hot.unwrap_or(c.key_bdr));
    let ink = hot.unwrap_or_else(|| c.dim.over(c.key_bg));
    draw_text_rect(cv, text, (x, y, w, h), Align::Center, label, ink, size, true, m.s);
    w
}

fn badge_width(text: &mut Option<TextEngine>, m: &Model, h: i32, label: &str) -> i32 {
    let tw = text
        .as_mut()
        .map_or(h, |e| e.measure_width(label, 11.0, m.s, FontRole::UiBold));
    (tw + m.px(8)).max(h)
}

/// Fading tint rings just outside `r` (hover glow, like the Alt+F4 tiles).
fn paint_glow(cv: &mut CanvasView<'_>, m: &Model, r: (i32, i32, i32, i32), col: (u8, u8, u8)) {
    let one = m.px(1).max(1);
    let g = m.px(3).max(2);
    for k in 1..=g {
        let alpha = (90 * (g - k + 1) / g) as u8;
        let (x, y, w, h) = (r.0 - k, r.1 - k, r.2 + 2 * k, r.3 + 2 * k);
        cv.blend_rect(x, y, w, one, col, alpha);
        cv.blend_rect(x, y + h - one, w, one, col, alpha);
        cv.blend_rect(x, y + one, one, h - 2 * one, col, alpha);
        cv.blend_rect(x + w - one, y + one, one, h - 2 * one, col, alpha);
    }
}

/// Face, border and pressed offset shared by tiles and buttons.
fn paint_face(cv: &mut CanvasView<'_>, m: &Model, c: &CadLook, it: &Item, tint_rgb: (u8, u8, u8)) -> (bool, bool, i32) {
    let hover = m.hover.as_deref() == Some(it.id.as_str());
    let down = hover && m.pressed.as_deref() == Some(it.id.as_str());
    let focus = focused(m, it);
    let (x, y, w, h) = it.rect;
    if !it.enabled {
        cv.fill_rect(x, y, w, h, c.tile);
        cv.stroke_rect(x, y, w, h, m.px(1).max(1), c.tile_bdr);
        return (false, false, 0);
    }
    let bg = if down {
        mix(c.tile, tint_rgb, 0.24)
    } else if hover {
        mix(c.tile, tint_rgb, 0.11)
    } else if focus {
        mix(c.tile, tint_rgb, 0.05)
    } else {
        c.tile
    };
    if hover && !down {
        paint_glow(cv, m, it.rect, tint_rgb);
    }
    cv.fill_rect(x, y, w, h, bg);
    if focus {
        cv.stroke_rect(x, y, w, h, m.px(2).max(2), tint_rgb);
        cv.fill_rect(x, y, w, m.px(4).max(3), tint_rgb);
    } else {
        cv.stroke_rect(x, y, w, h, m.px(1).max(1), if hover { tint_rgb } else { c.tile_bdr });
    }
    (hover, focus, if down { m.px(1).max(1) } else { 0 })
}

/// Split `label` into at most two lines that fit `max_w` (at the best space).
fn wrap2(text: &mut Option<TextEngine>, label: &str, size: f32, scale: f32, max_w: i32) -> Vec<String> {
    let Some(eng) = text.as_mut() else {
        return vec![label.to_string()];
    };
    if eng.measure_width(label, size, scale, FontRole::UiBold) <= max_w || !label.contains(' ') {
        return vec![label.to_string()];
    }
    let mut best: Option<(i32, usize)> = None;
    for (i, ch) in label.char_indices() {
        if ch == ' ' {
            let a = eng.measure_width(&label[..i], size, scale, FontRole::UiBold);
            let b = eng.measure_width(&label[i + 1..], size, scale, FontRole::UiBold);
            let worst = a.max(b);
            if best.is_none_or(|(bw, _)| worst < bw) {
                best = Some((worst, i));
            }
        }
    }
    match best {
        Some((_, i)) => vec![label[..i].to_string(), label[i + 1..].to_string()],
        None => vec![label.to_string()],
    }
}

/// Main page action: square tile with a centred icon, bold label and `[Key]` badge.
fn paint_tile(cv: &mut CanvasView<'_>, text: &mut Option<TextEngine>, m: &Model, c: &CadLook, it: &Item) {
    if !cv.intersects((it.rect.0 - 4, it.rect.1 - 4, it.rect.2 + 8, it.rect.3 + 8)) {
        return;
    }
    let t = tint(c, tint_for(&it.id));
    let (hover, focus, off) = paint_face(cv, m, c, it, t);
    let (x, y, w, _h) = it.rect;
    // A disabled tile (e.g. Switch user without a display manager) is drawn greyed, no key badge.
    let dim = c.disabled.over(c.tile);
    let (icon_rgb, text_rgb) = if it.enabled { (t, c.text) } else { (dim, dim) };
    if let Some(k) = key_label(m, it).filter(|_| it.enabled) {
        let kh = m.px(20);
        let kw = badge_width(text, m, kh, &k);
        paint_badge(cv, text, m, c, x + w - m.px(8) - kw, y + m.px(8) + off, kh, &k, (hover || focus).then_some(t));
    }
    let ib = m.px(36);
    paint_icon(cv, &it.id, x + (w - ib) / 2, y + m.px(20) + off, ib, icon_rgb);
    let size = 14.0;
    let lines = wrap2(text, &it.label, size, m.s, w - m.px(12));
    let lh = m.px(17);
    let mut ly = if lines.len() > 1 { y + m.px(64) } else { y + m.px(72) };
    for ln in &lines {
        draw_text_rect_fit(cv, text, (x + m.px(4), ly + off, w - m.px(8), lh), Align::Center, ln, text_rgb, size, true, m.s);
        ly += lh + m.px(1);
    }
}

/// Troubleshoot page action: wide list tile with tint stripe, icon, label and badge.
fn paint_list_tile(cv: &mut CanvasView<'_>, text: &mut Option<TextEngine>, m: &Model, c: &CadLook, it: &Item) {
    if !cv.intersects((it.rect.0 - 4, it.rect.1 - 4, it.rect.2 + 8, it.rect.3 + 8)) {
        return;
    }
    let t = tint(c, tint_for(&it.id));
    let (hover, focus, off) = paint_face(cv, m, c, it, t);
    let (x, y, w, h) = it.rect;
    if !focus {
        cv.fill_rect(x, y, m.px(4).max(3), h, t);
    }
    let ib = m.px(20);
    paint_icon(cv, &it.id, x + m.px(16), y + (h - ib) / 2 + off, ib, t);
    let mut right = x + w - m.px(10);
    if let Some(k) = key_label(m, it) {
        let kh = m.px(22);
        let kw = badge_width(text, m, kh, &k);
        right -= kw;
        paint_badge(cv, text, m, c, right, y + (h - kh) / 2 + off, kh, &k, (hover || focus).then_some(t));
    }
    let lx = x + m.px(48);
    draw_text_rect_fit(cv, text, (lx, y + off, (right - m.px(8) - lx).max(1), h), Align::Left, &it.label, c.text, 16.0, true, m.s);
}

/// Bottom-left `Troubleshoot ▸` corner with its `[R]` badge.
fn paint_corner(cv: &mut CanvasView<'_>, text: &mut Option<TextEngine>, m: &Model, c: &CadLook, it: &Item) {
    if !cv.intersects(it.rect) {
        return;
    }
    let t = tint(c, tint_for(&it.id));
    let hover = m.hover.as_deref() == Some(it.id.as_str());
    let down = hover && m.pressed.as_deref() == Some(it.id.as_str());
    let focus = focused(m, it);
    let (x, y, w, h) = it.rect;
    if hover || down {
        cv.fill_rect(x, y, w, h, mix(c.tile, t, if down { 0.24 } else { 0.11 }));
    }
    if focus {
        cv.stroke_rect(x, y, w, h, m.px(2).max(2), t);
    } else if hover {
        cv.stroke_rect(x, y, w, h, m.px(1).max(1), t);
    }
    let kh = m.px(22);
    let mut lx = x + m.px(10);
    if let Some(k) = key_label(m, it) {
        lx += paint_badge(cv, text, m, c, lx, y + (h - kh) / 2, kh, &k, (hover || focus).then_some(t)) + m.px(10);
    }
    draw_text_rect_fit(cv, text, (lx, y, (x + w - lx - m.px(4)).max(1), h), Align::Left, &it.label, c.text, 16.0, false, m.s);
}

fn paint_button(cv: &mut CanvasView<'_>, text: &mut Option<TextEngine>, m: &Model, c: &CadLook, it: &Item) {
    if !cv.intersects((it.rect.0 - 4, it.rect.1 - 4, it.rect.2 + 8, it.rect.3 + 8)) {
        return;
    }
    let t = tint(c, tint_for(&it.id));
    let (hover, focus, off) = paint_face(cv, m, c, it, t);
    let (x, y, w, h) = it.rect;
    let fg = if it.enabled { c.text } else { c.disabled.over(c.tile) };
    let badge = key_label(m, it).filter(|_| it.enabled);
    let kh = (h - m.px(12)).max(m.px(14));
    let kw = badge.as_deref().map_or(0, |k| badge_width(text, m, kh, k));
    let lab_w = (w - m.px(8) - if kw > 0 { kw + m.px(10) } else { 0 }).max(1);
    draw_text_rect_fit(cv, text, (x + m.px(4), y + off, lab_w, h), Align::Center, &it.label, fg, 15.0, true, m.s);
    if let Some(k) = badge {
        paint_badge(cv, text, m, c, x + w - m.px(8) - kw, y + (h - kh) / 2 + off, kh, &k, (hover || focus).then_some(t));
    }
}

fn paint_power(cv: &mut CanvasView<'_>, text: &mut Option<TextEngine>, m: &Model, c: &CadLook, it: &Item) {
    let (x, y, w, h) = it.rect;
    if !cv.intersects((x - m.px(34), y, w + m.px(34), h)) {
        return;
    }
    let t = tint(c, tint_for(&it.id));
    let hover = m.hover.as_deref() == Some(it.id.as_str()) || m.power_open;
    let focus = focused(m, it);
    if hover {
        cv.fill_rect(x, y, w, h, mix(c.tile, t, 0.11));
        cv.stroke_rect(x, y, w, h, m.px(1).max(1), t);
    }
    if focus {
        cv.stroke_rect(x, y, w, h, m.px(2).max(2), t);
    }
    if let Some(k) = key_label(m, it) {
        let kh = m.px(22);
        let kw = badge_width(text, m, kh, &k);
        paint_badge(cv, text, m, c, x - m.px(8) - kw, y + (h - kh) / 2, kh, &k, (hover || focus).then_some(t));
    }
    let r = m.px(10) as f32;
    let cx = x as f32 + w as f32 * 0.5;
    let cy = y as f32 + h as f32 * 0.5;
    let arc_cy = cy + m.px(1) as f32;
    let stroke = (m.pxf(1.5).max(2)) as f32;
    let half = stroke * 0.5;
    let ink = if hover || focus { t } else { c.text };

    let pad = (r + half + 2.0).ceil() as i32;
    for py in ((arc_cy as i32) - pad).max(cv.oy)..=((arc_cy as i32) + pad).min(cv.oy + cv.h - 1) {
        for px in ((cx as i32) - pad).max(cv.ox)..=((cx as i32) + pad).min(cv.ox + cv.w - 1) {
            let dx = (px as f32 + 0.5) - cx;
            let dy = (py as f32 + 0.5) - arc_cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let ring_d = (dist - r).abs();
            if ring_d > half + 0.5 {
                continue;
            }
            let ang = (-dy).atan2(dx).to_degrees().rem_euclid(360.0);
            if ang > 60.0 && ang < 120.0 {
                continue;
            }
            let cov = (half + 0.5 - ring_d).clamp(0.0, 1.0);
            cv.blend_pixel(px, py, ink, (cov * 255.0).round() as u8);
        }
    }
    let line_x0 = (cx - half).round() as i32;
    let line_w = stroke.round() as i32;
    let line_y0 = (cy - r - m.px(1) as f32).round() as i32;
    let line_y1 = (cy + m.px(1) as f32).round() as i32;
    cv.fill_rect(line_x0, line_y0, line_w.max(2), (line_y1 - line_y0).max(2), ink);
}

fn paint_menu(cv: &mut CanvasView<'_>, text: &mut Option<TextEngine>, m: &Model, c: &CadLook, rows: &[&Item]) {
    if rows.is_empty() {
        return;
    }
    let Some(mr) = m.power_menu_rect() else {
        return;
    };
    if !cv.intersects(mr) {
        return;
    }
    cv.fill_rect(mr.0, mr.1, mr.2, mr.3, c.menu);
    cv.stroke_rect(mr.0, mr.1, mr.2, mr.3, m.px(1).max(1), c.menu_border);
    for it in rows {
        let (x, y, w, h) = it.rect;
        let lit = m.hover.as_deref() == Some(it.id.as_str()) || (m.focus == it.id && m.focus_visible);
        if lit {
            cv.fill_rect(x, y, w, h, c.menu_hover);
            cv.fill_rect(x, y, m.px(3).max(2), h, tint(c, Tint::Crimson));
        }
        let mut right = x + w - m.px(10);
        if let Some(k) = key_label(m, it) {
            let kh = m.px(20);
            let kw = badge_width(text, m, kh, &k);
            right -= kw;
            paint_badge(cv, text, m, c, right, y + (h - kh) / 2, kh, &k, None);
        }
        draw_text_rect_fit(
            cv,
            text,
            (x + m.px(16), y, (right - m.px(8) - x - m.px(16)).max(1), h),
            Align::Left,
            &it.label,
            c.menu_text,
            15.0,
            false,
            m.s,
        );
    }
}

/// Header: strict 90-degree 3x3 emblem, bold `NFUA OS`, `Security Screen`, key hint.
fn paint_header(cv: &mut CanvasView<'_>, text: &mut Option<TextEngine>, m: &Model, c: &CadLook) {
    let Some((hx, hy, hw, hh)) = m.header_rect() else {
        return;
    };
    let lx = hx + m.px(32);
    let logo = m.px(32);
    draw_logo(cv, lx, hy + (hh - logo) / 2, logo);
    let mut x = lx + logo + m.px(14);
    if let Some(eng) = text.as_mut() {
        let tw = eng.measure_width(HEADER_TITLE, 22.0, m.s, FontRole::UiBold);
        draw_text_rect(cv, text, (x, hy, tw + m.px(4), hh), Align::Left, HEADER_TITLE, c.text, 22.0, true, m.s);
        x += tw + m.px(14);
    }
    let sep = m.px(2).max(1);
    cv.fill_rect(x, hy + hh / 2 - m.px(10), sep, m.px(20), LOGO_OUTER);
    x += sep + m.px(14);
    draw_text_rect_fit(cv, text, (x, hy, m.px(340), hh), Align::Left, i18n::tr(HEADER_SUB), c.dim.over(c.bg), 18.0, false, m.s);
    let rw = m.px(400);
    draw_text_rect_fit(
        cv,
        text,
        (hx + hw - m.px(32) - rw, hy, rw, hh),
        Align::Right,
        i18n::tr(HEADER_HINT),
        c.dim.over(c.bg),
        13.0,
        false,
        m.s,
    );
}

/// Plain filled squares, no rounding anywhere (NFUA logo rule #1).
fn draw_logo(cv: &mut CanvasView<'_>, x: i32, y: i32, size: i32) {
    let gap = (size / 12).max(1);
    let sq = ((size - 2 * gap) / 3).max(1);
    let total = sq * 3 + gap * 2;
    let (x0, y0) = (x + (size - total) / 2, y + (size - total) / 2);
    for r in 0..3 {
        for col in 0..3 {
            let rgb = if r == 1 && col == 1 { LOGO_CENTER } else { LOGO_OUTER };
            cv.fill_rect(x0 + col * (sq + gap), y0 + r * (sq + gap), sq, sq, rgb);
        }
    }
}

/// Anti-aliased ring arc; angles in degrees clockwise from 12 o'clock.
#[allow(clippy::too_many_arguments)]
fn ring_arc(cv: &mut CanvasView<'_>, cx: f32, cy: f32, r: f32, thick: f32, from: f32, to: f32, rgb: (u8, u8, u8)) {
    let half = thick * 0.5;
    let pad = (r + half + 2.0).ceil() as i32;
    for py in ((cy as i32) - pad).max(cv.oy)..=((cy as i32) + pad).min(cv.oy + cv.h - 1) {
        for px in ((cx as i32) - pad).max(cv.ox)..=((cx as i32) + pad).min(cv.ox + cv.w - 1) {
            let dx = (px as f32 + 0.5) - cx;
            let dy = (py as f32 + 0.5) - cy;
            let ring_d = ((dx * dx + dy * dy).sqrt() - r).abs();
            if ring_d > half + 0.5 {
                continue;
            }
            let ang = dx.atan2(-dy).to_degrees().rem_euclid(360.0);
            let inside = if to - from >= 360.0 {
                true
            } else {
                let rel = (ang - from).rem_euclid(360.0);
                rel <= (to - from)
            };
            if !inside {
                continue;
            }
            let cov = (half + 0.5 - ring_d).clamp(0.0, 1.0);
            cv.blend_pixel(px, py, rgb, (cov * 255.0).round() as u8);
        }
    }
}

/// Crisp geometric icon for an action id inside a `size` square at `(x, y)`.
fn paint_icon(cv: &mut CanvasView<'_>, id: &str, x: i32, y: i32, size: i32, rgb: (u8, u8, u8)) {
    let b = size as f32;
    let (fx, fy) = (x as f32, y as f32);
    let p = |u: f32, v: f32| (fx + u * b, fy + v * b);
    let th = (b * 0.09).max(1.5);
    let rect = |cv: &mut CanvasView<'_>, u: f32, v: f32, w: f32, h: f32| {
        cv.fill_rect(
            (fx + u * b).round() as i32,
            (fy + v * b).round() as i32,
            (w * b).round().max(1.0) as i32,
            (h * b).round().max(1.0) as i32,
            rgb,
        );
    };
    // Axis-aligned strokes as crisp rectangles; diagonals anti-aliased.
    let seg = |cv: &mut CanvasView<'_>, a: (f32, f32), c2: (f32, f32)| {
        let (pa, pb) = (p(a.0, a.1), p(c2.0, c2.1));
        if (pa.0 - pb.0).abs() < 0.01 || (pa.1 - pb.1).abs() < 0.01 {
            let x0 = pa.0.min(pb.0) - th / 2.0;
            let y0 = pa.1.min(pb.1) - th / 2.0;
            let w = (pa.0 - pb.0).abs() + th;
            let h = (pa.1 - pb.1).abs() + th;
            cv.fill_rect(x0.round() as i32, y0.round() as i32, w.round() as i32, h.round() as i32, rgb);
        } else {
            draw_line(cv, pa, pb, th, rgb);
        }
    };
    let poly = |cv: &mut CanvasView<'_>, pts: &[(f32, f32)]| {
        for w in pts.windows(2) {
            seg(cv, w[0], w[1]);
        }
    };
    match id {
        "lock" => {
            ring_arc(cv, fx + 0.5 * b, fy + 0.34 * b, 0.20 * b, th, 270.0, 450.0, rgb);
            seg(cv, (0.30, 0.34), (0.30, 0.48));
            seg(cv, (0.70, 0.34), (0.70, 0.48));
            rect(cv, 0.16, 0.46, 0.68, 0.46);
        }
        "switch" => {
            rect(cv, 0.14, 0.16, 0.22, 0.22);
            rect(cv, 0.04, 0.44, 0.42, 0.38);
            rect(cv, 0.64, 0.16, 0.22, 0.22);
            rect(cv, 0.54, 0.44, 0.42, 0.38);
            poly(cv, &[(0.36, 0.92), (0.64, 0.92)]);
        }
        "signout" => {
            poly(cv, &[(0.56, 0.24), (0.56, 0.12), (0.14, 0.12), (0.14, 0.88), (0.56, 0.88), (0.56, 0.76)]);
            seg(cv, (0.36, 0.5), (0.84, 0.5));
            poly(cv, &[(0.70, 0.33), (0.88, 0.5), (0.70, 0.67)]);
        }
        "password" => {
            poly(cv, &[(0.08, 0.32), (0.42, 0.32), (0.42, 0.66), (0.08, 0.66), (0.08, 0.32)]);
            seg(cv, (0.42, 0.49), (0.94, 0.49));
            seg(cv, (0.82, 0.49), (0.82, 0.68));
            seg(cv, (0.68, 0.49), (0.68, 0.62));
        }
        "taskmgr" => {
            rect(cv, 0.10, 0.54, 0.20, 0.32);
            rect(cv, 0.40, 0.34, 0.20, 0.52);
            rect(cv, 0.70, 0.12, 0.20, 0.74);
            seg(cv, (0.04, 0.92), (0.96, 0.92));
        }
        "ts:display" => {
            poly(cv, &[(0.08, 0.14), (0.92, 0.14), (0.92, 0.68), (0.08, 0.68), (0.08, 0.14)]);
            seg(cv, (0.5, 0.70), (0.5, 0.84));
            seg(cv, (0.28, 0.88), (0.72, 0.88));
        }
        "pick" => {
            poly(cv, &[(0.24, 0.24), (0.76, 0.24), (0.76, 0.76), (0.24, 0.76), (0.24, 0.24)]);
            seg(cv, (0.5, 0.04), (0.5, 0.36));
            seg(cv, (0.5, 0.64), (0.5, 0.96));
            seg(cv, (0.04, 0.5), (0.36, 0.5));
            seg(cv, (0.64, 0.5), (0.96, 0.5));
        }
        "back" => {
            seg(cv, (0.88, 0.5), (0.16, 0.5));
            poly(cv, &[(0.42, 0.22), (0.14, 0.5), (0.42, 0.78)]);
        }
        _ if id.starts_with("ts:") => {
            // Restart: open ring with an arrow head at the end of the turn.
            ring_arc(cv, fx + 0.5 * b, fy + 0.52 * b, 0.36 * b, th, 60.0, 345.0, rgb);
            let t = 345f32.to_radians();
            let (ex, ey) = (fx + b * (0.5 + 0.36 * t.sin()), fy + b * (0.52 - 0.36 * t.cos()));
            let (dx, dy) = (t.cos(), t.sin());
            let (nx, ny) = (-dy, dx);
            let a = b * 0.17;
            let tri = [
                (ex + dx * a, ey + dy * a),
                (ex - dx * a * 0.25 + nx * a, ey - dy * a * 0.25 + ny * a),
                (ex - dx * a * 0.25 - nx * a, ey - dy * a * 0.25 - ny * a),
            ];
            fill_polygon(cv, &tri, rgb);
        }
        _ => {}
    }
}

fn paint_panel(
    cv: &mut CanvasView<'_>,
    text: &mut Option<TextEngine>,
    m: &Model,
    c: &CadLook,
    items: &[Item],
) {
    let Some(pr) = m.panel_rect() else {
        let (mx, my, mw, _mh) = m.mon;
        let dim_rgb = c.dim.over(c.bg);
        if m.page == "main" && m.checking_n > 0 && !m.checking {
            let n = m.checking_n;
            let msg = if i18n::current_locale() == "en" {
                format!(
                    "Waiting for {n} window{} to answer\u{2026}",
                    if n == 1 { "" } else { "s" }
                )
            } else {
                format!("{} {n}\u{2026}", i18n::tr("Waiting for"))
            };
            draw_text_rect_fit(
                cv,
                text,
                (mx + m.px(20), my + m.px(90), mw - m.px(40), m.px(30)),
                Align::Center,
                &msg,
                dim_rgb,
                16.0,
                false,
                m.s,
            );
        } else if m.page == "main" && m.checking && m.raw() {
            draw_text_rect_fit(
                cv,
                text,
                (mx + m.px(20), my + m.px(90), mw - m.px(40), m.px(30)),
                Align::Center,
                i18n::tr("Looking for the program that holds the keyboard\u{2026}"),
                dim_rgb,
                16.0,
                false,
                m.s,
            );
        }
        return;
    };
    if !cv.intersects(pr) {
        return;
    }

    let (x, y, w, _h) = pr;
    fill_rgba(cv, pr, c.panel);
    stroke_rgba(cv, pr, m.px(1).max(1), c.panel_border);

    let panel_bg = c.panel.over(c.bg);
    let dim_on_panel = c.dim.over(panel_bg);

    let has_hung = m.rows.iter().any(|r| r.kind == "hung");
    let has_slow = m.rows.iter().any(|r| r.kind == "slow");
    let has_raw_suspect = m.raw()
        && m.rows
            .iter()
            .any(|r| matches!(r.kind, "focused" | "popup"));
    let head = if has_hung {
        i18n::tr("Not responding")
    } else if has_slow {
        i18n::tr("Not answering yet")
    } else if has_raw_suspect {
        i18n::tr("These may be holding the keyboard and mouse")
    } else {
        i18n::tr("Programs")
    };

    let mut more_w = 0;
    if m.rows.len() > 1 {
        let vis = m.visible();
        let vis_len = vis.end.saturating_sub(vis.start);
        let more = if i18n::current_locale() == "en" {
            if m.rows.len() > vis_len {
                format!(
                    "{}\u{2013}{} of {} programs  \u{2191}\u{2193} / wheel",
                    vis.start + 1,
                    vis.end,
                    m.rows.len()
                )
            } else {
                format!("{} programs", m.rows.len())
            }
        } else if m.rows.len() > vis_len {
            format!(
                "{}\u{2013}{} / {} {}  \u{2191}\u{2193}",
                vis.start + 1,
                vis.end,
                m.rows.len(),
                i18n::tr("Programs")
            )
        } else {
            format!("{} {}", m.rows.len(), i18n::tr("Programs"))
        };
        if let Some(eng) = text.as_mut() {
            more_w = eng.measure_width(&more, 13.0, m.s, FontRole::UiRegular);
        }
        draw_text_rect_fit(
            cv,
            text,
            (x + m.px(20), y + m.px(14), w - m.px(40), m.px(30)),
            Align::Right,
            &more,
            dim_on_panel,
            13.0,
            false,
            m.s,
        );
    }

    let head_max_w = if more_w > 0 {
        (w - m.px(56) - more_w).max(m.px(180))
    } else {
        w - m.px(40)
    };
    draw_text_rect_fit(
        cv,
        text,
        (x + m.px(20), y + m.px(10), head_max_w, m.px(34)),
        Align::Left,
        head,
        c.text,
        20.0,
        false,
        m.s,
    );

    for i in m.visible() {
        let r = &m.rows[i];
        let ry = y + m.px(52) + ((i - m.top) as i32) * m.px(56);
        let row_focused = m.focus_visible
            && m.focus.split_once(':').is_some_and(|(v, idx_s)| {
                matches!(v, "end" | "force" | "game") && idx_s.parse::<usize>().ok() == Some(i)
            });
        if row_focused {
            fill_rgba(cv, (x + m.px(4), ry, w - m.px(8), m.px(52)), c.hover);
        }
        let first_btn_x = items
            .iter()
            .filter(|it| it.row == Some(i))
            .map(|it| it.rect.0)
            .min()
            .unwrap_or(x + w - m.px(20) - m.px(340));
        let tw = (first_btn_x - x - m.px(32)).max(m.px(100));
        let title_str = if let Some(eng) = text.as_mut() {
            eng.elide_right(&r.title, tw, 16.0, m.s, FontRole::UiBold)
        } else {
            r.title.clone()
        };
        let detail_raw = row_detail(r);
        let detail_str = if let Some(eng) = text.as_mut() {
            eng.elide_right(&detail_raw, tw, 13.0, m.s, FontRole::UiRegular)
        } else {
            detail_raw
        };
        draw_text_rect(
            cv,
            text,
            (x + m.px(20), ry + m.px(4), tw, m.px(24)),
            Align::Left,
            &title_str,
            c.text,
            16.0,
            true,
            m.s,
        );
        draw_text_rect(
            cv,
            text,
            (x + m.px(20), ry + m.px(28), tw, m.px(20)),
            Align::Left,
            &detail_str,
            dim_on_panel,
            13.0,
            false,
            m.s,
        );
    }

    for it in items {
        if it.id.starts_with("end:") || it.id.starts_with("force:") || it.id.starts_with("game:") {
            paint_button(cv, text, m, c, it);
        }
    }
}

fn paint_warning(cv: &mut CanvasView<'_>, text: &mut Option<TextEngine>, m: &Model, c: &CadLook) {
    let Some(r) = m.warning_rect() else {
        return;
    };
    if !cv.intersects(r) {
        return;
    }
    let (x, y, w, h) = r;
    fill_rgba(cv, r, c.warn_bg);

    let s = m.px(22);
    let tx = x + m.px(16);
    let ty = y + (h - s) / 2;
    let tri = [
        (tx as f32 + s as f32 * 0.5, ty as f32),
        ((tx + s) as f32, (ty + s) as f32),
        (tx as f32, (ty + s) as f32),
    ];
    fill_polygon(cv, &tri, c.warn_icon);
    draw_text_rect(
        cv,
        text,
        (tx, ty + m.px(4), s, s - m.px(3)),
        Align::Center,
        "!",
        (0, 0, 0),
        14.0,
        true,
        m.s,
    );

    let is_en = i18n::current_locale() == "en";
    let first = if !m.raw_kbd {
        i18n::tr("Another program holds the mouse. Clicks here also reach it.").to_string()
    } else if is_en {
        let what = if m.raw_kbd && m.raw_ptr {
            "keyboard and mouse"
        } else {
            "keyboard"
        };
        format!("Another program holds the {what}. Keys you press here also reach it.")
    } else {
        let what_tr = if m.raw_kbd && m.raw_ptr {
            i18n::tr("keyboard and mouse")
        } else {
            i18n::tr("Keyboard")
        };
        format!(
            "{} ({what_tr})",
            i18n::tr("Another program holds the mouse. Clicks here also reach it.")
        )
    };
    let second = if !m.rows.is_empty() {
        i18n::tr("Force kill it (F) to get them back.")
    } else {
        i18n::tr("Pick a window to end (K) if you know which one.")
    };
    let lx = tx + s + m.px(14);
    let lw = (w - (lx - x) - m.px(10)).max(20);
    draw_text_rect_fit(
        cv,
        text,
        (lx, y + m.px(6), lw, m.px(22)),
        Align::Left,
        &first,
        c.warn_text,
        15.0,
        false,
        m.s,
    );
    draw_text_rect_fit(
        cv,
        text,
        (lx, y + m.px(29), lw, m.px(22)),
        Align::Left,
        second,
        c.warn_text,
        15.0,
        false,
        m.s,
    );
}

fn paint_confirm(
    cv: &mut CanvasView<'_>,
    text: &mut Option<TextEngine>,
    m: &Model,
    c: &CadLook,
    items: &[Item],
) {
    let Some(ref cf) = m.confirm else {
        return;
    };
    let (mx, my, mw, mh) = m.mon;
    let mut y = my + mh / 2 - m.px(160);
    draw_text_rect(
        cv,
        text,
        (mx, y, mw, m.px(44)),
        Align::Center,
        &cf.title,
        c.text,
        28.0,
        false,
        m.s,
    );
    y += m.px(60);
    let dim_rgb = c.dim.over(c.bg);
    for line in cf.lines.iter().take(6) {
        draw_text_rect(
            cv,
            text,
            (mx + m.px(40), y, mw - m.px(80), m.px(26)),
            Align::Center,
            line,
            dim_rgb,
            16.0,
            false,
            m.s,
        );
        y += m.px(28);
    }
    for it in items {
        paint_button(cv, text, m, c, it);
    }
}

fn paint_pointer(cv: &mut CanvasView<'_>, s: f32, x: i32, y: i32) {
    let raw_pts: [(f32, f32); 7] = [
        (0.0, 0.0),
        (0.0, 17.0),
        (4.0, 13.0),
        (7.0, 20.0),
        (10.0, 19.0),
        (7.0, 12.0),
        (12.0, 12.0),
    ];
    let poly: Vec<(f32, f32)> = raw_pts
        .iter()
        .map(|&(a, b)| (x as f32 + a * s, y as f32 + b * s))
        .collect();
    fill_polygon(cv, &poly, (255, 255, 255));
    let thick = s.max(1.0);
    for i in 0..poly.len() {
        draw_line(cv, poly[i], poly[(i + 1) % poly.len()], thick, (0, 0, 0));
    }
}

fn render_page_into(
    cv: &mut CanvasView<'_>,
    text: &mut Option<TextEngine>,
    m: &Model,
    c: &CadLook,
    items: &[Item],
    pointer: Option<(i32, i32)>,
) {
    cv.clear(c.bg);
    paint_header(cv, text, m, c);

    if m.page == "confirm" && m.confirm.is_some() {
        paint_confirm(cv, text, m, c, items);
    } else {
        paint_panel(cv, text, m, c, items);
        if m.page == "troubleshoot" {
            if let Some(first_link) = items.iter().find(|it| it.kind == "link") {
                let (x, y, _w, _h) = first_link.rect;
                draw_text_rect_fit(
                    cv,
                    text,
                    (x, y - m.px(60), m.px(600), m.px(40)),
                    Align::Left,
                    i18n::tr("Troubleshoot"),
                    c.text,
                    28.0,
                    false,
                    m.s,
                );
            }
        }
        for it in items {
            if it.kind == "link" {
                if m.page == "main" {
                    paint_tile(cv, text, m, c, it);
                } else {
                    paint_list_tile(cv, text, m, c, it);
                }
            }
        }
        paint_warning(cv, text, m, c);
    }

    for it in items {
        if it.kind == "button"
            && m.page != "confirm"
            && !it.id.starts_with("end:")
            && !it.id.starts_with("force:")
            && !it.id.starts_with("game:")
        {
            paint_button(cv, text, m, c, it);
        } else if it.kind == "corner" {
            paint_corner(cv, text, m, c, it);
        } else if it.kind == "icon" {
            paint_power(cv, text, m, c, it);
        }
    }

    if !m.status.is_empty() {
        let sr = m.status_rect();
        draw_text_rect_fit(cv, text, sr, Align::Center, &m.status, c.text, 16.0, false, m.s);
    }

    if m.footer && matches!(m.page, "main" | "troubleshoot") {
        let (mx, my, mw, mh) = m.mon;
        let dim_rgb = c.dim.over(c.bg);
        draw_text_rect_fit(
            cv,
            text,
            (mx + m.px(24), my + mh - m.px(30), mw - m.px(48), m.px(20)),
            Align::Center,
            i18n::tr(FOOTER),
            dim_rgb,
            13.0,
            false,
            m.s,
        );
    }

    if m.power_open {
        let menu_items: Vec<&Item> = items.iter().filter(|it| it.kind == "menu").collect();
        paint_menu(cv, text, m, c, &menu_items);
    }

    if m.raw_ptr {
        if let Some((px, py)) = pointer {
            paint_pointer(cv, m.s, px, py);
        }
    }
}

/// Full-surface page render (used by `--standalone --shot` and test `SHOT`).
pub fn render_page(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    m: &Model,
    c: &CadLook,
    pointer: Option<(i32, i32)>,
) {
    let w = surface.width() as i32;
    let h = surface.height() as i32;
    let items = m.layout();
    let mut cv = CanvasView::new(surface.pixels_mut(), w, h, 0, 0);
    render_page_into(&mut cv, text, m, c, &items, pointer);
}

/// Paint the slim top Pick-Mode banner matching `nfua_cad/page.py:Banner`.
pub fn render_banner(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    m: &Model,
    c: &CadLook,
    raw_ptr: bool,
) {
    let w = surface.width() as i32;
    let h = surface.height() as i32;
    let mut cv = CanvasView::new(surface.pixels_mut(), w, h, 0, 0);
    cv.clear(c.banner);
    cv.stroke_rect(0, 0, w, h, m.px(1).max(1), c.banner_border);
    draw_text_rect_fit(
        &mut cv,
        text,
        (m.px(16), m.px(6), (w - m.px(32)).max(1), m.px(28)),
        Align::Center,
        i18n::tr("Click the window you want to end. Esc cancels."),
        c.banner_text,
        17.0,
        false,
        m.s,
    );
    let sub = if raw_ptr {
        i18n::tr("The click also reaches that window: another program holds the mouse.")
    } else {
        i18n::tr("Nothing is ended until you choose on the next page.")
    };
    draw_text_rect_fit(
        &mut cv,
        text,
        (m.px(16), m.px(34), (w - m.px(32)).max(1), m.px(22)),
        Align::Center,
        sub,
        c.banner_text,
        13.0,
        false,
        m.s,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_hex_malformed_never_panics() {
        assert_eq!(parse_hex("#0078d7"), (0x00, 0x78, 0xd7));
        assert_eq!(parse_hex("  ff8800 "), (0xff, 0x88, 0x00));
        let fallback = parse_hex("");
        // 6 bytes, but byte 2 is inside a char: slicing used to panic.
        for bad in ["a\u{e9}\u{20ac}", "\u{457}\u{457}\u{457}", "#zzzzzz", "#12345", "#1234567", "#"] {
            assert_eq!(parse_hex(bad), fallback, "input {bad:?}");
        }
    }

    #[test]
    fn test_tints_badges_and_sharp_logo() {
        use crate::model::Model;
        for light in [false, true] {
            let c = look(light, "#0078d7");
            let fams = [Tint::Cyan, Tint::Indigo, Tint::Amber, Tint::Green, Tint::Violet, Tint::Crimson];
            let cols: Vec<_> = fams.iter().map(|&t| tint(&c, t)).collect();
            for (i, a) in cols.iter().enumerate() {
                assert!(cols.iter().skip(i + 1).all(|b| b != a), "distinct tints (light={light})");
                assert!(theme::contrast_ratio_rgb(*a, c.tile) >= 2.9, "tint readable on tile (light={light})");
            }
            assert!(theme::contrast_ratio_rgb(c.text, c.tile) >= 4.5);
        }
        assert_eq!(tint_for("force:3"), Tint::Crimson);
        assert_eq!(tint_for("end:0"), Tint::Amber);
        assert_eq!(tint_for("ts:wm"), Tint::Amber);
        assert_eq!(tint_for("lock"), Tint::Cyan);

        let mut m = Model::new(3840, 2160, 2.0, None);
        let lab = |m: &Model, id: &str| key_label(m, &m.find(id).unwrap());
        assert_eq!(lab(&m, "lock").as_deref(), Some("L"));
        assert_eq!(lab(&m, "taskmgr").as_deref(), Some("T"));
        assert_eq!(lab(&m, "cancel").as_deref(), Some("Esc"));
        assert_eq!(lab(&m, "troubleshoot").as_deref(), Some("R"));
        assert_eq!(lab(&m, "power").as_deref(), Some("U"));
        m.page = "troubleshoot";
        assert_eq!(lab(&m, "back").as_deref(), Some("Esc"));
        assert_eq!(lab(&m, "ts:display").as_deref(), Some("Y"));

        // 3x3 emblem: nine plain squares, 8 cyan + 1 gold, corners fully filled (no rounding).
        let mut buf = vec![0u8; 40 * 40 * 4];
        let mut cv = CanvasView::new(&mut buf, 40, 40, 0, 0);
        cv.clear((0, 0, 0));
        draw_logo(&mut cv, 4, 4, 32);
        let px = |x: usize, y: usize| {
            let o = (y * 40 + x) * 4;
            (buf[o + 2], buf[o + 1], buf[o])
        };
        let gap = 32 / 12;
        let sq = (32 - 2 * gap) / 3;
        let x0 = 4 + (32 - (sq * 3 + gap * 2)) / 2;
        assert_eq!(px(x0 as usize, x0 as usize), LOGO_OUTER, "sharp top-left corner pixel");
        let last = (x0 + 3 * sq + 2 * gap - 1) as usize;
        assert_eq!(px(last, last), LOGO_OUTER, "sharp bottom-right corner pixel");
        let mid = (x0 + sq + gap + sq / 2) as usize;
        assert_eq!(px(mid, mid), LOGO_CENTER);
        let mut cyan = 0;
        for r in 0..3 {
            for col in 0..3 {
                let (x, y) = ((x0 + col * (sq + gap)) as usize, (x0 + r * (sq + gap)) as usize);
                if px(x, y) == LOGO_OUTER {
                    cyan += 1;
                }
            }
        }
        assert_eq!(cyan, 8);
    }
}
