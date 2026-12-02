//! Viewer state, input handling and painting. Knows nothing about the X11 connection, so
//! `--shot` and the window share exactly the same code.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::modern_ui::{self, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;

use crate::pdf::{self, PageCache, PdfInfo, Pixmap};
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
const WHEEL_STEP: f32 = 48.0;
const ARROW_STEP: f32 = 60.0;

const CACHE_PAGES: usize = 12;
const CACHE_BYTES: usize = 384 * 1024 * 1024;
/// Pause before re-rendering while the zoom or window size is still changing.
const RERENDER_DELAY: Duration = Duration::from_millis(45);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Landing {
    Top,
    Bottom,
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
    scroll: (i32, i32),
}

struct Document {
    path: PathBuf,
    info: PdfInfo,
    /// Displayed size in points per page. Empty until the background scan finishes.
    sizes: Vec<(f32, f32)>,
    searcher: Searcher,
}

#[derive(Default)]
struct FindState {
    open: bool,
    query: String,
    hits: Vec<u32>,
    index: usize,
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
    scroll_y: i32,

    focus: Option<Focus>,
    page_input: String,
    find: FindState,
    search_serial: Arc<AtomicU64>,

    hits: Vec<(Action, Area)>,
    hover: Option<Action>,
    drag: Option<Drag>,
    sb_drag_grab: Option<i32>,
    sb_hovered: bool,
    zoom_wheel: WheelCoalescer,
    flip_wheel: WheelCoalescer,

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
            focus: None,
            page_input: String::new(),
            find: FindState::default(),
            search_serial: Arc::new(AtomicU64::new(0)),
            hits: Vec::new(),
            hover: None,
            drag: None,
            sb_drag_grab: None,
            sb_hovered: false,
            zoom_wheel: WheelCoalescer::new(),
            flip_wheel: WheelCoalescer::new(),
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
        let Some(doc) = &self.doc else {
            return "PDF Viewer".to_string();
        };
        let file = file_label(&doc.path);
        if doc.info.title.is_empty() || doc.info.title == file {
            format!("{file} - PDF Viewer")
        } else {
            format!("{} ({file}) - PDF Viewer", doc.info.title)
        }
    }

    /// True once there is nothing left to wait for before taking a `--shot` picture.
    pub fn settled(&self) -> bool {
        if self.opening.is_some() {
            return false;
        }
        self.doc.is_none()
            || self.cache.has_current(self.page)
            || self.failed.contains(&(self.cache.generation(), self.page))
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
        self.focus = None;
        self.find = FindState::default();
        self.page = 1;
        self.rotation = 0;
        self.scroll_x = 0;
        self.scroll_y = 0;
        self.start_page = page.max(1);
        self.opening = Some(path.clone());
        worker::load_document(path, self.doc_serial, self.notifier.clone());
    }

    fn page_count(&self) -> u32 {
        self.doc.as_ref().map_or(0, |d| d.info.pages)
    }

    /// Displayed size of a page in points, including the user's rotation.
    fn page_pt(&self, page: u32) -> (f32, f32) {
        let Some(doc) = &self.doc else {
            return (612.0, 792.0);
        };
        let size = doc
            .sizes
            .get(page.saturating_sub(1) as usize)
            .copied()
            .unwrap_or((doc.info.page_w_pt, doc.info.page_h_pt));
        if self.rotation % 2 == 1 {
            (size.1, size.0)
        } else {
            size
        }
    }

    fn goto(&mut self, page: u32, landing: Landing) {
        let page = page.clamp(1, self.page_count().max(1));
        self.page = page;
        self.scroll_y = match landing {
            Landing::Top => 0,
            Landing::Bottom => i32::MAX,
        };
        self.clamp_scroll();
        self.request_renders();
    }

    fn go_prev(&mut self, landing: Landing) {
        if self.page > 1 {
            self.goto(self.page - 1, landing);
        }
    }

    fn go_next(&mut self) {
        if self.page < self.page_count() {
            self.goto(self.page + 1, Landing::Top);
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

    fn page_dims(&self) -> (i32, i32) {
        let dpi = pdf::dpi_for_zoom(self.zoom_for(self.page), self.scale);
        pdf::page_px(self.page_pt(self.page), dpi)
    }

    fn max_scroll(&self) -> (i32, i32) {
        let vp = self.viewport();
        let margins = 2 * self.px(PAGE_MARGIN);
        let (pw, ph) = self.page_dims();
        // One spare pixel: rounding up a fitted page must not make it scrollable.
        let over = |page: i32, view: i32| {
            let extra = page + margins - view;
            if extra <= 1 {
                0
            } else {
                extra
            }
        };
        (over(pw, vp.w), over(ph, vp.h))
    }

    fn clamp_scroll(&mut self) {
        let (mx, my) = self.max_scroll();
        self.scroll_x = self.scroll_x.clamp(0, mx);
        self.scroll_y = self.scroll_y.clamp(0, my);
    }

    fn page_area(&self) -> Area {
        let vp = self.viewport();
        let margin = self.px(PAGE_MARGIN);
        let (pw, ph) = self.page_dims();
        let (mx, my) = self.max_scroll();
        let place = |start: i32, view: i32, size: i32, max: i32, scroll: i32| {
            if max == 0 {
                start + (view - size) / 2
            } else {
                start + margin - scroll
            }
        };
        Area {
            x: place(vp.x, vp.w, pw, mx, self.scroll_x),
            y: place(vp.y, vp.h, ph, my, self.scroll_y),
            w: pw,
            h: ph,
        }
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        if (w, h) == (self.w, self.h) {
            return;
        }
        self.w = w;
        self.h = h;
        self.layout_changed();
    }

    pub fn set_fullscreen(&mut self, on: bool) {
        if self.fullscreen != on {
            self.fullscreen = on;
            self.layout_changed();
        }
    }

    /// The viewport changed: fitted pages get a new resolution, the rest only a new place.
    fn layout_changed(&mut self) {
        self.clamp_scroll();
        if !matches!(self.mode, ZoomMode::Custom(_)) {
            self.invalidate(Some(RERENDER_DELAY));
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

    fn request_renders(&mut self) {
        self.rerender_at = None;
        let count = self.page_count();
        let generation = self.cache.generation();
        let mut jobs = Vec::with_capacity(3);
        for page in [self.page, self.page + 1, self.page.saturating_sub(1)] {
            if page == 0
                || page > count
                || self.cache.has_current(page)
                || self.failed.contains(&(generation, page))
            {
                continue;
            }
            let pt = self.page_pt(page);
            let dpi = pdf::raster_dpi(pt, pdf::dpi_for_zoom(self.zoom_for(page), self.scale));
            let (w, h) = pdf::page_px(pt, dpi);
            if page != self.page && w as f32 * h as f32 > pdf::MAX_PREFETCH_PX {
                continue;
            }
            jobs.push(RenderJob {
                generation,
                page,
                rotation: self.rotation,
                dpi_centi: (dpi * 100.0).round() as u32,
            });
        }
        self.renderer.request(jobs, self.invert);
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
                            searcher,
                        });
                        self.goto(self.start_page, Landing::Top);
                    }
                    Err(e) => self.error = Some(format!("{}: {e}", file_label(&path))),
                }
                true
            }
            UiEvent::PageSizes { doc, sizes } => {
                if doc != self.doc_serial {
                    return false;
                }
                let Some(d) = self.doc.as_mut() else {
                    return false;
                };
                let first = (d.info.page_w_pt, d.info.page_h_pt);
                let mixed = sizes.iter().any(|&s| s != first);
                d.sizes = sizes;
                if mixed {
                    self.clamp_scroll();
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
                        self.cache
                            .insert(job.generation, job.rotation, job.page, pix, self.page);
                    }
                    Err(e) => {
                        self.failed.push((job.generation, job.page));
                        if job.page == self.page {
                            self.show_toast(e);
                        }
                    }
                }
                job.page == self.page
            }
            UiEvent::SearchDone { serial, result } => {
                if serial != self.find.serial || !self.find.pending {
                    return false;
                }
                self.find.pending = false;
                match result {
                    Ok(hits) => {
                        // First match on the visible page or after it, else wrap to the start.
                        self.find.index = hits.iter().position(|&p| p >= self.page).unwrap_or(0);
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
        let vp = self.viewport();
        let (ax, ay) = anchor.unwrap_or((vp.x + vp.w / 2, vp.y + vp.h / 2));
        let old = self.page_area();
        self.mode = mode;
        let (pw, ph) = self.page_dims();
        let margin = self.px(PAGE_MARGIN);
        // Keep the page point under the anchor in place.
        let keep = |a: i32, start: i32, size: i32, new_size: i32, view_start: i32| {
            let rel = (a - start) as f32 / size.max(1) as f32;
            view_start + margin + (rel * new_size as f32).round() as i32 - a
        };
        self.scroll_x = keep(ax, old.x, old.w, pw, vp.x);
        self.scroll_y = keep(ay, old.y, old.h, ph, vp.y);
        self.clamp_scroll();
        self.invalidate(delay);
    }

    fn zoom_step(&mut self, dir: i32, anchor: Option<(i32, i32)>) {
        if self.doc.is_some() {
            let zoom = pdf::step_zoom(self.zoom_for(self.page), dir);
            self.set_mode(ZoomMode::Custom(zoom), anchor, Some(RERENDER_DELAY));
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
            Action::Prev => self.go_prev(Landing::Top),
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
            Action::Rotate => {
                self.rotation = (self.rotation + 1) % 4;
                self.scroll_x = 0;
                self.scroll_y = 0;
                self.invalidate(None);
            }
            Action::Invert => {
                // Cached pages flip in place when painted. Pending ones are flipped then too.
                self.invert = !self.invert;
            }
            Action::Find => {
                if self.find.open {
                    self.close_find();
                } else {
                    self.find.open = true;
                    self.focus = Some(Focus::Find);
                }
            }
            Action::FindField => self.focus = Some(Focus::Find),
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

    fn close_find(&mut self) {
        self.find.open = false;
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

    fn show_match(&mut self) {
        if let Some(&page) = self.find.hits.get(self.find.index) {
            if page != self.page {
                self.goto(page, Landing::Top);
            }
        }
    }

    pub fn paste_into_find(&mut self, text: &str) {
        let clean: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(200)
            .collect();
        self.find.query.push_str(clean.trim());
        self.query_changed();
    }

    fn find_status(&self) -> String {
        if let Some(e) = &self.find.error {
            e.clone()
        } else if self.find.query.trim().is_empty() {
            String::new()
        } else if self.find.pending {
            "Searching…".to_string()
        } else if let Some(page) = self.find.hits.get(self.find.index) {
            format!("Match {}/{} (p.{page})", self.find.index + 1, self.find.hits.len())
        } else {
            "No matches".to_string()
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
                } else {
                    self.run(Action::Find);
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
            Some('r') => Action::Rotate,
            Some('i') => Action::Invert,
            Some('f') => Action::Find,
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
                    self.goto(n, Landing::Top);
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
                if self.find.query.pop().is_some() {
                    self.query_changed();
                }
            }
            _ => match key.ch {
                Some(c) if !c.is_control() && self.find.query.chars().count() < 200 => {
                    self.find.query.push(c);
                    self.query_changed();
                }
                _ => return false,
            },
        }
        true
    }

    fn on_view_key(&mut self, key: Key) -> bool {
        if self.doc.is_none() {
            return false;
        }
        let screen = (self.viewport().h * 9 / 10).max(1);
        let line = self.px(ARROW_STEP);
        match key.sym {
            XK_PAGE_DOWN => self.scroll_or_flip(screen),
            XK_PAGE_UP => self.scroll_or_flip(-screen),
            XK_SPACE => self.scroll_or_flip(if key.shift { -screen } else { screen }),
            XK_DOWN => self.scroll_or_flip(line),
            XK_UP => self.scroll_or_flip(-line),
            XK_RIGHT => self.go_next(),
            XK_LEFT => self.go_prev(Landing::Top),
            XK_HOME => self.goto(1, Landing::Top),
            XK_END => self.goto(self.page_count(), Landing::Top),
            XK_KP_ADD => self.zoom_step(1, None),
            XK_KP_SUBTRACT => self.zoom_step(-1, None),
            _ => return false,
        }
        true
    }

    /// At the top or bottom edge, in the direction of `dy`?
    fn at_edge(&self, dy: i32) -> bool {
        if dy < 0 {
            self.scroll_y <= 0
        } else {
            self.scroll_y >= self.max_scroll().1
        }
    }

    fn scroll_or_flip(&mut self, dy: i32) {
        if !self.at_edge(dy) {
            self.scroll_y += dy;
            self.clamp_scroll();
        } else if dy > 0 {
            self.go_next();
        } else {
            self.go_prev(Landing::Bottom);
        }
    }

    /// Wheel buttons 4-7. Scrolling takes every event, page flips and zoom one per notch.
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
            self.scroll_x += if right { step } else { -step };
            self.clamp_scroll();
            return true;
        }
        let first_of_notch = self.flip_wheel.accept(dir, time);
        let dy = -dir * step;
        if self.at_edge(dy) && !first_of_notch {
            return false;
        }
        self.scroll_or_flip(dy);
        true
    }

    pub fn on_press(&mut self, x: i32, y: i32) -> bool {
        // The find bar floats above the page and was added last, so search backwards.
        if let Some(action) = self.action_at(x, y) {
            self.run(action);
            return true;
        }
        let had_focus = self.focus.take().is_some();
        if let Some(sb) = self.vscrollbar() {
            if let Some((grab, jumped)) = sb.on_press(x, y) {
                self.sb_drag_grab = Some(grab);
                self.sb_hovered = true;
                if let Some(ny) = jumped {
                    self.scroll_y = ny;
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
        self.drag = None;
        self.sb_drag_grab.take().is_some()
    }

    pub fn on_motion(&mut self, x: i32, y: i32) -> bool {
        if let Some(grab) = self.sb_drag_grab {
            if let Some(sb) = self.vscrollbar() {
                let before = self.scroll_y;
                self.scroll_y = sb.drag_scroll(y, grab);
                self.clamp_scroll();
                return before != self.scroll_y;
            }
            return false;
        }
        if let Some(drag) = &self.drag {
            let before = (self.scroll_x, self.scroll_y);
            self.scroll_x = drag.scroll.0 + drag.from.0 - x;
            self.scroll_y = drag.scroll.1 + drag.from.1 - y;
            self.clamp_scroll();
            return before != (self.scroll_x, self.scroll_y);
        }
        let hover = self.action_at(x, y);
        let sb_hov = hover.is_none() && self.vscrollbar().is_some_and(|sb| sb.hit_track(x, y));
        let changed = hover != self.hover || sb_hov != self.sb_hovered;
        self.hover = hover;
        self.sb_hovered = sb_hov;
        changed
    }

    pub fn on_leave(&mut self) -> bool {
        let changed = self.hover.take().is_some() || self.sb_hovered;
        self.sb_hovered = false;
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
            self.draw_page(surf);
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

    fn draw_page(&mut self, surf: &mut ShmSurface) {
        let vp = self.viewport();
        let mut area = self.page_area();
        let cached = self.cache.lookup(self.page, self.rotation);
        if let Some((pix, exact)) = &cached {
            // Rounding in the rasterizer may differ by a pixel: show exact pages 1:1.
            let (w, h) = (pix.w as i32, pix.h as i32);
            if *exact && (w - area.w).abs() <= 2 && (h - area.h).abs() <= 2 {
                area.w = w;
                area.h = h;
            }
        }
        let shadow = ((4.0 * self.scale).round() as i32).max(2);
        for i in 1..=shadow {
            let alpha = (70 * (shadow - i + 1) / shadow) as u8;
            let (x, y, w, h) = (area.x - i, area.y - i + 1, area.w + 2 * i, area.h + 2 * i);
            surf.blend_rect(x, y, w, 1, (0, 0, 0), alpha / 2);
            surf.blend_rect(x, y + h, w, 1, (0, 0, 0), alpha);
            surf.blend_rect(x, y, 1, h, (0, 0, 0), alpha);
            surf.blend_rect(x + w - 1, y, 1, h, (0, 0, 0), alpha);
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
                let paper = if self.invert { (0, 0, 0) } else { (255, 255, 255) };
                surf.fill_rect(area.x, area.y, area.w, area.h, paper);
            }
        }
        // A hairline keeps black (inverted) paper visible on the dark canvas.
        if self.invert && !self.tok.is_light {
            surf.stroke_rect(area.x - 1, area.y - 1, area.w + 2, area.h + 2, 1, self.tok.border_strong);
        }
        self.draw_scroll_marker(surf, vp);
    }

    fn vscrollbar(&self) -> Option<VScrollbar> {
        let vp = self.viewport();
        let (_, max_y) = self.max_scroll();
        if max_y <= 0 || vp.h <= 16 {
            return None;
        }
        let w = self.px(6.0).max(4);
        let pad = self.px(2.0).max(2);
        let min_thumb = self.px(32.0).max(16);
        let min_hit_w = (14.0 * self.scale).round() as i32;
        VScrollbar::compute(
            vp.x + vp.w - w - pad,
            vp.y + pad,
            w,
            (vp.h - pad * 2).max(1),
            vp.h,
            vp.h + max_y,
            self.scroll_y,
            min_thumb,
            min_hit_w,
        )
    }

    fn draw_scroll_marker(&self, surf: &mut ShmSurface, _vp: Area) {
        let Some(sb) = self.vscrollbar() else {
            return;
        };
        let bg = canvas_color(&self.tok);
        let base = theme::ensure_visible_on_bg(self.tok.muted, bg, 3.0);
        let dragging = self.sb_drag_grab.is_some();
        if dragging || self.sb_hovered {
            let track_col = modern_ui::mix_rgb(bg, base, 0.22);
            modern_ui::fill_rounded_rect(
                surf,
                sb.track_x,
                sb.track_y,
                sb.track_w,
                sb.track_h,
                sb.track_w / 2,
                track_col,
            );
        }
        let color = if dragging {
            self.tok.accent
        } else if self.sb_hovered {
            modern_ui::mix_rgb(base, self.tok.accent, 0.5)
        } else {
            base
        };
        modern_ui::fill_rounded_rect(
            surf,
            sb.track_x,
            sb.thumb_y,
            sb.track_w,
            sb.thumb_h,
            sb.track_w / 2,
            color,
        );
    }

    fn draw_welcome(&mut self, surf: &mut ShmSurface) {
        let vp = self.viewport();
        let bg = canvas_color(&self.tok);
        let icon = document_icon(self.px(80.0).max(32) as u32);
        let line = self.px(26.0);
        let cx = vp.x + vp.w / 2;
        let top = vp.y + (vp.h - icon.h as i32 - 2 * line) / 2;
        surf.blit_icon(cx - icon.w as i32 / 2, top, &icon);

        let opening = self
            .opening
            .as_ref()
            .map(|p| format!("Opening {}…", file_label(p)));
        let (message, color) = match (opening, &self.error) {
            (Some(m), _) => (m, self.tok.muted),
            (None, Some(e)) => (e.clone(), self.tok.danger),
            (None, None) => (
                "Drop a PDF here or click Open (Ctrl+O)".to_string(),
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
            plain(Action::Open, "Open"),
            None,
            plain(Action::Prev, "Prev"),
            Some((Action::PageField, page_label, format!("{count}| / {count}"))),
            plain(Action::Next, "Next"),
            None,
            plain(Action::ZoomOut, "−"),
            Some((Action::ZoomReset, zoom, "400%".to_string())),
            plain(Action::ZoomIn, "+"),
            plain(Action::FitWidth, if level == 0 { "Fit Width" } else { "Width" }),
            plain(Action::FitPage, if level == 0 { "Fit Page" } else { "Page" }),
            None,
        ];
        if level < 2 {
            items.push(plain(Action::Rotate, "Rotate"));
        }
        if level < 3 {
            items.push(plain(Action::Invert, "Invert"));
        }
        items.push(plain(Action::Find, "Find"));
        if level < 2 {
            items.push(plain(Action::Print, "Print"));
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
            (Action::FindNext, "Next"),
            (Action::FindPrev, "Prev"),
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
            self.draw_text_at(surf, input.x, input, "Find in document", FONT_PX, muted);
        } else {
            // Keep the end of a long query, with the caret, in view.
            let mut shown = self.find.query.clone();
            if focused {
                shown.push('|');
            }
            while self.label_width(&shown) > input.w && shown.chars().count() > 1 {
                shown.remove(0);
            }
            let ink = theme::ensure_visible_on_bg(self.tok.text, self.tok.card2, 4.5);
            self.draw_text_at(surf, input.x, input, &shown, FONT_PX, ink);
        }
        // The whole card swallows clicks, so they never start a drag on the page below.
        let at = self.hits.len() - 3;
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

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().chars().filter(|c| !c.is_control()).collect())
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
            for (d, &c) in row.chunks_exact_mut(4).zip(&columns) {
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
