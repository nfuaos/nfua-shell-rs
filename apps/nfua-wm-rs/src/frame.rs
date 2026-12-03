//! Server-side decorations: metrics, hit testing, palette and the title bar renderer.
//!
//! A frame is a plain window whose background pixel is the border colour, plus one title strip child
//! whose background is a pixmap rendered here. The X server repaints both by itself on exposure, so
//! moving windows over each other costs the WM no work and cannot flicker without a compositor.

use crate::geom::{Extents, Rect, ResizeEdges};
use crate::icon::Icon;
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget, UiStyle};
use nfua_common_rs::xcursor::CursorKind;
use std::sync::Arc;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt as _, CreateGCAux, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

type Rgb = (u8, u8, u8);

const BUTTON_W_LPX: f32 = 46.0;
const GLYPH_LPX: f32 = 10.0;
const TITLE_PAD_LPX: f32 = 8.0;
const TITLE_FONT_LPX: f32 = 12.0;
/// Corner reach along an edge and resize strip at the top of the title bar.
const CORNER_LPX: f32 = 8.0;
const TOP_GRIP_LPX: f32 = 4.0;
/// Invisible resize ring around the frame.
const RING_LPX: f32 = 6.0;
const ICON_LPX: f32 = 16.0;

/// Title bar buttons, left to right.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Button {
    Minimize,
    Maximize,
    Close,
}

/// What lies under the pointer on a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// Client area or nothing of ours.
    None,
    Title,
    Button(Button),
    Edge(ResizeEdges),
}

impl Hit {
    pub fn cursor(self) -> CursorKind {
        match self {
            Hit::Edge(e) => edge_cursor(e),
            _ => CursorKind::Arrow,
        }
    }
}

pub fn edge_cursor(e: ResizeEdges) -> CursorKind {
    match (e.left || e.right, e.top || e.bottom) {
        (true, true) if e.left == e.top => CursorKind::ResizeNWSE,
        (true, true) => CursorKind::ResizeNESW,
        (true, false) => CursorKind::ResizeEW,
        _ => CursorKind::ResizeNS,
    }
}

/// Decoration sizes in physical pixels for one scale factor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    pub scale: f32,
    /// Crisp one-logical-pixel border.
    pub border: i32,
    /// Title bar height, top border included.
    pub title: i32,
    pub button_w: i32,
    /// Width of the invisible resize ring around the frame.
    pub ring: i32,
    /// Title bar icon side.
    pub icon: i32,
    corner: i32,
    top_grip: i32,
}

impl Metrics {
    pub fn new(scale: f32, titlebar_height: i32) -> Self {
        let px = |l: f32| (l * scale).round().max(1.0) as i32;
        Self {
            scale,
            border: px(1.0),
            title: px(titlebar_height as f32),
            button_w: px(BUTTON_W_LPX),
            ring: px(RING_LPX),
            icon: px(ICON_LPX),
            corner: px(CORNER_LPX),
            top_grip: px(TOP_GRIP_LPX),
        }
    }

    /// `logical` px in physical ones; 0 stays 0.
    pub fn px(&self, logical: i32) -> i32 {
        (logical as f32 * self.scale).round() as i32
    }

    /// Decoration widths. A fully maximized window has no border, only the title bar.
    pub fn extents(&self, decorated: bool, maximized: bool) -> Extents {
        match (decorated, maximized) {
            (false, _) => Extents::NONE,
            (true, true) => Extents { top: self.title, ..Extents::NONE },
            (true, false) => Extents { left: self.border, right: self.border, top: self.title, bottom: self.border },
        }
    }

    /// Title strip inside the frame: below the top border, between the side borders.
    pub fn title_rect(&self, outer_w: i32, e: Extents) -> (i32, i32, i32, i32) {
        let top = e.left.min(self.border);
        (e.left, top, (outer_w - e.left - e.right).max(1), (self.title - top).max(1))
    }

    /// Smallest client size: all three buttons and a bit of title stay reachable.
    pub fn min_client(&self, decorated: bool) -> (i32, i32) {
        if decorated { (self.button_w * 3 + self.title, 1) } else { (1, 1) }
    }

    /// Geometry of the resize ring window for a frame at `outer`.
    pub fn ring_rect(&self, outer: Rect) -> Rect {
        let r = self.ring;
        Rect::new(outer.x - r, outer.y - r, outer.w + 2 * r, outer.h + 2 * r)
    }

    /// Edges dragged from `(x, y)` in ring window coordinates; `outer` is the frame size.
    pub fn ring_hit(&self, x: i32, y: i32, outer: (i32, i32)) -> ResizeEdges {
        // Generous corners: the ring is thin, so its ends reach further along the edge.
        let reach = self.ring + self.corner * 2;
        let (w, h) = (outer.0 + 2 * self.ring, outer.1 + 2 * self.ring);
        let mut e = ResizeEdges::new(x < self.ring, x >= w - self.ring, y < self.ring, y >= h - self.ring);
        if e.left || e.right {
            e.top |= !e.bottom && y < reach;
            e.bottom |= !e.top && y >= h - reach;
        }
        if e.top || e.bottom {
            e.left |= !e.right && x < reach;
            e.right |= !e.left && x >= w - reach;
        }
        e
    }

    /// Hit test in frame coordinates.
    pub fn hit(&self, x: i32, y: i32, outer: (i32, i32), e: Extents, buttons: Buttons, resizable: bool) -> Hit {
        let (w, h) = outer;
        if e == Extents::NONE || x < 0 || y < 0 || x >= w || y >= h {
            return Hit::None;
        }
        let in_client = x >= e.left && x < w - e.right && y >= e.top && y < h - e.bottom;
        if in_client {
            return Hit::None;
        }
        let (tx, ty, tw, _) = self.title_rect(w, e);
        // Buttons keep their full height except for the border itself, also in the grip strip.
        let button = (x >= tx && y >= ty && y < e.top).then(|| buttons.at(tx + tw - x, self.button_w)).flatten();
        if resizable && e.left > 0 {
            let grip = if button.is_some() { e.left } else { self.top_grip };
            let mut edges = ResizeEdges::new(x < e.left, x >= w - e.right, y < grip, y >= h - e.bottom);
            if edges.left || edges.right {
                edges.top |= y < self.corner;
                edges.bottom |= y >= h - self.corner;
            }
            if edges.top || edges.bottom {
                edges.left |= x < self.corner;
                edges.right |= x >= w - self.corner;
            }
            if edges.left || edges.right || edges.top || edges.bottom {
                return Hit::Edge(edges);
            }
        }
        match button {
            Some(b) => Hit::Button(b),
            None if y < e.top => Hit::Title,
            None => Hit::None,
        }
    }
}

/// Which buttons a title bar shows; close is always there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buttons {
    pub minimize: bool,
    pub maximize: bool,
}

impl Buttons {
    /// Right to left.
    fn list(self) -> impl Iterator<Item = Button> {
        [
            Some(Button::Close),
            self.maximize.then_some(Button::Maximize),
            self.minimize.then_some(Button::Minimize),
        ]
        .into_iter()
        .flatten()
    }

    /// Button `from_right` px left of the right end of the title strip (1-based distance).
    fn at(self, from_right: i32, button_w: i32) -> Option<Button> {
        if from_right <= 0 {
            return None;
        }
        self.list().nth(((from_right - 1) / button_w) as usize)
    }
}

/// Frame colours for the current theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub title_active: Rgb,
    pub title_inactive: Rgb,
    pub text_active: Rgb,
    pub text_inactive: Rgb,
    pub border_active: Rgb,
    pub border_inactive: Rgb,
    pub hover: Rgb,
    pub pressed: Rgb,
}

const CLOSE_HOVER: Rgb = (0xc4, 0x2b, 0x1c);
const CLOSE_PRESSED: Rgb = (0xb9, 0x34, 0x27);

impl Palette {
    pub const DARK: Self = Self {
        title_active: (0x00, 0x00, 0x00),
        title_inactive: (0x2a, 0x2a, 0x2a),
        text_active: (0xff, 0xff, 0xff),
        text_inactive: (0xaa, 0xaa, 0xaa),
        border_active: (0x4c, 0x4e, 0x51),
        border_inactive: (0x3a, 0x3b, 0x3d),
        hover: (0x1a, 0x1a, 0x1a),
        pressed: (0x40, 0x40, 0x40),
    };
    pub const LIGHT: Self = Self {
        title_active: (0xff, 0xff, 0xff),
        title_inactive: (0xf3, 0xf3, 0xf3),
        text_active: (0x00, 0x00, 0x00),
        text_inactive: (0x6b, 0x6b, 0x6b),
        border_active: (0x70, 0x73, 0x78),
        border_inactive: (0xb4, 0xb6, 0xba),
        hover: (0xe5, 0xe5, 0xe5),
        pressed: (0xcc, 0xcc, 0xcc),
    };

    /// Soft-fluent palettes (Titanium Neon and its siblings): accent-lit active border.
    pub fn modern(t: &ModernTokens) -> Self {
        Self {
            title_active: t.sidebar,
            title_inactive: t.canvas,
            text_active: t.text,
            text_inactive: t.muted,
            border_active: t.accent,
            border_inactive: t.border,
            hover: t.hover,
            pressed: t.border_strong,
        }
    }

    /// Read `theme.json`.
    pub fn current() -> Self {
        match (theme::ui_style(), theme::current_theme().apps_mode) {
            (UiStyle::Modern, _) => Self::modern(&ModernTokens::current(ThemeTarget::Apps)),
            (UiStyle::Classic, ThemeMode::Dark) => Self::DARK,
            (UiStyle::Classic, ThemeMode::Light) => Self::LIGHT,
        }
    }

    pub fn border(&self, active: bool) -> Rgb {
        if active { self.border_active } else { self.border_inactive }
    }
}

/// 24-bit TrueColor pixel value.
pub fn pixel((r, g, b): Rgb) -> u32 {
    (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
}

/// Suffix appended to unresponsive window titles.
pub const NOT_RESPONDING_SUFFIX: &str = " (Not Responding)";

/// Format a window title for display, appending ` (Not Responding)` when `hung` is true
/// without double-appending if already present.
pub fn format_title(name: &str, hung: bool) -> String {
    if !hung {
        return name.to_string();
    }
    let trimmed = name.trim_end();
    if trimmed.is_empty() {
        return "(Not Responding)".to_string();
    }
    if trimmed.to_ascii_lowercase().ends_with("(not responding)") {
        return name.to_string();
    }
    format!("{name}{NOT_RESPONDING_SUFFIX}")
}

/// Slightly dim and desaturate `ink` toward `bg` so unresponsive window titles stand out visually.
pub fn dim_hung_ink(ink: Rgb, bg: Rgb) -> Rgb {
    let luma = 0.299 * f32::from(ink.0) + 0.587 * f32::from(ink.1) + 0.114 * f32::from(ink.2);
    let mix = |b: u8| (luma * 0.62 + f32::from(b) * 0.38).round().clamp(0.0, 255.0) as u8;
    (mix(bg.0), mix(bg.1), mix(bg.2))
}

/// Everything that determines the pixels of one title strip. Equal looks are never repainted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleLook {
    pub w: i32,
    pub h: i32,
    pub text: String,
    pub active: bool,
    pub hung: bool,
    pub maximized: bool,
    pub buttons: Buttons,
    pub hover: Option<Button>,
    pub pressed: Option<Button>,
    pub icon: Option<Arc<Icon>>,
}

/// Draws title strips into one shared scratch surface.
pub struct Renderer {
    surface: ShmSurface,
    text: Option<TextEngine>,
    pub palette: Palette,
    pub metrics: Metrics,
    depth: u8,
}

impl Renderer {
    pub fn new(conn: &RustConnection, depth: u8, metrics: Metrics) -> Self {
        Self {
            surface: ShmSurface::new(conn),
            text: TextEngine::new(None),
            palette: Palette::current(),
            metrics,
            depth,
        }
    }

    /// Re-read the theme.
    pub fn reload_theme(&mut self) {
        self.palette = Palette::current();
    }

    /// Re-read smoothing and the font family.
    pub fn reload_fonts(&mut self) {
        if let Some(t) = TextEngine::new(None) {
            self.text = Some(t);
        }
    }

    pub fn set_metrics(&mut self, metrics: Metrics) {
        self.metrics = metrics;
        if let Some(t) = self.text.as_mut() {
            t.flush_cache();
        }
    }

    /// Give the scratch pixels back while nothing is being redrawn.
    pub fn idle(&mut self, conn: &RustConnection) {
        if self.surface.is_allocated() {
            self.surface.release(conn);
        }
    }

    /// Render `look` and make it the self-repainting background of `title`.
    pub fn paint(&mut self, conn: &RustConnection, title: Window, look: &TitleLook) -> Result<(), String> {
        // Grow in steps so an interactive resize does not reallocate shared memory every motion.
        let room = (look.w as u32).div_ceil(512) * 512;
        if self.surface.width() < room || self.surface.height() != look.h as u32 {
            self.surface.ensure_size(conn, room, look.h as u32);
        }
        draw(&mut self.surface, self.text.as_mut(), &self.palette, &self.metrics, look);

        let run = || -> Result<u32, Box<dyn std::error::Error>> {
            let pixmap = conn.generate_id()?;
            conn.create_pixmap(self.depth, pixmap, title, look.w as u16, look.h as u16)?;
            let gc = conn.generate_id()?;
            conn.create_gc(gc, pixmap, &CreateGCAux::new().graphics_exposures(0))?;
            self.surface.present_rect(conn, pixmap, gc, self.depth, 0, 0, look.w, look.h)?;
            conn.change_window_attributes(title, &ChangeWindowAttributesAux::new().background_pixmap(pixmap))?;
            conn.clear_area(false, title, 0, 0, 0, 0)?;
            conn.free_gc(gc)?;
            conn.free_pixmap(pixmap)?;
            // The server has to be done reading the shared pixels before the next strip is drawn.
            conn.sync()?;
            Ok(pixmap)
        };
        run().map(|_| ()).map_err(|e| format!("title paint: {e}"))
    }
}

/// Pure drawing part, independent of any X connection.
fn draw(s: &mut ShmSurface, text: Option<&mut TextEngine>, p: &Palette, m: &Metrics, look: &TitleLook) {
    let (bg, ink) = if look.active {
        (p.title_active, p.text_active)
    } else {
        (p.title_inactive, p.text_inactive)
    };
    s.fill_rect(0, 0, look.w, look.h, bg);

    let mut right = look.w;
    for b in look.buttons.list() {
        let x = right - m.button_w;
        let (hot, down) = (look.hover == Some(b), look.pressed == Some(b));
        let fill = match (b, hot, down) {
            (Button::Close, true, true) => Some(CLOSE_PRESSED),
            (Button::Close, true, false) => Some(CLOSE_HOVER),
            (_, true, true) => Some(p.pressed),
            (_, true, false) => Some(p.hover),
            _ => None,
        };
        if let Some(c) = fill {
            s.fill_rect(x, 0, m.button_w, look.h, c);
        }
        let glyph_ink = match (b, fill) {
            (Button::Close, Some(_)) => (0xff, 0xff, 0xff),
            (_, Some(_)) => p.text_active,
            _ => ink,
        };
        draw_glyph(s, b, look.maximized, x, m, look.h, glyph_ink);
        right = x;
    }

    let pad = (TITLE_PAD_LPX * m.scale).round() as i32;
    let mut left = pad;
    if let Some(icon) = look.icon.as_ref().filter(|i| pad + i.side as i32 <= right) {
        let side = icon.side;
        // Already scaled, so this only blends.
        s.blit_bgra_scaled(&icon.bgra, side, side, pad, (look.h - side as i32) / 2, side, side, true);
        left += side as i32 + pad * 3 / 4;
    }

    let Some(engine) = text else { return };
    let max_w = right - pad - left;
    if max_w <= 0 || look.text.is_empty() {
        return;
    }
    let shown = engine.elide_right(&look.text, max_w, TITLE_FONT_LPX, m.scale, FontRole::UiRegular);
    let (asc, desc, _) = engine.line_metrics(TITLE_FONT_LPX, m.scale, FontRole::UiRegular);
    let baseline = (look.h - (asc + desc.abs())) / 2 + asc;
    let title_ink = if look.hung { dim_hung_ink(ink, bg) } else { ink };
    s.draw_text(engine, left, baseline, right - pad, &shown, TITLE_FONT_LPX, m.scale, FontRole::UiRegular, title_ink);
}

fn draw_glyph(s: &mut ShmSurface, b: Button, restore: bool, cell_x: i32, m: &Metrics, h: i32, ink: Rgb) {
    let g = (GLYPH_LPX * m.scale).round() as i32;
    let t = m.border;
    let (x, y) = (cell_x + (m.button_w - g) / 2, (h - g) / 2);
    match b {
        Button::Minimize => s.fill_rect(x, y + g / 2, g, t, ink),
        Button::Maximize if restore => {
            let off = (2.0 * m.scale).round() as i32;
            let side = g - off;
            // Front window bottom-left, the visible L of the back window top-right.
            s.stroke_rect(x, y + off, side, side, t, ink);
            s.fill_rect(x + off, y, side, t, ink);
            s.fill_rect(x + g - t, y, t, side, ink);
            s.fill_rect(x + off, y, t, off, ink);
            s.fill_rect(x + side, y + side - t, off, t, ink);
        }
        Button::Maximize => s.stroke_rect(x, y, g, g, t, ink),
        Button::Close => s.draw_x_mark(x, y, g, g, 0, t, ink),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Buttons = Buttons { minimize: true, maximize: true };

    fn m2() -> Metrics {
        Metrics::new(2.0, 31)
    }

    fn look(w: i32) -> TitleLook {
        TitleLook {
            w, h: 60, text: "Window title — Вікно".into(), active: true, hung: false, maximized: false,
            buttons: ALL, hover: None, pressed: None, icon: None,
        }
    }

    fn at(s: &ShmSurface, x: i32, y: i32) -> Rgb {
        let o = ((y as u32 * s.width() + x as u32) * 4) as usize;
        let p = s.pixels();
        (p[o + 2], p[o + 1], p[o])
    }

    #[test]
    fn the_edge_magnet_reaches_the_same_logical_distance_at_every_scale() {
        let reach = |scale| Metrics::new(scale, 31).px(12);
        assert_eq!([1.0, 1.25, 1.5, 2.0, 3.0].map(reach), [12, 15, 18, 24, 36]);
        assert_eq!([1.0, 2.0].map(|s| Metrics::new(s, 31).px(0)), [0, 0], "off stays off");
        let wa = Rect::new(0, 0, 3840, 2080);
        let x = |scale, x| crate::snap::Magnet::default().pull(Rect::new(x, 300, 800, 600), &[wa], reach(scale));
        assert_eq!([x(1.0, 12), x(1.0, 13), x(1.0, -13)], [0, 13, -13]);
        assert_eq!([x(2.0, 13), x(2.0, 24), x(2.0, 25), x(2.0, -24), x(2.0, -25)], [0, 0, 25, 0, -25]);
    }

    #[test]
    fn metrics_at_200_and_100_percent() {
        let m = m2();
        assert_eq!((m.border, m.title, m.button_w), (2, 62, 92));
        assert_eq!(m.extents(true, false), Extents { left: 2, right: 2, top: 62, bottom: 2 });
        assert_eq!(m.extents(true, true), Extents { left: 0, right: 0, top: 62, bottom: 0 });
        assert_eq!(m.extents(false, false), Extents::NONE);
        assert_eq!(m.title_rect(800, m.extents(true, false)), (2, 2, 796, 60));
        assert_eq!(m.title_rect(800, m.extents(true, true)), (0, 0, 800, 62));
        let m1 = Metrics::new(1.0, 31);
        assert_eq!((m1.border, m1.title, m1.button_w), (1, 31, 46));
    }

    #[test]
    fn hit_regions() {
        let m = m2();
        let e = m.extents(true, false);
        let hit = |x, y| m.hit(x, y, (800, 600), e, ALL, true);
        let edge = |l, r, t, b| Hit::Edge(ResizeEdges::new(l, r, t, b));
        assert_eq!(hit(300, 30), Hit::Title);
        assert_eq!(hit(300, 300), Hit::None);
        assert_eq!(hit(790, 30), Hit::Button(Button::Close));
        assert_eq!(hit(798 - 92 - 1, 30), Hit::Button(Button::Maximize));
        assert_eq!(hit(798 - 2 * 92 - 1, 30), Hit::Button(Button::Minimize));
        assert_eq!(hit(798 - 3 * 92 - 1, 30), Hit::Title);
        assert_eq!(hit(0, 300), edge(true, false, false, false));
        assert_eq!(hit(799, 300), edge(false, true, false, false));
        assert_eq!(hit(400, 599), edge(false, false, false, true));
        assert_eq!(hit(400, 3), edge(false, false, true, false));
        assert_eq!(hit(0, 0), edge(true, false, true, false));
        assert_eq!(hit(799, 0), edge(false, true, true, false));
        assert_eq!(hit(0, 595), edge(true, false, false, true));
        assert_eq!(hit(790, 599), edge(false, true, false, true));
        assert_eq!(hit(780, 3), Hit::Button(Button::Close), "grip strip does not eat the buttons");
        assert_eq!(hit(800, 10), Hit::None);
        // Fixed-size windows have no resize edges, maximized ones none either.
        assert_eq!(m.hit(400, 3, (800, 600), e, ALL, false), Hit::Title);
        let max = m.extents(true, true);
        assert_eq!(m.hit(799, 0, (800, 600), max, ALL, true), Hit::Button(Button::Close));
        assert_eq!(m.hit(0, 0, (800, 600), max, ALL, true), Hit::Title);
        // Without maximize the minimize button moves next to close.
        let no_max = Buttons { minimize: true, maximize: false };
        assert_eq!(m.hit(798 - 92 - 1, 30, (800, 600), e, no_max, true), Hit::Button(Button::Minimize));
    }

    #[test]
    fn invisible_ring_resizes_from_outside_the_frame() {
        let m = m2();
        assert_eq!((m.ring, m.icon), (12, 32));
        assert_eq!(m.ring_rect(Rect::new(400, 300, 804, 664)), Rect::new(388, 288, 828, 688));
        let hit = |x, y| m.ring_hit(x, y, (804, 664));
        assert_eq!(hit(0, 300), ResizeEdges::new(true, false, false, false));
        assert_eq!(hit(827, 300), ResizeEdges::new(false, true, false, false));
        assert_eq!(hit(400, 11), ResizeEdges::new(false, false, true, false));
        assert_eq!(hit(400, 676), ResizeEdges::new(false, false, false, true));
        assert_eq!(hit(3, 3), ResizeEdges::new(true, false, true, false));
        assert_eq!(hit(30, 3), ResizeEdges::new(true, false, true, false));
        assert_eq!(hit(827, 660), ResizeEdges::new(false, true, false, true));
        // A tiny frame never drags two opposite edges at once.
        for x in 0..m.ring * 2 + 4 {
            for y in 0..m.ring * 2 + 4 {
                let e = m.ring_hit(x, y, (4, 4));
                assert!(!(e.left && e.right) && !(e.top && e.bottom), "{x},{y}");
            }
        }
    }

    #[test]
    fn icon_sits_left_of_the_title() {
        let (m, p) = (m2(), Palette::DARK);
        let icon = Icon::from_argb(1, 1, &[0xff11_22cc], 32).unwrap();
        let mut s = ShmSurface::new_offscreen(800, 60);
        draw(&mut s, None, &p, &m, &TitleLook { icon: Some(Arc::new(icon)), ..look(800) });
        assert_eq!(at(&s, 15, 30), p.title_active);
        assert_eq!((at(&s, 16, 14), at(&s, 47, 45)), ((0x11, 0x22, 0xcc), (0x11, 0x22, 0xcc)));
        assert_eq!((at(&s, 48, 30), at(&s, 20, 13)), (p.title_active, p.title_active));
    }

    #[test]
    fn resize_cursors_match_the_edges() {
        let c = |l, r, t, b| edge_cursor(ResizeEdges::new(l, r, t, b));
        assert_eq!(c(true, false, true, false), CursorKind::ResizeNWSE);
        assert_eq!(c(false, true, false, true), CursorKind::ResizeNWSE);
        assert_eq!(c(false, true, true, false), CursorKind::ResizeNESW);
        assert_eq!(c(true, false, false, true), CursorKind::ResizeNESW);
        assert_eq!(c(true, false, false, false), CursorKind::ResizeEW);
        assert_eq!(c(false, false, true, false), CursorKind::ResizeNS);
    }

    #[test]
    fn close_button_turns_red_on_hover_only() {
        let (m, p) = (m2(), Palette::DARK);
        let mut s = ShmSurface::new_offscreen(800, 60);
        let mut l = look(800);
        draw(&mut s, None, &p, &m, &l);
        assert_eq!(at(&s, 799, 0), p.title_active);
        l.hover = Some(Button::Close);
        draw(&mut s, None, &p, &m, &l);
        assert_eq!(at(&s, 799, 0), CLOSE_HOVER);
        assert_eq!(at(&s, 800 - 93, 0), p.title_active, "neighbour untouched");
        l.pressed = Some(Button::Close);
        draw(&mut s, None, &p, &m, &l);
        assert_eq!(at(&s, 799, 0), CLOSE_PRESSED);
        l.hover = Some(Button::Minimize);
        l.pressed = None;
        draw(&mut s, None, &p, &m, &l);
        assert_eq!(at(&s, 800 - 3 * 92, 0), p.hover);
        assert_eq!(at(&s, 799, 0), p.title_active);
    }

    #[test]
    fn maximize_glyph_changes_to_restore() {
        let (m, p) = (m2(), Palette::DARK);
        let cells = |maximized| {
            let mut s = ShmSurface::new_offscreen(800, 60);
            draw(&mut s, None, &p, &m, &TitleLook { maximized, ..look(800) });
            s.pixels().to_vec()
        };
        assert_ne!(cells(false), cells(true));
    }

    #[test]
    fn title_text_is_drawn_and_never_reaches_the_buttons() {
        let Some(mut t) = TextEngine::new(None) else { return };
        let (m, p) = (m2(), Palette::DARK);
        let mut s = ShmSurface::new_offscreen(500, 60);
        let l = TitleLook { text: "W".repeat(400), ..look(500) };
        draw(&mut s, Some(&mut t), &p, &m, &l);
        let lit = |x0: i32, x1: i32| (x0..x1).any(|x| (0..60).any(|y| at(&s, x, y) != p.title_active));
        let buttons = 500 - 3 * 92;
        assert!(lit(16, buttons - 16), "title text missing");
        assert!(!lit(buttons - 16, buttons), "text runs into the buttons");
        assert!(!lit(0, 14));
    }

    #[test]
    fn palettes_keep_titles_readable_and_borders_distinct() {
        use nfua_common_rs::modern_ui::ModernPaletteId;
        let mut all = vec![Palette::DARK, Palette::LIGHT];
        for id in ModernPaletteId::ALL {
            all.push(Palette::modern(&ModernTokens::for_palette(id, false, "#38bdf8")));
            all.push(Palette::modern(&ModernTokens::for_palette(id, true, "#38bdf8")));
        }
        for p in all {
            assert!(theme::contrast_ratio_rgb(p.text_active, p.title_active) >= 4.5, "{p:?}");
            assert!(theme::contrast_ratio_rgb(p.text_inactive, p.title_inactive) >= 4.5, "{p:?}");
            assert_ne!(p.border(true), p.border(false));
            assert_ne!(p.hover, p.title_active);
        }
        assert_eq!(pixel((0x12, 0x34, 0x56)), 0x123456);
    }

    #[test]
    fn format_title_appends_not_responding_without_duplicating() {
        assert_eq!(format_title("Notes", false), "Notes");
        assert_eq!(format_title("Notes", true), "Notes (Not Responding)");
        assert_eq!(format_title("", true), "(Not Responding)");
        assert_eq!(format_title("   ", true), "(Not Responding)");
        assert_eq!(
            format_title("Notes (Not Responding)", true),
            "Notes (Not Responding)"
        );
        assert_eq!(
            format_title("Notes (Not responding)", true),
            "Notes (Not responding)"
        );
    }

    #[test]
    fn hung_title_dims_and_desaturates_text() {
        let dark_dim = dim_hung_ink(Palette::DARK.text_active, Palette::DARK.title_active);
        assert_ne!(dark_dim, Palette::DARK.text_active);
        assert!(dark_dim.0 < Palette::DARK.text_active.0);
        assert!(theme::contrast_ratio_rgb(dark_dim, Palette::DARK.title_active) >= 4.5);

        let light_dim = dim_hung_ink(Palette::LIGHT.text_active, Palette::LIGHT.title_active);
        assert_ne!(light_dim, Palette::LIGHT.text_active);
        assert!(light_dim.0 > Palette::LIGHT.text_active.0);
        assert!(theme::contrast_ratio_rgb(light_dim, Palette::LIGHT.title_active) >= 4.5);

        // Saturated ink becomes desaturated when dimmed toward a neutral background.
        let sat_dim = dim_hung_ink((255, 60, 40), (20, 20, 20));
        assert_eq!(sat_dim.0, sat_dim.1);
        assert_eq!(sat_dim.1, sat_dim.2);

        // Rendered pixels differ between normal and hung title bars.
        let Some(mut t) = TextEngine::new(None) else { return };
        let (m, p) = (m2(), Palette::DARK);
        let mut s_ok = ShmSurface::new_offscreen(600, 60);
        let mut s_hung = ShmSurface::new_offscreen(600, 60);
        let normal = TitleLook { text: format_title("Editor", false), hung: false, ..look(600) };
        let frozen = TitleLook { text: format_title("Editor", true), hung: true, ..look(600) };
        draw(&mut s_ok, Some(&mut t), &p, &m, &normal);
        draw(&mut s_hung, Some(&mut t), &p, &m, &frozen);
        assert_ne!(s_ok.pixels(), s_hung.pixels());
    }
}
