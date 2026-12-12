//! Viewer state, input handling and painting. Knows nothing about the X11 connection, so
//! `--shot` and the window share exactly the same code.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::modern_ui::{self, ModernTokens};
use nfua_common_rs::scrollbar::{HScrollbar, VScrollbar};
use nfua_common_rs::shm_surface::{
    ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;

use crate::pdf::{self, DocLayout, PageCache, PdfInfo, Pixmap};
use crate::worker::{self, Notifier, RenderJob, Renderer, Searcher, UiEvent};

type Rgb = (u8, u8, u8);

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_KP_ADD: u32 = 0xffab;
const XK_KP_SUBTRACT: u32 = 0xffad;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_F3: u32 = 0xffc0;
const XK_F11: u32 = 0xffc8;

const FONT_PX: f32 = 13.0;
const TOOLBAR_H: f32 = 40.0;
const BUTTON_H: f32 = 28.0;
const PAGE_MARGIN: f32 = 16.0;
const PAGE_GAP: f32 = 12.0;
const WHEEL_STEP: f32 = 48.0;
const ARROW_STEP: f32 = 60.0;

const CACHE_PAGES: usize = 24;
const CACHE_BYTES: usize = 384 * 1024 * 1024;
/// Prefetch stops once the planned rasters would fill this much of the cache, so a prefetched
/// page never evicts one that is about to be needed.
const PREFETCH_BUDGET_BYTES: usize = CACHE_BYTES / 10 * 9;

fn raster_bytes((w, h): (u32, u32)) -> usize {
    (w.max(1) as usize).saturating_mul(h.max(1) as usize).saturating_mul(4)
}

/// Sizes for the on-screen rasters (unrotated pixels, full resolution in), all within
/// `ceiling` bytes together. When they do not fit, every page is lowered by the same factor,
/// taken from a ladder of 1/sqrt(2) steps so a small scroll does not re-render every page.
fn fit_visible_rasters(full: &[(u32, u32)], ceiling: usize) -> Vec<(u32, u32)> {
    let total = |v: &[(u32, u32)]| v.iter().fold(0usize, |a, &d| a.saturating_add(raster_bytes(d)));
    if total(full) <= ceiling {
        return full.to_vec();
    }
    let mut s = 1.0f64;
    loop {
        s *= std::f64::consts::FRAC_1_SQRT_2;
        let scaled: Vec<(u32, u32)> = full
            .iter()
            .map(|&(w, h)| (((w as f64 * s).floor() as u32).max(1), ((h as f64 * s).floor() as u32).max(1)))
            .collect();
        if total(&scaled) <= ceiling || scaled.iter().all(|&d| d == (1, 1)) {
            return scaled;
        }
    }
}

/// Pause before re-rendering while the zoom or window size is still changing.
const RERENDER_DELAY: Duration = Duration::from_millis(45);
/// Short throttle while actively dragging the scrollbar or panning across many pages.
const SCROLL_RENDER_DELAY: Duration = Duration::from_millis(35);
const TOAST_TIME: Duration = Duration::from_millis(3500);
const PRINT_PAUSE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Open,
    Prev,
    PageField,
    Next,
    ZoomOut,
    ZoomReset,
    ZoomIn,
    FitWidth,
    FitPage,
    Rotate,
    Invert,
    Find,
    Print,
    FindField,
    FindPrev,
    FindNext,
    FindClose,
}

/// Things only the window loop can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Quit,
    SetFullscreen(bool),
    PasteIntoFind,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ZoomMode {
    FitWidth,
    FitPage,
    Custom(f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Page,
    Find,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct LayoutKey {
    doc_serial: u64,
    pages: u32,
    sizes_rev: u64,
    mode: ZoomMode,
    rotation: u8,
    vp_w: i32,
    vp_h: i32,
    scale_bits: u32,
}

#[derive(Debug, Clone, Copy)]
struct ViewAnchor {
    page: u32,
    rel_x: f64,
    rel_y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Area {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

struct Drag {
    from: (i32, i32),
    scroll: (i32, i64),
}

/// Which scrollbar the pointer is on or dragging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bar {
    V,
    H,
}

struct Document {
    path: PathBuf,
    info: PdfInfo,
    /// Displayed size in points per page. Empty until the background scan finishes.
    sizes: Vec<(f32, f32)>,
    sizes_rev: u64,
    searcher: Searcher,
}

#[derive(Default)]
struct FindState {
    open: bool,
    query: String,
    hits: Vec<pdf::Match>,
    index: usize,
    /// The old query counts as selected: typing replaces it, Backspace clears it.
    replace_on_type: bool,
    serial: u64,
    pending: bool,
    error: Option<String>,
}

/// One decoded key press. `sym` is the layout-independent group-0 keysym.
#[derive(Debug, Clone, Copy)]
pub struct Key {
    pub sym: u32,
    pub ch: Option<char>,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

pub struct Viewer {
    scale: f32,
    text: TextEngine,
    tok: ModernTokens,
    w: i32,
    h: i32,

    notifier: Notifier,
    renderer: Renderer,
    cache: PageCache,
    failed: Vec<(u64, u32)>,
    rerender_at: Option<Instant>,
    /// Sign of the last vertical scroll (`1` down, `-1` up, `0` unknown): prefetch goes that way.
    scroll_dir: i8,

    doc: Option<Document>,
    doc_serial: u64,
    opening: Option<PathBuf>,
    start_page: u32,
    error: Option<String>,

    page: u32,
    rotation: u8,
    invert: bool,
    mode: ZoomMode,
    scroll_x: i32,
    scroll_y: i64,
    layout: DocLayout,
    layout_key: Option<LayoutKey>,

    focus: Option<Focus>,
    page_input: String,
    find: FindState,
    search_serial: Arc<AtomicU64>,

    hits: Vec<(Action, Area)>,
    hover: Option<Action>,
    drag: Option<Drag>,
    sb_drag: Option<(Bar, i32)>,
    sb_hovered: Option<Bar>,
    zoom_wheel: WheelCoalescer,

    toast: Option<(String, Instant)>,
    dialog_open: bool,
    print_ready_at: Option<Instant>,
    pub fullscreen: bool,
    pub effects: Vec<Effect>,
}

impl Viewer {
    pub fn new(text: TextEngine, notifier: Notifier, scale: f32, w: i32, h: i32) -> Self {
        let renderer = Renderer::new(&notifier);
        Self {
            scale,
            text,
            tok: ModernTokens::current(ThemeTarget::Apps),
            w,
            h,
            notifier,
            renderer,
            cache: PageCache::new(CACHE_PAGES, CACHE_BYTES),
            failed: Vec::new(),
            rerender_at: None,
            scroll_dir: 0,
            doc: None,
            doc_serial: 0,
            opening: None,
            start_page: 1,
            error: None,
            page: 1,
            rotation: 0,
            invert: false,
            mode: ZoomMode::FitWidth,
            scroll_x: 0,
            scroll_y: 0,
            layout: DocLayout::default(),
            layout_key: None,
            focus: None,
            page_input: String::new(),
            find: FindState::default(),
            search_serial: Arc::new(AtomicU64::new(0)),
            hits: Vec::new(),
            hover: None,
            drag: None,
            sb_drag: None,
            sb_hovered: None,
            zoom_wheel: WheelCoalescer::new(),
            toast: None,
            dialog_open: false,
            print_ready_at: None,
            fullscreen: false,
            effects: Vec::new(),
        }
    }

    pub fn reload_theme(&mut self) {
        self.tok = ModernTokens::current(ThemeTarget::Apps);
        self.text.reload_smoothing();
    }

    pub fn window_title(&self) -> String {
        let app_title = i18n::tr("PDF Viewer");
        let Some(doc) = &self.doc else {
            return app_title.to_string();
        };
        let file = file_label(&doc.path);
        if doc.info.title.is_empty() || doc.info.title == file {
            format!("{file} - {app_title}")
        } else {
            format!("{} ({file}) - {app_title}", doc.info.title)
        }
    }

    /// True once there is nothing left to wait for before taking a `--shot` picture.
    pub fn settled(&self) -> bool {
        if self.opening.is_some() {
            return false;
        }
        if self.doc.is_none() {
            return true;
        }
        let generation = self.cache.generation();
        let (first, last) = self.visible_page_range().unwrap_or((self.page, self.page));
        (first..=last)
            .all(|p| self.cache.has_current(p) || self.failed.contains(&(generation, p)))
    }

    pub fn wants_text(&self) -> bool {
        self.focus.is_some()
    }

    /// Page count and current page, for the `--shot` report.
    pub fn position(&self) -> (u32, u32) {
        (self.page, self.page_count())
    }

    pub fn last_error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    // -----------------------------------------------------------------------
    // Document
    // -----------------------------------------------------------------------

    pub fn open(&mut self, path: &Path, page: u32) {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.doc_serial += 1;
        self.renderer.set_document(&path);
        self.cache.clear();
        self.failed.clear();
        self.rerender_at = None;
        self.doc = None;
        self.error = None;
        self.drag = None;
        self.sb_drag = None;
        self.focus = None;
        self.find = FindState::default();
        self.page = 1;
        self.rotation = 0;
        self.scroll_x = 0;
        self.scroll_y = 0;
        self.layout = DocLayout::default();
        self.layout_key = None;
        self.start_page = page.max(1);
        self.opening = Some(path.clone());
        worker::load_document(path, self.doc_serial, self.notifier.clone());
    }

    fn page_count(&self) -> u32 {
        self.doc.as_ref().map_or(0, |d| d.info.pages)
    }

    /// Displayed size of a page in points, with the page's own rotation but not the user's.
    fn page_pt_unrotated(&self, page: u32) -> (f32, f32) {
        let Some(doc) = &self.doc else {
            return (612.0, 792.0);
        };
        doc.sizes
            .get(page.saturating_sub(1) as usize)
            .copied()
            .unwrap_or((doc.info.page_w_pt, doc.info.page_h_pt))
    }

    /// Displayed size of a page in points, including the user's rotation.
    fn page_pt(&self, page: u32) -> (f32, f32) {
        let size = self.page_pt_unrotated(page);
        if self.rotation % 2 == 1 {
            (size.1, size.0)
        } else {
            size
        }
    }

    fn goto(&mut self, page: u32) {
        self.ensure_layout();
        let page = page.clamp(1, self.page_count().max(1));
        self.page = page;
        self.scroll_y = self.layout.page_scroll_y(page, self.viewport().h);
        self.clamp_scroll();
        self.request_renders();
    }

    fn go_prev(&mut self) {
        if self.page > 1 {
            self.goto(self.page - 1);
        }
    }

    fn go_next(&mut self) {
        if self.page < self.page_count() {
            self.goto(self.page + 1);
        }
    }

    // -----------------------------------------------------------------------
    // Geometry
    // -----------------------------------------------------------------------

    fn px(&self, v: f32) -> i32 {
        (v * self.scale).round() as i32
    }

    fn viewport(&self) -> Area {
        let top = if self.fullscreen { 0 } else { self.px(TOOLBAR_H) };
        Area {
            x: 0,
            y: top,
            w: self.w.max(1),
            h: (self.h - top).max(1),
        }
    }

    fn zoom_for(&self, page: u32) -> f32 {
        let vp = self.viewport();
        let margins = 2 * self.px(PAGE_MARGIN);
        let (avail_w, avail_h) = (vp.w - margins, vp.h - margins);
        let pt = self.page_pt(page);
        match self.mode {
            ZoomMode::FitWidth => pdf::fit_width_zoom(pt.0, avail_w, self.scale),
            ZoomMode::FitPage => pdf::fit_page_zoom(pt, (avail_w, avail_h), self.scale),
            ZoomMode::Custom(z) => pdf::clamp_zoom(z),
        }
    }

    fn page_dims_for(&self, page: u32) -> (i32, i32) {
        let dpi = pdf::dpi_for_zoom(self.zoom_for(page), self.scale);
        pdf::page_px(self.page_pt(page), dpi)
    }

    fn current_layout_key(&self) -> LayoutKey {
        let vp = self.viewport();
        let (pages, sizes_rev) = self
            .doc
            .as_ref()
            .map_or((0, 0), |d| (d.info.pages, d.sizes_rev));
        LayoutKey {
            doc_serial: self.doc_serial,
            pages,
            sizes_rev,
            mode: self.mode,
            rotation: self.rotation,
            vp_w: vp.w,
            vp_h: vp.h,
            scale_bits: self.scale.to_bits(),
        }
    }

    fn ensure_layout(&mut self) {
        if self.layout_key != Some(self.current_layout_key()) {
            self.rebuild_layout();
        }
    }

    fn rebuild_layout(&mut self) {
        let key = self.current_layout_key();
        let count = self.page_count();
        let margin = self.px(PAGE_MARGIN);
        let gap = self.px(PAGE_GAP);
        if count == 0 {
            self.layout = DocLayout::default();
        } else {
            let has_sizes = self.doc.as_ref().is_some_and(|d| !d.sizes.is_empty());
            if !has_sizes {
                let dims = self.page_dims_for(1);
                self.layout = DocLayout::build(std::iter::repeat_n(dims, count as usize), margin, gap);
            } else {
                let dims = (1..=count).map(|p| self.page_dims_for(p));
                self.layout = DocLayout::build(dims, margin, gap);
            }
        }
        self.layout_key = Some(key);
    }

    fn max_scroll(&self) -> (i32, i64) {
        let vp = self.viewport();
        self.layout.max_scroll(vp.w, vp.h)
    }

    fn clamp_scroll(&mut self) {
        self.ensure_layout();
        let (mx, my) = self.max_scroll();
        self.scroll_x = self.scroll_x.clamp(0, mx);
        self.scroll_y = self.scroll_y.clamp(0, my);
    }

    fn sync_current_page(&mut self) {
        let count = self.page_count();
        if count == 0 {
            self.page = 1;
            return;
        }
        let vp = self.viewport();
        if self.max_scroll().1 == 0 {
            self.page = self.page.clamp(1, count);
        } else {
            self.page = self.layout.current_page(self.scroll_y, vp.h);
        }
    }

    fn visible_page_range(&self) -> Option<(u32, u32)> {
        let vp = self.viewport();
        let eff_y = self.layout.effective_scroll_y(self.scroll_y, vp.h);
        self.layout.visible_range(eff_y, vp.h, 0)
    }

    fn is_page_visible(&self, page: u32) -> bool {
        self.visible_page_range()
            .is_some_and(|(first, last)| (first..=last).contains(&page))
    }

    fn page_area_for(&self, page: u32) -> Option<Area> {
        let g = self.layout.page(page)?;
        let vp = self.viewport();
        let eff_y = self.layout.effective_scroll_y(self.scroll_y, vp.h);
        let x = self.layout.page_x(g.w, vp.x, vp.w, self.scroll_x);
        let y = (i64::from(vp.y) + (g.y - eff_y))
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        Some(Area {
            x,
            y,
            w: g.w,
            h: g.h,
        })
    }

    fn capture_anchor(&self, anchor: Option<(i32, i32)>) -> Option<(ViewAnchor, (i32, i32))> {
        if self.layout.pages.is_empty() {
            return None;
        }
        let vp = self.viewport();
        let (ax, ay) = anchor.unwrap_or((vp.x + vp.w / 2, vp.y + vp.h / 2));
        let eff_y = self.layout.effective_scroll_y(self.scroll_y, vp.h);
        let doc_y = eff_y + i64::from(ay - vp.y);
        let (page, rel_y) = self.layout.anchor_at(doc_y)?;
        let g = self.layout.page(page)?;
        let page_x = self.layout.page_x(g.w, vp.x, vp.w, self.scroll_x);
        let rel_x = ((ax - page_x) as f64 / f64::from(g.w.max(1))).clamp(0.0, 1.0);
        Some((ViewAnchor { page, rel_x, rel_y }, (ax, ay)))
    }

    fn restore_anchor(&mut self, anchor: ViewAnchor, target_pos: (i32, i32)) {
        let Some(g) = self.layout.page(anchor.page) else {
            self.clamp_scroll();
            self.sync_current_page();
            return;
        };
        let vp = self.viewport();
        let (ax, ay) = target_pos;
        let new_doc_y = g.y + (anchor.rel_y * f64::from(g.h)).round() as i64;
        self.scroll_y = new_doc_y - i64::from(ay - vp.y);
        let page_left = self.layout.margin + (self.layout.max_page_w - g.w) / 2;
        let new_canvas_x = page_left + (anchor.rel_x * f64::from(g.w)).round() as i32;
        self.scroll_x = new_canvas_x - (ax - vp.x);
        self.clamp_scroll();
        self.sync_current_page();
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        if (w, h) == (self.w, self.h) {
            return;
        }
        self.ensure_layout();
        let anchor = self.capture_anchor(None).map(|(a, _)| a);
        let page = self.page;
        let aligned_top = self.mode == ZoomMode::FitPage
            && (self.scroll_y - self.layout.page_scroll_y(page, self.viewport().h)).abs() <= 2;
        self.w = w;
        self.h = h;
        self.layout_changed(anchor, aligned_top, page);
    }

    pub fn set_fullscreen(&mut self, on: bool) {
        if self.fullscreen != on {
            self.ensure_layout();
            let anchor = self.capture_anchor(None).map(|(a, _)| a);
            let page = self.page;
            let aligned_top = self.mode == ZoomMode::FitPage
                && (self.scroll_y - self.layout.page_scroll_y(page, self.viewport().h)).abs() <= 2;
            self.fullscreen = on;
            self.layout_changed(anchor, aligned_top, page);
        }
    }

    /// The viewport changed: fitted pages get a new resolution, the rest only a new place.
    fn layout_changed(&mut self, anchor: Option<ViewAnchor>, aligned_top: bool, page: u32) {
        self.rebuild_layout();
        if aligned_top {
            self.scroll_x = 0;
            self.scroll_y = self.layout.page_scroll_y(page, self.viewport().h);
            self.clamp_scroll();
            self.page = page.clamp(1, self.page_count().max(1));
        } else if let Some(a) = anchor {
            let vp = self.viewport();
            self.restore_anchor(a, (vp.x + vp.w / 2, vp.y + vp.h / 2));
        } else {
            self.clamp_scroll();
            self.sync_current_page();
        }
        if !matches!(self.mode, ZoomMode::Custom(_)) {
            self.invalidate(Some(RERENDER_DELAY));
        } else {
            self.request_renders();
        }
    }

    // -----------------------------------------------------------------------
    // Rendering requests
    // -----------------------------------------------------------------------

    /// Start a new raster generation, either now or after a short pause.
    fn invalidate(&mut self, delay: Option<Duration>) {
        if self.doc.is_none() {
            return;
        }
        self.cache.bump_generation();
        self.failed.clear();
        match delay {
            Some(d) => {
                // Stop outdated renders right away, start the new ones after the pause.
                self.renderer.request(Vec::new(), self.invert);
                self.rerender_at = Some(Instant::now() + d);
            }
            None => self.request_renders(),
        }
    }

    /// Priority-ordered `(page, is_visible)` list: visible pages closest to `self.page` first,
    /// followed by up to 2 prefetch neighbours ahead and behind, in the scroll direction first.
    fn planned_render_pages(&self) -> Vec<(u32, bool)> {
        let count = self.page_count();
        if count == 0 {
            return Vec::new();
        }
        let (first_vis, last_vis) = self
            .visible_page_range()
            .unwrap_or((self.page.clamp(1, count), self.page.clamp(1, count)));
        let center = self.page.clamp(first_vis, last_vis);
        let mut plan = Vec::with_capacity((last_vis - first_vis + 5) as usize);
        plan.push((center, true));
        for d in 1..=(last_vis - first_vis) {
            if center + d <= last_vis {
                plan.push((center + d, true));
            }
            if center >= first_vis + d {
                plan.push((center - d, true));
            }
        }
        let (a1, a2) = (last_vis.saturating_add(1), last_vis.saturating_add(2));
        let (b1, b2) = (first_vis.saturating_sub(1), first_vis.saturating_sub(2));
        let prefetch = match self.scroll_dir {
            d if d > 0 => [a1, a2, b1, b2],
            d if d < 0 => [b1, b2, a1, a2],
            _ => [a1, b1, a2, b2],
        };
        for p in prefetch {
            if p >= 1
                && p <= count
                && plan.len() < CACHE_PAGES
                && !plan.iter().any(|&(ep, _)| ep == p)
            {
                plan.push((p, false));
            }
        }
        plan
    }

    fn schedule_scroll_renders(&mut self) {
        if self.doc.is_none() {
            return;
        }
        let all_visible_cached = self
            .visible_page_range()
            .is_some_and(|(a, b)| (a..=b).all(|p| self.cache.has_current(p)));
        if all_visible_cached {
            self.request_renders();
        } else {
            self.rerender_at
                .get_or_insert_with(|| Instant::now() + SCROLL_RENDER_DELAY);
        }
    }

    fn request_renders(&mut self) {
        self.rerender_at = None;
        if self.doc.is_none() {
            return;
        }
        self.ensure_layout();
        let jobs = self.render_jobs();
        self.renderer.request(jobs, self.invert);
    }

    /// The rasters to render now. On-screen pages always fit the cache ceiling together (at a
    /// lower resolution when they must, back to full once there is room); prefetch only fills
    /// what is left of the prefetch budget, at full resolution.
    fn render_jobs(&self) -> Vec<RenderJob> {
        let generation = self.cache.generation();
        let plan = self.planned_render_pages();
        let full: Vec<(u32, bool, (u32, u32))> = plan
            .iter()
            .map(|&(page, is_visible)| {
                let pt = self.page_pt(page);
                let dpi = pdf::raster_dpi(pt, pdf::dpi_for_zoom(self.zoom_for(page), self.scale));
                let (uw, uh) = pdf::page_px(self.page_pt_unrotated(page), dpi);
                (page, is_visible, (uw.max(1) as u32, uh.max(1) as u32))
            })
            .collect();
        let visible_full: Vec<(u32, u32)> = full.iter().filter(|f| f.1).map(|f| f.2).collect();
        let visible_fit = fit_visible_rasters(&visible_full, CACHE_BYTES);
        let mut planned_bytes = visible_fit.iter().fold(0usize, |a, &d| a.saturating_add(raster_bytes(d)));
        let mut fitted = visible_fit.into_iter();
        let mut jobs = Vec::with_capacity(full.len());
        for (page, is_visible, dims) in full {
            let (w, h) = if is_visible {
                fitted.next().unwrap_or(dims)
            } else {
                if dims.0 as f32 * dims.1 as f32 > pdf::MAX_PREFETCH_PX {
                    continue;
                }
                let next = planned_bytes.saturating_add(raster_bytes(dims));
                if next > PREFETCH_BUDGET_BYTES {
                    continue;
                }
                planned_bytes = next;
                dims
            };
            if self.failed.contains(&(generation, page)) {
                continue;
            }
            let done = if is_visible {
                self.cache.current_target(page) == Some((w, h))
            } else {
                self.cache.has_current(page)
            };
            if done {
                continue;
            }
            jobs.push(RenderJob {
                generation,
                page,
                rotation: self.rotation,
                width_px: w,
                height_px: h,
            });
        }
        jobs
    }

    /// Handle a background result. Returns `true` when the window needs a repaint.
    pub fn on_event(&mut self, ev: UiEvent) -> bool {
        match ev {
            UiEvent::Opened { doc, result } => {
                if doc != self.doc_serial {
                    return false;
                }
                let Some(path) = self.opening.take() else {
                    return false;
                };
                match result {
                    Ok(info) => {
                        let searcher = Searcher::new(path.clone(), Arc::clone(&self.search_serial));
                        self.doc = Some(Document {
                            path,
                            info,
                            sizes: Vec::new(),
                            sizes_rev: 0,
                            searcher,
                        });
                        self.rebuild_layout();
                        self.goto(self.start_page);
                    }
                    Err(e) => self.error = Some(format!("{}: {e}", file_label(&path))),
                }
                true
            }
            UiEvent::PageSizes { doc, sizes } => {
                if doc != self.doc_serial {
                    return false;
                }
                let Some(d) = self.doc.as_ref() else {
                    return false;
                };
                let first = (d.info.page_w_pt, d.info.page_h_pt);
                let mixed = sizes.iter().any(|&s| s != first);
                let page = self.page;
                let vp = self.viewport();
                let aligned_top = (self.scroll_y - self.layout.page_scroll_y(page, vp.h)).abs() <= 2;
                let anchor = self.capture_anchor(None);
                if let Some(d) = self.doc.as_mut() {
                    d.sizes = sizes;
                    d.sizes_rev += 1;
                }
                if mixed {
                    self.rebuild_layout();
                    if aligned_top {
                        self.scroll_y = self.layout.page_scroll_y(page, self.viewport().h);
                        self.clamp_scroll();
                        self.page = page.clamp(1, self.page_count().max(1));
                    } else if let Some((a, pos)) = anchor {
                        self.restore_anchor(a, pos);
                    } else {
                        self.clamp_scroll();
                        self.sync_current_page();
                    }
                    self.invalidate(None);
                }
                mixed
            }
            UiEvent::Rendered { job, result } => {
                if job.generation != self.cache.generation() {
                    return false;
                }
                match result {
                    Ok(pix) => {
                        let keep = self.visible_page_range().unwrap_or((self.page, self.page));
                        let target = (job.width_px, job.height_px);
                        if !self.cache.insert_target(job.generation, job.rotation, job.page, target, pix, keep) {
                            // Larger than the whole cache: asking again would loop.
                            self.failed.push((job.generation, job.page));
                        }
                        if self.cache.take_dropped_visible() {
                            // An on-screen raster made room: plan its page again shortly.
                            self.rerender_at
                                .get_or_insert_with(|| Instant::now() + SCROLL_RENDER_DELAY);
                        }
                    }
                    Err(e) => {
                        self.failed.push((job.generation, job.page));
                        if job.page == self.page {
                            self.show_toast(e);
                        }
                    }
                }
                self.is_page_visible(job.page)
            }
            UiEvent::SearchDone { serial, result } => {
                if serial != self.find.serial || !self.find.pending {
                    return false;
                }
                self.find.pending = false;
                match result {
                    Ok(hits) => {
                        // First match on the visible page or after it, else wrap to the start.
                        let idx = hits.partition_point(|m| m.page < self.page);
                        self.find.index = if idx < hits.len() { idx } else { 0 };
                        self.find.hits = hits;
                        self.show_match();
                    }
                    Err(e) => self.find.error = Some(e),
                }
                true
            }
            UiEvent::FilePicked(result) => {
                self.dialog_open = false;
                match result {
                    Ok(Some(path)) => self.open(&path, 1),
                    Ok(None) => return false,
                    Err(e) => self.show_toast(e),
                }
                true
            }
            UiEvent::PrintDone(message) => {
                self.show_toast(message);
                true
            }
        }
    }

    fn show_toast(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now() + TOAST_TIME));
    }

    /// Run due timers. Returns whether to repaint and when to call again.
    pub fn tick(&mut self) -> (bool, Option<Instant>) {
        let now = Instant::now();
        let mut dirty = false;
        if self.rerender_at.is_some_and(|t| now >= t) {
            self.request_renders();
        }
        if self.toast.as_ref().is_some_and(|(_, until)| now >= *until) {
            self.toast = None;
            dirty = true;
        }
        let toast_at = self.toast.as_ref().map(|(_, until)| *until);
        let next = [self.rerender_at, toast_at].into_iter().flatten().min();
        (dirty, next)
    }

    // -----------------------------------------------------------------------
    // Commands
    // -----------------------------------------------------------------------

    fn set_mode(&mut self, mode: ZoomMode, anchor: Option<(i32, i32)>, delay: Option<Duration>) {
        if self.mode == mode {
            return;
        }
        self.ensure_layout();
        let current_page = self.page;
        let saved = self.capture_anchor(anchor);
        self.mode = mode;
        self.rebuild_layout();
        if mode == ZoomMode::FitPage && anchor.is_none() {
            self.scroll_x = 0;
            self.scroll_y = self.layout.page_scroll_y(current_page, self.viewport().h);
            self.clamp_scroll();
            self.page = current_page.clamp(1, self.page_count().max(1));
        } else if let Some((a, pos)) = saved {
            self.restore_anchor(a, pos);
        } else {
            self.clamp_scroll();
            self.sync_current_page();
        }
        self.invalidate(delay);
    }

    fn zoom_step(&mut self, dir: i32, anchor: Option<(i32, i32)>) {
        if self.doc.is_some() {
            let current = self.zoom_for(self.page);
            let zoom = pdf::step_zoom(current, dir);
            if (zoom - current).abs() > 0.001 {
                self.set_mode(ZoomMode::Custom(zoom), anchor, Some(RERENDER_DELAY));
            }
        }
    }

    fn enabled(&self, action: Action) -> bool {
        match action {
            Action::Open => true,
            Action::Prev => self.page > 1,
            Action::Next => self.page < self.page_count(),
            Action::FindPrev | Action::FindNext => !self.find.hits.is_empty(),
            Action::FindField | Action::FindClose => true,
            _ => self.doc.is_some(),
        }
    }

    fn run(&mut self, action: Action) {
        if !self.enabled(action) {
            return;
        }
        if action != Action::PageField && self.focus == Some(Focus::Page) {
            self.focus = None;
        }
        match action {
            Action::Open => {
                if !self.dialog_open {
                    self.dialog_open = true;
                    let dir = self
                        .doc
                        .as_ref()
                        .and_then(|d| d.path.parent())
                        .map(Path::to_path_buf);
                    worker::pick_file(dir, self.notifier.clone());
                }
            }
            Action::Prev => self.go_prev(),
            Action::Next => self.go_next(),
            Action::PageField => {
                self.focus = Some(Focus::Page);
                self.page_input.clear();
            }
            Action::ZoomOut => self.zoom_step(-1, None),
            Action::ZoomIn => self.zoom_step(1, None),
            Action::ZoomReset => self.set_mode(ZoomMode::Custom(1.0), None, None),
            Action::FitWidth => self.set_mode(ZoomMode::FitWidth, None, None),
            Action::FitPage => self.set_mode(ZoomMode::FitPage, None, None),
            Action::Rotate => self.rotate(1),
            Action::Invert => {
                // Cached pages flip in place when painted. Pending ones are flipped then too.
                self.invert = !self.invert;
            }
            Action::Find => {
                if self.find.open {
                    self.close_find();
                } else {
                    self.open_find();
                }
            }
            Action::FindField => {
                self.focus = Some(Focus::Find);
                self.find.replace_on_type = false;
            }
            Action::FindPrev => self.step_match(-1),
            Action::FindNext => self.step_match(1),
            Action::FindClose => self.close_find(),
            Action::Print => {
                // A held Ctrl+P must not flood the printer queue.
                let now = Instant::now();
                if self.print_ready_at.is_some_and(|t| now < t) {
                    return;
                }
                self.print_ready_at = Some(now + PRINT_PAUSE);
                if let Some(doc) = &self.doc {
                    worker::print_file(doc.path.clone(), self.notifier.clone());
                }
            }
        }
    }

    /// Rotate clockwise by `quarters` * 90 degrees (3 = counter-clockwise).
    fn rotate(&mut self, quarters: u8) {
        if self.doc.is_none() {
            return;
        }
        let page = self.page;
        self.rotation = (self.rotation + quarters) % 4;
        self.rebuild_layout();
        self.scroll_x = 0;
        self.scroll_y = self.layout.page_scroll_y(page, self.viewport().h);
        self.clamp_scroll();
        self.page = page.clamp(1, self.page_count().max(1));
        self.invalidate(None);
    }

    /// Show and focus the find bar. An earlier query stays, selected, so typing replaces it.
    fn open_find(&mut self) {
        self.find.open = true;
        self.focus = Some(Focus::Find);
        self.find.replace_on_type = !self.find.query.is_empty();
    }

    /// Ctrl+F: open the find bar, or move the focus back into it. Only a focused bar closes.
    fn find_shortcut(&mut self) {
        if !self.enabled(Action::Find) {
            return;
        }
        if self.focus == Some(Focus::Page) {
            self.focus = None;
        }
        if self.find.open && self.focus == Some(Focus::Find) {
            self.close_find();
        } else {
            self.open_find();
        }
    }

    fn close_find(&mut self) {
        self.find.open = false;
        self.find.replace_on_type = false;
        if self.focus == Some(Focus::Find) {
            self.focus = None;
        }
    }

    fn query_changed(&mut self) {
        self.find.hits.clear();
        self.find.index = 0;
        self.find.error = None;
        self.find.pending = false;
        if self.find.query.trim().is_empty() {
            self.search_serial.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        if let Some(doc) = &self.doc {
            self.find.serial = doc.searcher.start(self.find.query.clone(), &self.notifier);
            self.find.pending = true;
        }
    }

    fn step_match(&mut self, dir: i32) {
        let n = self.find.hits.len();
        if n > 0 {
            let back = if dir < 0 { n - 1 } else { 1 };
            self.find.index = (self.find.index + back) % n;
            self.show_match();
        }
    }

    /// Go to the current match and scroll it into view, clear of the find bar.
    fn show_match(&mut self) {
        let Some(page) = self.find.hits.get(self.find.index).map(|m| m.page) else {
            return;
        };
        self.ensure_layout();
        if !self.is_page_visible(page) {
            self.goto(page);
        }
        let Some(rect) = self.match_rects(self.find.index).into_iter().reduce(|a, b| Area {
            x: a.x.min(b.x),
            y: a.y.min(b.y),
            w: (a.x + a.w).max(b.x + b.w) - a.x.min(b.x),
            h: (a.y + a.h).max(b.y + b.h) - a.y.min(b.y),
        }) else {
            return;
        };
        let vp = self.viewport();
        let covered = if self.find.open { self.find_bar_bottom() } else { vp.y };
        let top = covered + self.px(8.0);
        let bottom = vp.y + vp.h - self.px(24.0);
        if rect.y < top || rect.y + rect.h > bottom {
            // Place the match a third of the way down the free space.
            let want = top + (bottom - top - rect.h).max(0) / 3;
            self.scroll_y += i64::from(rect.y - want);
        }
        let (left, right) = (vp.x + self.px(24.0), vp.x + vp.w - self.px(24.0));
        if rect.x < left || rect.x + rect.w > right {
            self.scroll_x += rect.x - (left + (right - left - rect.w).max(0) / 2);
        }
        self.clamp_scroll();
        self.page = page.clamp(1, self.page_count().max(1));
        self.request_renders();
    }

    /// Screen rectangles of the words of match `index` on its page.
    fn match_rects(&self, index: usize) -> Vec<Area> {
        let Some(m) = self.find.hits.get(index) else {
            return Vec::new();
        };
        let Some(area) = self.page_area_for(m.page) else {
            return Vec::new();
        };
        let size = self.page_pt_unrotated(m.page);
        let pad = self.px(1.0);
        m.rects
            .iter()
            .map(|&r| {
                let [x0, y0, x1, y1] = pdf::rotate_unit_rect(r, size, self.rotation);
                let sx = |f: f32| area.x + (f * area.w as f32).round() as i32;
                let sy = |f: f32| area.y + (f * area.h as f32).round() as i32;
                Area {
                    x: sx(x0) - pad,
                    y: sy(y0) - pad,
                    w: (sx(x1) - sx(x0)).max(1) + 2 * pad,
                    h: (sy(y1) - sy(y0)).max(1) + 2 * pad,
                }
            })
            .collect()
    }

    /// Lowest pixel row covered by the floating find bar.
    fn find_bar_bottom(&self) -> i32 {
        let vp = self.viewport();
        vp.y + self.px(6.0) + self.px(BUTTON_H) + 2 * self.px(6.0)
    }

    pub fn paste_into_find(&mut self, text: &str) {
        if std::mem::take(&mut self.find.replace_on_type) {
            self.find.query.clear();
        }
        let room = 200usize.saturating_sub(self.find.query.chars().count());
        let clean: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(200)
            .collect();
        self.find.query.extend(clean.trim().chars().take(room));
        self.query_changed();
    }

    fn find_status(&self) -> String {
        if let Some(e) = &self.find.error {
            e.clone()
        } else if self.find.query.trim().is_empty() {
            String::new()
        } else if self.find.pending {
            i18n::tr("Searching…").to_string()
        } else if let Some(m) = self.find.hits.get(self.find.index) {
            let page = m.page;
            if i18n::current_locale() == "en" {
                format!("Match {}/{} (p.{page})", self.find.index + 1, self.find.hits.len())
            } else {
                format!(
                    "{}/{} ({} {page})",
                    self.find.index + 1,
                    self.find.hits.len(),
                    i18n::tr("Page")
                )
            }
        } else {
            i18n::tr("No matches").to_string()
        }
    }

    // -----------------------------------------------------------------------
    // Input. Every handler returns `true` when the window needs a repaint.
    // -----------------------------------------------------------------------

    pub fn on_key(&mut self, key: Key) -> bool {
        if key.ctrl && !key.alt {
            return self.on_shortcut(key);
        }
        if key.alt {
            return false;
        }
        match key.sym {
            XK_F11 => {
                self.effects.push(Effect::SetFullscreen(!self.fullscreen));
                return true;
            }
            XK_F3 => {
                if self.find.open {
                    self.step_match(if key.shift { -1 } else { 1 });
                } else if self.enabled(Action::Find) {
                    self.open_find();
                }
                return true;
            }
            XK_ESCAPE => {
                if self.focus == Some(Focus::Page) {
                    self.focus = None;
                } else if self.find.open {
                    self.close_find();
                } else if self.fullscreen {
                    self.effects.push(Effect::SetFullscreen(false));
                }
                return true;
            }
            _ => {}
        }
        match self.focus {
            Some(Focus::Page) => self.on_page_field_key(key),
            Some(Focus::Find) => self.on_find_key(key),
            None => self.on_view_key(key),
        }
    }

    fn on_shortcut(&mut self, key: Key) -> bool {
        let action = match char::from_u32(key.sym) {
            Some('q') => {
                self.effects.push(Effect::Quit);
                return false;
            }
            Some('v') if self.focus == Some(Focus::Find) => {
                self.effects.push(Effect::PasteIntoFind);
                return false;
            }
            Some('o') => Action::Open,
            Some('r' | 'R') if key.shift => {
                self.rotate(3);
                return true;
            }
            Some('r' | 'R') => Action::Rotate,
            Some('i') => Action::Invert,
            Some('f') => {
                self.find_shortcut();
                return true;
            }
            Some('p') => Action::Print,
            Some('=' | '+') => Action::ZoomIn,
            Some('-') => Action::ZoomOut,
            Some('0') => Action::ZoomReset,
            _ if key.sym == XK_KP_ADD => Action::ZoomIn,
            _ if key.sym == XK_KP_SUBTRACT => Action::ZoomOut,
            _ => return false,
        };
        self.run(action);
        true
    }

    fn on_page_field_key(&mut self, key: Key) -> bool {
        match key.sym {
            XK_RETURN | XK_KP_ENTER => {
                if let Ok(n) = self.page_input.parse::<u32>() {
                    self.goto(n);
                }
                self.focus = None;
            }
            XK_BACKSPACE => {
                self.page_input.pop();
            }
            _ => match key.ch {
                Some(c) if c.is_ascii_digit() && self.page_input.len() < 7 => self.page_input.push(c),
                _ => return false,
            },
        }
        true
    }

    fn on_find_key(&mut self, key: Key) -> bool {
        match key.sym {
            XK_RETURN | XK_KP_ENTER => self.step_match(if key.shift { -1 } else { 1 }),
            XK_PAGE_UP | XK_PAGE_DOWN => return self.on_view_key(key),
            XK_BACKSPACE => {
                let replace = std::mem::take(&mut self.find.replace_on_type);
                let changed = if replace {
                    self.find.query.clear();
                    true
                } else {
                    self.find.query.pop().is_some()
                };
                if changed {
                    self.query_changed();
                }
            }
            _ => match key.ch {
                Some(c) if !c.is_control() => {
                    if std::mem::take(&mut self.find.replace_on_type) {
                        self.find.query.clear();
                    }
                    if self.find.query.chars().count() < 200 {
                        self.find.query.push(c);
                        self.query_changed();
                    }
                }
                _ => return false,
            },
        }
        true
    }

    fn current_page_fits_vertically(&self) -> bool {
        let vp = self.viewport();
        let margins = 2 * self.px(PAGE_MARGIN);
        self.layout
            .page(self.page)
            .is_some_and(|g| g.h + margins <= vp.h + 1)
    }

    fn on_view_key(&mut self, key: Key) -> bool {
        if self.doc.is_none() {
            return false;
        }
        self.ensure_layout();
        let screen = (self.viewport().h * 9 / 10).max(1);
        let line = self.px(ARROW_STEP);
        let step_by_page = self.mode == ZoomMode::FitPage || self.current_page_fits_vertically();
        match key.sym {
            XK_PAGE_DOWN => {
                if step_by_page {
                    self.go_next();
                } else {
                    self.scroll_by(0, i64::from(screen));
                }
            }
            XK_PAGE_UP => {
                if step_by_page {
                    self.go_prev();
                } else {
                    self.scroll_by(0, -i64::from(screen));
                }
            }
            XK_SPACE => {
                if step_by_page {
                    if key.shift {
                        self.go_prev();
                    } else {
                        self.go_next();
                    }
                } else {
                    let dy = if key.shift { -screen } else { screen };
                    self.scroll_by(0, i64::from(dy));
                }
            }
            XK_DOWN => {
                self.scroll_by(0, i64::from(line));
            }
            XK_UP => {
                self.scroll_by(0, -i64::from(line));
            }
            XK_RIGHT => self.go_next(),
            XK_LEFT => self.go_prev(),
            XK_HOME => self.goto(1),
            XK_END => self.goto(self.page_count()),
            XK_KP_ADD => self.zoom_step(1, None),
            XK_KP_SUBTRACT => self.zoom_step(-1, None),
            _ => return false,
        }
        true
    }

    /// Scroll continuously across the whole document and keep `self.page` and renders in sync.
    fn scroll_by(&mut self, dx: i32, dy: i64) -> bool {
        let before = (self.scroll_x, self.scroll_y);
        self.scroll_x = self.scroll_x.saturating_add(dx);
        self.scroll_y = self.scroll_y.saturating_add(dy);
        self.clamp_scroll();
        if before == (self.scroll_x, self.scroll_y) {
            return false;
        }
        if dy != 0 {
            self.scroll_dir = if dy > 0 { 1 } else { -1 };
            self.sync_current_page();
            // Debounced: a wheel or key-repeat burst must not restart the renderer per event.
            self.schedule_scroll_renders();
        }
        true
    }

    /// Wheel buttons 4-7. Vertical wheel scrolls continuously across all pages; Ctrl+Wheel zooms.
    pub fn on_wheel(&mut self, button: u8, pos: (i32, i32), ctrl: bool, shift: bool, time: u32) -> bool {
        if self.doc.is_none() {
            return false;
        }
        let Some(dir) = WheelCoalescer::dir_from_button(button) else {
            return false;
        };
        if ctrl {
            if button > 5 || !self.zoom_wheel.accept(dir, time) {
                return false;
            }
            self.zoom_step(dir, Some(pos));
            return true;
        }
        let step = self.px(WHEEL_STEP);
        if button > 5 || shift {
            let right = button == 7 || button == 5;
            return self.scroll_by(if right { step } else { -step }, 0);
        }
        let dy = -i64::from(dir) * i64::from(step);
        self.scroll_by(0, dy)
    }

    pub fn on_press(&mut self, x: i32, y: i32) -> bool {
        // The find bar floats above the page and was added last, so search backwards.
        if let Some(action) = self.action_at(x, y) {
            self.run(action);
            return true;
        }
        let had_focus = self.focus.take().is_some();
        if let Some((sb, max_y)) = self.vscrollbar_with_max() {
            if let Some((grab, jumped)) = sb.on_press(x, y) {
                self.sb_drag = Some((Bar::V, grab));
                self.sb_hovered = Some(Bar::V);
                if let Some(ny) = jumped {
                    self.scroll_y = map_vbar_scroll(ny, sb.max_scroll, max_y);
                    self.clamp_scroll();
                    self.sync_current_page();
                    self.request_renders();
                }
                return true;
            }
        }
        if let Some(sb) = self.hscrollbar() {
            if let Some((grab, jumped)) = sb.on_press(x, y) {
                self.sb_drag = Some((Bar::H, grab));
                self.sb_hovered = Some(Bar::H);
                if let Some(nx) = jumped {
                    self.scroll_x = nx;
                    self.clamp_scroll();
                }
                return true;
            }
        }
        if self.doc.is_some() && self.viewport().contains(x, y) && self.max_scroll() != (0, 0) {
            self.drag = Some(Drag {
                from: (x, y),
                scroll: (self.scroll_x, self.scroll_y),
            });
        }
        had_focus
    }

    pub fn on_release(&mut self) -> bool {
        let was_drag = self.drag.take().is_some();
        let was_sb = self.sb_drag.take().is_some();
        if was_drag || was_sb {
            self.request_renders();
        }
        was_sb
    }

    pub fn on_motion(&mut self, x: i32, y: i32) -> bool {
        if let Some((bar, grab)) = self.sb_drag {
            let before = (self.scroll_x, self.scroll_y);
            match bar {
                Bar::V => match self.vscrollbar_with_max() {
                    Some((sb, max_y)) => {
                        let ny = sb.drag_scroll(y, grab);
                        self.scroll_y = map_vbar_scroll(ny, sb.max_scroll, max_y);
                    }
                    None => return false,
                },
                Bar::H => match self.hscrollbar() {
                    Some(sb) => self.scroll_x = sb.drag_scroll(x, grab),
                    None => return false,
                },
            }
            self.clamp_scroll();
            if before != (self.scroll_x, self.scroll_y) {
                if bar == Bar::V {
                    self.sync_current_page();
                    self.schedule_scroll_renders();
                }
                return true;
            }
            return false;
        }
        if let Some(drag) = &self.drag {
            let before = (self.scroll_x, self.scroll_y);
            self.scroll_x = drag.scroll.0 + drag.from.0 - x;
            self.scroll_y = drag.scroll.1 + i64::from(drag.from.1 - y);
            self.clamp_scroll();
            if before != (self.scroll_x, self.scroll_y) {
                self.sync_current_page();
                self.schedule_scroll_renders();
                return true;
            }
            return false;
        }
        let hover = self.action_at(x, y);
        let sb_hov = if hover.is_some() {
            None
        } else if self.vscrollbar().is_some_and(|sb| sb.hit_track(x, y)) {
            Some(Bar::V)
        } else if self.hscrollbar().is_some_and(|sb| sb.hit_track(x, y)) {
            Some(Bar::H)
        } else {
            None
        };
        let changed = hover != self.hover || sb_hov != self.sb_hovered;
        self.hover = hover;
        self.sb_hovered = sb_hov;
        changed
    }

    pub fn on_leave(&mut self) -> bool {
        let changed = self.hover.take().is_some() || self.sb_hovered.is_some();
        self.sb_hovered = None;
        changed
    }

    fn action_at(&self, x: i32, y: i32) -> Option<Action> {
        self.hits
            .iter()
            .rev()
            .find(|(_, area)| area.contains(x, y))
            .map(|(action, _)| *action)
    }

    // -----------------------------------------------------------------------
    // Painting
    // -----------------------------------------------------------------------

    pub fn render(&mut self, surf: &mut ShmSurface) {
        self.hits.clear();
        surf.clear(canvas_color(&self.tok));
        if self.doc.is_some() {
            self.ensure_layout();
            self.draw_pages(surf);
        } else {
            self.draw_welcome(surf);
        }
        if !self.fullscreen {
            self.draw_toolbar(surf);
        }
        if self.find.open {
            self.draw_find_bar(surf);
        }
        self.draw_toast(surf);
    }

    fn draw_pages(&mut self, surf: &mut ShmSurface) {
        let vp = self.viewport();
        let shadow = ((4.0 * self.scale).round() as i32).max(2);
        let eff_y = self.layout.effective_scroll_y(self.scroll_y, vp.h);
        let range = self.layout.visible_range(eff_y, vp.h, shadow + 2);
        if let Some((first, last)) = range {
            let line = self.px(1.0).max(1);
            let paper = if self.invert { (0, 0, 0) } else { (255, 255, 255) };
            let placeholder_border = if self.invert {
                self.tok.border_strong
            } else {
                self.tok.border
            };
            for page in first..=last {
                let Some(mut area) = self.page_area_for(page) else {
                    continue;
                };
                let cached = self.cache.lookup(page, self.rotation);
                if let Some((pix, exact)) = &cached {
                    // Rounding in the rasterizer may differ by a pixel: show exact pages 1:1.
                    let (w, h) = (pix.w as i32, pix.h as i32);
                    if *exact && (w - area.w).abs() <= 2 && (h - area.h).abs() <= 2 {
                        area.w = w;
                        area.h = h;
                    }
                }
                for i in 1..=shadow {
                    let alpha = (70 * (shadow - i + 1) / shadow) as u8;
                    let (x, y, w, h) = (area.x - i, area.y - i + 1, area.w + 2 * i, area.h + 2 * i);
                    blend_clipped(surf, x, y, w, 1, vp, (0, 0, 0), alpha / 2);
                    blend_clipped(surf, x, y + h, w, 1, vp, (0, 0, 0), alpha);
                    blend_clipped(surf, x, y, 1, h, vp, (0, 0, 0), alpha);
                    blend_clipped(surf, x + w - 1, y, 1, h, vp, (0, 0, 0), alpha);
                }
                match cached {
                    Some((pix, _)) => {
                        if pix.inverted != self.invert {
                            pdf::invert_bgra(&mut pix.bgra);
                            pix.inverted = self.invert;
                        }
                        blit_page(surf, pix, area, vp);
                    }
                    None => {
                        fill_clipped(surf, area.x, area.y, area.w, area.h, vp, paper);
                        stroke_clipped(
                            surf,
                            area.x,
                            area.y,
                            area.w,
                            area.h,
                            line,
                            vp,
                            placeholder_border,
                        );
                    }
                }
                // A hairline keeps black (inverted) paper visible on the dark canvas.
                if self.invert && !self.tok.is_light {
                    stroke_clipped(
                        surf,
                        area.x - 1,
                        area.y - 1,
                        area.w + 2,
                        area.h + 2,
                        1,
                        vp,
                        self.tok.border_strong,
                    );
                }
            }
        }
        self.draw_matches(surf, vp);
        self.draw_scroll_marker(surf, vp);
    }

    /// Thickness, edge gap, shortest thumb and pointer strip of both scrollbars.
    fn bar_metrics(&self) -> (i32, i32, i32, i32) {
        (
            self.px(6.0).max(4),
            self.px(2.0).max(2),
            self.px(32.0).max(16),
            (14.0 * self.scale).round() as i32,
        )
    }

    /// Vertical scrollbar spanning the entire stacked document height, paired with exact `max_y`.
    fn vscrollbar_with_max(&self) -> Option<(VScrollbar, i64)> {
        let vp = self.viewport();
        let (max_x, max_y) = self.max_scroll();
        if max_y <= 0 || vp.h <= 16 {
            return None;
        }
        let (w, pad, min_thumb, min_hit) = self.bar_metrics();
        // Stop above the horizontal bar, so the two never share the corner.
        let corner = if max_x > 0 { w + pad } else { 0 };
        let content_h = i64::from(vp.h).saturating_add(max_y);
        let (sb_vp, sb_content, sb_scroll) = if content_h <= i64::from(i32::MAX / 2) {
            (vp.h, content_h as i32, self.scroll_y.clamp(0, max_y) as i32)
        } else {
            let div = (content_h / 1_000_000_000) + 1;
            let svp = (i64::from(vp.h) / div).max(1) as i32;
            let smax = (max_y / div).max(1) as i32;
            let sscr = ((self.scroll_y.clamp(0, max_y) as f64 / max_y as f64) * f64::from(smax))
                .round() as i32;
            (svp, svp.saturating_add(smax), sscr)
        };
        let sb = VScrollbar::compute(
            vp.x + vp.w - w - pad,
            vp.y + pad,
            w,
            (vp.h - pad * 2 - corner).max(1),
            sb_vp,
            sb_content,
            sb_scroll,
            min_thumb,
            min_hit,
        )?;
        Some((sb, max_y))
    }

    fn vscrollbar(&self) -> Option<VScrollbar> {
        self.vscrollbar_with_max().map(|(sb, _)| sb)
    }

    /// Shown when the widest page is wider than the window (zoomed in or turned sideways).
    fn hscrollbar(&self) -> Option<HScrollbar> {
        let vp = self.viewport();
        let (max_x, max_y) = self.max_scroll();
        if max_x <= 0 || vp.w <= 16 {
            return None;
        }
        let (h, pad, min_thumb, min_hit) = self.bar_metrics();
        let corner = if max_y > 0 { h + pad } else { 0 };
        HScrollbar::compute(
            vp.x + pad,
            vp.y + vp.h - h - pad,
            (vp.w - pad * 2 - corner).max(1),
            h,
            vp.w,
            vp.w + max_x,
            self.scroll_x,
            min_thumb,
            min_hit,
        )
    }

    fn draw_scroll_marker(&self, surf: &mut ShmSurface, _vp: Area) {
        if let Some(sb) = self.vscrollbar() {
            let track = Area { x: sb.track_x, y: sb.track_y, w: sb.track_w, h: sb.track_h };
            let thumb = Area { y: sb.thumb_y, h: sb.thumb_h, ..track };
            self.draw_bar(surf, Bar::V, track, thumb);
        }
        if let Some(sb) = self.hscrollbar() {
            let track = Area { x: sb.track_x, y: sb.track_y, w: sb.track_w, h: sb.track_h };
            let thumb = Area { x: sb.thumb_x, w: sb.thumb_w, ..track };
            self.draw_bar(surf, Bar::H, track, thumb);
        }
    }

    fn draw_bar(&self, surf: &mut ShmSurface, bar: Bar, track: Area, thumb: Area) {
        let bg = canvas_color(&self.tok);
        let base = theme::ensure_visible_on_bg(self.tok.muted, bg, 3.0);
        let dragging = self.sb_drag.is_some_and(|(b, _)| b == bar);
        let hovered = self.sb_hovered == Some(bar);
        let radius = track.w.min(track.h) / 2;
        if dragging || hovered {
            let track_col = modern_ui::mix_rgb(bg, base, 0.22);
            modern_ui::fill_rounded_rect(surf, track.x, track.y, track.w, track.h, radius, track_col);
        }
        let color = if dragging {
            self.tok.accent
        } else if hovered {
            modern_ui::mix_rgb(base, self.tok.accent, 0.5)
        } else {
            base
        };
        modern_ui::fill_rounded_rect(surf, thumb.x, thumb.y, thumb.w, thumb.h, radius, color);
    }

    /// Tint every match on every visible page, the current one stronger and outlined.
    fn draw_matches(&self, surf: &mut ShmSurface, vp: Area) {
        if !self.find.open || self.find.hits.is_empty() {
            return;
        }
        let Some((first_page, last_page)) = self.visible_page_range() else {
            return;
        };
        let line = self.px(1.0).max(1);
        let (mark, current) = if self.invert {
            ((0, 90, 200), (0, 120, 255))
        } else {
            ((255, 200, 0), (255, 120, 0))
        };
        let first = self.find.hits.partition_point(|m| m.page < first_page);
        let after = first + self.find.hits[first..].partition_point(|m| m.page <= last_page);
        for i in first..after {
            let is_current = i == self.find.index;
            for r in self.match_rects(i) {
                let x0 = r.x.max(vp.x);
                let y0 = r.y.max(vp.y);
                let x1 = (r.x + r.w).min(vp.x + vp.w);
                let y1 = (r.y + r.h).min(vp.y + vp.h);
                if x0 >= x1 || y0 >= y1 {
                    continue;
                }
                let (color, alpha) = if is_current { (current, 110) } else { (mark, 90) };
                surf.blend_rect(x0, y0, x1 - x0, y1 - y0, color, alpha);
                if is_current && r.y >= vp.y && r.y + r.h <= vp.y + vp.h {
                    surf.stroke_rect(r.x, r.y, r.w, r.h, line, current);
                }
            }
        }
    }

    fn draw_welcome(&mut self, surf: &mut ShmSurface) {
        let vp = self.viewport();
        let bg = canvas_color(&self.tok);
        let icon = document_icon(self.px(80.0).max(32) as u32);
        let line = self.px(26.0);
        let cx = vp.x + vp.w / 2;
        let top = vp.y + (vp.h - icon.h as i32 - 2 * line) / 2;
        surf.blit_icon(cx - icon.w as i32 / 2, top, &icon);

        let opening = self.opening.as_ref().map(|p| {
            if i18n::current_locale() == "en" {
                format!("Opening {}…", file_label(p))
            } else {
                format!("{} {}", i18n::tr("Loading..."), file_label(p))
            }
        });
        let (message, color) = match (opening, &self.error) {
            (Some(m), _) => (m, self.tok.muted),
            (None, Some(e)) => (e.clone(), self.tok.danger),
            (None, None) => (
                i18n::tr("Drop a PDF here or click Open (Ctrl+O)").to_string(),
                self.tok.text,
            ),
        };
        let color = theme::ensure_visible_on_bg(color, bg, 4.5);
        let row = Area {
            x: vp.x + self.px(12.0),
            y: top + icon.h as i32 + line / 2,
            w: vp.w - 2 * self.px(12.0),
            h: line,
        };
        self.draw_label(surf, row, &message, 15.0, color);
    }

    /// Draw one line centred in `area`, shortened with an ellipsis if needed.
    fn draw_label(&mut self, surf: &mut ShmSurface, area: Area, label: &str, size: f32, color: Rgb) {
        let role = FontRole::UiRegular;
        let label = self.text.elide_right(label, area.w, size, self.scale, role);
        let w = self.text.measure_width(&label, size, self.scale, role);
        let x = area.x + (area.w - w) / 2;
        self.draw_text_at(surf, x, area, &label, size, color);
    }

    /// Draw one line at `x`, vertically centred in `area` and clipped at its right edge.
    fn draw_text_at(&mut self, surf: &mut ShmSurface, x: i32, area: Area, s: &str, size: f32, color: Rgb) {
        let role = FontRole::UiRegular;
        let (asc, desc, _) = self.text.line_metrics(size, self.scale, role);
        let baseline = area.y + (area.h - asc - desc) / 2 + asc;
        let clip = area.x + area.w;
        surf.draw_text(&mut self.text, x, baseline, clip, s, size, self.scale, role, color);
    }

    fn label_width(&mut self, s: &str) -> i32 {
        self.text.measure_width(s, FONT_PX, self.scale, FontRole::UiRegular)
    }

    /// Toolbar content at a compactness level (0 = everything, 3 = essentials). `None` marks a
    /// separator. The last field is the widest text the button must have room for.
    fn toolbar_items(&self, level: u8) -> Vec<Option<(Action, String, String)>> {
        let count = self.page_count();
        let page_label = if self.focus == Some(Focus::Page) {
            format!("{}| / {count}", self.page_input)
        } else if count == 0 {
            "- / -".to_string()
        } else {
            format!("{} / {count}", self.page)
        };
        let zoom = if self.doc.is_some() {
            format!("{}%", (self.zoom_for(self.page) * 100.0).round() as i32)
        } else {
            "100%".to_string()
        };
        let plain = |action: Action, label: &str| Some((action, label.to_string(), label.to_string()));
        let mut items = vec![
            plain(Action::Open, i18n::tr("Open")),
            None,
            plain(Action::Prev, i18n::tr("Prev")),
            Some((Action::PageField, page_label, format!("{count}| / {count}"))),
            plain(Action::Next, i18n::tr("Next")),
            None,
            plain(Action::ZoomOut, "−"),
            Some((Action::ZoomReset, zoom, "400%".to_string())),
            plain(Action::ZoomIn, "+"),
            plain(
                Action::FitWidth,
                if level == 0 {
                    i18n::tr("Fit Width")
                } else {
                    i18n::tr("Width")
                },
            ),
            plain(
                Action::FitPage,
                if level == 0 {
                    i18n::tr("Fit Page")
                } else {
                    i18n::tr("Page")
                },
            ),
            None,
        ];
        if level < 2 {
            items.push(plain(Action::Rotate, i18n::tr("Rotate")));
        }
        if level < 3 {
            items.push(plain(Action::Invert, i18n::tr("Invert")));
        }
        items.push(plain(Action::Find, i18n::tr("Find")));
        if level < 2 {
            items.push(plain(Action::Print, i18n::tr("Print")));
        }
        items
    }

    fn draw_toolbar(&mut self, surf: &mut ShmSurface) {
        let bar_h = self.px(TOOLBAR_H);
        let hairline = self.px(1.0).max(1);
        surf.fill_rect(0, 0, self.w, bar_h, self.tok.sidebar);
        surf.fill_rect(0, bar_h - hairline, self.w, hairline, self.tok.border);

        let edge = self.px(6.0);
        let gap = self.px(2.0);
        let sep_w = self.px(11.0);
        let btn_h = self.px(BUTTON_H);
        let y = (bar_h - hairline - btn_h) / 2;

        // Use the roomiest level that fits the window.
        let mut laid_out = Vec::new();
        for level in 0..=3u8 {
            laid_out.clear();
            let pad = self.px(if level == 0 { 10.0 } else { 6.0 });
            let mut x = edge;
            for item in self.toolbar_items(level) {
                let Some((action, label, widest)) = item else {
                    laid_out.push((None, Area { x, y, w: sep_w, h: btn_h }));
                    x += sep_w;
                    continue;
                };
                let text_w = self.label_width(&label).max(self.label_width(&widest));
                let w = (text_w + 2 * pad).max(btn_h);
                laid_out.push((Some((action, label)), Area { x, y, w, h: btn_h }));
                x += w + gap;
            }
            if x - gap + edge <= self.w {
                break;
            }
        }

        for (item, area) in laid_out {
            match item {
                Some((action, label)) => self.draw_button(surf, action, &label, area, self.tok.sidebar),
                None => surf.fill_rect(
                    area.x + (area.w - hairline) / 2,
                    area.y + self.px(5.0),
                    hairline,
                    area.h - 2 * self.px(5.0),
                    self.tok.border_strong,
                ),
            }
        }
    }

    fn draw_button(&mut self, surf: &mut ShmSurface, action: Action, label: &str, area: Area, bar: Rgb) {
        let enabled = self.enabled(action);
        let active = match action {
            Action::FitWidth => enabled && self.mode == ZoomMode::FitWidth,
            Action::FitPage => enabled && self.mode == ZoomMode::FitPage,
            Action::Invert => enabled && self.invert,
            Action::Find => self.find.open,
            _ => false,
        };
        let hover = self.hover == Some(action);
        let (fill, ink) = button_colors(&self.tok, bar, active, hover, enabled);
        let r = ModernTokens::radius_px(6, area.w, area.h, self.scale);
        if action == Action::PageField {
            let focused = self.focus == Some(Focus::Page);
            let ring = if focused { self.tok.accent } else { self.tok.border_strong };
            let ink = theme::ensure_visible_on_bg(ink, self.tok.card, if enabled { 4.5 } else { 3.0 });
            modern_ui::fill_rounded_rect(surf, area.x, area.y, area.w, area.h, r, self.tok.card);
            let line = self.px(1.0).max(1);
            modern_ui::stroke_rounded_rect(surf, area.x, area.y, area.w, area.h, r, line, ring);
            self.draw_label(surf, area, label, FONT_PX, ink);
        } else {
            if let Some(fill) = fill {
                modern_ui::fill_rounded_rect(surf, area.x, area.y, area.w, area.h, r, fill);
            }
            self.draw_label(surf, area, label, FONT_PX, ink);
        }
        self.hits.push((action, area));
    }

    fn draw_find_bar(&mut self, surf: &mut ShmSurface) {
        let vp = self.viewport();
        let pad = self.px(6.0);
        let btn_h = self.px(BUTTON_H);
        let w = self.px(460.0).min(vp.w - 2 * pad);
        let h = btn_h + 2 * pad;
        let bar = Area {
            x: vp.x + vp.w - w - pad,
            y: vp.y + pad,
            w,
            h,
        };
        modern_ui::draw_card(surf, bar.x, bar.y, bar.w, bar.h, self.scale, &self.tok);
        let y = bar.y + pad;
        let mut right = bar.x + bar.w - pad;
        for (action, label) in [
            (Action::FindClose, "×"),
            (Action::FindNext, i18n::tr("Next")),
            (Action::FindPrev, i18n::tr("Prev")),
        ] {
            let bw = (self.label_width(label) + 2 * self.px(8.0)).max(btn_h);
            right -= bw;
            let area = Area { x: right, y, w: bw, h: btn_h };
            self.draw_button(surf, action, label, area, self.tok.card);
            right -= self.px(2.0);
        }

        let field = Area {
            x: bar.x + pad,
            y,
            w: (right - pad - bar.x - pad).max(1),
            h: btn_h,
        };
        let focused = self.focus == Some(Focus::Find);
        let r = ModernTokens::radius_px(6, field.w, field.h, self.scale);
        let ring = if focused { self.tok.accent } else { self.tok.border_strong };
        let line = self.px(1.0).max(1);
        modern_ui::fill_rounded_rect(surf, field.x, field.y, field.w, field.h, r, self.tok.card2);
        modern_ui::stroke_rounded_rect(surf, field.x, field.y, field.w, field.h, r, line, ring);

        let inner = self.px(8.0);
        let muted = theme::ensure_visible_on_bg(self.tok.muted, self.tok.card2, 4.5);
        let status = self.find_status();
        let status = self
            .text
            .elide_right(&status, field.w / 2, FONT_PX, self.scale, FontRole::UiRegular);
        let status_w = self.label_width(&status);
        let status_x = field.x + field.w - inner - status_w;
        self.draw_text_at(surf, status_x, field, &status, FONT_PX, muted);

        let input = Area {
            x: field.x + inner,
            y,
            w: (status_x - inner - field.x - inner).max(1),
            h: btn_h,
        };
        if self.find.query.is_empty() && !focused {
            self.draw_text_at(
                surf,
                input.x,
                input,
                i18n::tr("Find in document"),
                FONT_PX,
                muted,
            );
        } else {
            // Keep the end of a long query, with the caret, in view.
            let selected = focused && self.find.replace_on_type;
            let mut shown = self.find.query.clone();
            if focused && !selected {
                shown.push('|');
            }
            while self.label_width(&shown) > input.w && shown.chars().count() > 1 {
                shown.remove(0);
            }
            let mut ink = theme::ensure_visible_on_bg(self.tok.text, self.tok.card2, 4.5);
            if selected {
                // The kept query is selected: the next key press replaces it.
                let sel_h = self.px(20.0).min(input.h);
                let sel_w = self.label_width(&shown) + self.px(4.0);
                let sel_y = input.y + (input.h - sel_h) / 2;
                let fill = theme::ensure_visible_on_bg(self.tok.accent, self.tok.card2, 3.0);
                surf.fill_rect(input.x - self.px(2.0), sel_y, sel_w.min(input.w), sel_h, fill);
                ink = theme::contrast_ink(fill);
            }
            self.draw_text_at(surf, input.x, input, &shown, FONT_PX, ink);
        }
        // The whole card swallows clicks, so they never start a drag on the page below.
        let at = self.hits.len().saturating_sub(3);
        self.hits.insert(at, (Action::FindField, bar));
    }

    fn draw_toast(&mut self, surf: &mut ShmSurface) {
        let Some((message, _)) = self.toast.clone() else {
            return;
        };
        let vp = self.viewport();
        let pad = self.px(16.0);
        let w = (self.label_width(&message) + 2 * pad).min(vp.w - pad);
        let h = self.px(36.0);
        let area = Area {
            x: vp.x + (vp.w - w) / 2,
            y: vp.y + vp.h - h - self.px(20.0),
            w,
            h,
        };
        modern_ui::draw_card(surf, area.x, area.y, area.w, area.h, self.scale, &self.tok);
        let ink = theme::ensure_visible_on_bg(self.tok.text, self.tok.card, 4.5);
        let inner = Area {
            x: area.x + pad / 2,
            w: area.w - pad,
            ..area
        };
        self.draw_label(surf, inner, &message, FONT_PX, ink);
    }
}

fn map_vbar_scroll(sb_scroll: i32, sb_max: i32, exact_max: i64) -> i64 {
    if sb_max <= 0 || exact_max <= 0 {
        return 0;
    }
    if i64::from(sb_max) == exact_max {
        return i64::from(sb_scroll).clamp(0, exact_max);
    }
    let frac = (f64::from(sb_scroll) / f64::from(sb_max)).clamp(0.0, 1.0);
    (frac * exact_max as f64).round() as i64
}

fn fill_clipped(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, clip: Area, color: Rgb) {
    let x0 = x.max(clip.x);
    let y0 = y.max(clip.y);
    let x1 = (x + w).min(clip.x + clip.w);
    let y1 = (y + h).min(clip.y + clip.h);
    if x0 < x1 && y0 < y1 {
        surf.fill_rect(x0, y0, x1 - x0, y1 - y0, color);
    }
}

#[allow(clippy::too_many_arguments)]
fn blend_clipped(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    clip: Area,
    color: Rgb,
    alpha: u8,
) {
    let x0 = x.max(clip.x);
    let y0 = y.max(clip.y);
    let x1 = (x + w).min(clip.x + clip.w);
    let y1 = (y + h).min(clip.y + clip.h);
    if x0 < x1 && y0 < y1 {
        surf.blend_rect(x0, y0, x1 - x0, y1 - y0, color, alpha);
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_clipped(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    thick: i32,
    clip: Area,
    color: Rgb,
) {
    let t = thick.max(1);
    fill_clipped(surf, x, y, w, t, clip, color);
    fill_clipped(surf, x, y + h - t, w, t, clip, color);
    fill_clipped(surf, x, y + t, t, (h - 2 * t).max(0), clip, color);
    fill_clipped(surf, x + w - t, y + t, t, (h - 2 * t).max(0), clip, color);
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|n| pdf::sanitize_pdf_label(&n.to_string_lossy(), pdf::MAX_TITLE_CHARS))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "PDF".to_string())
}

/// Area around the page: near-black in dark mode, clearly darker than paper in light mode.
pub fn canvas_color(tok: &ModernTokens) -> Rgb {
    if tok.is_light {
        tok.border
    } else {
        tok.canvas
    }
}

/// `(background, text)` of a button on `bar`. The text is readable for every accent colour.
pub fn button_colors(tok: &ModernTokens, bar: Rgb, active: bool, hover: bool, enabled: bool) -> (Option<Rgb>, Rgb) {
    if !enabled {
        return (None, theme::ensure_visible_on_bg(tok.muted, bar, 3.0));
    }
    if active {
        let fill = theme::ensure_visible_on_bg(tok.accent, bar, 3.0);
        return (Some(fill), theme::contrast_ink(fill));
    }
    if hover {
        return (Some(tok.hover), theme::ensure_visible_on_bg(tok.text, tok.hover, 4.5));
    }
    (None, theme::ensure_visible_on_bg(tok.text, bar, 4.5))
}

/// Copy a page into `area`, limited to `clip`: plain row copies at 1:1, else nearest pixel.
fn blit_page(surf: &mut ShmSurface, pix: &Pixmap, area: Area, clip: Area) {
    let (sw, sh) = (surf.width() as i32, surf.height() as i32);
    let x0 = area.x.max(clip.x).max(0);
    let y0 = area.y.max(clip.y).max(0);
    let x1 = (area.x + area.w).min(clip.x + clip.w).min(sw);
    let y1 = (area.y + area.h).min(clip.y + clip.h).min(sh);
    if x0 >= x1 || y0 >= y1 || pix.w == 0 || pix.h == 0 {
        return;
    }
    let exact = pix.w as i32 == area.w && pix.h as i32 == area.h;
    let columns: Vec<usize> = if exact {
        Vec::new()
    } else {
        (x0..x1)
            .map(|x| (i64::from(x - area.x) * i64::from(pix.w) / i64::from(area.w)) as usize * 4)
            .collect()
    };
    let src_stride = pix.w as usize * 4;
    let dst_stride = sw as usize * 4;
    let dst = surf.pixels_mut();
    for y in y0..y1 {
        let sy = (i64::from(y - area.y) * i64::from(pix.h) / i64::from(area.h)) as usize;
        let src = &pix.bgra[sy * src_stride..(sy + 1) * src_stride];
        let start = y as usize * dst_stride;
        let row = &mut dst[start + x0 as usize * 4..start + x1 as usize * 4];
        if exact {
            let from = (x0 - area.x) as usize * 4;
            row.copy_from_slice(&src[from..from + row.len()]);
        } else {
            for (d, &c) in row.as_chunks_mut::<4>().0.iter_mut().zip(&columns) {
                d.copy_from_slice(&src[c..c + 4]);
            }
        }
    }
}

/// The window icon, drawn by hand: white sheet with a folded corner and a red "PDF" band.
pub fn document_icon(size: u32) -> IconPixmap {
    const LETTERS: [[u8; 5]; 3] = [
        [0b111, 0b101, 0b111, 0b100, 0b100],
        [0b110, 0b101, 0b101, 0b101, 0b110],
        [0b111, 0b100, 0b110, 0b100, 0b100],
    ];
    let s = size.max(16) as i32;
    let mut rgba = vec![0u8; (s * s * 4) as usize];
    let mut put = |x: i32, y: i32, (r, g, b): Rgb| {
        if (0..s).contains(&x) && (0..s).contains(&y) {
            let i = ((y * s + x) * 4) as usize;
            rgba[i..i + 4].copy_from_slice(&[r, g, b, 255]);
        }
    };
    let line = (s / 32).max(1);
    let (left, right) = (s * 3 / 16, s * 13 / 16);
    let (top, bottom) = (s / 16, s * 15 / 16);
    let fold = s / 4;
    for y in top..bottom {
        for x in left..right {
            // Distance inside the diagonal cut of the top right corner.
            let cut = (y - top) + (right - 1 - x) - fold;
            if cut < 0 {
                continue;
            }
            let border = x < left + line
                || x >= right - line
                || y < top + line
                || y >= bottom - line
                || cut < line;
            let flap = x >= right - fold && y < top + fold;
            let color = if border {
                (0x9a, 0xa3, 0xb2)
            } else if flap {
                (0xd5, 0xda, 0xe3)
            } else {
                (0xff, 0xff, 0xff)
            };
            put(x, y, color);
        }
    }
    let k = (s / 16).max(1);
    let (band_x0, band_x1) = (s / 16, s * 15 / 16);
    let band_h = 7 * k;
    let band_y = s * 7 / 16;
    for y in band_y..band_y + band_h {
        for x in band_x0..band_x1 {
            put(x, y, (0xd9, 0x2d, 0x20));
        }
    }
    let text_x = (s - 11 * k) / 2;
    for (n, rows) in LETTERS.iter().enumerate() {
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..3i32 {
                if (*bits & (0b100u8 >> rx)) == 0 {
                    continue;
                }
                let x = text_x + (n as i32 * 4 + rx) * k;
                let y = band_y + k + ry as i32 * k;
                for dy in 0..k {
                    for dx in 0..k {
                        put(x + dx, y + dy, (0xff, 0xff, 0xff));
                    }
                }
            }
        }
    }
    IconPixmap {
        w: s as u32,
        h: s as u32,
        rgba,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A viewer showing an `n`-page Letter document, without starting any poppler tool.
    fn viewer_with_pages(pages: u32) -> Option<Viewer> {
        let text = TextEngine::new(None)?;
        let (notifier, _events, _wake) = Notifier::new().ok()?;
        let mut v = Viewer::new(text, notifier, 2.0, 2000, 1520);
        let path = PathBuf::from("/nonexistent/test.pdf");
        v.doc = Some(Document {
            path: path.clone(),
            info: PdfInfo {
                pages,
                title: String::new(),
                page_w_pt: 612.0,
                page_h_pt: 792.0,
            },
            sizes: Vec::new(),
            sizes_rev: 0,
            searcher: Searcher::new(path, Arc::clone(&v.search_serial)),
        });
        v.rebuild_layout();
        Some(v)
    }

    #[test]
    fn test_wheel_scroll_debounces_renders_and_prefetches_in_scroll_direction() {
        let Some(mut v) = viewer_with_pages(200) else { return };
        v.goto(100);
        v.rerender_at = None;
        // A wheel burst only arms the short debounce; it never restarts the renderer per event.
        for _ in 0..20 {
            assert!(v.scroll_by(0, 40));
        }
        let armed = v.rerender_at.expect("debounce armed");
        assert!(armed <= Instant::now() + SCROLL_RENDER_DELAY);
        for _ in 0..20 {
            v.scroll_by(0, 40);
        }
        assert_eq!(v.rerender_at, Some(armed), "the burst must not push the deadline out");

        let (first, last) = v.visible_page_range().unwrap();
        let prefetch = |v: &Viewer| -> Vec<u32> {
            v.planned_render_pages().into_iter().filter(|&(_, vis)| !vis).map(|(p, _)| p).collect()
        };
        assert_eq!(prefetch(&v)[..2], [last + 1, last + 2], "scrolling down prefetches below first");
        v.scroll_by(0, -40);
        let (first2, _) = v.visible_page_range().unwrap();
        assert_eq!(prefetch(&v)[..2], [first2 - 1, first2 - 2], "scrolling up prefetches above first");
        assert!(first2 <= first);
    }

    #[test]
    fn test_visible_rasters_fit_the_cache_ceiling() {
        // Two 4K 200 % FitWidth Letter pages fit as they are (about 74 MB each).
        let letter = (3840, 4970);
        assert_eq!(fit_visible_rasters(&[letter, letter], CACHE_BYTES), vec![letter, letter]);
        // Six huge visible rasters (131 MB each) are lowered together, never past the ceiling.
        let huge = (153_600, 214);
        let fit = fit_visible_rasters(&[huge; 6], CACHE_BYTES);
        let total: usize = fit.iter().map(|&d| raster_bytes(d)).sum();
        assert!(total <= CACHE_BYTES, "{total}");
        assert!(fit.iter().all(|&d| d == fit[0] && d.0 < huge.0 && d.1 < huge.1));
        // The ladder step keeps the drop small: never below half of what would just fit.
        assert!(total * 2 > CACHE_BYTES, "{total}");
        // One page larger than the whole cache is lowered on its own.
        let giant = fit_visible_rasters(&[(20_000, 20_000)], CACHE_BYTES);
        assert!(raster_bytes(giant[0]) <= CACHE_BYTES);
        // A ceiling too small for anything still terminates.
        assert!(fit_visible_rasters(&[(100, 100); 3], 1).iter().all(|&d| d == (1, 1)));
        assert_eq!(fit_visible_rasters(&[], CACHE_BYTES), vec![]);
    }

    /// A viewer with `pages` pages of `w_pt` x `h_pt`, without starting any poppler tool.
    fn viewer_with_size(pages: u32, w_pt: f32, h_pt: f32) -> Option<Viewer> {
        let mut v = viewer_with_pages(pages)?;
        if let Some(d) = v.doc.as_mut() {
            d.info.page_w_pt = w_pt;
            d.info.page_h_pt = h_pt;
        }
        v.rebuild_layout();
        Some(v)
    }

    fn fake_raster(job: &RenderJob) -> Pixmap {
        // Tiny pixel data: the test only follows the requested sizes, not real memory.
        Pixmap { w: job.width_px, h: job.height_px, bgra: vec![0; 4], inverted: false }
    }

    #[test]
    fn test_giant_visible_pages_never_plan_past_the_cache_ceiling() {
        // 200 x 0.3 inch strips at 400 %: about 131 MB of raster each, several on screen.
        let Some(mut v) = viewer_with_size(40, 14_400.0, 20.0) else { return };
        v.mode = ZoomMode::Custom(pdf::MAX_ZOOM);
        v.rebuild_layout();
        v.goto(10);
        let (first, last) = v.visible_page_range().unwrap();
        assert!(last > first + 1, "several pages on screen: {first}..{last}");
        let jobs = v.render_jobs();
        let visible: Vec<&RenderJob> = jobs.iter().filter(|j| v.is_page_visible(j.page)).collect();
        assert_eq!(visible.len() as u32, last - first + 1, "every on-screen page is planned");
        let full = v.page_dims_for(first);
        let bytes: usize = jobs.iter().map(|j| raster_bytes((j.width_px, j.height_px))).sum();
        assert!(bytes <= CACHE_BYTES, "{bytes} > {CACHE_BYTES}");
        assert!(visible.iter().all(|j| (j.width_px as i32) < full.0), "lowered preview resolution");

        // Once rendered, the same view asks for nothing more (no re-render churn).
        let keep = (first, last);
        for j in &jobs {
            assert!(v.cache.insert_target(j.generation, j.rotation, j.page, (j.width_px, j.height_px), fake_raster(j), keep));
        }
        assert!(v.render_jobs().is_empty(), "stable plan");

        // A window showing one page only: that page goes back to full resolution, within the
        // same generation (a custom zoom keeps its rasters across a resize).
        let generation = v.cache.generation();
        v.resize(2000, 300);
        assert_eq!(v.cache.generation(), generation);
        v.goto(10);
        let (a, b) = v.visible_page_range().unwrap();
        assert_eq!(a, b, "one page on screen");
        let again = v.render_jobs();
        let job = again.iter().find(|j| j.page == a).expect("full resolution re-render");
        let dpi = pdf::raster_dpi(v.page_pt(a), pdf::dpi_for_zoom(v.zoom_for(a), v.scale));
        let (uw, uh) = pdf::page_px(v.page_pt_unrotated(a), dpi);
        assert_eq!((job.width_px, job.height_px), (uw as u32, uh as u32));
        assert!(raster_bytes((job.width_px, job.height_px)) <= CACHE_BYTES);
    }

    /// A viewer showing a 3 page Letter document, without starting any poppler tool.
    fn viewer() -> Option<Viewer> {
        viewer_with_pages(3)
    }

    fn key(sym: u32, ch: Option<char>, ctrl: bool, shift: bool) -> Key {
        Key { sym, ch, ctrl, shift, alt: false }
    }

    fn typed(v: &mut Viewer, c: char) {
        v.on_key(key(c as u32, Some(c), false, false));
    }

    fn found(v: &mut Viewer, hits: Vec<pdf::Match>) {
        v.find.pending = true;
        let serial = v.find.serial;
        v.on_event(UiEvent::SearchDone { serial, result: Ok(hits) });
    }

    #[test]
    fn test_ctrl_f_focuses_an_open_find_bar_instead_of_closing_it() {
        let Some(mut v) = viewer() else { return };
        let ctrl_f = key(u32::from('f'), None, true, false);
        v.on_key(ctrl_f);
        assert!(v.find.open && v.focus == Some(Focus::Find));
        typed(&mut v, 'a');

        // A click on the page takes the focus but leaves the bar open.
        v.on_press(1000, 1000);
        assert!(v.find.open && v.focus.is_none());
        v.on_key(ctrl_f);
        assert!(v.find.open, "regression: Ctrl+F used to close the bar here");
        assert_eq!(v.focus, Some(Focus::Find));

        // Pressed again while the field has the focus it still toggles the bar off.
        v.on_key(ctrl_f);
        assert!(!v.find.open && v.focus.is_none());
    }

    #[test]
    fn test_reopened_find_replaces_the_old_query_on_typing() {
        let Some(mut v) = viewer() else { return };
        let ctrl_f = key(u32::from('f'), None, true, false);
        v.on_key(ctrl_f);
        for c in "needle".chars() {
            typed(&mut v, c);
        }
        assert!(!v.find.replace_on_type, "a fresh query is typed normally");
        v.on_key(key(XK_ESCAPE, None, false, false));
        assert!(!v.find.open);

        v.on_key(ctrl_f);
        assert!(v.find.replace_on_type && v.find.query == "needle");
        typed(&mut v, 'x');
        assert_eq!(v.find.query, "x", "the kept query was replaced");
        typed(&mut v, 'y');
        assert_eq!(v.find.query, "xy", "only the first key replaces");

        v.on_press(1000, 1000);
        v.on_key(ctrl_f);
        v.on_key(key(XK_BACKSPACE, None, false, false));
        assert!(v.find.query.is_empty(), "Backspace clears a selected query at once");

        // Clicking into the field puts the caret at the end instead.
        for c in "ab".chars() {
            typed(&mut v, c);
        }
        v.on_press(1000, 1000);
        v.on_key(ctrl_f);
        v.run(Action::FindField);
        typed(&mut v, 'c');
        assert_eq!(v.find.query, "abc");

        // A paste respects the length limit of typed text.
        v.find.query = "q".repeat(199);
        v.paste_into_find("long text");
        assert_eq!(v.find.query.chars().count(), 200);
    }

    #[test]
    fn test_find_match_is_highlighted_and_scrolled_into_view() {
        let Some(mut v) = viewer() else { return };
        v.run(Action::Find);
        v.find.query = "needle".to_string();
        // Two hits on page 2: near the top and near the bottom.
        found(
            &mut v,
            vec![
                pdf::Match { page: 2, rects: vec![[100.0, 100.0, 150.0, 115.0]] },
                pdf::Match { page: 2, rects: vec![[100.0, 700.0, 150.0, 715.0]] },
            ],
        );
        assert_eq!(v.page, 2, "the first match after the shown page opens");
        let vp = v.viewport();
        let first = v.match_rects(0)[0];
        assert!(first.y >= v.find_bar_bottom() && first.y + first.h <= vp.y + vp.h);

        // The second hit is below the window at first: Enter scrolls it into view.
        v.on_key(key(XK_RETURN, None, false, false));
        assert_eq!(v.find.index, 1);
        let second = v.match_rects(1)[0];
        assert!(v.scroll_y > 0, "regression: a match on the same page used to stay off screen");
        assert!(second.y >= v.find_bar_bottom() && second.y + second.h <= vp.y + vp.h);

        // Only matches on the shown page get boxes, and the boxes turn with the page.
        assert!(v.match_rects(5).is_empty());
        v.rotate(1);
        let turned = v.match_rects(0)[0];
        let area = v.page_area_for(v.page).unwrap();
        assert!(turned.x > area.x + area.w / 2, "top left text moves to the right side");

        let mut surf = ShmSurface::new_offscreen(2000, 1520);
        v.render(&mut surf);
    }

    #[test]
    fn test_wide_page_gets_a_draggable_horizontal_scrollbar() {
        let Some(mut v) = viewer() else { return };
        assert!(v.hscrollbar().is_none(), "a page fitted to the width needs none");
        v.mode = ZoomMode::Custom(2.0);
        v.clamp_scroll();
        let (max_x, max_y) = v.max_scroll();
        assert!(max_x > 0 && max_y > 0);
        let h = v.hscrollbar().expect("horizontal bar");
        let vbar = v.vscrollbar().expect("vertical bar");
        assert!(h.track_x + h.track_w <= vbar.track_x, "the bars leave the corner free");
        assert!(vbar.track_y + vbar.track_h <= h.track_y);

        // Click near the right end of the track, then drag back to the left edge.
        let y = h.track_y + h.track_h / 2;
        assert!(v.on_press(h.track_x + h.track_w - 2, y));
        assert!(v.scroll_x > max_x / 2);
        v.on_motion(h.track_x - 500, y);
        assert_eq!(v.scroll_x, 0);
        assert!(v.on_release());
        assert!(v.sb_drag.is_none());

        // Hovering highlights the bar under the pointer only.
        v.on_motion(h.track_x + 10, y);
        assert_eq!(v.sb_hovered, Some(Bar::H));
        v.on_motion(vbar.track_x + 1, vbar.thumb_y + 1);
        assert_eq!(v.sb_hovered, Some(Bar::V));
        assert!(v.on_leave());
    }

    #[test]
    fn test_ctrl_shift_r_rotates_counter_clockwise() {
        let Some(mut v) = viewer() else { return };
        v.on_key(key(u32::from('r'), None, true, false));
        assert_eq!(v.rotation, 1);
        v.on_key(key(u32::from('r'), None, true, true));
        v.on_key(key(u32::from('R'), None, true, true));
        assert_eq!(v.rotation, 3);
    }

    #[test]
    fn test_zoom_out_never_grows_a_page_fitted_below_the_smallest_step() {
        let Some(mut v) = viewer_with_pages(1) else { return };
        v.mode = ZoomMode::FitPage;
        v.resize(960, 640);
        let fitted = v.zoom_for(1);
        assert!(fitted < pdf::MIN_ZOOM);
        assert_eq!(v.max_scroll(), (0, 0), "regression: Fit Page used to overflow a small window");
        v.on_key(key(u32::from('-'), None, true, false));
        assert_eq!(v.mode, ZoomMode::FitPage);
        v.on_key(key(u32::from('='), None, true, false));
        assert_eq!(v.mode, ZoomMode::Custom(pdf::MIN_ZOOM));

        // On a multi-page document in FitPage, horizontal scroll is 0 while vertical spans all pages.
        let Some(mut multi) = viewer_with_pages(3) else { return };
        multi.mode = ZoomMode::FitPage;
        multi.resize(960, 640);
        let (mx, my) = multi.max_scroll();
        assert_eq!(mx, 0);
        assert!(my > 0);
        let g1 = multi.layout.page(1).unwrap();
        assert!(g1.h <= multi.viewport().h - 2 * multi.px(PAGE_MARGIN) + 1);
    }

    #[test]
    fn test_full_document_scrollbar_thumb_and_drag_scrubs_all_pages() {
        let Some(mut v) = viewer_with_pages(20) else { return };
        let vp = v.viewport();
        let (_, max_y) = v.max_scroll();
        let g1 = v.layout.page(1).unwrap();
        let g20 = v.layout.page(20).unwrap();
        // Total height must cover all 20 pages + 19 gaps + top/bottom margins.
        let expected_h = i64::from(v.px(PAGE_MARGIN)) * 2
            + i64::from(g1.h) * 20
            + i64::from(v.px(PAGE_GAP)) * 19;
        assert_eq!(v.layout.total_h, expected_h);
        assert_eq!(max_y, expected_h - i64::from(vp.h));
        assert_eq!(g20.y + i64::from(g20.h) + i64::from(v.px(PAGE_MARGIN)), expected_h);

        let sb = v.vscrollbar().expect("vertical scrollbar spans all 20 pages");
        assert_eq!(i64::from(sb.max_scroll), max_y);
        assert_eq!(sb.thumb_y, sb.track_y);
        // Thumb shrinks proportionally compared to a 1-page document (clamped to min_thumb).
        let single = viewer_with_pages(1).unwrap();
        let sb_single = single.vscrollbar().unwrap();
        assert!(sb.thumb_h < sb_single.thumb_h);

        // Grab thumb at top and drag to middle -> around page 10..11, then to bottom -> page 20.
        let tx = sb.track_x + sb.track_w / 2;
        assert!(v.on_press(tx, sb.thumb_y + sb.thumb_h / 2));
        let mid_y = sb.track_y + sb.track_h / 2;
        assert!(v.on_motion(tx, mid_y));
        assert!((9..=12).contains(&v.page), "midpoint drag landed on page {}", v.page);

        assert!(v.on_motion(tx, sb.track_y + sb.track_h + 200));
        assert_eq!(v.scroll_y, max_y);
        assert_eq!(v.page, 20, "dragging to bottom reaches last page");

        // Drag all the way back to top -> page 1.
        assert!(v.on_motion(tx, sb.track_y - 200));
        assert_eq!(v.scroll_y, 0);
        assert_eq!(v.page, 1, "dragging back to top reaches page 1");
        assert!(v.on_release());
    }

    #[test]
    fn test_mouse_wheel_scrolls_continuously_across_page_boundaries() {
        let Some(mut v) = viewer_with_pages(4) else { return };
        assert_eq!(v.page, 1);
        let mut saw_pages = vec![v.page];
        let mut t = 100u32;
        // Wheel down (button 5) smoothly from page 1 through page 4.
        for _ in 0..200 {
            t += 16;
            if !v.on_wheel(5, (1000, 700), false, false, t) {
                break;
            }
            if *saw_pages.last().unwrap() != v.page {
                saw_pages.push(v.page);
            }
        }
        assert_eq!(saw_pages, vec![1, 2, 3, 4], "wheel down crosses every page boundary in order");
        assert_eq!(v.scroll_y, v.max_scroll().1);

        // Wheel up (button 4) smoothly all the way back to page 1.
        let mut back = vec![v.page];
        for _ in 0..200 {
            t += 16;
            if !v.on_wheel(4, (1000, 700), false, false, t) {
                break;
            }
            if *back.last().unwrap() != v.page {
                back.push(v.page);
            }
        }
        assert_eq!(back, vec![4, 3, 2, 1], "wheel up crosses every page boundary back to page 1");
        assert_eq!(v.scroll_y, 0);
    }

    #[test]
    fn test_zoom_preserves_current_page_and_reading_anchor() {
        let Some(mut v) = viewer_with_pages(10) else { return };
        // Jump to page 6 and scroll halfway down page 6.
        v.goto(6);
        let g6 = v.layout.page(6).unwrap();
        let vp = v.viewport();
        v.scroll_y = g6.y + i64::from(g6.h) / 2 - i64::from(vp.h) / 2;
        v.clamp_scroll();
        v.sync_current_page();
        assert_eq!(v.page, 6);

        let before_anchor = v.capture_anchor(None).unwrap().0;
        assert_eq!(before_anchor.page, 6);
        assert!((before_anchor.rel_y - 0.5).abs() < 0.02);

        // Zoom in with + button: must stay on page 6 at ~0.5 rel_y (never jump to page 1!).
        v.run(Action::ZoomIn);
        assert_eq!(v.page, 6);
        let after_in = v.capture_anchor(None).unwrap().0;
        assert_eq!(after_in.page, 6);
        assert!((after_in.rel_y - before_anchor.rel_y).abs() < 0.02);

        // Zoom out with Ctrl+Wheel anchored at pointer: point under pointer stays anchored on page 6.
        let ptr = (vp.x + vp.w / 2, vp.y + vp.h / 3);
        let ptr_before = v.capture_anchor(Some(ptr)).unwrap().0;
        assert!(v.on_wheel(5, ptr, true, false, 1000));
        assert_eq!(v.page, 6);
        let ptr_after = v.capture_anchor(Some(ptr)).unwrap().0;
        assert_eq!(ptr_after.page, ptr_before.page);
        assert!((ptr_after.rel_y - ptr_before.rel_y).abs() < 0.02);

        // Switch to Fit Page and back to Fit Width: stays on page 6.
        v.run(Action::FitPage);
        assert_eq!(v.page, 6);
        v.run(Action::FitWidth);
        assert_eq!(v.page, 6);
    }

    #[test]
    fn test_jump_controls_and_on_demand_render_plan_for_500_pages() {
        let Some(mut v) = viewer_with_pages(500) else { return };
        // Jump via page field input "250" + Enter.
        v.run(Action::PageField);
        for c in "250".chars() {
            typed(&mut v, c);
        }
        v.on_key(key(XK_RETURN, None, false, false));
        assert_eq!(v.page, 250);
        let g250 = v.layout.page(250).unwrap();
        assert_eq!(v.scroll_y, g250.y - i64::from(v.px(PAGE_GAP)));

        // Toolbar Prev / Next move directly to exact page Y offsets.
        v.run(Action::Next);
        assert_eq!(v.page, 251);
        assert_eq!(v.scroll_y, v.layout.page(251).unwrap().y - i64::from(v.px(PAGE_GAP)));
        v.run(Action::Prev);
        assert_eq!(v.page, 250);

        // On-demand render plan ONLY requests visible pages + at most 2 prefetch neighbours each side.
        let plan = v.planned_render_pages();
        assert!(!plan.is_empty() && plan.len() <= 6, "unexpected plan: {plan:?}");
        assert_eq!(plan[0], (250, true), "current visible page renders first");
        assert!(
            plan.iter().all(|&(p, _)| (248..=253).contains(&p)),
            "must never queue distant pages on a 500-page PDF: {plan:?}"
        );

        // Home and End jump to pages 1 and 500.
        v.on_key(key(XK_END, None, false, false));
        assert_eq!(v.page, 500);
        v.on_key(key(XK_HOME, None, false, false));
        assert_eq!(v.page, 1);
        assert_eq!(v.scroll_y, 0);

        // FitPage PageDown / PageUp snap cleanly page-by-page.
        v.run(Action::FitPage);
        v.on_key(key(XK_PAGE_DOWN, None, false, false));
        assert_eq!(v.page, 2);
        v.on_key(key(XK_PAGE_UP, None, false, false));
        assert_eq!(v.page, 1);
    }

    #[test]
    fn test_mixed_page_sizes_and_placeholder_render_multi_page() {
        let Some(mut v) = viewer_with_pages(3) else { return };
        v.goto(2);
        // Simulate background pdfinfo reporting mixed portrait & landscape pages.
        let sizes = vec![(612.0, 792.0), (842.0, 595.0), (400.0, 600.0)];
        assert!(v.on_event(UiEvent::PageSizes {
            doc: v.doc_serial,
            sizes,
        }));
        assert_eq!(v.page, 2, "arrival of PageSizes keeps user on page 2");
        let g1 = v.layout.page(1).unwrap();
        let g2 = v.layout.page(2).unwrap();
        let g3 = v.layout.page(3).unwrap();
        // In FitWidth, all pages match viewport width, so landscape page 2 is shorter than portrait page 1.
        assert!(g2.h < g1.h, "landscape page 2 ({}) should be shorter than portrait page 1 ({})", g2.h, g1.h);
        assert_eq!(g2.y, g1.y + i64::from(g1.h) + i64::from(v.px(PAGE_GAP)));
        assert_eq!(g3.y, g2.y + i64::from(g2.h) + i64::from(v.px(PAGE_GAP)));

        // Render uncached pages: draws crisp white placeholders + border without panicking.
        let mut surf = ShmSurface::new_offscreen(2000, 1520);
        v.render(&mut surf);
        // Check a pixel in the middle of page 2 is crisp white paper (255, 255, 255).
        let a2 = v.page_area_for(2).unwrap();
        let cx = (a2.x + a2.w / 2) as usize;
        let cy = (a2.y + a2.h / 2) as usize;
        let off = (cy * 2000 + cx) * 4;
        assert_eq!(&surf.pixels_mut()[off..off + 3], &[255, 255, 255]);
    }
}
